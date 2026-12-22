//! The lowered core body: fixed-width instructions plus the pools and side
//! tables their operands address.
//!
//! [`super::lower::lower_body`] produces this from a [`CompiledBody`]. The
//! instruction stream is payload-free: every literal value lives in `consts`,
//! and every structured payload the core ops address by index lives in
//! [`SideTables`]. The pools are owned here so the lowering can append to them,
//! unlike a `Step` body that may only reference its existing `consts`.
//!
//! GC values held by the pools (the constant pool, regexp pattern/flags,
//! template quasis, closure `named` strings, runtime name lists, symbol
//! property keys, and register-leaf literals) are traced by [`CoreBody`]'s
//! `Trace` impl.
#![allow(dead_code)]

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::OnceLock;

use crux::heap::{GcAny, Trace};
use crux::property::PropertyKey;
use crux::string::JsString;
use crux::value::Value;
use crux::{AtomId, Span};
use syntax::ast::{
    ArrowBody, BinaryOp, BindingElement, BindingPattern, Block, Class, ForBinding, Function, Stmt,
    TemplateLiteral, UpdateOp, VarDeclKind, VarDeclarator,
};

use super::isa::Inst;
use super::{CompiledBody, CompoundRhs, FastLoopVar, Handler, LeafOp, RegOperand, RelLimit};
use crate::function::{OuterChain, PerIterationChain, SiteCell};

/// The lazily lowered core body cached on a [`CompiledBody`] for the
/// `SLAG_IR=core` seam. Cloning shares the lowered program (every clone of a
/// body runs the same immutable instruction stream). Empty until the core
/// interpreter first enters the body, and a no-op on the default `step` path.
#[derive(Default)]
pub struct CoreBodyCache {
    lowered: RefCell<Option<Rc<CoreBody>>>,
}

impl CoreBodyCache {
    pub(crate) fn get(&self) -> Option<Rc<CoreBody>> {
        self.lowered
            .try_borrow()
            .ok()
            .and_then(|cached| cached.clone())
    }

    /// Read the cached core body's core-JIT fast pointer without cloning the
    /// `Rc`: the compiled-call fast path (`lookup_info_for`) consults this on
    /// every call/leaf probe, and only the first compile needs the shared body.
    pub(crate) fn jit_info(&self) -> Option<usize> {
        self.lowered
            .try_borrow()
            .ok()
            .and_then(|cached| cached.as_ref().map(|core| core.jit_info.get()))
    }

    pub(crate) fn set(&self, body: Rc<CoreBody>) {
        // The cache is only borrowed for a lookup/clone; lowering never
        // re-enters the cache, so the mutable borrow is uncontended. A
        // re-entrant attempt is ignored rather than panicking.
        if let Ok(mut cached) = self.lowered.try_borrow_mut() {
            *cached = Some(body);
        }
    }
}

impl std::fmt::Debug for CoreBodyCache {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let lowered = self
            .lowered
            .try_borrow()
            .ok()
            .is_some_and(|cached| cached.is_some());
        formatter
            .debug_struct("CoreBodyCache")
            .field("lowered", &lowered)
            .finish()
    }
}

impl Clone for CoreBodyCache {
    fn clone(&self) -> Self {
        let lowered = self
            .lowered
            .try_borrow()
            .ok()
            .and_then(|cached| cached.clone());
        Self {
            lowered: RefCell::new(lowered),
        }
    }
}

