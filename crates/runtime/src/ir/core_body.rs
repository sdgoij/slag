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

use std::cell::{Cell, OnceCell, RefCell};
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

use super::isa::{Inst, Op};
use super::{CompiledBody, CompoundRhs, FastLoopVar, Handler, LeafOp, RegOperand, RelLimit};
use crate::function::{OuterChain, PerIterationChain, SiteCell};

/// The lazily lowered core body cached on a [`CompiledBody`] for the
/// `SLAG_IR=core` seam. Cloning shares the lowered program (every clone of a
/// body runs the same immutable instruction stream). Empty until the core
/// interpreter first enters the body, and a no-op on the default `step` path.
#[derive(Default)]
pub struct CoreBodyCache {
    lowered: OnceCell<Rc<CoreBody>>,
}

impl CoreBodyCache {
    pub(crate) fn get(&self) -> Option<Rc<CoreBody>> {
        self.lowered.get().cloned()
    }

    /// Borrow the cached lowered body without cloning the `Rc` (the hot
    /// call/entry paths use this; the cache is filled once and never replaced).
    pub(crate) fn get_ref(&self) -> Option<&Rc<CoreBody>> {
        self.lowered.get()
    }

    /// Borrow the cached lowered body, lowering it on first use.
    pub(crate) fn get_or_init(&self, init: impl FnOnce() -> Rc<CoreBody>) -> &Rc<CoreBody> {
        self.lowered.get_or_init(init)
    }

    /// Read the cached core body's core-JIT fast pointer without cloning the
    /// `Rc`: the compiled-call fast path (`lookup_info_for`) consults this on
    /// every call/leaf probe, and only the first compile needs the shared body.
    pub(crate) fn jit_info(&self) -> Option<usize> {
        self.lowered.get().map(|core| core.jit_info.get())
    }

    /// Bump the cached core body's compiled-entry use counter without cloning
    /// the `Rc` (the per-call fast path).
    pub(crate) fn note_jit_use(&self) {
        if let Some(core) = self.lowered.get() {
            core.note_jit_use();
        }
    }
}

impl std::fmt::Debug for CoreBodyCache {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("CoreBodyCache")
            .field("lowered", &self.lowered.get().is_some())
            .finish()
    }
}

