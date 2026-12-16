//! Lower the existing `syntax::ast` to VM2 bytecode.
//!
//! Script bodies and VM2 function bodies share one compiler. Local bindings
//! that no nested function can observe live in frame registers; bindings a
//! nested function captures are created in a declarative environment record
//! so the existing closure machinery can retain them. Anything this compiler
//! cannot represent exactly is refused with a `VM2 does not implement …` error
//! rather than compiled to a wrong result.

use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use crux::error::{ErrorKind, JsError};
use crux::handle::Handle;
use crux::string::JsString;
use crux::value::Value;
use syntax::ast::{
    Argument, ArrayBindingElement, ArrayElement, AssignOp, BinaryOp, BindingElement,
    BindingPattern, CallExpr, Class, ClassElement, ClassElementName, Expr, ExprKind, ForBinding,
    ForInit, Function, LogicalOp, MemberExpr, MemberProperty, ObjectBindingProperty,
    ObjectProperty, Program, PropertyName, Stmt, StmtKind, UnaryOp, UpdateOp, VarDeclKind,
    VarDeclarator,
};

use super::bytecode::{
    BindingCell, CallCell, Chunk, ClassSite, EnvBindingDef, FunctionCreation, FunctionSource,
    FunctionTemplate, GlobalName, HoistedFunction, IntBinding, IntBindingTarget, IntHoist,
    IntRegion, MemberCell, ObjectSite, ObjectSiteKey, ObjectSiteKind, PrimitiveCell, ScopeDef,
    ScriptSlotPair, op,
};
use crate::script_gate::{
    ScriptGate, analyze_script, collect_assigned_stmt, script_call_is_certified, stmt_may_call,
};

/// Compile a script body. A top-level `function` declaration is bound by
/// `global_declaration_instantiation`; its VM2 chunk is attached to that
/// existing function object before the body runs.
pub fn compile_script(program: &Program, strict: bool) -> Result<Chunk, JsError> {
    compile_script_with(program, strict, true)
}

pub(super) fn compile_script_with(
    program: &Program,
    strict: bool,
    fuse: bool,
) -> Result<Chunk, JsError> {
    let _guard = crate::ir::CompilingGuard::new();
    if script_references_arguments(&program.body) {
        return Err(unsupported_error("`arguments`"));
    }
    let annex_b = crate::script::annex_b_function_hoists(&program.body);
    let has_with = stmts_contain_with(&program.body);
    let eval_env = contains_direct_eval_stmts(&program.body);
    let gate = analyze_script(&program.body).filter(|gate| {
        !has_with
            && !eval_env
            && gate.slot_allowed
            && gate.slot_names.len() < usize::from(u8::MAX)
            && annex_b.is_empty()
            && vm2_slots_safe(&program.body, gate)
    });
    let used_slots = gate.is_some();
    match compile_script_body(program, strict, fuse, gate, eval_env) {
        Ok(chunk) => Ok(chunk),
        Err(error)
            if used_slots
                && error.kind == ErrorKind::SyntaxError
                && error
                    .message
                    .contains("more than 256 registers in one body") =>
        {
            compile_script_body(program, strict, fuse, None, eval_env)
        }
        Err(error) => Err(error),
    }
}

fn compile_script_body(
    program: &Program,
    strict: bool,
    fuse: bool,
    gate: Option<ScriptGate>,
    eval_env: bool,
) -> Result<Chunk, JsError> {
    let mut compiler = match gate {
        Some(gate) => Compiler::new_script_with_slots(strict, fuse, gate)?,
        None => Compiler::new_script(strict, fuse),
    };
    compiler.eval_env = eval_env;
    compiler.has_with = stmts_contain_with(&program.body);
    compiler.setup_script_annex_b(program, strict);
    let mut seen = HashSet::new();
    let mut top_functions = Vec::new();
    for stmt in program.body.iter().rev() {
        if let StmtKind::FunctionDecl(f) = &stmt.kind
            && let Some(name) = f.name
            && seen.insert(name)
        {
            top_functions.push(f.clone());
        }
    }
    top_functions.reverse();
    for function in &top_functions {
        let index = compiler.compile_function_template(
            FunctionSource::Ordinary(function.clone()),
            FunctionCreation::Declaration,
            false,
        )?;
        if let Some(name) = function.name {
            compiler.hoisted.push(HoistedFunction {
                name,
                function: index,
            });
        }
    }
    compiler.emit_script_prologue();
    for stmt in &program.body {
        if matches!(stmt.kind, StmtKind::FunctionDecl(_)) {
            continue;
        }
        compiler.compile_stmt(stmt)?;
    }
    compiler.emit_script_epilogue();
    compiler.hoisted.sort_by_key(|entry| entry.name);
    Ok(compiler.finish())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ScopeKind {
    Script,
    Function,
    Block,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum BindingKind {
    Var,
    Let,
    Const,
    Param,
    Function,
}

impl BindingKind {
    fn is_lexical(self) -> bool {
        matches!(self, BindingKind::Let | BindingKind::Const)
    }
}

/// `using` declarations bind immutably with TDZ, like `const` (spec 15.14.2).
fn lexical_decl_binding_kind(kind: VarDeclKind) -> BindingKind {
    match kind {
        VarDeclKind::Var => BindingKind::Var,
        VarDeclKind::Let => BindingKind::Let,
        VarDeclKind::Const | VarDeclKind::Using | VarDeclKind::AwaitUsing => BindingKind::Const,
    }
}

fn stmt_is_using(stmt: &Stmt) -> bool {
    matches!(
        &stmt.kind,
        StmtKind::UsingDecl { .. }
            | StmtKind::VarDecl {
                kind: VarDeclKind::Using | VarDeclKind::AwaitUsing,
                ..
            }
    )
}

#[derive(Clone, Copy)]
enum Storage {
    Register(u8),
    Env,
}

#[derive(Clone, Copy)]
struct BindingRecord {
    kind: BindingKind,
    storage: Storage,
}

#[derive(Clone, Copy)]
enum ForInHead {
    Lexical {
        atom: crux::AtomId,
        kind: BindingKind,
    },
    Var {
        atom: crux::AtomId,
    },
    Assign {
        atom: crux::AtomId,
    },
}

struct Scope {
    kind: ScopeKind,
    bindings: HashMap<crux::AtomId, BindingRecord>,
    /// Whether entering this scope emitted an `ENTER_SCOPE` environment record.
    /// The runtime environment depth above the frame's base environment is the
    /// number of active scopes with this flag, which Annex B target stores use
    /// to address their binding by depth.
    has_env: bool,
}

#[derive(Clone, Copy)]
struct AnnexTarget {
    atom: crux::AtomId,
    storage: Storage,
    /// Environment depth above the frame's base environment when `storage` is
    /// `Storage::Env`; unused for a register target.
    env_depth: u16,
}

#[derive(Clone, Copy)]
struct ScriptSlot {
    slot: u8,
    atom: crux::AtomId,
    name_index: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum UnwindEntry {
    Env,
    With,
    ForOf,
    Try { finally: Option<u32> },
}

#[derive(Clone)]
struct FinallyBlock {
    block: syntax::ast::Block,
    scope_len: usize,
    outer_unwind_len: usize,
}

struct BreakTarget {
    jumps: Vec<usize>,
    unwind_len: usize,
    unlabeled: bool,
    labels: Vec<crux::AtomId>,
}

struct ContinueTarget {
    jumps: Vec<usize>,
    unwind_len: usize,
    labels: Vec<crux::AtomId>,
}

struct LoopLexicalSetup {
    scope_index: Option<u32>,
    rhs_tdz_scope: bool,
}

struct LexicalScope {
    locals_mark: u16,
    next_mark: u16,
    env_active: bool,
}

struct ScriptSlotState {
    /// Every `slot_names` entry in layout order (duplicates included), used by
    /// the prologue and epilogue to mirror the default compiler.
    all: Vec<ScriptSlot>,
    /// One entry per distinct name (the last slot wins, as in the default's
    /// slot map), sorted by slot for deterministic reload/flush order.
    unique: Vec<ScriptSlot>,
    assigned: HashSet<crux::AtomId>,
    certified: HashSet<crux::AtomId>,
    var_certs: HashMap<crux::AtomId, bool>,
    flush_only: Option<HashSet<crux::AtomId>>,
}

struct Compiler {
    code: Vec<u32>,
    consts: Vec<Value>,
    names: HashMap<crux::AtomId, u32>,
    global_names: Vec<GlobalName>,
    global_name_indices: HashMap<crux::AtomId, u32>,
    numbers: HashMap<u64, u32>,
    strict: bool,
    next_reg: u16,
    max_reg: u16,
    locals_top: u16,
    params: u16,
    scopes: Vec<Scope>,
    scope_defs: Vec<ScopeDef>,
    functions: Vec<Rc<FunctionTemplate>>,
    hoisted: Vec<HoistedFunction>,
    int_regions: Vec<IntRegion>,
    member_sites: u32,
    call_sites: u32,
    templates: Vec<Box<[JsString]>>,
    object_sites: Vec<ObjectSite>,
    fast_objects: Vec<Box<[crux::AtomId]>>,
    template_objects: Vec<syntax::ast::TemplateLiteral>,
    classes: Vec<ClassSite>,
    pending_class_name: Option<crux::AtomId>,
    fuse: bool,
    is_function: bool,
    is_arrow: bool,
    needs_this: bool,
    captured_this: bool,
    this_slot: Option<u8>,
    break_targets: Vec<BreakTarget>,
    continue_targets: Vec<ContinueTarget>,
    unwind: Vec<UnwindEntry>,
    finally_blocks: Vec<FinallyBlock>,
    rest_param: Option<(u8, u16)>,
    script_slots: Option<ScriptSlotState>,
    script_flushes: Vec<Box<[ScriptSlotPair]>>,
    this_writes: (usize, [crux::AtomId; 4]),
    builder: Option<BuilderCtx>,
    for_in_slots: u32,
    /// The live Annex B hoist targets of this body, keyed by declaration span.
    annex_b: HashMap<(u32, u32), AnnexTarget>,
    /// This body itself contains a `with` statement: every local binding of
    /// the body lives in an environment record and identifier operations
    /// resolve dynamically.
    has_with: bool,
    /// This body is a script containing a direct `eval` call somewhere in its
    /// subtree: every local binding of the script body must live in an
    /// environment record so the eval code can see and mutate it. Unlike
    /// `has_with`, identifier resolution stays static.
    eval_env: bool,
    /// An enclosing body may hold a `with` environment in this body's closure
    /// chain, so free identifiers may resolve through a with object.
    may_with_closure: bool,
    /// Number of `with` statements currently being compiled in this body.
    with_depth: usize,
}

#[derive(Clone, Copy)]
struct BuilderCtx {
    slot: u8,
}

struct BuilderLoopPlan {
    slot: u8,
    guard1: u8,
    guard2: u8,
}

impl Compiler {
    fn new_script(strict: bool, fuse: bool) -> Self {
        let mut compiler = Self::new(strict, 0, 1, fuse);
        compiler.scopes.push(Scope {
            kind: ScopeKind::Script,
            bindings: HashMap::new(),
            has_env: false,
        });
        compiler
    }

    fn new_script_with_slots(strict: bool, fuse: bool, gate: ScriptGate) -> Result<Self, JsError> {
        let slot_count = u16::try_from(gate.slot_names.len())
            .map_err(|_| unsupported_error("too many script slots"))?;
        let initial_slots = 1u16
            .checked_add(slot_count)
            .ok_or_else(|| unsupported_error("too many script slots"))?;
        let mut compiler = Self::new(strict, 0, initial_slots, fuse);
        let mut bindings = HashMap::new();
        let mut all = Vec::with_capacity(gate.slot_names.len());
        for (index, atom) in gate.slot_names.iter().enumerate() {
            let slot =
                u8::try_from(index + 1).map_err(|_| unsupported_error("too many script slots"))?;
            bindings.insert(
                *atom,
                BindingRecord {
                    kind: BindingKind::Var,
                    storage: Storage::Register(slot),
                },
            );
            let name_index = compiler.intern_global_name(*atom);
            all.push(ScriptSlot {
                slot,
                atom: *atom,
                name_index,
            });
        }
        let mut last: HashMap<crux::AtomId, ScriptSlot> = HashMap::new();
        for entry in &all {
            last.insert(entry.atom, *entry);
        }
        let mut unique: Vec<ScriptSlot> = last.into_values().collect();
        unique.sort_by_key(|entry| entry.slot);
        compiler.scopes.push(Scope {
            kind: ScopeKind::Script,
            bindings,
            has_env: false,
        });
        compiler.script_slots = Some(ScriptSlotState {
            all,
            unique,
            assigned: gate.assigned,
            certified: gate.certified,
            var_certs: gate.var_certs,
            flush_only: None,
        });
        Ok(compiler)
    }

    fn new(strict: bool, params: u16, initial_slots: u16, fuse: bool) -> Self {
        Self {
            code: Vec::new(),
            consts: Vec::new(),
            names: HashMap::new(),
            global_names: Vec::new(),
            global_name_indices: HashMap::new(),
            numbers: HashMap::new(),
            strict,
            next_reg: initial_slots,
            max_reg: initial_slots,
            locals_top: initial_slots,
            params,
            scopes: Vec::new(),
            scope_defs: Vec::new(),
            functions: Vec::new(),
            hoisted: Vec::new(),
            int_regions: Vec::new(),
            member_sites: 0,
            call_sites: 0,
            templates: Vec::new(),
            object_sites: Vec::new(),
            fast_objects: Vec::new(),
            template_objects: Vec::new(),
            classes: Vec::new(),
            pending_class_name: None,
            fuse,
            is_function: false,
            is_arrow: false,
            needs_this: false,
            captured_this: false,
            this_slot: None,
            break_targets: Vec::new(),
            continue_targets: Vec::new(),
            unwind: Vec::new(),
            finally_blocks: Vec::new(),
            rest_param: None,
            script_slots: None,
            script_flushes: Vec::new(),
            this_writes: (0, [0; 4]),
            builder: None,
            for_in_slots: 0,
            annex_b: HashMap::new(),
            has_with: false,
            eval_env: false,
            may_with_closure: false,
            with_depth: 0,
        }
    }

    fn rewrite_direct_this(&mut self) {
        if !self.is_function
            || !self.needs_this
            || self.captured_this
            || self.is_arrow
            || self.max_reg >= 254
        {
            return;
        }
        let slot = self.max_reg as u8;
        self.max_reg += 1;
        let mut ip = 0;
        while ip < self.code.len() {
            let word = self.code[ip];
            let (opcode, a, _, _) = super::bytecode::unpack(word);
            if opcode == op::LOAD_THIS {
                self.code[ip] = super::bytecode::pack(op::LOAD_LOCAL, a, slot, 0);
            }
            ip += 1 + usize::from(super::bytecode::has_imm(opcode));
        }
        self.this_slot = Some(slot);
    }

    fn finish(self) -> Chunk {
        let script_slots: Box<[ScriptSlotPair]> = self
            .script_slots
            .as_ref()
            .map(|state| {
                state
                    .unique
                    .iter()
                    .map(|entry| ScriptSlotPair {
                        slot: entry.slot,
                        name_index: entry.name_index,
                    })
                    .collect::<Vec<_>>()
                    .into_boxed_slice()
            })
            .unwrap_or_default();
        let member_cells = (0..self.member_sites)
            .map(|_| std::cell::Cell::new(MemberCell::default()))
            .collect();
        let member_primitives = (0..self.member_sites)
            .map(|_| std::cell::Cell::new(PrimitiveCell::default()))
            .collect();
        let call_cells = (0..self.call_sites)
            .map(|_| std::cell::Cell::new(CallCell::default()))
            .collect();
        let binding_cells = (0..self.global_names.len())
            .map(|_| std::cell::Cell::new(BindingCell::default()))
            .collect();
        let dynamic_env = self.has_with || self.may_with_closure || self.eval_env;
        let context_free = self.is_function
            && !self.needs_this
            && self.scope_defs.is_empty()
            && context_free_code(&self.code, &self.consts, false);
        let env_leaf = !context_free
            && !dynamic_env
            && self.is_function
            && !self.needs_this
            && self.scope_defs.is_empty()
            && context_free_code(&self.code, &self.consts, true);
        let method_leaf = !context_free
            && !env_leaf
            && self.is_function
            && self.scope_defs.is_empty()
            && self
                .this_slot
                .is_some_and(|this_slot| method_leaf_code(&self.code, &self.consts, this_slot));
        let has_int_regions = !self.int_regions.is_empty();
        let mut chunk = Chunk {
            code: self.code,
            consts: self.consts,
            registers: self.max_reg,
            strict: self.strict,
            dynamic_env,
            params: self.params,
            scopes: self.scope_defs,
            functions: self.functions,
            hoisted: self.hoisted,
            member_cells,
            member_primitives,
            global_names: self.global_names,
            binding_cells,
            call_cells,
            supers: Vec::new(),
            int_regions: self.int_regions,
            has_int_regions,
            templates: self.templates,
            object_sites: self.object_sites,
            fast_objects: self.fast_objects,
            template_objects: self.template_objects,
            classes: self.classes,
            context_free,
            env_leaf,
            method_leaf,
            needs_this: self.needs_this,
            this_slot: self.this_slot,
            script_slots,
            script_flushes: self.script_flushes,
            rest_param: self.rest_param,
        };
        if self.fuse && !method_leaf {
            super::superinsn::fuse_chunk(&mut chunk);
        }
        chunk
    }

    fn alloc_member_site(&mut self) -> u8 {
        if self.member_sites < 255 {
            let site = self.member_sites as u8;
            self.member_sites += 1;
            site
        } else {
            255
        }
    }

    fn alloc_call_site(&mut self) -> u32 {
        if self.call_sites < 255 {
            let site = self.call_sites;
            self.call_sites += 1;
            site
        } else {
            255
        }
    }

    fn intern_global_name(&mut self, atom: crux::AtomId) -> u32 {
        if let Some(&index) = self.global_name_indices.get(&atom) {
            return index;
        }
        let name = crux::lookup(atom);
        let index = self.global_names.len() as u32;
        self.global_names.push(GlobalName {
            atom,
            name: Handle::new(name),
        });
        self.global_name_indices.insert(atom, index);
        index
    }

    fn emit_load_global(&mut self, dest: u8, atom: crux::AtomId) {
        let name = self.intern_global_name(atom);
        self.emit_imm(op::LOAD_GLOBAL, dest, 0, 0, name);
    }

    fn emit_store_global(&mut self, value: u8, atom: crux::AtomId) {
        let name = self.intern_global_name(atom);
        self.emit_imm(op::STORE_GLOBAL, value, 0, 0, name);
    }

    fn emit_set_function_name(&mut self, value: u8, atom: crux::AtomId) {
        let name = self.intern_name(atom);
        self.emit_imm(op::SET_FUNCTION_NAME, value, 0, 0, name);
    }

    fn emit_script_prologue(&mut self) {
        let Some(state) = &self.script_slots else {
            return;
        };
        let all = state.all.clone();
        for entry in all {
            self.emit_imm(op::LOAD_GLOBAL, entry.slot, 0, 0, entry.name_index);
        }
    }

    fn emit_script_epilogue(&mut self) {
        let Some(state) = &self.script_slots else {
            return;
        };
        let all = state.all.clone();
        let assigned = state.assigned.clone();
        for entry in all {
            if assigned.contains(&entry.atom) {
                self.emit_imm(op::STORE_GLOBAL, entry.slot, 0, 0, entry.name_index);
            }
        }
    }

    fn script_flush_pairs(&self) -> Vec<ScriptSlotPair> {
        let Some(state) = &self.script_slots else {
            return Vec::new();
        };
        let only = state.flush_only.as_ref();
        let mut pairs: Vec<ScriptSlotPair> = state
            .unique
            .iter()
            .filter(|entry| {
                state.assigned.contains(&entry.atom)
                    && only.is_none_or(|only| only.contains(&entry.atom))
            })
            .map(|entry| ScriptSlotPair {
                slot: entry.slot,
                name_index: entry.name_index,
            })
            .collect();
        pairs.sort_by_key(|pair| pair.slot);
        pairs
    }

    fn intern_script_flush(&mut self, pairs: Vec<ScriptSlotPair>) -> u32 {
        let index = self.script_flushes.len() as u32;
        self.script_flushes.push(pairs.into_boxed_slice());
        index
    }

    fn emit_script_flush(&mut self) {
        let pairs = self.script_flush_pairs();
        if pairs.is_empty() {
            return;
        }
        let index = self.intern_script_flush(pairs);
        self.emit_imm(op::SCRIPT_FLUSH, 0, 0, 0, index);
    }

    fn emit_script_reload(&mut self) {
        if self
            .script_slots
            .as_ref()
            .is_some_and(|state| !state.unique.is_empty())
        {
            self.emit(op::SCRIPT_RELOAD, 0, 0, 0);
        }
    }

    fn script_sync_point(&self, callee: &Expr) -> bool {
        let Some(state) = &self.script_slots else {
            return false;
        };
        !script_call_is_certified(callee, &state.certified, &state.var_certs)
    }

    fn begin_loop_sync(&mut self, stmt: &Stmt) -> Option<Option<HashSet<crux::AtomId>>> {
        if self.script_slots.is_none() || !stmt_may_call(stmt) {
            return None;
        }
        let mut narrowed = HashSet::new();
        collect_assigned_stmt(stmt, &mut narrowed);
        let saved = self.script_slots.as_ref()?.flush_only.clone();
        self.emit_script_flush();
        if let Some(state) = &mut self.script_slots {
            state.flush_only = Some(match &saved {
                Some(outer) => outer.union(&narrowed).cloned().collect(),
                None => narrowed,
            });
        }
        Some(saved)
    }

    fn end_loop_sync(&mut self, saved: Option<Option<HashSet<crux::AtomId>>>) {
        if let Some(saved) = saved
            && let Some(state) = &mut self.script_slots
        {
            state.flush_only = saved;
        }
    }

    fn unsupported<T>(&self, what: &str) -> Result<T, JsError> {
        Err(unsupported_error(what))
    }

    fn at_script_top(&self) -> bool {
        self.scopes.len() == 1 && self.scopes[0].kind == ScopeKind::Script
    }

    fn resolve_local(&self, atom: crux::AtomId) -> Option<BindingRecord> {
        self.scopes
            .iter()
            .rev()
            .find_map(|scope| scope.bindings.get(&atom).copied())
    }

    /// The runtime environment depth above the frame's base environment: the
    /// number of active scopes that pushed an `ENTER_SCOPE` record.
    fn current_env_depth(&self) -> u16 {
        self.scopes.iter().filter(|scope| scope.has_env).count() as u16
    }

    fn setup_script_annex_b(&mut self, program: &Program, strict: bool) {
        if strict {
            return;
        }
        let top_lexicals = top_level_lexical_atoms(&program.body);
        let entries = annex_b_entries(&program.body, |atom| top_lexicals.contains(&atom));
        let script_bindings = self
            .scopes
            .first()
            .map(|scope| scope.bindings.clone())
            .unwrap_or_default();
        let mut map = HashMap::with_capacity(entries.len());
        for (atom, span) in entries {
            let target = match script_bindings.get(&atom).copied() {
                Some(BindingRecord {
                    storage: Storage::Register(slot),
                    ..
                }) => {
                    if let Some(state) = self.script_slots.as_mut() {
                        state.assigned.insert(atom);
                    }
                    AnnexTarget {
                        atom,
                        storage: Storage::Register(slot),
                        env_depth: 0,
                    }
                }
                _ => AnnexTarget {
                    atom,
                    storage: Storage::Env,
                    env_depth: 0,
                },
            };
            map.insert((span.start, span.end), target);
        }
        self.annex_b = map;
    }

    fn set_annex_b_targets(
        &mut self,
        entries: &[(crux::AtomId, crux::Span)],
        bindings: &HashMap<crux::AtomId, BindingRecord>,
        env_depth: u16,
    ) {
        let mut map = HashMap::with_capacity(entries.len());
        for &(atom, span) in entries {
            let Some(binding) = bindings.get(&atom).copied() else {
                continue;
            };
            let target = match binding.storage {
                Storage::Register(slot) => AnnexTarget {
                    atom,
                    storage: Storage::Register(slot),
                    env_depth: 0,
                },
                Storage::Env => AnnexTarget {
                    atom,
                    storage: Storage::Env,
                    env_depth,
                },
            };
            map.insert((span.start, span.end), target);
        }
        self.annex_b = map;
    }

    /// Emit the Annex B B.3.3.3 copy of `value` into `target`. A register
    /// target stores directly; an environment target addresses its record by
    /// depth so an open block's same-name binding cannot capture the store.
    fn emit_annex_b_store(&mut self, target: AnnexTarget, value: u8) -> Result<(), JsError> {
        match target.storage {
            Storage::Register(slot) => {
                if slot != value {
                    self.emit(op::STORE_LOCAL, slot, value, 0);
                }
                Ok(())
            }
            Storage::Env => {
                let current = self.current_env_depth();
                let hops = current.checked_sub(target.env_depth).ok_or_else(|| {
                    unsupported_error("Annex B target outside the current environment")
                })?;
                let hops = u8::try_from(hops)
                    .map_err(|_| unsupported_error("Annex B target environment too deep"))?;
                let name = self.intern_name(target.atom);
                self.emit_imm(op::ANNEX_B_COPY, value, hops, 0, name);
                Ok(())
            }
        }
    }

    // ---- emission ----

    fn emit(&mut self, op: u8, a: u8, b: u8, c: u8) -> usize {
        let at = self.code.len();
        self.code.push(super::bytecode::pack(op, a, b, c));
        at
    }

    fn emit_imm(&mut self, op: u8, a: u8, b: u8, c: u8, imm: u32) -> usize {
        let at = self.emit(op, a, b, c);
        self.code.push(imm);
        at
    }

    fn here(&self) -> u32 {
        self.code.len() as u32
    }

    fn patch(&mut self, instruction: usize, target: u32) {
        if let Some(slot) = self.code.get_mut(instruction + 1) {
            *slot = target;
        }
    }

    // ---- registers ----

    fn alloc(&mut self) -> Result<u8, JsError> {
        if self.next_reg > u8::MAX as u16 {
            return self.unsupported("more than 256 registers in one body");
        }
        let register = self.next_reg as u8;
        self.next_reg += 1;
        if self.next_reg > self.max_reg {
            self.max_reg = self.next_reg;
        }
        Ok(register)
    }

    fn alloc_range(&mut self, count: u16) -> Result<u8, JsError> {
        let base = self.next_reg;
        if base + count > u8::MAX as u16 + 1 {
            return self.unsupported("more than 256 registers in one body");
        }
        let register = base as u8;
        self.next_reg = base + count;
        if self.next_reg > self.max_reg {
            self.max_reg = self.next_reg;
        }
        Ok(register)
    }

    fn alloc_local(&mut self) -> Result<u8, JsError> {
        if self.locals_top > u8::MAX as u16 {
            return self.unsupported("more than 256 registers in one body");
        }
        let slot = self.locals_top as u8;
        self.locals_top += 1;
        if self.next_reg < self.locals_top {
            self.next_reg = self.locals_top;
        }
        if self.locals_top > self.max_reg {
            self.max_reg = self.locals_top;
        }
        Ok(slot)
    }

    // ---- constants ----

    fn intern_name(&mut self, atom: crux::AtomId) -> u32 {
        if let Some(&index) = self.names.get(&atom) {
            return index;
        }
        let name = crux::lookup(atom);
        let index = self.consts.len() as u32;
        self.consts.push(Value::String(Handle::new(name)));
        self.names.insert(atom, index);
        index
    }

    fn intern_number(&mut self, number: f64) -> u32 {
        let bits = number.to_bits();
        if let Some(&index) = self.numbers.get(&bits) {
            return index;
        }
        let index = self.consts.len() as u32;
        self.consts.push(Value::Number(number));
        self.numbers.insert(bits, index);
        index
    }

    fn intern_string(&mut self, units: &[u16]) -> u32 {
        let index = self.consts.len() as u32;
        self.consts
            .push(Value::String(Handle::new(JsString::from_utf16(units))));
        index
    }

    fn intern_bigint(&mut self, value: &crux::BigInt) -> u32 {
        let index = self.consts.len() as u32;
        self.consts.push(Value::BigInt(Handle::new(value.clone())));
        index
    }

    // ---- binding plumbing ----

    /// Whether an identifier operation must resolve the reference dynamically
    /// rather than using its statically resolved storage: the body's own
    /// `with` can shadow any local, and an enclosing closure's `with` can
    /// shadow free names.
    fn dynamic_ident_target(&self, atom: crux::AtomId) -> bool {
        self.has_with || (self.may_with_closure && self.resolve_local(atom).is_none())
    }

    /// Whether every binding created by this body must live in an environment
    /// record even when no closure captures it: a `with` body resolves
    /// dynamically, and a script with a direct `eval` call must expose its
    /// bindings to the eval code.
    fn force_env(&self) -> bool {
        self.has_with || self.eval_env
    }

    fn emit_resolve_ident_push(&mut self, atom: crux::AtomId) {
        let name = self.intern_name(atom);
        self.emit_imm(op::RESOLVE_IDENT_PUSH, 0, 0, 0, name);
    }

    /// Compile a direct identifier call's callee and receiver from a captured
    /// reference (spec 13.4.3 step 4.b: a with binding supplies the object as
    /// `this`).
    fn emit_ident_call_target(&mut self, atom: crux::AtomId, block: u8) {
        self.emit_resolve_ident_push(atom);
        self.emit(op::GET_REF_VALUE, block, 0, 0);
        self.emit(op::GET_REF_THIS, block + 1, 0, 0);
        self.emit(op::POP_REF, 0, 0, 0);
    }

    fn emit_load_binding(&mut self, atom: crux::AtomId, binding: BindingRecord, dest: u8) {
        match binding.storage {
            Storage::Register(slot) => {
                if binding.kind.is_lexical() {
                    let name = self.intern_name(atom);
                    self.emit_imm(op::LOAD_LEXICAL, dest, slot, 0, name);
                } else {
                    self.emit(op::LOAD_LOCAL, dest, slot, 0);
                }
            }
            Storage::Env => {
                self.emit_load_global(dest, atom);
            }
        }
    }

    fn emit_store_binding(&mut self, atom: crux::AtomId, binding: BindingRecord, value: u8) {
        match binding.storage {
            Storage::Register(slot) => {
                if binding.kind.is_lexical() {
                    let name = self.intern_name(atom);
                    let mutable = u8::from(binding.kind == BindingKind::Let);
                    self.emit_imm(op::STORE_LEXICAL, value, slot, mutable, name);
                } else {
                    self.emit(op::STORE_LOCAL, slot, value, 0);
                }
            }
            Storage::Env => {
                self.emit_store_global(value, atom);
            }
        }
    }

    fn emit_init_binding(&mut self, atom: crux::AtomId, binding: BindingRecord, value: u8) {
        match binding.storage {
            Storage::Register(slot) => {
                if binding.kind.is_lexical() {
                    self.emit(op::INIT_LEXICAL, value, slot, 0);
                } else {
                    self.emit(op::STORE_LOCAL, slot, value, 0);
                }
            }
            Storage::Env => {
                let name = self.intern_name(atom);
                self.emit_imm(op::INIT_BINDING, value, 0, 0, name);
            }
        }
    }

    // ---- function compilation ----

    fn compile_function_template(
        &mut self,
        source: FunctionSource,
        creation: FunctionCreation,
        derived_constructor: bool,
    ) -> Result<usize, JsError> {
        let enclosing_with = self.with_depth > 0 || self.may_with_closure;
        let template = match build_function_template(
            &source,
            creation,
            self.strict,
            self.fuse,
            derived_constructor,
            enclosing_with,
        ) {
            Ok(template) => template,
            Err(error) if is_unsupported(&error) => FunctionTemplate {
                chunk: Rc::new(fallback_chunk(creation)),
                source,
                creation,
                enclosing_strict: self.strict,
                fallback: true,
                this_writes: (0, [0; 4]),
                registered: std::cell::Cell::new(false),
                site: crate::function::SiteCell::default(),
            },
            Err(error) => return Err(error),
        };
        if creation == FunctionCreation::Arrow && template.chunk.needs_this {
            self.needs_this = true;
            self.captured_this = true;
        }
        let index = self.functions.len();
        self.functions.push(Rc::new(template));
        Ok(index)
    }

    fn compile_function_body(
        &mut self,
        params: &[BindingElement],
        stmts: &[Stmt],
        arrow_expr: Option<&Expr>,
    ) -> Result<(), JsError> {
        if !simple_params(params) {
            return self.compile_non_simple_function_body(params, stmts, arrow_expr);
        }
        let param_atoms: Vec<crux::AtomId> = params
            .iter()
            .map(|param| match &param.pattern {
                BindingPattern::Ident(atom) => *atom,
                _ => unreachable!("simple_params guarantees identifiers"),
            })
            .collect();
        let names: HashSet<crux::AtomId> = match arrow_expr {
            Some(expr) => {
                let mut names = HashSet::new();
                walk_expr(expr, &mut names, false);
                names
            }
            None => captured_names_for_stmts(stmts),
        };

        struct Spec {
            atom: crux::AtomId,
            kind: BindingKind,
            param_slot: Option<u8>,
            function: Option<Function>,
        }
        let mut specs: Vec<Spec> = Vec::new();
        let mut spec_index: HashMap<crux::AtomId, usize> = HashMap::new();

        let mut upsert = |atom: crux::AtomId,
                          kind: BindingKind,
                          param_slot: Option<u8>,
                          function: Option<Function>| {
            if let Some(&index) = spec_index.get(&atom) {
                let spec = &mut specs[index];
                if kind == BindingKind::Function {
                    spec.kind = BindingKind::Function;
                    spec.param_slot = None;
                    spec.function = function;
                }
                return;
            }
            spec_index.insert(atom, specs.len());
            specs.push(Spec {
                atom,
                kind,
                param_slot,
                function,
            });
        };

        for (index, atom) in param_atoms.iter().enumerate() {
            let slot =
                u8::try_from(index).map_err(|_| unsupported_error("more than 256 parameters"))?;
            upsert(*atom, BindingKind::Param, Some(slot), None);
        }

        if arrow_expr.is_none() {
            let mut unique_functions: Vec<&Function> = Vec::new();
            for stmt in stmts {
                if let StmtKind::FunctionDecl(f) = &stmt.kind
                    && let Some(name) = f.name
                {
                    if let Some(existing) =
                        unique_functions.iter_mut().find(|g| g.name == Some(name))
                    {
                        *existing = f;
                    } else {
                        unique_functions.push(f);
                    }
                }
            }
            for f in unique_functions {
                if let Some(name) = f.name {
                    upsert(name, BindingKind::Function, None, Some(f.clone()));
                }
            }

            let mut var_names = Vec::new();
            for stmt in stmts {
                collect_var_atoms(stmt, &mut var_names)?;
            }
            for atom in var_names {
                upsert(atom, BindingKind::Var, None, None);
            }

            for stmt in stmts {
                match &stmt.kind {
                    StmtKind::VarDecl { kind, decls } if *kind != VarDeclKind::Var => {
                        let binding_kind = lexical_decl_binding_kind(*kind);
                        for decl in decls {
                            let mut atoms = Vec::new();
                            pattern_atoms(&decl.pattern, &mut atoms);
                            for atom in atoms {
                                upsert(atom, binding_kind, None, None);
                            }
                        }
                    }
                    StmtKind::UsingDecl { decls, .. } => {
                        for decl in decls {
                            let mut atoms = Vec::new();
                            pattern_atoms(&decl.pattern, &mut atoms);
                            for atom in atoms {
                                upsert(atom, BindingKind::Const, None, None);
                            }
                        }
                    }
                    StmtKind::ClassDecl(class) => {
                        if let Some(name) = class.name {
                            upsert(name, BindingKind::Let, None, None);
                        }
                    }
                    _ => {}
                }
            }
        }
        let has_using = arrow_expr.is_none() && stmts.iter().any(stmt_is_using);

        let arguments_atom = crux::intern_utf8("arguments");
        let top_lexicals = top_level_lexical_atoms(stmts);
        let top_functions = top_level_function_atoms(stmts);
        let synthesizes_arguments = !self.is_arrow
            && !param_atoms.contains(&arguments_atom)
            && !(top_functions.contains(&arguments_atom) || top_lexicals.contains(&arguments_atom));
        let mut annex_active: Vec<(crux::AtomId, crux::Span)> = Vec::new();
        if arrow_expr.is_none() && !self.strict {
            let entries = annex_b_entries(stmts, |atom| {
                param_atoms.contains(&atom)
                    || (atom == arguments_atom && synthesizes_arguments)
                    || top_lexicals.contains(&atom)
            });
            let mut annex_add = Vec::new();
            for (atom, span) in entries {
                if let Some(&index) = spec_index.get(&atom) {
                    if !specs[index].kind.is_lexical() {
                        annex_active.push((atom, span));
                    }
                } else {
                    annex_add.push(atom);
                    annex_active.push((atom, span));
                }
            }
            for atom in annex_add {
                spec_index.insert(atom, specs.len());
                specs.push(Spec {
                    atom,
                    kind: BindingKind::Var,
                    param_slot: None,
                    function: None,
                });
            }
        }

        let mut bindings = HashMap::new();
        let mut env_bindings: Vec<EnvBindingDef> = Vec::new();
        let mut function_templates: HashMap<crux::AtomId, usize> = HashMap::new();

        for spec in &specs {
            let captured = names.contains(&spec.atom);
            let storage = if self.force_env() || captured {
                Storage::Env
            } else if let Some(slot) = spec.param_slot {
                Storage::Register(slot)
            } else {
                Storage::Register(self.alloc_local()?)
            };
            bindings.insert(
                spec.atom,
                BindingRecord {
                    kind: spec.kind,
                    storage,
                },
            );
            if self.force_env() || captured {
                let strict_const = spec.kind == BindingKind::Const;
                env_bindings.push(EnvBindingDef {
                    name: spec.atom,
                    mutable: !strict_const,
                    strict: strict_const,
                });
            }
        }

        for spec in &specs {
            if let Some(function) = &spec.function {
                let template = self.compile_function_template(
                    FunctionSource::Ordinary(function.clone()),
                    FunctionCreation::Declaration,
                    false,
                )?;
                function_templates.insert(spec.atom, template);
            }
        }

        let env_active = !env_bindings.is_empty() || has_using || self.force_env();
        self.scopes.push(Scope {
            kind: ScopeKind::Function,
            bindings: bindings.clone(),
            has_env: env_active,
        });

        if env_active {
            let scope_index = self.scope_defs.len();
            self.scope_defs.push(ScopeDef {
                bindings: env_bindings,
                catch_param: false,
            });
            self.emit_imm(op::ENTER_SCOPE, 0, 0, 0, scope_index as u32);
            self.unwind.push(UnwindEntry::Env);
        }
        let annex_depth = self.current_env_depth();
        self.set_annex_b_targets(&annex_active, &bindings, annex_depth);

        for spec in &specs {
            let binding = bindings[&spec.atom];
            if spec.kind.is_lexical()
                && !matches!(binding.storage, Storage::Env)
                && let Storage::Register(slot) = binding.storage
            {
                self.emit(op::INIT_TDZ, slot, 0, 0);
            }
        }

        let temp_mark = self.next_reg;
        for spec in &specs {
            let binding = bindings[&spec.atom];
            match (spec.kind, spec.param_slot, binding.storage) {
                (BindingKind::Param, Some(slot), Storage::Env) => {
                    let name = self.intern_name(spec.atom);
                    self.emit_imm(op::INIT_BINDING, slot, 0, 0, name);
                }
                (BindingKind::Param, Some(_), Storage::Register(_)) => {}
                (BindingKind::Var, None, Storage::Register(slot)) => {
                    self.emit(op::LOAD_UNDEFINED, slot, 0, 0);
                }
                (BindingKind::Var, None, Storage::Env) => {
                    let temp = self.alloc()?;
                    self.emit(op::LOAD_UNDEFINED, temp, 0, 0);
                    let name = self.intern_name(spec.atom);
                    self.emit_imm(op::INIT_BINDING, temp, 0, 0, name);
                }
                _ => {}
            }
        }
        for spec in &specs {
            if spec.kind != BindingKind::Function {
                continue;
            }
            let Some(&template) = function_templates.get(&spec.atom) else {
                continue;
            };
            let binding = bindings[&spec.atom];
            match binding.storage {
                Storage::Register(slot) => {
                    self.emit_imm(op::MAKE_FUNCTION, slot, 0, 0, template as u32);
                }
                Storage::Env => {
                    let temp = self.alloc()?;
                    self.emit_imm(op::MAKE_FUNCTION, temp, 0, 0, template as u32);
                    let name = self.intern_name(spec.atom);
                    self.emit_imm(op::INIT_BINDING, temp, 0, 0, name);
                }
            }
        }
        self.next_reg = temp_mark.max(self.locals_top);

        match arrow_expr {
            Some(expr) => {
                let value = self.compile_expr(expr)?;
                self.emit(op::RETURN, value, 0, 0);
            }
            None => {
                for stmt in stmts {
                    self.compile_stmt(stmt)?;
                }
                self.emit_unwind_to(0)?;
                self.emit(op::LOAD_UNDEFINED, 0, 0, 0);
                self.emit(op::RETURN, 0, 0, 0);
            }
        }
        self.scopes.pop();
        Ok(())
    }

    fn compile_non_simple_function_body(
        &mut self,
        params: &[BindingElement],
        stmts: &[Stmt],
        arrow_expr: Option<&Expr>,
    ) -> Result<(), JsError> {
        let mut names: HashSet<crux::AtomId> = match arrow_expr {
            Some(expr) => {
                let mut names = HashSet::new();
                walk_expr(expr, &mut names, false);
                names
            }
            None => captured_names_for_stmts(stmts),
        };
        for param in params {
            walk_pattern_defaults(&param.pattern, &mut names, true);
            if let Some(init) = &param.init {
                walk_expr(init, &mut names, true);
            }
        }

        let mut param_atoms = Vec::new();
        for param in params {
            let mut atoms = Vec::new();
            pattern_atoms(&param.pattern, &mut atoms);
            for atom in atoms {
                if !param_atoms.contains(&atom) {
                    param_atoms.push(atom);
                }
            }
        }
        let mut param_bindings = HashMap::new();
        let mut param_env_bindings = Vec::new();
        for atom in &param_atoms {
            let storage = if self.force_env() || names.contains(atom) {
                param_env_bindings.push(EnvBindingDef {
                    name: *atom,
                    mutable: true,
                    strict: false,
                });
                Storage::Env
            } else {
                Storage::Register(self.alloc_local()?)
            };
            param_bindings.insert(
                *atom,
                BindingRecord {
                    kind: BindingKind::Let,
                    storage,
                },
            );
        }
        let param_env_active = !param_env_bindings.is_empty() || self.force_env();
        self.scopes.push(Scope {
            kind: ScopeKind::Function,
            bindings: param_bindings.clone(),
            has_env: param_env_active,
        });
        if param_env_active {
            let index = self.scope_defs.len() as u32;
            self.scope_defs.push(ScopeDef {
                bindings: param_env_bindings,
                catch_param: false,
            });
            self.emit_imm(op::ENTER_SCOPE, 0, 0, 0, index);
            self.unwind.push(UnwindEntry::Env);
        }
        for atom in &param_atoms {
            if let Some(binding) = self.resolve_local(*atom)
                && let Storage::Register(slot) = binding.storage
            {
                self.emit(op::INIT_TDZ, slot, 0, 0);
            }
        }

        let rest_index = params.iter().position(|param| param.rest);
        let rest_slot = match rest_index {
            Some(index) => {
                let slot = self.alloc_local()?;
                let start = u16::try_from(index)
                    .map_err(|_| unsupported_error("more than 256 parameters"))?;
                self.rest_param = Some((slot, start));
                Some(slot)
            }
            None => None,
        };
        let param_mark = self.next_reg;
        for (index, param) in params.iter().enumerate() {
            let value_reg = if param.rest {
                rest_slot.expect("rest parameter slot")
            } else {
                u8::try_from(index).map_err(|_| unsupported_error("more than 256 parameters"))?
            };
            self.compile_binding_element(
                &param.pattern,
                param.init.as_ref(),
                value_reg,
                BindingKind::Let,
            )?;
        }
        self.next_reg = param_mark.max(self.locals_top);

        struct BodySpec {
            atom: crux::AtomId,
            kind: BindingKind,
            function: Option<Function>,
        }
        let mut specs: Vec<BodySpec> = Vec::new();
        let mut spec_index: HashMap<crux::AtomId, usize> = HashMap::new();
        let mut upsert = |atom: crux::AtomId, kind: BindingKind, function: Option<Function>| {
            if let Some(&index) = spec_index.get(&atom) {
                let spec = &mut specs[index];
                if kind == BindingKind::Function {
                    spec.kind = BindingKind::Function;
                    spec.function = function;
                }
                return;
            }
            spec_index.insert(atom, specs.len());
            specs.push(BodySpec {
                atom,
                kind,
                function,
            });
        };
        if arrow_expr.is_none() {
            let mut unique_functions: Vec<&Function> = Vec::new();
            for stmt in stmts {
                if let StmtKind::FunctionDecl(f) = &stmt.kind
                    && let Some(name) = f.name
                {
                    if let Some(existing) =
                        unique_functions.iter_mut().find(|g| g.name == Some(name))
                    {
                        *existing = f;
                    } else {
                        unique_functions.push(f);
                    }
                }
            }
            for f in unique_functions {
                if let Some(name) = f.name {
                    upsert(name, BindingKind::Function, Some(f.clone()));
                }
            }
            let mut var_names = Vec::new();
            for stmt in stmts {
                collect_var_atoms(stmt, &mut var_names)?;
            }
            for atom in var_names {
                if !param_bindings.contains_key(&atom) {
                    upsert(atom, BindingKind::Var, None);
                }
            }
            for stmt in stmts {
                match &stmt.kind {
                    StmtKind::VarDecl { kind, decls } if *kind != VarDeclKind::Var => {
                        let binding_kind = lexical_decl_binding_kind(*kind);
                        for decl in decls {
                            let mut atoms = Vec::new();
                            pattern_atoms(&decl.pattern, &mut atoms);
                            for atom in atoms {
                                upsert(atom, binding_kind, None);
                            }
                        }
                    }
                    StmtKind::UsingDecl { decls, .. } => {
                        for decl in decls {
                            let mut atoms = Vec::new();
                            pattern_atoms(&decl.pattern, &mut atoms);
                            for atom in atoms {
                                upsert(atom, BindingKind::Const, None);
                            }
                        }
                    }
                    StmtKind::ClassDecl(class) => {
                        if let Some(name) = class.name {
                            upsert(name, BindingKind::Let, None);
                        }
                    }
                    _ => {}
                }
            }
        }
        let has_using = arrow_expr.is_none() && stmts.iter().any(stmt_is_using);

        let arguments_atom = crux::intern_utf8("arguments");
        let top_lexicals = top_level_lexical_atoms(stmts);
        let synthesizes_arguments = !self.is_arrow && !param_atoms.contains(&arguments_atom);
        let mut annex_active: Vec<(crux::AtomId, crux::Span)> = Vec::new();
        if arrow_expr.is_none() && !self.strict {
            let entries = annex_b_entries(stmts, |atom| {
                param_atoms.contains(&atom)
                    || param_bindings.contains_key(&atom)
                    || (atom == arguments_atom && synthesizes_arguments)
                    || top_lexicals.contains(&atom)
            });
            let mut annex_add = Vec::new();
            for (atom, span) in entries {
                if let Some(&index) = spec_index.get(&atom) {
                    if !specs[index].kind.is_lexical() {
                        annex_active.push((atom, span));
                    }
                } else {
                    annex_add.push(atom);
                    annex_active.push((atom, span));
                }
            }
            for atom in annex_add {
                spec_index.insert(atom, specs.len());
                specs.push(BodySpec {
                    atom,
                    kind: BindingKind::Var,
                    function: None,
                });
            }
        }

        let mut bindings = HashMap::new();
        let mut env_bindings = Vec::new();
        let mut function_templates = HashMap::new();
        for spec in &specs {
            let captured = names.contains(&spec.atom);
            let storage = if self.force_env() || captured {
                let strict_const = spec.kind == BindingKind::Const;
                env_bindings.push(EnvBindingDef {
                    name: spec.atom,
                    mutable: !strict_const,
                    strict: strict_const,
                });
                Storage::Env
            } else {
                Storage::Register(self.alloc_local()?)
            };
            bindings.insert(
                spec.atom,
                BindingRecord {
                    kind: spec.kind,
                    storage,
                },
            );
        }
        for spec in &specs {
            if let Some(function) = &spec.function {
                let template = self.compile_function_template(
                    FunctionSource::Ordinary(function.clone()),
                    FunctionCreation::Declaration,
                    false,
                )?;
                function_templates.insert(spec.atom, template);
            }
        }
        let env_active = !env_bindings.is_empty() || has_using || self.force_env();
        self.scopes.push(Scope {
            kind: ScopeKind::Block,
            bindings: bindings.clone(),
            has_env: env_active,
        });
        if env_active {
            let index = self.scope_defs.len() as u32;
            self.scope_defs.push(ScopeDef {
                bindings: env_bindings,
                catch_param: false,
            });
            self.emit_imm(op::ENTER_SCOPE, 0, 0, 0, index);
            self.unwind.push(UnwindEntry::Env);
        }
        let annex_depth = self.current_env_depth();
        self.set_annex_b_targets(&annex_active, &bindings, annex_depth);
        for spec in &specs {
            let binding = bindings[&spec.atom];
            if spec.kind.is_lexical()
                && !matches!(binding.storage, Storage::Env)
                && let Storage::Register(slot) = binding.storage
            {
                self.emit(op::INIT_TDZ, slot, 0, 0);
            }
        }
        let body_mark = self.next_reg;
        for spec in &specs {
            let binding = bindings[&spec.atom];
            match (spec.kind, binding.storage) {
                (BindingKind::Var, Storage::Register(slot)) => {
                    self.emit(op::LOAD_UNDEFINED, slot, 0, 0);
                }
                (BindingKind::Var, Storage::Env) => {
                    let temp = self.alloc()?;
                    self.emit(op::LOAD_UNDEFINED, temp, 0, 0);
                    let name = self.intern_name(spec.atom);
                    self.emit_imm(op::INIT_BINDING, temp, 0, 0, name);
                }
                _ => {}
            }
        }
        for spec in &specs {
            if spec.kind != BindingKind::Function {
                continue;
            }
            let Some(&template) = function_templates.get(&spec.atom) else {
                continue;
            };
            let binding = bindings[&spec.atom];
            match binding.storage {
                Storage::Register(slot) => {
                    self.emit_imm(op::MAKE_FUNCTION, slot, 0, 0, template as u32);
                }
                Storage::Env => {
                    let temp = self.alloc()?;
                    self.emit_imm(op::MAKE_FUNCTION, temp, 0, 0, template as u32);
                    let name = self.intern_name(spec.atom);
                    self.emit_imm(op::INIT_BINDING, temp, 0, 0, name);
                }
            }
        }
        self.next_reg = body_mark.max(self.locals_top);

        match arrow_expr {
            Some(expr) => {
                let value = self.compile_expr(expr)?;
                self.emit(op::RETURN, value, 0, 0);
            }
            None => {
                for stmt in stmts {
                    self.compile_stmt(stmt)?;
                }
                self.emit_unwind_to(0)?;
                self.emit(op::LOAD_UNDEFINED, 0, 0, 0);
                self.emit(op::RETURN, 0, 0, 0);
            }
        }
        self.scopes.pop();
        self.scopes.pop();
        Ok(())
    }

    // ---- expressions ----

    fn compile_expr(&mut self, expr: &Expr) -> Result<u8, JsError> {
        if chain_has_optional(expr) {
            return self.compile_optional_chain(expr);
        }
        match &expr.kind {
            ExprKind::Literal(literal) => self.compile_literal(literal),
            ExprKind::Ident(atom) => {
                let dest = self.alloc()?;
                match self.resolve_local(*atom) {
                    Some(binding) => self.emit_load_binding(*atom, binding, dest),
                    None => {
                        self.emit_load_global(dest, *atom);
                    }
                }
                Ok(dest)
            }
            ExprKind::Paren(inner) => self.compile_expr(inner),
            ExprKind::Sequence(exprs) => {
                let dest = self.alloc()?;
                let base = self.next_reg;
                for item in exprs {
                    let value = self.compile_expr(item)?;
                    self.emit(op::MOVE, dest, value, 0);
                    self.next_reg = base;
                }
                Ok(dest)
            }
            ExprKind::Array(literal) => self.compile_array(literal),
            ExprKind::Object(literal) => self.compile_object(literal),
            ExprKind::Unary { op: unary, operand } => self.compile_unary(*unary, operand),
            ExprKind::Update { op, prefix, target } => self.compile_update(*op, *prefix, target),
            ExprKind::Binary {
                op: binary,
                left,
                right,
            } => self.compile_binary(*binary, left, right),
            ExprKind::Logical {
                op: logical,
                left,
                right,
            } => self.compile_logical(*logical, left, right),
            ExprKind::Assign {
                op: assign,
                target,
                value,
            } => self.compile_assign(*assign, target, value),
            ExprKind::Conditional {
                test,
                consequent,
                alternate,
            } => self.compile_conditional(test, consequent, alternate),
            ExprKind::Member(member) => self.compile_member(member),
            ExprKind::Call(call) => self.compile_call(call),
            ExprKind::Function(function) => {
                if function.is_async || function.is_generator {
                    return self.unsupported("async and generator functions");
                }
                let template = self.compile_function_template(
                    FunctionSource::Ordinary(function.clone()),
                    FunctionCreation::Expression,
                    false,
                )?;
                let dest = self.alloc()?;
                self.emit_imm(op::MAKE_FUNCTION, dest, 0, 0, template as u32);
                Ok(dest)
            }
            ExprKind::Arrow {
                is_async,
                params,
                body,
            } => {
                if *is_async {
                    return self.unsupported("async arrow functions");
                }
                let template = self.compile_function_template(
                    FunctionSource::Arrow {
                        is_async: *is_async,
                        params: params.clone(),
                        body: body.clone(),
                        span: expr.span,
                    },
                    FunctionCreation::Arrow,
                    false,
                )?;
                let dest = self.alloc()?;
                self.emit_imm(op::MAKE_FUNCTION, dest, 0, 0, template as u32);
                Ok(dest)
            }
            ExprKind::This => {
                self.needs_this = true;
                let dest = self.alloc()?;
                self.emit(op::LOAD_THIS, dest, 0, 0);
                Ok(dest)
            }
            ExprKind::Super => self.unsupported("`super`"),
            ExprKind::Class(class) => self.compile_class(class),
            ExprKind::New(new) => self.compile_new(new),
            ExprKind::PrivateIn { name, object } => self.compile_private_in(*name, object),
            ExprKind::TaggedTemplate { tag, quasi } => self.compile_tagged_template(tag, quasi),
            ExprKind::Template(template) => self.compile_template(template),
            ExprKind::Yield { .. } => self.unsupported("`yield`"),
            ExprKind::Await(_) => self.unsupported("`await`"),
            ExprKind::MetaProperty { meta, property } => {
                let dest = self.alloc()?;
                self.emit_meta_property(*meta, *property, dest)?;
                Ok(dest)
            }
            ExprKind::ImportCall {
                specifier,
                options,
                phase,
            } => self.compile_import_call(specifier, options.as_deref(), *phase),
        }
    }

    fn emit_meta_property(
        &mut self,
        meta: crux::AtomId,
        property: crux::AtomId,
        dest: u8,
    ) -> Result<(), JsError> {
        if meta == crux::intern_utf8("import") && property == crux::intern_utf8("meta") {
            return self.unsupported("`import.meta`");
        }
        // `new.target` reads the enclosing function's [[NewTarget]], which
        // lives on its FunctionEnv; force the frame to create and carry one
        // instead of rewriting `this` into a direct frame slot.
        self.needs_this = true;
        self.captured_this = true;
        self.emit(op::LOAD_NEW_TARGET, dest, 0, 0);
        Ok(())
    }

    fn compile_import_call(
        &mut self,
        specifier: &Expr,
        options: Option<&Expr>,
        phase: syntax::ast::ImportPhase,
    ) -> Result<u8, JsError> {
        let dest = self.alloc()?;
        let base = self.next_reg;
        let specifier_reg = self.alloc()?;
        self.compile_expr_to(specifier, specifier_reg)?;
        let has_options = options.is_some();
        let options_reg = if let Some(options) = options {
            let reg = self.alloc()?;
            self.compile_expr_to(options, reg)?;
            reg
        } else {
            0
        };
        self.emit_script_flush();
        let imm = phase as u32 | (u32::from(has_options) << 2);
        self.emit_imm(op::IMPORT_CALL, dest, specifier_reg, options_reg, imm);
        self.emit_script_reload();
        self.next_reg = base.max(self.locals_top);
        Ok(dest)
    }

    fn compile_literal(&mut self, literal: &syntax::ast::Literal) -> Result<u8, JsError> {
        let dest = self.alloc()?;
        self.compile_literal_into(literal, dest)?;
        Ok(dest)
    }

    fn compile_literal_into(
        &mut self,
        literal: &syntax::ast::Literal,
        dest: u8,
    ) -> Result<(), JsError> {
        use syntax::ast::Literal;
        match literal {
            Literal::Null => {
                self.emit(op::LOAD_NULL, dest, 0, 0);
            }
            Literal::Boolean(true) => {
                self.emit(op::LOAD_TRUE, dest, 0, 0);
            }
            Literal::Boolean(false) => {
                self.emit(op::LOAD_FALSE, dest, 0, 0);
            }
            Literal::Number(number) => {
                let small = *number >= i32::MIN as f64
                    && *number <= i32::MAX as f64
                    && number.fract() == 0.0
                    && !(*number == 0.0 && number.is_sign_negative());
                if small {
                    self.emit_imm(op::LOAD_IMM, dest, 0, 0, (*number as i32) as u32);
                } else {
                    let index = self.intern_number(*number);
                    self.emit_imm(op::LOAD_CONST, dest, 0, 0, index);
                }
            }
            Literal::Str(units) => {
                let index = self.intern_string(units);
                self.emit_imm(op::LOAD_CONST, dest, 0, 0, index);
            }
            Literal::BigInt(value) => {
                let index = self.intern_bigint(value);
                self.emit_imm(op::LOAD_CONST, dest, 0, 0, index);
            }
            Literal::RegExp { pattern, flags } => {
                let mark = self.next_reg;
                let pattern_reg = self.alloc()?;
                let pattern_index = self.intern_string(pattern);
                self.emit_imm(op::LOAD_CONST, pattern_reg, 0, 0, pattern_index);
                let flags_reg = self.alloc()?;
                let flags_index = self.intern_string(flags);
                self.emit_imm(op::LOAD_CONST, flags_reg, 0, 0, flags_index);
                self.emit(op::NEW_REGEXP, dest, pattern_reg, flags_reg);
                self.next_reg = mark;
            }
        }
        Ok(())
    }

    /// Compile `expr` directly into the already-reserved register `dest` when
    /// it is a simple load, so call blocks and literals avoid a temp register
    /// and a following `MOVE`.
    fn compile_expr_to(&mut self, expr: &Expr, dest: u8) -> Result<(), JsError> {
        let mark = self.next_reg;
        if !self.compile_expr_into(expr, dest)? {
            let value = self.compile_expr(expr)?;
            self.emit(op::MOVE, dest, value, 0);
        }
        self.next_reg = mark;
        Ok(())
    }

    fn compile_expr_into(&mut self, expr: &Expr, dest: u8) -> Result<bool, JsError> {
        match &expr.kind {
            ExprKind::Paren(inner) => self.compile_expr_into(inner, dest),
            ExprKind::Ident(atom) => {
                match self.resolve_local(*atom) {
                    Some(binding) => self.emit_load_binding(*atom, binding, dest),
                    None => self.emit_load_global(dest, *atom),
                }
                Ok(true)
            }
            ExprKind::Literal(literal) => {
                self.compile_literal_into(literal, dest)?;
                Ok(true)
            }
            ExprKind::This => {
                self.needs_this = true;
                self.emit(op::LOAD_THIS, dest, 0, 0);
                Ok(true)
            }
            ExprKind::MetaProperty { meta, property } => {
                self.emit_meta_property(*meta, *property, dest)?;
                Ok(true)
            }
            _ => Ok(false),
        }
    }

    fn mark_super_env(&mut self) {
        // `super` resolves the running method's FunctionEnv home object and
        // this binding, so the frame must create one instead of rewriting
        // `this` into a direct slot.
        self.needs_this = true;
        self.captured_this = true;
    }

    fn compile_tagged_template(
        &mut self,
        tag: &Expr,
        quasi: &syntax::ast::TemplateLiteral,
    ) -> Result<u8, JsError> {
        let direct_ident = match &tag.kind {
            ExprKind::Ident(atom) if self.dynamic_ident_target(*atom) => Some(*atom),
            _ => None,
        };
        let mut tag = tag;
        while let ExprKind::Paren(inner) = &tag.kind {
            tag = inner;
        }
        if matches!(&unwrap_paren_expr(tag).kind, ExprKind::Super)
            || matches!(
                &unwrap_paren_expr(tag).kind,
                ExprKind::Member(member) if matches!(member.object.kind, ExprKind::Super)
            )
        {
            return self.unsupported("tagged super template");
        }
        let substitutions = quasi.exprs.len();
        let argc = substitutions.saturating_add(1);
        if argc > 200 {
            return self.unsupported("calls with more than 200 arguments");
        }
        let dest = self.alloc()?;
        let base = self.next_reg;
        let block = self.alloc_range((2 + argc) as u16)?;
        let mark = self.next_reg;
        match &tag.kind {
            ExprKind::Member(member) if !member.optional => {
                self.compile_expr_to(&member.object, block + 1)?;
                match &member.property {
                    MemberProperty::Name(atom) => {
                        let site = self.alloc_member_site();
                        self.emit_imm(op::GET_PROP_NAME, block, block + 1, site, *atom);
                    }
                    MemberProperty::Computed(key) => {
                        let key_mark = self.next_reg;
                        let key = self.compile_expr(key)?;
                        self.emit(op::GET_PROP_COMPUTED, block, block + 1, key);
                        self.next_reg = key_mark;
                    }
                    MemberProperty::Private(atom) => {
                        self.emit_imm(op::GET_PRIVATE, block, block + 1, 0, *atom);
                    }
                }
            }
            _ => {
                if let Some(atom) = direct_ident {
                    self.emit_ident_call_target(atom, block);
                } else {
                    self.compile_expr_to(tag, block)?;
                    self.emit(op::LOAD_UNDEFINED, block + 1, 0, 0);
                }
            }
        }
        self.next_reg = mark;
        for (index, expr) in quasi.exprs.iter().enumerate() {
            let slot = block + 3 + index as u8;
            self.compile_expr_to(expr, slot)?;
        }
        self.next_reg = mark;
        let site = self.template_objects.len() as u32;
        self.template_objects.push(quasi.clone());
        self.emit_imm(op::TEMPLATE_OBJECT, block + 2, 0, 0, site);
        let call_site = self.alloc_call_site();
        self.emit_imm(op::CALL, dest, block, argc as u8, call_site);
        self.next_reg = base;
        Ok(dest)
    }

    fn compile_template(&mut self, template: &syntax::ast::TemplateLiteral) -> Result<u8, JsError> {
        let cooked = |index: usize| -> &[u16] {
            template
                .quasis
                .get(index)
                .and_then(|quasi| quasi.cooked.as_deref())
                .unwrap_or(&[])
        };
        if template.exprs.is_empty() {
            let dest = self.alloc()?;
            let index = self.intern_string(cooked(0));
            self.emit_imm(op::LOAD_CONST, dest, 0, 0, index);
            return Ok(dest);
        }
        let count = u16::try_from(template.exprs.len())
            .map_err(|_| unsupported_error("template literals with too many substitutions"))?;
        let dest = self.alloc()?;
        let base = self.next_reg;
        let substitutions = self.alloc_range(count)?;
        for (index, expr) in template.exprs.iter().enumerate() {
            let mark = self.next_reg;
            let value = self.compile_expr(expr)?;
            let slot = substitutions + index as u8;
            self.emit(op::MOVE, slot, value, 0);
            if index + 1 < template.exprs.len() {
                self.emit(op::TEMPLATE_SUB, slot, slot, 0);
            }
            self.next_reg = mark;
        }
        let site = self.templates.len() as u32;
        let quasis: Box<[JsString]> = (0..=template.exprs.len())
            .map(|index| JsString::from_utf16(cooked(index)))
            .collect();
        self.templates.push(quasis);
        self.emit_imm(op::TEMPLATE_JOIN, dest, substitutions, 0, site);
        self.next_reg = base;
        Ok(dest)
    }

    fn compile_unary(&mut self, unary: UnaryOp, operand: &Expr) -> Result<u8, JsError> {
        let dest = self.alloc()?;
        match unary {
            UnaryOp::Delete => {
                self.compile_delete(operand, dest)?;
                Ok(dest)
            }
            UnaryOp::Void => {
                let base = self.next_reg;
                let _ = self.compile_expr(operand)?;
                self.next_reg = base;
                self.emit(op::LOAD_UNDEFINED, dest, 0, 0);
                Ok(dest)
            }
            UnaryOp::Typeof => {
                let mut operand = operand;
                while let ExprKind::Paren(inner) = &operand.kind {
                    operand = inner;
                }
                if let ExprKind::Ident(atom) = &operand.kind
                    && self.resolve_local(*atom).is_none()
                {
                    let name = self.intern_name(*atom);
                    self.emit_imm(op::TYPEOF_NAME, dest, 0, 0, name);
                } else {
                    let base = self.next_reg;
                    let value = self.compile_expr(operand)?;
                    self.emit(op::TYPEOF, dest, value, 0);
                    self.next_reg = base;
                }
                Ok(dest)
            }
            UnaryOp::Plus => self.compile_unary_value(unary, operand, dest),
            UnaryOp::Minus => self.compile_unary_value(unary, operand, dest),
            UnaryOp::BitNot => self.compile_unary_value(unary, operand, dest),
            UnaryOp::Not => self.compile_unary_value(unary, operand, dest),
        }
    }

    fn compile_delete(&mut self, operand: &Expr, dest: u8) -> Result<(), JsError> {
        let mut operand = operand;
        while let ExprKind::Paren(inner) = &operand.kind {
            operand = inner;
        }
        let base = self.next_reg;
        let result = match &operand.kind {
            ExprKind::Ident(atom) => {
                if !self.has_with && self.resolve_local(*atom).is_some() {
                    self.emit(op::LOAD_FALSE, dest, 0, 0);
                } else {
                    let index = self.intern_global_name(*atom);
                    self.emit_imm(op::DELETE_IDENT, dest, 0, 0, index);
                }
                Ok(())
            }
            ExprKind::Member(member) => self.compile_delete_member(member, dest),
            _ => {
                let mark = self.next_reg;
                let _ = self.compile_expr(operand)?;
                self.next_reg = mark;
                self.emit(op::LOAD_TRUE, dest, 0, 0);
                Ok(())
            }
        };
        self.next_reg = base.max(self.locals_top);
        result
    }

    fn compile_delete_member(&mut self, member: &MemberExpr, dest: u8) -> Result<(), JsError> {
        if matches!(member.object.kind, ExprKind::Super) {
            if member.optional || chain_has_optional(&member.object) {
                return self.unsupported("optional chaining");
            }
            self.mark_super_env();
            let mark = self.next_reg;
            match &member.property {
                MemberProperty::Name(_) => {}
                MemberProperty::Computed(key) => {
                    self.emit(op::SUPER_THIS_CHECK, 0, 0, 0);
                    self.compile_expr(key)?;
                    self.emit(op::SUPER_DELETE, 0, 0, 0);
                    self.next_reg = mark.max(self.locals_top);
                    return Ok(());
                }
                MemberProperty::Private(_) => {
                    return self.unsupported("super private member");
                }
            }
            self.emit(op::SUPER_THIS_CHECK, 0, 0, 0);
            self.emit(op::SUPER_DELETE, 0, 0, 0);
            self.next_reg = mark.max(self.locals_top);
            return Ok(());
        }
        if member.optional || chain_has_optional(&member.object) {
            return self.compile_delete_optional_member(member, dest);
        }
        let mark = self.next_reg;
        let object = self.compile_expr(&member.object)?;
        match &member.property {
            MemberProperty::Name(atom) => {
                self.emit_imm(op::DELETE_PROP_NAME, dest, object, 0, *atom);
            }
            MemberProperty::Computed(key) => {
                let key = self.compile_expr(key)?;
                self.emit(op::DELETE_PROP_COMPUTED, dest, object, key);
            }
            MemberProperty::Private(_) => {
                return self.unsupported("private member access");
            }
        }
        self.next_reg = mark.max(self.locals_top);
        Ok(())
    }

    fn compile_delete_optional_member(
        &mut self,
        member: &MemberExpr,
        dest: u8,
    ) -> Result<(), JsError> {
        let base = self.next_reg;
        self.emit(op::LOAD_TRUE, dest, 0, 0);
        let mut skip_jumps = Vec::new();
        let object = self.compile_chain_node(&member.object, &mut skip_jumps)?;
        if member.optional {
            self.emit_chain_guard(object, &mut skip_jumps);
        }
        match &member.property {
            MemberProperty::Name(atom) => {
                self.emit_imm(op::DELETE_PROP_NAME, dest, object, 0, *atom);
            }
            MemberProperty::Computed(key) => {
                let key = self.compile_expr(key)?;
                self.emit(op::DELETE_PROP_COMPUTED, dest, object, key);
            }
            MemberProperty::Private(_) => {
                return self.unsupported("private member access");
            }
        }
        let end = self.here();
        for jump in skip_jumps {
            self.patch(jump, end);
        }
        self.next_reg = base.max(self.locals_top);
        Ok(())
    }

    fn compile_unary_value(
        &mut self,
        unary: UnaryOp,
        operand: &Expr,
        dest: u8,
    ) -> Result<u8, JsError> {
        let base = self.next_reg;
        let value = self.compile_expr(operand)?;
        let opcode = match unary {
            UnaryOp::Plus => op::PLUS,
            UnaryOp::Minus => op::NEG,
            UnaryOp::BitNot => op::BIT_NOT,
            UnaryOp::Not => op::NOT,
            UnaryOp::Delete | UnaryOp::Void | UnaryOp::Typeof => {
                return self.unsupported("this unary operator");
            }
        };
        self.emit(opcode, dest, value, 0);
        self.next_reg = base;
        Ok(dest)
    }

    fn compile_binary(
        &mut self,
        binary: BinaryOp,
        left: &Expr,
        right: &Expr,
    ) -> Result<u8, JsError> {
        let dest = self.alloc()?;
        let base = self.next_reg;
        let left = self.compile_expr(left)?;
        let right = self.compile_expr(right)?;
        self.emit(binary_opcode(binary), dest, left, right);
        self.next_reg = base;
        Ok(dest)
    }

    fn compile_logical(
        &mut self,
        logical: LogicalOp,
        left: &Expr,
        right: &Expr,
    ) -> Result<u8, JsError> {
        let dest = self.alloc()?;
        let base = self.next_reg;
        let left = self.compile_expr(left)?;
        self.emit(op::MOVE, dest, left, 0);
        self.next_reg = base;
        let branch = match logical {
            LogicalOp::And => self.emit_imm(op::JUMP_IF_FALSE, dest, 0, 0, 0),
            LogicalOp::Or => self.emit_imm(op::JUMP_IF_TRUE, dest, 0, 0, 0),
            LogicalOp::Nullish => self.emit_imm(op::JUMP_IF_NOT_NULLISH, dest, 0, 0, 0),
        };
        let right = self.compile_expr(right)?;
        self.emit(op::MOVE, dest, right, 0);
        self.next_reg = base;
        let end = self.here();
        self.patch(branch, end);
        Ok(dest)
    }

    fn compile_conditional(
        &mut self,
        test: &Expr,
        consequent: &Expr,
        alternate: &Expr,
    ) -> Result<u8, JsError> {
        let dest = self.alloc()?;
        let base = self.next_reg;
        let test = self.compile_expr(test)?;
        let branch = self.emit_imm(op::JUMP_IF_FALSE, test, 0, 0, 0);
        self.next_reg = base;
        let consequent = self.compile_expr(consequent)?;
        self.emit(op::MOVE, dest, consequent, 0);
        let skip = self.emit_imm(op::JUMP, 0, 0, 0, 0);
        self.next_reg = base;
        let alternate_at = self.here();
        self.patch(branch, alternate_at);
        let alternate = self.compile_expr(alternate)?;
        self.emit(op::MOVE, dest, alternate, 0);
        self.next_reg = base;
        let end = self.here();
        self.patch(skip, end);
        Ok(dest)
    }

    fn compile_assign(
        &mut self,
        assign: AssignOp,
        target: &Expr,
        value: &Expr,
    ) -> Result<u8, JsError> {
        self.compile_assign_inner(assign, target, value, false)
    }

    fn compile_assign_inner(
        &mut self,
        assign: AssignOp,
        target: &Expr,
        value: &Expr,
        discard: bool,
    ) -> Result<u8, JsError> {
        match &target.kind {
            ExprKind::Ident(atom) => {
                let dest = self.alloc()?;
                let base = self.next_reg;
                if self.dynamic_ident_target(*atom) {
                    self.compile_ident_assign_dynamic(*atom, assign, value, discard, dest)?;
                    self.next_reg = base;
                    return Ok(dest);
                }
                match self.resolve_local(*atom) {
                    Some(binding) => match assign {
                        AssignOp::Assign => {
                            let named = crate::function::is_anonymous_function_definition(value);
                            self.begin_named_class_initializer(*atom, value);
                            let value = self.compile_expr(value)?;
                            if named {
                                self.emit_set_function_name(value, *atom);
                            }
                            self.emit_store_binding(*atom, binding, value);
                            if !discard {
                                self.emit(op::MOVE, dest, value, 0);
                            }
                        }
                        AssignOp::AndAssign | AssignOp::OrAssign | AssignOp::NullishAssign => {
                            let old = self.alloc()?;
                            self.emit_load_binding(*atom, binding, old);
                            self.emit(op::MOVE, dest, old, 0);
                            let skip = self.emit_logical_skip(assign, old);
                            let named = crate::function::is_anonymous_function_definition(value);
                            self.begin_named_class_initializer(*atom, value);
                            let new_value = self.compile_expr(value)?;
                            if named {
                                self.emit_set_function_name(new_value, *atom);
                            }
                            self.emit_store_binding(*atom, binding, new_value);
                            self.emit(op::MOVE, dest, new_value, 0);
                            let end = self.here();
                            self.patch(skip, end);
                        }
                        _ => {
                            let old = self.alloc()?;
                            self.emit_load_binding(*atom, binding, old);
                            let value = self.compile_expr(value)?;
                            let binary = binary_opcode(crate::expr::compound_binary(assign));
                            self.emit(binary, dest, old, value);
                            self.emit_store_binding(*atom, binding, dest);
                        }
                    },
                    None => match assign {
                        AssignOp::Assign => {
                            let status = self.alloc()?;
                            let name = self.intern_global_name(*atom);
                            self.emit_imm(op::RESOLVE_GLOBAL_ASSIGN, status, 0, 0, name);
                            let named = crate::function::is_anonymous_function_definition(value);
                            self.begin_named_class_initializer(*atom, value);
                            let value = self.compile_expr(value)?;
                            if named {
                                self.emit_set_function_name(value, *atom);
                            }
                            self.emit_imm(op::STORE_GLOBAL_CHECKED, value, status, 0, name);
                            if !discard {
                                self.emit(op::MOVE, dest, value, 0);
                            }
                        }
                        AssignOp::AndAssign | AssignOp::OrAssign | AssignOp::NullishAssign => {
                            let old = self.alloc()?;
                            self.emit_load_global(old, *atom);
                            self.emit(op::MOVE, dest, old, 0);
                            let skip = self.emit_logical_skip(assign, old);
                            let named = crate::function::is_anonymous_function_definition(value);
                            self.begin_named_class_initializer(*atom, value);
                            let new_value = self.compile_expr(value)?;
                            if named {
                                self.emit_set_function_name(new_value, *atom);
                            }
                            self.emit_store_global(new_value, *atom);
                            self.emit(op::MOVE, dest, new_value, 0);
                            let end = self.here();
                            self.patch(skip, end);
                        }
                        _ => {
                            let old = self.alloc()?;
                            self.emit_load_global(old, *atom);
                            let value = self.compile_expr(value)?;
                            let binary = binary_opcode(crate::expr::compound_binary(assign));
                            self.emit(binary, dest, old, value);
                            self.emit_store_global(dest, *atom);
                        }
                    },
                }
                self.next_reg = base;
                Ok(dest)
            }
            ExprKind::Member(member) => self.compile_assign_member(assign, member, value, discard),
            ExprKind::Array(_) | ExprKind::Object(_) => {
                if assign != AssignOp::Assign {
                    return self.unsupported("destructuring assignment");
                }
                let dest = self.alloc()?;
                let base = self.next_reg;
                self.compile_expr_to(value, dest)?;
                self.compile_assignment_pattern(target, dest)?;
                self.next_reg = base;
                Ok(dest)
            }
            _ => self.unsupported("this assignment target"),
        }
    }

    fn compile_ident_assign_dynamic(
        &mut self,
        atom: crux::AtomId,
        assign: AssignOp,
        value: &Expr,
        discard: bool,
        dest: u8,
    ) -> Result<(), JsError> {
        match assign {
            AssignOp::Assign => {
                self.emit_resolve_ident_push(atom);
                let named = crate::function::is_anonymous_function_definition(value);
                self.begin_named_class_initializer(atom, value);
                let value = self.compile_expr(value)?;
                if named {
                    self.emit_set_function_name(value, atom);
                }
                self.emit(op::STORE_REF_POP, value, 0, 0);
                if !discard {
                    self.emit(op::MOVE, dest, value, 0);
                }
            }
            AssignOp::AndAssign | AssignOp::OrAssign | AssignOp::NullishAssign => {
                self.emit_resolve_ident_push(atom);
                let old = self.alloc()?;
                self.emit(op::GET_REF_VALUE, old, 0, 0);
                self.emit(op::MOVE, dest, old, 0);
                let skip = self.emit_logical_skip(assign, old);
                let named = crate::function::is_anonymous_function_definition(value);
                self.begin_named_class_initializer(atom, value);
                let new_value = self.compile_expr(value)?;
                if named {
                    self.emit_set_function_name(new_value, atom);
                }
                self.emit(op::STORE_REF_POP, new_value, 0, 0);
                self.emit(op::MOVE, dest, new_value, 0);
                let done = self.emit_imm(op::JUMP, 0, 0, 0, 0);
                let skip_at = self.here();
                self.patch(skip, skip_at);
                self.emit(op::POP_REF, 0, 0, 0);
                let end = self.here();
                self.patch(done, end);
            }
            _ => {
                self.emit_resolve_ident_push(atom);
                let old = self.alloc()?;
                self.emit(op::GET_REF_VALUE, old, 0, 0);
                let value = self.compile_expr(value)?;
                let binary = binary_opcode(crate::expr::compound_binary(assign));
                self.emit(binary, dest, old, value);
                self.emit(op::STORE_REF_POP, dest, 0, 0);
            }
        }
        Ok(())
    }

    fn compile_assign_member(
        &mut self,
        assign: AssignOp,
        member: &MemberExpr,
        value: &Expr,
        discard: bool,
    ) -> Result<u8, JsError> {
        if member.optional {
            return self.unsupported("optional chaining");
        }
        if matches!(member.object.kind, ExprKind::Super) {
            return self.compile_assign_super(assign, member, value, discard);
        }
        if matches!(assign, AssignOp::Assign)
            && self.is_function
            && !self.is_arrow
            && matches!(member.object.kind, ExprKind::This)
            && let MemberProperty::Name(name) = &member.property
        {
            let (count, names) = &mut self.this_writes;
            if *count < 4 {
                names[*count] = *name;
                *count += 1;
            }
        }
        let dest = self.alloc()?;
        let base = self.next_reg;
        let object = self.compile_expr(&member.object)?;
        let key = self.compile_key(member)?;
        match assign {
            AssignOp::Assign => {
                let value = self.compile_expr(value)?;
                self.emit_set(object, &key, value);
                if !discard {
                    self.emit(op::MOVE, dest, value, 0);
                }
            }
            AssignOp::AndAssign | AssignOp::OrAssign | AssignOp::NullishAssign => {
                if let Key::Computed(register) = &key {
                    self.emit(op::CHECK_PROP_KEY, object, *register, 0);
                }
                let old = self.alloc()?;
                self.emit_get(old, object, &key);
                self.emit(op::MOVE, dest, old, 0);
                let skip = self.emit_logical_skip(assign, old);
                let new_value = self.compile_expr(value)?;
                self.emit_set(object, &key, new_value);
                self.emit(op::MOVE, dest, new_value, 0);
                let end = self.here();
                self.patch(skip, end);
            }
            _ => {
                if let Key::Computed(register) = &key {
                    self.emit(op::CHECK_PROP_KEY, object, *register, 0);
                }
                let old = self.alloc()?;
                self.emit_get(old, object, &key);
                let value = self.compile_expr(value)?;
                let binary = binary_opcode(crate::expr::compound_binary(assign));
                self.emit(binary, dest, old, value);
                self.emit_set(object, &key, dest);
            }
        }
        self.next_reg = base;
        Ok(dest)
    }

    fn emit_logical_skip(&mut self, assign: AssignOp, value: u8) -> usize {
        match assign {
            AssignOp::AndAssign => self.emit_imm(op::JUMP_IF_FALSE, value, 0, 0, 0),
            AssignOp::OrAssign => self.emit_imm(op::JUMP_IF_TRUE, value, 0, 0, 0),
            AssignOp::NullishAssign => self.emit_imm(op::JUMP_IF_NOT_NULLISH, value, 0, 0, 0),
            _ => unreachable!("not a logical assignment"),
        }
    }

    fn compile_expr_discard(&mut self, expr: &Expr) -> Result<(), JsError> {
        let mut current = expr;
        loop {
            match &current.kind {
                ExprKind::Paren(inner) => current = inner,
                ExprKind::Update { op, target, .. } => {
                    self.compile_update(*op, true, target)?;
                    return Ok(());
                }
                ExprKind::Assign { op, target, value } => {
                    self.compile_assign_inner(*op, target, value, true)?;
                    return Ok(());
                }
                _ => {
                    self.compile_expr(current)?;
                    return Ok(());
                }
            }
        }
    }

    fn compile_update(
        &mut self,
        update: UpdateOp,
        prefix: bool,
        target: &Expr,
    ) -> Result<u8, JsError> {
        let opcode = match update {
            UpdateOp::Increment => op::INC,
            UpdateOp::Decrement => op::DEC,
        };
        match &target.kind {
            ExprKind::Ident(atom) => {
                let dest = self.alloc()?;
                let base = self.next_reg;
                if self.dynamic_ident_target(*atom) {
                    self.emit_resolve_ident_push(*atom);
                    if prefix {
                        self.emit(op::GET_REF_VALUE, dest, 0, 0);
                        self.emit(opcode, dest, 0, 0);
                        self.emit(op::STORE_REF_POP, dest, 0, 0);
                    } else {
                        let old = self.alloc()?;
                        self.emit(op::GET_REF_VALUE, old, 0, 0);
                        self.emit(op::TO_NUMERIC, dest, old, 0);
                        let next = self.alloc()?;
                        self.emit(op::MOVE, next, dest, 0);
                        self.emit(opcode, next, 0, 0);
                        self.emit(op::STORE_REF_POP, next, 0, 0);
                    }
                    self.next_reg = base;
                    return Ok(dest);
                }
                match self.resolve_local(*atom) {
                    Some(binding) => {
                        if prefix {
                            self.emit_load_binding(*atom, binding, dest);
                            self.emit(opcode, dest, 0, 0);
                            self.emit_store_binding(*atom, binding, dest);
                        } else {
                            let old = self.alloc()?;
                            self.emit_load_binding(*atom, binding, old);
                            self.emit(op::TO_NUMERIC, dest, old, 0);
                            let next = self.alloc()?;
                            self.emit(op::MOVE, next, dest, 0);
                            self.emit(opcode, next, 0, 0);
                            self.emit_store_binding(*atom, binding, next);
                        }
                    }
                    None => {
                        if prefix {
                            self.emit_load_global(dest, *atom);
                            self.emit(opcode, dest, 0, 0);
                            self.emit_store_global(dest, *atom);
                        } else {
                            let old = self.alloc()?;
                            self.emit_load_global(old, *atom);
                            self.emit(op::TO_NUMERIC, dest, old, 0);
                            let next = self.alloc()?;
                            self.emit(op::MOVE, next, dest, 0);
                            self.emit(opcode, next, 0, 0);
                            self.emit_store_global(next, *atom);
                        }
                    }
                }
                self.next_reg = base;
                Ok(dest)
            }
            ExprKind::Member(member) => {
                if member.optional {
                    return self.unsupported("optional chaining");
                }
                if matches!(member.object.kind, ExprKind::Super) {
                    return self.compile_update_super(update, prefix, member);
                }
                let dest = self.alloc()?;
                let base = self.next_reg;
                let object = self.compile_expr(&member.object)?;
                let key = self.compile_key(member)?;
                if let Key::Computed(register) = &key {
                    self.emit(op::CHECK_PROP_KEY, object, *register, 0);
                }
                if prefix {
                    self.emit_get(dest, object, &key);
                    self.emit(opcode, dest, 0, 0);
                    self.emit_set(object, &key, dest);
                } else {
                    let old = self.alloc()?;
                    self.emit_get(old, object, &key);
                    self.emit(op::TO_NUMERIC, dest, old, 0);
                    let next = self.alloc()?;
                    self.emit(op::MOVE, next, dest, 0);
                    self.emit(opcode, next, 0, 0);
                    self.emit_set(object, &key, next);
                }
                self.next_reg = base;
                Ok(dest)
            }
            _ => self.unsupported("this update target"),
        }
    }

    fn compile_optional_chain(&mut self, expr: &Expr) -> Result<u8, JsError> {
        let dest = self.alloc()?;
        let base = self.next_reg;
        self.emit(op::LOAD_UNDEFINED, dest, 0, 0);
        let mut skip_jumps = Vec::new();
        let value = self.compile_chain_node(expr, &mut skip_jumps)?;
        self.emit(op::MOVE, dest, value, 0);
        let end = self.here();
        for jump in skip_jumps {
            self.patch(jump, end);
        }
        self.next_reg = base.max(self.locals_top);
        Ok(dest)
    }

    fn emit_chain_guard(&mut self, value: u8, skip_jumps: &mut Vec<usize>) {
        let not_null = self.emit_imm(op::JUMP_IF_NOT_NULLISH, value, 0, 0, 0);
        let skip = self.emit_imm(op::JUMP, 0, 0, 0, 0);
        skip_jumps.push(skip);
        let here = self.here();
        self.patch(not_null, here);
    }

    fn compile_chain_node(
        &mut self,
        expr: &Expr,
        skip_jumps: &mut Vec<usize>,
    ) -> Result<u8, JsError> {
        match &expr.kind {
            ExprKind::Member(member) => {
                if matches!(member.object.kind, ExprKind::Super) {
                    return self.unsupported("`super`");
                }
                let object = self.compile_chain_node(&member.object, skip_jumps)?;
                if member.optional {
                    self.emit_chain_guard(object, skip_jumps);
                }
                let key = self.compile_key(member)?;
                let dest = self.alloc()?;
                let base = self.next_reg;
                self.emit_get(dest, object, &key);
                self.next_reg = base;
                Ok(dest)
            }
            ExprKind::Call(call) => {
                let has_spread = call
                    .args
                    .iter()
                    .any(|argument| matches!(argument, Argument::Spread(_)));
                let argc = call.args.len();
                if !has_spread && argc > 200 {
                    return self.unsupported("calls with more than 200 arguments");
                }
                let sync = self.script_sync_point(&call.callee);
                let direct_eval = is_direct_eval_call(call);
                let dest = self.alloc()?;
                let base = self.next_reg;
                let block = if has_spread {
                    self.alloc_range(3)?
                } else {
                    self.alloc_range(2 + argc as u16)?
                };
                match &call.callee.kind {
                    ExprKind::Member(member) if !matches!(member.object.kind, ExprKind::Super) => {
                        let this = self.compile_chain_node(&member.object, skip_jumps)?;
                        if member.optional {
                            self.emit_chain_guard(this, skip_jumps);
                        }
                        let key = self.compile_key(member)?;
                        let callee = self.alloc()?;
                        let callee_base = self.next_reg;
                        self.emit_get(callee, this, &key);
                        self.next_reg = callee_base;
                        if call.optional {
                            self.emit_chain_guard(callee, skip_jumps);
                        }
                        self.emit(op::MOVE, block, callee, 0);
                        self.emit(op::MOVE, block + 1, this, 0);
                    }
                    ExprKind::Ident(atom) if self.dynamic_ident_target(*atom) => {
                        self.emit_ident_call_target(*atom, block);
                        if call.optional {
                            self.emit_chain_guard(block, skip_jumps);
                        }
                    }
                    _ => {
                        if let ExprKind::Member(member) = &unwrap_paren_expr(&call.callee).kind
                            && !matches!(member.object.kind, ExprKind::Super)
                        {
                            self.compile_member_callee(member, block)?;
                            if call.optional {
                                self.emit_chain_guard(block, skip_jumps);
                            }
                        } else {
                            let callee = self.compile_chain_node(&call.callee, skip_jumps)?;
                            if call.optional {
                                self.emit_chain_guard(callee, skip_jumps);
                            }
                            self.emit(op::MOVE, block, callee, 0);
                            self.emit(op::LOAD_UNDEFINED, block + 1, 0, 0);
                        }
                    }
                }
                if has_spread {
                    self.compile_arguments_array(&call.args, block + 2)?;
                    if sync {
                        self.emit_script_flush();
                    }
                    if direct_eval {
                        self.emit(op::EVAL_CALL_SPREAD, dest, block, 0);
                    } else {
                        self.emit(op::CALL_SPREAD, dest, block, 0);
                    }
                    if sync {
                        self.emit_script_reload();
                    }
                } else {
                    for (index, argument) in call.args.iter().enumerate() {
                        let Argument::Expr(argument) = argument else {
                            return self.unsupported("spread arguments");
                        };
                        self.compile_expr_to(argument, block + 2 + index as u8)?;
                    }
                    if sync {
                        self.emit_script_flush();
                    }
                    if direct_eval {
                        self.emit(op::EVAL_CALL, dest, block, argc as u8);
                    } else {
                        let site = self.alloc_call_site();
                        self.emit_imm(op::CALL, dest, block, argc as u8, site);
                    }
                    if sync {
                        self.emit_script_reload();
                    }
                }
                self.next_reg = base.max(self.locals_top);
                Ok(dest)
            }
            _ => self.compile_expr(expr),
        }
    }

    fn compile_member(&mut self, member: &MemberExpr) -> Result<u8, JsError> {
        if member.optional {
            return self.unsupported("optional chaining");
        }
        if matches!(member.object.kind, ExprKind::Super) {
            return self.compile_super_member(member);
        }
        if let Some(slot) = self.builder.as_ref().map(|ctx| ctx.slot)
            && let MemberProperty::Name(atom) = &member.property
            && *atom == crux::string::length_atom()
            && let ExprKind::Ident(base_atom) = &member.object.kind
            && self.local_register(*base_atom) == Some(slot)
        {
            let dest = self.alloc()?;
            let base = self.next_reg;
            self.emit(op::BUILDER_LENGTH, dest, slot, 0);
            self.next_reg = base;
            return Ok(dest);
        }
        if let Some(dest) = self.try_literal_member_fold(member)? {
            return Ok(dest);
        }
        let dest = self.alloc()?;
        let base = self.next_reg;
        let object = self.compile_expr(&member.object)?;
        let key = self.compile_key(member)?;
        self.emit_get(dest, object, &key);
        self.next_reg = base;
        Ok(dest)
    }

    fn compile_super_member(&mut self, member: &MemberExpr) -> Result<u8, JsError> {
        if member.optional || chain_has_optional(&member.object) {
            return self.unsupported("optional chaining");
        }
        self.mark_super_env();
        let dest = self.alloc()?;
        let base = self.next_reg;
        match &member.property {
            MemberProperty::Name(atom) => {
                let base_reg = self.alloc()?;
                self.emit(op::SUPER_BASE, base_reg, 0, 0);
                self.emit_imm(op::SUPER_GET_NAME, dest, base_reg, 0, *atom);
            }
            MemberProperty::Computed(key) => {
                let base_reg = self.alloc()?;
                self.emit(op::SUPER_THIS_CHECK, 0, 0, 0);
                let key_reg = self.compile_expr(key)?;
                self.emit(op::SUPER_BASE, base_reg, 0, 0);
                self.emit(op::SUPER_GET_COMPUTED, dest, base_reg, key_reg);
            }
            MemberProperty::Private(_) => return self.unsupported("super private member"),
        }
        self.next_reg = base;
        Ok(dest)
    }

    fn compile_super_member_callee(
        &mut self,
        member: &MemberExpr,
        block: u8,
    ) -> Result<(), JsError> {
        if member.optional || chain_has_optional(&member.object) {
            return self.unsupported("optional chaining");
        }
        self.mark_super_env();
        let mark = self.next_reg;
        let base_reg = self.alloc()?;
        match &member.property {
            MemberProperty::Name(atom) => {
                self.emit(op::LOAD_THIS, block + 1, 0, 0);
                self.emit(op::SUPER_BASE, base_reg, 0, 0);
                self.emit_imm(op::SUPER_GET_NAME, block, base_reg, 0, *atom);
            }
            MemberProperty::Computed(key) => {
                self.emit(op::LOAD_THIS, block + 1, 0, 0);
                let key_reg = self.compile_expr(key)?;
                self.emit(op::SUPER_BASE, base_reg, 0, 0);
                self.emit(op::SUPER_GET_COMPUTED, block, base_reg, key_reg);
            }
            MemberProperty::Private(_) => return self.unsupported("super private member"),
        }
        self.next_reg = mark;
        Ok(())
    }

    fn convert_super_key(&mut self, key: &SuperKey) {
        if let SuperKey::Computed(register) = key {
            self.emit(op::TO_PROPERTY_KEY, *register, *register, 0);
        }
    }

    fn emit_super_get(&mut self, dest: u8, base_reg: u8, key: &SuperKey) {
        match key {
            SuperKey::Name(atom) => {
                self.emit_imm(op::SUPER_GET_NAME, dest, base_reg, 0, *atom);
            }
            SuperKey::Computed(register) => {
                self.emit(op::SUPER_GET_COMPUTED, dest, base_reg, *register);
            }
        }
    }

    fn emit_super_set(&mut self, base_reg: u8, key: &SuperKey, value: u8) {
        match key {
            SuperKey::Name(atom) => {
                self.emit_imm(op::SUPER_SET_NAME, base_reg, value, 0, *atom);
            }
            SuperKey::Computed(register) => {
                self.emit(op::SUPER_SET_COMPUTED, base_reg, *register, value);
            }
        }
    }

    fn compile_assign_super(
        &mut self,
        assign: AssignOp,
        member: &MemberExpr,
        value: &Expr,
        discard: bool,
    ) -> Result<u8, JsError> {
        if member.optional || chain_has_optional(&member.object) {
            return self.unsupported("optional chaining");
        }
        if matches!(&member.property, MemberProperty::Private(_)) {
            return self.unsupported("super private member");
        }
        self.mark_super_env();
        let dest = self.alloc()?;
        let base = self.next_reg;
        let base_reg = self.alloc()?;
        self.emit(op::SUPER_BASE, base_reg, 0, 0);
        let key = match &member.property {
            MemberProperty::Name(atom) => SuperKey::Name(*atom),
            MemberProperty::Computed(expr) => SuperKey::Computed(self.compile_expr(expr)?),
            MemberProperty::Private(_) => unreachable!("rejected above"),
        };
        match assign {
            AssignOp::Assign => {
                let value_reg = self.compile_expr(value)?;
                self.emit_super_set(base_reg, &key, value_reg);
                if !discard {
                    self.emit(op::MOVE, dest, value_reg, 0);
                }
            }
            AssignOp::AndAssign | AssignOp::OrAssign | AssignOp::NullishAssign => {
                self.convert_super_key(&key);
                let old = self.alloc()?;
                self.emit_super_get(old, base_reg, &key);
                self.emit(op::MOVE, dest, old, 0);
                let skip = self.emit_logical_skip(assign, old);
                let new_value = self.compile_expr(value)?;
                self.emit_super_set(base_reg, &key, new_value);
                self.emit(op::MOVE, dest, new_value, 0);
                let end = self.here();
                self.patch(skip, end);
            }
            _ => {
                self.convert_super_key(&key);
                let old = self.alloc()?;
                self.emit_super_get(old, base_reg, &key);
                let value_reg = self.compile_expr(value)?;
                let binary = binary_opcode(crate::expr::compound_binary(assign));
                self.emit(binary, dest, old, value_reg);
                self.emit_super_set(base_reg, &key, dest);
            }
        }
        self.next_reg = base;
        Ok(dest)
    }

    fn compile_update_super(
        &mut self,
        update: UpdateOp,
        prefix: bool,
        member: &MemberExpr,
    ) -> Result<u8, JsError> {
        if member.optional || chain_has_optional(&member.object) {
            return self.unsupported("optional chaining");
        }
        if matches!(&member.property, MemberProperty::Private(_)) {
            return self.unsupported("super private member");
        }
        self.mark_super_env();
        let opcode = match update {
            UpdateOp::Increment => op::INC,
            UpdateOp::Decrement => op::DEC,
        };
        let dest = self.alloc()?;
        let base = self.next_reg;
        let base_reg = self.alloc()?;
        self.emit(op::SUPER_BASE, base_reg, 0, 0);
        let key = match &member.property {
            MemberProperty::Name(atom) => SuperKey::Name(*atom),
            MemberProperty::Computed(expr) => {
                let register = self.compile_expr(expr)?;
                self.emit(op::TO_PROPERTY_KEY, register, register, 0);
                SuperKey::Computed(register)
            }
            MemberProperty::Private(_) => unreachable!("rejected above"),
        };
        let old = self.alloc()?;
        self.emit_super_get(old, base_reg, &key);
        self.emit(op::TO_NUMERIC, dest, old, 0);
        if prefix {
            self.emit(opcode, dest, 0, 0);
            self.emit_super_set(base_reg, &key, dest);
        } else {
            let next = self.alloc()?;
            self.emit(op::MOVE, next, dest, 0);
            self.emit(opcode, next, 0, 0);
            self.emit_super_set(base_reg, &key, next);
        }
        self.next_reg = base;
        Ok(dest)
    }

    fn compile_arguments_array(&mut self, args: &[Argument], dest: u8) -> Result<(), JsError> {
        self.emit(op::ARRAY_BEGIN, dest, 0, 0);
        let base = self.next_reg;
        for argument in args {
            let mark = self.next_reg;
            match argument {
                Argument::Expr(expr) => {
                    let value = self.compile_expr(expr)?;
                    self.emit(op::ARRAY_APPEND, dest, value, 0);
                }
                Argument::Spread(expr) => {
                    let value = self.compile_expr(expr)?;
                    self.emit(op::ARRAY_SPREAD, dest, value, 0);
                }
            }
            self.next_reg = mark.max(self.locals_top);
        }
        self.next_reg = base.max(self.locals_top);
        Ok(())
    }

    fn compile_super_call(&mut self, call: &syntax::ast::CallExpr) -> Result<u8, JsError> {
        self.mark_super_env();
        let sync = self.script_sync_point(&call.callee);
        let dest = self.alloc()?;
        let base = self.next_reg;
        let argc = call.args.len();
        if argc > 200 {
            return self.unsupported("calls with more than 200 arguments");
        }
        let block = self.alloc_range(1 + argc as u16)?;
        self.emit(op::SUPER_CTOR, block, 0, 0);
        for (index, argument) in call.args.iter().enumerate() {
            let Argument::Expr(argument) = argument else {
                return self.unsupported("spread arguments");
            };
            self.compile_expr_to(argument, block + 1 + index as u8)?;
        }
        if sync {
            self.emit_script_flush();
        }
        self.emit(op::SUPER_CALL, dest, block, argc as u8);
        if sync {
            self.emit_script_reload();
        }
        self.next_reg = base.max(self.locals_top);
        Ok(dest)
    }

    fn compile_super_spread_call(&mut self, call: &syntax::ast::CallExpr) -> Result<u8, JsError> {
        self.mark_super_env();
        let sync = self.script_sync_point(&call.callee);
        let dest = self.alloc()?;
        let base = self.next_reg;
        let block = self.alloc_range(2)?;
        self.emit(op::SUPER_CTOR, block, 0, 0);
        self.compile_arguments_array(&call.args, block + 1)?;
        if sync {
            self.emit_script_flush();
        }
        self.emit(op::SUPER_CALL_SPREAD, dest, block, 0);
        if sync {
            self.emit_script_reload();
        }
        self.next_reg = base.max(self.locals_top);
        Ok(dest)
    }

    fn compile_spread_call(&mut self, call: &syntax::ast::CallExpr) -> Result<u8, JsError> {
        if matches!(unwrap_paren_expr(&call.callee).kind, ExprKind::Super) {
            return self.compile_super_spread_call(call);
        }
        let direct_eval = is_direct_eval_call(call);
        let sync = self.script_sync_point(&call.callee);
        let dest = self.alloc()?;
        let base = self.next_reg;
        let block = self.alloc_range(3)?;
        match &call.callee.kind {
            ExprKind::Member(member) if matches!(member.object.kind, ExprKind::Super) => {
                self.compile_super_member_callee(member, block)?;
            }
            ExprKind::Member(member) => {
                self.compile_member_callee(member, block)?;
            }
            _ => {
                if let ExprKind::Ident(atom) = &call.callee.kind
                    && self.dynamic_ident_target(*atom)
                {
                    self.emit_ident_call_target(*atom, block);
                } else if let ExprKind::Member(member) = &unwrap_paren_expr(&call.callee).kind
                    && matches!(member.object.kind, ExprKind::Super)
                {
                    self.compile_super_member_callee(member, block)?;
                } else if let ExprKind::Member(member) = &unwrap_paren_expr(&call.callee).kind {
                    self.compile_member_callee(member, block)?;
                } else {
                    self.compile_expr_to(&call.callee, block)?;
                    self.emit(op::LOAD_UNDEFINED, block + 1, 0, 0);
                }
            }
        }
        self.compile_arguments_array(&call.args, block + 2)?;
        if sync {
            self.emit_script_flush();
        }
        if direct_eval {
            self.emit(op::EVAL_CALL_SPREAD, dest, block, 0);
        } else {
            self.emit(op::CALL_SPREAD, dest, block, 0);
        }
        if sync {
            self.emit_script_reload();
        }
        self.next_reg = base.max(self.locals_top);
        Ok(dest)
    }

    fn compile_member_callee(&mut self, member: &MemberExpr, block: u8) -> Result<(), JsError> {
        if member.optional {
            let object = self.compile_expr(&member.object)?;
            let not_null = self.emit_imm(op::JUMP_IF_NOT_NULLISH, object, 0, 0, 0);
            self.emit(op::LOAD_UNDEFINED, block, 0, 0);
            self.emit(op::LOAD_UNDEFINED, block + 1, 0, 0);
            let skip = self.emit_imm(op::JUMP, 0, 0, 0, 0);
            let here = self.here();
            self.patch(not_null, here);
            self.emit(op::MOVE, block + 1, object, 0);
            match &member.property {
                MemberProperty::Name(atom) => {
                    let site = self.alloc_member_site();
                    self.emit_imm(op::GET_PROP_NAME, block, block + 1, site, *atom);
                }
                MemberProperty::Computed(key) => {
                    let mark = self.next_reg;
                    let key = self.compile_expr(key)?;
                    self.emit(op::GET_INDEX, block, block + 1, key);
                    self.next_reg = mark;
                }
                MemberProperty::Private(atom) => {
                    self.emit_imm(op::GET_PRIVATE, block, block + 1, 0, *atom);
                }
            }
            let end = self.here();
            self.patch(skip, end);
            return Ok(());
        }
        self.compile_expr_to(&member.object, block + 1)?;
        match &member.property {
            MemberProperty::Name(atom) => {
                let site = self.alloc_member_site();
                self.emit_imm(op::GET_PROP_NAME, block, block + 1, site, *atom);
            }
            MemberProperty::Computed(key) => {
                let mark = self.next_reg;
                let key = self.compile_expr(key)?;
                self.emit(op::GET_INDEX, block, block + 1, key);
                self.next_reg = mark;
            }
            MemberProperty::Private(atom) => {
                self.emit_imm(op::GET_PRIVATE, block, block + 1, 0, *atom);
            }
        }
        Ok(())
    }

    fn compile_call(&mut self, call: &syntax::ast::CallExpr) -> Result<u8, JsError> {
        if call.optional {
            return self.unsupported("optional calls");
        }
        if matches!(unwrap_paren_expr(&call.callee).kind, ExprKind::Super) {
            if call
                .args
                .iter()
                .any(|argument| matches!(argument, Argument::Spread(_)))
            {
                return self.compile_spread_call(call);
            }
            return self.compile_super_call(call);
        }
        if call
            .args
            .iter()
            .any(|argument| matches!(argument, Argument::Spread(_)))
        {
            return self.compile_spread_call(call);
        }
        let sync = self.script_sync_point(&call.callee);
        let direct_eval = is_direct_eval_call(call);
        let dest = self.alloc()?;
        let base = self.next_reg;
        let argc = call.args.len();
        if argc > 200 {
            return self.unsupported("calls with more than 200 arguments");
        }
        let block = self.alloc_range(2 + argc as u16)?;
        let mut intrinsic = None;
        let mut apply_kind = None;
        match &call.callee.kind {
            ExprKind::Member(member)
                if !member.optional && matches!(member.object.kind, ExprKind::Super) =>
            {
                self.compile_super_member_callee(member, block)?;
            }
            ExprKind::Member(member) if !member.optional => {
                self.compile_expr_to(&member.object, block + 1)?;
                match &member.property {
                    MemberProperty::Name(atom) => {
                        let site = self.alloc_member_site();
                        self.emit_imm(op::GET_PROP_NAME, block, block + 1, site, *atom);
                        let property = crux::lookup(*atom);
                        if property == JsString::from_utf8("apply") {
                            apply_kind = Some(crate::ir::ApplyKind::Apply);
                        } else if property == JsString::from_utf8("call") {
                            apply_kind = Some(crate::ir::ApplyKind::Call);
                        } else {
                            intrinsic = intrinsic_for_call(*atom, argc);
                        }
                    }
                    MemberProperty::Computed(key) => {
                        let mark = self.next_reg;
                        let key = self.compile_expr(key)?;
                        self.emit(op::GET_INDEX, block, block + 1, key);
                        self.next_reg = mark;
                    }
                    MemberProperty::Private(atom) => {
                        self.emit_imm(op::GET_PRIVATE, block, block + 1, 0, *atom);
                    }
                }
            }
            ExprKind::Ident(atom) if self.dynamic_ident_target(*atom) => {
                self.emit_ident_call_target(*atom, block);
            }
            _ => {
                let unwrapped = unwrap_paren_expr(&call.callee);
                if let ExprKind::Member(member) = &unwrapped.kind
                    && matches!(member.object.kind, ExprKind::Super)
                {
                    self.compile_super_member_callee(member, block)?;
                } else if let ExprKind::Member(member) = &unwrapped.kind {
                    self.compile_member_callee(member, block)?;
                } else {
                    self.compile_expr_to(&call.callee, block)?;
                    self.emit(op::LOAD_UNDEFINED, block + 1, 0, 0);
                }
            }
        }
        for (index, argument) in call.args.iter().enumerate() {
            let Argument::Expr(argument) = argument else {
                return self.unsupported("spread arguments");
            };
            self.compile_expr_to(argument, block + 2 + index as u8)?;
        }
        if direct_eval {
            if sync {
                self.emit_script_flush();
            }
            self.emit(op::EVAL_CALL, dest, block, argc as u8);
            if sync {
                self.emit_script_reload();
            }
        } else if let Some(kind) = apply_kind {
            if sync {
                self.emit_script_flush();
            }
            let site = self.alloc_call_site();
            let opcode = match kind {
                crate::ir::ApplyKind::Apply => op::CALL_APPLY,
                crate::ir::ApplyKind::Call => op::CALL_CALL,
            };
            self.emit_imm(opcode, dest, block, argc as u8, site);
            if sync {
                self.emit_script_reload();
            }
        } else if let Some(intrinsic) = intrinsic
            && (!sync || self.script_flushes.len() < usize::from(u16::MAX))
        {
            let site = self.alloc_call_site();
            let mut imm = intrinsic as u32 | (site << 8);
            if sync {
                let pairs = self.script_flush_pairs();
                let table = self.intern_script_flush(pairs);
                imm |= (table + 1) << 16;
            }
            self.emit_imm(op::CALL_INTRINSIC, dest, block, argc as u8, imm);
        } else {
            if sync {
                self.emit_script_flush();
            }
            let site = self.alloc_call_site();
            self.emit_imm(op::CALL, dest, block, argc as u8, site);
            if sync {
                self.emit_script_reload();
            }
        }
        self.next_reg = base;
        Ok(dest)
    }

    fn compile_new(&mut self, new: &syntax::ast::NewExpr) -> Result<u8, JsError> {
        if new
            .args
            .iter()
            .any(|argument| matches!(argument, Argument::Spread(_)))
        {
            return self.compile_spread_new(new);
        }
        let sync = self.script_sync_point(&new.callee);
        let argc = new.args.len();
        if argc > 200 {
            return self.unsupported("calls with more than 200 arguments");
        }
        let dest = self.alloc()?;
        let base = self.next_reg;
        let block = self.alloc_range(1 + argc as u16)?;
        self.compile_expr_to(&new.callee, block)?;
        for (index, argument) in new.args.iter().enumerate() {
            let Argument::Expr(argument) = argument else {
                return self.unsupported("spread arguments");
            };
            self.compile_expr_to(argument, block + 1 + index as u8)?;
        }
        if sync {
            self.emit_script_flush();
        }
        let site = self.alloc_call_site();
        self.emit_imm(op::NEW, dest, block, argc as u8, site);
        if sync {
            self.emit_script_reload();
        }
        self.next_reg = base;
        Ok(dest)
    }

    fn compile_spread_new(&mut self, new: &syntax::ast::NewExpr) -> Result<u8, JsError> {
        let sync = self.script_sync_point(&new.callee);
        let dest = self.alloc()?;
        let base = self.next_reg;
        let callee = self.alloc()?;
        self.compile_expr_to(&new.callee, callee)?;
        let arguments = self.alloc()?;
        self.compile_arguments_array(&new.args, arguments)?;
        if sync {
            self.emit_script_flush();
        }
        self.emit(op::NEW_SPREAD, dest, callee, arguments);
        if sync {
            self.emit_script_reload();
        }
        self.next_reg = base.max(self.locals_top);
        Ok(dest)
    }

    fn compile_array(&mut self, literal: &syntax::ast::ArrayLiteral) -> Result<u8, JsError> {
        let count = literal.elements.len();
        let fast = count <= 255
            && literal
                .elements
                .iter()
                .all(|element| matches!(element, ArrayElement::Expr(_)));
        if !fast {
            let dest = self.alloc()?;
            let base = self.next_reg;
            self.emit(op::ARRAY_BEGIN, dest, 0, 0);
            for element in &literal.elements {
                let mark = self.next_reg;
                match element {
                    ArrayElement::Hole => {
                        self.emit(op::ARRAY_HOLE, dest, 0, 0);
                    }
                    ArrayElement::Expr(expr) => {
                        let value = self.compile_expr(expr)?;
                        self.emit(op::ARRAY_APPEND, dest, value, 0);
                    }
                    ArrayElement::Spread(expr) => {
                        let value = self.compile_expr(expr)?;
                        self.emit(op::ARRAY_SPREAD, dest, value, 0);
                    }
                }
                self.next_reg = mark.max(self.locals_top);
            }
            self.next_reg = base.max(self.locals_top);
            return Ok(dest);
        }
        let dest = self.alloc()?;
        let base = self.next_reg;
        let elements = self.alloc_range(count as u16)?;
        for (index, element) in literal.elements.iter().enumerate() {
            let ArrayElement::Expr(expr) = element else {
                unreachable!("fast array literal has no holes or spread");
            };
            self.compile_expr_to(expr, elements + index as u8)?;
        }
        self.emit(op::NEW_ARRAY, dest, elements, count as u8);
        self.next_reg = base;
        Ok(dest)
    }

    fn try_literal_member_fold(&mut self, member: &MemberExpr) -> Result<Option<u8>, JsError> {
        if matches!(member.object.kind, ExprKind::Super) {
            return Ok(None);
        }
        let MemberProperty::Name(prop) = &member.property else {
            return Ok(None);
        };
        let mut object = &member.object;
        while let ExprKind::Paren(inner) = &object.kind {
            object = inner;
        }
        match &object.kind {
            ExprKind::Array(literal) => {
                if *prop != literal_length_atom()
                    || literal
                        .elements
                        .iter()
                        .any(|element| matches!(element, ArrayElement::Spread(_)))
                {
                    return Ok(None);
                }
                let dest = self.alloc()?;
                let base = self.next_reg;
                for element in &literal.elements {
                    if let ArrayElement::Expr(expr) = element {
                        let mark = self.next_reg;
                        self.compile_expr_discard(expr)?;
                        self.next_reg = mark;
                    }
                }
                self.emit_imm(
                    op::LOAD_IMM,
                    dest,
                    0,
                    0,
                    (literal.elements.len() as i32) as u32,
                );
                self.next_reg = base;
                Ok(Some(dest))
            }
            ExprKind::Object(literal) => {
                let mut kept = None;
                for (index, property) in literal.props.iter().enumerate() {
                    let ObjectProperty::Init { key, .. } = property else {
                        return Ok(None);
                    };
                    let Some(id) = static_property_atom(key)? else {
                        return Ok(None);
                    };
                    if id == crux::proto_atom() {
                        return Ok(None);
                    }
                    if id == *prop {
                        kept = Some(index);
                    }
                }
                let Some(kept) = kept else {
                    return Ok(None);
                };
                let ObjectProperty::Init { value, .. } = &literal.props[kept] else {
                    return Ok(None);
                };
                if crate::function::is_anonymous_function_definition(value) {
                    return Ok(None);
                }
                let dest = self.alloc()?;
                let base = self.next_reg;
                for (index, property) in literal.props.iter().enumerate() {
                    let ObjectProperty::Init { value, .. } = property else {
                        return Ok(None);
                    };
                    let mark = self.next_reg;
                    if index == kept {
                        let value = self.compile_expr(value)?;
                        self.emit(op::MOVE, dest, value, 0);
                    } else {
                        self.compile_expr_discard(value)?;
                    }
                    self.next_reg = mark;
                }
                self.next_reg = base;
                Ok(Some(dest))
            }
            _ => Ok(None),
        }
    }

    fn compile_class_function_template(
        &mut self,
        source: FunctionSource,
        creation: FunctionCreation,
        derived_constructor: bool,
    ) -> Result<usize, JsError> {
        let saved = self.strict;
        self.strict = true;
        let result = self.compile_function_template(source, creation, derived_constructor);
        self.strict = saved;
        result
    }

    fn compile_class(&mut self, class: &Class) -> Result<u8, JsError> {
        if self.is_function && class_has_decorators(class) {
            // Decorator expressions are evaluated by the legacy AST evaluator
            // against the running ExecutionContext's lexical environment, so
            // the enclosing function must carry a FunctionEnv for `this`,
            // `new.target`, and `super` and keep `this` out of a direct slot.
            self.needs_this = true;
            self.captured_this = true;
        }
        let binding = self.pending_class_name.take().or(class.name);
        let has_heritage = class.heritage.is_some();

        let mut templates = Vec::with_capacity(class.elements.len());
        for element in &class.elements {
            let template = match element {
                ClassElement::Method {
                    is_static,
                    name,
                    function,
                    ..
                } => {
                    let derived_constructor =
                        !*is_static && has_heritage && is_class_constructor_element(name, function);
                    Some(self.compile_class_function_template(
                        FunctionSource::Ordinary(function.clone()),
                        FunctionCreation::Method,
                        derived_constructor,
                    )?)
                }
                ClassElement::Get { body, span, .. } => {
                    Some(self.compile_class_function_template(
                        FunctionSource::Accessor {
                            params: Vec::new(),
                            body: body.clone(),
                            span: *span,
                        },
                        FunctionCreation::Accessor,
                        false,
                    )?)
                }
                ClassElement::Set {
                    param,
                    init,
                    body,
                    span,
                    ..
                } => {
                    let element = BindingElement {
                        pattern: param.clone(),
                        init: init.clone(),
                        rest: false,
                        span: body.span,
                    };
                    Some(self.compile_class_function_template(
                        FunctionSource::Accessor {
                            params: vec![element],
                            body: body.clone(),
                            span: *span,
                        },
                        FunctionCreation::Accessor,
                        false,
                    )?)
                }
                // A field initializer and a static block are zero-argument strict
                // methods: `{ return expr; }` for a field, the block itself for a
                // static block. A field with no initializer never consults the
                // factory, so its slot stays None (the vector remains aligned to
                // elements).
                ClassElement::Field { init, .. } => match init {
                    Some(init) => {
                        let function = Function {
                            span: init.span,
                            name: None,
                            params: Vec::new(),
                            body: syntax::ast::Block {
                                stmts: vec![Stmt {
                                    span: init.span,
                                    kind: StmtKind::Return(Some(init.clone())),
                                }],
                                span: init.span,
                            },
                            is_async: false,
                            is_generator: false,
                            statement_position: false,
                            labelled_item: false,
                        };
                        Some(self.compile_class_function_template(
                            FunctionSource::Ordinary(function),
                            FunctionCreation::Method,
                            false,
                        )?)
                    }
                    None => None,
                },
                ClassElement::StaticBlock(block) => {
                    let function = Function {
                        span: block.span,
                        name: None,
                        params: Vec::new(),
                        body: block.clone(),
                        is_async: false,
                        is_generator: false,
                        statement_position: false,
                        labelled_item: false,
                    };
                    Some(self.compile_class_function_template(
                        FunctionSource::Ordinary(function),
                        FunctionCreation::Method,
                        false,
                    )?)
                }
            };
            templates.push(template);
        }
        let default_constructor_function = Function {
            span: class.span,
            name: None,
            params: Vec::new(),
            body: syntax::ast::Block {
                stmts: Vec::new(),
                span: class.span,
            },
            is_async: false,
            is_generator: false,
            statement_position: false,
            labelled_item: false,
        };
        let default_constructor = self.compile_class_function_template(
            FunctionSource::Ordinary(default_constructor_function),
            FunctionCreation::Method,
            false,
        )?;

        let key_count = class
            .elements
            .iter()
            .filter(|element| crate::ir::has_computed_public_name(element))
            .count();
        let key_count = u8::try_from(key_count)
            .map_err(|_| unsupported_error("too many computed class element names"))?;
        let dest = self.alloc()?;
        let base = self.next_reg;
        let (heritage_proto_reg, heritage_super_reg) = if has_heritage {
            let regs = self.alloc_range(2)?;
            (regs, regs + 1)
        } else {
            (0, 0)
        };
        let key_base = if key_count > 0 {
            self.alloc_range(u16::from(key_count))?
        } else {
            0
        };
        let site_index = self.classes.len() as u32;
        self.classes.push(ClassSite {
            class: class.clone(),
            binding,
            elements: templates.into_boxed_slice(),
            default_constructor,
            key_base,
            key_count: u16::from(key_count),
            has_heritage,
            heritage_proto_reg,
            heritage_super_reg,
        });
        self.emit_imm(op::CLASS_BEGIN, 0, 0, 0, site_index);
        let saved_strict = self.strict;
        self.strict = true;
        // The class's own binding lives in the runtime class environment and
        // shadows any enclosing binding of the same name during heritage and
        // computed-key evaluation (spec 15.7.14 creates it uninitialized).
        let class_name_scope = if let Some(name) = class.name {
            let mut bindings = HashMap::new();
            bindings.insert(
                name,
                BindingRecord {
                    kind: BindingKind::Const,
                    storage: Storage::Env,
                },
            );
            self.scopes.push(Scope {
                kind: ScopeKind::Block,
                bindings,
                has_env: false,
            });
            true
        } else {
            false
        };
        if let Some(heritage) = &class.heritage {
            let mark = self.next_reg;
            let superclass = self.compile_expr(heritage)?;
            self.emit_imm(op::CLASS_HERITAGE, superclass, 0, 0, site_index);
            self.next_reg = mark;
        }
        let mut key_index = 0u8;
        for element in &class.elements {
            if let Some(expr) = crate::ir::computed_public_name(element) {
                let mark = self.next_reg;
                let value = self.compile_expr(expr)?;
                self.emit(op::TO_PROPERTY_KEY, value, value, 0);
                let slot = key_base + key_index;
                self.emit(op::MOVE, slot, value, 0);
                self.next_reg = mark;
                key_index += 1;
            }
        }
        if class_name_scope {
            self.scopes.pop();
        }
        self.strict = saved_strict;
        self.emit_imm(op::CLASS_FINISH, dest, 0, 0, site_index);
        self.next_reg = base.max(self.locals_top);
        Ok(dest)
    }

    fn compile_object(&mut self, literal: &syntax::ast::ObjectLiteral) -> Result<u8, JsError> {
        if let Some(names) = crate::ir::fast_object_names(literal)
            && names.len() <= 64
        {
            let count = names.len();
            let dest = self.alloc()?;
            let base = self.next_reg;
            let values = self.alloc_range(count as u16)?;
            for (index, property) in literal.props.iter().enumerate() {
                let ObjectProperty::Init { value, .. } = property else {
                    unreachable!("fast_object_names only passes Init props")
                };
                let mark = self.next_reg;
                let value = self.compile_expr(value)?;
                self.emit(op::MOVE, values + index as u8, value, 0);
                self.next_reg = mark;
            }
            let site = self.fast_objects.len() as u32;
            self.fast_objects.push(names);
            self.emit_imm(op::OBJECT_FAST, dest, values, count as u8, site);
            self.next_reg = base;
            return Ok(dest);
        }
        let dest = self.alloc()?;
        let base = self.next_reg;
        self.emit(op::NEW_OBJECT, dest, 0, 0);
        for property in &literal.props {
            match property {
                ObjectProperty::Init {
                    key,
                    value,
                    shorthand,
                } => {
                    let proto_setter = !shorthand
                        && match key {
                            PropertyName::Ident(atom) | PropertyName::Str(atom) => {
                                *atom == crux::proto_atom()
                            }
                            PropertyName::Number(_) | PropertyName::Computed(_) => false,
                        };
                    let mark = self.next_reg;
                    let (site_key, key_reg) = self.compile_object_site_key(key)?;
                    let named =
                        !proto_setter && crate::function::is_anonymous_function_definition(value);
                    if !proto_setter && let ObjectSiteKey::Atom(atom) = site_key {
                        self.begin_named_class_initializer(atom, value);
                    }
                    let value = self.compile_expr(value)?;
                    let kind = if proto_setter {
                        ObjectSiteKind::ProtoSetter
                    } else {
                        ObjectSiteKind::Data
                    };
                    let site = self.push_object_site(site_key, 0, kind, named);
                    self.emit_imm(op::OBJECT_DEFINE, dest, key_reg, value, site);
                    self.next_reg = mark;
                }
                ObjectProperty::Method { key, function } => {
                    let mark = self.next_reg;
                    let (site_key, key_reg) = self.compile_object_site_key(key)?;
                    let template = self.compile_function_template(
                        FunctionSource::Ordinary(function.clone()),
                        FunctionCreation::Method,
                        false,
                    )?;
                    let site =
                        self.push_object_site(site_key, template, ObjectSiteKind::Method, false);
                    self.emit_imm(op::OBJECT_DEFINE, dest, key_reg, 0, site);
                    self.next_reg = mark;
                }
                ObjectProperty::Get { key, body, span } => {
                    let mark = self.next_reg;
                    let (site_key, key_reg) = self.compile_object_site_key(key)?;
                    let template = self.compile_function_template(
                        FunctionSource::Accessor {
                            params: Vec::new(),
                            body: body.clone(),
                            span: *span,
                        },
                        FunctionCreation::Accessor,
                        false,
                    )?;
                    let site =
                        self.push_object_site(site_key, template, ObjectSiteKind::Get, false);
                    self.emit_imm(op::OBJECT_DEFINE, dest, key_reg, 0, site);
                    self.next_reg = mark;
                }
                ObjectProperty::Set {
                    key,
                    param,
                    init,
                    body,
                    span,
                } => {
                    let mark = self.next_reg;
                    let (site_key, key_reg) = self.compile_object_site_key(key)?;
                    let element = BindingElement {
                        pattern: param.clone(),
                        init: init.clone(),
                        rest: false,
                        span: body.span,
                    };
                    let template = self.compile_function_template(
                        FunctionSource::Accessor {
                            params: vec![element],
                            body: body.clone(),
                            span: *span,
                        },
                        FunctionCreation::Accessor,
                        false,
                    )?;
                    let site =
                        self.push_object_site(site_key, template, ObjectSiteKind::Set, false);
                    self.emit_imm(op::OBJECT_DEFINE, dest, key_reg, 0, site);
                    self.next_reg = mark;
                }
                ObjectProperty::Spread(expr) => {
                    let mark = self.next_reg;
                    let value = self.compile_expr(expr)?;
                    self.emit(op::OBJECT_SPREAD, dest, value, 0);
                    self.next_reg = mark;
                }
            }
        }
        self.next_reg = base;
        Ok(dest)
    }

    fn compile_object_site_key(
        &mut self,
        key: &PropertyName,
    ) -> Result<(ObjectSiteKey, u8), JsError> {
        match key {
            PropertyName::Ident(atom) | PropertyName::Str(atom) => {
                Ok((ObjectSiteKey::Atom(*atom), 0))
            }
            PropertyName::Number(number) => {
                let text = crux::convert::to_string(&Value::Number(*number))?;
                Ok((ObjectSiteKey::Atom(crux::intern(text.as_slice())), 0))
            }
            PropertyName::Computed(expr) => {
                let register = self.compile_expr(expr)?;
                self.emit(op::TO_PROPERTY_KEY, register, register, 0);
                Ok((ObjectSiteKey::Computed, register))
            }
        }
    }

    fn push_object_site(
        &mut self,
        key: ObjectSiteKey,
        template: usize,
        kind: ObjectSiteKind,
        named: bool,
    ) -> u32 {
        let index = self.object_sites.len() as u32;
        self.object_sites.push(ObjectSite {
            key,
            template,
            kind,
            named,
        });
        index
    }

    // ---- property-key plumbing ----

    fn compile_private_in(&mut self, name: crux::AtomId, object: &Expr) -> Result<u8, JsError> {
        let dest = self.alloc()?;
        let base = self.next_reg;
        let object = self.compile_expr(object)?;
        self.emit_imm(op::PRIVATE_IN, dest, object, 0, name);
        self.next_reg = base;
        Ok(dest)
    }

    fn compile_key(&mut self, member: &MemberExpr) -> Result<Key, JsError> {
        match &member.property {
            MemberProperty::Name(atom) => Ok(Key::Name(*atom)),
            MemberProperty::Computed(expr) => Ok(Key::Computed(self.compile_expr(expr)?)),
            MemberProperty::Private(atom) => Ok(Key::Private(*atom)),
        }
    }

    fn emit_get(&mut self, dest: u8, object: u8, key: &Key) {
        match key {
            Key::Name(atom) => {
                let site = self.alloc_member_site();
                self.emit_imm(op::GET_PROP_NAME, dest, object, site, *atom);
            }
            Key::Computed(register) => {
                self.emit(op::GET_INDEX, dest, object, *register);
            }
            Key::Private(atom) => {
                self.emit_imm(op::GET_PRIVATE, dest, object, 0, *atom);
            }
        }
    }

    fn emit_set(&mut self, object: u8, key: &Key, value: u8) {
        match key {
            Key::Name(atom) => {
                let site = self.alloc_member_site();
                self.emit_imm(op::SET_PROP_NAME, object, value, site, *atom);
            }
            Key::Computed(register) => {
                self.emit(op::SET_INDEX, object, *register, value);
            }
            Key::Private(atom) => {
                self.emit_imm(op::SET_PRIVATE, object, value, 0, *atom);
            }
        }
    }

    // ---- statements ----

    fn push_break_target(
        &mut self,
        unwind_len: usize,
        unlabeled: bool,
        labels: &[crux::AtomId],
    ) -> usize {
        let index = self.break_targets.len();
        self.break_targets.push(BreakTarget {
            jumps: Vec::new(),
            unwind_len,
            unlabeled,
            labels: labels.to_vec(),
        });
        index
    }

    fn push_continue_target(&mut self, unwind_len: usize, labels: &[crux::AtomId]) -> usize {
        let index = self.continue_targets.len();
        self.continue_targets.push(ContinueTarget {
            jumps: Vec::new(),
            unwind_len,
            labels: labels.to_vec(),
        });
        index
    }

    fn find_break_target(&self, label: Option<crux::AtomId>) -> Option<usize> {
        match label {
            None => self
                .break_targets
                .iter()
                .rposition(|target| target.unlabeled),
            Some(label) => self
                .break_targets
                .iter()
                .rposition(|target| target.labels.contains(&label)),
        }
    }

    fn find_continue_target(&self, label: Option<crux::AtomId>) -> Option<usize> {
        match label {
            None => self.continue_targets.len().checked_sub(1),
            Some(label) => self
                .continue_targets
                .iter()
                .rposition(|target| target.labels.contains(&label)),
        }
    }

    fn emit_unwind_to(&mut self, target_len: usize) -> Result<(), JsError> {
        let entries: Vec<UnwindEntry> = self
            .unwind
            .iter()
            .skip(target_len.min(self.unwind.len()))
            .rev()
            .copied()
            .collect();
        for entry in entries {
            match entry {
                UnwindEntry::Env => {
                    self.emit(op::EXIT_SCOPE, 0, 0, 0);
                }
                UnwindEntry::With => {
                    self.emit(op::LEAVE_WITH, 0, 0, 0);
                }
                UnwindEntry::ForOf => {
                    self.emit(op::FOR_OF_CLOSE, 0, 0, 0);
                }
                UnwindEntry::Try { finally } => {
                    self.emit(op::TRY_POP, 0, 0, 0);
                    if let Some(index) = finally {
                        self.compile_finally_inline(index)?;
                    }
                }
            }
        }
        Ok(())
    }

    fn compile_finally_inline(&mut self, index: u32) -> Result<(), JsError> {
        let Some(context) = self.finally_blocks.get(index as usize).cloned() else {
            return self.unsupported("finally block out of range");
        };
        let saved_unwind = std::mem::take(&mut self.unwind);
        let prefix_len = context.outer_unwind_len.min(saved_unwind.len());
        self.unwind = saved_unwind[..prefix_len].to_vec();
        let saved_scopes = if context.scope_len <= self.scopes.len() {
            self.scopes.split_off(context.scope_len)
        } else {
            Vec::new()
        };
        let saved_locals = self.locals_top;
        let saved_next = self.next_reg;
        let result = self.compile_block(&context.block);
        self.scopes.extend(saved_scopes);
        self.unwind = saved_unwind;
        self.locals_top = saved_locals;
        self.next_reg = saved_next.max(saved_locals);
        result
    }

    fn compile_finally_normal(&mut self, index: u32) -> Result<(), JsError> {
        if self.is_function {
            return self.compile_finally_inline(index);
        }
        let saved_locals = self.locals_top;
        let saved_next = self.next_reg;
        let temp = self.alloc_local()?;
        self.emit(op::MOVE, temp, 0, 0);
        let result = self.compile_finally_inline(index);
        self.emit(op::MOVE, 0, temp, 0);
        self.locals_top = saved_locals;
        self.next_reg = saved_next.max(saved_locals);
        result
    }

    fn emit_return(&mut self, value: u8) -> Result<(), JsError> {
        if self.unwind.is_empty() {
            self.emit(op::RETURN, value, 0, 0);
            return Ok(());
        }
        let saved_locals = self.locals_top;
        let temp = self.alloc_local()?;
        self.emit(op::MOVE, temp, value, 0);
        let mark = self.next_reg;
        let result = self.emit_unwind_to(0);
        self.next_reg = mark.max(self.locals_top);
        if result.is_ok() {
            self.emit(op::RETURN, temp, 0, 0);
        }
        self.locals_top = saved_locals;
        result
    }

    fn emit_break(&mut self, label: Option<crux::AtomId>) -> Result<(), JsError> {
        let Some(index) = self.find_break_target(label) else {
            return self.unsupported(if label.is_some() {
                "labelled `break`"
            } else {
                "`break`"
            });
        };
        let target_len = self.break_targets[index].unwind_len;
        let mark = self.next_reg;
        let result = self.emit_unwind_to(target_len);
        self.next_reg = mark.max(self.locals_top);
        result?;
        let at = self.emit_imm(op::JUMP, 0, 0, 0, 0);
        self.break_targets[index].jumps.push(at);
        Ok(())
    }

    fn emit_continue(&mut self, label: Option<crux::AtomId>) -> Result<(), JsError> {
        let Some(index) = self.find_continue_target(label) else {
            return self.unsupported(if label.is_some() {
                "labelled `continue`"
            } else {
                "`continue`"
            });
        };
        let target_len = self.continue_targets[index].unwind_len;
        let mark = self.next_reg;
        let result = self.emit_unwind_to(target_len);
        self.next_reg = mark.max(self.locals_top);
        result?;
        let at = self.emit_imm(op::JUMP, 0, 0, 0, 0);
        self.continue_targets[index].jumps.push(at);
        Ok(())
    }

    fn patch_loop_targets(&mut self, break_at: u32, continue_at: u32) {
        let break_target = self.break_targets.pop().expect("loop break target");
        for jump in break_target.jumps {
            self.patch(jump, break_at);
        }
        let continue_target = self.continue_targets.pop().expect("loop continue target");
        for jump in continue_target.jumps {
            self.patch(jump, continue_at);
        }
    }

    fn compile_labeled(&mut self, stmt: &Stmt) -> Result<(), JsError> {
        let mut labels = Vec::new();
        let mut inner = stmt;
        while let StmtKind::Labeled { label, body } = &inner.kind {
            labels.push(*label);
            inner = body;
        }
        match &inner.kind {
            StmtKind::For {
                init,
                test,
                update,
                body,
            } => {
                let mark = self.next_reg;
                let result = self.compile_for(
                    inner,
                    init.as_ref(),
                    test.as_ref(),
                    update.as_ref(),
                    body,
                    &labels,
                );
                self.next_reg = mark.max(self.locals_top);
                return result;
            }
            StmtKind::While { test, body } => {
                let mark = self.next_reg;
                let result = self.compile_while(inner, test, body, &labels);
                self.next_reg = mark.max(self.locals_top);
                return result;
            }
            StmtKind::DoWhile { body, test } => {
                let mark = self.next_reg;
                let result = self.compile_do_while(inner, body, test, &labels);
                self.next_reg = mark.max(self.locals_top);
                return result;
            }
            StmtKind::ForIn { left, right, body } => {
                let mark = self.next_reg;
                let guard = self.begin_loop_sync(inner);
                let result = self.compile_for_in(left, right, body, &labels);
                self.end_loop_sync(guard);
                self.next_reg = mark.max(self.locals_top);
                return result;
            }
            StmtKind::ForOf {
                left,
                right,
                body,
                is_await,
            } => {
                if *is_await {
                    return self.unsupported("`for await`");
                }
                let mark = self.next_reg;
                let guard = self.begin_loop_sync(inner);
                let result = self.compile_for_of(left, right, body, &labels);
                self.end_loop_sync(guard);
                self.next_reg = mark.max(self.locals_top);
                return result;
            }
            _ => {}
        }
        let unwind_len = self.unwind.len();
        self.push_break_target(unwind_len, false, &labels);
        let result = self.compile_stmt(inner);
        let end = self.here();
        let target = self.break_targets.pop().expect("label break target");
        for jump in target.jumps {
            self.patch(jump, end);
        }
        result
    }

    fn compile_stmt(&mut self, stmt: &Stmt) -> Result<(), JsError> {
        let mark = self.next_reg;
        let result = self.compile_stmt_inner(stmt);
        self.next_reg = mark.max(self.locals_top);
        result
    }

    fn compile_stmt_inner(&mut self, stmt: &Stmt) -> Result<(), JsError> {
        match &stmt.kind {
            StmtKind::Block(block) => self.compile_block(block),
            StmtKind::Empty => Ok(()),
            StmtKind::Expr(expr) => {
                if let Some(slot) = self.builder.as_ref().map(|ctx| ctx.slot)
                    && let Some((atom, value)) = builder_append_parts(expr)
                    && self.local_register(atom) == Some(slot)
                {
                    let mark = self.next_reg;
                    let value = self.compile_expr(value)?;
                    self.emit(op::BUILDER_APPEND, slot, value, 0);
                    self.next_reg = mark;
                    return Ok(());
                }
                let value = self.compile_expr(expr)?;
                if !self.is_function {
                    self.emit(op::MOVE, 0, value, 0);
                }
                Ok(())
            }
            StmtKind::If {
                test,
                consequent,
                alternate,
            } => self.compile_if(test, consequent, alternate.as_deref()),
            StmtKind::VarDecl { kind, decls } => self.compile_var_decl(*kind, decls),
            StmtKind::For {
                init,
                test,
                update,
                body,
            } => self.compile_for(
                stmt,
                init.as_ref(),
                test.as_ref(),
                update.as_ref(),
                body,
                &[],
            ),
            StmtKind::While { test, body } => self.compile_while(stmt, test, body, &[]),
            StmtKind::DoWhile { body, test } => self.compile_do_while(stmt, body, test, &[]),
            StmtKind::Throw(expr) => {
                let value = self.compile_expr(expr)?;
                self.emit(op::THROW, value, 0, 0);
                Ok(())
            }
            StmtKind::Return(expr) => {
                if !self.is_function {
                    return self.unsupported("`return` outside a function body");
                }
                let value = match expr {
                    Some(expr) => self.compile_expr(expr)?,
                    None => {
                        let temp = self.alloc()?;
                        self.emit(op::LOAD_UNDEFINED, temp, 0, 0);
                        temp
                    }
                };
                self.emit_return(value)?;
                Ok(())
            }
            StmtKind::FunctionDecl(f) => {
                let key = (f.span.start, f.span.end);
                let Some(target) = self.annex_b.get(&key).copied() else {
                    return Ok(());
                };
                if f.statement_position {
                    if f.is_async || f.is_generator {
                        return Ok(());
                    }
                    let template = self.compile_function_template(
                        FunctionSource::Ordinary(f.clone()),
                        FunctionCreation::Declaration,
                        false,
                    )?;
                    let name_atom = f.name.unwrap_or(target.atom);
                    let scope_index = self.scope_defs.len() as u32;
                    self.scope_defs.push(ScopeDef {
                        bindings: vec![EnvBindingDef {
                            name: name_atom,
                            mutable: true,
                            strict: false,
                        }],
                        catch_param: false,
                    });
                    self.scopes.push(Scope {
                        kind: ScopeKind::Block,
                        bindings: HashMap::new(),
                        has_env: true,
                    });
                    self.emit_imm(op::ENTER_SCOPE, 0, 0, 0, scope_index);
                    self.unwind.push(UnwindEntry::Env);
                    let mark = self.next_reg;
                    let temp = self.alloc()?;
                    self.emit_imm(op::MAKE_FUNCTION, temp, 0, 0, template as u32);
                    let name = self.intern_name(name_atom);
                    self.emit_imm(op::INIT_BINDING, temp, 0, 0, name);
                    let result = self.emit_annex_b_store(target, temp);
                    self.emit(op::EXIT_SCOPE, 0, 0, 0);
                    let popped = self.unwind.pop();
                    debug_assert_eq!(popped, Some(UnwindEntry::Env));
                    self.scopes.pop();
                    self.next_reg = mark.max(self.locals_top);
                    result
                } else {
                    let Some(atom) = f.name else {
                        return Ok(());
                    };
                    let Some(binding) = self.resolve_local(atom) else {
                        return Ok(());
                    };
                    let mark = self.next_reg;
                    let value = self.alloc()?;
                    self.emit_load_binding(atom, binding, value);
                    let result = self.emit_annex_b_store(target, value);
                    self.next_reg = mark.max(self.locals_top);
                    result
                }
            }
            StmtKind::ClassDecl(class) => {
                let value = self.compile_class(class)?;
                if let Some(name) = class.name {
                    match self.resolve_local(name) {
                        Some(binding) => self.emit_init_binding(name, binding, value),
                        None if self.at_script_top() => {
                            let index = self.intern_name(name);
                            self.emit_imm(op::INIT_BINDING, value, 0, 0, index);
                        }
                        None => {
                            return self.unsupported("a class declaration outside its scope");
                        }
                    }
                }
                Ok(())
            }
            StmtKind::Labeled { .. } => self.compile_labeled(stmt),
            StmtKind::Break(label) => self.emit_break(*label),
            StmtKind::Continue(label) => self.emit_continue(*label),
            StmtKind::ForIn { left, right, body } => {
                let guard = self.begin_loop_sync(stmt);
                let result = self.compile_for_in(left, right, body, &[]);
                self.end_loop_sync(guard);
                result
            }
            StmtKind::ForOf {
                left,
                right,
                body,
                is_await,
            } => {
                if *is_await {
                    return self.unsupported("`for await`");
                }
                let guard = self.begin_loop_sync(stmt);
                let result = self.compile_for_of(left, right, body, &[]);
                self.end_loop_sync(guard);
                result
            }
            StmtKind::Try {
                block,
                handler,
                finalizer,
            } => self.compile_try(block, handler.as_ref(), finalizer.as_ref()),
            StmtKind::Switch {
                discriminant,
                cases,
            } => self.compile_switch(discriminant, cases),
            StmtKind::With { object, body } => self.compile_with(object, body),
            StmtKind::UsingDecl { is_await, decls } => self.compile_using_decl(*is_await, decls),
            StmtKind::Debugger => Ok(()),
        }
    }

    fn compile_with(&mut self, object: &Expr, body: &Stmt) -> Result<(), JsError> {
        let mark = self.next_reg;
        let object = self.compile_expr(object)?;
        self.emit(op::ENTER_WITH, object, 0, 0);
        self.scopes.push(Scope {
            kind: ScopeKind::Block,
            bindings: HashMap::new(),
            has_env: true,
        });
        self.unwind.push(UnwindEntry::With);
        self.with_depth += 1;
        if !self.is_function {
            // WithStatement returns Completion(UpdateEmpty(body, undefined)).
            self.emit(op::LOAD_UNDEFINED, 0, 0, 0);
        }
        let result = self.compile_stmt(body);
        self.with_depth -= 1;
        result?;
        self.emit(op::LEAVE_WITH, 0, 0, 0);
        let popped = self.unwind.pop();
        debug_assert_eq!(popped, Some(UnwindEntry::With));
        self.scopes.pop();
        self.next_reg = mark.max(self.locals_top);
        Ok(())
    }

    fn compile_switch(
        &mut self,
        discriminant: &Expr,
        cases: &[syntax::ast::SwitchCase],
    ) -> Result<(), JsError> {
        let outer_locals = self.locals_top;
        let outer_next = self.next_reg;
        let discriminant_reg = self.compile_expr(discriminant)?;
        self.locals_top = self.locals_top.max(u16::from(discriminant_reg) + 1);
        self.next_reg = self.next_reg.max(self.locals_top);
        let stmts: Vec<&Stmt> = cases
            .iter()
            .flat_map(|case| case.consequent.iter())
            .collect();
        let mut scope = self.enter_lexical_scope(&stmts)?;
        scope.locals_mark = outer_locals;
        scope.next_mark = outer_next;
        let test_mark = self.next_reg.max(self.locals_top);
        self.next_reg = test_mark;
        let mut tests: Vec<(usize, usize)> = Vec::new();
        let mut default_index = None;
        for (index, case) in cases.iter().enumerate() {
            let Some(test) = &case.test else {
                if default_index.is_none() {
                    default_index = Some(index);
                }
                continue;
            };
            let test_expr_mark = self.next_reg;
            let test_reg = self.compile_expr(test)?;
            let compared = self.alloc()?;
            self.emit(op::STRICT_EQ, compared, discriminant_reg, test_reg);
            let branch = self.emit_imm(op::JUMP_IF_TRUE, compared, 0, 0, 0);
            tests.push((branch, index));
            self.next_reg = test_expr_mark.max(self.locals_top);
        }
        let no_match = self.emit_imm(op::JUMP, 0, 0, 0, 0);
        let break_unwind_len = self.unwind.len();
        self.push_break_target(break_unwind_len, true, &[]);
        let body_mark = test_mark.max(self.locals_top);
        self.next_reg = body_mark;
        for (index, case) in cases.iter().enumerate() {
            let entry = self.here();
            for &(branch, target_index) in &tests {
                if target_index == index {
                    self.patch(branch, entry);
                }
            }
            if default_index == Some(index) {
                self.patch(no_match, entry);
            }
            for stmt in &case.consequent {
                self.compile_stmt(stmt)?;
            }
            self.next_reg = body_mark.max(self.locals_top);
        }
        let end = self.here();
        if default_index.is_none() {
            self.patch(no_match, end);
        }
        let target = self.break_targets.pop().expect("switch break target");
        for jump in target.jumps {
            self.patch(jump, end);
        }
        self.leave_lexical_scope(scope);
        Ok(())
    }

    fn compile_try(
        &mut self,
        block: &syntax::ast::Block,
        handler: Option<&syntax::ast::CatchClause>,
        finalizer: Option<&syntax::ast::Block>,
    ) -> Result<(), JsError> {
        if handler.is_none() && finalizer.is_none() {
            return self.unsupported("try without catch");
        }
        let locals_mark = self.locals_top;
        let mark = self.next_reg.max(self.locals_top);
        self.next_reg = mark;
        let scope_len = self.scopes.len();
        let outer_unwind_len = self.unwind.len();
        let err_reg = self.alloc_local()?;
        let body_mark = self.next_reg.max(self.locals_top);
        let finally_index = match finalizer {
            Some(finalizer) => {
                let index = self.finally_blocks.len() as u32;
                self.finally_blocks.push(FinallyBlock {
                    block: finalizer.clone(),
                    scope_len,
                    outer_unwind_len,
                });
                Some(index)
            }
            None => None,
        };
        let push = if finally_index.is_some() && handler.is_none() {
            self.emit_imm(op::TRY_PUSH_FINALLY, err_reg, 0, 0, 0)
        } else {
            self.emit_imm(op::TRY_PUSH, err_reg, 0, 0, 0)
        };
        self.unwind.push(UnwindEntry::Try {
            finally: finally_index,
        });
        let body_result = self.compile_block(block);
        body_result?;
        self.emit(op::TRY_POP, 0, 0, 0);
        let popped = self.unwind.pop();
        debug_assert_eq!(
            popped,
            Some(UnwindEntry::Try {
                finally: finally_index
            })
        );
        if let Some(index) = finally_index {
            self.compile_finally_normal(index)?;
        }
        let try_done = self.emit_imm(op::JUMP, 0, 0, 0, 0);
        let mut end_jumps = vec![try_done];

        if let Some(handler) = handler {
            let catch_at = self.here();
            self.patch(push, catch_at);
            self.next_reg = body_mark;
            let catch_push = if finally_index.is_some() {
                let at = self.emit_imm(op::TRY_PUSH_FINALLY, err_reg, 0, 0, 0);
                self.unwind.push(UnwindEntry::Try {
                    finally: finally_index,
                });
                Some(at)
            } else {
                None
            };
            let param_scope = match &handler.param {
                Some(pattern) => Some(self.enter_catch_param_scope(pattern, &handler.body.stmts)?),
                None => None,
            };
            if let Some(pattern) = &handler.param {
                self.compile_binding_pattern(pattern, err_reg, BindingKind::Let)?;
            }
            let catch_mark = self.next_reg.max(self.locals_top);
            self.next_reg = catch_mark;
            let catch_result = self.compile_block(&handler.body);
            self.next_reg = catch_mark.max(self.locals_top);
            if let Some(scope) = param_scope {
                self.leave_lexical_scope(scope);
            }
            catch_result?;
            if catch_push.is_some() {
                self.emit(op::TRY_POP, 0, 0, 0);
                let popped = self.unwind.pop();
                debug_assert_eq!(
                    popped,
                    Some(UnwindEntry::Try {
                        finally: finally_index
                    })
                );
            }
            if let Some(index) = finally_index {
                self.compile_finally_normal(index)?;
            }
            if let Some(push_at) = catch_push {
                let catch_done = self.emit_imm(op::JUMP, 0, 0, 0, 0);
                end_jumps.push(catch_done);
                let throw_at = self.here();
                self.patch(push_at, throw_at);
                self.compile_finally_inline(
                    finally_index.expect("catch finally handler has a finalizer"),
                )?;
                self.emit(op::THROW, err_reg, 0, 0);
            }
        } else if let Some(index) = finally_index {
            let throw_at = self.here();
            self.patch(push, throw_at);
            self.compile_finally_inline(index)?;
            self.emit(op::THROW, err_reg, 0, 0);
        }

        let end = self.here();
        for jump in end_jumps {
            self.patch(jump, end);
        }
        self.locals_top = locals_mark;
        self.next_reg = mark.max(self.locals_top);
        Ok(())
    }

    fn enter_lexical_scope(&mut self, stmts: &[&Stmt]) -> Result<LexicalScope, JsError> {
        self.enter_lexical_scope_with(stmts, &[])
    }

    fn enter_catch_param_scope(
        &mut self,
        pattern: &BindingPattern,
        body_stmts: &[Stmt],
    ) -> Result<LexicalScope, JsError> {
        let locals_mark = self.locals_top;
        let next_mark = self.next_reg;
        let mut captured = HashSet::new();
        for stmt in body_stmts {
            walk_stmt(stmt, &mut captured, false);
        }
        walk_pattern_defaults(pattern, &mut captured, true);
        let mut atoms = Vec::new();
        pattern_atoms(pattern, &mut atoms);
        let mut unique = Vec::new();
        for atom in atoms {
            if !unique.contains(&atom) {
                unique.push(atom);
            }
        }
        let mut bindings = HashMap::new();
        let mut env_bindings = Vec::new();
        for atom in &unique {
            let storage = if self.force_env() || captured.contains(atom) {
                env_bindings.push(EnvBindingDef {
                    name: *atom,
                    mutable: true,
                    strict: false,
                });
                Storage::Env
            } else {
                Storage::Register(self.alloc_local()?)
            };
            bindings.insert(
                *atom,
                BindingRecord {
                    kind: BindingKind::Let,
                    storage,
                },
            );
        }
        let env_active = !env_bindings.is_empty() || self.force_env();
        self.scopes.push(Scope {
            kind: ScopeKind::Block,
            bindings,
            has_env: env_active,
        });
        if env_active {
            let scope_index = self.scope_defs.len() as u32;
            self.scope_defs.push(ScopeDef {
                bindings: env_bindings,
                catch_param: true,
            });
            self.emit_imm(op::ENTER_SCOPE, 0, 0, 0, scope_index);
            self.unwind.push(UnwindEntry::Env);
        }
        for atom in &unique {
            if let Some(binding) = self.resolve_local(*atom)
                && let Storage::Register(slot) = binding.storage
            {
                self.emit(op::INIT_TDZ, slot, 0, 0);
            }
        }
        Ok(LexicalScope {
            locals_mark,
            next_mark,
            env_active,
        })
    }

    fn enter_lexical_scope_with(
        &mut self,
        stmts: &[&Stmt],
        extra: &[(crux::AtomId, BindingKind)],
    ) -> Result<LexicalScope, JsError> {
        let locals_mark = self.locals_top;
        let next_mark = self.next_reg;
        let mut captured = HashSet::new();
        for stmt in stmts {
            walk_stmt(stmt, &mut captured, false);
        }

        struct Spec {
            atom: crux::AtomId,
            kind: BindingKind,
            function: Option<Function>,
        }
        let mut specs: Vec<Spec> = Vec::new();
        let mut spec_index: HashMap<crux::AtomId, usize> = HashMap::new();
        let mut upsert = |atom: crux::AtomId, kind: BindingKind, function: Option<Function>| {
            if let Some(&index) = spec_index.get(&atom) {
                if kind == BindingKind::Function {
                    specs[index].kind = BindingKind::Function;
                    specs[index].function = function;
                }
                return;
            }
            spec_index.insert(atom, specs.len());
            specs.push(Spec {
                atom,
                kind,
                function,
            });
        };
        for (atom, kind) in extra {
            upsert(*atom, *kind, None);
        }
        for stmt in stmts {
            match &stmt.kind {
                StmtKind::VarDecl { kind, decls } if *kind != VarDeclKind::Var => {
                    let binding_kind = lexical_decl_binding_kind(*kind);
                    for decl in decls {
                        let mut atoms = Vec::new();
                        pattern_atoms(&decl.pattern, &mut atoms);
                        for atom in atoms {
                            upsert(atom, binding_kind, None);
                        }
                    }
                }
                StmtKind::UsingDecl { decls, .. } => {
                    for decl in decls {
                        let mut atoms = Vec::new();
                        pattern_atoms(&decl.pattern, &mut atoms);
                        for atom in atoms {
                            upsert(atom, BindingKind::Const, None);
                        }
                    }
                }
                StmtKind::FunctionDecl(f) => {
                    if let Some(name) = f.name {
                        upsert(name, BindingKind::Function, Some(f.clone()));
                    }
                }
                StmtKind::ClassDecl(class) => {
                    if let Some(name) = class.name {
                        upsert(name, BindingKind::Let, None);
                    }
                }
                _ => {}
            }
        }
        let has_using = stmts.iter().any(|stmt| stmt_is_using(stmt));

        let mut bindings = HashMap::new();
        let mut env_bindings: Vec<EnvBindingDef> = Vec::new();
        for spec in &specs {
            let storage = if self.force_env() || captured.contains(&spec.atom) {
                if spec.kind == BindingKind::Const {
                    env_bindings.push(EnvBindingDef {
                        name: spec.atom,
                        mutable: false,
                        strict: true,
                    });
                } else {
                    env_bindings.push(EnvBindingDef {
                        name: spec.atom,
                        mutable: true,
                        strict: false,
                    });
                }
                Storage::Env
            } else {
                Storage::Register(self.alloc_local()?)
            };
            bindings.insert(
                spec.atom,
                BindingRecord {
                    kind: spec.kind,
                    storage,
                },
            );
        }

        let mut function_templates = HashMap::new();
        for spec in &specs {
            if let Some(function) = &spec.function {
                let template = self.compile_function_template(
                    FunctionSource::Ordinary(function.clone()),
                    FunctionCreation::Declaration,
                    false,
                )?;
                function_templates.insert(spec.atom, template);
            }
        }

        let env_active = !env_bindings.is_empty() || has_using || self.force_env();
        self.scopes.push(Scope {
            kind: ScopeKind::Block,
            bindings: bindings.clone(),
            has_env: env_active,
        });

        if env_active {
            let scope_index = self.scope_defs.len();
            self.scope_defs.push(ScopeDef {
                bindings: env_bindings,
                catch_param: false,
            });
            self.emit_imm(op::ENTER_SCOPE, 0, 0, 0, scope_index as u32);
            self.unwind.push(UnwindEntry::Env);
        }
        for spec in &specs {
            let binding = bindings[&spec.atom];
            if spec.kind.is_lexical()
                && let Storage::Register(slot) = binding.storage
            {
                self.emit(op::INIT_TDZ, slot, 0, 0);
            }
        }
        for spec in &specs {
            if spec.kind != BindingKind::Function {
                continue;
            }
            let Some(&template) = function_templates.get(&spec.atom) else {
                continue;
            };
            let binding = bindings[&spec.atom];
            match binding.storage {
                Storage::Register(slot) => {
                    self.emit_imm(op::MAKE_FUNCTION, slot, 0, 0, template as u32);
                }
                Storage::Env => {
                    let temp = self.alloc()?;
                    self.emit_imm(op::MAKE_FUNCTION, temp, 0, 0, template as u32);
                    let name = self.intern_name(spec.atom);
                    self.emit_imm(op::INIT_BINDING, temp, 0, 0, name);
                }
            }
        }
        Ok(LexicalScope {
            locals_mark,
            next_mark,
            env_active,
        })
    }

    fn leave_lexical_scope(&mut self, scope: LexicalScope) {
        if scope.env_active {
            self.emit(op::EXIT_SCOPE, 0, 0, 0);
            let popped = self.unwind.pop();
            debug_assert_eq!(popped, Some(UnwindEntry::Env));
        }
        self.scopes.pop();
        self.locals_top = scope.locals_mark;
        self.next_reg = scope.next_mark.max(scope.locals_mark).max(self.locals_top);
    }

    fn compile_block(&mut self, block: &syntax::ast::Block) -> Result<(), JsError> {
        let stmts: Vec<&Stmt> = block.stmts.iter().collect();
        let scope = self.enter_lexical_scope(&stmts)?;
        let temp_mark = self.next_reg;
        for stmt in &block.stmts {
            self.compile_stmt(stmt)?;
        }
        self.next_reg = temp_mark.max(self.locals_top);
        self.leave_lexical_scope(scope);
        Ok(())
    }

    fn compile_if(
        &mut self,
        test: &Expr,
        consequent: &Stmt,
        alternate: Option<&Stmt>,
    ) -> Result<(), JsError> {
        let mark = self.next_reg;
        let test = self.compile_expr(test)?;
        let branch = self.emit_imm(op::JUMP_IF_FALSE, test, 0, 0, 0);
        self.next_reg = mark.max(self.locals_top);
        self.compile_stmt(consequent)?;
        self.next_reg = mark.max(self.locals_top);
        match alternate {
            Some(alternate) => {
                let skip = self.emit_imm(op::JUMP, 0, 0, 0, 0);
                let alternate_at = self.here();
                self.patch(branch, alternate_at);
                self.compile_stmt(alternate)?;
                self.next_reg = mark.max(self.locals_top);
                let end = self.here();
                self.patch(skip, end);
            }
            None => {
                let end = self.here();
                self.patch(branch, end);
            }
        }
        Ok(())
    }

    fn compile_var_decl(
        &mut self,
        kind: VarDeclKind,
        decls: &[VarDeclarator],
    ) -> Result<(), JsError> {
        match kind {
            VarDeclKind::Using => return self.compile_using_decl(false, decls),
            VarDeclKind::AwaitUsing => return self.compile_using_decl(true, decls),
            _ => {}
        }
        for declarator in decls {
            let mark = self.next_reg;
            let simple_atom = match &declarator.pattern {
                BindingPattern::Ident(atom) => Some(*atom),
                _ => None,
            };
            match kind {
                VarDeclKind::Var => {
                    if let Some(init) = &declarator.init {
                        let named = simple_atom.is_some()
                            && crate::function::is_anonymous_function_definition(init);
                        if let Some(atom) = simple_atom {
                            self.begin_named_class_initializer(atom, init);
                        }
                        if let Some(atom) = simple_atom
                            && self.dynamic_ident_target(atom)
                        {
                            // spec 14.3.2: the identifier's binding resolves
                            // before the initializer runs, so a `with` object
                            // property deleted while it evaluates is recreated
                            // through the captured reference.
                            self.emit_resolve_ident_push(atom);
                            let value = self.compile_expr(init)?;
                            if named {
                                self.emit_set_function_name(value, atom);
                            }
                            self.emit(op::STORE_REF_POP, value, 0, 0);
                        } else {
                            let value = self.compile_expr(init)?;
                            if let Some(atom) = simple_atom {
                                if named {
                                    self.emit_set_function_name(value, atom);
                                }
                                self.bind_pattern_ident(atom, BindingKind::Var, value)?;
                            } else {
                                self.compile_binding_pattern(
                                    &declarator.pattern,
                                    value,
                                    BindingKind::Var,
                                )?;
                            }
                        }
                    }
                }
                VarDeclKind::Let | VarDeclKind::Const => {
                    let binding_kind = lexical_decl_binding_kind(kind);
                    let value = match &declarator.init {
                        Some(init) => {
                            let named = simple_atom.is_some()
                                && crate::function::is_anonymous_function_definition(init);
                            if let Some(atom) = simple_atom {
                                self.begin_named_class_initializer(atom, init);
                            }
                            let value = self.compile_expr(init)?;
                            if let Some(atom) = simple_atom
                                && named
                            {
                                self.emit_set_function_name(value, atom);
                            }
                            value
                        }
                        None => {
                            let temp = self.alloc()?;
                            self.emit(op::LOAD_UNDEFINED, temp, 0, 0);
                            temp
                        }
                    };
                    match &declarator.pattern {
                        BindingPattern::Ident(atom) => {
                            self.bind_pattern_ident(*atom, binding_kind, value)?;
                        }
                        pattern => {
                            self.compile_binding_pattern(pattern, value, binding_kind)?;
                        }
                    }
                }
                VarDeclKind::Using | VarDeclKind::AwaitUsing => unreachable!(),
            }
            self.next_reg = mark.max(self.locals_top);
        }
        Ok(())
    }

    fn compile_using_decl(
        &mut self,
        is_await: bool,
        decls: &[VarDeclarator],
    ) -> Result<(), JsError> {
        if is_await {
            return self.unsupported("`await using` declarations");
        }
        for declarator in decls {
            let mark = self.next_reg;
            let simple_atom = match &declarator.pattern {
                BindingPattern::Ident(atom) => Some(*atom),
                _ => None,
            };
            let value = match &declarator.init {
                Some(init) => {
                    let named = simple_atom.is_some()
                        && crate::function::is_anonymous_function_definition(init);
                    if let Some(atom) = simple_atom {
                        self.begin_named_class_initializer(atom, init);
                    }
                    let value = self.compile_expr(init)?;
                    if let Some(atom) = simple_atom
                        && named
                    {
                        self.emit_set_function_name(value, atom);
                    }
                    value
                }
                None => {
                    let temp = self.alloc()?;
                    self.emit(op::LOAD_UNDEFINED, temp, 0, 0);
                    temp
                }
            };
            self.emit(op::USING_INIT, value, 0, 0);
            match &declarator.pattern {
                BindingPattern::Ident(atom) => {
                    self.bind_pattern_ident(*atom, BindingKind::Const, value)?;
                }
                pattern => {
                    self.compile_binding_pattern(pattern, value, BindingKind::Const)?;
                }
            }
            self.next_reg = mark.max(self.locals_top);
        }
        Ok(())
    }

    fn bind_pattern_ident(
        &mut self,
        atom: crux::AtomId,
        kind: BindingKind,
        value: u8,
    ) -> Result<(), JsError> {
        match kind {
            BindingKind::Var => match self.resolve_local(atom) {
                Some(binding) => self.emit_store_binding(atom, binding, value),
                None => self.emit_store_global(value, atom),
            },
            BindingKind::Let | BindingKind::Const | BindingKind::Param => {
                match self.resolve_local(atom) {
                    Some(binding) => self.emit_init_binding(atom, binding, value),
                    None if self.at_script_top() => {
                        let name = self.intern_name(atom);
                        self.emit_imm(op::INIT_BINDING, value, 0, 0, name);
                    }
                    None => {
                        return self.unsupported("a lexical declaration outside its scope");
                    }
                }
            }
            BindingKind::Function => {
                return self.unsupported("a function declaration binding in a pattern");
            }
        }
        Ok(())
    }

    fn begin_named_class_initializer(&mut self, name: crux::AtomId, init: &Expr) {
        let mut init = init;
        while let ExprKind::Paren(inner) = &init.kind {
            init = inner;
        }
        if let ExprKind::Class(class) = &init.kind
            && class.name.is_none()
        {
            self.pending_class_name = Some(name);
        }
    }

    fn apply_default_to_value(
        &mut self,
        value: u8,
        init: &Expr,
        name: Option<crux::AtomId>,
    ) -> Result<(), JsError> {
        let undef = self.alloc()?;
        self.emit(op::LOAD_UNDEFINED, undef, 0, 0);
        let equal = self.alloc()?;
        self.emit(op::STRICT_EQ, equal, value, undef);
        let skip = self.emit_imm(op::JUMP_IF_FALSE, equal, 0, 0, 0);
        let mark = self.next_reg;
        if let Some(atom) = name {
            self.begin_named_class_initializer(atom, init);
        }
        let init_value = self.compile_expr(init)?;
        if let Some(atom) = name
            && crate::function::is_anonymous_function_definition(init)
        {
            self.emit_set_function_name(init_value, atom);
        }
        self.emit(op::MOVE, value, init_value, 0);
        self.next_reg = mark;
        let end = self.here();
        self.patch(skip, end);
        Ok(())
    }

    /// A variable-binding pattern's identifier resolves through the `with`
    /// chain before the element's value is read, so the captured reference
    /// (not a later resolution) receives the initialized value.
    fn binding_pattern_captures_ref(&self, kind: BindingKind, pattern: &BindingPattern) -> bool {
        kind == BindingKind::Var && self.has_with && matches!(pattern, BindingPattern::Ident(_))
    }

    fn compile_binding_element(
        &mut self,
        pattern: &BindingPattern,
        init: Option<&Expr>,
        value: u8,
        kind: BindingKind,
    ) -> Result<(), JsError> {
        if let Some(init) = init {
            let name = match pattern {
                BindingPattern::Ident(atom) => Some(*atom),
                _ => None,
            };
            self.apply_default_to_value(value, init, name)?;
        }
        self.compile_binding_pattern(pattern, value, kind)
    }

    fn compile_binding_pattern(
        &mut self,
        pattern: &BindingPattern,
        value: u8,
        kind: BindingKind,
    ) -> Result<(), JsError> {
        match pattern {
            BindingPattern::Ident(atom) => self.bind_pattern_ident(*atom, kind, value),
            BindingPattern::Object(props) => {
                self.compile_object_binding_pattern(props, value, kind)
            }
            BindingPattern::Array(elements) => {
                self.compile_array_binding_pattern(elements, value, kind)
            }
        }
    }

    fn compile_pattern_key(
        &mut self,
        key: &PropertyName,
        slot: Option<u8>,
    ) -> Result<Key, JsError> {
        match key {
            PropertyName::Ident(atom) | PropertyName::Str(atom) => {
                if let Some(slot) = slot {
                    let index = self.intern_name(*atom);
                    self.emit_imm(op::LOAD_CONST, slot, 0, 0, index);
                }
                Ok(Key::Name(*atom))
            }
            PropertyName::Number(number) => {
                let text = crux::convert::to_string(&Value::Number(*number))?;
                let atom = crux::intern(text.as_slice());
                if let Some(slot) = slot {
                    let index = self.intern_name(atom);
                    self.emit_imm(op::LOAD_CONST, slot, 0, 0, index);
                }
                Ok(Key::Name(atom))
            }
            PropertyName::Computed(expr) => {
                let register = self.compile_expr(expr)?;
                self.emit(op::TO_PROPERTY_KEY, register, register, 0);
                if let Some(slot) = slot {
                    self.emit(op::MOVE, slot, register, 0);
                }
                Ok(Key::Computed(register))
            }
        }
    }

    fn compile_object_binding_pattern(
        &mut self,
        props: &[ObjectBindingProperty],
        value: u8,
        kind: BindingKind,
    ) -> Result<(), JsError> {
        let base = self.next_reg;
        self.emit(op::REQUIRE_OBJECT, value, 0, 0);
        let has_rest = props
            .iter()
            .any(|prop| matches!(prop, ObjectBindingProperty::Rest(_)));
        let explicit = props
            .iter()
            .filter(|prop| matches!(prop, ObjectBindingProperty::Property { .. }))
            .count();
        if explicit > u8::MAX as usize {
            return self.unsupported("too many destructuring properties");
        }
        let key_slots = if has_rest && explicit > 0 {
            Some(self.alloc_range(explicit as u16)?)
        } else {
            None
        };
        let mut index = 0u8;
        let mut rest_element: Option<&BindingElement> = None;
        for prop in props {
            match prop {
                ObjectBindingProperty::Property { key, element, .. } => {
                    let mark = self.next_reg;
                    let key_slot = match key_slots {
                        Some(base_slot) => Some(base_slot.checked_add(index).ok_or_else(|| {
                            unsupported_error("too many destructuring properties")
                        })?),
                        None => None,
                    };
                    let compiled_key = self.compile_pattern_key(key, key_slot)?;
                    if self.binding_pattern_captures_ref(kind, &element.pattern) {
                        let BindingPattern::Ident(atom) = &element.pattern else {
                            unreachable!("captured binding pattern is an identifier")
                        };
                        let atom = *atom;
                        self.emit_resolve_ident_push(atom);
                        let temp = self.alloc()?;
                        self.emit_get(temp, value, &compiled_key);
                        if let Some(init) = &element.init {
                            self.apply_default_to_value(temp, init, Some(atom))?;
                        }
                        self.emit(op::STORE_REF_POP, temp, 0, 0);
                    } else {
                        let temp = self.alloc()?;
                        self.emit_get(temp, value, &compiled_key);
                        self.compile_binding_element(
                            &element.pattern,
                            element.init.as_ref(),
                            temp,
                            kind,
                        )?;
                    }
                    self.next_reg = mark.max(self.locals_top);
                    index += 1;
                }
                ObjectBindingProperty::Rest(element) => {
                    rest_element = Some(element);
                }
            }
        }
        if let Some(element) = rest_element {
            let keys_array = self.alloc()?;
            let (key_base, count) = match key_slots {
                Some(base_slot) => (base_slot, explicit as u8),
                None => (0, 0),
            };
            self.emit(op::NEW_ARRAY, keys_array, key_base, count);
            let capture_rest = self.binding_pattern_captures_ref(kind, &element.pattern);
            if capture_rest {
                let BindingPattern::Ident(atom) = &element.pattern else {
                    unreachable!("captured binding pattern is an identifier")
                };
                self.emit_resolve_ident_push(*atom);
            }
            let temp = self.alloc()?;
            self.emit(op::OBJECT_REST, temp, value, keys_array);
            if capture_rest {
                self.emit(op::STORE_REF_POP, temp, 0, 0);
            } else {
                self.compile_binding_element(&element.pattern, None, temp, kind)?;
            }
        }
        self.next_reg = base.max(self.locals_top);
        Ok(())
    }

    fn compile_array_binding_pattern(
        &mut self,
        elements: &[ArrayBindingElement],
        value: u8,
        kind: BindingKind,
    ) -> Result<(), JsError> {
        let base = self.next_reg;
        let begin = self.emit_imm(op::ITER_BEGIN, value, 0, 0, 0);
        for element in elements {
            let mark = self.next_reg;
            match element {
                ArrayBindingElement::Hole => {
                    let temp = self.alloc()?;
                    self.emit(op::ITER_NEXT, temp, 0, 0);
                }
                ArrayBindingElement::Element(element) => {
                    if self.binding_pattern_captures_ref(kind, &element.pattern) {
                        let BindingPattern::Ident(atom) = &element.pattern else {
                            unreachable!("captured binding pattern is an identifier")
                        };
                        let atom = *atom;
                        self.emit_resolve_ident_push(atom);
                        let temp = self.alloc()?;
                        self.emit(op::ITER_NEXT, temp, 0, 0);
                        if let Some(init) = &element.init {
                            self.apply_default_to_value(temp, init, Some(atom))?;
                        }
                        self.emit(op::STORE_REF_POP, temp, 0, 0);
                    } else {
                        let temp = self.alloc()?;
                        self.emit(op::ITER_NEXT, temp, 0, 0);
                        self.compile_binding_element(
                            &element.pattern,
                            element.init.as_ref(),
                            temp,
                            kind,
                        )?;
                    }
                }
                ArrayBindingElement::Rest(element) => {
                    if self.binding_pattern_captures_ref(kind, &element.pattern) {
                        let BindingPattern::Ident(atom) = &element.pattern else {
                            unreachable!("captured binding pattern is an identifier")
                        };
                        self.emit_resolve_ident_push(*atom);
                        let temp = self.alloc()?;
                        self.emit(op::ITER_REST, temp, 0, 0);
                        self.emit(op::STORE_REF_POP, temp, 0, 0);
                    } else {
                        let temp = self.alloc()?;
                        self.emit(op::ITER_REST, temp, 0, 0);
                        self.compile_binding_element(&element.pattern, None, temp, kind)?;
                    }
                }
            }
            self.next_reg = mark.max(self.locals_top);
        }
        let end = self.here();
        self.patch(begin, end);
        self.emit(op::ITER_END, 0, 0, 0);
        self.next_reg = base.max(self.locals_top);
        Ok(())
    }

    fn prepare_pattern_target(&mut self, expr: &Expr) -> Result<PreparedTarget, JsError> {
        let mut target = expr;
        while let ExprKind::Paren(inner) = &target.kind {
            target = inner;
        }
        match &target.kind {
            ExprKind::Ident(atom) => {
                if self.dynamic_ident_target(*atom) {
                    self.emit_resolve_ident_push(*atom);
                    return Ok(PreparedTarget::Ref);
                }
                match self.resolve_local(*atom) {
                    Some(binding) => Ok(PreparedTarget::Local {
                        atom: *atom,
                        binding,
                    }),
                    None => {
                        let status = self.alloc()?;
                        let name = self.intern_global_name(*atom);
                        self.emit_imm(op::RESOLVE_GLOBAL_ASSIGN, status, 0, 0, name);
                        Ok(PreparedTarget::Global {
                            atom: *atom,
                            status,
                        })
                    }
                }
            }
            ExprKind::Member(member) => {
                if member.optional {
                    return self.unsupported("optional chaining");
                }
                if self.is_function
                    && !self.is_arrow
                    && matches!(member.object.kind, ExprKind::This)
                    && let MemberProperty::Name(name) = &member.property
                {
                    let (count, names) = &mut self.this_writes;
                    if *count < 4 {
                        names[*count] = *name;
                        *count += 1;
                    }
                }
                let object = self.compile_expr(&member.object)?;
                let key = self.compile_key(member)?;
                Ok(PreparedTarget::Member { object, key })
            }
            _ => self.unsupported("this assignment target"),
        }
    }

    fn commit_pattern_target(&mut self, target: PreparedTarget, value: u8) -> Result<(), JsError> {
        match target {
            PreparedTarget::Local { atom, binding } => {
                self.emit_store_binding(atom, binding, value);
            }
            PreparedTarget::Global { atom, status } => {
                let name = self.intern_global_name(atom);
                self.emit_imm(op::STORE_GLOBAL_CHECKED, value, status, 0, name);
            }
            PreparedTarget::Ref => {
                self.emit(op::STORE_REF_POP, value, 0, 0);
            }
            PreparedTarget::Member { object, key } => {
                self.emit_set(object, &key, value);
            }
        }
        Ok(())
    }

    fn compile_assignment_pattern(&mut self, target: &Expr, value: u8) -> Result<(), JsError> {
        let base = self.next_reg;
        let mut target = target;
        while let ExprKind::Paren(inner) = &target.kind {
            target = inner;
        }
        match &target.kind {
            ExprKind::Array(literal) => {
                self.compile_array_assignment_pattern(literal, value)?;
            }
            ExprKind::Object(literal) => {
                self.compile_object_assignment_pattern(literal, value)?;
            }
            _ => {
                let prepared = self.prepare_pattern_target(target)?;
                self.commit_pattern_target(prepared, value)?;
            }
        }
        self.next_reg = base.max(self.locals_top);
        Ok(())
    }

    fn compile_array_assignment_pattern(
        &mut self,
        literal: &syntax::ast::ArrayLiteral,
        value: u8,
    ) -> Result<(), JsError> {
        let base = self.next_reg;
        let begin = self.emit_imm(op::ITER_BEGIN, value, 0, 0, 0);
        for element in &literal.elements {
            let mark = self.next_reg;
            match element {
                ArrayElement::Hole => {
                    let temp = self.alloc()?;
                    self.emit(op::ITER_NEXT, temp, 0, 0);
                }
                ArrayElement::Expr(expr) => {
                    let (inner, init) = match &expr.kind {
                        ExprKind::Assign {
                            op: AssignOp::Assign,
                            target,
                            value: initializer,
                        } => (target.as_ref(), Some(initializer.as_ref())),
                        _ => (expr, None),
                    };
                    let mut inner_target = inner;
                    while let ExprKind::Paren(wrapped) = &inner_target.kind {
                        inner_target = wrapped;
                    }
                    let nested =
                        matches!(&inner_target.kind, ExprKind::Array(_) | ExprKind::Object(_));
                    let prepared = if nested {
                        None
                    } else {
                        Some(self.prepare_pattern_target(inner_target)?)
                    };
                    let temp = self.alloc()?;
                    self.emit(op::ITER_NEXT, temp, 0, 0);
                    if let Some(init) = init {
                        self.apply_default_to_value(temp, init, target_atom(inner_target))?;
                    }
                    match prepared {
                        Some(prepared) => self.commit_pattern_target(prepared, temp)?,
                        None => self.compile_assignment_pattern(inner_target, temp)?,
                    }
                }
                ArrayElement::Spread(expr) => {
                    let mut target = expr;
                    while let ExprKind::Paren(inner) = &target.kind {
                        target = inner;
                    }
                    let nested = matches!(&target.kind, ExprKind::Array(_) | ExprKind::Object(_));
                    let prepared = if nested {
                        None
                    } else {
                        Some(self.prepare_pattern_target(target)?)
                    };
                    let temp = self.alloc()?;
                    self.emit(op::ITER_REST, temp, 0, 0);
                    match prepared {
                        Some(prepared) => self.commit_pattern_target(prepared, temp)?,
                        None => self.compile_assignment_pattern(target, temp)?,
                    }
                }
            }
            self.next_reg = mark.max(self.locals_top);
        }
        let end = self.here();
        self.patch(begin, end);
        self.emit(op::ITER_END, 0, 0, 0);
        self.next_reg = base.max(self.locals_top);
        Ok(())
    }

    fn compile_object_assignment_pattern(
        &mut self,
        literal: &syntax::ast::ObjectLiteral,
        value: u8,
    ) -> Result<(), JsError> {
        let base = self.next_reg;
        self.emit(op::REQUIRE_OBJECT, value, 0, 0);
        let has_rest = literal
            .props
            .iter()
            .any(|prop| matches!(prop, ObjectProperty::Spread(_)));
        let explicit = literal
            .props
            .iter()
            .filter(|prop| matches!(prop, ObjectProperty::Init { .. }))
            .count();
        if explicit > u8::MAX as usize {
            return self.unsupported("too many destructuring properties");
        }
        let key_slots = if has_rest && explicit > 0 {
            Some(self.alloc_range(explicit as u16)?)
        } else {
            None
        };
        let mut index = 0u8;
        for prop in &literal.props {
            let mark = self.next_reg;
            match prop {
                ObjectProperty::Init {
                    key,
                    value: target_expr,
                    ..
                } => {
                    let key_slot = match key_slots {
                        Some(base_slot) => Some(base_slot.checked_add(index).ok_or_else(|| {
                            unsupported_error("too many destructuring properties")
                        })?),
                        None => None,
                    };
                    let compiled_key = self.compile_pattern_key(key, key_slot)?;
                    let (inner, init) = match &target_expr.kind {
                        ExprKind::Assign {
                            op: AssignOp::Assign,
                            target,
                            value: initializer,
                        } => (target.as_ref(), Some(initializer.as_ref())),
                        _ => (target_expr, None),
                    };
                    let mut inner_target = inner;
                    while let ExprKind::Paren(wrapped) = &inner_target.kind {
                        inner_target = wrapped;
                    }
                    let nested =
                        matches!(&inner_target.kind, ExprKind::Array(_) | ExprKind::Object(_));
                    let prepared = if nested {
                        None
                    } else {
                        Some(self.prepare_pattern_target(inner_target)?)
                    };
                    let temp = self.alloc()?;
                    self.emit_get(temp, value, &compiled_key);
                    if let Some(init) = init {
                        self.apply_default_to_value(temp, init, target_atom(inner_target))?;
                    }
                    match prepared {
                        Some(prepared) => self.commit_pattern_target(prepared, temp)?,
                        None => self.compile_assignment_pattern(inner_target, temp)?,
                    }
                    index += 1;
                }
                ObjectProperty::Spread(target_expr) => {
                    let keys_array = self.alloc()?;
                    let (key_base, count) = match key_slots {
                        Some(base_slot) => (base_slot, explicit as u8),
                        None => (0, 0),
                    };
                    self.emit(op::NEW_ARRAY, keys_array, key_base, count);
                    let temp = self.alloc()?;
                    self.emit(op::OBJECT_REST, temp, value, keys_array);
                    let mut target = target_expr;
                    while let ExprKind::Paren(inner) = &target.kind {
                        target = inner;
                    }
                    let nested = matches!(&target.kind, ExprKind::Array(_) | ExprKind::Object(_));
                    if nested {
                        self.compile_assignment_pattern(target, temp)?;
                    } else {
                        let prepared = self.prepare_pattern_target(target)?;
                        self.commit_pattern_target(prepared, temp)?;
                    }
                }
                _ => return self.unsupported("destructuring method property"),
            }
            self.next_reg = mark.max(self.locals_top);
        }
        self.next_reg = base.max(self.locals_top);
        Ok(())
    }

    fn try_compile_int_for(
        &mut self,
        init: Option<&ForInit>,
        test: Option<&Expr>,
        update: Option<&Expr>,
        body: &Stmt,
    ) -> Result<bool, JsError> {
        if let Some(ForInit::VarDecl { kind, .. }) = init
            && *kind != VarDeclKind::Var
        {
            return Ok(false);
        }
        let (Some(test), Some(update)) = (test, update) else {
            return Ok(false);
        };
        let Some(mut plan) = self.analyze_int_for(test, update, body) else {
            return Ok(false);
        };
        self.emit_int_for(init, test, update, body, &mut plan)?;
        Ok(true)
    }

    fn analyze_int_for(&mut self, test: &Expr, update: &Expr, body: &Stmt) -> Option<IntLoopPlan> {
        let mut plan = IntLoopPlan::new();
        collect_int_var_decls(body, &mut plan.body_decls);
        let test = unwrap_paren_expr(test);
        let ExprKind::Binary { op, left, right } = &test.kind else {
            return None;
        };
        if !matches!(
            op,
            BinaryOp::LessThan
                | BinaryOp::LessEqual
                | BinaryOp::GreaterThan
                | BinaryOp::GreaterEqual
        ) {
            return None;
        }
        if !self.analyze_int_expr(left, &mut plan) || !self.analyze_int_expr(right, &mut plan) {
            return None;
        }
        if !self.analyze_int_update(update, &mut plan) {
            return None;
        }
        if !self.analyze_int_stmt(body, &mut plan) {
            return None;
        }
        if plan.vars.is_empty() {
            return None;
        }
        if plan
            .objects
            .iter()
            .any(|object| plan.indices.contains_key(&object.atom))
        {
            return None;
        }
        plan.finalize_hoists();
        let mut sites = Vec::new();
        collect_int_test_invariants(test, &plan, &mut sites);
        collect_int_update_invariants(update, &plan, &mut sites);
        collect_int_stmt_invariants(body, &plan, &mut sites);
        for site in sites {
            plan.add_invariant(site);
        }
        Some(plan)
    }

    fn record_int_object(
        &mut self,
        atom: crux::AtomId,
        kind: IntObjectKind,
        plan: &mut IntLoopPlan,
    ) -> bool {
        if let Some(index) = plan.object_indices.get(&atom).copied() {
            return plan
                .objects
                .get(index)
                .is_some_and(|object| object.kind == kind);
        }
        let target = match self.resolve_local(atom) {
            Some(binding) => match (binding.kind, binding.storage) {
                (BindingKind::Var | BindingKind::Param, Storage::Register(slot)) => {
                    IntPlanTarget::Local(slot)
                }
                _ => return false,
            },
            None => IntPlanTarget::Global(self.intern_global_name(atom)),
        };
        let register = match target {
            IntPlanTarget::Local(slot) => slot,
            IntPlanTarget::Global(_) => 0,
        };
        plan.object_indices.insert(atom, plan.objects.len());
        plan.objects.push(IntObject {
            atom,
            target,
            register,
            kind,
        });
        true
    }

    fn record_int_var(&mut self, atom: crux::AtomId, plan: &mut IntLoopPlan) -> bool {
        if plan.indices.contains_key(&atom) {
            return true;
        }
        let target = match self.resolve_local(atom) {
            Some(binding) => match (binding.kind, binding.storage) {
                (BindingKind::Var | BindingKind::Param, Storage::Register(slot)) => {
                    IntPlanTarget::Local(slot)
                }
                _ => return false,
            },
            None => IntPlanTarget::Global(self.intern_global_name(atom)),
        };
        let index = plan.vars.len();
        plan.vars.push((atom, target));
        plan.indices.insert(atom, index);
        true
    }

    fn analyze_int_expr(&mut self, expr: &Expr, plan: &mut IntLoopPlan) -> bool {
        match &expr.kind {
            ExprKind::Literal(syntax::ast::Literal::Number(number)) => {
                if let Some(value) = int32_literal(*number) {
                    plan.record_literal(value);
                    true
                } else {
                    false
                }
            }
            ExprKind::Literal(_) => false,
            ExprKind::Paren(inner) => self.analyze_int_expr(inner, plan),
            ExprKind::Ident(atom) => {
                if !int_var_readable(*atom, plan) {
                    return false;
                }
                self.record_int_var(*atom, plan)
            }
            ExprKind::Binary { op, left, right } => {
                int_binary_opcode(*op, false).is_some()
                    && self.analyze_int_expr(left, plan)
                    && self.analyze_int_expr(right, plan)
            }
            ExprKind::Unary {
                op: UnaryOp::Minus | UnaryOp::BitNot,
                operand,
            } => self.analyze_int_expr(operand, plan),
            ExprKind::Member(member) => {
                if member.optional {
                    return false;
                }
                let ExprKind::Ident(atom) = &member.object.kind else {
                    return false;
                };
                if !int_var_readable(*atom, plan) {
                    return false;
                }
                match &member.property {
                    MemberProperty::Name(name) => {
                        self.record_int_object(*atom, IntObjectKind::Named, plan) && {
                            plan.record_read(*atom, *name);
                            true
                        }
                    }
                    MemberProperty::Computed(key) => {
                        self.record_int_object(*atom, IntObjectKind::Dense, plan)
                            && self.analyze_int_expr(key, plan)
                    }
                    MemberProperty::Private(_) => false,
                }
            }
            ExprKind::Assign { op, target, value } => {
                let ExprKind::Ident(atom) = &target.kind else {
                    return false;
                };
                if !matches!(
                    op,
                    AssignOp::Assign
                        | AssignOp::AddAssign
                        | AssignOp::SubAssign
                        | AssignOp::MulAssign
                        | AssignOp::LeftShiftAssign
                        | AssignOp::RightShiftAssign
                        | AssignOp::BitAndAssign
                        | AssignOp::BitXorAssign
                        | AssignOp::BitOrAssign
                ) {
                    return false;
                }
                if *op != AssignOp::Assign && !int_var_readable(*atom, plan) {
                    return false;
                }
                plan.written.insert(*atom);
                self.record_int_var(*atom, plan) && self.analyze_int_expr(value, plan)
            }
            _ => false,
        }
    }

    fn analyze_int_update(&mut self, update: &Expr, plan: &mut IntLoopPlan) -> bool {
        if let ExprKind::Update { target, .. } = &update.kind {
            let ExprKind::Ident(atom) = &target.kind else {
                return false;
            };
            if !int_var_readable(*atom, plan) {
                return false;
            }
            plan.written.insert(*atom);
            return self.record_int_var(*atom, plan);
        }
        self.analyze_int_expr(update, plan)
    }

    fn analyze_int_stmt(&mut self, stmt: &Stmt, plan: &mut IntLoopPlan) -> bool {
        match &stmt.kind {
            StmtKind::Block(block) => block
                .stmts
                .iter()
                .all(|stmt| self.analyze_int_stmt(stmt, plan)),
            StmtKind::Empty => true,
            StmtKind::Expr(expr) => self.analyze_int_expr(expr, plan),
            StmtKind::VarDecl {
                kind: VarDeclKind::Var,
                decls,
            } => decls.iter().all(|declarator| {
                let Ok(atom) = pattern_atom(&declarator.pattern) else {
                    return false;
                };
                let Some(init) = &declarator.init else {
                    return false;
                };
                if !self.analyze_int_expr(init, plan) {
                    return false;
                }
                plan.written.insert(atom);
                plan.seen_decl.insert(atom);
                self.record_int_var(atom, plan)
            }),
            _ => false,
        }
    }

    fn emit_int_for(
        &mut self,
        init: Option<&ForInit>,
        test: &Expr,
        update: &Expr,
        body: &Stmt,
        plan: &mut IntLoopPlan,
    ) -> Result<(), JsError> {
        let mark = self.next_reg;
        if let Some(init) = init {
            match init {
                ForInit::Expr(expr) => {
                    self.compile_expr_discard(expr)?;
                }
                ForInit::VarDecl { kind, decls } => {
                    if *kind != VarDeclKind::Var {
                        return self.unsupported("`let`/`const` in for heads");
                    }
                    self.compile_var_decl(*kind, decls)?;
                }
            }
            self.next_reg = mark.max(self.locals_top);
        }
        for _ in 0..plan.vars.len() {
            plan.temps.push(self.alloc()?);
        }
        for literal in &mut plan.literals {
            literal.1 = self.alloc()?;
        }
        for object in &mut plan.objects {
            if matches!(object.target, IntPlanTarget::Global(_)) {
                object.register = self.alloc()?;
            }
        }
        for hoist in &mut plan.hoists {
            hoist.temp = self.alloc()?;
        }
        for invariant in &mut plan.invariants {
            invariant.temp = self.alloc()?;
        }
        let has_invariants = !plan.invariants.is_empty();
        let region_index = self.int_regions.len() as u32;
        let binds: Box<[IntBinding]> = plan
            .vars
            .iter()
            .zip(plan.temps.iter())
            .map(|((atom, target), temp)| IntBinding {
                temp: *temp,
                read_only: matches!(target, IntPlanTarget::Global(_))
                    && !plan.written.contains(atom),
                has_entry: !plan.body_decls.contains(atom),
                target: match target {
                    IntPlanTarget::Local(register) => IntBindingTarget::Local {
                        register: *register,
                    },
                    IntPlanTarget::Global(name_index) => IntBindingTarget::Global {
                        name_index: *name_index,
                    },
                },
            })
            .collect();
        let globals: Box<[u32]> = plan
            .objects
            .iter()
            .filter_map(|object| match object.target {
                IntPlanTarget::Global(name_index) => Some(name_index),
                IntPlanTarget::Local(_) => None,
            })
            .collect();
        let hoists: Box<[IntHoist]> = plan
            .hoists
            .iter()
            .map(|hoist| {
                Ok(IntHoist {
                    receiver: plan.object_register(hoist.receiver)?,
                    temp: hoist.temp,
                    name: hoist.name,
                })
            })
            .collect::<Result<Vec<_>, JsError>>()?
            .into_boxed_slice();
        let dense: Box<[u8]> = plan
            .objects
            .iter()
            .filter(|object| object.kind == IntObjectKind::Dense)
            .map(|object| object.register)
            .collect();
        self.int_regions.push(IntRegion {
            binds,
            pure_arith: plan.objects.is_empty(),
            globals,
            hoists,
            dense,
            fallback: 0,
            exit: 0,
        });
        self.emit_imm(op::INT_CHECK_TARGETS, 0, 0, 0, region_index);
        for object in &plan.objects {
            if let IntPlanTarget::Global(name_index) = object.target {
                self.emit_imm(op::LOAD_GLOBAL, object.register, 0, 0, name_index);
            }
        }
        if !self.int_regions[region_index as usize].dense.is_empty() {
            self.emit_imm(op::INT_CHECK_DENSE, 0, 0, 0, region_index);
        }
        if !self.int_regions[region_index as usize].hoists.is_empty() || has_invariants {
            self.emit_imm(op::INT_HOIST_PROPS, 0, 0, 0, region_index);
        }
        if has_invariants {
            for (value, temp) in &plan.literals {
                self.emit_imm(op::INT_LOAD_IMM, *temp, 0, 0, *value as u32);
            }
            let pre_mark = self.next_reg;
            for invariant in &plan.invariants {
                self.next_reg = pre_mark;
                let result =
                    self.compile_int_expr_raw(&invariant.expr, plan, invariant.truncate)?;
                if result != invariant.temp {
                    let mut rewritten = false;
                    if let Some(&word) = self.code.last() {
                        let (opcode, dest, left, right) = super::bytecode::unpack(word);
                        if dest == result && int_result_opcode(opcode) {
                            let last = self.code.len() - 1;
                            self.code[last] =
                                super::bytecode::pack(opcode, invariant.temp, left, right);
                            rewritten = true;
                        }
                    }
                    if !rewritten {
                        self.emit(op::INT_MOVE, invariant.temp, result, 0);
                    }
                }
            }
            self.next_reg = pre_mark;
        }
        for ((atom, target), temp) in plan.vars.iter().zip(plan.temps.iter()) {
            if plan.body_decls.contains(atom) {
                continue;
            }
            match target {
                IntPlanTarget::Local(slot) => {
                    self.emit(op::MOVE, *temp, *slot, 0);
                }
                IntPlanTarget::Global(name_index) => {
                    self.emit_imm(op::LOAD_GLOBAL, *temp, 0, 0, *name_index);
                }
            }
        }
        let int_mark = self.next_reg;
        self.emit_imm(op::INT_ENTER, 0, 0, 0, region_index);
        if !has_invariants {
            for (value, temp) in &plan.literals {
                self.emit_imm(op::INT_LOAD_IMM, *temp, 0, 0, *value as u32);
            }
        }
        let fast_top = self.here();
        let test_branch = self.compile_int_test(test, plan)?;
        self.next_reg = int_mark;
        self.compile_int_stmt(body, plan)?;
        self.next_reg = int_mark;
        let fused_update = match &update.kind {
            ExprKind::Update { op, target, .. } => match &target.kind {
                ExprKind::Ident(atom) => Some((plan.temp(*atom)?, *op)),
                _ => None,
            },
            _ => None,
        };
        if let Some((temp, update_op)) = fused_update {
            let opcode = match update_op {
                UpdateOp::Increment => op::INT_INC_JUMP,
                UpdateOp::Decrement => op::INT_DEC_JUMP,
            };
            self.emit_imm(opcode, temp, 0, 0, fast_top);
        } else {
            self.compile_int_update(update, plan)?;
            self.next_reg = int_mark;
            self.emit_imm(op::JUMP, 0, 0, 0, fast_top);
        }
        self.next_reg = int_mark;
        let fast_exit = self.here();
        self.patch(test_branch, fast_exit);
        self.emit_imm(op::INT_EXIT, 0, 0, 0, region_index);
        for ((atom, target), temp) in plan.vars.iter().zip(plan.temps.iter()) {
            match target {
                IntPlanTarget::Local(slot) => {
                    self.emit(op::MOVE, *slot, *temp, 0);
                }
                IntPlanTarget::Global(name_index) if plan.written.contains(atom) => {
                    self.emit_imm(op::STORE_GLOBAL, *temp, 0, 0, *name_index);
                }
                IntPlanTarget::Global(_) => {}
            }
        }
        let skip_fallback = self.emit_imm(op::JUMP, 0, 0, 0, 0);
        let fallback = self.here();
        self.int_regions[region_index as usize].fallback = fallback;
        self.int_regions[region_index as usize].exit = fast_exit;
        self.next_reg = mark.max(self.locals_top);
        let fallback_top = self.here();
        let test_reg = self.compile_expr(test)?;
        let fallback_branch = self.emit_imm(op::JUMP_IF_FALSE, test_reg, 0, 0, 0);
        self.next_reg = mark.max(self.locals_top);
        self.compile_stmt(body)?;
        self.next_reg = mark.max(self.locals_top);
        self.compile_expr_discard(update)?;
        self.next_reg = mark.max(self.locals_top);
        self.emit_imm(op::JUMP, 0, 0, 0, fallback_top);
        let after = self.here();
        self.patch(fallback_branch, after);
        self.patch(skip_fallback, after);
        self.next_reg = mark.max(self.locals_top);
        Ok(())
    }

    fn compile_int_test(&mut self, test: &Expr, plan: &IntLoopPlan) -> Result<usize, JsError> {
        let test = unwrap_paren_expr(test);
        let ExprKind::Binary { op, left, right } = &test.kind else {
            return Err(unsupported_error("int loop test"));
        };
        let mark = self.next_reg;
        let left_reg = self.compile_int_expr(left, plan, false)?;
        let right_reg = self.compile_int_expr(right, plan, false)?;
        let opcode = match op {
            BinaryOp::LessThan => op::INT_JUMP_IF_FALSE_LT,
            BinaryOp::LessEqual => op::INT_JUMP_IF_FALSE_LE,
            BinaryOp::GreaterThan => op::INT_JUMP_IF_FALSE_GT,
            BinaryOp::GreaterEqual => op::INT_JUMP_IF_FALSE_GE,
            _ => return Err(unsupported_error("int loop test")),
        };
        let branch = self.emit_imm(opcode, 0, left_reg, right_reg, 0);
        self.next_reg = mark;
        Ok(branch)
    }

    fn compile_int_stmt(&mut self, stmt: &Stmt, plan: &IntLoopPlan) -> Result<(), JsError> {
        match &stmt.kind {
            StmtKind::Block(block) => {
                for stmt in &block.stmts {
                    self.compile_int_stmt(stmt, plan)?;
                }
                Ok(())
            }
            StmtKind::Empty => Ok(()),
            StmtKind::Expr(expr) => {
                let mark = self.next_reg;
                let _ = self.compile_int_expr(expr, plan, false)?;
                self.next_reg = mark;
                Ok(())
            }
            StmtKind::VarDecl {
                kind: VarDeclKind::Var,
                decls,
            } => {
                for declarator in decls {
                    let atom = pattern_atom(&declarator.pattern)?;
                    let Some(init) = &declarator.init else {
                        return Err(unsupported_error("int loop var declaration"));
                    };
                    let mark = self.next_reg;
                    let value = self.compile_int_expr(init, plan, false)?;
                    self.next_reg = mark;
                    let temp = plan.temp(atom)?;
                    if value != temp {
                        self.emit(op::INT_MOVE, temp, value, 0);
                    }
                }
                Ok(())
            }
            _ => Err(unsupported_error("int loop statement")),
        }
    }

    fn compile_int_update(&mut self, update: &Expr, plan: &IntLoopPlan) -> Result<(), JsError> {
        if let ExprKind::Update {
            op: update_op,
            target,
            ..
        } = &update.kind
        {
            let ExprKind::Ident(atom) = &target.kind else {
                return Err(unsupported_error("int loop update"));
            };
            let temp = plan.temp(*atom)?;
            let opcode = match update_op {
                UpdateOp::Increment => op::INT_INC,
                UpdateOp::Decrement => op::INT_DEC,
            };
            self.emit(opcode, temp, 0, 0);
            return Ok(());
        }
        let mark = self.next_reg;
        let _ = self.compile_int_expr(update, plan, false)?;
        self.next_reg = mark;
        Ok(())
    }

    fn compile_int_expr(
        &mut self,
        expr: &Expr,
        plan: &IntLoopPlan,
        truncate: bool,
    ) -> Result<u8, JsError> {
        self.compile_int_expr_inner(expr, plan, truncate, true)
    }

    fn compile_int_expr_raw(
        &mut self,
        expr: &Expr,
        plan: &IntLoopPlan,
        truncate: bool,
    ) -> Result<u8, JsError> {
        self.compile_int_expr_inner(expr, plan, truncate, false)
    }

    fn compile_int_expr_inner(
        &mut self,
        expr: &Expr,
        plan: &IntLoopPlan,
        truncate: bool,
        substitute: bool,
    ) -> Result<u8, JsError> {
        if substitute && let Some(temp) = plan.invariant_temp(expr) {
            return Ok(temp);
        }
        match &expr.kind {
            ExprKind::Literal(syntax::ast::Literal::Number(number)) => {
                let value =
                    int32_literal(*number).ok_or_else(|| unsupported_error("int literal"))?;
                plan.literal_temp(value)
            }
            ExprKind::Paren(inner) => {
                self.compile_int_expr_inner(inner, plan, truncate, substitute)
            }
            ExprKind::Ident(atom) => {
                let temp = plan.temp(*atom)?;
                if truncate {
                    let dest = self.alloc()?;
                    let base = self.next_reg;
                    self.emit(op::INT_TRUNC, dest, temp, 0);
                    self.next_reg = base;
                    Ok(dest)
                } else {
                    Ok(temp)
                }
            }
            ExprKind::Binary {
                op: binary,
                left,
                right,
            } => {
                if *binary == BinaryOp::BitOr {
                    if int32_literal_expr(right) == Some(0) {
                        return self.compile_int_expr_inner(left, plan, true, substitute);
                    }
                    if int32_literal_expr(left) == Some(0) {
                        return self.compile_int_expr_inner(right, plan, true, substitute);
                    }
                }
                let dest = self.alloc()?;
                let base = self.next_reg;
                let child_truncate = matches!(
                    binary,
                    BinaryOp::BitAnd
                        | BinaryOp::BitOr
                        | BinaryOp::BitXor
                        | BinaryOp::LeftShift
                        | BinaryOp::RightShift
                );
                let left = self.compile_int_expr_inner(left, plan, child_truncate, substitute)?;
                let right = self.compile_int_expr_inner(right, plan, child_truncate, substitute)?;
                let opcode = int_binary_opcode(*binary, truncate)
                    .ok_or_else(|| unsupported_error("int binary operator"))?;
                self.emit(opcode, dest, left, right);
                self.next_reg = base;
                Ok(dest)
            }
            ExprKind::Unary {
                op: UnaryOp::Minus,
                operand,
            } => {
                let dest = self.alloc()?;
                let base = self.next_reg;
                let operand = self.compile_int_expr_inner(operand, plan, truncate, substitute)?;
                let opcode = if truncate {
                    op::INT_NEG_WRAP
                } else {
                    op::INT_NEG
                };
                self.emit(opcode, dest, operand, 0);
                self.next_reg = base;
                Ok(dest)
            }
            ExprKind::Unary {
                op: UnaryOp::BitNot,
                operand,
            } => {
                let dest = self.alloc()?;
                let base = self.next_reg;
                let operand = self.compile_int_expr_inner(operand, plan, true, substitute)?;
                self.emit(op::INT_BIT_NOT, dest, operand, 0);
                self.next_reg = base;
                Ok(dest)
            }
            ExprKind::Member(member) => {
                if member.optional {
                    return Err(unsupported_error("int loop member"));
                }
                let ExprKind::Ident(atom) = &member.object.kind else {
                    return Err(unsupported_error("int loop member"));
                };
                match &member.property {
                    MemberProperty::Name(name) => {
                        if let Some(temp) = plan.hoist_temp(*atom, *name) {
                            if truncate {
                                let dest = self.alloc()?;
                                let base = self.next_reg;
                                self.emit(op::INT_TRUNC, dest, temp, 0);
                                self.next_reg = base;
                                return Ok(dest);
                            }
                            return Ok(temp);
                        }
                        let object = plan.object_register(*atom)?;
                        let site = self.alloc_member_site();
                        let dest = self.alloc()?;
                        let base = self.next_reg;
                        self.emit_imm(op::INT_GET_PROP, dest, object, site, *name);
                        if truncate {
                            self.emit(op::INT_TRUNC, dest, dest, 0);
                        }
                        self.next_reg = base;
                        Ok(dest)
                    }
                    MemberProperty::Computed(key) => {
                        let receiver = plan.object_register(*atom)?;
                        let dest = self.alloc()?;
                        let base = self.next_reg;
                        let key = self.compile_int_expr_inner(key, plan, false, substitute)?;
                        self.emit(op::INT_GET_INDEX, dest, receiver, key);
                        if truncate {
                            self.emit(op::INT_TRUNC, dest, dest, 0);
                        }
                        self.next_reg = base;
                        Ok(dest)
                    }
                    MemberProperty::Private(_) => Err(unsupported_error("int loop member")),
                }
            }
            ExprKind::Assign {
                op: assign_op,
                target,
                value,
            } => {
                let ExprKind::Ident(atom) = &target.kind else {
                    return Err(unsupported_error("int loop assignment target"));
                };
                let var_temp = plan.temp(*atom)?;
                if *assign_op == AssignOp::Assign {
                    let mark = self.next_reg;
                    let code_mark = self.code.len();
                    let value_reg = self.compile_int_expr_inner(value, plan, false, substitute)?;
                    if value_reg != var_temp {
                        let mut rewritten = false;
                        if self.code.len() > code_mark
                            && let Some(&word) = self.code.last()
                        {
                            let (opcode, dest, left, right) = super::bytecode::unpack(word);
                            if dest == value_reg && int_result_opcode(opcode) {
                                let last = self.code.len() - 1;
                                self.code[last] =
                                    super::bytecode::pack(opcode, var_temp, left, right);
                                rewritten = true;
                            }
                        }
                        if !rewritten {
                            self.emit(op::INT_MOVE, var_temp, value_reg, 0);
                        }
                    }
                    self.next_reg = mark;
                    if truncate {
                        let dest = self.alloc()?;
                        let base = self.next_reg;
                        self.emit(op::INT_TRUNC, dest, var_temp, 0);
                        self.next_reg = base;
                        return Ok(dest);
                    }
                    return Ok(var_temp);
                }
                let binary = assign_op_binary(*assign_op)
                    .ok_or_else(|| unsupported_error("int compound assignment"))?;
                let mark = self.next_reg;
                let child_truncate = matches!(
                    binary,
                    BinaryOp::BitAnd
                        | BinaryOp::BitOr
                        | BinaryOp::BitXor
                        | BinaryOp::LeftShift
                        | BinaryOp::RightShift
                );
                let opcode = int_binary_opcode(binary, false)
                    .ok_or_else(|| unsupported_error("int compound assignment"))?;
                if !expr_mentions_atom(value, *atom) {
                    let value_reg =
                        self.compile_int_expr_inner(value, plan, child_truncate, substitute)?;
                    self.emit(opcode, var_temp, var_temp, value_reg);
                    self.next_reg = mark;
                    if truncate {
                        let dest = self.alloc()?;
                        let base = self.next_reg;
                        self.emit(op::INT_TRUNC, dest, var_temp, 0);
                        self.next_reg = base;
                        return Ok(dest);
                    }
                    return Ok(var_temp);
                }
                let saved = self.alloc()?;
                self.emit(op::INT_MOVE, saved, var_temp, 0);
                let value_reg =
                    self.compile_int_expr_inner(value, plan, child_truncate, substitute)?;
                self.emit(opcode, var_temp, saved, value_reg);
                self.next_reg = mark;
                if truncate {
                    let dest = self.alloc()?;
                    let base = self.next_reg;
                    self.emit(op::INT_TRUNC, dest, var_temp, 0);
                    self.next_reg = base;
                    return Ok(dest);
                }
                Ok(var_temp)
            }
            _ => Err(unsupported_error("int loop expression")),
        }
    }

    fn compile_lexical_for(
        &mut self,
        kind: VarDeclKind,
        decls: &[VarDeclarator],
        test: Option<&Expr>,
        update: Option<&Expr>,
        body: &Stmt,
        labels: &[crux::AtomId],
    ) -> Result<(), JsError> {
        if kind == VarDeclKind::AwaitUsing {
            return self.unsupported("`await using` in for heads");
        }
        let locals_mark = self.locals_top;
        let next_mark = self.next_reg;
        let binding_kind = lexical_decl_binding_kind(kind);
        let has_using = kind == VarDeclKind::Using;
        let mut captured = HashSet::new();
        if let Some(test) = test {
            walk_expr(test, &mut captured, false);
        }
        if let Some(update) = update {
            walk_expr(update, &mut captured, false);
        }
        walk_stmt(body, &mut captured, false);
        for decl in decls {
            if let Some(init) = &decl.init {
                walk_expr(init, &mut captured, false);
            }
        }
        let mut specs: Vec<crux::AtomId> = Vec::new();
        for decl in decls {
            let mut atoms = Vec::new();
            pattern_atoms(&decl.pattern, &mut atoms);
            for atom in atoms {
                if !specs.contains(&atom) {
                    specs.push(atom);
                }
            }
        }
        let mut bindings = HashMap::new();
        let mut env_bindings = Vec::new();
        for atom in &specs {
            let storage = if self.force_env() || captured.contains(atom) {
                let strict_const = binding_kind == BindingKind::Const;
                env_bindings.push(EnvBindingDef {
                    name: *atom,
                    mutable: !strict_const,
                    strict: strict_const,
                });
                Storage::Env
            } else {
                Storage::Register(self.alloc_local()?)
            };
            bindings.insert(
                *atom,
                BindingRecord {
                    kind: binding_kind,
                    storage,
                },
            );
        }
        let scope_index = if env_bindings.is_empty() && !has_using && !self.force_env() {
            None
        } else {
            let index = self.scope_defs.len() as u32;
            self.scope_defs.push(ScopeDef {
                bindings: env_bindings,
                catch_param: false,
            });
            Some(index)
        };
        self.scopes.push(Scope {
            kind: ScopeKind::Block,
            bindings: bindings.clone(),
            has_env: scope_index.is_some(),
        });
        if let Some(index) = scope_index {
            self.emit_imm(op::ENTER_SCOPE, 0, 0, 0, index);
            self.unwind.push(UnwindEntry::Env);
        }
        for atom in &specs {
            let binding = bindings[atom];
            if binding.kind.is_lexical()
                && let Storage::Register(slot) = binding.storage
            {
                self.emit(op::INIT_TDZ, slot, 0, 0);
            }
        }
        self.compile_var_decl(kind, decls)?;
        self.next_reg = self.next_reg.max(self.locals_top);
        let per_iteration = scope_index.filter(|_| kind == VarDeclKind::Let);
        if let Some(index) = per_iteration {
            self.emit_imm(op::ENTER_PER_ITERATION, 0, 0, 0, index);
        }
        let loop_mark = self.next_reg.max(self.locals_top);
        let top = self.here();
        let branch = if let Some(test) = test {
            let test = self.compile_expr(test)?;
            let branch = self.emit_imm(op::JUMP_IF_FALSE, test, 0, 0, 0);
            self.next_reg = loop_mark;
            Some(branch)
        } else {
            None
        };
        let unwind_len = self.unwind.len();
        self.push_break_target(unwind_len, true, labels);
        self.push_continue_target(unwind_len, labels);
        self.compile_stmt(body)?;
        self.next_reg = loop_mark;
        let continue_at = self.here();
        if let Some(index) = per_iteration {
            self.emit_imm(op::ENTER_PER_ITERATION, 0, 0, 0, index);
        }
        if let Some(update) = update {
            self.compile_expr_discard(update)?;
            self.next_reg = loop_mark;
        }
        self.emit_imm(op::JUMP, 0, 0, 0, top);
        let end = self.here();
        if let Some(branch) = branch {
            self.patch(branch, end);
        }
        self.patch_loop_targets(end, continue_at);
        if scope_index.is_some() {
            self.emit(op::EXIT_SCOPE, 0, 0, 0);
            let popped = self.unwind.pop();
            debug_assert_eq!(popped, Some(UnwindEntry::Env));
        }
        self.scopes.pop();
        self.locals_top = locals_mark;
        self.next_reg = next_mark.max(locals_mark).max(self.locals_top);
        Ok(())
    }

    fn compile_for(
        &mut self,
        stmt: &Stmt,
        init: Option<&ForInit>,
        test: Option<&Expr>,
        update: Option<&Expr>,
        body: &Stmt,
        labels: &[crux::AtomId],
    ) -> Result<(), JsError> {
        let guard = self.begin_loop_sync(stmt);
        let result = self.compile_for_inner(init, test, update, body, labels);
        self.end_loop_sync(guard);
        result
    }

    fn alloc_for_in_slot(&mut self) -> Result<u8, JsError> {
        if self.for_in_slots >= u32::from(u8::MAX) {
            return self.unsupported("more than 255 for-in loops in one body");
        }
        let slot = self.for_in_slots as u8;
        self.for_in_slots += 1;
        Ok(slot)
    }

    fn setup_loop_lexical_bindings(
        &mut self,
        binding_kind: BindingKind,
        atoms: &[crux::AtomId],
        right: &Expr,
        body: &Stmt,
    ) -> Result<LoopLexicalSetup, JsError> {
        let mut captured = HashSet::new();
        walk_expr(right, &mut captured, false);
        walk_stmt(body, &mut captured, false);
        let mut bindings = HashMap::new();
        let mut env_bindings = Vec::new();
        for atom in atoms {
            let strict_const = binding_kind == BindingKind::Const;
            let storage = if self.force_env() || captured.contains(atom) {
                env_bindings.push(EnvBindingDef {
                    name: *atom,
                    mutable: !strict_const,
                    strict: strict_const,
                });
                Storage::Env
            } else {
                Storage::Register(self.alloc_local()?)
            };
            bindings.insert(
                *atom,
                BindingRecord {
                    kind: binding_kind,
                    storage,
                },
            );
        }
        let scope_index = if env_bindings.is_empty() && !self.force_env() {
            None
        } else {
            let index = self.scope_defs.len() as u32;
            self.scope_defs.push(ScopeDef {
                bindings: env_bindings,
                catch_param: false,
            });
            Some(index)
        };
        self.scopes.push(Scope {
            kind: ScopeKind::Block,
            bindings,
            has_env: scope_index.is_some(),
        });
        if let Some(index) = scope_index {
            self.emit_imm(op::ENTER_SCOPE, 0, 0, 0, index);
            self.unwind.push(UnwindEntry::Env);
        }
        for atom in atoms {
            let binding = self.resolve_local(*atom).expect("loop binding");
            if binding.kind.is_lexical()
                && let Storage::Register(slot) = binding.storage
            {
                self.emit(op::INIT_TDZ, slot, 0, 0);
            }
        }
        let rhs_tdz_scope = atoms.iter().any(|atom| expr_mentions_atom(right, *atom));
        Ok(LoopLexicalSetup {
            scope_index,
            rhs_tdz_scope,
        })
    }

    fn compile_for_in_decl_pattern(
        &mut self,
        kind: VarDeclKind,
        pattern: &BindingPattern,
        right: &Expr,
        body: &Stmt,
        labels: &[crux::AtomId],
    ) -> Result<(), JsError> {
        let binding_kind = match kind {
            VarDeclKind::Var => BindingKind::Var,
            VarDeclKind::Let => BindingKind::Let,
            VarDeclKind::Const => BindingKind::Const,
            VarDeclKind::Using | VarDeclKind::AwaitUsing => {
                return self.unsupported("`using` in for-in heads");
            }
        };
        let locals_mark = self.locals_top;
        let next_mark = self.next_reg;
        let mut atoms = Vec::new();
        pattern_atoms(pattern, &mut atoms);
        let mut unique = Vec::new();
        for atom in atoms {
            if !unique.contains(&atom) {
                unique.push(atom);
            }
        }
        let mut scope_index = None;
        let mut rhs_tdz_scope = false;
        if binding_kind.is_lexical() {
            let setup = self.setup_loop_lexical_bindings(binding_kind, &unique, right, body)?;
            scope_index = setup.scope_index;
            rhs_tdz_scope = setup.rhs_tdz_scope;
        }
        let base_reg = self.alloc_local()?;
        let key_reg = self.alloc_local()?;
        let slot = self.alloc_for_in_slot()?;
        let mark = self.next_reg;
        let value = self.compile_expr(right)?;
        self.emit(op::MOVE, base_reg, value, 0);
        self.next_reg = mark.max(self.locals_top);
        self.emit(op::FOR_IN_BEGIN, base_reg, slot, 0);
        if rhs_tdz_scope && let Some(index) = scope_index {
            self.emit(op::EXIT_SCOPE, 0, 0, 0);
            let popped = self.unwind.pop();
            debug_assert_eq!(popped, Some(UnwindEntry::Env));
            self.emit_imm(op::ENTER_SCOPE, 0, 0, 0, index);
            self.unwind.push(UnwindEntry::Env);
        }
        let top = self.here();
        let next = self.emit_imm(op::FOR_IN_NEXT, key_reg, base_reg, slot, 0);
        self.compile_binding_pattern(pattern, key_reg, binding_kind)?;
        let body_mark = self.next_reg.max(self.locals_top);
        self.next_reg = body_mark;
        let unwind_len = self.unwind.len();
        self.push_break_target(unwind_len, true, labels);
        self.push_continue_target(unwind_len, labels);
        self.compile_stmt(body)?;
        self.next_reg = body_mark.max(self.locals_top);
        let continue_at = self.here();
        if let Some(index) = scope_index {
            self.emit_imm(op::ENTER_PER_ITERATION, 0, 0, 0, index);
        }
        self.emit_imm(op::JUMP, 0, 0, 0, top);
        let end = self.here();
        self.patch(next, end);
        self.patch_loop_targets(end, continue_at);
        if scope_index.is_some() {
            self.emit(op::EXIT_SCOPE, 0, 0, 0);
            let popped = self.unwind.pop();
            debug_assert_eq!(popped, Some(UnwindEntry::Env));
        }
        if binding_kind.is_lexical() {
            self.scopes.pop();
        }
        self.locals_top = locals_mark;
        self.next_reg = next_mark.max(locals_mark).max(self.locals_top);
        Ok(())
    }

    fn compile_for_in_expr_target(
        &mut self,
        target: &Expr,
        right: &Expr,
        body: &Stmt,
        labels: &[crux::AtomId],
    ) -> Result<(), JsError> {
        let locals_mark = self.locals_top;
        let next_mark = self.next_reg;
        let base_reg = self.alloc_local()?;
        let key_reg = self.alloc_local()?;
        let slot = self.alloc_for_in_slot()?;
        let mark = self.next_reg;
        let value = self.compile_expr(right)?;
        self.emit(op::MOVE, base_reg, value, 0);
        self.next_reg = mark.max(self.locals_top);
        self.emit(op::FOR_IN_BEGIN, base_reg, slot, 0);
        let top = self.here();
        let next = self.emit_imm(op::FOR_IN_NEXT, key_reg, base_reg, slot, 0);
        let loop_mark = self.next_reg.max(self.locals_top);
        self.next_reg = loop_mark;
        let mut target = target;
        while let ExprKind::Paren(inner) = &target.kind {
            target = inner;
        }
        match &target.kind {
            ExprKind::Array(_) | ExprKind::Object(_) => {
                self.compile_assignment_pattern(target, key_reg)?;
            }
            _ => {
                let prepared = self.prepare_pattern_target(target)?;
                self.commit_pattern_target(prepared, key_reg)?;
            }
        }
        self.next_reg = loop_mark;
        let unwind_len = self.unwind.len();
        self.push_break_target(unwind_len, true, labels);
        self.push_continue_target(unwind_len, labels);
        self.compile_stmt(body)?;
        self.next_reg = loop_mark;
        let continue_at = self.here();
        self.emit_imm(op::JUMP, 0, 0, 0, top);
        let end = self.here();
        self.patch(next, end);
        self.patch_loop_targets(end, continue_at);
        self.locals_top = locals_mark;
        self.next_reg = next_mark.max(locals_mark).max(self.locals_top);
        Ok(())
    }

    fn compile_for_in(
        &mut self,
        left: &ForBinding,
        right: &Expr,
        body: &Stmt,
        labels: &[crux::AtomId],
    ) -> Result<(), JsError> {
        match left {
            ForBinding::VarDecl {
                kind,
                pattern,
                init,
            } if !matches!(pattern, BindingPattern::Ident(_)) || init.is_some() => {
                if init.is_some() {
                    return self.unsupported("destructuring or initialized for-in heads");
                }
                return self.compile_for_in_decl_pattern(*kind, pattern, right, body, labels);
            }
            ForBinding::Expr(expr) if !matches!(expr.kind, ExprKind::Ident(_)) => {
                return self.compile_for_in_expr_target(expr, right, body, labels);
            }
            _ => {}
        }
        let head = match left {
            ForBinding::VarDecl {
                kind,
                pattern: BindingPattern::Ident(atom),
                init: None,
            } => match kind {
                VarDeclKind::Var => ForInHead::Var { atom: *atom },
                VarDeclKind::Let => ForInHead::Lexical {
                    atom: *atom,
                    kind: BindingKind::Let,
                },
                VarDeclKind::Const => ForInHead::Lexical {
                    atom: *atom,
                    kind: BindingKind::Const,
                },
                VarDeclKind::Using | VarDeclKind::AwaitUsing => {
                    return self.unsupported("`using` in for-in heads");
                }
            },
            ForBinding::VarDecl { .. } => {
                return self.unsupported("destructuring or initialized for-in heads");
            }
            ForBinding::Expr(expr) => match &expr.kind {
                ExprKind::Ident(atom) => ForInHead::Assign { atom: *atom },
                _ => return self.unsupported("member or complex for-in assignment targets"),
            },
        };
        let locals_mark = self.locals_top;
        let next_mark = self.next_reg;
        let mut scope_index = None;
        let mut lexical_binding = None;
        let mut rhs_tdz_scope = false;
        if let ForInHead::Lexical { atom, kind } = head {
            let mut captured = HashSet::new();
            walk_expr(right, &mut captured, false);
            walk_stmt(body, &mut captured, false);
            let mut bindings = HashMap::new();
            let mut env_bindings = Vec::new();
            let storage = if self.force_env() || captured.contains(&atom) {
                let strict_const = kind == BindingKind::Const;
                env_bindings.push(EnvBindingDef {
                    name: atom,
                    mutable: !strict_const,
                    strict: strict_const,
                });
                Storage::Env
            } else {
                Storage::Register(self.alloc_local()?)
            };
            let binding = BindingRecord { kind, storage };
            bindings.insert(atom, binding);
            lexical_binding = Some((atom, binding));
            if !env_bindings.is_empty() || self.force_env() {
                let index = self.scope_defs.len() as u32;
                self.scope_defs.push(ScopeDef {
                    bindings: env_bindings,
                    catch_param: false,
                });
                scope_index = Some(index);
                rhs_tdz_scope = expr_mentions_atom(right, atom);
            }
            self.scopes.push(Scope {
                kind: ScopeKind::Block,
                bindings,
                has_env: scope_index.is_some(),
            });
            if let Some(index) = scope_index {
                self.emit_imm(op::ENTER_SCOPE, 0, 0, 0, index);
                self.unwind.push(UnwindEntry::Env);
            }
            if let BindingRecord {
                storage: Storage::Register(slot),
                ..
            } = binding
            {
                self.emit(op::INIT_TDZ, slot, 0, 0);
            }
        }
        let base_reg = self.alloc_local()?;
        let direct_slot = if let Some((_, binding)) = lexical_binding {
            match binding.storage {
                Storage::Register(slot) => Some(slot),
                Storage::Env => None,
            }
        } else if matches!(head, ForInHead::Var { .. }) {
            let atom = match head {
                ForInHead::Var { atom } => atom,
                _ => {
                    return self.unsupported("for-in head without a binding");
                }
            };
            match self.resolve_local(atom) {
                Some(binding)
                    if !binding.kind.is_lexical()
                        && let Storage::Register(slot) = binding.storage =>
                {
                    Some(slot)
                }
                _ => None,
            }
        } else {
            None
        };
        let key_reg = match direct_slot {
            Some(slot) => slot,
            None => self.alloc_local()?,
        };
        let slot = self.alloc_for_in_slot()?;
        let mark = self.next_reg;
        let value = self.compile_expr(right)?;
        self.emit(op::MOVE, base_reg, value, 0);
        self.next_reg = mark.max(self.locals_top);
        self.emit(op::FOR_IN_BEGIN, base_reg, slot, 0);
        if rhs_tdz_scope && let Some(index) = scope_index {
            self.emit(op::EXIT_SCOPE, 0, 0, 0);
            let popped = self.unwind.pop();
            debug_assert_eq!(popped, Some(UnwindEntry::Env));
            self.emit_imm(op::ENTER_SCOPE, 0, 0, 0, index);
            self.unwind.push(UnwindEntry::Env);
        }
        let top = self.here();
        let next = self.emit_imm(op::FOR_IN_NEXT, key_reg, base_reg, slot, 0);
        if direct_slot.is_none() {
            if let Some((atom, binding)) = lexical_binding {
                self.emit_init_binding(atom, binding, key_reg);
            } else {
                let atom = match head {
                    ForInHead::Var { atom } | ForInHead::Assign { atom } => atom,
                    ForInHead::Lexical { .. } => {
                        return self.unsupported("for-in lexical head without a binding");
                    }
                };
                match self.resolve_local(atom) {
                    Some(binding) => self.emit_store_binding(atom, binding, key_reg),
                    None => match head {
                        ForInHead::Assign { .. } => {
                            let status = self.alloc()?;
                            let name = self.intern_global_name(atom);
                            self.emit_imm(op::RESOLVE_GLOBAL_ASSIGN, status, 0, 0, name);
                            self.emit_imm(op::STORE_GLOBAL_CHECKED, key_reg, status, 0, name);
                            self.next_reg = mark.max(self.locals_top);
                        }
                        _ => self.emit_store_global(key_reg, atom),
                    },
                }
            }
        }
        let body_mark = self.next_reg.max(self.locals_top);
        self.next_reg = body_mark;
        let unwind_len = self.unwind.len();
        self.push_break_target(unwind_len, true, labels);
        self.push_continue_target(unwind_len, labels);
        self.compile_stmt(body)?;
        self.next_reg = body_mark.max(self.locals_top);
        let continue_at = self.here();
        if let Some(index) = scope_index {
            self.emit_imm(op::ENTER_PER_ITERATION, 0, 0, 0, index);
        }
        self.emit_imm(op::JUMP, 0, 0, 0, top);
        let end = self.here();
        self.patch(next, end);
        self.patch_loop_targets(end, continue_at);
        if scope_index.is_some() {
            self.emit(op::EXIT_SCOPE, 0, 0, 0);
            let popped = self.unwind.pop();
            debug_assert_eq!(popped, Some(UnwindEntry::Env));
        }
        if matches!(head, ForInHead::Lexical { .. }) {
            self.scopes.pop();
        }
        self.locals_top = locals_mark;
        self.next_reg = next_mark.max(locals_mark).max(self.locals_top);
        Ok(())
    }

    fn compile_for_of_decl_pattern(
        &mut self,
        kind: VarDeclKind,
        pattern: &BindingPattern,
        right: &Expr,
        body: &Stmt,
        labels: &[crux::AtomId],
    ) -> Result<(), JsError> {
        let binding_kind = match kind {
            VarDeclKind::Var => BindingKind::Var,
            VarDeclKind::Let => BindingKind::Let,
            VarDeclKind::Const => BindingKind::Const,
            VarDeclKind::Using | VarDeclKind::AwaitUsing => {
                return self.unsupported("`using` in for-of heads");
            }
        };
        let locals_mark = self.locals_top;
        let next_mark = self.next_reg;
        let mut atoms = Vec::new();
        pattern_atoms(pattern, &mut atoms);
        let mut unique = Vec::new();
        for atom in atoms {
            if !unique.contains(&atom) {
                unique.push(atom);
            }
        }
        let mut scope_index = None;
        let mut rhs_tdz_scope = false;
        if binding_kind.is_lexical() {
            let setup = self.setup_loop_lexical_bindings(binding_kind, &unique, right, body)?;
            scope_index = setup.scope_index;
            rhs_tdz_scope = setup.rhs_tdz_scope;
        }
        let key_reg = self.alloc_local()?;
        let mark = self.next_reg;
        let value = self.compile_expr(right)?;
        let begin = self.emit_imm(op::FOR_OF_BEGIN, value, 0, 0, 0);
        self.next_reg = mark.max(self.locals_top);
        if rhs_tdz_scope && let Some(index) = scope_index {
            self.emit(op::EXIT_SCOPE, 0, 0, 0);
            let popped = self.unwind.pop();
            debug_assert_eq!(popped, Some(UnwindEntry::Env));
            self.emit_imm(op::ENTER_SCOPE, 0, 0, 0, index);
            self.unwind.push(UnwindEntry::Env);
        }
        let break_unwind_len = self.unwind.len();
        self.unwind.push(UnwindEntry::ForOf);
        let continue_unwind_len = self.unwind.len();
        let top = self.here();
        let next = self.emit_imm(op::FOR_OF_NEXT, key_reg, 0, 0, 0);
        self.compile_binding_pattern(pattern, key_reg, binding_kind)?;
        let body_mark = self.next_reg.max(self.locals_top);
        self.next_reg = body_mark;
        self.push_break_target(break_unwind_len, true, labels);
        self.push_continue_target(continue_unwind_len, labels);
        self.compile_stmt(body)?;
        self.next_reg = body_mark.max(self.locals_top);
        let continue_at = self.here();
        if let Some(index) = scope_index {
            self.emit_imm(op::ENTER_PER_ITERATION, 0, 0, 0, index);
        }
        self.emit_imm(op::JUMP, 0, 0, 0, top);
        let end = self.here();
        self.patch(begin, end);
        self.patch(next, end);
        self.patch_loop_targets(end, continue_at);
        let popped = self.unwind.pop();
        debug_assert_eq!(popped, Some(UnwindEntry::ForOf));
        if scope_index.is_some() {
            self.emit(op::EXIT_SCOPE, 0, 0, 0);
            let popped = self.unwind.pop();
            debug_assert_eq!(popped, Some(UnwindEntry::Env));
        }
        if binding_kind.is_lexical() {
            self.scopes.pop();
        }
        self.locals_top = locals_mark;
        self.next_reg = next_mark.max(locals_mark).max(self.locals_top);
        Ok(())
    }

    fn compile_for_of_expr_target(
        &mut self,
        target: &Expr,
        right: &Expr,
        body: &Stmt,
        labels: &[crux::AtomId],
    ) -> Result<(), JsError> {
        let locals_mark = self.locals_top;
        let next_mark = self.next_reg;
        let key_reg = self.alloc_local()?;
        let mark = self.next_reg;
        let value = self.compile_expr(right)?;
        let begin = self.emit_imm(op::FOR_OF_BEGIN, value, 0, 0, 0);
        self.next_reg = mark.max(self.locals_top);
        let break_unwind_len = self.unwind.len();
        self.unwind.push(UnwindEntry::ForOf);
        let continue_unwind_len = self.unwind.len();
        let top = self.here();
        let next = self.emit_imm(op::FOR_OF_NEXT, key_reg, 0, 0, 0);
        let loop_mark = self.next_reg.max(self.locals_top);
        self.next_reg = loop_mark;
        let mut target = target;
        while let ExprKind::Paren(inner) = &target.kind {
            target = inner;
        }
        match &target.kind {
            ExprKind::Array(_) | ExprKind::Object(_) => {
                self.compile_assignment_pattern(target, key_reg)?;
            }
            _ => {
                let prepared = self.prepare_pattern_target(target)?;
                self.commit_pattern_target(prepared, key_reg)?;
            }
        }
        self.next_reg = loop_mark;
        self.push_break_target(break_unwind_len, true, labels);
        self.push_continue_target(continue_unwind_len, labels);
        self.compile_stmt(body)?;
        self.next_reg = loop_mark;
        let continue_at = self.here();
        self.emit_imm(op::JUMP, 0, 0, 0, top);
        let end = self.here();
        self.patch(begin, end);
        self.patch(next, end);
        self.patch_loop_targets(end, continue_at);
        let popped = self.unwind.pop();
        debug_assert_eq!(popped, Some(UnwindEntry::ForOf));
        self.locals_top = locals_mark;
        self.next_reg = next_mark.max(locals_mark).max(self.locals_top);
        Ok(())
    }

    fn compile_for_of(
        &mut self,
        left: &ForBinding,
        right: &Expr,
        body: &Stmt,
        labels: &[crux::AtomId],
    ) -> Result<(), JsError> {
        match left {
            ForBinding::VarDecl {
                kind,
                pattern,
                init,
            } if !matches!(pattern, BindingPattern::Ident(_)) || init.is_some() => {
                if init.is_some() {
                    return self.unsupported("destructuring or initialized for-of heads");
                }
                return self.compile_for_of_decl_pattern(*kind, pattern, right, body, labels);
            }
            ForBinding::Expr(expr) if !matches!(expr.kind, ExprKind::Ident(_)) => {
                return self.compile_for_of_expr_target(expr, right, body, labels);
            }
            _ => {}
        }
        let head = match left {
            ForBinding::VarDecl {
                kind,
                pattern: BindingPattern::Ident(atom),
                init: None,
            } => match kind {
                VarDeclKind::Var => ForInHead::Var { atom: *atom },
                VarDeclKind::Let => ForInHead::Lexical {
                    atom: *atom,
                    kind: BindingKind::Let,
                },
                VarDeclKind::Const => ForInHead::Lexical {
                    atom: *atom,
                    kind: BindingKind::Const,
                },
                VarDeclKind::Using => ForInHead::Lexical {
                    atom: *atom,
                    kind: BindingKind::Const,
                },
                VarDeclKind::AwaitUsing => {
                    return self.unsupported("`await using` in for-of heads");
                }
            },
            ForBinding::VarDecl { .. } => {
                return self.unsupported("destructuring or initialized for-of heads");
            }
            ForBinding::Expr(expr) => match &expr.kind {
                ExprKind::Ident(atom) => ForInHead::Assign { atom: *atom },
                _ => return self.unsupported("member or complex for-of assignment targets"),
            },
        };
        let using_head = matches!(
            left,
            ForBinding::VarDecl {
                kind: VarDeclKind::Using,
                ..
            }
        );
        let locals_mark = self.locals_top;
        let next_mark = self.next_reg;
        let mut scope_index = None;
        let mut lexical_binding = None;
        let mut rhs_tdz_scope = false;
        if let ForInHead::Lexical { atom, kind } = head {
            let mut captured = HashSet::new();
            walk_expr(right, &mut captured, false);
            walk_stmt(body, &mut captured, false);
            let mut bindings = HashMap::new();
            let mut env_bindings = Vec::new();
            let storage = if self.force_env() || captured.contains(&atom) {
                let strict_const = kind == BindingKind::Const;
                env_bindings.push(EnvBindingDef {
                    name: atom,
                    mutable: !strict_const,
                    strict: strict_const,
                });
                Storage::Env
            } else {
                Storage::Register(self.alloc_local()?)
            };
            let binding = BindingRecord { kind, storage };
            bindings.insert(atom, binding);
            lexical_binding = Some((atom, binding));
            if !env_bindings.is_empty() || using_head || self.force_env() {
                let index = self.scope_defs.len() as u32;
                self.scope_defs.push(ScopeDef {
                    bindings: env_bindings,
                    catch_param: false,
                });
                scope_index = Some(index);
                rhs_tdz_scope = expr_mentions_atom(right, atom);
            }
            self.scopes.push(Scope {
                kind: ScopeKind::Block,
                bindings,
                has_env: scope_index.is_some(),
            });
            if let Some(index) = scope_index {
                self.emit_imm(op::ENTER_SCOPE, 0, 0, 0, index);
                self.unwind.push(UnwindEntry::Env);
            }
            if let BindingRecord {
                storage: Storage::Register(slot),
                ..
            } = binding
            {
                self.emit(op::INIT_TDZ, slot, 0, 0);
            }
        }
        let direct_slot = if let Some((_, binding)) = lexical_binding {
            match binding.storage {
                Storage::Register(slot) => Some(slot),
                Storage::Env => None,
            }
        } else if matches!(head, ForInHead::Var { .. }) {
            let atom = match head {
                ForInHead::Var { atom } => atom,
                _ => {
                    return self.unsupported("for-of head without a binding");
                }
            };
            match self.resolve_local(atom) {
                Some(binding)
                    if !binding.kind.is_lexical()
                        && let Storage::Register(slot) = binding.storage =>
                {
                    Some(slot)
                }
                _ => None,
            }
        } else {
            None
        };
        let key_reg = match direct_slot {
            Some(slot) => slot,
            None => self.alloc_local()?,
        };
        let mark = self.next_reg;
        let value = self.compile_expr(right)?;
        let begin = self.emit_imm(op::FOR_OF_BEGIN, value, 0, 0, 0);
        self.next_reg = mark.max(self.locals_top);
        if rhs_tdz_scope && let Some(index) = scope_index {
            self.emit(op::EXIT_SCOPE, 0, 0, 0);
            let popped = self.unwind.pop();
            debug_assert_eq!(popped, Some(UnwindEntry::Env));
            self.emit_imm(op::ENTER_SCOPE, 0, 0, 0, index);
            self.unwind.push(UnwindEntry::Env);
        }
        let break_unwind_len = self.unwind.len();
        self.unwind.push(UnwindEntry::ForOf);
        let continue_unwind_len = self.unwind.len();
        let top = self.here();
        let next = self.emit_imm(op::FOR_OF_NEXT, key_reg, 0, 0, 0);
        if using_head {
            self.emit(op::USING_INIT, key_reg, 0, 0);
        }
        if direct_slot.is_none() {
            if let Some((atom, binding)) = lexical_binding {
                self.emit_init_binding(atom, binding, key_reg);
            } else {
                let atom = match head {
                    ForInHead::Var { atom } | ForInHead::Assign { atom } => atom,
                    ForInHead::Lexical { .. } => {
                        return self.unsupported("for-of lexical head without a binding");
                    }
                };
                match self.resolve_local(atom) {
                    Some(binding) => self.emit_store_binding(atom, binding, key_reg),
                    None => match head {
                        ForInHead::Assign { .. } => {
                            let status = self.alloc()?;
                            let name = self.intern_global_name(atom);
                            self.emit_imm(op::RESOLVE_GLOBAL_ASSIGN, status, 0, 0, name);
                            self.emit_imm(op::STORE_GLOBAL_CHECKED, key_reg, status, 0, name);
                            self.next_reg = mark.max(self.locals_top);
                        }
                        _ => self.emit_store_global(key_reg, atom),
                    },
                }
            }
        }
        let body_mark = self.next_reg.max(self.locals_top);
        self.next_reg = body_mark;
        self.push_break_target(break_unwind_len, true, labels);
        self.push_continue_target(continue_unwind_len, labels);
        let body_result = self.compile_stmt(body);
        body_result?;
        self.next_reg = body_mark.max(self.locals_top);
        let continue_at = self.here();
        if using_head {
            if let Some(index) = scope_index {
                self.emit(op::EXIT_SCOPE, 0, 0, 0);
                self.emit_imm(op::ENTER_SCOPE, 0, 0, 0, index);
            }
        } else if let Some(index) = scope_index {
            self.emit_imm(op::ENTER_PER_ITERATION, 0, 0, 0, index);
        }
        self.emit_imm(op::JUMP, 0, 0, 0, top);
        let end = self.here();
        self.patch(begin, end);
        self.patch(next, end);
        self.patch_loop_targets(end, continue_at);
        let popped = self.unwind.pop();
        debug_assert_eq!(popped, Some(UnwindEntry::ForOf));
        if scope_index.is_some() {
            self.emit(op::EXIT_SCOPE, 0, 0, 0);
            let popped = self.unwind.pop();
            debug_assert_eq!(popped, Some(UnwindEntry::Env));
        }
        if matches!(head, ForInHead::Lexical { .. }) {
            self.scopes.pop();
        }
        self.locals_top = locals_mark;
        self.next_reg = next_mark.max(locals_mark).max(self.locals_top);
        Ok(())
    }

    fn compile_for_inner(
        &mut self,
        init: Option<&ForInit>,
        test: Option<&Expr>,
        update: Option<&Expr>,
        body: &Stmt,
        labels: &[crux::AtomId],
    ) -> Result<(), JsError> {
        if let Some(ForInit::VarDecl { kind, decls }) = init
            && *kind != VarDeclKind::Var
        {
            return self.compile_lexical_for(*kind, decls, test, update, body, labels);
        }
        if self.fuse && self.try_compile_int_for(init, test, update, body)? {
            return Ok(());
        }
        if self.try_compile_builder_for(init, test, update, body)? {
            return Ok(());
        }
        let mark = self.next_reg;
        if let Some(init) = init {
            match init {
                ForInit::Expr(expr) => {
                    self.compile_expr_discard(expr)?;
                }
                ForInit::VarDecl { kind, decls } => {
                    if *kind != VarDeclKind::Var {
                        return self.unsupported("`let`/`const` in for heads");
                    }
                    self.compile_var_decl(*kind, decls)?;
                }
            }
            self.next_reg = mark.max(self.locals_top);
        }
        let top = self.here();
        let branch = if let Some(test) = test {
            let test = self.compile_expr(test)?;
            let branch = self.emit_imm(op::JUMP_IF_FALSE, test, 0, 0, 0);
            self.next_reg = mark.max(self.locals_top);
            Some(branch)
        } else {
            None
        };
        let unwind_len = self.unwind.len();
        self.push_break_target(unwind_len, true, labels);
        self.push_continue_target(unwind_len, labels);
        self.compile_stmt(body)?;
        self.next_reg = mark.max(self.locals_top);
        let continue_at = self.here();
        if let Some(update) = update {
            self.compile_expr_discard(update)?;
            self.next_reg = mark.max(self.locals_top);
        }
        self.emit_imm(op::JUMP, 0, 0, 0, top);
        let end = self.here();
        if let Some(branch) = branch {
            self.patch(branch, end);
        }
        self.patch_loop_targets(end, continue_at);
        Ok(())
    }

    fn local_register(&self, atom: crux::AtomId) -> Option<u8> {
        match self.resolve_local(atom)? {
            BindingRecord {
                kind: BindingKind::Var | BindingKind::Param,
                storage: Storage::Register(slot),
            } => Some(slot),
            _ => None,
        }
    }

    fn builder_guard(&self, slot: u8, guards: &mut Vec<u8>) -> bool {
        if guards.contains(&slot) {
            return true;
        }
        if guards.len() >= 2 {
            return false;
        }
        guards.push(slot);
        true
    }

    fn builder_numeric_expr(
        &self,
        expr: &Expr,
        s_atom: crux::AtomId,
        s_slot: u8,
        guards: &mut Vec<u8>,
    ) -> bool {
        match &expr.kind {
            ExprKind::Paren(inner) => self.builder_numeric_expr(inner, s_atom, s_slot, guards),
            ExprKind::Literal(syntax::ast::Literal::Number(_)) => true,
            ExprKind::Ident(atom) => {
                if *atom == s_atom {
                    return false;
                }
                let Some(slot) = self.local_register(*atom) else {
                    return false;
                };
                self.builder_guard(slot, guards)
            }
            ExprKind::Member(member) => {
                if member.optional {
                    return false;
                }
                let ExprKind::Ident(atom) = &member.object.kind else {
                    return false;
                };
                matches!(&member.property, MemberProperty::Name(name) if *name == crux::string::length_atom())
                    && self.local_register(*atom) == Some(s_slot)
            }
            ExprKind::Binary { op, left, right } => {
                matches!(
                    op,
                    BinaryOp::Add
                        | BinaryOp::Sub
                        | BinaryOp::Mul
                        | BinaryOp::Div
                        | BinaryOp::Rem
                        | BinaryOp::Exp
                        | BinaryOp::BitAnd
                        | BinaryOp::BitOr
                        | BinaryOp::BitXor
                        | BinaryOp::LeftShift
                        | BinaryOp::RightShift
                        | BinaryOp::UnsignedRightShift
                ) && self.builder_numeric_expr(left, s_atom, s_slot, guards)
                    && self.builder_numeric_expr(right, s_atom, s_slot, guards)
            }
            ExprKind::Unary {
                op: UnaryOp::Minus | UnaryOp::Plus | UnaryOp::BitNot,
                operand,
            } => self.builder_numeric_expr(operand, s_atom, s_slot, guards),
            _ => false,
        }
    }

    fn builder_validate_stmt(
        &self,
        stmt: &Stmt,
        s_atom: crux::AtomId,
        s_slot: u8,
        guards: &mut Vec<u8>,
        appends: &mut usize,
    ) -> bool {
        match &stmt.kind {
            StmtKind::Block(block) => block
                .stmts
                .iter()
                .all(|stmt| self.builder_validate_stmt(stmt, s_atom, s_slot, guards, appends)),
            StmtKind::Empty => true,
            StmtKind::Expr(expr) => {
                if let Some((atom, value)) = builder_append_parts(expr)
                    && atom == s_atom
                {
                    *appends += 1;
                    if matches!(&value.kind, ExprKind::Literal(syntax::ast::Literal::Str(_))) {
                        return true;
                    }
                    return self.builder_numeric_expr(value, s_atom, s_slot, guards);
                }
                match &expr.kind {
                    ExprKind::Assign { op, target, value } => {
                        if !matches!(
                            op,
                            AssignOp::Assign
                                | AssignOp::AddAssign
                                | AssignOp::SubAssign
                                | AssignOp::MulAssign
                                | AssignOp::LeftShiftAssign
                                | AssignOp::RightShiftAssign
                                | AssignOp::BitAndAssign
                                | AssignOp::BitXorAssign
                                | AssignOp::BitOrAssign
                        ) {
                            return false;
                        }
                        let ExprKind::Ident(atom) = &target.kind else {
                            return false;
                        };
                        let Some(slot) = self.local_register(*atom) else {
                            return false;
                        };
                        slot != s_slot
                            && self.builder_guard(slot, guards)
                            && self.builder_numeric_expr(value, s_atom, s_slot, guards)
                    }
                    ExprKind::Update { target, .. } => {
                        let ExprKind::Ident(atom) = &target.kind else {
                            return false;
                        };
                        let Some(slot) = self.local_register(*atom) else {
                            return false;
                        };
                        slot != s_slot && self.builder_guard(slot, guards)
                    }
                    _ => false,
                }
            }
            _ => false,
        }
    }

    fn builder_validate_update(
        &self,
        update: &Expr,
        s_atom: crux::AtomId,
        s_slot: u8,
        guards: &mut Vec<u8>,
    ) -> bool {
        match &update.kind {
            ExprKind::Update { target, .. } => {
                let ExprKind::Ident(atom) = &target.kind else {
                    return false;
                };
                let Some(slot) = self.local_register(*atom) else {
                    return false;
                };
                slot != s_slot && self.builder_guard(slot, guards)
            }
            ExprKind::Assign { op, target, value } => {
                if !matches!(
                    op,
                    AssignOp::Assign
                        | AssignOp::AddAssign
                        | AssignOp::SubAssign
                        | AssignOp::MulAssign
                        | AssignOp::LeftShiftAssign
                        | AssignOp::RightShiftAssign
                        | AssignOp::BitAndAssign
                        | AssignOp::BitXorAssign
                        | AssignOp::BitOrAssign
                ) {
                    return false;
                }
                let ExprKind::Ident(atom) = &target.kind else {
                    return false;
                };
                let Some(slot) = self.local_register(*atom) else {
                    return false;
                };
                slot != s_slot
                    && self.builder_guard(slot, guards)
                    && self.builder_numeric_expr(value, s_atom, s_slot, guards)
            }
            _ => false,
        }
    }

    fn analyze_builder_for(
        &self,
        test: &Expr,
        update: &Expr,
        body: &Stmt,
    ) -> Option<BuilderLoopPlan> {
        if !self.is_function {
            return None;
        }
        let mut append_atoms = Vec::new();
        collect_builder_appends_stmt(body, &mut append_atoms);
        if append_atoms.is_empty() {
            return None;
        }
        let test = unwrap_paren_expr(test);
        let ExprKind::Binary { op, left, right } = &test.kind else {
            return None;
        };
        if !matches!(
            op,
            BinaryOp::LessThan
                | BinaryOp::LessEqual
                | BinaryOp::GreaterThan
                | BinaryOp::GreaterEqual
        ) {
            return None;
        }
        for s_atom in append_atoms {
            let Some(s_slot) = self.local_register(s_atom) else {
                continue;
            };
            let mut guards = Vec::new();
            let mut appends = 0;
            if !self.builder_validate_stmt(body, s_atom, s_slot, &mut guards, &mut appends) {
                continue;
            }
            if appends == 0 {
                continue;
            }
            if !self.builder_numeric_expr(left, s_atom, s_slot, &mut guards)
                || !self.builder_numeric_expr(right, s_atom, s_slot, &mut guards)
            {
                continue;
            }
            if !self.builder_validate_update(update, s_atom, s_slot, &mut guards) {
                continue;
            }
            if guards.len() > 2 {
                continue;
            }
            return Some(BuilderLoopPlan {
                slot: s_slot,
                guard1: guards.first().copied().unwrap_or(255),
                guard2: guards.get(1).copied().unwrap_or(255),
            });
        }
        None
    }

    fn try_compile_builder_for(
        &mut self,
        init: Option<&ForInit>,
        test: Option<&Expr>,
        update: Option<&Expr>,
        body: &Stmt,
    ) -> Result<bool, JsError> {
        let (Some(test), Some(update)) = (test, update) else {
            return Ok(false);
        };
        let Some(plan) = self.analyze_builder_for(test, update, body) else {
            return Ok(false);
        };
        let mark = self.next_reg;
        if let Some(init) = init {
            match init {
                ForInit::Expr(expr) => {
                    self.compile_expr_discard(expr)?;
                }
                ForInit::VarDecl { kind, decls } => {
                    if *kind != VarDeclKind::Var {
                        return self.unsupported("`let`/`const` in for heads");
                    }
                    self.compile_var_decl(*kind, decls)?;
                }
            }
            self.next_reg = mark.max(self.locals_top);
        }
        let enter = self.emit_imm(op::BUILDER_ENTER, plan.slot, plan.guard1, plan.guard2, 0);
        self.builder = Some(BuilderCtx { slot: plan.slot });
        let top = self.here();
        let test_reg = self.compile_expr(test)?;
        let branch = self.emit_imm(op::JUMP_IF_FALSE, test_reg, 0, 0, 0);
        self.next_reg = mark.max(self.locals_top);
        self.compile_stmt(body)?;
        self.next_reg = mark.max(self.locals_top);
        self.compile_expr_discard(update)?;
        self.next_reg = mark.max(self.locals_top);
        self.emit_imm(op::JUMP, 0, 0, 0, top);
        let fast_exit = self.here();
        self.patch(branch, fast_exit);
        self.builder = None;
        self.emit(op::BUILDER_STORE, plan.slot, 0, 0);
        let skip = self.emit_imm(op::JUMP, 0, 0, 0, 0);
        let fallback = self.here();
        self.patch(enter, fallback);
        let fallback_top = self.here();
        let test_reg = self.compile_expr(test)?;
        let branch = self.emit_imm(op::JUMP_IF_FALSE, test_reg, 0, 0, 0);
        self.next_reg = mark.max(self.locals_top);
        self.compile_stmt(body)?;
        self.next_reg = mark.max(self.locals_top);
        self.compile_expr_discard(update)?;
        self.next_reg = mark.max(self.locals_top);
        self.emit_imm(op::JUMP, 0, 0, 0, fallback_top);
        let end = self.here();
        self.patch(branch, end);
        let after = self.here();
        self.patch(skip, after);
        self.next_reg = mark.max(self.locals_top);
        Ok(true)
    }

    fn compile_while(
        &mut self,
        stmt: &Stmt,
        test: &Expr,
        body: &Stmt,
        labels: &[crux::AtomId],
    ) -> Result<(), JsError> {
        let guard = self.begin_loop_sync(stmt);
        let result = self.compile_while_inner(test, body, labels);
        self.end_loop_sync(guard);
        result
    }

    fn compile_while_inner(
        &mut self,
        test: &Expr,
        body: &Stmt,
        labels: &[crux::AtomId],
    ) -> Result<(), JsError> {
        let mark = self.next_reg;
        let top = self.here();
        let test = self.compile_expr(test)?;
        let branch = self.emit_imm(op::JUMP_IF_FALSE, test, 0, 0, 0);
        self.next_reg = mark.max(self.locals_top);
        let unwind_len = self.unwind.len();
        self.push_break_target(unwind_len, true, labels);
        self.push_continue_target(unwind_len, labels);
        self.compile_stmt(body)?;
        self.next_reg = mark.max(self.locals_top);
        self.emit_imm(op::JUMP, 0, 0, 0, top);
        let end = self.here();
        self.patch(branch, end);
        self.patch_loop_targets(end, top);
        Ok(())
    }

    fn compile_do_while(
        &mut self,
        stmt: &Stmt,
        body: &Stmt,
        test: &Expr,
        labels: &[crux::AtomId],
    ) -> Result<(), JsError> {
        let guard = self.begin_loop_sync(stmt);
        let result = self.compile_do_while_inner(body, test, labels);
        self.end_loop_sync(guard);
        result
    }

    fn compile_do_while_inner(
        &mut self,
        body: &Stmt,
        test: &Expr,
        labels: &[crux::AtomId],
    ) -> Result<(), JsError> {
        let mark = self.next_reg;
        let top = self.here();
        let unwind_len = self.unwind.len();
        self.push_break_target(unwind_len, true, labels);
        self.push_continue_target(unwind_len, labels);
        self.compile_stmt(body)?;
        self.next_reg = mark.max(self.locals_top);
        let continue_at = self.here();
        let test = self.compile_expr(test)?;
        self.emit_imm(op::JUMP_IF_TRUE, test, 0, 0, top);
        let end = self.here();
        self.next_reg = mark.max(self.locals_top);
        self.patch_loop_targets(end, continue_at);
        Ok(())
    }
}

fn annex_b_entries(
    stmts: &[Stmt],
    suppress: impl Fn(crux::AtomId) -> bool,
) -> Vec<(crux::AtomId, crux::Span)> {
    let mut out = Vec::new();
    for (name, span, hoistable) in crate::script::annex_b_function_hoists(stmts) {
        if !hoistable {
            continue;
        }
        let atom = crux::intern_utf8(&name.to_string_lossy());
        if suppress(atom) {
            continue;
        }
        out.push((atom, span));
    }
    out
}

fn top_level_lexical_atoms(stmts: &[Stmt]) -> HashSet<crux::AtomId> {
    let mut out = HashSet::new();
    for stmt in stmts {
        match &stmt.kind {
            StmtKind::VarDecl { kind, decls } if *kind != VarDeclKind::Var => {
                for decl in decls {
                    let mut atoms = Vec::new();
                    pattern_atoms(&decl.pattern, &mut atoms);
                    out.extend(atoms);
                }
            }
            StmtKind::UsingDecl { decls, .. } => {
                for decl in decls {
                    let mut atoms = Vec::new();
                    pattern_atoms(&decl.pattern, &mut atoms);
                    out.extend(atoms);
                }
            }
            StmtKind::ClassDecl(class) => {
                if let Some(name) = class.name {
                    out.insert(name);
                }
            }
            _ => {}
        }
    }
    out
}

fn top_level_function_atoms(stmts: &[Stmt]) -> HashSet<crux::AtomId> {
    stmts
        .iter()
        .filter_map(|stmt| match &stmt.kind {
            StmtKind::FunctionDecl(function) => function.name,
            _ => None,
        })
        .collect()
}

pub(crate) fn is_unsupported(error: &JsError) -> bool {
    error.kind == ErrorKind::SyntaxError && error.message.starts_with("VM2 does not implement")
}

fn fallback_chunk(creation: FunctionCreation) -> Chunk {
    Chunk {
        code: vec![
            super::bytecode::pack(op::LOAD_UNDEFINED, 0, 0, 0),
            super::bytecode::pack(op::RETURN, 0, 0, 0),
        ],
        consts: Vec::new(),
        registers: 1,
        strict: false,
        dynamic_env: false,
        params: 0,
        scopes: Vec::new(),
        functions: Vec::new(),
        hoisted: Vec::new(),
        member_cells: Vec::new(),
        member_primitives: Vec::new(),
        global_names: Vec::new(),
        binding_cells: Vec::new(),
        call_cells: Vec::new(),
        supers: Vec::new(),
        int_regions: Vec::new(),
        has_int_regions: false,
        templates: Vec::new(),
        object_sites: Vec::new(),
        fast_objects: Vec::new(),
        template_objects: Vec::new(),
        classes: Vec::new(),
        context_free: false,
        env_leaf: false,
        method_leaf: false,
        needs_this: creation == FunctionCreation::Arrow,
        this_slot: None,
        script_slots: Vec::new().into_boxed_slice(),
        script_flushes: Vec::new(),
        rest_param: None,
    }
}

/// Whether `stmts` contain a `with` statement at any depth, without entering
/// nested function, arrow, method or class bodies (those compile separately
/// and analyse their own statements).
fn stmts_contain_with(stmts: &[Stmt]) -> bool {
    stmts.iter().any(stmt_contains_with)
}

fn stmt_contains_with(stmt: &Stmt) -> bool {
    match &stmt.kind {
        StmtKind::With { .. } => true,
        StmtKind::Block(block) => stmts_contain_with(&block.stmts),
        StmtKind::If {
            consequent,
            alternate,
            ..
        } => {
            stmt_contains_with(consequent)
                || alternate
                    .as_ref()
                    .is_some_and(|alternate| stmt_contains_with(alternate))
        }
        StmtKind::While { body, .. }
        | StmtKind::DoWhile { body, .. }
        | StmtKind::For { body, .. }
        | StmtKind::ForIn { body, .. }
        | StmtKind::ForOf { body, .. }
        | StmtKind::Labeled { body, .. } => stmt_contains_with(body),
        StmtKind::Try {
            block,
            handler,
            finalizer,
        } => {
            stmts_contain_with(&block.stmts)
                || handler
                    .as_ref()
                    .is_some_and(|handler| stmts_contain_with(&handler.body.stmts))
                || finalizer
                    .as_ref()
                    .is_some_and(|finalizer| stmts_contain_with(&finalizer.stmts))
        }
        StmtKind::Switch { cases, .. } => cases
            .iter()
            .any(|case| stmts_contain_with(&case.consequent)),
        StmtKind::FunctionDecl(_) | StmtKind::ClassDecl(_) => false,
        _ => false,
    }
}

fn vm2_slots_safe(stmts: &[Stmt], gate: &ScriptGate) -> bool {
    let eval = crux::intern_utf8("eval");
    let arguments = crux::intern_utf8("arguments");
    if stmts_contain_with(stmts)
        || gate
            .declared
            .iter()
            .any(|name| *name == eval || *name == arguments)
    {
        return false;
    }
    !references_dynamic_binding(stmts)
}

fn references_dynamic_binding(stmts: &[Stmt]) -> bool {
    let eval = crux::intern_utf8("eval");
    let arguments = crux::intern_utf8("arguments");
    let idents = referenced_identifiers(stmts);
    idents.contains(&eval) || idents.contains(&arguments)
}

fn referenced_identifiers(stmts: &[Stmt]) -> HashSet<crux::AtomId> {
    let mut idents = HashSet::new();
    for stmt in stmts {
        walk_stmt(stmt, &mut idents, true);
    }
    idents
}

/// Whether `callee` (parentheses stripped) is the identifier `eval`.
fn is_eval_ident(callee: &Expr) -> bool {
    let mut callee = callee;
    while let ExprKind::Paren(inner) = &callee.kind {
        callee = inner;
    }
    matches!(&callee.kind, ExprKind::Ident(atom) if *atom == crux::intern_utf8("eval"))
}

/// Whether `call` is a syntactically direct `eval` call: the callee is the
/// identifier `eval` (parentheses transparent) and the call is not optional.
fn is_direct_eval_call(call: &CallExpr) -> bool {
    !call.optional && is_eval_ident(&call.callee)
}

/// Whether `stmts` contain a direct `eval` call anywhere in their subtree,
/// including nested functions, arrows, classes, decorators and field/static
/// initializers.
fn contains_direct_eval_stmts(stmts: &[Stmt]) -> bool {
    stmts.iter().any(stmt_has_direct_eval)
}

fn function_source_has_direct_eval(
    params: &[BindingElement],
    stmts: Option<&[Stmt]>,
    arrow_expr: Option<&Expr>,
) -> bool {
    params.iter().any(binding_element_has_direct_eval)
        || stmts.is_some_and(contains_direct_eval_stmts)
        || arrow_expr.is_some_and(expr_has_direct_eval)
}

fn stmt_has_direct_eval(stmt: &Stmt) -> bool {
    match &stmt.kind {
        StmtKind::Block(block) => contains_direct_eval_stmts(&block.stmts),
        StmtKind::Empty | StmtKind::Break(_) | StmtKind::Continue(_) | StmtKind::Debugger => false,
        StmtKind::Expr(expr) | StmtKind::Throw(expr) => expr_has_direct_eval(expr),
        StmtKind::If {
            test,
            consequent,
            alternate,
        } => {
            expr_has_direct_eval(test)
                || stmt_has_direct_eval(consequent)
                || alternate
                    .as_ref()
                    .is_some_and(|alternate| stmt_has_direct_eval(alternate))
        }
        StmtKind::VarDecl { decls, .. } | StmtKind::UsingDecl { decls, .. } => {
            decls.iter().any(|decl| {
                pattern_has_direct_eval(&decl.pattern)
                    || decl.init.as_ref().is_some_and(expr_has_direct_eval)
            })
        }
        StmtKind::FunctionDecl(function) => function_has_direct_eval(function),
        StmtKind::ClassDecl(class) => class_has_direct_eval(class),
        StmtKind::Return(expr) => expr.as_ref().is_some_and(expr_has_direct_eval),
        StmtKind::Labeled { body, .. } => stmt_has_direct_eval(body),
        StmtKind::While { test, body } => expr_has_direct_eval(test) || stmt_has_direct_eval(body),
        StmtKind::DoWhile { body, test } => {
            stmt_has_direct_eval(body) || expr_has_direct_eval(test)
        }
        StmtKind::For {
            init,
            test,
            update,
            body,
        } => {
            init.as_ref().is_some_and(|init| match init {
                ForInit::Expr(expr) => expr_has_direct_eval(expr),
                ForInit::VarDecl { decls, .. } => decls.iter().any(|decl| {
                    pattern_has_direct_eval(&decl.pattern)
                        || decl.init.as_ref().is_some_and(expr_has_direct_eval)
                }),
            }) || test.as_ref().is_some_and(expr_has_direct_eval)
                || update.as_ref().is_some_and(expr_has_direct_eval)
                || stmt_has_direct_eval(body)
        }
        StmtKind::ForIn { left, right, body }
        | StmtKind::ForOf {
            left, right, body, ..
        } => {
            for_binding_has_direct_eval(left)
                || expr_has_direct_eval(right)
                || stmt_has_direct_eval(body)
        }
        StmtKind::Try {
            block,
            handler,
            finalizer,
        } => {
            contains_direct_eval_stmts(&block.stmts)
                || handler.as_ref().is_some_and(|handler| {
                    handler.param.as_ref().is_some_and(pattern_has_direct_eval)
                        || contains_direct_eval_stmts(&handler.body.stmts)
                })
                || finalizer
                    .as_ref()
                    .is_some_and(|finalizer| contains_direct_eval_stmts(&finalizer.stmts))
        }
        StmtKind::Switch {
            discriminant,
            cases,
        } => {
            expr_has_direct_eval(discriminant)
                || cases.iter().any(|case| {
                    case.test.as_ref().is_some_and(expr_has_direct_eval)
                        || contains_direct_eval_stmts(&case.consequent)
                })
        }
        StmtKind::With { object, body } => {
            expr_has_direct_eval(object) || stmt_has_direct_eval(body)
        }
    }
}

fn for_binding_has_direct_eval(left: &ForBinding) -> bool {
    match left {
        ForBinding::Expr(expr) => expr_has_direct_eval(expr),
        ForBinding::VarDecl { pattern, init, .. } => {
            pattern_has_direct_eval(pattern) || init.as_ref().is_some_and(expr_has_direct_eval)
        }
    }
}

fn function_has_direct_eval(function: &Function) -> bool {
    function.params.iter().any(binding_element_has_direct_eval)
        || contains_direct_eval_stmts(&function.body.stmts)
}

fn class_has_direct_eval(class: &Class) -> bool {
    class.decorators.iter().any(expr_has_direct_eval)
        || class.heritage.as_ref().is_some_and(expr_has_direct_eval)
        || class.elements.iter().any(|element| match element {
            ClassElement::Method {
                decorators,
                name,
                function,
                ..
            } => {
                decorators.iter().any(expr_has_direct_eval)
                    || class_element_name_has_direct_eval(name)
                    || function_has_direct_eval(function)
            }
            ClassElement::Get {
                decorators,
                name,
                body,
                ..
            } => {
                decorators.iter().any(expr_has_direct_eval)
                    || class_element_name_has_direct_eval(name)
                    || contains_direct_eval_stmts(&body.stmts)
            }
            ClassElement::Set {
                decorators,
                name,
                param,
                init,
                body,
                ..
            } => {
                decorators.iter().any(expr_has_direct_eval)
                    || class_element_name_has_direct_eval(name)
                    || pattern_has_direct_eval(param)
                    || init.as_ref().is_some_and(expr_has_direct_eval)
                    || contains_direct_eval_stmts(&body.stmts)
            }
            ClassElement::Field {
                decorators,
                name,
                init,
                ..
            } => {
                decorators.iter().any(expr_has_direct_eval)
                    || class_element_name_has_direct_eval(name)
                    || init.as_ref().is_some_and(expr_has_direct_eval)
            }
            ClassElement::StaticBlock(block) => contains_direct_eval_stmts(&block.stmts),
        })
}

fn class_element_name_has_direct_eval(name: &ClassElementName) -> bool {
    match name {
        ClassElementName::Property(property) => property_name_has_direct_eval(property),
        ClassElementName::Private(_) => false,
    }
}

fn expr_has_direct_eval(expr: &Expr) -> bool {
    match &expr.kind {
        ExprKind::Literal(_)
        | ExprKind::Ident(_)
        | ExprKind::This
        | ExprKind::Super
        | ExprKind::MetaProperty { .. } => false,
        ExprKind::Array(literal) => literal.elements.iter().any(|element| match element {
            ArrayElement::Hole => false,
            ArrayElement::Expr(expr) | ArrayElement::Spread(expr) => expr_has_direct_eval(expr),
        }),
        ExprKind::Object(literal) => literal.props.iter().any(|property| match property {
            ObjectProperty::Init { key, value, .. } => {
                property_name_has_direct_eval(key) || expr_has_direct_eval(value)
            }
            ObjectProperty::Method { key, function } => {
                property_name_has_direct_eval(key) || function_has_direct_eval(function)
            }
            ObjectProperty::Get { key, body, .. } => {
                property_name_has_direct_eval(key) || contains_direct_eval_stmts(&body.stmts)
            }
            ObjectProperty::Set {
                key,
                param,
                init,
                body,
                ..
            } => {
                property_name_has_direct_eval(key)
                    || pattern_has_direct_eval(param)
                    || init.as_ref().is_some_and(expr_has_direct_eval)
                    || contains_direct_eval_stmts(&body.stmts)
            }
            ObjectProperty::Spread(expr) => expr_has_direct_eval(expr),
        }),
        ExprKind::Function(function) => function_has_direct_eval(function),
        ExprKind::Class(class) => class_has_direct_eval(class),
        ExprKind::Unary { operand, .. } => expr_has_direct_eval(operand),
        ExprKind::Update { target, .. } => expr_has_direct_eval(target),
        ExprKind::Binary { left, right, .. } | ExprKind::Logical { left, right, .. } => {
            expr_has_direct_eval(left) || expr_has_direct_eval(right)
        }
        ExprKind::Assign { target, value, .. } => {
            expr_has_direct_eval(target) || expr_has_direct_eval(value)
        }
        ExprKind::Conditional {
            test,
            consequent,
            alternate,
        } => {
            expr_has_direct_eval(test)
                || expr_has_direct_eval(consequent)
                || expr_has_direct_eval(alternate)
        }
        ExprKind::PrivateIn { object, .. } => expr_has_direct_eval(object),
        ExprKind::Call(call) => {
            is_direct_eval_call(call)
                || expr_has_direct_eval(&call.callee)
                || call.args.iter().any(argument_has_direct_eval)
        }
        ExprKind::New(new) => {
            expr_has_direct_eval(&new.callee) || new.args.iter().any(argument_has_direct_eval)
        }
        ExprKind::Member(member) => {
            expr_has_direct_eval(&member.object)
                || match &member.property {
                    MemberProperty::Computed(key) => expr_has_direct_eval(key),
                    MemberProperty::Name(_) | MemberProperty::Private(_) => false,
                }
        }
        ExprKind::TaggedTemplate { tag, quasi } => {
            expr_has_direct_eval(tag) || quasi.exprs.iter().any(expr_has_direct_eval)
        }
        ExprKind::Template(template) => template.exprs.iter().any(expr_has_direct_eval),
        ExprKind::Arrow { params, body, .. } => {
            params.iter().any(binding_element_has_direct_eval)
                || match body {
                    syntax::ast::ArrowBody::Expr(expr) => expr_has_direct_eval(expr),
                    syntax::ast::ArrowBody::Block(block) => {
                        contains_direct_eval_stmts(&block.stmts)
                    }
                }
        }
        ExprKind::Paren(inner) => expr_has_direct_eval(inner),
        ExprKind::Sequence(exprs) => exprs.iter().any(expr_has_direct_eval),
        ExprKind::Yield { argument, .. } => argument
            .as_ref()
            .is_some_and(|argument| expr_has_direct_eval(argument)),
        ExprKind::Await(expr) => expr_has_direct_eval(expr),
        ExprKind::ImportCall {
            specifier, options, ..
        } => {
            expr_has_direct_eval(specifier)
                || options
                    .as_ref()
                    .is_some_and(|options| expr_has_direct_eval(options))
        }
    }
}

fn argument_has_direct_eval(argument: &Argument) -> bool {
    match argument {
        Argument::Expr(expr) | Argument::Spread(expr) => expr_has_direct_eval(expr),
    }
}

fn pattern_has_direct_eval(pattern: &BindingPattern) -> bool {
    match pattern {
        BindingPattern::Ident(_) => false,
        BindingPattern::Object(props) => props.iter().any(|prop| match prop {
            ObjectBindingProperty::Property { key, element, .. } => {
                property_name_has_direct_eval(key) || binding_element_has_direct_eval(element)
            }
            ObjectBindingProperty::Rest(element) => binding_element_has_direct_eval(element),
        }),
        BindingPattern::Array(elements) => elements.iter().any(|element| match element {
            ArrayBindingElement::Hole => false,
            ArrayBindingElement::Element(element) | ArrayBindingElement::Rest(element) => {
                binding_element_has_direct_eval(element)
            }
        }),
    }
}

fn binding_element_has_direct_eval(element: &BindingElement) -> bool {
    pattern_has_direct_eval(&element.pattern)
        || element.init.as_ref().is_some_and(expr_has_direct_eval)
}

fn property_name_has_direct_eval(name: &PropertyName) -> bool {
    match name {
        PropertyName::Computed(expr) => expr_has_direct_eval(expr),
        _ => false,
    }
}

fn script_references_arguments(stmts: &[Stmt]) -> bool {
    stmts_reference_arguments(stmts, false, crux::intern_utf8("arguments"))
}

fn function_scope_references_arguments(
    params: &[BindingElement],
    stmts: Option<&[Stmt]>,
    arrow_expr: Option<&Expr>,
) -> bool {
    let arguments = crux::intern_utf8("arguments");
    if params
        .iter()
        .any(|param| binding_element_references_arguments(param, true, arguments))
    {
        return true;
    }
    if arrow_expr.is_some_and(|expr| expr_references_arguments(expr, true, arguments)) {
        return true;
    }
    stmts.is_some_and(|stmts| stmts_reference_arguments(stmts, true, arguments))
}

/// Whether a function's own lexical scope references `arguments`. Nested arrows
/// inherit the enclosing `arguments` binding, so they are walked; nested
/// ordinary functions, methods, accessors and class field/static-block bodies
/// own their own scope and are skipped.
fn stmts_reference_arguments(
    stmts: &[Stmt],
    descend_arrows: bool,
    arguments: crux::AtomId,
) -> bool {
    stmts
        .iter()
        .any(|stmt| stmt_references_arguments(stmt, descend_arrows, arguments))
}

fn stmt_references_arguments(stmt: &Stmt, descend_arrows: bool, arguments: crux::AtomId) -> bool {
    match &stmt.kind {
        StmtKind::Block(block) => {
            stmts_reference_arguments(&block.stmts, descend_arrows, arguments)
        }
        StmtKind::Empty | StmtKind::Break(_) | StmtKind::Continue(_) | StmtKind::Debugger => false,
        StmtKind::Expr(expr) | StmtKind::Throw(expr) => {
            expr_references_arguments(expr, descend_arrows, arguments)
        }
        StmtKind::If {
            test,
            consequent,
            alternate,
        } => {
            expr_references_arguments(test, descend_arrows, arguments)
                || stmt_references_arguments(consequent, descend_arrows, arguments)
                || alternate.as_ref().is_some_and(|alternate| {
                    stmt_references_arguments(alternate, descend_arrows, arguments)
                })
        }
        StmtKind::VarDecl { decls, .. } | StmtKind::UsingDecl { decls, .. } => {
            decls.iter().any(|decl| {
                pattern_references_arguments(&decl.pattern, descend_arrows, arguments)
                    || decl.init.as_ref().is_some_and(|init| {
                        expr_references_arguments(init, descend_arrows, arguments)
                    })
            })
        }
        StmtKind::FunctionDecl(function) => function.name == Some(arguments),
        StmtKind::ClassDecl(class) => {
            class.name == Some(arguments)
                || class_references_arguments(class, descend_arrows, arguments)
        }
        StmtKind::Return(expr) => expr
            .as_ref()
            .is_some_and(|expr| expr_references_arguments(expr, descend_arrows, arguments)),
        StmtKind::Labeled { body, .. } => {
            stmt_references_arguments(body, descend_arrows, arguments)
        }
        StmtKind::With { object, body } => {
            expr_references_arguments(object, descend_arrows, arguments)
                || stmt_references_arguments(body, descend_arrows, arguments)
        }
        StmtKind::While { test, body } => {
            expr_references_arguments(test, descend_arrows, arguments)
                || stmt_references_arguments(body, descend_arrows, arguments)
        }
        StmtKind::DoWhile { body, test } => {
            stmt_references_arguments(body, descend_arrows, arguments)
                || expr_references_arguments(test, descend_arrows, arguments)
        }
        StmtKind::For {
            init,
            test,
            update,
            body,
        } => {
            init.as_ref().is_some_and(|init| match init {
                ForInit::Expr(expr) => expr_references_arguments(expr, descend_arrows, arguments),
                ForInit::VarDecl { decls, .. } => decls.iter().any(|decl| {
                    pattern_references_arguments(&decl.pattern, descend_arrows, arguments)
                        || decl.init.as_ref().is_some_and(|init| {
                            expr_references_arguments(init, descend_arrows, arguments)
                        })
                }),
            }) || test
                .as_ref()
                .is_some_and(|test| expr_references_arguments(test, descend_arrows, arguments))
                || update.as_ref().is_some_and(|update| {
                    expr_references_arguments(update, descend_arrows, arguments)
                })
                || stmt_references_arguments(body, descend_arrows, arguments)
        }
        StmtKind::ForIn { left, right, body }
        | StmtKind::ForOf {
            left, right, body, ..
        } => {
            (match left {
                ForBinding::Expr(expr) => {
                    expr_references_arguments(expr, descend_arrows, arguments)
                }
                ForBinding::VarDecl { pattern, init, .. } => {
                    pattern_references_arguments(pattern, descend_arrows, arguments)
                        || init.as_ref().is_some_and(|init| {
                            expr_references_arguments(init, descend_arrows, arguments)
                        })
                }
            }) || expr_references_arguments(right, descend_arrows, arguments)
                || stmt_references_arguments(body, descend_arrows, arguments)
        }
        StmtKind::Try {
            block,
            handler,
            finalizer,
        } => {
            stmts_reference_arguments(&block.stmts, descend_arrows, arguments)
                || handler.as_ref().is_some_and(|handler| {
                    handler.param.as_ref().is_some_and(|param| {
                        pattern_references_arguments(param, descend_arrows, arguments)
                    }) || stmts_reference_arguments(&handler.body.stmts, descend_arrows, arguments)
                })
                || finalizer.as_ref().is_some_and(|finalizer| {
                    stmts_reference_arguments(&finalizer.stmts, descend_arrows, arguments)
                })
        }
        StmtKind::Switch {
            discriminant,
            cases,
        } => {
            expr_references_arguments(discriminant, descend_arrows, arguments)
                || cases.iter().any(|case| {
                    case.test.as_ref().is_some_and(|test| {
                        expr_references_arguments(test, descend_arrows, arguments)
                    }) || stmts_reference_arguments(&case.consequent, descend_arrows, arguments)
                })
        }
    }
}

fn expr_references_arguments(expr: &Expr, descend_arrows: bool, arguments: crux::AtomId) -> bool {
    match &expr.kind {
        ExprKind::Ident(atom) => *atom == arguments,
        ExprKind::Literal(_)
        | ExprKind::This
        | ExprKind::Super
        | ExprKind::Function(_)
        | ExprKind::MetaProperty { .. } => false,
        ExprKind::Arrow { params, body, .. } => {
            if !descend_arrows {
                return false;
            }
            params
                .iter()
                .any(|param| binding_element_references_arguments(param, descend_arrows, arguments))
                || match body {
                    syntax::ast::ArrowBody::Expr(expr) => {
                        expr_references_arguments(expr, descend_arrows, arguments)
                    }
                    syntax::ast::ArrowBody::Block(block) => {
                        stmts_reference_arguments(&block.stmts, descend_arrows, arguments)
                    }
                }
        }
        ExprKind::Class(class) => class_references_arguments(class, descend_arrows, arguments),
        ExprKind::Array(literal) => literal.elements.iter().any(|element| match element {
            ArrayElement::Hole => false,
            ArrayElement::Expr(expr) | ArrayElement::Spread(expr) => {
                expr_references_arguments(expr, descend_arrows, arguments)
            }
        }),
        ExprKind::Object(literal) => literal.props.iter().any(|property| match property {
            ObjectProperty::Init { key, value, .. } => {
                property_name_references_arguments(key, descend_arrows, arguments)
                    || expr_references_arguments(value, descend_arrows, arguments)
            }
            ObjectProperty::Method { key, .. }
            | ObjectProperty::Get { key, .. }
            | ObjectProperty::Set { key, .. } => {
                property_name_references_arguments(key, descend_arrows, arguments)
            }
            ObjectProperty::Spread(expr) => {
                expr_references_arguments(expr, descend_arrows, arguments)
            }
        }),
        ExprKind::Unary { operand, .. } => {
            expr_references_arguments(operand, descend_arrows, arguments)
        }
        ExprKind::Update { target, .. } => {
            expr_references_arguments(target, descend_arrows, arguments)
        }
        ExprKind::Binary { left, right, .. } | ExprKind::Logical { left, right, .. } => {
            expr_references_arguments(left, descend_arrows, arguments)
                || expr_references_arguments(right, descend_arrows, arguments)
        }
        ExprKind::Assign { target, value, .. } => {
            expr_references_arguments(target, descend_arrows, arguments)
                || expr_references_arguments(value, descend_arrows, arguments)
        }
        ExprKind::Conditional {
            test,
            consequent,
            alternate,
        } => {
            expr_references_arguments(test, descend_arrows, arguments)
                || expr_references_arguments(consequent, descend_arrows, arguments)
                || expr_references_arguments(alternate, descend_arrows, arguments)
        }
        ExprKind::PrivateIn { object, .. } => {
            expr_references_arguments(object, descend_arrows, arguments)
        }
        ExprKind::Call(call) => {
            expr_references_arguments(&call.callee, descend_arrows, arguments)
                || call.args.iter().any(|argument| match argument {
                    Argument::Expr(expr) | Argument::Spread(expr) => {
                        expr_references_arguments(expr, descend_arrows, arguments)
                    }
                })
        }
        ExprKind::New(new) => {
            expr_references_arguments(&new.callee, descend_arrows, arguments)
                || new.args.iter().any(|argument| match argument {
                    Argument::Expr(expr) | Argument::Spread(expr) => {
                        expr_references_arguments(expr, descend_arrows, arguments)
                    }
                })
        }
        ExprKind::Member(member) => {
            expr_references_arguments(&member.object, descend_arrows, arguments)
                || match &member.property {
                    MemberProperty::Computed(key) => {
                        expr_references_arguments(key, descend_arrows, arguments)
                    }
                    MemberProperty::Name(_) | MemberProperty::Private(_) => false,
                }
        }
        ExprKind::TaggedTemplate { tag, quasi } => {
            expr_references_arguments(tag, descend_arrows, arguments)
                || quasi
                    .exprs
                    .iter()
                    .any(|expr| expr_references_arguments(expr, descend_arrows, arguments))
        }
        ExprKind::Template(template) => template
            .exprs
            .iter()
            .any(|expr| expr_references_arguments(expr, descend_arrows, arguments)),
        ExprKind::Paren(inner) => expr_references_arguments(inner, descend_arrows, arguments),
        ExprKind::Sequence(exprs) => exprs
            .iter()
            .any(|expr| expr_references_arguments(expr, descend_arrows, arguments)),
        ExprKind::Yield { argument, .. } => argument
            .as_ref()
            .is_some_and(|argument| expr_references_arguments(argument, descend_arrows, arguments)),
        ExprKind::Await(expr) => expr_references_arguments(expr, descend_arrows, arguments),
        ExprKind::ImportCall {
            specifier, options, ..
        } => {
            expr_references_arguments(specifier, descend_arrows, arguments)
                || options.as_ref().is_some_and(|options| {
                    expr_references_arguments(options, descend_arrows, arguments)
                })
        }
    }
}

fn pattern_references_arguments(
    pattern: &BindingPattern,
    descend_arrows: bool,
    arguments: crux::AtomId,
) -> bool {
    match pattern {
        BindingPattern::Ident(atom) => *atom == arguments,
        BindingPattern::Object(props) => props.iter().any(|prop| match prop {
            ObjectBindingProperty::Property { key, element, .. } => {
                matches!(key, PropertyName::Computed(expr) if expr_references_arguments(expr, descend_arrows, arguments))
                    || binding_element_references_arguments(element, descend_arrows, arguments)
            }
            ObjectBindingProperty::Rest(element) => {
                binding_element_references_arguments(element, descend_arrows, arguments)
            }
        }),
        BindingPattern::Array(elements) => elements.iter().any(|element| match element {
            ArrayBindingElement::Hole => false,
            ArrayBindingElement::Element(element)
            | ArrayBindingElement::Rest(element) => {
                binding_element_references_arguments(element, descend_arrows, arguments)
            }
        }),
    }
}

fn binding_element_references_arguments(
    element: &BindingElement,
    descend_arrows: bool,
    arguments: crux::AtomId,
) -> bool {
    pattern_references_arguments(&element.pattern, descend_arrows, arguments)
        || element
            .init
            .as_ref()
            .is_some_and(|init| expr_references_arguments(init, descend_arrows, arguments))
}

fn property_name_references_arguments(
    name: &PropertyName,
    descend_arrows: bool,
    arguments: crux::AtomId,
) -> bool {
    match name {
        PropertyName::Computed(expr) => expr_references_arguments(expr, descend_arrows, arguments),
        _ => false,
    }
}

fn class_references_arguments(
    class: &Class,
    descend_arrows: bool,
    arguments: crux::AtomId,
) -> bool {
    class
        .decorators
        .iter()
        .any(|expr| expr_references_arguments(expr, descend_arrows, arguments))
        || class
            .heritage
            .as_ref()
            .is_some_and(|heritage| expr_references_arguments(heritage, descend_arrows, arguments))
        || class.elements.iter().any(|element| match element {
            ClassElement::Method {
                decorators, name, ..
            }
            | ClassElement::Get {
                decorators, name, ..
            }
            | ClassElement::Set {
                decorators, name, ..
            } => {
                decorators
                    .iter()
                    .any(|expr| expr_references_arguments(expr, descend_arrows, arguments))
                    || class_element_name_references_arguments(name, descend_arrows, arguments)
            }
            ClassElement::Field {
                decorators, name, ..
            } => {
                decorators
                    .iter()
                    .any(|expr| expr_references_arguments(expr, descend_arrows, arguments))
                    || class_element_name_references_arguments(name, descend_arrows, arguments)
            }
            ClassElement::StaticBlock(_) => false,
        })
}

fn class_element_name_references_arguments(
    name: &ClassElementName,
    descend_arrows: bool,
    arguments: crux::AtomId,
) -> bool {
    match name {
        ClassElementName::Property(property) => {
            property_name_references_arguments(property, descend_arrows, arguments)
        }
        ClassElementName::Private(_) => false,
    }
}

fn is_class_constructor_element(name: &ClassElementName, function: &Function) -> bool {
    let named_constructor = match name {
        ClassElementName::Property(PropertyName::Ident(atom) | PropertyName::Str(atom)) => {
            crux::lookup(*atom) == JsString::from_utf8("constructor")
        }
        _ => false,
    };
    named_constructor && !function.is_async && !function.is_generator
}

fn build_function_template(
    source: &FunctionSource,
    creation: FunctionCreation,
    enclosing_strict: bool,
    fuse: bool,
    derived_constructor: bool,
    enclosing_with: bool,
) -> Result<FunctionTemplate, JsError> {
    let (param_elems, body_stmts, arrow_expr, body_strict): (
        &[BindingElement],
        Option<&[Stmt]>,
        Option<&Expr>,
        bool,
    ) = match source {
        FunctionSource::Ordinary(function) => {
            if function.is_async || function.is_generator {
                return Err(unsupported_error("async and generator functions"));
            }
            (
                function.params.as_slice(),
                Some(function.body.stmts.as_slice()),
                None,
                enclosing_strict || body_has_use_strict(&function.body),
            )
        }
        FunctionSource::Arrow {
            is_async,
            params,
            body,
            ..
        } => {
            if *is_async {
                return Err(unsupported_error("async arrow functions"));
            }
            match body {
                syntax::ast::ArrowBody::Block(block) => (
                    params.as_slice(),
                    Some(block.stmts.as_slice()),
                    None,
                    enclosing_strict || body_has_use_strict(block),
                ),
                syntax::ast::ArrowBody::Expr(expr) => (
                    params.as_slice(),
                    None,
                    Some(expr.as_ref()),
                    enclosing_strict,
                ),
            }
        }
        FunctionSource::Accessor { params, body, .. } => (
            params.as_slice(),
            Some(body.stmts.as_slice()),
            None,
            enclosing_strict || body_has_use_strict(body),
        ),
    };

    if function_scope_references_arguments(param_elems, body_stmts, arrow_expr) {
        return Err(unsupported_error("`arguments`"));
    }
    if function_source_has_direct_eval(param_elems, body_stmts, arrow_expr) {
        return Err(unsupported_error("direct `eval`"));
    }

    if simple_params(param_elems) {
        let mut param_atoms = Vec::new();
        for param in param_elems {
            let BindingPattern::Ident(atom) = &param.pattern else {
                unreachable!("simple_params guarantees identifiers");
            };
            if param_atoms.contains(atom) {
                return Err(unsupported_error("duplicate parameters"));
            }
            param_atoms.push(*atom);
        }
    }
    let params_count = u16::try_from(param_elems.len())
        .map_err(|_| unsupported_error("more than 256 parameters"))?;
    if params_count > 255 {
        return Err(unsupported_error("more than 256 parameters"));
    }
    let initial_slots = params_count.max(1);
    let mut compiler = Compiler::new(body_strict, params_count, initial_slots, fuse);
    compiler.is_function = true;
    compiler.is_arrow = creation == FunctionCreation::Arrow;
    compiler.has_with = body_stmts.is_some_and(stmts_contain_with);
    compiler.may_with_closure = enclosing_with;
    // A derived constructor's `this` is uninitialized until `super()` binds
    // it: keep `this` in a FunctionEnv instead of a direct frame slot so a
    // read before `super()` throws and `SUPER_CALL` can bind it.
    if derived_constructor {
        compiler.needs_this = true;
        compiler.captured_this = true;
    }
    compiler.compile_function_body(param_elems, body_stmts.unwrap_or(&[]), arrow_expr)?;
    compiler.rewrite_direct_this();
    let this_writes = compiler.this_writes;
    let chunk = Rc::new(compiler.finish());
    Ok(FunctionTemplate {
        chunk,
        source: source.clone(),
        creation,
        enclosing_strict,
        fallback: false,
        this_writes,
        registered: std::cell::Cell::new(false),
        site: crate::function::SiteCell::default(),
    })
}

fn context_free_code(code: &[u32], consts: &[Value], allow_env_reads: bool) -> bool {
    let mut ip = 0;
    while ip < code.len() {
        let (opcode, _, _, _) = super::bytecode::unpack(code[ip]);
        match opcode {
            op::LOAD_GLOBAL if allow_env_reads => {
                if ip + 1 >= code.len() {
                    return false;
                }
                ip += 2;
            }
            op::MOVE
            | op::LOAD_LOCAL
            | op::STORE_LOCAL
            | op::LOAD_IMM
            | op::ADD_NUM
            | op::SUB_NUM
            | op::MUL_NUM
            | op::DIV_NUM
            | op::REM_NUM
            | op::EXP_NUM
            | op::BIT_AND_NUM
            | op::BIT_OR_NUM
            | op::BIT_XOR_NUM
            | op::SHL_NUM
            | op::SHR_NUM
            | op::USHR_NUM => {
                if super::bytecode::has_imm(opcode) {
                    if ip + 1 >= code.len() {
                        return false;
                    }
                    ip += 2;
                } else {
                    ip += 1;
                }
            }
            op::LOAD_CONST => {
                let Some(index) = code.get(ip + 1).copied() else {
                    return false;
                };
                if !consts
                    .get(index as usize)
                    .is_some_and(|value| value.is_number())
                {
                    return false;
                }
                ip += 2;
            }
            op::RETURN => return true,
            _ => return false,
        }
    }
    false
}

fn method_leaf_code(code: &[u32], consts: &[Value], this_slot: u8) -> bool {
    let mut ip = 0;
    let mut wrote = false;
    let mut holds_this = [false; 256];
    holds_this[this_slot as usize] = true;
    while ip < code.len() {
        let (opcode, a, b, c) = super::bytecode::unpack(code[ip]);
        match opcode {
            op::MOVE | op::LOAD_LOCAL | op::STORE_LOCAL => {
                if a == this_slot {
                    return false;
                }
                holds_this[a as usize] = holds_this[b as usize];
                ip += 1;
            }
            op::LOAD_IMM => {
                if a == this_slot || ip + 1 >= code.len() {
                    return false;
                }
                holds_this[a as usize] = false;
                ip += 2;
            }
            op::LOAD_CONST => {
                let Some(index) = code.get(ip + 1).copied() else {
                    return false;
                };
                if a == this_slot
                    || !consts
                        .get(index as usize)
                        .is_some_and(|value| value.is_number())
                {
                    return false;
                }
                holds_this[a as usize] = false;
                ip += 2;
            }
            op::ADD_NUM
            | op::SUB_NUM
            | op::MUL_NUM
            | op::DIV_NUM
            | op::REM_NUM
            | op::EXP_NUM
            | op::BIT_AND_NUM
            | op::BIT_OR_NUM
            | op::BIT_XOR_NUM
            | op::SHL_NUM
            | op::SHR_NUM
            | op::USHR_NUM => {
                if wrote || a == this_slot {
                    return false;
                }
                holds_this[a as usize] = false;
                ip += 1;
            }
            op::GET_PROP_NAME => {
                if ip + 1 >= code.len() || a == this_slot || !holds_this[b as usize] {
                    return false;
                }
                let _ = c;
                holds_this[a as usize] = false;
                ip += 2;
            }
            op::SET_PROP_NAME => {
                if ip + 1 >= code.len() || !holds_this[a as usize] {
                    return false;
                }
                wrote = true;
                ip += 2;
            }
            op::RETURN => return true,
            _ => return false,
        }
    }
    false
}

fn simple_params(params: &[BindingElement]) -> bool {
    params.iter().all(|param| {
        !param.rest && param.init.is_none() && matches!(param.pattern, BindingPattern::Ident(_))
    })
}

fn body_has_use_strict(block: &syntax::ast::Block) -> bool {
    for stmt in &block.stmts {
        let StmtKind::Expr(expr) = &stmt.kind else {
            return false;
        };
        let ExprKind::Literal(syntax::ast::Literal::Str(units)) = &expr.kind else {
            return false;
        };
        if crate::function::is_use_strict(units) {
            return true;
        }
    }
    false
}

fn pattern_atom(pattern: &BindingPattern) -> Result<crux::AtomId, JsError> {
    match pattern {
        BindingPattern::Ident(atom) => Ok(*atom),
        _ => Err(unsupported_error("destructuring declarations")),
    }
}

fn pattern_atoms(pattern: &BindingPattern, out: &mut Vec<crux::AtomId>) {
    match pattern {
        BindingPattern::Ident(atom) => out.push(*atom),
        BindingPattern::Object(props) => {
            for prop in props {
                match prop {
                    ObjectBindingProperty::Property { element, .. }
                    | ObjectBindingProperty::Rest(element) => {
                        pattern_atoms(&element.pattern, out);
                    }
                }
            }
        }
        BindingPattern::Array(elements) => {
            for element in elements {
                match element {
                    syntax::ast::ArrayBindingElement::Hole => {}
                    syntax::ast::ArrayBindingElement::Element(element)
                    | syntax::ast::ArrayBindingElement::Rest(element) => {
                        pattern_atoms(&element.pattern, out);
                    }
                }
            }
        }
    }
}

fn collect_var_atoms(stmt: &Stmt, out: &mut Vec<crux::AtomId>) -> Result<(), JsError> {
    match &stmt.kind {
        StmtKind::VarDecl { kind, decls } if *kind == VarDeclKind::Var => {
            for decl in decls {
                pattern_atoms(&decl.pattern, out);
            }
        }
        StmtKind::Block(block) => {
            for inner in &block.stmts {
                collect_var_atoms(inner, out)?;
            }
        }
        StmtKind::If {
            consequent,
            alternate,
            ..
        } => {
            collect_var_atoms(consequent, out)?;
            if let Some(alternate) = alternate {
                collect_var_atoms(alternate, out)?;
            }
        }
        StmtKind::While { body, .. } | StmtKind::DoWhile { body, .. } => {
            collect_var_atoms(body, out)?;
        }
        StmtKind::For { init, body, .. } => {
            if let Some(ForInit::VarDecl { kind, decls }) = init
                && *kind == VarDeclKind::Var
            {
                for decl in decls {
                    pattern_atoms(&decl.pattern, out);
                }
            }
            collect_var_atoms(body, out)?;
        }
        StmtKind::ForIn { left, body, .. } | StmtKind::ForOf { left, body, .. } => {
            if let syntax::ast::ForBinding::VarDecl { kind, pattern, .. } = left
                && *kind == VarDeclKind::Var
            {
                pattern_atoms(pattern, out);
            }
            collect_var_atoms(body, out)?;
        }
        StmtKind::Try {
            block,
            handler,
            finalizer,
        } => {
            for inner in &block.stmts {
                collect_var_atoms(inner, out)?;
            }
            if let Some(handler) = handler {
                for inner in &handler.body.stmts {
                    collect_var_atoms(inner, out)?;
                }
            }
            if let Some(finalizer) = finalizer {
                for inner in &finalizer.stmts {
                    collect_var_atoms(inner, out)?;
                }
            }
        }
        StmtKind::Switch { cases, .. } => {
            for case in cases {
                for inner in &case.consequent {
                    collect_var_atoms(inner, out)?;
                }
            }
        }
        StmtKind::With { body, .. } | StmtKind::Labeled { body, .. } => {
            collect_var_atoms(body, out)?;
        }
        _ => {}
    }
    Ok(())
}

fn captured_names_for_stmts(stmts: &[Stmt]) -> HashSet<crux::AtomId> {
    let mut names = HashSet::new();
    for stmt in stmts {
        walk_stmt(stmt, &mut names, false);
    }
    names
}

fn walk_stmt(stmt: &Stmt, out: &mut HashSet<crux::AtomId>, in_function: bool) {
    match &stmt.kind {
        StmtKind::Block(block) => {
            for inner in &block.stmts {
                walk_stmt(inner, out, in_function);
            }
        }
        StmtKind::Expr(expr) | StmtKind::Throw(expr) => walk_expr(expr, out, in_function),
        StmtKind::If {
            test,
            consequent,
            alternate,
        } => {
            walk_expr(test, out, in_function);
            walk_stmt(consequent, out, in_function);
            if let Some(alternate) = alternate {
                walk_stmt(alternate, out, in_function);
            }
        }
        StmtKind::VarDecl { decls, .. } => {
            for decl in decls {
                walk_pattern_defaults(&decl.pattern, out, in_function);
                if let Some(init) = &decl.init {
                    walk_expr(init, out, in_function);
                }
            }
        }
        StmtKind::UsingDecl { decls, .. } => {
            for decl in decls {
                walk_pattern_defaults(&decl.pattern, out, in_function);
                if let Some(init) = &decl.init {
                    walk_expr(init, out, in_function);
                }
            }
        }
        StmtKind::FunctionDecl(function) => walk_function(function, out),
        StmtKind::Return(expr) => {
            if let Some(expr) = expr {
                walk_expr(expr, out, in_function);
            }
        }
        StmtKind::Labeled { body, .. } => {
            walk_stmt(body, out, in_function);
        }
        StmtKind::With { object, body } => {
            walk_expr(object, out, in_function);
            walk_stmt(body, out, in_function);
        }
        StmtKind::While { test, body } => {
            walk_expr(test, out, in_function);
            walk_stmt(body, out, in_function);
        }
        StmtKind::DoWhile { body, test } => {
            walk_stmt(body, out, in_function);
            walk_expr(test, out, in_function);
        }
        StmtKind::For {
            init,
            test,
            update,
            body,
        } => {
            if let Some(init) = init {
                match init {
                    ForInit::Expr(expr) => walk_expr(expr, out, in_function),
                    ForInit::VarDecl { decls, .. } => {
                        for decl in decls {
                            walk_pattern_defaults(&decl.pattern, out, in_function);
                            if let Some(expr) = &decl.init {
                                walk_expr(expr, out, in_function);
                            }
                        }
                    }
                }
            }
            if let Some(test) = test {
                walk_expr(test, out, in_function);
            }
            if let Some(update) = update {
                walk_expr(update, out, in_function);
            }
            walk_stmt(body, out, in_function);
        }
        StmtKind::ForIn { left, right, body }
        | StmtKind::ForOf {
            left, right, body, ..
        } => {
            match left {
                syntax::ast::ForBinding::Expr(expr) => walk_expr(expr, out, in_function),
                syntax::ast::ForBinding::VarDecl { pattern, init, .. } => {
                    walk_pattern_defaults(pattern, out, in_function);
                    if let Some(expr) = init {
                        walk_expr(expr, out, in_function);
                    }
                }
            }
            walk_expr(right, out, in_function);
            walk_stmt(body, out, in_function);
        }
        StmtKind::Try {
            block,
            handler,
            finalizer,
        } => {
            for inner in &block.stmts {
                walk_stmt(inner, out, in_function);
            }
            if let Some(handler) = handler {
                if let Some(param) = &handler.param {
                    walk_pattern_defaults(param, out, in_function);
                }
                for inner in &handler.body.stmts {
                    walk_stmt(inner, out, in_function);
                }
            }
            if let Some(finalizer) = finalizer {
                for inner in &finalizer.stmts {
                    walk_stmt(inner, out, in_function);
                }
            }
        }
        StmtKind::Switch {
            discriminant,
            cases,
        } => {
            walk_expr(discriminant, out, in_function);
            for case in cases {
                if let Some(test) = &case.test {
                    walk_expr(test, out, in_function);
                }
                for inner in &case.consequent {
                    walk_stmt(inner, out, in_function);
                }
            }
        }
        StmtKind::ClassDecl(class) => walk_class(class, out, in_function),
        StmtKind::Empty | StmtKind::Break(_) | StmtKind::Continue(_) | StmtKind::Debugger => {}
    }
}

fn walk_expr(expr: &Expr, out: &mut HashSet<crux::AtomId>, in_function: bool) {
    match &expr.kind {
        ExprKind::Literal(_) | ExprKind::This | ExprKind::Super => {}
        ExprKind::Ident(atom) => {
            if in_function {
                out.insert(*atom);
            }
        }
        ExprKind::Array(literal) => {
            for element in &literal.elements {
                match element {
                    ArrayElement::Hole => {}
                    ArrayElement::Expr(expr) | ArrayElement::Spread(expr) => {
                        walk_expr(expr, out, in_function);
                    }
                }
            }
        }
        ExprKind::Object(literal) => {
            for property in &literal.props {
                match property {
                    ObjectProperty::Init { key, value, .. } => {
                        walk_property_name(key, out, in_function);
                        walk_expr(value, out, in_function);
                    }
                    ObjectProperty::Method { key, function } => {
                        walk_property_name(key, out, in_function);
                        walk_function(function, out);
                    }
                    ObjectProperty::Get { key, body, .. } => {
                        walk_property_name(key, out, in_function);
                        let mut inner = HashSet::new();
                        for stmt in &body.stmts {
                            walk_stmt(stmt, &mut inner, true);
                        }
                        subtract_scoped_names(&[], Some(&body.stmts), &mut inner);
                        out.extend(inner);
                    }
                    ObjectProperty::Set {
                        key,
                        param,
                        init,
                        body,
                        ..
                    } => {
                        walk_property_name(key, out, in_function);
                        let mut inner = HashSet::new();
                        walk_pattern_defaults(param, &mut inner, true);
                        if let Some(init) = init {
                            walk_expr(init, &mut inner, true);
                        }
                        for stmt in &body.stmts {
                            walk_stmt(stmt, &mut inner, true);
                        }
                        let bound = [BindingElement {
                            pattern: param.clone(),
                            init: init.clone(),
                            rest: false,
                            span: body.span,
                        }];
                        subtract_scoped_names(&bound, Some(&body.stmts), &mut inner);
                        out.extend(inner);
                    }
                    ObjectProperty::Spread(expr) => walk_expr(expr, out, in_function),
                }
            }
        }
        ExprKind::Function(function) => walk_function(function, out),
        ExprKind::Arrow { params, body, .. } => {
            let mut inner = HashSet::new();
            for param in params {
                walk_pattern_defaults(&param.pattern, &mut inner, true);
                if let Some(init) = &param.init {
                    walk_expr(init, &mut inner, true);
                }
            }
            let stmts = match body {
                syntax::ast::ArrowBody::Expr(expr) => {
                    walk_expr(expr, &mut inner, true);
                    None
                }
                syntax::ast::ArrowBody::Block(block) => {
                    for stmt in &block.stmts {
                        walk_stmt(stmt, &mut inner, true);
                    }
                    Some(block.stmts.as_slice())
                }
            };
            subtract_scoped_names(params, stmts, &mut inner);
            out.extend(inner);
        }
        ExprKind::Class(class) => walk_class(class, out, in_function),
        ExprKind::Unary { operand, .. } => walk_expr(operand, out, in_function),
        ExprKind::Update { target, .. } => walk_expr(target, out, in_function),
        ExprKind::Binary { left, right, .. } => {
            walk_expr(left, out, in_function);
            walk_expr(right, out, in_function);
        }
        ExprKind::Logical { left, right, .. } => {
            walk_expr(left, out, in_function);
            walk_expr(right, out, in_function);
        }
        ExprKind::Assign { target, value, .. } => {
            walk_expr(target, out, in_function);
            walk_expr(value, out, in_function);
        }
        ExprKind::Conditional {
            test,
            consequent,
            alternate,
        } => {
            walk_expr(test, out, in_function);
            walk_expr(consequent, out, in_function);
            walk_expr(alternate, out, in_function);
        }
        ExprKind::PrivateIn { object, .. } => walk_expr(object, out, in_function),
        ExprKind::Call(call) => {
            walk_expr(&call.callee, out, in_function);
            for argument in &call.args {
                match argument {
                    Argument::Expr(expr) | Argument::Spread(expr) => {
                        walk_expr(expr, out, in_function);
                    }
                }
            }
        }
        ExprKind::New(new) => {
            walk_expr(&new.callee, out, in_function);
            for argument in &new.args {
                match argument {
                    Argument::Expr(expr) | Argument::Spread(expr) => {
                        walk_expr(expr, out, in_function);
                    }
                }
            }
        }
        ExprKind::Member(member) => {
            walk_expr(&member.object, out, in_function);
            if let MemberProperty::Computed(key) = &member.property {
                walk_expr(key, out, in_function);
            }
        }
        ExprKind::TaggedTemplate { tag, quasi } => {
            walk_expr(tag, out, in_function);
            for expr in &quasi.exprs {
                walk_expr(expr, out, in_function);
            }
        }
        ExprKind::Template(template) => {
            for expr in &template.exprs {
                walk_expr(expr, out, in_function);
            }
        }
        ExprKind::Paren(inner) => walk_expr(inner, out, in_function),
        ExprKind::Sequence(exprs) => {
            for expr in exprs {
                walk_expr(expr, out, in_function);
            }
        }
        ExprKind::Yield { argument, .. } => {
            if let Some(argument) = argument {
                walk_expr(argument, out, in_function);
            }
        }
        ExprKind::Await(expr) => walk_expr(expr, out, in_function),
        ExprKind::MetaProperty { .. } => {}
        ExprKind::ImportCall {
            specifier, options, ..
        } => {
            walk_expr(specifier, out, in_function);
            if let Some(options) = options {
                walk_expr(options, out, in_function);
            }
        }
    }
}

fn walk_function(function: &Function, out: &mut HashSet<crux::AtomId>) {
    let mut inner = HashSet::new();
    for param in &function.params {
        walk_pattern_defaults(&param.pattern, &mut inner, true);
        if let Some(init) = &param.init {
            walk_expr(init, &mut inner, true);
        }
    }
    for stmt in &function.body.stmts {
        walk_stmt(stmt, &mut inner, true);
    }
    subtract_scoped_names(&function.params, Some(&function.body.stmts), &mut inner);
    out.extend(inner);
}

/// Drop the names bound by this function's own parameter and `var` scopes:
/// a reference to one of them inside the body resolves locally, not to an
/// enclosing function's binding of the same name.
fn subtract_scoped_names(
    params: &[BindingElement],
    stmts: Option<&[Stmt]>,
    names: &mut HashSet<crux::AtomId>,
) {
    let eval = crux::intern_utf8("eval");
    let arguments = crux::intern_utf8("arguments");
    let mut bound = HashSet::new();
    for param in params {
        collect_pattern_bindings(&param.pattern, &mut bound);
    }
    if let Some(stmts) = stmts {
        for stmt in stmts {
            collect_function_var_bindings(stmt, &mut bound);
        }
    }
    for atom in bound {
        // `references_dynamic_binding` relies on the same walk seeing any
        // `eval`/`arguments` identifier, so keep those conservative.
        if atom != eval && atom != arguments {
            names.remove(&atom);
        }
    }
}

fn collect_pattern_bindings(pattern: &BindingPattern, out: &mut HashSet<crux::AtomId>) {
    match pattern {
        BindingPattern::Ident(atom) => {
            out.insert(*atom);
        }
        BindingPattern::Object(props) => {
            for prop in props {
                match prop {
                    syntax::ast::ObjectBindingProperty::Property { element, .. }
                    | syntax::ast::ObjectBindingProperty::Rest(element) => {
                        collect_pattern_bindings(&element.pattern, out);
                    }
                }
            }
        }
        BindingPattern::Array(elements) => {
            for element in elements {
                match element {
                    syntax::ast::ArrayBindingElement::Hole => {}
                    syntax::ast::ArrayBindingElement::Element(element)
                    | syntax::ast::ArrayBindingElement::Rest(element) => {
                        collect_pattern_bindings(&element.pattern, out);
                    }
                }
            }
        }
    }
}

fn collect_function_var_bindings(stmt: &Stmt, out: &mut HashSet<crux::AtomId>) {
    match &stmt.kind {
        StmtKind::VarDecl {
            kind: VarDeclKind::Var,
            decls,
        } => {
            for decl in decls {
                collect_pattern_bindings(&decl.pattern, out);
            }
        }
        StmtKind::Block(block) => {
            for inner in &block.stmts {
                collect_function_var_bindings(inner, out);
            }
        }
        StmtKind::If {
            consequent,
            alternate,
            ..
        } => {
            collect_function_var_bindings(consequent, out);
            if let Some(alternate) = alternate {
                collect_function_var_bindings(alternate, out);
            }
        }
        StmtKind::While { body, .. }
        | StmtKind::DoWhile { body, .. }
        | StmtKind::Labeled { body, .. }
        | StmtKind::With { body, .. } => collect_function_var_bindings(body, out),
        StmtKind::For { init, body, .. } => {
            if let Some(ForInit::VarDecl {
                kind: VarDeclKind::Var,
                decls,
            }) = init
            {
                for decl in decls {
                    collect_pattern_bindings(&decl.pattern, out);
                }
            }
            collect_function_var_bindings(body, out);
        }
        StmtKind::ForIn { left, body, .. } | StmtKind::ForOf { left, body, .. } => {
            if let syntax::ast::ForBinding::VarDecl {
                kind: VarDeclKind::Var,
                pattern,
                ..
            } = left
            {
                collect_pattern_bindings(pattern, out);
            }
            collect_function_var_bindings(body, out);
        }
        StmtKind::Try {
            block,
            handler,
            finalizer,
        } => {
            for inner in &block.stmts {
                collect_function_var_bindings(inner, out);
            }
            if let Some(handler) = handler {
                for inner in &handler.body.stmts {
                    collect_function_var_bindings(inner, out);
                }
            }
            if let Some(finalizer) = finalizer {
                for inner in &finalizer.stmts {
                    collect_function_var_bindings(inner, out);
                }
            }
        }
        StmtKind::Switch { cases, .. } => {
            for case in cases {
                for inner in &case.consequent {
                    collect_function_var_bindings(inner, out);
                }
            }
        }
        _ => {}
    }
}

fn walk_pattern_defaults(
    pattern: &BindingPattern,
    out: &mut HashSet<crux::AtomId>,
    in_function: bool,
) {
    match pattern {
        BindingPattern::Ident(_) => {}
        BindingPattern::Object(props) => {
            for prop in props {
                match prop {
                    syntax::ast::ObjectBindingProperty::Property { key, element, .. } => {
                        if let PropertyName::Computed(expr) = key {
                            walk_expr(expr, out, in_function);
                        }
                        walk_pattern_defaults(&element.pattern, out, in_function);
                        if let Some(init) = &element.init {
                            walk_expr(init, out, in_function);
                        }
                    }
                    syntax::ast::ObjectBindingProperty::Rest(element) => {
                        walk_pattern_defaults(&element.pattern, out, in_function);
                        if let Some(init) = &element.init {
                            walk_expr(init, out, in_function);
                        }
                    }
                }
            }
        }
        BindingPattern::Array(elements) => {
            for element in elements {
                match element {
                    syntax::ast::ArrayBindingElement::Hole => {}
                    syntax::ast::ArrayBindingElement::Element(element)
                    | syntax::ast::ArrayBindingElement::Rest(element) => {
                        walk_pattern_defaults(&element.pattern, out, in_function);
                        if let Some(init) = &element.init {
                            walk_expr(init, out, in_function);
                        }
                    }
                }
            }
        }
    }
}

fn walk_property_name(key: &PropertyName, out: &mut HashSet<crux::AtomId>, in_function: bool) {
    if let PropertyName::Computed(expr) = key {
        walk_expr(expr, out, in_function);
    }
}

fn class_has_decorators(class: &Class) -> bool {
    !class.decorators.is_empty()
        || class.elements.iter().any(|element| match element {
            ClassElement::Field { decorators, .. }
            | ClassElement::Method { decorators, .. }
            | ClassElement::Get { decorators, .. }
            | ClassElement::Set { decorators, .. } => !decorators.is_empty(),
            ClassElement::StaticBlock(_) => false,
        })
}

fn walk_class(class: &Class, out: &mut HashSet<crux::AtomId>, in_function: bool) {
    // Decorator expressions run through the legacy AST evaluator, which
    // resolves identifiers against the environment chain rather than the
    // frame's registers; treat their references as captured regardless of the
    // surrounding walk's direct-evaluation flag.
    for decorator in &class.decorators {
        walk_expr(decorator, out, true);
    }
    if let Some(heritage) = &class.heritage {
        walk_expr(heritage, out, in_function);
    }
    for element in &class.elements {
        match element {
            ClassElement::Method {
                decorators,
                name,
                function,
                ..
            } => {
                for decorator in decorators {
                    walk_expr(decorator, out, true);
                }
                walk_class_element_name(name, out, in_function);
                walk_function(function, out);
            }
            ClassElement::Get {
                decorators,
                name,
                body,
                ..
            } => {
                for decorator in decorators {
                    walk_expr(decorator, out, true);
                }
                walk_class_element_name(name, out, in_function);
                let mut inner = HashSet::new();
                for stmt in &body.stmts {
                    walk_stmt(stmt, &mut inner, true);
                }
                subtract_scoped_names(&[], Some(&body.stmts), &mut inner);
                out.extend(inner);
            }
            ClassElement::Set {
                decorators,
                name,
                param,
                init,
                body,
                ..
            } => {
                for decorator in decorators {
                    walk_expr(decorator, out, true);
                }
                walk_class_element_name(name, out, in_function);
                let mut inner = HashSet::new();
                walk_pattern_defaults(param, &mut inner, true);
                if let Some(init) = init {
                    walk_expr(init, &mut inner, true);
                }
                for stmt in &body.stmts {
                    walk_stmt(stmt, &mut inner, true);
                }
                let bound = [BindingElement {
                    pattern: param.clone(),
                    init: init.clone(),
                    rest: false,
                    span: body.span,
                }];
                subtract_scoped_names(&bound, Some(&body.stmts), &mut inner);
                out.extend(inner);
            }
            ClassElement::Field {
                decorators,
                name,
                init,
                ..
            } => {
                for decorator in decorators {
                    walk_expr(decorator, out, true);
                }
                walk_class_element_name(name, out, in_function);
                if let Some(init) = init {
                    let mut inner = HashSet::new();
                    walk_expr(init, &mut inner, true);
                    out.extend(inner);
                }
            }
            ClassElement::StaticBlock(block) => {
                let mut inner = HashSet::new();
                for stmt in &block.stmts {
                    walk_stmt(stmt, &mut inner, true);
                }
                subtract_scoped_names(&[], Some(&block.stmts), &mut inner);
                out.extend(inner);
            }
        }
    }
}

fn walk_class_element_name(
    name: &ClassElementName,
    out: &mut HashSet<crux::AtomId>,
    in_function: bool,
) {
    if let ClassElementName::Property(PropertyName::Computed(expr)) = name {
        walk_expr(expr, out, in_function);
    }
}

fn unsupported_error(what: &str) -> JsError {
    JsError::new(
        ErrorKind::SyntaxError,
        format!("VM2 does not implement {what}"),
    )
}

#[derive(Clone, Copy)]
enum IntPlanTarget {
    Local(u8),
    Global(u32),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum IntObjectKind {
    Named,
    Dense,
}

struct IntObject {
    atom: crux::AtomId,
    target: IntPlanTarget,
    register: u8,
    kind: IntObjectKind,
}

struct IntHoistPlan {
    receiver: crux::AtomId,
    name: crux::AtomId,
    temp: u8,
}

struct IntInvariantPlan {
    truncate: bool,
    expr: Expr,
    temp: u8,
}

struct IntInvariantSite {
    key: usize,
    truncate: bool,
    expr: Expr,
}

const MAX_HOISTED_READS: usize = 32;
const MAX_HOISTED_INVARIANTS: usize = 32;

fn builder_append_parts(expr: &Expr) -> Option<(crux::AtomId, &Expr)> {
    if let ExprKind::Assign {
        op: AssignOp::AddAssign,
        target,
        value,
    } = &expr.kind
        && let ExprKind::Ident(atom) = &target.kind
    {
        Some((*atom, value))
    } else {
        None
    }
}

fn collect_builder_appends_stmt(stmt: &Stmt, out: &mut Vec<crux::AtomId>) {
    match &stmt.kind {
        StmtKind::Block(block) => {
            for stmt in &block.stmts {
                collect_builder_appends_stmt(stmt, out);
            }
        }
        StmtKind::Expr(expr) => {
            if let Some((atom, _)) = builder_append_parts(expr)
                && !out.contains(&atom)
            {
                out.push(atom);
            }
        }
        _ => {}
    }
}

fn collect_int_var_decls(stmt: &Stmt, out: &mut HashSet<crux::AtomId>) {
    match &stmt.kind {
        StmtKind::Block(block) => {
            for stmt in &block.stmts {
                collect_int_var_decls(stmt, out);
            }
        }
        StmtKind::VarDecl {
            kind: VarDeclKind::Var,
            decls,
        } => {
            for declarator in decls {
                if let Ok(atom) = pattern_atom(&declarator.pattern) {
                    out.insert(atom);
                }
            }
        }
        _ => {}
    }
}

fn int_var_readable(atom: crux::AtomId, plan: &IntLoopPlan) -> bool {
    !plan.body_decls.contains(&atom) || plan.seen_decl.contains(&atom)
}

struct IntLoopPlan {
    vars: Vec<(crux::AtomId, IntPlanTarget)>,
    indices: HashMap<crux::AtomId, usize>,
    written: HashSet<crux::AtomId>,
    body_decls: HashSet<crux::AtomId>,
    seen_decl: HashSet<crux::AtomId>,
    temps: Vec<u8>,
    literals: Vec<(i32, u8)>,
    objects: Vec<IntObject>,
    object_indices: HashMap<crux::AtomId, usize>,
    reads: Vec<(crux::AtomId, crux::AtomId)>,
    hoists: Vec<IntHoistPlan>,
    hoist_indices: HashMap<(crux::AtomId, crux::AtomId), usize>,
    invariants: Vec<IntInvariantPlan>,
    invariant_indices: HashMap<usize, usize>,
}

impl IntLoopPlan {
    fn new() -> Self {
        Self {
            vars: Vec::new(),
            indices: HashMap::new(),
            written: HashSet::new(),
            body_decls: HashSet::new(),
            seen_decl: HashSet::new(),
            temps: Vec::new(),
            literals: Vec::new(),
            objects: Vec::new(),
            object_indices: HashMap::new(),
            reads: Vec::new(),
            hoists: Vec::new(),
            hoist_indices: HashMap::new(),
            invariants: Vec::new(),
            invariant_indices: HashMap::new(),
        }
    }

    fn record_read(&mut self, receiver: crux::AtomId, name: crux::AtomId) {
        let entry = (receiver, name);
        if !self.reads.contains(&entry) {
            self.reads.push(entry);
        }
    }

    fn finalize_hoists(&mut self) {
        for &(receiver, name) in &self.reads {
            if self.hoists.len() >= MAX_HOISTED_READS {
                break;
            }
            if self.indices.contains_key(&receiver) {
                continue;
            }
            let index = self.hoists.len();
            self.hoists.push(IntHoistPlan {
                receiver,
                name,
                temp: 0,
            });
            self.hoist_indices.insert((receiver, name), index);
        }
    }

    fn hoist_temp(&self, receiver: crux::AtomId, name: crux::AtomId) -> Option<u8> {
        let index = *self.hoist_indices.get(&(receiver, name))?;
        self.hoists.get(index).map(|hoist| hoist.temp)
    }

    fn add_invariant(&mut self, site: IntInvariantSite) {
        if self.invariants.len() >= MAX_HOISTED_INVARIANTS
            || self.invariant_indices.contains_key(&site.key)
        {
            return;
        }
        let index = self.invariants.len();
        self.invariants.push(IntInvariantPlan {
            truncate: site.truncate,
            expr: site.expr,
            temp: 0,
        });
        self.invariant_indices.insert(site.key, index);
    }

    fn invariant_temp(&self, expr: &Expr) -> Option<u8> {
        let key = expr as *const Expr as usize;
        let index = *self.invariant_indices.get(&key)?;
        self.invariants.get(index).map(|invariant| invariant.temp)
    }

    fn temp(&self, atom: crux::AtomId) -> Result<u8, JsError> {
        let index = self
            .indices
            .get(&atom)
            .copied()
            .ok_or_else(|| unsupported_error("int loop variable"))?;
        self.temps
            .get(index)
            .copied()
            .ok_or_else(|| unsupported_error("int loop register"))
    }

    fn record_literal(&mut self, value: i32) {
        if !self.literals.iter().any(|(recorded, _)| *recorded == value) {
            self.literals.push((value, 0));
        }
    }

    fn literal_temp(&self, value: i32) -> Result<u8, JsError> {
        self.literals
            .iter()
            .find_map(|(recorded, temp)| (*recorded == value).then_some(*temp))
            .ok_or_else(|| unsupported_error("int loop literal"))
    }

    fn object_register(&self, atom: crux::AtomId) -> Result<u8, JsError> {
        let index = self
            .object_indices
            .get(&atom)
            .copied()
            .ok_or_else(|| unsupported_error("int loop member object"))?;
        self.objects
            .get(index)
            .map(|object| object.register)
            .ok_or_else(|| unsupported_error("int loop member object"))
    }
}

fn literal_length_atom() -> crux::AtomId {
    use std::sync::OnceLock;
    static LENGTH: OnceLock<crux::AtomId> = OnceLock::new();
    *LENGTH.get_or_init(|| crux::string::intern_utf8("length"))
}

fn static_property_atom(key: &PropertyName) -> Result<Option<crux::AtomId>, JsError> {
    match key {
        PropertyName::Ident(id) => Ok(Some(*id)),
        PropertyName::Str(atom) => Ok(Some(*atom)),
        PropertyName::Number(number) => {
            let text = crux::convert::to_string(&Value::Number(*number))?;
            Ok(Some(crux::intern(text.as_slice())))
        }
        PropertyName::Computed(_) => Ok(None),
    }
}

fn intrinsic_for_call(atom: crux::AtomId, argc: usize) -> Option<crate::ir::Intrinsic> {
    let property = crux::lookup(atom);
    let kind = crate::ir::INTRINSICS
        .iter()
        .copied()
        .find(|kind| property == JsString::from_utf8(kind.member_name()))?;
    if argc == 0 && !kind.allows_zero_args() {
        return None;
    }
    if matches!(
        kind,
        crate::ir::Intrinsic::ArrayPush
            | crate::ir::Intrinsic::StringSplit
            | crate::ir::Intrinsic::ArrayForEach
    ) && argc != 1
    {
        return None;
    }
    Some(kind)
}

fn unwrap_paren_expr(mut expr: &Expr) -> &Expr {
    while let ExprKind::Paren(inner) = &expr.kind {
        expr = inner;
    }
    expr
}

fn collect_int_test_invariants(test: &Expr, plan: &IntLoopPlan, sites: &mut Vec<IntInvariantSite>) {
    let test = unwrap_paren_expr(test);
    let ExprKind::Binary { left, right, .. } = &test.kind else {
        return;
    };
    collect_int_invariants_expr(left, plan, false, sites);
    collect_int_invariants_expr(right, plan, false, sites);
}

fn collect_int_update_invariants(
    update: &Expr,
    plan: &IntLoopPlan,
    sites: &mut Vec<IntInvariantSite>,
) {
    if matches!(update.kind, ExprKind::Update { .. }) {
        return;
    }
    collect_int_invariants_expr(update, plan, false, sites);
}

fn collect_int_stmt_invariants(stmt: &Stmt, plan: &IntLoopPlan, sites: &mut Vec<IntInvariantSite>) {
    match &stmt.kind {
        StmtKind::Block(block) => {
            for stmt in &block.stmts {
                collect_int_stmt_invariants(stmt, plan, sites);
            }
        }
        StmtKind::Expr(expr) => collect_int_invariants_expr(expr, plan, false, sites),
        _ => {}
    }
}

fn collect_int_invariants_expr(
    expr: &Expr,
    plan: &IntLoopPlan,
    truncate: bool,
    sites: &mut Vec<IntInvariantSite>,
) {
    if int_invariant_shape(expr, plan) == Some(true) {
        sites.push(IntInvariantSite {
            key: expr as *const Expr as usize,
            truncate,
            expr: expr.clone(),
        });
        return;
    }
    match &expr.kind {
        ExprKind::Paren(inner) => collect_int_invariants_expr(inner, plan, truncate, sites),
        ExprKind::Binary { op, left, right } => {
            if *op == BinaryOp::BitOr {
                if int32_literal_expr(right) == Some(0) {
                    collect_int_invariants_expr(left, plan, true, sites);
                    return;
                }
                if int32_literal_expr(left) == Some(0) {
                    collect_int_invariants_expr(right, plan, true, sites);
                    return;
                }
            }
            let child_truncate = matches!(
                op,
                BinaryOp::BitAnd
                    | BinaryOp::BitOr
                    | BinaryOp::BitXor
                    | BinaryOp::LeftShift
                    | BinaryOp::RightShift
            );
            collect_int_invariants_expr(left, plan, child_truncate, sites);
            collect_int_invariants_expr(right, plan, child_truncate, sites);
        }
        ExprKind::Unary {
            op: UnaryOp::Minus,
            operand,
        } => collect_int_invariants_expr(operand, plan, truncate, sites),
        ExprKind::Unary {
            op: UnaryOp::BitNot,
            operand,
        } => collect_int_invariants_expr(operand, plan, true, sites),
        ExprKind::Member(member) => {
            if let MemberProperty::Computed(key) = &member.property {
                collect_int_invariants_expr(key, plan, false, sites);
            }
        }
        ExprKind::Assign { op, value, .. } => {
            if *op == AssignOp::Assign {
                collect_int_invariants_expr(value, plan, false, sites);
            } else if let Some(binary) = assign_op_binary(*op) {
                let child_truncate = matches!(
                    binary,
                    BinaryOp::BitAnd
                        | BinaryOp::BitOr
                        | BinaryOp::BitXor
                        | BinaryOp::LeftShift
                        | BinaryOp::RightShift
                );
                collect_int_invariants_expr(value, plan, child_truncate, sites);
            }
        }
        _ => {}
    }
}

fn int_invariant_shape(expr: &Expr, plan: &IntLoopPlan) -> Option<bool> {
    match &expr.kind {
        ExprKind::Literal(syntax::ast::Literal::Number(number)) => {
            int32_literal(*number).map(|_| false)
        }
        ExprKind::Literal(_) | ExprKind::Ident(_) => None,
        ExprKind::Paren(inner) => int_invariant_shape(inner, plan),
        ExprKind::Binary { op, left, right } => {
            if *op == BinaryOp::BitOr {
                if int32_literal_expr(right) == Some(0) {
                    return int_invariant_shape(left, plan);
                }
                if int32_literal_expr(left) == Some(0) {
                    return int_invariant_shape(right, plan);
                }
            }
            int_binary_opcode(*op, false)?;
            int_invariant_shape(left, plan)?;
            int_invariant_shape(right, plan)?;
            Some(true)
        }
        ExprKind::Unary {
            op: UnaryOp::Minus | UnaryOp::BitNot,
            operand,
        } => {
            int_invariant_shape(operand, plan)?;
            Some(true)
        }
        ExprKind::Member(member) => {
            if member.optional {
                return None;
            }
            let ExprKind::Ident(atom) = &member.object.kind else {
                return None;
            };
            let MemberProperty::Name(name) = &member.property else {
                return None;
            };
            if plan.indices.contains_key(atom) {
                return None;
            }
            plan.hoist_temp(*atom, *name).map(|_| false)
        }
        _ => None,
    }
}

fn expr_mentions_atom(expr: &Expr, atom: crux::AtomId) -> bool {
    match &expr.kind {
        ExprKind::Ident(name) => *name == atom,
        ExprKind::Literal(_) => false,
        ExprKind::Paren(inner) => expr_mentions_atom(inner, atom),
        ExprKind::Binary { left, right, .. } => {
            expr_mentions_atom(left, atom) || expr_mentions_atom(right, atom)
        }
        ExprKind::Unary { operand, .. } => expr_mentions_atom(operand, atom),
        ExprKind::Member(member) => {
            expr_mentions_atom(&member.object, atom)
                || match &member.property {
                    MemberProperty::Computed(key) => expr_mentions_atom(key, atom),
                    MemberProperty::Name(_) | MemberProperty::Private(_) => false,
                }
        }
        ExprKind::Assign { target, value, .. } => {
            expr_mentions_atom(target, atom) || expr_mentions_atom(value, atom)
        }
        ExprKind::Update { target, .. } => expr_mentions_atom(target, atom),
        _ => true,
    }
}

fn int32_literal(number: f64) -> Option<i32> {
    if !number.is_finite() || (number == 0.0 && number.is_sign_negative()) {
        return None;
    }
    if number < i32::MIN as f64 || number > i32::MAX as f64 || number.fract() != 0.0 {
        return None;
    }
    let value = number as i32;
    (value as f64 == number).then_some(value)
}

fn int32_literal_expr(expr: &Expr) -> Option<i32> {
    let ExprKind::Literal(syntax::ast::Literal::Number(number)) = &unwrap_paren_expr(expr).kind
    else {
        return None;
    };
    int32_literal(*number)
}

fn int_result_opcode(opcode: u8) -> bool {
    matches!(
        opcode,
        op::INT_ADD
            | op::INT_SUB
            | op::INT_MUL
            | op::INT_ADD_WRAP
            | op::INT_SUB_WRAP
            | op::INT_BIT_AND
            | op::INT_BIT_OR
            | op::INT_BIT_XOR
            | op::INT_SHL
            | op::INT_SHR
            | op::INT_BIT_NOT
            | op::INT_NEG
            | op::INT_NEG_WRAP
            | op::INT_REM
            | op::INT_MUL_WRAP
            | op::INT_REM_WRAP
            | op::INT_TRUNC
    )
}

fn int_binary_opcode(binary: BinaryOp, truncate: bool) -> Option<u8> {
    match binary {
        BinaryOp::Add => Some(if truncate {
            op::INT_ADD_WRAP
        } else {
            op::INT_ADD
        }),
        BinaryOp::Sub => Some(if truncate {
            op::INT_SUB_WRAP
        } else {
            op::INT_SUB
        }),
        BinaryOp::Mul => Some(if truncate {
            op::INT_MUL_WRAP
        } else {
            op::INT_MUL
        }),
        BinaryOp::Rem => Some(if truncate {
            op::INT_REM_WRAP
        } else {
            op::INT_REM
        }),
        BinaryOp::BitAnd => Some(op::INT_BIT_AND),
        BinaryOp::BitOr => Some(op::INT_BIT_OR),
        BinaryOp::BitXor => Some(op::INT_BIT_XOR),
        BinaryOp::LeftShift => Some(op::INT_SHL),
        BinaryOp::RightShift => Some(op::INT_SHR),
        _ => None,
    }
}

fn assign_op_binary(op: AssignOp) -> Option<BinaryOp> {
    match op {
        AssignOp::AddAssign => Some(BinaryOp::Add),
        AssignOp::SubAssign => Some(BinaryOp::Sub),
        AssignOp::MulAssign => Some(BinaryOp::Mul),
        AssignOp::LeftShiftAssign => Some(BinaryOp::LeftShift),
        AssignOp::RightShiftAssign => Some(BinaryOp::RightShift),
        AssignOp::BitAndAssign => Some(BinaryOp::BitAnd),
        AssignOp::BitXorAssign => Some(BinaryOp::BitXor),
        AssignOp::BitOrAssign => Some(BinaryOp::BitOr),
        _ => None,
    }
}

/// A property key operand: a pooled name, or a register holding a computed key.
enum Key {
    Name(crux::AtomId),
    Computed(u8),
    Private(crux::AtomId),
}

/// A super property key operand (private super properties are declined).
enum SuperKey {
    Name(crux::AtomId),
    Computed(u8),
}

enum PreparedTarget {
    Local {
        atom: crux::AtomId,
        binding: BindingRecord,
    },
    Global {
        atom: crux::AtomId,
        status: u8,
    },
    Ref,
    Member {
        object: u8,
        key: Key,
    },
}

fn chain_has_optional(expr: &Expr) -> bool {
    match &expr.kind {
        ExprKind::Member(member) => member.optional || chain_has_optional(&member.object),
        ExprKind::Call(call) => call.optional || chain_has_optional(&call.callee),
        _ => false,
    }
}

fn target_atom(expr: &Expr) -> Option<crux::AtomId> {
    let mut expr = expr;
    while let ExprKind::Paren(inner) = &expr.kind {
        expr = inner;
    }
    match &expr.kind {
        ExprKind::Ident(atom) => Some(*atom),
        _ => None,
    }
}

fn binary_opcode(binary: BinaryOp) -> u8 {
    match binary {
        BinaryOp::Exp => op::EXP_NUM,
        BinaryOp::Mul => op::MUL_NUM,
        BinaryOp::Div => op::DIV_NUM,
        BinaryOp::Rem => op::REM_NUM,
        BinaryOp::Add => op::ADD_NUM,
        BinaryOp::Sub => op::SUB_NUM,
        BinaryOp::LeftShift => op::SHL_NUM,
        BinaryOp::RightShift => op::SHR_NUM,
        BinaryOp::UnsignedRightShift => op::USHR_NUM,
        BinaryOp::LessThan => op::LT_NUM,
        BinaryOp::GreaterThan => op::GT_NUM,
        BinaryOp::LessEqual => op::LE_NUM,
        BinaryOp::GreaterEqual => op::GE_NUM,
        BinaryOp::In => op::IN,
        BinaryOp::Instanceof => op::INSTANCEOF,
        BinaryOp::Equal => op::EQ,
        BinaryOp::NotEqual => op::NE,
        BinaryOp::StrictEqual => op::STRICT_EQ,
        BinaryOp::StrictNotEqual => op::STRICT_NE,
        BinaryOp::BitAnd => op::BIT_AND_NUM,
        BinaryOp::BitXor => op::BIT_XOR_NUM,
        BinaryOp::BitOr => op::BIT_OR_NUM,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn compile(source: &str) -> Result<Chunk, JsError> {
        let program = parser::parse_script(source)?;
        compile_script(&program, false)
    }

    #[test]
    fn arithmetic_loop_compiles() {
        let chunk = match compile("var s = 0; for (var i = 0; i < 10; i++) { s = (s + i) | 0; }") {
            Ok(chunk) => chunk,
            Err(error) => panic!("compile failed: {}", error.message),
        };
        assert!(!chunk.code.is_empty());
        assert!(chunk.registers >= 1);
    }

    #[test]
    fn hot_scripts_get_superinstructions_and_member_cells() {
        let chunk = compile(
            "var o = { a: 1, b: 2 }; var s = 0; for (var i = 0; i < 10; i++) { s = (s + i) | 0; } s + o.a + o.b",
        )
        .expect("compile");
        assert!(!chunk.supers.is_empty());
        assert!(chunk.member_cells.len() >= 2);
    }

    fn chunk_has_op(chunk: &Chunk, expected: u8) -> bool {
        let mut ip = 0;
        while ip < chunk.code.len() {
            let (opcode, _, _, _) = super::super::bytecode::unpack(chunk.code[ip]);
            if opcode == expected {
                return true;
            }
            ip += 1 + usize::from(super::super::bytecode::has_imm(opcode));
        }
        false
    }

    #[test]
    fn local_bindings_emit_local_ops() {
        let program = parser::parse_script("function f(a) { var x = a; x = x + 1; return x; }")
            .expect("parse");
        let chunk = compile_script_with(&program, false, false).expect("compile");
        let body = &chunk.functions[0].chunk;
        assert!(chunk_has_op(body, op::LOAD_LOCAL));
        assert!(chunk_has_op(body, op::STORE_LOCAL));
    }

    #[test]
    fn local_function_loops_fuse_local_patterns() {
        let program = parser::parse_script(
            "function f() { var s = 0; var i = 0; while (i < 10) { s = s + i; i = i + 1; } return s; }",
        )
        .expect("parse");
        let chunk = compile_script_with(&program, false, true).expect("compile");
        let body = &chunk.functions[0].chunk;
        let has_local_step = body.supers.iter().any(|insn| {
            insn.steps()
                .iter()
                .any(|step| matches!(step.opcode, op::LOAD_LOCAL | op::STORE_LOCAL))
        });
        assert!(has_local_step);
    }

    #[test]
    fn arithmetic_loop_uses_unboxed_test_and_update() {
        let chunk = compile("var s = 0; for (var i = 0; i < 10000000; i++) { s = (s + i) | 0; }")
            .expect("compile");
        let mut ops = Vec::new();
        let mut ip = 0;
        while ip < chunk.code.len() {
            let (opcode, _, _, _) = super::super::bytecode::unpack(chunk.code[ip]);
            ops.push(opcode);
            ip += 1 + usize::from(super::super::bytecode::has_imm(opcode));
        }
        let enter = ops
            .iter()
            .position(|opcode| *opcode == op::INT_ENTER)
            .expect("int enter");
        let exit = ops
            .iter()
            .position(|opcode| *opcode == op::INT_EXIT)
            .expect("int exit");
        let fast = &ops[enter..exit];
        assert!(fast.contains(&op::INT_JUMP_IF_FALSE_LT));
        assert!(fast.contains(&op::INT_INC_JUMP));
        assert!(fast.contains(&op::INT_ADD_WRAP));
        assert_eq!(
            fast.iter()
                .filter(|opcode| **opcode == op::INT_LOAD_IMM)
                .count(),
            2,
            "loop literals are loaded once before the fast loop"
        );
        assert!(!fast.contains(&op::INT_CMP_LT));
        assert!(!fast.contains(&op::JUMP_IF_FALSE));
        assert!(!fast.contains(&op::INT_MOVE));
        assert!(!fast.contains(&op::INT_BIT_OR));
    }

    #[test]
    fn member_sum_loop_compiles_to_an_int_region() {
        let chunk = compile(
            "var o = { a: 1, b: 2, c: 3 }; var s = 0;\n\
             for (var i = 0; i < 100; i++) { s += o.a + o.b + o.c; }",
        )
        .expect("compile");
        assert_eq!(chunk.int_regions.len(), 1);
        assert!(chunk.int_regions[0].globals.is_empty());
        assert!(
            chunk.int_regions[0]
                .binds
                .iter()
                .all(|binding| matches!(binding.target, IntBindingTarget::Local { .. }))
        );
        assert_eq!(chunk.int_regions[0].hoists.len(), 3);
        let mut ip = 0;
        let mut int_get_props = 0;
        let mut hoist_guards = 0;
        while ip < chunk.code.len() {
            let (opcode, _, _, _) = super::super::bytecode::unpack(chunk.code[ip]);
            if opcode == op::INT_GET_PROP {
                int_get_props += 1;
            } else if opcode == op::INT_HOIST_PROPS {
                hoist_guards += 1;
            }
            ip += 1 + usize::from(super::super::bytecode::has_imm(opcode));
        }
        assert_eq!(int_get_props, 0);
        assert_eq!(hoist_guards, 1);
    }

    #[test]
    fn invariant_member_sum_evaluates_once_in_the_int_preheader() {
        let source = "var o = { a: 1, b: 2, c: 3 }; var s = 0;\n\
                      for (var i = 0; i < 100; i++) { s += o.a + o.b + o.c; }";
        let chunk = compile(source).expect("compile");
        assert_eq!(chunk.int_regions.len(), 1);
        assert_eq!(chunk.int_regions[0].hoists.len(), 3);
        let mut ip = 0;
        let mut hoist_guards = 0;
        let mut preheader_adds = 0;
        let mut body_adds = 0;
        let mut in_region = false;
        while ip < chunk.code.len() {
            let (opcode, _, _, _) = super::super::bytecode::unpack(chunk.code[ip]);
            match opcode {
                op::INT_HOIST_PROPS => hoist_guards += 1,
                op::INT_ENTER => in_region = true,
                op::INT_EXIT => in_region = false,
                op::INT_ADD => {
                    if in_region {
                        body_adds += 1;
                    } else if hoist_guards > 0 {
                        preheader_adds += 1;
                    }
                }
                _ => {}
            }
            ip += 1 + usize::from(super::super::bytecode::has_imm(opcode));
        }
        assert_eq!(hoist_guards, 1);
        assert_eq!(preheader_adds, 2);
        assert_eq!(body_adds, 1);
    }

    #[test]
    fn invariant_literal_expression_arms_the_preheader_without_hoists() {
        let chunk =
            compile("var s = 0; for (var i = 0; i < 5; i++) { s += 1 + 2; }").expect("compile");
        assert_eq!(chunk.int_regions.len(), 1);
        assert!(chunk.int_regions[0].hoists.is_empty());
        let mut ip = 0;
        let mut hoist_guards = 0;
        let mut preheader_adds = 0;
        let mut body_adds = 0;
        let mut in_region = false;
        while ip < chunk.code.len() {
            let (opcode, _, _, _) = super::super::bytecode::unpack(chunk.code[ip]);
            match opcode {
                op::INT_HOIST_PROPS => hoist_guards += 1,
                op::INT_ENTER => in_region = true,
                op::INT_EXIT => in_region = false,
                op::INT_ADD => {
                    if in_region {
                        body_adds += 1;
                    } else if hoist_guards > 0 {
                        preheader_adds += 1;
                    }
                }
                _ => {}
            }
            ip += 1 + usize::from(super::super::bytecode::has_imm(opcode));
        }
        assert_eq!(hoist_guards, 1);
        assert_eq!(preheader_adds, 1);
        assert_eq!(body_adds, 1);
    }

    #[test]
    fn arithmetic_loop_compiles_to_an_int_region() {
        let chunk = compile("var s = 0; for (var i = 0; i < 10; i++) { s = (s + i) | 0; }");
        let chunk = match chunk {
            Ok(chunk) => chunk,
            Err(error) => panic!("compile failed: {}", error.message),
        };
        assert_eq!(chunk.int_regions.len(), 1);
        assert_eq!(chunk.int_regions[0].binds.len(), 2);
        assert!(
            chunk.int_regions[0]
                .binds
                .iter()
                .all(|binding| matches!(binding.target, IntBindingTarget::Local { .. }))
        );
    }

    #[test]
    fn int_regions_accept_loop_body_var_decls() {
        let program = parser::parse_script(
            "function bench() {\
               var MASK = 1023;\
               var s = 0;\
               for (var i = 0; i < 10; i++) {\
                 var k = i & MASK;\
                 s = (s + k) | 0;\
               }\
               return s;\
             }",
        )
        .expect("parse");
        let chunk = compile_script_with(&program, false, true).expect("compile");
        let bench = &chunk.functions[0].chunk;
        assert_eq!(bench.int_regions.len(), 1);
        let region = &bench.int_regions[0];
        assert!(region.binds.iter().any(|binding| !binding.has_entry));
    }

    fn chunk_uses_local_op(chunk: &Chunk, expected: u8) -> bool {
        chunk_has_op(chunk, expected)
            || chunk
                .supers
                .iter()
                .any(|insn| insn.steps().iter().any(|step| step.opcode == expected))
    }

    #[test]
    fn script_slots_fuse_steady_workloads() {
        for (name, source) in [
            (
                "prop_read",
                include_str!("../../../../tools/steady/prop_read.js"),
            ),
            (
                "prop_write",
                include_str!("../../../../tools/steady/prop_write.js"),
            ),
            ("call", include_str!("../../../../tools/steady/call.js")),
            ("array", include_str!("../../../../tools/steady/array.js")),
            ("string", include_str!("../../../../tools/steady/string.js")),
        ] {
            let chunk = compile(source).unwrap_or_else(|error| panic!("{name}: {}", error.message));
            assert!(!chunk.script_slots.is_empty(), "{name}: script slots");
            assert!(
                chunk_uses_local_op(&chunk, op::LOAD_LOCAL),
                "{name}: local loads"
            );
            assert!(
                chunk_uses_local_op(&chunk, op::STORE_LOCAL),
                "{name}: local stores"
            );
            assert!(!chunk.supers.is_empty(), "{name}: superinstructions");
        }
    }

    #[test]
    fn certified_calls_skip_script_sync() {
        let chunk = compile(
            "function f(a, b) { return a + b; }\n\
             var s = 0;\n\
             for (var i = 0; i < 4; i++) { s = f(s, i) | 0; }\n\
             s",
        )
        .expect("compile");
        assert_eq!(chunk.script_slots.len(), 2);
        assert!(!chunk_has_op(&chunk, op::SCRIPT_RELOAD));
        assert_eq!(chunk.script_flushes.len(), 1);
    }

    #[test]
    fn intrinsic_calls_embed_script_sync_in_the_immediate() {
        let chunk = compile(
            "var str = 'abcdefghijklmnopqrstuvwxyz012345';\n\
             var s = 0;\n\
             for (var i = 0; i < 4; i++) { s += str.charCodeAt(i & 31); }\n\
             s",
        )
        .expect("compile");
        assert_eq!(chunk.script_slots.len(), 3);
        let mut found = false;
        let mut ip = 0;
        while ip < chunk.code.len() {
            let (opcode, _, _, _) = super::super::bytecode::unpack(chunk.code[ip]);
            let has_imm = super::super::bytecode::has_imm(opcode);
            if opcode == op::CALL_INTRINSIC {
                let imm = chunk.code[ip + 1];
                assert!(imm >> 16 != 0, "intrinsic call must carry its flush table");
                found = true;
            }
            ip += 1 + usize::from(has_imm);
        }
        assert!(found, "string workload compiles an intrinsic call");
    }

    #[test]
    fn loop_sync_flush_is_narrowed_to_loop_assignments() {
        let chunk = compile(
            "var x = 0; var y = 0;\n\
             for (var i = 0; i < 2; i++) { x = x + 1; log(); }\n\
             x + y",
        )
        .expect("compile");
        assert!(chunk_has_op(&chunk, op::SCRIPT_FLUSH));
        assert!(chunk_has_op(&chunk, op::SCRIPT_RELOAD));
        assert_eq!(chunk.script_flushes.len(), 2);
        let all: Vec<u8> = chunk.script_flushes[0].iter().map(|p| p.slot).collect();
        let narrowed: Vec<u8> = chunk.script_flushes[1].iter().map(|p| p.slot).collect();
        assert_eq!(all, vec![1, 2, 3]);
        assert_eq!(narrowed, vec![1, 3]);
    }

    #[test]
    fn script_slot_bails_fall_back_to_globals() {
        for source in [
            "var x = 1; var f = () => x; f();",
            "var x = 1; var f = function () { return x; }; f();",
            "var x = 1; switch (x) { case 1: x = 2; break; } x",
        ] {
            let chunk =
                compile(source).unwrap_or_else(|error| panic!("{source}: {}", error.message));
            assert!(chunk.script_slots.is_empty(), "source: {source}");
            assert!(chunk.script_flushes.is_empty(), "source: {source}");
            assert!(!chunk_has_op(&chunk, op::SCRIPT_RELOAD), "source: {source}");
        }
    }

    #[test]
    fn annex_b_block_functions_lower_natively() {
        let program = parser::parse_script("{ function f() { return 1; } } f();").expect("parse");
        let chunk = compile_script(&program, false).expect("block function compiles");
        assert!(chunk_has_op(&chunk, op::ANNEX_B_COPY));
        let program =
            parser::parse_script("switch (1) { case 1: function f() { return 1; } } f();")
                .expect("parse");
        let chunk = compile_script(&program, false).expect("switch function compiles");
        assert!(chunk_has_op(&chunk, op::ANNEX_B_COPY));
    }

    #[test]
    fn eval_scripts_lower_natively() {
        let chunk = compile("var x = 1; eval(\"x = 2\");").expect("eval script compiles");
        assert!(chunk_has_op(&chunk, op::EVAL_CALL));
        assert!(chunk.dynamic_env);
        assert!(chunk.script_slots.is_empty(), "eval disables script slots");

        let spaced = compile("eval(...[\"1 + 2\"])").expect("spread eval compiles");
        assert!(chunk_has_op(&spaced, op::EVAL_CALL_SPREAD));
        assert!(spaced.dynamic_env);

        let chunk = compile("eval('1'); { let x = 1; x }").expect("block eval compiles");
        assert!(chunk.dynamic_env);
        assert!(chunk.script_slots.is_empty(), "eval disables script slots");
        let env_names: HashSet<crux::AtomId> = chunk
            .scopes
            .iter()
            .flat_map(|scope| scope.bindings.iter().map(|binding| binding.name))
            .collect();
        assert!(
            env_names.contains(&crux::intern_utf8("x")),
            "block lexical must live in an env record"
        );
        assert!(
            chunk_has_op(&chunk, op::ENTER_SCOPE),
            "eval script enters a scope"
        );
        assert!(
            !chunk_has_op(&chunk, op::INIT_LEXICAL),
            "eval script keeps block lexicals in env records"
        );

        for (source, fallback_index) in [
            ("function g() { return eval(\"1\"); } g();", 0usize),
            ("var f = () => eval(\"1\"); f();", 0),
            (
                "function outer() { function inner() { return eval(\"1\"); } return inner(); } outer();",
                0,
            ),
            ("var o = { m() { return eval(\"1\"); } }; o.m();", 0),
            ("class C { constructor() { eval(\"1\"); } } new C();", 0),
            ("class C { f = eval(\"1\"); } new C();", 0),
            ("class C { static { eval(\"1\"); } }", 0),
        ] {
            let chunk = compile(source).unwrap_or_else(|error| panic!("compile {source}: {error}"));
            assert!(
                chunk.functions[fallback_index].fallback,
                "direct eval falls back per template: {source}"
            );
            assert!(!chunk_has_op(&chunk, op::EVAL_CALL), "{source}");
        }

        for source in [
            "function f() { return (0, eval)(\"1\"); } f();",
            "function f() { const e = eval; return e(\"1\"); } f();",
        ] {
            let chunk = compile(source).unwrap_or_else(|error| panic!("compile {source}: {error}"));
            assert!(
                !chunk.functions[0].fallback,
                "indirect eval stays native: {source}"
            );
        }

        let heritage = compile("class C extends (eval(\"Object\"), Object) {}").expect("heritage");
        assert!(chunk_has_op(&heritage, op::EVAL_CALL));
        assert!(heritage.dynamic_env);
        let key = compile("class C { [eval(\"'m'\")]() { return 1; } }").expect("computed key");
        assert!(chunk_has_op(&key, op::EVAL_CALL));
        assert!(key.dynamic_env);
        let decorator = compile("function d(v) { return v; } @(eval(\"d\")) class C {}")
            .expect("decorator eval");
        assert!(decorator.dynamic_env);
        assert!(!chunk_has_op(&decorator, op::EVAL_CALL));
    }

    #[test]
    fn top_level_arguments_scripts_are_unsupported() {
        for source in [
            "arguments[0];",
            "typeof arguments;",
            "var arguments = 1; arguments;",
            "arguments = 1;",
        ] {
            let program = parser::parse_script(source).expect("parse");
            let error =
                compile_script(&program, false).expect_err("top-level arguments must decline VM2");
            assert!(
                is_unsupported(&error),
                "source: {source}, message: {}",
                error.message
            );
        }
    }

    #[test]
    fn nested_arguments_fall_back_per_function_template() {
        let chunk = compile("function f() { return arguments.length; } f();").expect("compile");
        assert!(chunk.functions[0].fallback);

        let chunk = compile("var f = () => arguments[0]; f(1);").expect("compile");
        assert_eq!(chunk.functions.len(), 1);
        assert!(chunk.functions[0].fallback);

        let chunk = compile(
            "function outer(a) {
\
               function inner() { return arguments[0]; }
\
               return inner(a);
\
             }",
        )
        .expect("compile");
        assert!(!chunk.functions[0].fallback, "outer has its own VM2 body");
        assert!(
            chunk.functions[0].chunk.functions[0].fallback,
            "inner falls back on its own"
        );

        let chunk =
            compile("function f() { return (() => arguments[1])(); } f(1, 2);").expect("compile");
        assert!(
            chunk.functions[0].fallback,
            "an arrow inherits the enclosing function's arguments"
        );

        let chunk = compile("class C { m() { return arguments.length; } n() { return 1; } }")
            .expect("compile");
        assert_eq!(chunk.functions.len(), 3);
        assert!(chunk.functions[0].fallback);
        assert!(!chunk.functions[1].fallback);
        assert!(!chunk.functions[2].fallback);

        let chunk = compile(
            "function f() {
\
               class C { [arguments[0]]() { return 1; } }
\
               return 1;
\
             }",
        )
        .expect("compile");
        assert!(
            chunk.functions[0].fallback,
            "computed class keys evaluate in the enclosing scope"
        );
    }

    #[test]
    fn new_target_lowers_to_load_new_target_and_forces_function_env() {
        let chunk = compile("function f() { return new.target; } f();").expect("compile");
        let f = &chunk.functions[0];
        assert!(!f.fallback);
        assert!(f.chunk.needs_this);
        assert!(f.chunk.this_slot.is_none());
        assert!(!f.chunk.context_free);
        assert!(!f.chunk.env_leaf);
        assert!(!f.chunk.method_leaf);
        assert!(chunk_has_op(&f.chunk, op::LOAD_NEW_TARGET));

        let ordinary = compile("function f() { return this.x; } f();").expect("compile");
        let ordinary_body = &ordinary.functions[0].chunk;
        assert!(ordinary_body.needs_this);
        assert!(
            ordinary_body.this_slot.is_some(),
            "plain `this` keeps the direct this slot"
        );
        assert!(ordinary_body.method_leaf);

        let arrow = compile("function f() { return () => new.target; } f();").expect("compile");
        let outer = &arrow.functions[0];
        assert!(!outer.fallback);
        assert!(
            outer.chunk.needs_this,
            "an arrow's new.target forces the parent FunctionEnv"
        );
        assert!(outer.chunk.this_slot.is_none());
        let inner = &outer.chunk.functions[0];
        assert!(!inner.fallback);
        assert!(inner.chunk.needs_this);
        assert!(chunk_has_op(&inner.chunk, op::LOAD_NEW_TARGET));

        let nested =
            compile("function f() { return () => () => new.target; } f();").expect("compile");
        let outer = &nested.functions[0];
        assert!(!outer.fallback);
        assert!(outer.chunk.needs_this);
        let middle = &outer.chunk.functions[0];
        assert!(!middle.fallback);
        assert!(
            middle.chunk.needs_this,
            "nested arrows propagate new.target to the ordinary function"
        );
        let inner = &middle.chunk.functions[0];
        assert!(!inner.fallback);
        assert!(chunk_has_op(&inner.chunk, op::LOAD_NEW_TARGET));
    }

    #[test]
    fn import_meta_still_declines_vm2() {
        assert!(parser::parse_script("function f() { return import.meta; }").is_err());
        let module =
            parser::parse_module("function f() { return import.meta; }").expect("parse module");
        let body = module
            .body
            .into_iter()
            .filter_map(|item| match item {
                syntax::ast::ModuleItem::Stmt(stmt) => Some(stmt),
                _ => None,
            })
            .collect();
        let program = Program {
            body,
            span: module.span,
        };
        let chunk = compile_script_with(&program, false, true).expect("compile");
        assert!(chunk.functions[0].fallback, "import.meta must decline VM2");
    }

    #[test]
    fn script_slots_retry_without_slots_on_register_exhaustion() {
        let declarations: String = (0..254)
            .map(|index| format!("var v{index} = 1;\n"))
            .collect();
        let source = format!("{declarations}v0 + v253");
        let chunk = compile(&source).unwrap_or_else(|error| panic!("{}", error.message));
        assert!(chunk.script_slots.is_empty());
        assert!(chunk.script_flushes.is_empty());
    }

    #[test]
    fn context_free_markers_cover_pure_numeric_bodies_only() {
        let script = compile("function add(a, b) { return a + b; } add(1, 2)").expect("compile");
        assert!(
            !script.context_free,
            "script bodies always run under the caller context"
        );
        assert!(script.functions[0].chunk.context_free);

        let global = compile("function read() { return outside; } read()").expect("compile");
        assert!(!global.functions[0].chunk.context_free);

        let capture =
            compile("function make(x) { return function () { return x; }; }").expect("compile");
        assert!(!capture.functions[0].chunk.context_free);
        assert!(!capture.functions[0].chunk.functions[0].chunk.context_free);
        assert!(!script.env_leaf, "script bodies are never leaf callable");
        assert!(!capture.functions[0].chunk.env_leaf);
        assert!(capture.functions[0].chunk.functions[0].chunk.env_leaf);

        let store =
            compile("function keep(x) { return function () { x = 1; }; }").expect("compile");
        assert!(!store.functions[0].chunk.functions[0].chunk.env_leaf);

        let local = compile("function keep(a) { var b = a; return b; }").expect("compile");
        assert!(!local.functions[0].chunk.context_free);
    }

    #[test]
    fn method_leaf_marks_only_direct_this_numeric_field_bodies() {
        let program = parser::parse_script(
            "function inc(x) { this.value += x; return this.value; }\
             function sum() { return this.x + this.y; }\
             function stored(x) { this.v = x; return this.v + 1; }\
             function reads(x) { return x + 1; }",
        )
        .expect("parse");
        let chunk = compile_script_with(&program, false, true).expect("compile");
        assert!(chunk.functions[0].chunk.method_leaf);
        assert!(!chunk.functions[0].chunk.context_free);
        assert!(!chunk.functions[0].chunk.env_leaf);
        assert!(chunk.functions[1].chunk.method_leaf);
        assert!(!chunk.functions[2].chunk.method_leaf);
        assert!(!chunk.functions[3].chunk.method_leaf);

        let program = parser::parse_script(
            "function bench() {\
               var counter = {\
                 value: 0,\
                 inc: function (x) { this.value += x; return this.value; },\
               };\
               return counter;\
             }",
        )
        .expect("parse");
        let chunk = compile_script_with(&program, false, true).expect("compile");
        let inc = &chunk.functions[0].chunk.functions[0].chunk;
        assert!(inc.method_leaf);
        assert!(inc.supers.is_empty());
    }

    #[test]
    fn constructor_this_writes_are_recorded_for_vm2_bodies() {
        let program =
            parser::parse_script("function C(x) { this.x = x; this.y = x + 1; }").expect("parse");
        let chunk = compile_script_with(&program, false, true).expect("compile");
        let (count, names) = chunk.functions[0].this_writes;
        assert_eq!(count, 2);
        assert_eq!(crux::lookup(names[0]), JsString::from_utf8("x"));
        assert_eq!(crux::lookup(names[1]), JsString::from_utf8("y"));
    }

    #[test]
    fn capture_walk_respects_nested_function_scopes() {
        let program = parser::parse_script(
            "function bench() {\
               var i = 0;\
               function counter() {\
                 var i = 0;\
                 return function () { return i; };\
               }\
               for (i = 0; i < 3; i++) {}\n\
               return i;\
             }",
        )
        .expect("parse");
        let chunk = compile_script_with(&program, false, true).expect("compile");
        assert!(
            chunk.functions[0].chunk.scopes.is_empty(),
            "a nested function's own var must not capture the outer same-named var"
        );

        let program = parser::parse_script(
            "function bench() {\
               var i = 5;\
               var f = (i) => i + 1;\
               return i + f(1);\
             }",
        )
        .expect("parse");
        let chunk = compile_script_with(&program, false, true).expect("compile");
        assert!(
            chunk.functions[0].chunk.scopes.is_empty(),
            "an arrow parameter must not capture the outer same-named var"
        );

        let outer =
            compile("function make(x) { return function () { return x; }; }").expect("compile");
        assert!(!outer.functions[0].chunk.scopes.is_empty());
    }

    #[test]
    fn unsupported_construct_names_itself() {
        let error = match compile("typeof arguments") {
            Ok(_) => panic!("expected a compile error"),
            Err(error) => error,
        };
        assert!(
            error.message.contains("VM2 does not implement"),
            "{}",
            error.message
        );
    }

    #[test]
    fn heritage_class_compiles_with_class_heritage_op() {
        let chunk = compile("class B {} class C extends B { [key]() {} }").expect("compile");
        let site = chunk.classes.last().expect("class site");
        assert!(site.has_heritage);
        let mut ip = 0;
        let mut saw_heritage = false;
        let mut saw_key_before_heritage = false;
        while ip < chunk.code.len() {
            let (opcode, _, _, _) = super::super::bytecode::unpack(chunk.code[ip]);
            if opcode == op::CLASS_HERITAGE {
                saw_heritage = true;
            }
            if opcode == op::TO_PROPERTY_KEY && !saw_heritage {
                saw_key_before_heritage = true;
            }
            ip += 1 + usize::from(super::super::bytecode::has_imm(opcode));
        }
        assert!(saw_heritage);
        assert!(!saw_key_before_heritage);
    }

    #[test]
    fn class_field_and_static_block_templates_compile() {
        let chunk = compile(
            "class A {\n\
               x = 1;\n\
               ['c']() { return 2; }\n\
               y;\n\
               static s = 3;\n\
               static { this.t = 4; }\n\
               [key] = 5;\n\
             }",
        )
        .expect("compile");
        let site = chunk.classes.last().expect("class site");
        assert_eq!(site.elements.len(), 6);
        assert!(site.elements[0].is_some(), "field template present");
        assert!(site.elements[1].is_some(), "method template present");
        assert!(
            site.elements[2].is_none(),
            "init-less field carries no template"
        );
        assert!(site.elements[3].is_some(), "static field template present");
        assert!(site.elements[4].is_some(), "static block template present");
        assert!(
            site.elements[5].is_some(),
            "computed field template present"
        );
        assert_eq!(site.key_count, 2);
    }

    #[test]
    fn class_field_and_static_block_unsupported_bodies_fall_back() {
        let chunk =
            compile("class A { x = async function () {}; static { this.y = function* () {}; } }")
                .expect("compile");
        let site = chunk.classes.last().expect("class site");
        assert_eq!(site.elements.len(), 2);
        for index in [0, 1] {
            let template_index = site.elements[index].expect("template slot present");
            assert!(
                chunk.functions[template_index].fallback,
                "slot {index} falls back"
            );
        }
    }

    #[test]
    fn decorated_class_forms_compile_on_vm2() {
        for source in [
            "@dec class A {}",
            "class A { @dec x = 1; }",
            "class A { @dec m() {} }",
            "class A { @dec accessor x; }",
        ] {
            let program = parser::parse_script(source).expect("parse");
            compile_script(&program, false)
                .unwrap_or_else(|error| panic!("expected {source} to compile: {}", error.message));
        }
        let chunk = compile("function f() { @dec class A {} return A; } f()").expect("compile");
        let body = &chunk.functions[0].chunk;
        assert!(body.needs_this, "decorator expressions need a FunctionEnv");
        assert!(
            body.this_slot.is_none(),
            "decorator expressions keep `this` out of a direct slot"
        );
        assert!(!body.context_free);
        assert!(!body.env_leaf);
    }

    #[test]
    fn private_class_elements_compile_with_private_ops() {
        let chunk = compile(
            "class A {\n\
               #x = 1;\n\
               #m() { return this.#x; }\n\
               get() { return this.#x; }\n\
               set(v) { this.#x = v; }\n\
               static has(o) { return #x in o; }\n\
             }",
        )
        .expect("compile");
        let mut saw_get = false;
        let mut saw_set = false;
        let mut saw_in = false;
        let mut scan = |source: &Chunk| {
            let mut ip = 0;
            while ip < source.code.len() {
                let (opcode, _, _, _) = super::super::bytecode::unpack(source.code[ip]);
                match opcode {
                    op::GET_PRIVATE => saw_get = true,
                    op::SET_PRIVATE => saw_set = true,
                    op::PRIVATE_IN => saw_in = true,
                    _ => {}
                }
                ip += 1 + usize::from(super::super::bytecode::has_imm(opcode));
            }
        };
        scan(&chunk);
        for template in &chunk.functions {
            scan(&template.chunk);
        }
        assert!(saw_get, "private reads lower to GET_PRIVATE");
        assert!(saw_set, "private writes lower to SET_PRIVATE");
        assert!(saw_in, "private brand checks lower to PRIVATE_IN");
    }

    #[test]
    fn auto_accessors_compile_to_their_desugared_elements() {
        for source in [
            "class A { accessor x = 1; }",
            "class A { accessor #x = 1; }",
        ] {
            let chunk = compile(source).expect("compile");
            let site = chunk.classes.last().expect("class site");
            assert_eq!(site.elements.len(), 3, "{source}");
            assert!(
                site.elements[0].is_some(),
                "storage field with an initializer has a template"
            );
            assert!(site.elements[1].is_some(), "getter has a template");
            assert!(site.elements[2].is_some(), "setter has a template");
        }
        let chunk = compile("class A { accessor x; }").expect("compile");
        let site = chunk.classes.last().expect("class site");
        assert_eq!(site.elements.len(), 3);
        assert!(
            site.elements[0].is_none(),
            "init-less auto-accessor storage has no template"
        );
        assert!(site.elements[1].is_some());
        assert!(site.elements[2].is_some());
    }

    fn collect_chunk_ops(chunk: &Chunk, ops: &mut Vec<u8>) {
        let mut ip = 0;
        while ip < chunk.code.len() {
            let (opcode, _, _, _) = super::super::bytecode::unpack(chunk.code[ip]);
            ops.push(opcode);
            ip += 1 + usize::from(super::super::bytecode::has_imm(opcode));
        }
    }

    #[test]
    fn super_forms_lower_to_super_ops_and_force_function_env() {
        let chunk = compile(
            "class A {\n\
               constructor() { super.toString(); }\n\
               m() { return super.x; }\n\
             }\n\
             class B extends A {\n\
               readName() { return super.y; }\n\
               readComputed(k) { return super[k]; }\n\
               callName() { return super.m(); }\n\
               callComputed(k) { return super[k](); }\n\
               callParen() { return (super.m)(); }\n\
               callSpread(a) { return super.m(...a); }\n\
               assignName(v) { return super.y = v; }\n\
               assignComputed(k, v) { return super[k] = v; }\n\
               compoundName(v) { return super.y += v; }\n\
               compoundComputed(k, v) { return super[k] += v; }\n\
               updateName() { return ++super.y; }\n\
               updateComputed(k) { return super[k]--; }\n\
               andName(v) { return super.y &&= v; }\n\
               orComputed(k, v) { return super[k] ||= v; }\n\
               nullishName(v) { return super.y ??= v; }\n\
               deleteName() { return delete super.y; }\n\
               deleteComputed(k) { return delete super[k]; }\n\
               get g() { return super.y; }\n\
               set s(v) { super.y = v; }\n\
             }",
        )
        .expect("compile");
        fn walk(chunk: &Chunk, saw: &mut [bool; 7]) {
            let mut ops = Vec::new();
            collect_chunk_ops(chunk, &mut ops);
            let mut has_super_op = false;
            for opcode in ops {
                let slot = match opcode {
                    op::SUPER_THIS_CHECK => Some(0),
                    op::SUPER_BASE => Some(1),
                    op::SUPER_GET_NAME => Some(2),
                    op::SUPER_GET_COMPUTED => Some(3),
                    op::SUPER_SET_NAME => Some(4),
                    op::SUPER_SET_COMPUTED => Some(5),
                    op::SUPER_DELETE => Some(6),
                    _ => None,
                };
                if let Some(slot) = slot {
                    saw[slot] = true;
                    has_super_op = true;
                }
            }
            if has_super_op {
                assert!(chunk.needs_this, "super body must force a FunctionEnv");
                assert!(chunk.this_slot.is_none(), "super body must skip this_slot");
                assert!(!chunk.context_free);
            }
            for template in &chunk.functions {
                assert!(!template.fallback, "super method must stay on VM2");
                walk(&template.chunk, saw);
            }
        }
        let mut saw = [false; 7];
        walk(&chunk, &mut saw);
        for (index, seen) in saw.iter().enumerate() {
            assert!(*seen, "missing super op slot {index}");
        }

        let arrow =
            compile("class C { m() { return () => super.x; } }").expect("compile arrow super");
        let method = arrow
            .functions
            .iter()
            .find(|template| !template.chunk.functions.is_empty())
            .expect("method with arrow");
        assert!(!method.fallback);
        assert!(method.chunk.needs_this, "arrow super forces method env");
        assert!(method.chunk.this_slot.is_none());
        let inner = &method.chunk.functions[0];
        assert!(!inner.fallback);
        assert!(inner.chunk.needs_this);
        let mut ops = Vec::new();
        collect_chunk_ops(&inner.chunk, &mut ops);
        assert!(ops.contains(&op::SUPER_GET_NAME));

        let object = compile("var o = { m() { return super.x; }, get g() { return super.y; } };")
            .expect("compile object super");
        let method = object
            .functions
            .iter()
            .find(|template| {
                !template.fallback && {
                    let mut ops = Vec::new();
                    collect_chunk_ops(&template.chunk, &mut ops);
                    ops.contains(&op::SUPER_GET_NAME)
                }
            })
            .expect("object method super lowers natively");
        assert!(method.chunk.needs_this);
    }

    #[test]
    fn super_call_lowers_derived_constructor_and_method() {
        for (source, call_op) in [
            (
                "class B { m() { return 1; } } class D extends B { constructor() { super(); } n() { return super.m(); } }",
                op::SUPER_CALL,
            ),
            (
                "class B { m() { return 1; } } class D extends B { constructor() { super(...[1]); } n() { return super.m(); } }",
                op::SUPER_CALL_SPREAD,
            ),
        ] {
            let chunk = compile(source).expect("compile");
            assert!(
                !chunk.functions.iter().any(|template| template.fallback),
                "derived constructor and methods lower natively: {source}"
            );
            let ctor = chunk
                .functions
                .iter()
                .find(|template| {
                    let mut ops = Vec::new();
                    collect_chunk_ops(&template.chunk, &mut ops);
                    ops.contains(&call_op)
                })
                .unwrap_or_else(|| panic!("constructor must emit {call_op}: {source}"));
            assert!(ctor.chunk.needs_this, "derived ctor forces a FunctionEnv");
            assert!(
                ctor.chunk.this_slot.is_none(),
                "derived ctor skips this_slot"
            );
            assert!(!ctor.chunk.context_free);
            let mut ops = Vec::new();
            collect_chunk_ops(&ctor.chunk, &mut ops);
            let ctor_index = ops
                .iter()
                .position(|opcode| *opcode == op::SUPER_CTOR)
                .expect("super constructor op");
            let call_index = ops
                .iter()
                .position(|opcode| *opcode == call_op)
                .expect("super call op");
            assert!(
                ctor_index < call_index,
                "super ctor resolves before args/call"
            );
            let native = chunk.functions.iter().any(|template| {
                if template.fallback {
                    return false;
                }
                let mut ops = Vec::new();
                collect_chunk_ops(&template.chunk, &mut ops);
                ops.contains(&op::SUPER_GET_NAME)
            });
            assert!(native, "super method must lower natively: {source}");
        }
        let derived_this =
            compile("class B {} class D extends B { constructor() { this.x = 1; } }")
                .expect("compile derived this");
        let ctor = derived_this
            .functions
            .iter()
            .find(|template| chunk_has_op(&template.chunk, op::LOAD_THIS))
            .expect("derived constructor keeps LOAD_THIS");
        assert!(!ctor.fallback);
        assert!(ctor.chunk.needs_this);
        assert!(ctor.chunk.this_slot.is_none());
        let base = compile("class B { constructor() { this.x = 1; } }").expect("compile base this");
        let ctor = base
            .functions
            .iter()
            .find(|template| chunk_has_op(&template.chunk, op::LOAD_LOCAL))
            .expect("base constructor keeps its direct this slot");
        assert!(!ctor.fallback);
        assert!(ctor.chunk.this_slot.is_some());
        for source in [
            "class C { m() { return super.tag`x`; } }",
            "class C { m() { return super.m?.(); } }",
        ] {
            let chunk = compile(source).expect("compile");
            assert!(
                chunk.functions[0].fallback,
                "exotic super form must decline VM2: {source}"
            );
        }
    }

    fn first_body_ops(source: &str) -> Vec<u8> {
        let chunk = compile(source).unwrap_or_else(|error| panic!("compile {source}: {error}"));
        let body = &chunk.functions[0];
        assert!(!body.fallback, "body must lower natively: {source}");
        let mut ops = Vec::new();
        collect_chunk_ops(&body.chunk, &mut ops);
        ops
    }

    #[test]
    fn annex_b_block_function_hoists_copy_natively() {
        let sloppy = first_body_ops(
            "function f() { var getter = () => g; { function g() { return 1; } } return getter(); }",
        );
        assert!(sloppy.contains(&op::ANNEX_B_COPY));

        let strict = first_body_ops(
            "function f() { 'use strict'; var getter = () => g; { function g() { return 1; } } return getter(); }",
        );
        assert!(!strict.contains(&op::ANNEX_B_COPY));

        let statement = first_body_ops(
            "function f() { var getter = () => g; if (true) function g() { return 1; } return getter(); }",
        );
        assert!(statement.contains(&op::ANNEX_B_COPY));
        assert!(statement.contains(&op::MAKE_FUNCTION));
    }

    #[test]
    fn annex_b_hoists_are_per_body() {
        let chunk = compile(
            "function outer() { function inner() { var getter = () => g; { function g() {} } return getter(); } }",
        )
        .expect("compile");
        let outer = &chunk.functions[0];
        let mut outer_ops = Vec::new();
        collect_chunk_ops(&outer.chunk, &mut outer_ops);
        assert!(!outer_ops.contains(&op::ANNEX_B_COPY));
        let inner = &outer.chunk.functions[0];
        let mut inner_ops = Vec::new();
        collect_chunk_ops(&inner.chunk, &mut inner_ops);
        assert!(inner_ops.contains(&op::ANNEX_B_COPY));
    }

    #[test]
    fn annex_b_conflicts_suppress_the_copy() {
        for source in [
            "function f() { var getter = () => g; let g = 1; { function g() {} } return getter; }",
            "function f() { var getter = () => g; const g = 1; { function g() {} } return getter; }",
            "function f() { var getter = () => g; class g {} { function g() {} } return getter; }",
            "function f(g) { var getter = () => g; { function g() {} } return getter; }",
            "function f() { var getter = () => g; try { throw 1; } catch ({ g }) { { function g() {} } } return getter; }",
        ] {
            let ops = first_body_ops(source);
            assert!(!ops.contains(&op::ANNEX_B_COPY), "suppressed: {source}");
        }
    }

    #[test]
    fn annex_b_async_and_generator_block_functions_stay_lexical() {
        for source in [
            "function f() { var getter = () => g; { async function g() {} } return getter; }",
            "function f() { var getter = () => g; { function* g() {} } return getter; }",
        ] {
            let ops = first_body_ops(source);
            assert!(!ops.contains(&op::ANNEX_B_COPY), "lexical only: {source}");
        }
    }

    #[test]
    fn using_declarations_lower_natively() {
        let block = compile("{ using x = null; }").expect("block using");
        assert!(chunk_has_op(&block, op::USING_INIT));
        assert!(chunk_has_op(&block, op::ENTER_SCOPE));
        assert!(chunk_has_op(&block, op::EXIT_SCOPE));
        assert!(!block.scopes.is_empty());
        assert!(!block.context_free);

        let body = first_body_ops("function f() { using x = null; return 1; }");
        assert!(body.contains(&op::USING_INIT));
        assert!(body.contains(&op::EXIT_SCOPE));

        let captured = compile("var g; { using x = null; g = () => x; }").expect("captured");
        assert!(chunk_has_op(&captured, op::USING_INIT));
        assert!(!captured.functions.iter().any(|template| template.fallback));

        for source in [
            "for (using x = null; false; ) {}",
            "for (using x of []) {}",
            "switch (0) { case 0: { using x = null; } break; }",
        ] {
            let chunk = compile(source).unwrap_or_else(|error| panic!("compile {source}: {error}"));
            let mut ops = Vec::new();
            collect_chunk_ops(&chunk, &mut ops);
            assert!(ops.contains(&op::USING_INIT), "native using: {source}");
        }
        let non_simple = compile("function f(a = 1) { using x = null; return a; }")
            .expect("non-simple function");
        assert!(!non_simple.functions[0].fallback);
        let mut ops = Vec::new();
        collect_chunk_ops(&non_simple.functions[0].chunk, &mut ops);
        assert!(ops.contains(&op::USING_INIT));
    }

    #[test]
    fn using_declarations_decline_await_using() {
        let chunk = compile("async function f() { await using x = null; }").expect("compile");
        assert!(chunk.functions[0].fallback);
        let chunk =
            compile("async function f() { for (await using x of []) {} }").expect("compile");
        assert!(chunk.functions[0].fallback);
        let chunk =
            compile("async function f() { for await (using x of []) {} }").expect("compile");
        assert!(chunk.functions[0].fallback);
    }

    #[test]
    fn with_statements_lower_natively() {
        let script = compile("var x = 1; with ({ x: 2 }) { x; } x").expect("with script");
        assert!(chunk_has_op(&script, op::ENTER_WITH));
        assert!(chunk_has_op(&script, op::LEAVE_WITH));
        assert!(script.dynamic_env);
        assert!(script.script_slots.is_empty(), "with disables script slots");

        let chunk = compile(
            "function f(o) {\
               var x = 1; let y = 2;\
               function g() { return x; }\
               with (o) { x = 3; y = 4; g(); delete x; typeof y; }\
               return x;\
             } f({});",
        )
        .expect("with function");
        assert!(!chunk.functions[0].fallback);
        let body = &chunk.functions[0].chunk;
        assert!(body.dynamic_env);
        assert!(!body.context_free);
        assert!(!body.env_leaf);
        assert!(!body.method_leaf);
        let mut ops = Vec::new();
        collect_chunk_ops(body, &mut ops);
        for expected in [
            op::ENTER_WITH,
            op::LEAVE_WITH,
            op::ENTER_SCOPE,
            op::RESOLVE_IDENT_PUSH,
            op::GET_REF_VALUE,
            op::GET_REF_THIS,
            op::POP_REF,
            op::STORE_REF_POP,
            op::DELETE_IDENT,
        ] {
            assert!(ops.contains(&expected), "missing op {expected}");
        }
        for local_op in [
            op::LOAD_LOCAL,
            op::STORE_LOCAL,
            op::LOAD_LEXICAL,
            op::STORE_LEXICAL,
            op::INIT_LEXICAL,
        ] {
            assert!(
                !ops.contains(&local_op),
                "with body must keep bindings in env records (found {local_op})"
            );
        }
        let names: HashSet<crux::AtomId> = body
            .scopes
            .iter()
            .flat_map(|scope| scope.bindings.iter().map(|binding| binding.name))
            .collect();
        for name in ["o", "x", "y", "g"] {
            assert!(
                names.contains(&crux::intern_utf8(name)),
                "missing env binding {name}"
            );
        }

        let nonsimple =
            compile("function f(a = 1) { with ({}) { return a; } } f();").expect("nonsimple");
        assert!(!nonsimple.functions[0].fallback);
        assert!(nonsimple.functions[0].chunk.dynamic_env);
        let mut ops = Vec::new();
        collect_chunk_ops(&nonsimple.functions[0].chunk, &mut ops);
        assert!(ops.contains(&op::ENTER_WITH));
        assert!(!ops.contains(&op::LOAD_LOCAL));

        let arrow = compile("var f = () => { with ({}) { 1; } }; f();").expect("arrow");
        assert!(!arrow.functions[0].fallback);
        assert!(chunk_has_op(&arrow.functions[0].chunk, op::ENTER_WITH));

        let method =
            compile("var o = { m() { with ({}) { return 1; } } }; o.m();").expect("method");
        assert!(!method.functions[0].fallback);
        assert!(chunk_has_op(&method.functions[0].chunk, op::ENTER_WITH));
    }

    #[test]
    fn with_analysis_is_per_body_and_keeps_nested_locals_fast() {
        let chunk = compile(
            "function outer(o) {\
               function inner() { var v = 1; return v; }\
               with (o) {}\n               return inner();\
             } outer({});",
        )
        .expect("outer with");
        let outer = &chunk.functions[0];
        assert!(!outer.fallback);
        assert!(outer.chunk.dynamic_env);
        let inner = &outer.chunk.functions[0];
        assert!(!inner.fallback);
        assert!(
            !inner.chunk.dynamic_env,
            "inner sees no with in its closure"
        );
        assert!(inner.chunk.scopes.is_empty());
        assert!(chunk_has_op(&inner.chunk, op::LOAD_LOCAL));
        assert!(chunk_has_op(&inner.chunk, op::STORE_LOCAL));
        assert!(!chunk_has_op(&inner.chunk, op::ENTER_WITH));

        let inside = compile(
            "function outer(o) {\
               with (o) {\
                 function inner() { var v = 1; return v; }\
                 return inner();\
               }\
             } outer({});",
        )
        .expect("nested in with");
        let outer = &inside.functions[0];
        assert!(!outer.fallback);
        let inner = &outer.chunk.functions[0];
        assert!(!inner.fallback);
        assert!(inner.chunk.dynamic_env, "inner may capture the with env");
        assert!(
            inner.chunk.scopes.is_empty(),
            "inner locals stay in registers"
        );
        assert!(chunk_has_op(&inner.chunk, op::LOAD_LOCAL));
        assert!(chunk_has_op(&inner.chunk, op::STORE_LOCAL));
        assert!(!chunk_has_op(&inner.chunk, op::ENTER_SCOPE));

        let numeric = compile(
            "function outer(o) {\
               with (o) { function inner(a) { return a + 1; } return inner(1); }\
             } outer({});",
        )
        .expect("numeric inner in with");
        let numeric_inner = &numeric.functions[0].chunk.functions[0];
        assert!(numeric_inner.chunk.dynamic_env);
        assert!(
            numeric_inner.chunk.context_free,
            "pure numeric inner body remains context-free"
        );

        let nested_fn = compile(
            "function outer() { function inner() { with ({}) { 1; } } return inner(); } outer();",
        )
        .expect("with only inside inner");
        let outer = &nested_fn.functions[0];
        assert!(!outer.chunk.dynamic_env, "outer body has no with");
        let inner = &outer.chunk.functions[0];
        assert!(inner.chunk.dynamic_env);
        assert!(chunk_has_op(&inner.chunk, op::ENTER_WITH));

        assert!(parser::parse_script("'use strict'; with ({}) {}").is_err());
        assert!(!compile("var x = 1; x + 1").expect("plain").dynamic_env);
    }
}