/// A lowered function body: the instruction stream, its constant pool, and the
/// side tables the op operands index.
pub struct CoreBody {
    pub code: Vec<Inst>,
    pub consts: Vec<Value>,
    pub side: SideTables,
    /// The `try` handler table with its ranges and targets translated from
    /// `Step` indices to instruction indices. The control machinery
    /// (`control_transfer`, `throw_machinery`) compares them against the core
    /// instruction pointer, so the tuple the caller supplies must already be in
    /// that space.
    pub handlers: Vec<Handler>,
    /// The handler-only carrier the control and tail-call machinery take as
    /// its `body` argument. Built once with the lowered body instead of per
    /// activation: its `handlers` are the instruction-indexed table above,
    /// and every other field is empty/none (no `steps`, `consts`, `scope` or
    /// feedback is ever read through it).
    pub carrier: Rc<CompiledBody>,
    /// The core-JIT fast pointer for this lowered program: `0` = not yet
    /// consulted, `1` = known non-compilable, otherwise a `*const
    /// JitCompiledInfo` owned by the installed core-JIT cache. The cache does
    /// not evict live entries in M4-A (work/lifetime admission is M4-C); a
    /// guard deopt clears this to `0` and bumps `deopt_retries`, so the next
    /// consult rebuilds the entry guard-free. The field lives on the `CoreBody`
    /// rather than the `Step`-indexed `CompiledBody::jit_info` so the two tiers'
    /// fast pointers cannot overwrite each other.
    pub(crate) jit_info: Cell<usize>,
    /// How many times a compiled core body has deopted back to the core
    /// interpreter. A mismatch with the cache entry's retry count means the
    /// cached code carries a speculation that already failed; the cache rebuilds
    /// it with guards off (the core lift disables speculative read guards when
    /// this is non-zero).
    pub(crate) deopt_retries: Cell<u32>,
    /// Instruction-indexed observation records, sized to `code.len()` and
    /// allocated on first write. Mirrors [`CompiledBody::feedback`] for the
    /// core instruction space; the core interpreter records the same
    /// member-read and call site families the `Step` interpreter records, and
    /// any future core-tier pass consumes them through the shared
    /// [`crate::feedback`] policy (site valves, budgets, respec thresholds).
    /// Traced by [`CoreBody`]'s `Trace` impl because a call site retains its
    /// first callee value.
    pub(crate) feedback: RefCell<Option<crate::feedback::Feedback>>,
}

impl CoreBody {
    /// The core body's deopt generation. Used by the core-JIT lift to drop
    /// speculative guards after a deopt and by the cache to detect a stale
    /// compiled entry.
    #[must_use]
    pub fn deopt_retries(&self) -> u32 {
        self.deopt_retries.get()
    }

    /// Record one member-read observation at core instruction `ip` (the core
    /// mirror of [`CompiledBody::record_member_read`]).
    pub(crate) fn record_member_read(&self, ip: usize, map: u64) {
        crate::feedback::record_member_read_site(&self.feedback, self.code.len(), ip, map);
    }

    /// Record the result type of one member read at core instruction `ip`.
    pub(crate) fn record_member_read_type(&self, ip: usize, is_number: bool) {
        crate::feedback::record_member_read_type_site(
            &self.feedback,
            self.code.len(),
            ip,
            is_number,
        );
    }

    /// Record one call-site observation at core instruction `ip` (the core
    /// mirror of [`CompiledBody::record_call`]).
    pub(crate) fn record_call(
        &self,
        ip: usize,
        identity: u64,
        function_id: u64,
        callee: Value,
        certified: bool,
        steps: u32,
    ) {
        crate::feedback::record_call_site(
            &self.feedback,
            self.code.len(),
            ip,
            identity,
            function_id,
            callee,
            certified,
            steps,
        );
    }

    /// Fast-path repeat observation at core instruction `ip`.
    pub(crate) fn record_repeat_call(&self, ip: usize, callee: &Value) -> bool {
        crate::feedback::record_repeat_call_site(&self.feedback, ip, callee)
    }
}

/// A `RegExp` literal site: the pattern and flags of a `Step::RegExpLiteral`.
pub struct RegexpSite {
    pub pattern: JsString,
    pub flags: JsString,
}

/// A clause-creation site shared by `Step::CreateFunction`, `Step::CreateArrow`
/// and `Step::FunctionDeclInit`, and by the object-literal method/accessor
/// sites (`ObjectMethodName`, `ObjectMethodComputed`, `ObjectAccessorName`,
/// `ObjectAccessorComputed`).
pub enum ClosureSite {
    Function {
        function: Box<Function>,
        strict: bool,
        named: Option<JsString>,
        outer_chain: OuterChain,
        per_iteration_chain: PerIterationChain,
        site: SiteCell,
    },
    Arrow {
        is_async: bool,
        params: Vec<BindingElement>,
        body: ArrowBody,
        strict: bool,
        named: Option<JsString>,
        outer_chain: OuterChain,
        per_iteration_chain: PerIterationChain,
        span: Span,
        site: SiteCell,
    },
    Declaration {
        name: AtomId,
        function: Box<Function>,
        frame_slot: Option<usize>,
        context_slot: Option<usize>,
        outer_chain: OuterChain,
        per_iteration_chain: PerIterationChain,
    },
    MethodName {
        name: AtomId,
        function: Function,
    },
    MethodComputed {
        function: Function,
    },
    AccessorName {
        name: AtomId,
        get: bool,
        param: Option<BindingElement>,
        body: Block,
        span: Span,
    },
    AccessorComputed {
        get: bool,
        param: Option<BindingElement>,
        body: Block,
        span: Span,
    },
}