impl Clone for CoreBodyCache {
    fn clone(&self) -> Self {
        let lowered = OnceCell::new();
        if let Some(cached) = self.lowered.get() {
            let _ = lowered.set(cached.clone());
        }
        Self { lowered }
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
    /// Executed work accumulated by the core interpreter and the shared
    /// register runner while this body is uncompiled: one body-length unit per
    /// entry and per loop back edge, matching the Step tier's work unit. The
    /// M4-C admission gate compares it with a compile-cost estimate; the cache
    /// resets it on eviction so an evicted body re-earns its compile.
    pub(crate) jit_work: Cell<u32>,
    /// Core-JIT consultations while uncompiled (diagnostics/admission).
    pub(crate) jit_calls: Cell<u32>,
    /// Entries into the compiled core body since the eviction policy last
    /// decayed its counters (used by least-used eviction, like
    /// `CompiledBody::jit_used`).
    pub(crate) jit_used: Cell<u32>,
    /// How many times the cache has evicted this body's compiled core entry.
    pub(crate) jit_evictions: Cell<u32>,
    /// Work count at which a budget-declined body may retry admission; avoids
    /// an elapsed-time/budget check on every call while the budget is full.
    pub(crate) jit_budget_retry: Cell<u32>,
    /// Work count below which the body skips the admission consult entirely
    /// (set to the work threshold when a consult is deferred). The common
    /// interpreted call then pays a load-and-compare instead of the full
    /// consult (thread-local override/eager checks, generation atomic and
    /// deferral bookkeeping).
    pub(crate) jit_retry_work: Cell<u32>,
    /// Cached admission threshold and the compile-count generation it was
    /// computed under, so a deferred hot body's per-call consult is a load and
    /// compare rather than a cost-model calculation.
    pub(crate) jit_threshold: Cell<u64>,
    pub(crate) jit_threshold_gen: Cell<u64>,
    /// Whether this episode's deferral was already reported to the process
    /// `deferred` counter (avoids a global atomic on every deferred call).
    pub(crate) jit_deferred_reported: Cell<bool>,
    /// Number of loop sites (backward relative jumps and fused loop heads),
    /// cached at lowering for the admission cost estimate.
    pub(crate) loop_sites: u32,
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

    /// Record one guard deopt: bump the retry generation and clear the fast
    /// pointer so the next consult rebuilds the entry guard-free.
    pub fn note_deopt(&self) {
        self.deopt_retries
            .set(self.deopt_retries.get().saturating_add(1));
        self.jit_info.set(0);
    }

    /// The core body's executed-work counter (M4-C admission).
    #[must_use]
    pub fn jit_work(&self) -> u32 {
        self.jit_work.get()
    }

    /// The core body's compilation-consult count.
    #[must_use]
    pub fn jit_calls(&self) -> u32 {
        self.jit_calls.get()
    }

    /// The core body's compiled-entry use count (eviction ordering).
    #[must_use]
    pub fn jit_used(&self) -> u32 {
        self.jit_used.get()
    }

    /// The number of backward jumps / loop heads in the core stream.
    #[must_use]
    pub fn loop_sites(&self) -> u32 {
        self.loop_sites
    }

    /// The compile-cost estimate input shared by admission and the cache's
    /// compile-time feedback. Calibrated against measured compile time: a core
    /// Compile-cost units for the admission estimate: one per core
    /// instruction, two per side-table entry (small constants/pool entries that
    /// add little lowering work, unlike the one-per-op weight used for a
    /// body's instructions) and four per loop site. Calibrated against
    /// measured compile times so the estimate tracks the lift/lower work
    /// rather than over-predicting small bodies with many side entries.
    #[must_use]
    pub fn compile_cost_units(&self) -> u64 {
        (self.code.len() as u64)
            .saturating_add((self.side.entry_count() as u64).saturating_mul(2))
            .saturating_add(u64::from(self.loop_sites).saturating_mul(4))
    }

    /// Add executed work units to the admission counter. Called from the core
    /// interpreter and the shared register runner only while the body is
    /// uncompiled.
    pub(crate) fn note_jit_work(&self, units: u32) {
        let work = self.jit_work.get();
        self.jit_work.set(work.saturating_add(units));
    }

    /// Count one core-JIT consultation while uncompiled.
    pub(crate) fn note_jit_consult(&self) {
        let calls = self.jit_calls.get();
        if calls < u32::MAX {
            self.jit_calls.set(calls + 1);
        }
    }

    /// Count one entry into compiled core code (eviction ordering).
    pub(crate) fn note_jit_use(&self) {
        let used = self.jit_used.get();
        if used < u32::MAX {
            self.jit_used.set(used + 1);
        }
    }

    /// Read the fast-pointer mark (`0` unconsulted, `1` refused, `>1` entry
    /// pointer) without exposing the field across crates.
    #[doc(hidden)]
    #[must_use]
    pub fn jit_info_mark(&self) -> usize {
        self.jit_info.get()
    }

    /// Clear the fast pointer when the cache retires or evicts the compiled
    /// entry it names.
    pub fn clear_jit_info(&self) {
        self.jit_info.set(0);
    }

    /// Clear compiled-entry state after an eviction: the body must re-consult
    /// and re-earn its compile like a Step body evicted from its cache.
    pub fn reset_after_eviction(&self) {
        self.clear_jit_info();
        self.jit_calls.set(0);
        self.jit_work.set(0);
        self.jit_budget_retry.set(0);
        self.jit_retry_work.set(0);
        self.jit_threshold_gen.set(u64::MAX);
        self.jit_deferred_reported.set(false);
        let evictions = self.jit_evictions.get();
        if evictions < u32::MAX {
            self.jit_evictions.set(evictions + 1);
        }
    }

    /// Halve the use counter on a cache turnover (see the Step eviction
    /// policy).
    pub fn halve_jit_used(&self) {
        self.jit_used.set(self.jit_used.get() / 2);
    }

    /// The work count at which a budget-declined body retries admission.
    pub(crate) fn jit_budget_retry(&self) -> u32 {
        self.jit_budget_retry.get()
    }

    /// Set the next work count for a budget-deferred retry (`0` clears it).
    pub(crate) fn set_jit_budget_retry(&self, work: u32) {
        self.jit_budget_retry.set(work);
    }

    /// The work count below which admission is skipped without consulting.
    pub(crate) fn jit_retry_work(&self) -> u32 {
        self.jit_retry_work.get()
    }

    /// Set the work count at which admission should next be consulted.
    pub(crate) fn set_jit_retry_work(&self, work: u32) {
        self.jit_retry_work.set(work);
    }

    /// The cached admission threshold for compile generation `generation`.
    pub(crate) fn cached_jit_threshold(&self, generation: u64) -> Option<u64> {
        (self.jit_threshold_gen.get() == generation).then(|| self.jit_threshold.get())
    }

    /// Cache a computed admission threshold for `generation`.
    pub(crate) fn set_cached_jit_threshold(&self, generation: u64, threshold: u64) {
        self.jit_threshold.set(threshold);
        self.jit_threshold_gen.set(generation);
    }

    /// Report a deferral episode once per body/eviction. Returns `true` the
    /// first time; subsequent calls return `false`.
    pub(crate) fn note_jit_deferred(&self) -> bool {
        !self.jit_deferred_reported.replace(true)
    }

    /// Re-admit a body after a cache eviction cleared its work: allow a test or
    /// the cache to preserve the deopt generation while resetting the rest.
    #[doc(hidden)]
    pub fn set_jit_work_for_tests(&self, units: u32) {
        self.jit_work.set(units);
    }

    /// Set the fast pointer for cache tests (production sets it through the
    /// runtime's admission path).
    #[doc(hidden)]
    pub fn set_jit_info_for_tests(&self, mark: usize) {
        self.jit_info.set(mark);
    }

    /// Force a deopt for cache tests without a compiled call.
    #[doc(hidden)]
    pub fn note_deopt_for_tests(&self) {
        self.note_deopt();
    }

    /// Bump the compiled-entry use counter for cache tests.
    #[doc(hidden)]
    pub fn note_jit_use_for_tests(&self) {
        self.note_jit_use();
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
    /// Total number of side-table entries, used by the compile-cost estimate.
    #[must_use]
    pub fn entry_count(&self) -> usize {
        self.regexps.len()
            + self.templates.len()
            + self.template_literals.len()
            + self.closures.len()
            + self.declarations.len()
            + self.patterns.len()
            + self.for_bindings.len()
            + self.name_lists.len()
            + self.name_slices.len()
            + self.excluded_keys.len()
            + self.property_keys.len()
            + self.global_pairs.len()
            + self.member_guards.len()
            + self.global_guards.len()
            + self.reg_bodies.len()
            + self.arg_slot_lists.len()
            + self.compound_rhs.len()
            + self.rel_limits.len()
            + self.loop_heads.len()
            + self.loop_vars.len()
            + self.yield_star_sites.len()
            + self.for_of_cursors.len()
            + self.for_of_bind_cursors.len()
    }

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

/// Count the loop sites of a lowered core body for the admission cost
/// estimate: every relative jump whose target is at or before the jump itself,
/// plus each fused loop head.
pub(crate) fn count_loop_sites(code: &[Inst], side: &SideTables) -> u32 {
    let mut sites = side.loop_heads.len() as u32;
    for (at, inst) in code.iter().enumerate() {
        let backward = match inst.op() {
            Op::Jump
            | Op::JumpIfTrue
            | Op::JumpIfFalse
            | Op::JumpIfTrueKeep
            | Op::JumpIfFalseKeep
            | Op::JumpIfNullish
            | Op::JumpIfNotNullish
            | Op::JumpIfCompare
            | Op::JumpIfCompareImm
            | Op::JumpIfChainShort => inst.jump_target(at) <= at,
            _ => false,
        };
        if backward {
            sites = sites.saturating_add(1);
        }
    }
    sites
}

/// Executed-work accounting for one run of the core interpreter or the shared
/// register runner. Created only while the core-JIT is active and the body is
/// still uncompiled; dropping the guard flushes the accumulated units into the
/// `CoreBody` counter the admission gate reads.
pub(crate) struct CoreWorkGuard<'a> {
    core: &'a CoreBody,
    step: u32,
    units: u32,
}

impl<'a> CoreWorkGuard<'a> {
    pub(crate) fn new(core: &'a CoreBody, len: usize) -> Self {
        let step = len.min(u32::MAX as usize) as u32;
        Self {
            core,
            step,
            units: step,
        }
    }

    /// Add one body-length work unit for a loop back edge.
    #[inline(always)]
    pub(crate) fn note_back_edge(&mut self) {
        self.units = self.units.saturating_add(self.step);
    }

    /// Add a body-length work unit when `target` jumps backwards from the
    /// already-advanced program counter `next_ip`.
    #[inline(always)]
    pub(crate) fn note_jump(&mut self, target: usize, next_ip: usize) {
        if target < next_ip {
            self.note_back_edge();
        }
    }
}

impl Drop for CoreWorkGuard<'_> {
    fn drop(&mut self) {
        if self.units > 0 {
            self.core.note_jit_work(self.units);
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
pub(crate) fn core_body_ref(body: &CompiledBody) -> &Rc<CoreBody> {
    body.core_body
        .get_or_init(|| Rc::new(super::lower::lower_body(body)))
}

pub(crate) fn core_body_for(body: &CompiledBody) -> Rc<CoreBody> {
    core_body_ref(body).clone()
}

/// Trace a body's cached core body. A no-op unless the seam is on and the body
/// has actually been lowered, so the `Step`-path trace is unchanged.
pub(crate) fn trace_core_body(body: &CompiledBody, visit: &mut dyn FnMut(GcAny)) {
    if !core_selected() {
        return;
    }
    if let Some(cached) = body.core_body.get_ref() {
        CoreBody::trace(cached, visit);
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
        has_direct_eval: false,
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