/// A declaration/environment site shared by `Step::FunctionDecl`,
/// `Step::EnterBlock`, `Step::CatchBind`, `Step::EnterLoopEnv`,
/// `Step::ClassBegin` and `Step::ClassFinish`.
pub enum DeclSite {
    Function(Box<Stmt>),
    Block(Vec<Stmt>),
    Catch {
        param: Option<BindingPattern>,
        decls: Vec<Stmt>,
    },
    Loop {
        kind: VarDeclKind,
        decls: Vec<VarDeclarator>,
    },
    ClassBegin {
        class: Box<Class>,
        key_count: usize,
    },
    ClassFinish {
        class: Box<Class>,
        binding: Option<AtomId>,
        key_count: usize,
    },
}

/// A fused canonical loop head (`Step::FastLoopHead`).
pub struct LoopHead {
    pub var: FastLoopVar,
    pub op: BinaryOp,
    pub limit: RelLimit,
    pub inc: UpdateOp,
    pub body_start: usize,
    pub after: usize,
}

/// A general loop-invariant member-read guard (`Step::HoistMemberGuard`).
pub struct MemberGuard {
    pub reads: Vec<(usize, AtomId, usize, bool)>,
    pub prim_slots: Vec<usize>,
    pub numbers: bool,
    pub int_slots: Vec<usize>,
    pub target: usize,
}

/// An invariant-global read guard (`Step::HoistGlobalGuard`).
pub struct GlobalGuard {
    pub reads: Vec<(AtomId, usize)>,
    pub env: bool,
    pub target: usize,
}

/// A `yield*` delegation site (`Step::YieldStarNext`/`YieldStarResume`): the
/// three absolute instruction targets the delegation's continuation needs.
pub struct YieldStarSite {
    pub loop_top: usize,
    pub done: usize,
    pub yield_at: usize,
}

/// The structured payloads a core op addresses by an `imm`/`b` index.
#[derive(Default)]
pub struct SideTables {
    pub regexps: Vec<RegexpSite>,
    pub templates: Vec<Vec<JsString>>,
    pub template_literals: Vec<TemplateLiteral>,
    pub closures: Vec<ClosureSite>,
    pub declarations: Vec<DeclSite>,
    pub patterns: Vec<BindingPattern>,
    pub for_bindings: Vec<ForBinding>,
    pub name_lists: Vec<Vec<JsString>>,
    pub name_slices: Vec<Box<[AtomId]>>,
    pub excluded_keys: Vec<Vec<PropertyKey>>,
    pub property_keys: Vec<PropertyKey>,
    pub global_pairs: Vec<Box<[(usize, AtomId)]>>,
    pub member_guards: Vec<MemberGuard>,
    pub global_guards: Vec<GlobalGuard>,
    pub reg_bodies: Vec<Box<[LeafOp]>>,
    pub arg_slot_lists: Vec<Vec<usize>>,
    pub compound_rhs: Vec<CompoundRhs>,
    pub rel_limits: Vec<RelLimit>,
    pub loop_heads: Vec<LoopHead>,
    pub loop_vars: Vec<FastLoopVar>,
    pub yield_star_sites: Vec<YieldStarSite>,
    /// The compiled fast-array cursor slots `(array_slot, index_slot)` of a
    /// `for-of` head; `ForOfBegin`'s `a` is `index + 1` (0 = no cursor).
    pub for_of_cursors: Vec<(usize, usize)>,
    /// ForOfNextBindLocal fast-array cursor slots keyed by the core instruction
    /// index of the `ForOfNext` op (the side table the instruction operands
    /// cannot address).
    pub for_of_bind_cursors: Vec<(u32, (usize, usize))>,
}

impl SideTables {
    pub fn push_regexp(&mut self, pattern: JsString, flags: JsString) -> u32 {
        let index = self.regexps.len() as u32;
        self.regexps.push(RegexpSite { pattern, flags });
        index
    }

    pub fn push_template(&mut self, quasis: Vec<JsString>) -> u32 {
        let index = self.templates.len() as u32;
        self.templates.push(quasis);
        index
    }

    pub fn push_template_literal(&mut self, literal: TemplateLiteral) -> u32 {
        let index = self.template_literals.len() as u32;
        self.template_literals.push(literal);
        index
    }

    pub fn push_closure(&mut self, site: ClosureSite) -> u32 {
        let index = self.closures.len() as u32;
        self.closures.push(site);
        index
    }

    pub fn push_declaration(&mut self, site: DeclSite) -> u32 {
        let index = self.declarations.len() as u32;
        self.declarations.push(site);
        index
    }

    pub fn push_pattern(&mut self, pattern: BindingPattern) -> u32 {
        let index = self.patterns.len() as u32;
        self.patterns.push(pattern);
        index
    }

    pub fn push_for_binding(&mut self, binding: ForBinding) -> u32 {
        let index = self.for_bindings.len() as u32;
        self.for_bindings.push(binding);
        index
    }

    pub fn push_name_list(&mut self, names: Vec<JsString>) -> u32 {
        let index = self.name_lists.len() as u32;
        self.name_lists.push(names);
        index
    }

    pub fn push_name_slice(&mut self, names: Box<[AtomId]>) -> u32 {
        let index = self.name_slices.len() as u32;
        self.name_slices.push(names);
        index
    }

    pub fn push_excluded_keys(&mut self, keys: Vec<PropertyKey>) -> u32 {
        let index = self.excluded_keys.len() as u32;
        self.excluded_keys.push(keys);
        index
    }

    pub fn push_property_key(&mut self, key: PropertyKey) -> u32 {
        let index = self.property_keys.len() as u32;
        self.property_keys.push(key);
        index
    }

    pub fn push_global_pairs(&mut self, pairs: Box<[(usize, AtomId)]>) -> u32 {
        let index = self.global_pairs.len() as u32;
        self.global_pairs.push(pairs);
        index
    }

    pub fn push_member_guard(&mut self, guard: MemberGuard) -> u32 {
        let index = self.member_guards.len() as u32;
        self.member_guards.push(guard);
        index
    }

    pub fn push_global_guard(&mut self, guard: GlobalGuard) -> u32 {
        let index = self.global_guards.len() as u32;
        self.global_guards.push(guard);
        index
    }

    pub fn push_reg_body(&mut self, ops: Box<[LeafOp]>) -> u32 {
        let index = self.reg_bodies.len() as u32;
        self.reg_bodies.push(ops);
        index
    }

    pub fn push_arg_slot_list(&mut self, slots: Vec<usize>) -> u32 {
        let index = self.arg_slot_lists.len() as u32;
        self.arg_slot_lists.push(slots);
        index
    }

    pub fn push_compound_rhs(&mut self, rhs: CompoundRhs) -> u32 {
        let index = self.compound_rhs.len() as u32;
        self.compound_rhs.push(rhs);
        index
    }

    pub fn push_rel_limit(&mut self, limit: RelLimit) -> u32 {
        let index = self.rel_limits.len() as u32;
        self.rel_limits.push(limit);
        index
    }

    pub fn push_loop_head(&mut self, head: LoopHead) -> u32 {
        let index = self.loop_heads.len() as u32;
        self.loop_heads.push(head);
        index
    }

    pub fn push_loop_var(&mut self, var: FastLoopVar) -> u32 {
        let index = self.loop_vars.len() as u32;
        self.loop_vars.push(var);
        index
    }

    pub fn push_yield_star_site(&mut self, site: YieldStarSite) -> u32 {
        let index = self.yield_star_sites.len() as u32;
        self.yield_star_sites.push(site);
        index
    }

    pub fn push_for_of_cursor(&mut self, cursor: (usize, usize)) -> u32 {
        let index = self.for_of_cursors.len() as u32;
        self.for_of_cursors.push(cursor);
        index
    }

    pub fn push_for_of_bind_cursor(&mut self, ip: u32, cursor: (usize, usize)) {
        self.for_of_bind_cursors.push((ip, cursor));
    }

    /// The fused fast-array cursor of the `ForOfNext` instruction at `ip`.
    pub fn for_of_bind_cursor(&self, ip: usize) -> Option<(usize, usize)> {
        self.for_of_bind_cursors
            .iter()
            .rev()
            .find(|(at, _)| *at as usize == ip)
            .map(|&(_, cursor)| cursor)
    }
}

impl Trace for CoreBody {
    fn trace(&self, visit: &mut dyn FnMut(GcAny)) {
        for value in &self.consts {
            value.trace(visit);
        }
        self.side.trace(visit);
        if let Ok(feedback) = self.feedback.try_borrow()
            && let Some(store) = feedback.as_ref()
        {
            store.trace(visit);
        }
    }
}

impl Trace for SideTables {
    fn trace(&self, visit: &mut dyn FnMut(GcAny)) {
        for regexp in &self.regexps {
            regexp.pattern.trace(visit);
            regexp.flags.trace(visit);
        }
        for template in &self.templates {
            for quasi in template {
                quasi.trace(visit);
            }
        }
        for closure in &self.closures {
            closure.trace(visit);
        }
        for names in &self.name_lists {
            for name in names {
                name.trace(visit);
            }
        }
        for keys in &self.excluded_keys {
            trace_keys(keys, visit);
        }
        trace_keys(&self.property_keys, visit);
        for ops in &self.reg_bodies {
            for op in ops.iter() {
                trace_leaf_op(op, visit);
            }
        }
    }
}

impl Trace for ClosureSite {
    fn trace(&self, visit: &mut dyn FnMut(GcAny)) {
        match self {
            ClosureSite::Function {
                named: Some(name), ..
            }
            | ClosureSite::Arrow {
                named: Some(name), ..
            } => name.trace(visit),
            _ => {}
        }
    }
}

fn trace_keys(keys: &[PropertyKey], visit: &mut dyn FnMut(GcAny)) {
    for key in keys {
        if let PropertyKey::Symbol(symbol) = key {
            symbol.trace(visit);
        }
    }
}

/// Trace a register op's literal heap values, mirroring the `Step` body's
/// `RunRegBody` arm.
fn trace_leaf_op(op: &LeafOp, visit: &mut dyn FnMut(GcAny)) {
    let operand = |operand: &RegOperand, visit: &mut dyn FnMut(GcAny)| {
        if let RegOperand::Const(value) = operand {
            value.trace(visit);
        }
    };
    match op {
        LeafOp::LoadConst(value) | LeafOp::BinConst { value, .. } => value.trace(visit),
        LeafOp::StoreMemberName { value, .. } => operand(value, visit),
        LeafOp::StoreMemberComputed { key, value } => {
            operand(key, visit);
            operand(value, visit);
        }
        LeafOp::StoreMemberComputedSlot { key, value, .. } => {
            operand(key, visit);
            operand(value, visit);
        }
        LeafOp::StoreMemberComputedLocal { key, .. } => operand(key, visit),
        LeafOp::CompoundMemberComputedLocal { key, rhs, .. } => {
            operand(key, visit);
            operand(rhs, visit);
        }
        LeafOp::CompoundMemberNameLocal { rhs, .. } => operand(rhs, visit),
        LeafOp::UpdateMemberComputedLocal { key, .. } => operand(key, visit),
        LeafOp::GetMemberComputed { key, .. } | LeafOp::GetMemberComputedLocal { key, .. } => {
            operand(key, visit);
        }
        _ => {}
    }
}

thread_local! {
    /// Test-only overrides for the two process-global seams. Production code
    /// never writes them; the ordering tests set them deterministically on their
    /// own thread without racing the `OnceLock` reads in parallel tests.
    static CORE_MODE_OVERRIDE: Cell<Option<bool>> = const { Cell::new(None) };
    static CORE_JIT_OVERRIDE: Cell<Option<bool>> = const { Cell::new(None) };
}

/// A scoped test override for [`core_selected`] / [`core_jit_selected`]. Its
/// `Drop` restores the thread's previous values, so panics leave the harness
/// clean. Production builds never construct one.
#[doc(hidden)]
pub struct CoreModeTestGuard {
    previous_core: Option<bool>,
    previous_jit: Option<bool>,
}

impl Drop for CoreModeTestGuard {
    fn drop(&mut self) {
        CORE_MODE_OVERRIDE.with(|cell| cell.set(self.previous_core));
        CORE_JIT_OVERRIDE.with(|cell| cell.set(self.previous_jit));
    }
}

/// Force the core interpreter / core JIT selection on the current thread for a
/// test (a narrow test seam; production reads `SLAG_IR` / `SLAG_CORE_JIT` once).
#[doc(hidden)]
pub fn force_core_mode_for_tests(core: bool, core_jit: bool) -> CoreModeTestGuard {
    let previous_core = CORE_MODE_OVERRIDE.with(|cell| cell.replace(Some(core)));
    let previous_jit = CORE_JIT_OVERRIDE.with(|cell| cell.replace(Some(core_jit)));
    CoreModeTestGuard {
        previous_core,
        previous_jit,
    }
}

/// Whether the core-ISA interpreter is selected (`SLAG_IR=core`).
///
/// The environment is read once into a `OnceLock`, so a body dispatch pays a
/// single atomic load and never an `env::var` call on the hot path. Unset (or
/// any other value) keeps the existing `Step` interpreter.
pub(crate) fn core_selected() -> bool {
    if let Some(override_value) = CORE_MODE_OVERRIDE.with(|cell| cell.get()) {
        return override_value;
    }
    static SELECTED: OnceLock<bool> = OnceLock::new();
    *SELECTED.get_or_init(|| matches!(std::env::var("SLAG_IR").as_deref(), Ok("core")))
}

/// Whether the core-ISA Cranelift tier is requested (`SLAG_CORE_JIT=1`). It is
/// only consulted inside the core seam, so `SLAG_IR=core` alone keeps the core
/// interpreter and the default `step` path is untouched. Read once.
pub(crate) fn core_jit_selected() -> bool {
    if let Some(override_value) = CORE_JIT_OVERRIDE.with(|cell| cell.get()) {
        return override_value;
    }
    static SELECTED: OnceLock<bool> = OnceLock::new();
    *SELECTED.get_or_init(|| matches!(std::env::var("SLAG_CORE_JIT").as_deref(), Ok("1")))
}

/// The initial `jit_info` mark for a compiled body. When the core seam is on the
/// body is marked permanently non-compilable: the JIT compiles the `Step` stream
/// and deopts to a `Step` index, which the core interpreter would read as an
/// instruction index. The `Step` path keeps its normal `0` (unconsulted) mark.
pub(crate) fn initial_jit_info() -> usize {
    usize::from(core_selected())
}

/// The core body for `body`, lowering it on first use and caching it in the
/// body's own [`CoreBodyCache`] for the body's lifetime.
pub(crate) fn core_body_for(body: &CompiledBody) -> Rc<CoreBody> {
    if let Some(cached) = body.core_body.get() {
        return cached;
    }
    let lowered = Rc::new(super::lower::lower_body(body));
    body.core_body.set(lowered.clone());
    lowered
}

/// Trace a body's cached core body. A no-op unless the seam is on and the body
/// has actually been lowered, so the `Step`-path trace is unchanged.
pub(crate) fn trace_core_body(body: &CompiledBody, visit: &mut dyn FnMut(GcAny)) {
    if !core_selected() {
        return;
    }
    if let Some(cached) = body.core_body.get() {
        CoreBody::trace(&cached, visit);
    }
}

/// Build the handler-only carrier `CompiledBody` the core lane's control and
/// error machinery reads (`control_transfer`, `throw_machinery`,
/// `throw_js_error`, `find_finally_frame`, `step_inside_finally`, the tail-call
/// helpers). Only `handlers`, `strict` and `env_constant` are meaningful; the
/// pools, steps, scope and feedback stay empty so nothing is cloned per
/// activation.
pub(crate) fn handler_carrier(
    handlers: &[Handler],
    strict: bool,
    env_constant: bool,
) -> CompiledBody {
    CompiledBody {
        steps: Vec::new(),
        consts: Vec::new(),
        body_site: 0,
        script: std::cell::Cell::new(None),
        handlers: handlers.to_vec(),
        strict,
        scope: None,
        env_constant,
        leaf: false,
        leaf_needs_env: false,
        leaf_uses_env: false,
        leaf_ops: None,
        reg_ops: None,
        script_globals: None,
        jit_info: std::cell::Cell::new(0),
        deopt_retries: std::cell::Cell::new(0),
        jit_calls: std::cell::Cell::new(0),
        jit_work: std::cell::Cell::new(0),
        jit_evictions: std::cell::Cell::new(0),
        jit_used: std::cell::Cell::new(0),
        ident_names: Vec::new(),
        has_loop: false,
        is_script: false,
        has_call_apply: false,
        has_call_intrinsic: false,
        max_stack: 0,
        nested_gate: std::cell::Cell::new(None),
        construct_gate: std::cell::Cell::new(None),
        same_stack_gate: std::cell::Cell::new(None),
        certified_gate: std::cell::Cell::new(None),
        self_gate: std::cell::Cell::new(None),
        feedback: std::cell::RefCell::new(None),
        spec: std::cell::RefCell::new(None),
        respec: std::cell::Cell::new(0),
        respec_step: std::cell::Cell::new(u32::MAX),
        spec_budget: std::cell::Cell::new(u32::MAX),
        force_opt: std::cell::Cell::new(false),
        core_body: CoreBodyCache::default(),
    }
}
