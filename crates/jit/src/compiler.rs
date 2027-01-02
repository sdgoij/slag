//! `Step` → CLIF lowering: the `CompiledBody` bytecode to Cranelift IR, then
//! to executable machine code.
//!
//! The scaffold's supported subset and ABI are documented on the crate root.
//! The lowering mirrors the interpreter's semantics op for op — the two
//! number fast paths (the inline tag checks are `bits & TAG_MASK !=
//! TAG_PREFIX`, two instructions on the NaN-boxed `Value`) and the slow paths
//! through the [`JitHelpers`] table. Anything unsupported bails (`None` from
//! [`JitEngine::compile`]) and the body runs on the interpreter.
//!
//! Structural notes for future work:
//! - Blocks carry no parameters; the stack pointer, loop counter, frame, and
//!   vm pointer are Cranelift variables (the SSA builder inserts the phis at
//!   seal time — blocks are sealed eagerly except back-edge targets, which
//!   `seal_all_blocks` closes at the end).
//! - Branches use `brif` (both targets explicit), so a fast/slow merge is two
//!   blocks joined by a variable both paths define — no forwarder blocks.
//! - The fused canonical loop (`FastLoopHead`/`RunRegBody`/`PushAcc`/...) is
//!   lowered to real branches with the counter in an f64 register, mirroring
//!   `fast_loop_inc`/`fast_loop_test` exactly (a `FastLoopVar::Counter` head
//!   is number-only by the acc-path gate; a `Slot` head keeps the
//!   number-check + slow-path fallback).

use std::collections::HashSet;
use std::sync::Arc;

use cranelift_codegen::Context;
use cranelift_codegen::ir::condcodes::{FloatCC, IntCC};
use cranelift_codegen::ir::immediates::Offset32;
use cranelift_codegen::ir::{
    AbiParam, Block, Function, InstBuilder, MemFlagsData, SigRef, Signature, TrapCode, Type,
    UserFuncName, Value as ClifValue, types,
};
use cranelift_codegen::isa::{CallConv, TargetFrontendConfig, TargetIsa};
use cranelift_codegen::settings::{self, Configurable};
use cranelift_control::ControlPlane;
use cranelift_frontend::{FunctionBuilder, FunctionBuilderContext, Variable};
use crux::Value;
use runtime::ir::{
    ApplyKind, COMPUTED_READ_CELLS, COMPUTED_READ_INDEX_MUL, COMPUTED_READ_INDEX_SHIFT,
    CompiledBody, CompoundRhs, ComputedReadCell, FastLoopVar, GLOBAL_CELLS, IntRhs, Intrinsic,
    LeafOp, MemberChainCell, MemberMapCell, MemberValueCell, NumRhs, RegOperand, RelLimit,
    ScopeInfo, Step, TryFrame, is_compound_assign,
};
use runtime::jit::{
    AGENT_REALM_COUNT_OFFSET, BUILDER_BUF_OFFSET, BUILDER_CAP_OFFSET, BUILDER_ENABLED_OFFSET,
    BUILDER_LEN_OFFSET, BUILDER_OWNER_OFFSET, BUILDER_RHS_BITS_OFFSET, BUILDER_RHS_OK_OFFSET,
    BUILDER_RHS_UNIT_OFFSET, CertifiedInlineInfo, DISPATCH_DEOPT, ENV_DECL_RUN_LEN_OFFSET,
    ENV_DECL_SLOTS_OFFSET, ENV_DECLARATIVE_TAG, ENV_TAG_OFFSET, GlobalValueCell, HELPER_COUNT,
    JIT_DEOPT_PROBE, JIT_GC_PROBE_INTERVAL, JIT_HELPER_COUNTS, JitCallContext,
    LEAF_CALL_RECORD_SHIFT, LeafCallRecord, LeafInlineInfo, TYPED_ARRAY_LENGTH_SENTINEL,
    VM_ARRAY_INDEX_STACK_LEN_OFFSET, VM_ASYNC_FOR_OF_STACK_LEN_OFFSET, VM_BODY_CONTEXT_OFFSET,
    VM_BUILDER_OFFSET, VM_COMPLETION_IS_EMPTY_OFFSET, VM_COMPLETION_OFFSET, VM_CTX_RUN_OFFSET,
    VM_DESTRUCTURE_STACK_LEN_OFFSET, VM_ENV_STACK_LEN_OFFSET, VM_FOR_IN_STACK_LEN_OFFSET,
    VM_FOR_OF_BOUNDARIES_LEN_OFFSET, VM_FOR_OF_STACK_LEN_OFFSET, VM_IP_OFFSET, VM_LEX_RUN_OFFSET,
    VM_LEXICAL_ENV_OFFSET, VM_PENDING_LEN_OFFSET, VM_STACK_LEN_OFFSET, VM_STRICT_OFFSET,
    VM_SWITCH_DISC_OFFSET, VM_SWITCH_DISC_SET_OFFSET, VM_TRY_STACK_CAP_OFFSET,
    VM_TRY_STACK_LEN_OFFSET, VM_TRY_STACK_PTR_OFFSET,
};
use syntax::ast::{AssignOp, BinaryOp, UnaryOp, UpdateOp};
use target_lexicon::PointerWidth;

use crate::helpers::{Helper, JitHelpers};
use crate::{Compiled, ExecutableCode, JitEntry};

/// A `TryFrame`'s size and field offsets: the compiled `EnterTry` writes one
/// through the try stack's cursor (see `emit_enter_try`), and the compiled
/// `Exit` reads its handler to tell this handler's frame from an outer one.
const TRY_FRAME_SIZE: usize = std::mem::size_of::<TryFrame>();
const TRY_FRAME_HANDLER_OFFSET: usize = std::mem::offset_of!(TryFrame, handler);
const TRY_FRAME_SAVED_ENV_OFFSET: usize = std::mem::offset_of!(TryFrame, saved_env);
const TRY_FRAME_ENV_DEPTH_OFFSET: usize = std::mem::offset_of!(TryFrame, env_depth);
const TRY_FRAME_SAVED_STRICT_OFFSET: usize = std::mem::offset_of!(TryFrame, saved_strict);

/// Build one native ISA for `opt_level`. The Cranelift verifier re-checks IR
/// this crate generates, so release builds skip it (it was ~6% of codegen);
/// debug builds and tests keep it on, and `SLAG_JIT_VERIFY=1` forces it.
fn build_isa(opt_level: &str) -> Result<Arc<dyn TargetIsa>, String> {
    let mut flag_builder = settings::builder();
    flag_builder
        .set("opt_level", opt_level)
        .map_err(|e| e.to_string())?;
    if !cfg!(debug_assertions) && std::env::var_os("SLAG_JIT_VERIFY").is_none() {
        flag_builder
            .set("enable_verifier", "false")
            .map_err(|e| e.to_string())?;
    }
    let flags = settings::Flags::new(flag_builder);
    cranelift_native::builder()?
        .finish(flags)
        .map_err(|e| e.to_string())
}

/// The native-code generation engine: a native `TargetIsa` plus reusable
/// compilation contexts. The verifier is skipped in release builds (see
/// [`build_isa`]); code quality is `opt_level=speed` for both tiers — a
/// fast-compile ISA was measured and is not a net win (it saved ~3% on
/// `typescript` and cost ~5% on `zlib`'s small hot bodies).
pub struct JitEngine {
    isa: Arc<dyn TargetIsa>,
    /// Whether the optimizing-tier IR lowering (`.notes/archive/perf/optimizing-tier-impl.md`)
    /// is enabled (`SLAG_OPT`, on by default — `SLAG_OPT=0` disables it, and any
    /// other value, or an unset variable, leaves it on); a body the lift refuses
    /// falls through to the per-step path either way.
    opt: bool,
    /// Whether the by-shape tier gate (`prefer_register_tier`) is consulted. On
    /// in production; the opt-tier equivalence tests clear it so every body they
    /// compile exercises the optimizing tier rather than the register tier.
    tier_gate: bool,
}

impl JitEngine {
    /// Build the native ISAs (host triple). The optimizing tier is enabled by
    /// `SLAG_OPT`.
    pub fn new() -> Result<Self, String> {
        // The optimizing tier is on by default; `SLAG_OPT=0` disables it (a body
        // the lift refuses keeps the per-step path either way).
        Self::with_opt(std::env::var("SLAG_OPT").map(|v| v != "0").unwrap_or(true))
    }

    /// Build an engine with the optimizing-tier lowering explicitly on or off.
    pub fn with_opt(opt: bool) -> Result<Self, String> {
        Ok(Self {
            isa: build_isa("speed")?,
            opt,
            tier_gate: tier_gate_enabled(),
        })
    }

    /// The shared target ISA, for a worker thread running Cranelift's pipeline
    /// on a [`LoweredBody`] (`JitCache`'s background compiler).
    pub(crate) fn isa(&self) -> Arc<dyn TargetIsa> {
        self.isa.clone()
    }

    /// Whether this body compiles in the register (per-step) tier by shape.
    /// `false` when the gate is disabled, so the opt-tier tests always lower
    /// through the optimizing tier.
    pub(crate) fn prefers_register_tier(&self, body: &CompiledBody) -> bool {
        self.tier_gate && prefer_register_tier(body)
    }

    /// Clear the by-shape tier gate so the opt-tier equivalence tests exercise
    /// the optimizing tier for every body.
    #[cfg(test)]
    pub(crate) fn without_tier_gate(mut self) -> Self {
        self.tier_gate = false;
        self
    }

    /// Whether the trial inliner could splice `id`'s callee — the same test the
    /// resolver applies, minus the compile. Used to decide whether a warm call
    /// site is worth a whole-body recompile: a body whose *warm* site the splice
    /// refuses would pay a second compile for nothing.
    pub(crate) fn would_splice(&self, id: u64) -> bool {
        if !self.opt || !runtime::feedback::inliner_wanted() {
            return false;
        }
        let Some(callee) = runtime::jit::resolve_callee(id) else {
            return false;
        };
        if !crate::opt::pass::inline::inline_leaf() && !body_has_call(&callee.body) {
            return false;
        }
        let Ok(mut ir) = crate::opt::lift::lift(&callee.body) else {
            return false;
        };
        crate::opt::pass::mem2reg::run_for_callee(&mut ir, callee.arity, callee.this_slot);
        crate::opt::pass::optimize(&mut ir);
        if crate::opt::verify::verify(&ir).is_err() {
            return false;
        }
        let view = crate::opt::pass::inline::Callee {
            ir: std::rc::Rc::new(ir),
            arity: callee.arity,
            this_slot: callee.this_slot,
            globals_unshadowed: callee.globals_unshadowed,
            sites: std::rc::Rc::new(Vec::new()),
            steps: callee.body.steps.len(),
        };
        crate::opt::pass::inline::spliceable(&view).is_ok()
    }

    /// Lower a hand-built IR function directly, bypassing the lift — the seam
    /// for tests that exercise an op no producer emits yet.
    #[cfg(test)]
    pub(crate) fn compile_ir(
        &self,
        ir: &crate::opt::ir::Function,
        helpers: &JitHelpers,
        max_stack: usize,
    ) -> Option<Compiled> {
        crate::opt_lower::compile(&*self.isa, ir, helpers, max_stack)
    }

    /// Compile `body` to executable machine code, or `None` when the body
    /// contains a step outside the supported subset or needs a slow-path
    /// helper that is missing from `helpers`.
    pub fn compile(&self, body: &CompiledBody, helpers: &JitHelpers) -> Option<Compiled> {
        self.compile_counted(body, helpers).0
    }

    /// Like [`JitEngine::compile`], but also reports whether the optimizing
    /// tier produced the code (rather than the per-step path). `JitCache`
    /// turns the flag into a per-cache count, which the opt-tier tests assert
    /// on instead of the process-global `OPT_COMPILED` counter — cross-test
    /// parallelism bumps the latter, so a global-delta assertion can pass even
    /// when the body under test never lifted.
    pub(crate) fn compile_counted(
        &self,
        body: &CompiledBody,
        helpers: &JitHelpers,
    ) -> (Option<Compiled>, bool) {
        match self.compile_attempt(body, helpers, false) {
            Attempt::Compiled(compiled, used_opt) => (compiled, used_opt),
            Attempt::Lowered(_) => unreachable!("defer requested only by the cache"),
        }
    }

    /// Compile `body`, or — when `allow_defer` is set and the body takes the
    /// per-step tier — stop after lowering it to CLIF so the caller can run
    /// Cranelift's pipeline on a worker thread (`JitCache`). The optimizing
    /// tier and the diagnostics that dump a CLIF function are always compiled
    /// here.
    pub(crate) fn compile_attempt(
        &self,
        body: &CompiledBody,
        helpers: &JitHelpers,
        allow_defer: bool,
    ) -> Attempt {
        CURRENT_BODY_SITE.store(body.body_site, std::sync::atomic::Ordering::Relaxed);
        // The optimizing tier (I1): a body the lift accepts is lowered from the
        // SSA IR instead of the per-step pass. Gated by `SLAG_OPT`; a body the
        // lift refuses, or that the IR lowerer then declines, falls through to
        // the per-step path unchanged. A body whose shape is not a nested
        // numeric stencil skips the opt tier by shape (`prefer_register_tier`).
        if self.opt && !self.prefers_register_tier(body) {
            let lift_started = std::time::Instant::now();
            match crate::opt::lift::lift(body) {
                Ok(mut ir) => {
                    let lift_ms = lift_started.elapsed().as_secs_f64() * 1e3;
                    let sites_started = std::time::Instant::now();
                    // The pass pipeline (fold + DCE) runs before lowering. A
                    // pass is allowed to change the IR but not to break it, so
                    // re-verify and bail to the per-step path on a violation (a
                    // pass bug is a refusal, never a wrong program).
                    let sites = crate::opt::pass::inline::sites_from_feedback(body);
                    let sites_ms = sites_started.elapsed().as_secs_f64() * 1e3;
                    // I5c-2c-ii: the trial-inline splice. The site map comes from
                    // the interpreter's call-site probe (`feedback`), which records
                    // while this splice is enabled. On by default (`SLAG_INLINE=0`
                    // disables it); sound, and the default path for the warm-site
                    // splice measurements. The resolver lifts the callee's body
                    // through the agent window a compile runs inside, caching per
                    // id for the compile.
                    let inline_enabled = runtime::feedback::inliner_wanted();
                    // `SLAG_INLINE_SITE` restricts the splice to the listed body
                    // sites, so a single caller's contribution can be A/B'd on the
                    // same binary. Diagnostic only; unset splices every site.
                    let inline_sites: Option<Vec<u64>> = std::env::var("SLAG_INLINE_SITE")
                        .ok()
                        .map(|v| v.split(',').filter_map(|s| s.trim().parse().ok()).collect());
                    let mut lifted: std::collections::HashMap<
                        u64,
                        Option<crate::opt::pass::inline::Callee>,
                    > = std::collections::HashMap::new();
                    // The resolver lifts and walks a callee before the splice's
                    // own step budget applies, so bound the lifting here: a
                    // caller with hundreds of large callees otherwise spends
                    // seconds in `pass::run` (zlib site 138 measured 7.5 s).
                    let mut lift_budget = crate::opt::pass::inline::inline_lift_steps();
                    let lifted_steps = std::cell::Cell::new(0usize);
                    let mut resolve = |id: u64| -> Option<crate::opt::pass::inline::Callee> {
                        if !inline_enabled {
                            return None;
                        }
                        if let Some(wanted) = inline_sites.as_ref()
                            && !wanted.contains(
                                &CURRENT_BODY_SITE.load(std::sync::atomic::Ordering::Relaxed),
                            )
                        {
                            return None;
                        }
                        if let Some(hit) = lifted.get(&id) {
                            return hit.clone();
                        }
                        let resolved = runtime::jit::resolve_callee(id).and_then(|callee| {
                            // A call-free callee is the shape the leaf lane
                            // inlines: its own fused sequence is tighter than the
                            // optimizing tier's expansion of the same steps, so
                            // splicing it competes with a better path (richards'
                            // `run` loop measured 38% slower with one such site
                            // spliced). A callee that itself calls is a body the
                            // leaf lane cannot inline, so the splice is the only
                            // way its call disappears. `SLAG_INLINE_LEAF=1`
                            // re-enables the call-free splice for measurement.
                            if !crate::opt::pass::inline::inline_leaf()
                                && !body_has_call(&callee.body)
                            {
                                crate::opt::pass::inline::note_resolver_refusal("no-call");
                                return None;
                            }
                            let steps = callee.body.steps.len();
                            if lift_budget > 0 {
                                if steps > lift_budget {
                                    crate::opt::pass::inline::note_resolver_refusal("lift-budget");
                                    return None;
                                }
                                lift_budget -= steps;
                            }
                            lifted_steps.set(lifted_steps.get().saturating_add(steps));
                            let mut ir = crate::opt::lift::lift(&callee.body).ok()?;
                            // I5c-2c-iii-b: a callee's `var` slots have no home
                            // in the caller's frame, so promote them to SSA
                            // before the splice (a slot that cannot promote
                            // keeps its frame access and the splice refuses).
                            // The caller fills the parameter and receiver slots
                            // from the call's operands, so a slot past them that
                            // is read before its first store is seeded with the
                            // `undefined` its frame word would have held.
                            crate::opt::pass::mem2reg::run_for_callee(
                                &mut ir,
                                callee.arity,
                                callee.this_slot,
                            );
                            // Optimize the callee like the caller's body, so a
                            // prunable guard does not spuriously refuse it.
                            crate::opt::pass::optimize(&mut ir);
                            if crate::opt::verify::verify(&ir).is_err() {
                                return None;
                            }
                            Some(crate::opt::pass::inline::Callee {
                                ir: std::rc::Rc::new(ir),
                                arity: callee.arity,
                                this_slot: callee.this_slot,
                                globals_unshadowed: callee.globals_unshadowed,
                                steps: callee.body.steps.len(),
                                // I5c-2c-iv: the callee's own sites, so the
                                // splice recurses into its calls.
                                sites: std::rc::Rc::new(
                                    crate::opt::pass::inline::sites_from_feedback(&callee.body),
                                ),
                            })
                        });
                        lifted.insert(id, resolved.clone());
                        resolved
                    };
                    crate::opt::pass::run(&mut ir, Some(body), &sites, &mut resolve);
                    let pass_ms = sites_started.elapsed().as_secs_f64() * 1e3 - sites_ms;
                    if std::env::var("JIT_DUMP_IR").is_ok() && site_wanted() {
                        eprintln!(
                            "--- site {} IR ---\n{}",
                            CURRENT_BODY_SITE.load(std::sync::atomic::Ordering::Relaxed),
                            crate::opt::print::dump(&ir)
                        );
                        eprintln!("--- census ---\n{}", crate::opt::census::report(&ir));
                    }
                    // A body that lifted but that the IR lowerer declines falls
                    // through to the per-step tier. That is a distinct outcome
                    // from a lift refusal, and it used to be silent — which is
                    // how a body can be absent from the IR dump, absent from the
                    // bail census, and still cost the optimizing tier (a helper
                    // arity slip, or a shape `opt_lower` has no arm for).
                    let verify_started = std::time::Instant::now();
                    let verified = crate::opt::verify::verify(&ir).is_ok();
                    let verify_ms = verify_started.elapsed().as_secs_f64() * 1e3;
                    if breakdown_enabled() {
                        eprintln!(
                            "jit-breakdown stage=front site={} lift_ms={:.3} sites_ms={:.3} pass_ms={:.3} verify_ms={:.3} lifted={}",
                            CURRENT_BODY_SITE.load(std::sync::atomic::Ordering::Relaxed),
                            lift_ms,
                            sites_ms,
                            pass_ms,
                            verify_ms,
                            lifted_steps.get()
                        );
                    }
                    if verified {
                        match crate::opt_lower::compile(&*self.isa, &ir, helpers, body.max_stack) {
                            Some(compiled) => return Attempt::Compiled(Some(compiled), true),
                            None => {
                                if dump_wanted() {
                                    eprintln!("opt lower declined ({} steps)", body.steps.len());
                                }
                            }
                        }
                    } else if dump_wanted() {
                        eprintln!("opt verify failed ({} steps)", body.steps.len());
                    }
                }
                Err(reason) => {
                    let lift_ms = lift_started.elapsed().as_secs_f64() * 1e3;
                    if breakdown_enabled() {
                        eprintln!(
                            "jit-breakdown stage=front site={} lift_ms={:.3} refused",
                            CURRENT_BODY_SITE.load(std::sync::atomic::Ordering::Relaxed),
                            lift_ms
                        );
                    }
                    if dump_wanted() {
                        eprintln!("opt bail: {reason:?} ({} steps)", body.steps.len());
                    }
                    if std::env::var("JIT_DUMP_STEPS").is_ok() {
                        eprintln!(
                            "opt-blockers: {}",
                            crate::opt::lift::blocking_step_names(body).join(",")
                        );
                        eprintln!("opt-shapes: {}", crate::opt::lift::shape_census(body));
                    }
                }
            }
        }
        let conv = platform_call_conv(&*self.isa);
        let mut func =
            Function::with_name_signature(UserFuncName::testcase("jit_body"), jit_sig(conv));
        let mut fctx = FunctionBuilderContext::new();
        let result = lower(body, helpers, &mut func, &mut fctx, &*self.isa, conv);
        if let Err(reason) = &result {
            // `Unsupported`'s payload is the bailing step's name; the caller
            // only sees `None` (the body falls back to the interpreter), so the
            // reason only surfaces under the debug switch.
            if dump_wanted() {
                eprintln!("jit bail: {reason:?} ({} steps)", body.steps.len());
            }
            return Attempt::Compiled(None, false);
        }
        // A conservative over-approximation: the Stage O diagnostic can make
        // any body deopt when it names a step, and a deopt-bearing body must
        // not be inlined by a compiled caller.
        let deopts = JIT_DEOPT_PROBE.load(std::sync::atomic::Ordering::Relaxed) >= 0;
        if allow_defer && !dump_wanted() {
            return Attempt::Lowered(Box::new(LoweredBody {
                func,
                stack_usage: body.max_stack,
                deopts,
            }));
        }
        Attempt::Compiled(assemble(&*self.isa, func, body.max_stack, deopts), false)
    }
}

/// What [`JitEngine::compile_attempt`] produced: finished code, or a per-step
/// body lowered to CLIF whose Cranelift pipeline has not run yet.
pub(crate) enum Attempt {
    Compiled(Option<Compiled>, bool),
    Lowered(Box<LoweredBody>),
}

/// A per-step body lowered to CLIF, ready for Cranelift's pipeline off the main
/// thread ([`compile_lowered`]). Contains no GC handles and no borrows of the
/// body: the CLIF is built on the main thread and the worker only sees integer
/// constants, helper addresses and the shared `TargetIsa`.
pub(crate) struct LoweredBody {
    pub(crate) func: Function,
    pub(crate) stack_usage: usize,
    pub(crate) deopts: bool,
}

/// The machine code Cranelift produced for a [`LoweredBody`], plus the metadata
/// needed to materialize a [`Compiled`] on the thread that owns the cache.
pub(crate) struct RawCompiled {
    pub(crate) code: Vec<u8>,
    pub(crate) stack_usage: usize,
    pub(crate) deopts: bool,
    pub(crate) maps: Vec<crate::StackMap>,
    /// Cranelift's own pipeline time (the `clif_ms` of the breakdown line).
    pub(crate) clif_ms: f64,
}

/// Sentinel pointer a lookup returns while a body's background compile is in
/// flight: the runtime runs the interpreter and reconsults on a later call.
/// Mirrors `runtime::jit::JIT_LOOKUP_DEFERRED`.
pub(crate) fn deferred_info() -> *const crate::JitCompiledInfo {
    std::ptr::without_provenance(runtime::jit::JIT_LOOKUP_DEFERRED)
}

/// Whether a body's shape favours the per-step register tier over the
/// optimizing tier.
///
/// The optimizing tier expands each operand tag guard, member guard and call
/// lane into its own block, which the register body's fused `RunRegBody` beats
/// on ordinary bodies (richards, splay, raytrace, crypto). It pays on a
/// **nested numeric-stencil loop** (navier-stokes' grid loops), where LICM
/// hoists invariant bounds and the numeric typer unboxes the accumulator. The
/// gate routes a body to the optimizing tier only when its steps pass
/// [`opt_recommended_with_cap`]: real loop nesting (`max_depth >= 2`) around an
/// innermost loop dense in arithmetic/element/local ops and free of calls,
/// constructs, closures and literal allocations, within the
/// `SLAG_OPT_MAX_STEPS` compile budget.
///
/// `SLAG_TIER_GATE=0` disables the gate (lift everything);
/// `SLAG_TIER_GATE_LOOPS=0` restores the pre-redesign narrow rule (only a
/// loop-free call+member body), both for same-binary A/B measurement.
/// `SLAG_OPT=0` disables the optimizing tier in `compile_counted`.
/// `body.force_opt` forces the optimizing tier for a spliceable warm call-site
/// rebuild (see `respec_worth`); the shape gate only controls automatic
/// first-tier admission.
pub(crate) fn prefer_register_tier(body: &CompiledBody) -> bool {
    if body.force_opt.get() || !tier_gate_enabled() {
        return false;
    }
    if !tier_gate_loops() {
        // The pre-redesign gate: only a loop-free call+member body.
        return !body.has_loop && body_has_call(body) && body_has_member_op(body);
    }
    !opt_tier_recommended(&body.steps)
}

/// The pure static opt-benefit predicate on a body's steps: a nested
/// numeric-stencil loop shape. Independent of the size cap and env seams so
/// the gate and its tests share one definition.
pub(crate) fn opt_beneficial_steps(steps: &[Step]) -> bool {
    runtime::ir::body_opt_beneficial(steps)
}

/// The pure opt-benefit + cost decision for an explicit step cap (`0` disables
/// the cap): nested numeric-stencil benefit and a step count inside the compile
/// budget. Used by the automatic tier gate (`prefer_register_tier`); respec
/// promotion decides independently on a spliceable warm site.
pub(crate) fn opt_recommended_with_cap(steps: &[Step], cap: usize) -> bool {
    if cap > 0 && steps.len() > cap {
        return false;
    }
    opt_beneficial_steps(steps)
}

/// [`opt_recommended_with_cap`] using the `SLAG_OPT_MAX_STEPS` seam.
pub(crate) fn opt_tier_recommended(steps: &[Step]) -> bool {
    opt_recommended_with_cap(steps, opt_max_steps())
}

/// Whether the register-tier gate uses the shape predicate rather than the
/// pre-redesign narrow rule (only a loop-free call+member body). On by default;
/// `SLAG_TIER_GATE_LOOPS=0` restores the narrow rule as a same-binary A/B seam.
fn tier_gate_loops() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("SLAG_TIER_GATE_LOOPS").map_or(true, |v| v != "0"))
}

/// The body size above which the optimizing tier is skipped even for a nested
/// loop. The only opt-tier winner measured on the Octane rows (navier-stokes)
/// peaks at 315 steps, so 320 keeps it while sending the larger bodies of the
/// register-tier rows to the per-step path. `SLAG_OPT_MAX_STEPS` overrides it;
/// 0 disables the cap.
const OPT_MAX_STEPS: usize = 320;

fn opt_max_steps() -> usize {
    static VALUE: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *VALUE.get_or_init(|| {
        std::env::var("SLAG_OPT_MAX_STEPS")
            .ok()
            .and_then(|v| v.trim().parse().ok())
            .unwrap_or(OPT_MAX_STEPS)
    })
}

/// Whether the body contains any call or construct step. `CallApply` is
/// included: it lowers differently again, but it is still a call site.
fn body_has_call(body: &CompiledBody) -> bool {
    runtime::ir::body_has_call_step(&body.steps)
}

/// Whether the body reads or writes a member (including super/private). The
/// pre-redesign gate used this to select the register tier for a loop-free call
/// body; kept for the `SLAG_TIER_GATE_LOOPS=0` A/B seam.
fn body_has_member_op(body: &CompiledBody) -> bool {
    body.steps.iter().any(|step| {
        matches!(
            step,
            Step::GetMemberName { .. }
                | Step::GetMemberComputed
                | Step::GetMemberComputedKeep
                | Step::GetSuperName { .. }
                | Step::GetSuperComputed
                | Step::GetSuperComputedKeep
                | Step::GetPrivate { .. }
                | Step::AssignMemberName { .. }
                | Step::AssignMemberComputed { .. }
                | Step::UpdateMemberName { .. }
                | Step::UpdateMemberComputed { .. }
                | Step::UpdateSuperName { .. }
                | Step::UpdateSuperComputed { .. }
                | Step::UpdatePrivate { .. }
                | Step::DeleteMemberName { .. }
                | Step::DeleteMemberComputed
                | Step::DeleteSuper
                | Step::PrivateIn { .. }
        )
    })
}

/// Cached `SLAG_TIER_GATE` seam; the gate is on by default. One env read per
/// process, not per compile.
fn tier_gate_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        std::env::var("SLAG_TIER_GATE")
            .map(|value| value != "0")
            .unwrap_or(true)
    })
}

/// Whether the compiled certified-call site should name its call step to the
/// helper (`JitCallContext::spec_step`), which is what lets a body compiled at
/// its first consult still earn a site map. Zero cost when the inliner is off.
///
/// `SLAG_INLINE_RECORD=0` keeps the splice but skips the recording, the
/// same-binary seam for pricing the per-call store and the `offer_spec_call`
/// consult against the splice itself.
fn respec_wanted() -> bool {
    runtime::feedback::inliner_wanted() && inline_record_enabled()
}

fn inline_record_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("SLAG_INLINE_RECORD").map_or(true, |v| v != "0"))
}

/// The body currently being compiled (from `CompiledBody::body_site`), set by
/// `compile_counted` so the CLIF dump (`assemble`) can label each dump and
/// filter to one body via `JIT_DUMP_SITE`. Compilation is one body at a time per
/// cache, so a single slot is enough for the debug path.
pub(crate) static CURRENT_BODY_SITE: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

/// `SLAG_JIT_COMPILE_BREAKDOWN`: one timing line per codegen, split into the
/// lowering and Cranelift's pipeline. Diagnostic only.
pub(crate) fn breakdown_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("SLAG_JIT_COMPILE_BREAKDOWN").is_some())
}

/// Whether the CLIF dump is enabled for the body currently compiling:
/// `JIT_DUMP_CLIF` must be set, and the optional `JIT_DUMP_SITE` (a numeric
/// `body_site`) must name the live site — so `JIT_DUMP_CLIF=1 JIT_DUMP_SITE=41`
/// dumps only body 41 and not every body a run compiles.
pub(crate) fn dump_wanted() -> bool {
    std::env::var("JIT_DUMP_CLIF").is_ok() && site_wanted()
}

/// Whether the optional `JIT_DUMP_SITE` filter names the body currently
/// compiling (true when unset). Shared by the CLIF and opt-IR dumps so a hot
/// body can be read in isolation.
fn site_wanted() -> bool {
    use std::sync::atomic::Ordering;
    match std::env::var("JIT_DUMP_SITE")
        .ok()
        .and_then(|value| value.trim().parse::<u64>().ok())
    {
        Some(want) => CURRENT_BODY_SITE.load(Ordering::Relaxed) == want,
        None => true,
    }
}

/// Run Cranelift's pipeline over a lowered CLIF function and copy out the
/// machine code and user stack maps. This is the expensive part of a compile
/// (98-99% per the E1 audit) and touches nothing but the CLIF function and the
/// shared ISA, so the cache may run it on a worker thread. `disasm` also
/// captures the disassembly for `JIT_DUMP_CLIF`.
pub(crate) fn compile_lowered(
    isa: &dyn TargetIsa,
    lowered: LoweredBody,
    disasm: bool,
) -> Result<(RawCompiled, Option<String>), String> {
    let mut ctx = Context::for_function(lowered.func);
    if disasm {
        ctx.set_disasm(true);
    }
    let compile_start = std::time::Instant::now();
    let compiled = ctx
        .compile(isa, &mut ControlPlane::default())
        .map_err(|error| format!("{error:?}"))?;
    let clif_ms = compile_start.elapsed().as_secs_f64() * 1e3;
    let disasm_text = compiled.vcode.as_ref().map(|text| text.to_string());
    // C2: the user stack maps Cranelift finalized for this body, keyed by the
    // safepoint's code offset and already resolved to SP-relative offsets. A
    // lowering that spills a live GC reference attaches an entry with
    // `DataFlowGraph::append_user_stack_map_entry`; nothing spills yet, so the
    // usual body carries an empty vec and its code is unchanged.
    let maps = compiled
        .buffer
        .user_stack_maps()
        .iter()
        .map(|(offset, _span, map)| crate::StackMap {
            offset: *offset,
            entries: map
                .entries()
                .map(|(ty, sp_offset)| crate::StackEntry {
                    sp_offset,
                    width: ty.bytes() as u8,
                })
                .collect(),
        })
        .collect::<Vec<_>>();
    let raw = RawCompiled {
        code: compiled.code_buffer().to_vec(),
        stack_usage: lowered.stack_usage,
        deopts: lowered.deopts,
        maps,
        clif_ms,
    };
    Ok((raw, disasm_text))
}

/// Copy compiled code into executable memory and build its metadata.
pub(crate) fn materialize(raw: RawCompiled) -> Option<Compiled> {
    let code = ExecutableCode::new(&raw.code).ok()?;
    // SAFETY: the allocation outlives the cast and is executable; a data
    // pointer to a fn pointer is a plain integer cast on every supported
    // target (no trampolines).
    let entry: JitEntry = unsafe { std::mem::transmute(code.as_ptr()) };
    let info = crate::JitCompiledInfo {
        entry: entry as usize,
        stack_usage: raw.stack_usage,
        deopts: raw.deopts,
    };
    Some(Compiled {
        code,
        info,
        maps: raw.maps,
    })
}

/// Assemble a lowered CLIF function into executable code. Shared by the
/// per-step lowerer and the optimizing tier's `opt_lower` so both hand the
/// runtime an identical `Compiled`. `deopts` records whether the code can
/// return `DISPATCH_DEOPT` (see [`crate::JitCompiledInfo::deopts`]).
pub(crate) fn assemble(
    isa: &dyn TargetIsa,
    func: Function,
    stack_usage: usize,
    deopts: bool,
) -> Option<Compiled> {
    let dump = dump_wanted();
    if dump {
        eprintln!(
            "--- site {} ---\n{} \n",
            CURRENT_BODY_SITE.load(std::sync::atomic::Ordering::Relaxed),
            func.display()
        );
    }
    let total_start = std::time::Instant::now();
    let compile_start = std::time::Instant::now();
    let (raw, disasm) = match compile_lowered(
        isa,
        LoweredBody {
            func,
            stack_usage,
            deopts,
        },
        dump,
    ) {
        Ok(result) => result,
        Err(error) => {
            // Unlike the `Unsupported` bail above, a Cranelift rejection (a
            // verifier error, a codegen failure) is not a step the compiler
            // chose to skip — it is a bug in the emit — so surface it under
            // the same debug switch instead of swallowing it.
            if dump {
                eprintln!("jit codegen error: {error}");
            }
            return None;
        }
    };
    let clif_ms = compile_start.elapsed().as_secs_f64() * 1e3;
    if dump && let Some(disasm) = disasm {
        eprintln!("--- disasm ---\n{disasm}");
    }
    if runtime::diag::enabled(runtime::diag::Channel::StackMap) {
        for map in &raw.maps {
            runtime::diag!(StackMap, "{:x}: {:?}", map.offset, map.entries);
        }
    }
    let compiled = materialize(raw)?;
    if breakdown_enabled() {
        eprintln!(
            "jit-breakdown stage=assemble site={} clif_ms={:.3} total_ms={:.3}",
            CURRENT_BODY_SITE.load(std::sync::atomic::Ordering::Relaxed),
            clif_ms,
            total_start.elapsed().as_secs_f64() * 1e3
        );
    }
    Some(compiled)
}

/// The C ABI for the host platform: the JIT entry and the slow-path helpers
/// are `extern "C"` Rust functions, so the compiled code must use the same
/// convention. Cranelift's `CallConv::Fast` is an internal, non-ABI-stable
/// convention (System V registers even on Windows), which would pass the
/// frame/stack/vm arguments in the wrong registers.
pub(crate) fn platform_call_conv(isa: &dyn TargetIsa) -> CallConv {
    if isa.triple().operating_system == target_lexicon::OperatingSystem::Windows {
        CallConv::WindowsFastcall
    } else {
        CallConv::SystemV
    }
}

/// The JIT entry signature: `(frame, stack, vm) -> completion value`.
pub(crate) fn jit_sig(conv: CallConv) -> Signature {
    let mut sig = Signature::new(conv);
    sig.params.push(AbiParam::new(types::I64)); // frame
    sig.params.push(AbiParam::new(types::I64)); // stack
    sig.params.push(AbiParam::new(types::I64)); // vm
    sig.returns.push(AbiParam::new(types::I64));
    sig
}

/// A slow-path helper signature (all helpers return one I64 value).
pub(crate) fn helper_sig(params: &[Type], conv: CallConv) -> Signature {
    let mut sig = Signature::new(conv);
    sig.params.extend(params.iter().copied().map(AbiParam::new));
    sig.returns.push(AbiParam::new(types::I64));
    sig
}

/// The byte offset of a `LeafInlineInfo` field inside a `LeafCallRecord`
/// (Cranelift has no `offset_of!`, so the compiled code loads the fields at
/// these fixed offsets).
/// Whether the inline prototype-chain probe is emitted. On by default;
/// `SLAG_CHAIN_PROBE=0` disables it. A same-binary seam, because the probe's
/// effect measured across two binaries mixes in native layout — which on this
/// corpus swings 30-40% on rows the change cannot reach.
fn chain_probe_enabled() -> bool {
    use std::sync::OnceLock;
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        std::env::var("SLAG_CHAIN_PROBE")
            .map(|v| v != "0")
            .unwrap_or(true)
    })
}

/// Whether the inline capture-context walk is emitted (`SLAG_CTX_WALK=0`
/// disables it, forcing every context read through the `load_context` helper).
/// A same-binary seam: on a polymorphic call site the walk replaces a helper
/// call per read, and the delta is large enough that a cross-binary comparison
/// would also mix in native layout.
pub(crate) fn ctx_walk_enabled() -> bool {
    use std::sync::OnceLock;
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        std::env::var("SLAG_CTX_WALK")
            .map(|v| v != "0")
            .unwrap_or(true)
            && runtime::jit::env_layout_is_inline_readable()
    })
}

fn leaf_inline_offset(field: usize) -> usize {
    std::mem::offset_of!(LeafCallRecord, leaf_inline) + field
}

/// The byte offset of a `CertifiedInlineInfo` field inside a `LeafCallRecord`.
fn certified_offset(field: usize) -> usize {
    std::mem::offset_of!(LeafCallRecord, certified) + field
}

/// G15: the agent record slot for `callee` — the machine-code half of
/// `runtime::jit::leaf_record_slot` (a multiplicative hash taking the high
/// bits). The two must compute the identical value: a divergence is SILENT
/// (the verdict is written to one slot and read from another, so the site
/// simply never inlines). `the_emitter_and_runtime_leaf_record_slots_agree`
/// pins the two expressions together.
fn emit_leaf_record_slot(lowerer: &mut Lowerer<'_>, site: ClifValue) -> ClifValue {
    let builder = &mut lowerer.builder;
    let k = builder
        .ins()
        .iconst(types::I64, 0x9E37_79B9_7F4A_7C15u64 as i64);
    let mixed = builder.ins().imul(site, k);
    builder
        .ins()
        .ushr_imm_u(mixed, LEAF_CALL_RECORD_SHIFT as i64)
}

/// The computed-read cell slot (G8): `runtime::ir::computed_read_cell_index`'s
/// expression, emitted as machine code (a wrapping multiply, then the high
/// bits). The two must compute the identical value — a divergence is SILENT:
/// the probe reads a slot the runtime never writes and simply never hits.
/// `the_emitter_and_runtime_computed_read_slots_agree` pins them together.
fn emit_computed_read_slot(lowerer: &mut Lowerer<'_>, key: ClifValue) -> ClifValue {
    let builder = &mut lowerer.builder;
    let k = builder
        .ins()
        .iconst(types::I64, COMPUTED_READ_INDEX_MUL as i64);
    let mixed = builder.ins().imul(key, k);
    let mixed = builder
        .ins()
        .ushr_imm_u(mixed, COMPUTED_READ_INDEX_SHIFT as i64);
    builder
        .ins()
        .band_imm_u(mixed, (COMPUTED_READ_CELLS - 1) as i64)
}

/// Lower `body` into `func`. `func`/`fctx` are consumed by the builder and
/// finalized in place.
fn lower<'a>(
    body: &'a CompiledBody,
    helpers: &'a JitHelpers,
    func: &'a mut Function,
    fctx: &'a mut FunctionBuilderContext,
    isa: &dyn TargetIsa,
    conv: CallConv,
) -> Result<(), Unsupported> {
    let mut lowerer = Lowerer::new(body, helpers, func, fctx, conv);
    lowerer.emit_all(body)?;
    lowerer.builder.seal_all_blocks();
    lowerer.builder.finalize(TargetFrontendConfig {
        default_call_conv: conv,
        pointer_width: PointerWidth::U64,
        page_size_align_log2: isa.page_size_align_log2(),
    });
    Ok(())
}

/// Why a body cannot be JIT-compiled (fall back to the interpreter). The
/// payloads are diagnostic strings for the integration's logging; the
/// scaffold's `compile` currently swallows the error (`Option`).
#[allow(dead_code)]
#[derive(Debug)]
pub(crate) enum Unsupported {
    Step(&'static str),
    Leaf(&'static str),
    Helper(&'static str),
    Const(&'static str),
}

/// The arithmetic ops the JIT inlines for two numbers. `Rem` and `Exp` are
/// NOT here: cranelift 0.137 has no `frem`/`fpow` instructions, and a formula
/// reimplementation would not match Rust's `%`/`powf` bit for bit, so those
/// route through `binary_slow`.
#[derive(Clone, Copy)]
enum ArithOp {
    Add,
    Sub,
    Mul,
    Div,
}

/// The integer operators (spec 13.9 shifts, 13.11 bitwise) the JIT inlines for
/// two Numbers. Both operands go through `ToInt32`/`ToUint32`, which keep only
/// the low 32 bits of the truncated value — exactly what an `ireduce` of the
/// truncating f64→i64 conversion yields, with the shift count's `& 0x1F`
/// reduction already implied by cranelift's shift semantics.
#[derive(Clone, Copy)]
enum IntOp {
    BitAnd,
    BitXor,
    BitOr,
    LeftShift,
    RightShift,
    UnsignedRightShift,
}

#[derive(Clone, Copy)]
enum InlineBin {
    Arith(ArithOp),
    Cmp(FloatCC),
    Int(IntOp),
}

/// A binary operand (slice C): `Bits` is a ready `Value`, `Num` is an f64 whose
/// `Value`-bits form is materialized only if the slow path needs it — the
/// accumulator's deferred representation when it is a known Number.
#[derive(Clone, Copy)]
enum BinForm {
    Bits(ClifValue),
    Num(ClifValue),
}

/// The number-number shapes `binary_inline` inlines in the interpreter
/// (`apply_binary` for two numbers). `Equal`/`StrictEqual` on two numbers are
/// the same f64 compare (NaN != NaN, -0 == 0, matching JS).
fn inline_binary(op: BinaryOp) -> Option<InlineBin> {
    use BinaryOp::*;
    match op {
        Add => Some(InlineBin::Arith(ArithOp::Add)),
        Sub => Some(InlineBin::Arith(ArithOp::Sub)),
        Mul => Some(InlineBin::Arith(ArithOp::Mul)),
        Div => Some(InlineBin::Arith(ArithOp::Div)),
        BitAnd => Some(InlineBin::Int(IntOp::BitAnd)),
        BitXor => Some(InlineBin::Int(IntOp::BitXor)),
        BitOr => Some(InlineBin::Int(IntOp::BitOr)),
        LeftShift => Some(InlineBin::Int(IntOp::LeftShift)),
        RightShift => Some(InlineBin::Int(IntOp::RightShift)),
        UnsignedRightShift => Some(InlineBin::Int(IntOp::UnsignedRightShift)),
        LessThan => Some(InlineBin::Cmp(FloatCC::LessThan)),
        GreaterThan => Some(InlineBin::Cmp(FloatCC::GreaterThan)),
        LessEqual => Some(InlineBin::Cmp(FloatCC::LessThanOrEqual)),
        GreaterEqual => Some(InlineBin::Cmp(FloatCC::GreaterThanOrEqual)),
        Equal | StrictEqual => Some(InlineBin::Cmp(FloatCC::Equal)),
        NotEqual | StrictNotEqual => Some(InlineBin::Cmp(FloatCC::NotEqual)),
        _ => None,
    }
}

fn rel_cc(op: BinaryOp) -> Result<FloatCC, Unsupported> {
    match op {
        BinaryOp::LessThan => Ok(FloatCC::LessThan),
        BinaryOp::LessEqual => Ok(FloatCC::LessThanOrEqual),
        BinaryOp::GreaterThan => Ok(FloatCC::GreaterThan),
        BinaryOp::GreaterEqual => Ok(FloatCC::GreaterThanOrEqual),
        _ => Err(Unsupported::Step("non-relational loop test")),
    }
}

/// A short diagnostic name for a step that bailed.
fn step_name(step: &Step) -> &'static str {
    match step {
        Step::Call { .. } | Step::CallFast { .. } => "Call",
        Step::CallIntrinsic { .. } => "CallIntrinsic",
        Step::CallApply { .. } => "CallApply",
        Step::Construct { .. } => "Construct",
        Step::ConstructFast { .. } => "ConstructFast",
        Step::TaggedTemplate(_) | Step::TailTaggedTemplate(_) => "TaggedTemplate",
        Step::CallFastGlobal { .. }
        | Step::CallFastSlot { .. }
        | Step::CallFastGlobalStore { .. }
        | Step::CallFastSlotStore { .. } => "CallFastGlobal/Slot",
        Step::ArgsBase | Step::ArgsPush | Step::ArgsSpread => "ArgsVector",
        Step::TailCall { .. }
        | Step::TailCallFast { .. }
        | Step::TailCallFastGlobal { .. }
        | Step::TailCallFastSlot { .. }
        | Step::TailCallSelf { .. }
        | Step::TailCallSelfCheck { .. }
        | Step::TailCallSelfVector
        | Step::TailCallSelfCheckVector => "TailCall",
        Step::Throw { .. } => "Throw",
        Step::LoadIdent { .. } => "LoadIdent",
        Step::StoreIdent { .. } => "StoreIdent",
        Step::ResolveIdentStore { .. } => "ResolveIdentStore",
        Step::Unary(_) => "Unary",
        Step::TypeofIdent { .. } => "TypeofIdent",
        Step::EnterTry { .. } => "EnterTry",
        Step::EnterWith => "EnterWith",
        Step::CreateFunction { .. } | Step::CreateArrow { .. } => "CreateFunction",
        Step::LoadGlobal { .. } | Step::StoreGlobal { .. } | Step::UpdateGlobal { .. } => {
            "Global fast path"
        }
        Step::ArrayBegin
        | Step::ArrayElement
        | Step::ArraySpread
        | Step::ArrayHole
        | Step::ArrayEnd
        | Step::ArrayFast { .. } => "ArrayLiteral",
        Step::ObjectBegin
        | Step::ObjectFast { .. }
        | Step::ObjectInitName { .. }
        | Step::ObjectInitComputed { .. }
        | Step::ObjectKeyToPropertyKey
        | Step::ObjectMethodName { .. }
        | Step::ObjectMethodComputed { .. }
        | Step::ObjectAccessorName { .. }
        | Step::ObjectAccessorComputed { .. }
        | Step::ObjectSpread => "ObjectLiteral",
        Step::PushStr(_) | Step::PushConst(_) | Step::TemplateSub | Step::TemplateJoin { .. } => {
            "StringLiteral"
        }
        Step::ForOfBind { .. }
        | Step::ForInBind { .. }
        | Step::ForOfRestore
        | Step::ForInRestore => "ForOf/ForIn env heads",
        Step::AsyncForOfBegin { .. }
        | Step::AsyncForOfNext
        | Step::AsyncForOfTest { .. }
        | Step::AsyncForOfBind { .. }
        | Step::AsyncForOfRestore
        | Step::AsyncForOfClose => "AsyncForOf",
        Step::EnterPerIteration { .. } | Step::PerIteration { .. } => "Per-iteration env",
        Step::SwitchDisc | Step::SwitchTest { .. } => "Switch",
        Step::Break { .. } | Step::Continue { .. } => "Break/Continue",
        Step::YieldStarBegin
        | Step::YieldStarNext { .. }
        | Step::YieldStarResume { .. }
        | Step::AsyncYieldStarBegin
        | Step::AsyncYieldStarNext { .. }
        | Step::AsyncYieldStarInspect { .. }
        | Step::AsyncYieldStarResume { .. } => "YieldStar/AsyncYieldStar",
        Step::Destructure { .. } | Step::DeclInit { .. } => "Destructure",
        Step::CreateArguments { .. } => "CreateArguments",
        Step::DeferArguments => "DeferArguments",
        Step::AddChain { .. } => "AddChain",
        Step::FusedCompoundLocal { .. } => "FusedCompoundLocal",
        Step::ScriptGlobalFlush { .. } => "ScriptGlobalFlush",
        Step::ScriptGlobalReload { .. } => "ScriptGlobalReload",
        Step::TypeofTop => "TypeofTop",
        Step::ImportCall { .. } | Step::ImportMeta => "Import",
        Step::ResolveVarIdent { .. } | Step::GetVarReferenceThis => "Reference machinery",
        Step::GetSuperName { .. }
        | Step::GetSuperComputed
        | Step::GetSuperComputedKeep
        | Step::GetSuperBase
        | Step::ThisValue
        | Step::AssignSuperName { .. }
        | Step::AssignSuperComputed { .. }
        | Step::UpdateSuperName { .. }
        | Step::UpdateSuperComputed { .. }
        | Step::DeleteSuper
        | Step::ResolveSuperRefName { .. }
        | Step::ResolveSuperRefComputed => "Super",
        Step::LoadContextSlot { .. } | Step::StoreContextSlot { .. } => "Context slot",
        Step::InitContextSlot { .. } | Step::UpdateContextSlot { .. } => "Context slot",
        Step::SetCompletion
        | Step::ResetCompletion
        | Step::NormalizeCompletion
        | Step::ListBegin
        | Step::ListEnd
        | Step::SaveCompletion { .. }
        | Step::RestoreCompletion { .. } => "Completion",
        Step::JumpIfRelLimit { .. } => "JumpIfRelLimit",
        Step::JumpIfEqImm { .. } | Step::JumpIfNeqImm { .. } => "JumpIfEqImm/NeqImm",
        Step::TypedArrayLengthHoist { .. } => "TypedArrayLengthHoist",
        Step::HoistMemberGuard { .. } => "HoistMemberGuard",
        Step::HoistGlobalGuard { .. } => "HoistGlobalGuard",
        Step::LoadPerIteration { .. }
        | Step::StorePerIteration { .. }
        | Step::UpdatePerIteration { .. } => "Per-iteration",
        Step::UpdateMemberComputed { .. } => "UpdateMemberComputed",
        _ => "unsupported step",
    }
}

/// The jump targets of a step (for back-edge detection).
fn step_targets(step: &Step) -> Vec<usize> {
    match step {
        Step::Jump(t)
        | Step::JumpIfFalse(t)
        | Step::JumpIfTrue(t)
        | Step::JumpIfFalseKeep(t)
        | Step::JumpIfTrueKeep(t)
        | Step::JumpIfNullishKeep(t)
        | Step::JumpIfNotNullishKeep(t)
        | Step::Break { target: t }
        | Step::Continue { target: t } => vec![*t],
        Step::JumpIfLtImm { target, .. }
        | Step::JumpIfLeImm { target, .. }
        | Step::JumpIfGtImm { target, .. }
        | Step::JumpIfGeImm { target, .. }
        | Step::JumpIfEqImm { target, .. }
        | Step::JumpIfNeqImm { target, .. }
        | Step::JumpIfLtGlobalImm { target, .. }
        | Step::JumpIfLeGlobalImm { target, .. }
        | Step::JumpIfGtGlobalImm { target, .. }
        | Step::JumpIfGeGlobalImm { target, .. }
        | Step::JumpIfRelLimit { target, .. } => vec![*target],
        Step::TypedArrayLengthHoist { target } => vec![*target],
        Step::HoistMemberGuard { target, .. } => vec![*target],
        Step::HoistGlobalGuard { target, .. } => vec![*target],
        Step::FastLoopHead {
            body_start, after, ..
        } => vec![*body_start, *after],
        Step::JumpIfChainShort(t) => vec![*t],
        Step::Exit { after } => vec![*after],
        Step::SwitchTest { case } => vec![*case],
        Step::ForInNext { back, .. } | Step::ForOfNext { back, .. } => vec![*back],
        Step::ForOfNextBindLocal { back, .. } => vec![*back],
        // Cut 59: a `DestructureUndef` default's jump target (always a
        // forward label within the pattern, but a static branch either way).
        Step::DestructureUndef { use_default } => vec![*use_default],
        // Cut 46: a self-tail-call jumps to the body's re-entry block, not
        // to a step block (see `Lowerer::reentry_block`).
        Step::TailCallSelf { .. }
        | Step::TailCallSelfCheck { .. }
        | Step::TailCallSelfVector
        | Step::TailCallSelfCheckVector => Vec::new(),
        _ => Vec::new(),
    }
}

struct NumSlot {
    slot: usize,
    var: Variable,
}

struct Lowerer<'a> {
    builder: FunctionBuilder<'a>,
    helpers: &'a JitHelpers,
    /// Temporary instrumentation (`JIT_HELPER_STATS`): emit an inline increment
    /// of the per-helper counter at every helper call. Off by default because
    /// the increment is four instructions per call site.
    helper_stats: bool,
    scope: Option<&'a ScopeInfo>,
    /// The body's constant pool ([`Step::PushConst`]). A pooled literal is
    /// embedded as its `Value` bits at compile time (the body traces the pool,
    /// so the box stays alive), exactly like a `Push(Value)` heap constant —
    /// no helper call and no runtime body read.
    consts: &'a [Value],
    /// One block per step index, plus the past-the-end exit block.
    blocks: Vec<Option<Block>>,
    /// Blocks that receive a jump from a LATER step (back edges) — sealed at
    /// the end by `seal_all_blocks`, not at visit time.
    back_targets: HashSet<usize>,
    /// Cut 91 (slice C): loop-body blocks whose only back edge is a
    /// `FastLoopHead` — the head's own block polls the safepoint every
    /// iteration, so these skip the duplicate probe.
    probe_suppressed: HashSet<usize>,
    frame_var: Variable,
    /// The working region's absolute base. `sp_var` stays an absolute top, but
    /// the persisted snapshots (`entry_sp_var`, `handler_sp_vars`, `error_sp`)
    /// are offsets from this base (see `.notes/archive/perf/call-frame-plan.md` C0a-i).
    base_var: Variable,
    sp_var: Variable,
    /// Cut 70: one variable per handler, holding the working-sp at the
    /// handler's `EnterTry` as an offset from `base_var` — a covered error (or
    /// a finally route) resumes the catch/finally there, discarding the
    /// erroring step's dead operands (see `emit_step`'s entry reset and the
    /// `EnterTry` save).
    handler_sp_vars: Vec<Variable>,
    /// Cut 70: handler-entry step index (a `catch.start` or `finally`
    /// start) → handler index — the dispatch-only blocks whose code must
    /// reset the working-sp to the saved try-entry sp first.
    handler_entry_steps: std::collections::HashMap<usize, usize>,
    /// The handler each `Exit` step closes, for the handlers whose exit the
    /// compiled path can pop in place: an Exit step is the one its handler's
    /// `try_end` (the try body's) or catch `end` (the catch's) names, and only
    /// a handler with no finally has a trivial exit — anything else must run a
    /// finally first, which is the helper's job.
    exit_fast_handlers: std::collections::HashMap<usize, usize>,
    /// The handler each `Exit` step closes, for every handler: the helper's
    /// `try`/`finally` fast path takes it as an argument (an Exit outside a
    /// handler's own table passes 0, which only makes that fast path miss).
    exit_handlers: std::collections::HashMap<usize, usize>,
    /// Cut 46: the body's entry sp as an offset from `base_var` (always 0 —
    /// the entry sp is the region base), saved so a self-tail-call back edge
    /// can reset the working stack to the fresh-run base before re-entering
    /// the body.
    entry_sp_var: Variable,
    /// Cut 46: the re-entry block a `TailCallSelf` back edge jumps to — it
    /// re-seeds the per-run variables (working-stack base, loop counter,
    /// accumulator) and enters step 0. `Some` only when the body contains a
    /// `TailCallSelf` (cranelift forbids jumping to the function's entry
    /// block, so a body with a self-tail-call routes its entry through this
    /// block instead).
    reentry_block: Option<Block>,
    vm_var: Variable,
    counter_var: Variable,
    acc_var: Variable,
    sig_binary: SigRef,
    sig_rel: SigRef,
    sig_update: SigRef,
    sig_update_with_old: SigRef,
    sig_bool: SigRef,
    sig_tdz: SigRef,
    sig_get_name: SigRef,
    sig_get_comp: SigRef,
    sig_set_name: SigRef,
    sig_set_comp: SigRef,
    sig_rmw: SigRef,
    sig_call: SigRef,
    /// The `(vm, callee, args, argc, sp) -> value` signature of the fused
    /// `construct_args` helper (`Step::ConstructFast`).
    sig_construct_args: SigRef,
    /// The `(vm, callee, this, argc, args_ptr, direct_eval) -> value`
    /// signature of `call_slow` (Cut 62: a direct-eval `CallFast` site
    /// passes the flag through; the compiler never emits one — direct eval
    /// always takes the vector form — but the step is then fully lowered).
    sig_call_slow: SigRef,
    /// The `(vm, resolved, callee, argc, args_ptr, kind) -> value` signature
    /// of `call_apply` (the compiled `Step::CallApply`).
    sig_call_apply: SigRef,
    /// M10: the `(vm, arg_array, dest) -> count` signature of the compiled
    /// `CallApply` fast path's dense-element fill (`apply_args_fill`).
    sig_apply_args: SigRef,
    sig_assign: SigRef,
    /// The `(vm, step_index) -> value` signature: the closure/RegExp helpers
    /// read their step's payload back out of the running body instead of
    /// marshalling it across the FFI boundary.
    sig_step: SigRef,
    /// The `(vm, step_index, sp) -> value` signature of the compiled
    /// `Step::ObjectFast` fused create: `object_fast` reads the names
    /// payload back from the running body and the values from the working
    /// region below the machine-code `sp`.
    sig_step_sp: SigRef,
    /// Cut 55: whether the body contains try machinery (`EnterTry`). A
    /// try body's `Return` routes through `return_control`, its helpers'
    /// pending errors dispatch through `dispatch_error`, and
    /// `SaveCompletion`/`RestoreCompletion` are no-ops (the pending control
    /// carries the values; the completion register is unobservable).
    has_try: bool,
    /// Cut 57: whether the body contains for-of machinery (`ForOfBegin`/the
    /// fetch steps). A for-of body's `Return` must close the active iterator
    /// (route through `return_control` — the interpreter's `control_transfer`
    /// closes on the escape), and a helper's engine error must close the
    /// iterators before the body returns (the callee Vm's stacks are
    /// discarded on the error surface).
    has_for_of: bool,
    /// Whether the body contains for-in machinery (`ForInBegin`). A
    /// `break`/`continue`/`return` leaving a for-in loop drops its enumeration
    /// state (the interpreter's `close_for_in_upto`), so those transfers route
    /// through the control helpers instead of a direct `ip = target` jump.
    has_for_in: bool,
    /// G18: whether the body contains for-await-of machinery
    /// (`AsyncForOfBegin`/the fetch steps). `close_for_of_upto` — the
    /// `Break`/`Continue` transfer's iterator close — pops the async for-of
    /// stack too, so a body with one cannot take the direct compiled jump.
    has_async_for_of: bool,
    /// Cut 59: whether the body contains destructuring machinery (any
    /// `Destructure*` step). A helper's engine error in such a body closes
    /// the active destructure iterators first (mirroring `run_inner`'s
    /// uncovered-error close, skipping a `next()` error) and `dispatch_error`
    /// does the same regardless of coverage.
    has_destructure: bool,
    /// Cut 58: whether the body contains a suspension step (`Yield`/
    /// `Await`). A suspension body gets an entry-forwarder block that
    /// dispatches the resume: a normal resume jumps to the continuation
    /// block, a throw/return resume routes through the control machinery.
    has_suspension: bool,
    /// Cut 58: the step indices a normal resume can enter at — the step
    /// after each `Yield`/`Await` (the interpreter's `vm.ip` at the
    /// suspension). The entry's resume chain compares `ctx.resume_ip`
    /// against these.
    suspension_targets: Vec<usize>,
    /// Cut 55: the static set of step indexes a control-transfer dispatch
    /// can jump to — every `Exit`'s `after`, every `Break`/`Continue`
    /// target, and every handler's catch/finally start. The dispatch
    /// helpers return one of these (or a completion sentinel), and the
    /// machine code branches over this set.
    dispatch_targets: Vec<usize>,
    /// Stage O probe: whether this body may carry a diagnostic deopt guard.
    /// A leaf body is excluded because the leaf lane runs the entry directly
    /// and does not handle `DISPATCH_DEOPT`; a suspension body because it
    /// resumes through a different driver.
    deopt_probe_ok: bool,
    /// Stage O probe: step indexes inside a fused loop's span — the loop
    /// counter and accumulator live in machine registers there, so a deopt
    /// would lose them.
    probe_forbidden: HashSet<usize>,
    /// Cut 55: the step being lowered — the pending-error dispatch passes
    /// `current_step + 1` as the interpreter ip (the loop-top increment).
    current_step: usize,
    /// Cut 55: when a register body (`RunRegBody`) is being lowered, the
    /// working-stack pointer at its entry — a helper error inside the run
    /// must truncate the transient stack use back to it BEFORE dispatching
    /// The working-sp to restore on a helper error inside a register body,
    /// as an offset from `base_var` (the interpreter truncates before
    /// propagating; a catch block reads the sp at the `RunRegBody` step).
    error_sp: Option<ClifValue>,
    /// Slice A of the type-specialized loop lowering: whether `acc_var` holds
    /// a canonical `Value::Number` by construction. Tracked across a
    /// `RunRegBody`'s straight-line op stream (reset at its entry, updated by
    /// every accumulator write) so a numeric register op can drop the operand
    /// tag checks whose outcome the compiler already knows (the `i * 2` of a
    /// numeric reduction). Only meaningful inside a register run — `emit_step`
    /// resets it per step.
    acc_is_number: bool,
    /// Slice C: the accumulator's live numeric form when `acc_is_number` — the
    /// `Value`-bits form in `acc_var` is then stale until `acc_bits()`
    /// materializes it. When `!acc_is_number`, `acc_var` is authoritative.
    acc_num_var: Variable,
    acc_bits_valid: bool,
    /// Slice B (Route A): the loop-carried Number slots kept in f64 registers
    /// (at most one under v1), seeded at the loop's `FastLoopBind` and flushed
    /// at its `FastLoopStore`.
    num_slots: Vec<NumSlot>,
    /// The int32 lane's slots (`LeafOp::BinStoreInt`), kept in i32 registers.
    /// Detected from the body itself (no `Step` field): a slot named by a
    /// `BinStoreInt` op, seeded/flushed from the same frame word as the Number
    /// lane.
    int_slots: Vec<NumSlot>,
    // NaN-boxing bit patterns (see `crux::value`).
    /// The `(vm, callee, this, argc, args, direct_eval) -> value` signature
    /// of the tail-call helper (Cut 45).
    sig_tail: SigRef,
    /// The JIT entry signature `(frame, stack, vm) -> value` — the in-frame
    /// leaf-call path calls the callee's compiled entry with it.
    sig_entry: SigRef,
    // NaN-boxing bit patterns (see `crux::value`).
    undef_bits: i64,
    null_bits: i64,
    false_bits: i64,
    true_bits: i64,
    uninit_bits: i64,
    canon_nan_bits: i64,
}

impl<'a> Lowerer<'a> {
    fn new(
        body: &'a CompiledBody,
        helpers: &'a JitHelpers,
        func: &'a mut Function,
        fctx: &'a mut FunctionBuilderContext,
        conv: CallConv,
    ) -> Self {
        let mut builder = FunctionBuilder::new(func, fctx);
        let frame_var = builder.declare_var(types::I64);
        let base_var = builder.declare_var(types::I64);
        let sp_var = builder.declare_var(types::I64);
        // Cut 70: per-handler try-entry sp snapshots (see the struct field).
        let handler_sp_vars: Vec<Variable> = (0..body.handlers.len())
            .map(|_| builder.declare_var(types::I64))
            .collect();
        let mut handler_entry_steps = std::collections::HashMap::new();
        for (index, handler) in body.handlers.iter().enumerate() {
            if let Some(catch) = handler.catch {
                handler_entry_steps.insert(catch.start, index);
            }
            if let Some(finally) = handler.finally {
                handler_entry_steps.insert(finally, index);
            }
        }
        // The `Exit` steps a handler's own region closes on (see the field):
        // its try body's Exit and, when there is a catch, the catch's.
        let mut exit_handlers = std::collections::HashMap::new();
        for (index, handler) in body.handlers.iter().enumerate() {
            exit_handlers.insert(handler.try_end, index);
            if let Some(catch) = handler.catch {
                exit_handlers.insert(catch.end, index);
            }
        }
        let exit_fast_handlers: std::collections::HashMap<usize, usize> = exit_handlers
            .iter()
            .filter(|(_, index)| body.handlers[**index].finally.is_none())
            .map(|(&step, &index)| (step, index))
            .collect();
        let entry_sp_var = builder.declare_var(types::I64);
        let vm_var = builder.declare_var(types::I64);
        let counter_var = builder.declare_var(types::F64);
        let acc_var = builder.declare_var(types::I64);
        let acc_num_var = builder.declare_var(types::F64);
        let sig_binary = builder.import_signature(helper_sig(&[types::I64; 4], conv));
        let sig_rel = builder.import_signature(helper_sig(&[types::I64; 4], conv));
        let sig_update = builder.import_signature(helper_sig(&[types::I64; 3], conv));
        let sig_update_with_old = builder.import_signature(helper_sig(&[types::I64; 4], conv));
        let sig_bool = builder.import_signature(helper_sig(&[types::I64; 2], conv));
        let sig_tdz = builder.import_signature(helper_sig(&[types::I64; 1], conv));
        let sig_get_name = builder.import_signature(helper_sig(&[types::I64; 3], conv));
        let sig_get_comp = builder.import_signature(helper_sig(&[types::I64; 3], conv));
        let sig_set_name = builder.import_signature(helper_sig(&[types::I64; 4], conv));
        let sig_set_comp = builder.import_signature(helper_sig(&[types::I64; 4], conv));
        let sig_rmw = builder.import_signature(helper_sig(&[types::I64; 5], conv));
        let sig_construct_args = builder.import_signature(helper_sig(&[types::I64; 5], conv));
        let sig_call = builder.import_signature(helper_sig(&[types::I64; 5], conv));
        let sig_call_slow = builder.import_signature(helper_sig(&[types::I64; 6], conv));
        let sig_call_apply = builder.import_signature(helper_sig(&[types::I64; 6], conv));
        let sig_apply_args = builder.import_signature(helper_sig(&[types::I64; 3], conv));
        let sig_assign = builder.import_signature(helper_sig(&[types::I64; 6], conv));
        let sig_step = builder.import_signature(helper_sig(&[types::I64; 2], conv));
        let sig_step_sp = builder.import_signature(helper_sig(&[types::I64; 3], conv));
        let sig_tail = builder.import_signature(helper_sig(&[types::I64; 6], conv));
        let sig_entry = builder.import_signature(helper_sig(&[types::I64; 3], conv));
        // Cut 55: the body's try machinery and its static dispatch targets
        // (see `dispatch_targets`).
        let has_try = body
            .steps
            .iter()
            .any(|step| matches!(step, Step::EnterTry { .. }));
        let has_for_of = body.steps.iter().any(|step| {
            matches!(
                step,
                Step::ForOfBegin { .. } | Step::ForOfNext { .. } | Step::ForOfNextBindLocal { .. }
            )
        });
        // A `break`/`continue`/`return` leaving a for-in loop must drop its
        // enumeration state (the interpreter's `close_for_in_upto`); the
        // `ip = target` jump would skip it and leave the state on top for the
        // enclosing loop's fetch. Route those transfers through the helpers.
        let has_for_in = body
            .steps
            .iter()
            .any(|step| matches!(step, Step::ForInBegin { .. }));
        let has_async_for_of = body
            .steps
            .iter()
            .any(|step| matches!(step, Step::AsyncForOfBegin { .. } | Step::AsyncForOfNext));
        // Cut 59: the body's destructuring machinery (any primitive
        // `Destructure*` step) — the error path must close the active
        // destructure iterators before surfacing a pending engine error.
        let has_destructure = body.steps.iter().any(|step| {
            matches!(
                step,
                Step::DestructureBegin
                    | Step::DestructureNext
                    | Step::DestructureUndef { .. }
                    | Step::DestructureRest
                    | Step::DestructureObjCoercible
                    | Step::DestructureObjKey { .. }
                    | Step::DestructureObjKeyComputed
                    | Step::DestructureObjKeyStore
                    | Step::DestructureObjKeyGet
                    | Step::DestructureObjRest { .. }
                    | Step::DestructureClose
                    | Step::DestructureObjEnd
            )
        });
        let has_suspension = body
            .steps
            .iter()
            .any(|step| matches!(step, Step::Yield { .. } | Step::Await { .. }));
        // Route B: the compiler marks a loop-carried Number slot on the loop's
        // `FastLoopBind`/`FastLoopStore`; the JIT keeps it in an f64 register
        // for the loop's duration (seeded at the bind, flushed at the store).
        let num_slots: Vec<NumSlot> = body
            .steps
            .iter()
            .filter_map(|step| match step {
                Step::FastLoopBind {
                    num: Some(slot), ..
                } => Some(*slot),
                _ => None,
            })
            .map(|slot| NumSlot {
                slot,
                var: builder.declare_var(types::F64),
            })
            .collect();
        // The int32 lane's slots, from the body's `BinStoreInt` ops (each names
        // a slot kept in an i32 register).
        let mut int_slots: Vec<NumSlot> = Vec::new();
        for step in &body.steps {
            if let Step::RunRegBody { ops } = step {
                for op in ops.iter() {
                    if let LeafOp::BinStoreInt { slot, .. } = op
                        && !int_slots.iter().any(|s| s.slot == *slot)
                    {
                        int_slots.push(NumSlot {
                            slot: *slot,
                            var: builder.declare_var(types::I32),
                        });
                    }
                }
            }
        }
        let mut suspension_targets = Vec::new();
        for (index, step) in body.steps.iter().enumerate() {
            if matches!(step, Step::Yield { .. } | Step::Await { .. }) {
                // The continuation is the next step (possibly the
                // past-the-end block when the suspension is last).
                suspension_targets.push(index + 1);
            }
        }
        let mut dispatch_targets = std::collections::BTreeSet::new();
        for step in &body.steps {
            match step {
                Step::Exit { after }
                | Step::Break { target: after }
                | Step::Continue { target: after } => {
                    dispatch_targets.insert(*after);
                }
                _ => {}
            }
        }
        for handler in &body.handlers {
            if let Some(catch) = handler.catch {
                dispatch_targets.insert(catch.start);
            }
            if let Some(finally) = handler.finally {
                dispatch_targets.insert(finally);
            }
        }
        let dispatch_targets: Vec<usize> = dispatch_targets.into_iter().collect();
        // Stage O probe: the fused loop keeps its counter/accumulator in
        // machine registers, so a deopt inside its span (or at its machinery
        // steps) would resume the interpreter without them.
        let mut probe_forbidden: HashSet<usize> = HashSet::new();
        for (index, step) in body.steps.iter().enumerate() {
            if let Step::FastLoopHead {
                body_start, after, ..
            } = step
            {
                for inner in *body_start..*after {
                    probe_forbidden.insert(inner);
                }
                probe_forbidden.insert(index);
            }
        }
        let deopt_probe_ok = !body.leaf && !has_suspension;
        Lowerer {
            builder,
            helpers,
            helper_stats: std::env::var("JIT_HELPER_STATS").is_ok(),
            scope: body.scope.as_ref(),
            consts: body.consts.as_slice(),
            blocks: Vec::new(),
            back_targets: HashSet::new(),
            probe_suppressed: HashSet::new(),
            reentry_block: None,
            frame_var,
            base_var,
            sp_var,
            handler_sp_vars,
            handler_entry_steps,
            exit_fast_handlers,
            exit_handlers,
            entry_sp_var,
            vm_var,
            counter_var,
            acc_var,
            acc_num_var,
            sig_binary,
            sig_rel,
            sig_update,
            sig_update_with_old,
            sig_bool,
            sig_tdz,
            sig_get_name,
            sig_get_comp,
            sig_set_name,
            sig_set_comp,
            sig_rmw,
            sig_call,
            sig_construct_args,
            sig_call_slow,
            sig_call_apply,
            sig_apply_args,
            sig_assign,
            sig_step,
            sig_step_sp,
            sig_tail,
            sig_entry,
            has_try,
            has_for_of,
            has_for_in,
            has_async_for_of,
            has_destructure,
            has_suspension,
            suspension_targets,
            dispatch_targets,
            deopt_probe_ok,
            probe_forbidden,
            current_step: 0,
            error_sp: None,
            acc_is_number: false,
            acc_bits_valid: true,
            num_slots,
            int_slots,
            undef_bits: Value::Undefined.bits() as i64,
            null_bits: Value::Null.bits() as i64,
            false_bits: Value::Boolean(false).bits() as i64,
            true_bits: Value::Boolean(true).bits() as i64,
            uninit_bits: Value::uninitialized().bits() as i64,
            canon_nan_bits: Value::Number(f64::NAN).bits() as i64,
        }
    }

    // ----- blocks and the step walk -----

    /// Get or create the block for a step index. Step blocks carry no
    /// parameters — the function's own entry block (the first created block,
    /// or a dedicated forwarder when the body has a self-tail-call) binds the
    /// frame/stack/vm parameters, and every other block's variables flow in
    /// through the SSA machinery.
    fn ensure_block(&mut self, index: usize) -> Block {
        if let Some(block) = self.blocks[index] {
            return block;
        }
        let block = self.builder.create_block();
        if index == 0 {
            // The step-0 block is the function entry on the common path (its
            // parameters ARE the function's). A self-tail-call body creates
            // its own entry block before step 0 instead (see `emit_all`).
            self.builder.append_block_params_for_function_params(block);
        }
        self.blocks[index] = Some(block);
        block
    }

    /// Switch to step `index`'s block. Only the entry block has parameters
    /// (the function's); every other block's variables flow in through the
    /// SSA machinery. Seals the block unless a later step jumps back to it.
    fn visit(&mut self, index: usize) {
        let block = self.ensure_block(index);
        self.builder.switch_to_block(block);
        if index == 0 {
            let params = self.builder.block_params(block).to_vec();
            self.builder.def_var(self.frame_var, params[0]);
            self.builder.def_var(self.base_var, params[1]);
            self.builder.def_var(self.sp_var, params[1]);
            // The entry sp is the region base, so the entry offset is 0.
            let zero = self.builder.ins().iconst(types::I64, 0);
            self.builder.def_var(self.entry_sp_var, zero);
            self.builder.def_var(self.vm_var, params[2]);
        }
        if !self.back_targets.contains(&index) {
            self.builder.seal_block(block);
        }
    }

    /// Fall through from step `index` to the next step's block.
    fn fall_through(&mut self, index: usize) {
        let next = self.ensure_block(index + 1);
        self.builder.ins().jump(next, &[]);
    }

    /// End the current block with a branch on `cond` (0/1, any int width):
    /// to `target_block` when `jump_when` is true, else to `next`.
    fn cond_jump(&mut self, cond: ClifValue, jump_when: bool, target_block: Block, next: usize) {
        let next_block = self.ensure_block(next);
        let cond = self.builder.ins().icmp_imm_u(IntCC::NotEqual, cond, 0);
        if jump_when {
            self.builder
                .ins()
                .brif(cond, target_block, &[], next_block, &[]);
        } else {
            self.builder
                .ins()
                .brif(cond, next_block, &[], target_block, &[]);
        }
    }

    /// `cond_jump` for an already-I8 condition (an `fcmp`/`icmp` result) — no
    /// normalization needed, unlike the wide 0/1 forms `cond_jump` accepts.
    fn cond_jump_i8(&mut self, cond: ClifValue, jump_when: bool, target_block: Block, next: usize) {
        let next_block = self.ensure_block(next);
        if jump_when {
            self.builder
                .ins()
                .brif(cond, target_block, &[], next_block, &[]);
        } else {
            self.builder
                .ins()
                .brif(cond, next_block, &[], target_block, &[]);
        }
    }

    fn emit_all(&mut self, body: &CompiledBody) -> Result<(), Unsupported> {
        let n = body.steps.len();
        self.blocks = vec![None; n + 1];
        self.back_targets.clear();
        self.probe_suppressed.clear();
        let mut head_body_starts = HashSet::new();
        let mut back_edge_count: std::collections::HashMap<usize, usize> =
            std::collections::HashMap::new();
        for (index, step) in body.steps.iter().enumerate() {
            if let Step::FastLoopHead { body_start, .. } = step {
                head_body_starts.insert(*body_start);
            }
            for target in step_targets(step) {
                if target < index {
                    *back_edge_count.entry(target).or_default() += 1;
                    self.back_targets.insert(target);
                }
            }
        }
        // Slice C: a `FastLoopHead`'s own block polls the safepoint every
        // iteration, so its body-start block (when the head is its SOLE back
        // edge) does not need a second poll — the certified accumulator loop
        // would otherwise carry two probes per iteration.
        for body_start in head_body_starts {
            if back_edge_count.get(&body_start) == Some(&1) {
                self.probe_suppressed.insert(body_start);
            }
        }
        // Cut 55: the control-transfer dispatch can jump to ANY dispatch
        // target at runtime — including a forward one (a step's own
        // pending-error dispatch targets its own catch start, and the
        // catch/finally blocks are reached only through the dispatches).
        // Their blocks must stay unsealed until `seal_all_blocks`, or a
        // later dispatch branch hits the sealed-block assertion.
        for target in &self.dispatch_targets {
            self.back_targets.insert(*target);
        }
        // Cut 46: a body with a self-tail-call needs a re-entry block the
        // back edge can jump to — cranelift forbids jumping to the
        // function's ENTRY block, so the entry binds the parameters and
        // falls into a re-entry block that seeds the per-run variables
        // (the working-stack base, the loop counter, the accumulator) and
        // enters step 0. A fresh body run through either path starts from
        // exactly the entry state.
        let has_self_tail_call = body.steps.iter().any(|step| {
            matches!(
                step,
                Step::TailCallSelf { .. }
                    | Step::TailCallSelfCheck { .. }
                    | Step::TailCallSelfVector
                    | Step::TailCallSelfCheckVector
            )
        });
        if has_self_tail_call || self.has_suspension {
            // The function's ENTRY block is the first block to receive an
            // instruction; it binds the parameters and falls into the
            // re-entry block (a self-tail-call back edge) or the resume
            // dispatch (a suspension). (Cranelift forbids jumping to the
            // entry block, so the self-tail-call back edge targets the
            // re-entry block instead.)
            let entry = self.builder.create_block();
            self.builder.append_block_params_for_function_params(entry);
            self.builder.switch_to_block(entry);
            let params = self.builder.block_params(entry).to_vec();
            self.builder.def_var(self.frame_var, params[0]);
            self.builder.def_var(self.base_var, params[1]);
            // The entry sp is the region base, so the entry offset is 0.
            let zero = self.builder.ins().iconst(types::I64, 0);
            self.builder.def_var(self.entry_sp_var, zero);
            self.builder.def_var(self.vm_var, params[2]);
            let step0 = self.builder.create_block();
            self.blocks[0] = Some(step0);
            if self.has_suspension {
                // The resume dispatch (Cut 58): the ctx's `resume_kind`
                // picks the path — 0 (normal) jumps to the continuation
                // block (`resume_ip`, compared against the body's static
                // suspension targets; 0 = a fresh run); 1/2 (throw/return)
                // route through the control machinery with the resume value
                // (the `dispatch_targets` compare chain) — mirroring
                // `vm.run`/`vm.run_abrupt` for a resumed generator/async
                // body.
                let vm = self.vm();
                let kind = self.builder.ins().load(
                    types::I8,
                    MemFlagsData::new(),
                    vm,
                    Offset32::new(std::mem::offset_of!(JitCallContext, resume_kind) as i32),
                );
                let kind64 = self.builder.ins().uextend(types::I64, kind);
                let normal_block = self.builder.create_block();
                let mach_block = self.builder.create_block();
                let is_normal = self.builder.ins().icmp_imm_u(IntCC::Equal, kind64, 0);
                self.builder
                    .ins()
                    .brif(is_normal, normal_block, &[], mach_block, &[]);
                // The machinery paths: restore the sp, then run the
                // throw/return transfer with the resume value.
                let throw_block = self.builder.create_block();
                let return_block = self.builder.create_block();
                self.builder.switch_to_block(mach_block);
                let is_throw = self.builder.ins().icmp_imm_u(IntCC::Equal, kind64, 1);
                self.builder
                    .ins()
                    .brif(is_throw, throw_block, &[], return_block, &[]);
                self.builder.switch_to_block(throw_block);
                self.emit_resume_abrupt(Helper::ThrowControl)?;
                self.builder.switch_to_block(return_block);
                self.emit_resume_abrupt(Helper::ReturnControl)?;
                // The normal path: a fresh run (resume_ip 0) seeds the
                // per-run variables from the stack parameter and enters step
                // 0; a resume uses the restored working region and jumps to
                // the continuation block.
                let fresh_block = self.builder.create_block();
                let resume_block = self.builder.create_block();
                self.builder.switch_to_block(normal_block);
                let resume_ip = self.builder.ins().load(
                    types::I64,
                    MemFlagsData::new(),
                    vm,
                    Offset32::new(std::mem::offset_of!(JitCallContext, resume_ip) as i32),
                );
                let is_fresh = self.builder.ins().icmp_imm_u(IntCC::Equal, resume_ip, 0);
                self.builder
                    .ins()
                    .brif(is_fresh, fresh_block, &[], resume_block, &[]);
                self.builder.switch_to_block(fresh_block);
                let fresh_sp = self.builder.use_var(self.entry_sp_var);
                let base = self.builder.use_var(self.base_var);
                let fresh_sp = self.builder.ins().iadd(base, fresh_sp);
                self.builder.def_var(self.sp_var, fresh_sp);
                let zero = self.builder.ins().f64const(0.0);
                self.builder.def_var(self.counter_var, zero);
                let undef = self.builder.ins().iconst(types::I64, self.undef_bits);
                self.builder.def_var(self.acc_var, undef);
                self.builder.ins().jump(step0, &[]);
                self.builder.seal_block(fresh_block);
                // The resume chain: sp = ctx.resume_sp; compare resume_ip
                // against each static suspension target and jump to its
                // block (a target outside the set returns undefined
                // defensively — the driver only resumes at a continuation).
                self.builder.switch_to_block(resume_block);
                let resume_sp = self.builder.ins().load(
                    types::I64,
                    MemFlagsData::new(),
                    vm,
                    Offset32::new(std::mem::offset_of!(JitCallContext, resume_sp) as i32),
                );
                self.builder.def_var(self.sp_var, resume_sp);
                let zero = self.builder.ins().f64const(0.0);
                self.builder.def_var(self.counter_var, zero);
                let undef = self.builder.ins().iconst(types::I64, self.undef_bits);
                self.builder.def_var(self.acc_var, undef);
                self.emit_resume_chain(resume_ip);
                self.builder.seal_block(resume_block);
                self.builder.seal_block(normal_block);
                self.builder.seal_block(mach_block);
                self.builder.seal_block(throw_block);
                self.builder.seal_block(return_block);
                self.builder.seal_block(entry);
            } else if has_self_tail_call {
                let reentry = self.builder.create_block();
                self.reentry_block = Some(reentry);
                self.builder.ins().jump(reentry, &[]);
                self.builder.seal_block(entry);
                self.builder.switch_to_block(reentry);
                let fresh_sp = self.builder.use_var(self.entry_sp_var);
                let base = self.builder.use_var(self.base_var);
                let fresh_sp = self.builder.ins().iadd(base, fresh_sp);
                self.builder.def_var(self.sp_var, fresh_sp);
                let zero = self.builder.ins().f64const(0.0);
                self.builder.def_var(self.counter_var, zero);
                let undef = self.builder.ins().iconst(types::I64, self.undef_bits);
                self.builder.def_var(self.acc_var, undef);
                self.builder.ins().jump(step0, &[]);
            }
            // Step 0's block is a plain block here (the entry above carries
            // the parameters); it must not be sealed until `seal_all_blocks`
            // because the fresh/re-entry path and (for a self-tail-call) the
            // back edge reach it later.
            self.builder.switch_to_block(step0);
        } else {
            // The common path: bind the parameters and seed the scratch
            // variables directly in the entry block, so a malformed body can
            // never read an undefined variable (the compiler only emits
            // counter/acc uses inside counter loops / register bodies).
            self.visit(0);
            let zero = self.builder.ins().f64const(0.0);
            self.builder.def_var(self.counter_var, zero);
            let undef = self.builder.ins().iconst(types::I64, self.undef_bits);
            self.builder.def_var(self.acc_var, undef);
        }
        for (index, step) in body.steps.iter().enumerate() {
            if index > 0 {
                self.visit(index);
            }
            self.emit_step(index, step)?;
        }
        // Past-the-end block: a body that falls off completes `Empty`, which
        // leaf callers observe as `undefined`. An empty body's step-0 block
        // already carries the seeded variables — re-visiting it would trip
        // Cranelift's "fill your block before switching" debug assert (the
        // block is no longer pristine but has no terminator yet).
        if n > 0 {
            self.visit(n);
        }
        let undef = self.builder.ins().iconst(types::I64, self.undef_bits);
        self.builder.ins().return_(&[undef]);
        Ok(())
    }

    // ----- value stack and frame -----

    fn push(&mut self, value: ClifValue) {
        let sp = self.builder.use_var(self.sp_var);
        self.builder
            .ins()
            .store(MemFlagsData::new(), value, sp, Offset32::new(0));
        let next = self.builder.ins().iadd_imm_s(sp, 8);
        self.builder.def_var(self.sp_var, next);
    }

    fn pop(&mut self) -> ClifValue {
        let sp = self.builder.use_var(self.sp_var);
        let prev = self.builder.ins().iadd_imm_s(sp, -8);
        self.builder.def_var(self.sp_var, prev);
        self.builder
            .ins()
            .load(types::I64, MemFlagsData::new(), prev, Offset32::new(0))
    }

    /// Peek the top of the stack without popping.
    fn top(&mut self) -> ClifValue {
        let sp = self.builder.use_var(self.sp_var);
        let top = self.builder.ins().iadd_imm_s(sp, -8);
        self.builder
            .ins()
            .load(types::I64, MemFlagsData::new(), top, Offset32::new(0))
    }

    fn dup(&mut self) {
        let sp = self.builder.use_var(self.sp_var);
        let top = self.builder.ins().iadd_imm_s(sp, -8);
        let value = self
            .builder
            .ins()
            .load(types::I64, MemFlagsData::new(), top, Offset32::new(0));
        self.builder
            .ins()
            .store(MemFlagsData::new(), value, sp, Offset32::new(0));
        let next = self.builder.ins().iadd_imm_s(sp, 8);
        self.builder.def_var(self.sp_var, next);
    }

    /// Convert an absolute working-region pointer to an offset from the region
    /// base (C0a-i: the region model is base+offset so a region that moves can
    /// be re-based with one add; see `.notes/archive/perf/call-frame-plan.md`).
    fn stack_offset(&mut self, ptr: ClifValue) -> ClifValue {
        let base = self.builder.use_var(self.base_var);
        self.builder.ins().isub(ptr, base)
    }

    /// Set `sp_var` to `base + offset` — the inverse of [`Self::stack_offset`].
    fn set_sp_offset(&mut self, offset: ClifValue) {
        let base = self.builder.use_var(self.base_var);
        let sp = self.builder.ins().iadd(base, offset);
        self.builder.def_var(self.sp_var, sp);
    }

    /// The interned "length" atom, cached once: the typed-array length probe
    /// applies to `GetMemberName` sites whose name is exactly `length` (the
    /// interpreter's fast path uses the same atom).
    fn length_atom() -> crux::AtomId {
        use std::sync::OnceLock;
        static LENGTH: OnceLock<crux::AtomId> = OnceLock::new();
        *LENGTH.get_or_init(|| crux::string::intern_utf8("length"))
    }

    /// The Cut 38 member-value cell probe, shared by the step path's
    /// `GetMemberName` and the register body's `GetMemberName`/
    /// `GetMemberNameLocal` (the fast-loop shape): check `object` is a
    /// plain Object value, extract the box address, read its LIVE
    /// id/generation, and probe the direct-mapped value cell (recorded by
    /// the interpreter's own-property reads, including the map path) — a
    /// hit serves the cached value with no `get_member_name` helper call.
    /// Function receivers, primitives (boxing), proxies, accessors, and
    /// prototype-chain reads miss to the helper, which re-resolves and
    /// repopulates the cell for the next read. The probe's merge block is
    /// sealed and current on return.
    fn emit_member_cell_read(
        &mut self,
        object: ClifValue,
        name: crux::AtomId,
    ) -> Result<ClifValue, Unsupported> {
        self.emit_member_cell_probe(object, name, None)
    }

    /// A named member read: the own-data value cell, then the identity-keyed
    /// prototype-chain cell (a warm one-link prototype resolution), then
    /// `get_member_name` — which re-fills both cells, so the first read of a
    /// site pays for the rest. Every lane (the `Step` and both register-body
    /// `LeafOp` forms) goes through here: the register lane is where a hot
    /// `s += o.m` lives, so leaving it on the old two-step path kept the
    /// dominant prototype read on the helper.
    fn emit_member_read_chained(
        &mut self,
        object: ClifValue,
        name: crux::AtomId,
    ) -> Result<ClifValue, Unsupported> {
        if !chain_probe_enabled() {
            return self.emit_member_cell_read(object, name);
        }
        let chain = self.builder.create_block();
        let value = self.emit_member_cell_probe(object, name, Some(chain))?;
        let result = self.builder.declare_var(types::I64);
        self.builder.def_var(result, value);
        let helper = self.builder.create_block();
        let join = self.builder.create_block();
        self.builder.ins().jump(join, &[]);
        self.builder.switch_to_block(chain);
        self.builder.seal_block(chain);
        let chained = self.emit_chain_cell_probe(object, name, helper)?;
        self.builder.def_var(result, chained);
        self.builder.ins().jump(join, &[]);
        self.builder.switch_to_block(helper);
        self.builder.seal_block(helper);
        let name_imm = self.builder.ins().iconst(types::I64, name as i64);
        let res = self.call_slow(
            self.sig_get_name,
            Helper::GetMemberName,
            &[object, name_imm],
        )?;
        self.builder.def_var(result, res);
        self.builder.ins().jump(join, &[]);
        self.builder.switch_to_block(join);
        self.builder.seal_block(join);
        Ok(self.builder.use_var(result))
    }

    /// As `emit_member_cell_read`, but a probe miss branches to `miss`
    /// (caller-owned, left unsealed) instead of emitting the full
    /// `get_member_name` fallback — the LICM guard takes the general loop on a
    /// miss. The probe's own merge block is sealed and current on return.
    fn emit_member_cell_probe(
        &mut self,
        object: ClifValue,
        name: crux::AtomId,
        miss: Option<Block>,
    ) -> Result<ClifValue, Unsupported> {
        let name_imm = self.builder.ins().iconst(types::I64, name as i64);
        let ctx = self.vm();
        let cells = self.builder.ins().load(
            types::I64,
            MemFlagsData::new(),
            ctx,
            Offset32::new(std::mem::offset_of!(JitCallContext, member_value_cells) as i32),
        );
        let value_var = self.builder.declare_var(types::I64);
        let probe = self.builder.create_block();
        let slow = match miss {
            Some(block) => block,
            None => self.builder.create_block(),
        };
        let merge = self.builder.create_block();
        let shape = self.builder.create_block();
        let map_present = self.builder.create_block();
        let field = self.builder.create_block();
        let field_hit = self.builder.create_block();
        let map_hit = self.builder.create_block();
        let overflow = self.builder.create_block();
        // The length read: only the `length` atom needs this. The dense-Array
        // probe and the machine typed-array read (gap-close M6) both serve
        // `length` straight from the slots with no helper call; the exact FFI
        // probe covers every other IntegerIndexed receiver (the shadowed/
        // auto/detached/resizable shapes) as a last resort, and answers the
        // canonical-NaN sentinel for a receiver that is neither. A hit serves
        // the value with no `get_member_name` call (the interpreter's
        // `get_member_name` fast path serves the same slots length, gated on
        // the own-`length` shadow — the probes are exact for the same
        // receivers). Any other receiver falls into the member-cell probe
        // below.
        if name == Self::length_atom() {
            // The machine typed-array read (M6) first; its misses land on the
            // DENSE probe below, NOT the FFI helper. A plain Array's `length`
            // (the ubiquitous `i < a.length` loop bound) is then served from
            // the slots with no helper call — routing straight to the helper
            // would make every array-length read pay a `typed_array_length`
            // round trip only to be told it is not a typed array. The exact
            // FFI probe (which also covers the receivers whose `typed_array`
            // mirror an own-`length` define cleared, and the auto/detached/
            // resizable shapes the machine gate declines) is the last resort,
            // after the dense probe has missed too.
            let len_miss = self.builder.create_block();
            self.emit_typed_array_length_inline(object, value_var, len_miss, merge)?;
            // A dense Array's `length` is the slots cell, read straight from
            // the box: the member-value cell cannot serve it because the
            // compiled dense append bumps the generation on every store, so
            // the cell misses each read. A non-Array object falls through to
            // the FFI probe, then to the shared tag check / member-cell probe.
            let ffi = self.builder.create_block();
            let after = self.builder.create_block();
            let array_probe = self.builder.create_block();
            let array_hit = self.builder.create_block();
            self.builder.switch_to_block(len_miss);
            // A String receiver's `length` is an own virtual property served
            // from the box by the narrow helper; check that tag before the
            // integer-indexed path, which would only answer its sentinel.
            if crate::string_length_fast_enabled() {
                let is_str = self.is_string(object);
                let str_hit = self.builder.create_block();
                let not_str = self.builder.create_block();
                self.builder.ins().brif(is_str, str_hit, &[], not_str, &[]);
                self.builder.seal_block(str_hit);
                self.builder.switch_to_block(str_hit);
                // A leaf string reads its length inline from the frozen box
                // layout; ropes and sliced views take the narrow helper.
                let helper = self.builder.create_block();
                let hit = crate::string_length::emit_string_length_inline(
                    &mut self.builder,
                    object,
                    helper,
                );
                self.builder.switch_to_block(hit);
                let len = self.builder.block_params(hit)[0];
                self.builder.def_var(value_var, len);
                self.builder.ins().jump(merge, &[]);
                self.builder.seal_block(helper);
                self.builder.switch_to_block(helper);
                let len = self.emit_raw_call(self.sig_bool, Helper::StringLength, &[object])?;
                self.builder.def_var(value_var, len);
                self.builder.ins().jump(merge, &[]);
                self.builder.seal_block(not_str);
                self.builder.switch_to_block(not_str);
            }
            // A non-Object receiver can never be IntegerIndexed, so the FFI
            // probe would answer its sentinel unconditionally — skip it.
            let plain = crate::cells::is_plain_object(&mut self.builder, object);
            self.builder.ins().brif(plain, array_probe, &[], after, &[]);
            self.builder.seal_block(len_miss);
            self.builder.switch_to_block(array_probe);
            let obj_ptr = crate::cells::object_data_ptr(&mut self.builder, object);
            let slots = self.builder.ins().load(
                types::I64,
                MemFlagsData::new(),
                obj_ptr,
                Offset32::new(std::mem::offset_of!(crux::JsObject, array_dense) as i32),
            );
            let is_array = self.builder.ins().icmp_imm_u(IntCC::NotEqual, slots, 0);
            self.builder.ins().brif(is_array, array_hit, &[], ffi, &[]);
            self.builder.seal_block(array_probe);
            self.builder.switch_to_block(array_hit);
            let slots_ptr = self
                .builder
                .ins()
                .iadd_imm_s(slots, crux::heap::GCBOX_DATA_OFFSET as i64);
            let length = self.builder.ins().load(
                types::F64,
                MemFlagsData::new(),
                slots_ptr,
                Offset32::new(std::mem::offset_of!(crux::object::ArraySlots, length) as i32),
            );
            let length_bits = self
                .builder
                .ins()
                .bitcast(types::I64, MemFlagsData::new(), length);
            self.builder.def_var(value_var, length_bits);
            self.builder.ins().jump(merge, &[]);
            self.builder.seal_block(array_hit);
            // The exact FFI probe: an IntegerIndexed receiver (including the
            // shapes the machine gate declined) answers its slots length;
            // every other receiver answers the canonical-NaN sentinel and
            // falls through to the member-cell probe below.
            self.builder.switch_to_block(ffi);
            let len = self.emit_raw_call(self.sig_bool, Helper::TypedArrayLength, &[object])?;
            let sentinel = self
                .builder
                .ins()
                .iconst(types::I64, TYPED_ARRAY_LENGTH_SENTINEL as i64);
            let hit = self.builder.ins().icmp(IntCC::NotEqual, len, sentinel);
            self.builder.def_var(value_var, len);
            self.builder.ins().brif(hit, merge, &[], after, &[]);
            self.builder.seal_block(ffi);
            self.builder.switch_to_block(after);
            self.builder.seal_block(after);
        }
        // A primitive string's non-index member: `%String.prototype%` is a
        // realm intrinsic, stable for the realm's life (`ToObject` of a string
        // uses the intrinsic, not the reassignable `String.prototype`
        // property), so the shared member-value cell serves every string read
        // with no helper call. The lane hangs off the object test, so a plain
        // object's read pays exactly the probe it paid before. `length` is an
        // own virtual property of the string rather than a prototype one, and
        // the block above already covers it, so this lane excludes it.
        let is_plain_obj = crate::cells::is_plain_object(&mut self.builder, object);
        let fn_gate = self.builder.create_block();
        let fn_ready = self.builder.create_block();
        if name != Self::length_atom() {
            let string = self.builder.create_block();
            self.builder
                .ins()
                .brif(is_plain_obj, probe, &[], string, &[]);
            self.builder.switch_to_block(string);
            let str_probe = self.builder.create_block();
            let is_str = self.is_string(object);
            let proto_bits = self.builder.ins().load(
                types::I64,
                MemFlagsData::new(),
                ctx,
                Offset32::new(std::mem::offset_of!(JitCallContext, string_prototype_bits) as i32),
            );
            let has_proto = self
                .builder
                .ins()
                .icmp_imm_u(IntCC::NotEqual, proto_bits, 0);
            let gate = self.builder.ins().band(is_str, has_proto);
            self.builder.ins().brif(gate, str_probe, &[], fn_gate, &[]);
            self.builder.switch_to_block(str_probe);
            let (cell_value, ok) =
                crate::cells::string_proto_cell(&mut self.builder, ctx, name, name_imm);
            self.builder.def_var(value_var, cell_value);
            self.builder.ins().brif(ok, merge, &[], slow, &[]);
        } else {
            self.builder
                .ins()
                .brif(is_plain_obj, probe, &[], fn_gate, &[]);
        }
        // A Function receiver's own properties live on its object part, the
        // same payload address `object_data_ptr` yields, so the value-cell and
        // shape probes serve them too — once its boilerplate own properties
        // exist (`function_own_props_ready`). Without this a function's own
        // reads (a namespace's static constants, `fn.length`) always paid the
        // full helper.
        self.builder.switch_to_block(fn_gate);
        let is_fn = crate::cells::is_function(&mut self.builder, object);
        self.builder.ins().brif(is_fn, fn_ready, &[], slow, &[]);
        self.builder.seal_block(fn_gate);
        self.builder.switch_to_block(fn_ready);
        let fn_ptr = crate::cells::chain_object_ptr(&mut self.builder, object);
        let ready = crate::cells::function_own_props_ready(&mut self.builder, fn_ptr);
        self.builder.ins().brif(ready, probe, &[], slow, &[]);
        self.builder.seal_block(fn_ready);
        // The probe: the cell's id/name/generation must match the
        // receiver's LIVE id and generation (a mutation anywhere bumps the
        // generation, so a match means the own data property is unchanged
        // since the cell was recorded).
        self.builder.switch_to_block(probe);
        // The payload stores the `GcBox` base; the `JsObject` sits after the box
        // header (`mark` + `size`).
        let ptr = crate::cells::object_data_ptr(&mut self.builder, object);
        let live_id = self.builder.ins().load(
            types::I64,
            MemFlagsData::new(),
            ptr,
            Offset32::new(std::mem::offset_of!(crux::JsObject, id) as i32),
        );
        let live_gen = self.builder.ins().load(
            types::I32,
            MemFlagsData::new(),
            ptr,
            Offset32::new(std::mem::offset_of!(crux::JsObject, generation) as i32),
        );
        let cell =
            crate::cells::member_value_cell_addr(&mut self.builder, cells, live_id, name_imm);
        let cell_value = crate::cells::member_value_cell_value(&mut self.builder, cell);
        let ok =
            crate::cells::member_value_cell_valid(&mut self.builder, cell, live_id, name, live_gen);
        self.builder.def_var(value_var, cell_value);
        self.builder.ins().brif(ok, merge, &[], shape, &[]);
        // The shape read (Slice 1 + 3): on a value-cell miss, a map-pinned
        // key is served by shape. Probe the shared (map id, name) map cells
        // (recorded by the interpreter's own-property reads and fresh
        // stores); on a match an ordinal below `INLINE_FIELDS` reads the
        // receiver's `in_fields` slot at the recorded offset INLINE, and an
        // ordinal at or above it (vector storage — not machine-addressable)
        // reads through the narrow map-slot helper. A map id pins the
        // descriptor layout for every instance of the shape (maps are
        // immutable; a structural change transitions or drops the object off
        // the map), so a hit is valid for ANY object count with no
        // per-object identity or generation — the cycling-object loop stops
        // falling to the full helper on every read. Falls through to the
        // slow path when the object has no map (dictionary mode), the cells
        // do not record the shape, or the inline field is a hole (a
        // boilerplate pre-sized field the body skipped — not an own property,
        // so the prototype chain must be consulted).
        self.builder.switch_to_block(shape);
        let obj_ptr = crate::cells::object_data_ptr(&mut self.builder, object);
        let map_handle = self.builder.ins().load(
            types::I64,
            MemFlagsData::new(),
            obj_ptr,
            Offset32::new(std::mem::offset_of!(crux::JsObject, map) as i32),
        );
        let has_map = self
            .builder
            .ins()
            .icmp_imm_u(IntCC::NotEqual, map_handle, 0);
        self.builder
            .ins()
            .brif(has_map, map_present, &[], slow, &[]);
        self.builder.switch_to_block(map_present);
        let map_data = self
            .builder
            .ins()
            .iadd_imm_s(map_handle, crux::heap::GCBOX_DATA_OFFSET as i64);
        let map_id = self.builder.ins().load(
            types::I64,
            MemFlagsData::new(),
            map_data,
            Offset32::new(crux::map::MAP_ID_OFFSET as i32),
        );
        let map_cells = self.builder.ins().load(
            types::I64,
            MemFlagsData::new(),
            ctx,
            Offset32::new(std::mem::offset_of!(JitCallContext, member_map_cells) as i32),
        );
        let cell_slot = crate::cells::member_map_cell_slot(&mut self.builder, map_id, name_imm);
        let index_bytes = self
            .builder
            .ins()
            .imul_imm_s(cell_slot, std::mem::size_of::<MemberMapCell>() as i64);
        let cell = self.builder.ins().iadd(map_cells, index_bytes);
        let cell_map_id = self.builder.ins().load(
            types::I64,
            MemFlagsData::new(),
            cell,
            Offset32::new(std::mem::offset_of!(MemberMapCell, map_id) as i32),
        );
        let cell_name = self.builder.ins().load(
            types::I32,
            MemFlagsData::new(),
            cell,
            Offset32::new(std::mem::offset_of!(MemberMapCell, name) as i32),
        );
        let field_slot = self.builder.ins().load(
            types::I64,
            MemFlagsData::new(),
            cell,
            Offset32::new(std::mem::offset_of!(MemberMapCell, slot) as i32),
        );
        let map_ok = self.builder.ins().icmp(IntCC::Equal, cell_map_id, map_id);
        let name_ok = self
            .builder
            .ins()
            .icmp_imm_u(IntCC::Equal, cell_name, name as i64);
        let slot_inline = self.builder.ins().icmp_imm_u(
            IntCC::UnsignedLessThan,
            field_slot,
            crux::object::INLINE_FIELDS as i64,
        );
        let described = self.builder.ins().band(map_ok, name_ok);
        self.builder.ins().brif(described, map_hit, &[], slow, &[]);
        // A map-described key: an ordinal below `INLINE_FIELDS` reads the
        // in-object field inline; an ordinal at or above it (vector storage —
        // not machine-addressable without the backing store) reads through
        // the narrow map-slot helper, which the shape gate has already
        // validated (no full-Get re-derivation).
        self.builder.switch_to_block(map_hit);
        self.builder
            .ins()
            .brif(slot_inline, field, &[], overflow, &[]);
        self.builder.switch_to_block(overflow);
        let slot_res = self.call_slow(
            self.sig_set_name,
            Helper::GetMemberMapSlot,
            &[object, name_imm, field_slot],
        )?;
        self.builder.def_var(value_var, slot_res);
        self.builder.ins().jump(merge, &[]);
        self.builder.switch_to_block(field);
        let field_bytes = self.builder.ins().ishl_imm_u(field_slot, 3);
        let field_base = self.builder.ins().iadd_imm_s(
            obj_ptr,
            std::mem::offset_of!(crux::JsObject, in_fields) as i64,
        );
        let field_addr = self.builder.ins().iadd(field_base, field_bytes);
        let value_bits = self.builder.ins().load(
            types::I64,
            MemFlagsData::new(),
            field_addr,
            Offset32::new(0),
        );
        let is_hole = self.builder.ins().icmp_imm_u(
            IntCC::Equal,
            value_bits,
            crux::value::UNINITIALIZED_BITS as i64,
        );
        self.builder.ins().brif(is_hole, slow, &[], field_hit, &[]);
        self.builder.switch_to_block(field_hit);
        self.builder.def_var(value_var, value_bits);
        self.builder.ins().jump(merge, &[]);
        // The slow path (only when no external miss block was given): the
        // full Get, which also re-resolves and repopulates the cell for the
        // next read.
        if miss.is_none() {
            self.builder.switch_to_block(slow);
            let res = self.call_slow(
                self.sig_get_name,
                Helper::GetMemberName,
                &[object, name_imm],
            )?;
            self.builder.def_var(value_var, res);
            self.builder.ins().jump(merge, &[]);
        }
        self.builder.seal_block(merge);
        self.builder.switch_to_block(merge);
        Ok(self.builder.use_var(value_var))
    }

    /// The identity-keyed prototype-chain probe: a `Step::GetMemberName` whose
    /// receiver has a warm `MemberChainCell` for this name reads the found
    /// prototype's value with no helper call. The interpreter's chain cache
    /// records `(receiver id, generation, link count, the found link's
    /// id/generation)`; the value itself is deliberately NOT cached — it is
    /// re-read from the found link's member value cell, which every warm store
    /// fronts and every structural change invalidates.
    ///
    /// Only the ONE-link shape is served here, which is what reading a
    /// prototype data property (`o.m`) produces; a two-link resolution takes
    /// the helper. Every check mirrors `Vm::chain_cell_read`, and any mismatch
    /// branches to `miss` (caller-owned, left unsealed), so the helper is the
    /// answer whenever this probe cannot prove the same one.
    fn emit_chain_cell_probe(
        &mut self,
        object: ClifValue,
        name: crux::AtomId,
        miss: Block,
    ) -> Result<ClifValue, Unsupported> {
        let name_imm = self.builder.ins().iconst(types::I64, name as i64);
        let ctx = self.vm();
        let value_var = self.builder.declare_var(types::I64);
        let merge = self.builder.create_block();

        let fn_gate = self.builder.create_block();
        let fn_entry = self.builder.create_block();
        // A FUNCTION receiver is served too: `f.apply`/`f.call` is the shape
        // (`Vm::chain_object` keys those resolutions by the function's OBJECT
        // PART). The pointer is a block parameter so the object edge passes its
        // own through the branch; the function box's payload IS its object part
        // (`Function` puts its `JsObject` first), so both edges pass the same
        // address and no field load sits on the read path.
        let gated = self.builder.create_block();
        self.builder.append_block_param(gated, types::I64);
        let obj_ptr_direct = crate::cells::object_data_ptr(&mut self.builder, object);
        let obj_ok = crate::cells::is_plain_object(&mut self.builder, object);
        self.builder
            .ins()
            .brif(obj_ok, gated, &[obj_ptr_direct.into()], fn_gate, &[]);
        self.builder.switch_to_block(fn_gate);
        self.builder.seal_block(fn_gate);
        let fn_ok = crate::cells::is_function(&mut self.builder, object);
        self.builder.ins().brif(fn_ok, fn_entry, &[], miss, &[]);
        self.builder.switch_to_block(fn_entry);
        self.builder.seal_block(fn_entry);
        let fn_ptr = crate::cells::chain_object_ptr(&mut self.builder, object);
        // A deferred function has no own `length`/`name` yet, so a chain
        // resolution recorded for it would answer the prototype's (e.g.
        // `Function.prototype.name`). Decline; the helper materializes first.
        let ready = crate::cells::function_own_props_ready(&mut self.builder, fn_ptr);
        self.builder
            .ins()
            .brif(ready, gated, &[fn_ptr.into()], miss, &[]);
        self.builder.switch_to_block(gated);
        self.builder.seal_block(gated);
        let ptr = self.builder.block_params(gated)[0];
        // A dense Array or a TypedArray bumps its generation on every element
        // write, so the identity cell can never validate for it (its reads
        // decline in the interpreter through the Array-specific escape this
        // probe does not model). Decline BEFORE the cell probe: paying the
        // hash and the cell touch only to fail on the generation measured
        // `push_pop`/`array_at`/`array_indexof` 45-90% slower.
        let dense = self.builder.ins().load(
            types::I64,
            MemFlagsData::new(),
            ptr,
            Offset32::new(std::mem::offset_of!(crux::JsObject, array_dense) as i32),
        );
        let typed = self.builder.ins().load(
            types::I64,
            MemFlagsData::new(),
            ptr,
            Offset32::new(std::mem::offset_of!(crux::JsObject, typed_array) as i32),
        );
        let exotic = self.builder.ins().bor(dense, typed);
        let plain_receiver = self.builder.ins().icmp_imm_u(IntCC::Equal, exotic, 0);
        let named_version = self.builder.ins().load(
            types::I32,
            MemFlagsData::new(),
            ptr,
            Offset32::new(std::mem::offset_of!(crux::JsObject, named_version) as i32),
        );
        // A dense Array or a TypedArray skips the IDENTITY probe (its generation
        // churns on every element write, so a cell can never validate) and goes
        // straight to the map-keyed arm below, which is what serves its method
        // reads. The identity probe's hash and cell touch are what the skip
        // avoids.
        let indexed = self.builder.create_block();
        let map_gate = self.builder.create_block();
        let map_cell = self.builder.create_block();
        let map_keyed = self.builder.create_block();
        self.builder
            .ins()
            .brif(plain_receiver, indexed, &[], map_gate, &[]);
        self.builder.switch_to_block(indexed);
        self.builder.seal_block(indexed);
        let receiver_id = self.builder.ins().load(
            types::I64,
            MemFlagsData::new(),
            ptr,
            Offset32::new(std::mem::offset_of!(crux::JsObject, id) as i32),
        );
        let receiver_gen = self.builder.ins().load(
            types::I32,
            MemFlagsData::new(),
            ptr,
            Offset32::new(std::mem::offset_of!(crux::JsObject, generation) as i32),
        );
        let chains = self.builder.ins().load(
            types::I64,
            MemFlagsData::new(),
            ctx,
            Offset32::new(std::mem::offset_of!(JitCallContext, member_chain_cells) as i32),
        );
        let cell =
            crate::cells::member_chain_cell_addr(&mut self.builder, chains, receiver_id, name_imm);
        let cell_id = self.builder.ins().load(
            types::I64,
            MemFlagsData::new(),
            cell,
            Offset32::new(std::mem::offset_of!(MemberChainCell, id) as i32),
        );
        let cell_name = self.builder.ins().load(
            types::I32,
            MemFlagsData::new(),
            cell,
            Offset32::new(std::mem::offset_of!(MemberChainCell, name) as i32),
        );
        let cell_gen = self.builder.ins().load(
            types::I32,
            MemFlagsData::new(),
            cell,
            Offset32::new(std::mem::offset_of!(MemberChainCell, generation) as i32),
        );
        let cell_count = self.builder.ins().load(
            types::I8,
            MemFlagsData::new(),
            cell,
            Offset32::new(std::mem::offset_of!(MemberChainCell, link_count) as i32),
        );
        let cell_name = self.builder.ins().uextend(types::I64, cell_name);
        let id_ok = self.builder.ins().icmp(IntCC::Equal, cell_id, receiver_id);
        let name_ok = self.builder.ins().icmp(IntCC::Equal, cell_name, name_imm);
        // The generation match is the cheap proof that no own `name` appeared
        // since the resolution was recorded — but an internal-slot mutation
        // (Set.add, Map.set) bumps it without touching any named property, so
        // a receiver that has NEVER gained or lost a string-keyed own property
        // (`named_version == 0`) needs no generation check at all. This is the
        // Array escape (`chain_shadow_free_without_generation`) in the form the
        // machine can read.
        let gen_ok = self
            .builder
            .ins()
            .icmp(IntCC::Equal, cell_gen, receiver_gen);
        let shadow_free = self
            .builder
            .ins()
            .icmp_imm_u(IntCC::Equal, named_version, 0);
        let gen_ok = self.builder.ins().bor(gen_ok, shadow_free);
        let count_ok = self.builder.ins().icmp_imm_u(IntCC::Equal, cell_count, 1);
        let ok = self.builder.ins().band(id_ok, name_ok);
        let ok = self.builder.ins().band(ok, gen_ok);
        let ok = self.builder.ins().band(ok, count_ok);
        let walk = self.builder.create_block();
        self.builder.append_block_param(walk, types::I64);
        // The MAP-keyed cell: one resolution shared by every receiver of a
        // shape. It is the only cell a per-iteration-fresh receiver or a dense
        // Array can use, and its soundness rests on the receiver owning no
        // `name`, proven structurally rather than scanned — the cell exists
        // only for a name the receiver's map does NOT describe
        // (`resolve_chain_cell`'s `map.find(..).is_none()` guard), so `name`
        // could only be a vector-only own key, which neither shape below can
        // hold:
        //
        // - `props_deferred`: the vector is empty and every own key is a map
        //   descriptor (a boilerplate-presized instance, an object literal). It
        //   also implies Ordinary — `define_fresh` refuses every other kind —
        //   so no exotic can reach this arm.
        // - a dense Array whose vector holds at most the creation's `length`
        //   entry and whose `named_version` is still 0: no string-keyed define
        //   or delete has happened since (an array-length write is in place and
        //   does not advance it). A spilled array clears `array_dense` and
        //   declines.
        self.builder
            .ins()
            .brif(ok, walk, &[cell.into()], map_gate, &[]);
        self.builder.switch_to_block(map_gate);
        self.builder.seal_block(map_gate);
        let deferred = self.builder.ins().load(
            types::I8,
            MemFlagsData::new(),
            ptr,
            Offset32::new(std::mem::offset_of!(crux::JsObject, props_deferred) as i32),
        );
        let deferred_ok = self.builder.ins().icmp_imm_u(IntCC::NotEqual, deferred, 0);
        let dense_ok = self.builder.ins().icmp_imm_u(IntCC::NotEqual, dense, 0);
        let own_len = self.builder.ins().load(
            types::I32,
            MemFlagsData::new(),
            ptr,
            Offset32::new(crux::object::PROPS_LEN_OFFSET as i32),
        );
        let vector_short =
            self.builder
                .ins()
                .icmp_imm_u(IntCC::UnsignedLessThanOrEqual, own_len, 1);
        let no_named = self
            .builder
            .ins()
            .icmp_imm_u(IntCC::Equal, named_version, 0);
        let array_ok = self.builder.ins().band(dense_ok, vector_short);
        let array_ok = self.builder.ins().band(array_ok, no_named);
        let own_free = self.builder.ins().bor(deferred_ok, array_ok);
        self.builder.ins().brif(own_free, map_cell, &[], miss, &[]);
        self.builder.switch_to_block(map_cell);
        self.builder.seal_block(map_cell);
        let map_handle = self.builder.ins().load(
            types::I64,
            MemFlagsData::new(),
            ptr,
            Offset32::new(std::mem::offset_of!(crux::JsObject, map) as i32),
        );
        let has_map = self
            .builder
            .ins()
            .icmp_imm_u(IntCC::NotEqual, map_handle, 0);
        self.builder.ins().brif(has_map, map_keyed, &[], miss, &[]);
        self.builder.switch_to_block(map_keyed);
        self.builder.seal_block(map_keyed);
        let map_data = self
            .builder
            .ins()
            .iadd_imm_s(map_handle, crux::heap::GCBOX_DATA_OFFSET as i64);
        let map_id = self.builder.ins().load(
            types::I64,
            MemFlagsData::new(),
            map_data,
            Offset32::new(crux::map::MAP_ID_OFFSET as i32),
        );
        let map_cells = self.builder.ins().load(
            types::I64,
            MemFlagsData::new(),
            ctx,
            Offset32::new(std::mem::offset_of!(JitCallContext, member_chain_map_cells) as i32),
        );
        let map_cell_ptr = crate::cells::member_chain_map_cell_addr(
            &mut self.builder,
            map_cells,
            map_id,
            name_imm,
        );
        let map_cell_id = self.builder.ins().load(
            types::I64,
            MemFlagsData::new(),
            map_cell_ptr,
            Offset32::new(std::mem::offset_of!(MemberChainCell, id) as i32),
        );
        let map_cell_name = self.builder.ins().load(
            types::I32,
            MemFlagsData::new(),
            map_cell_ptr,
            Offset32::new(std::mem::offset_of!(MemberChainCell, name) as i32),
        );
        let map_cell_count = self.builder.ins().load(
            types::I8,
            MemFlagsData::new(),
            map_cell_ptr,
            Offset32::new(std::mem::offset_of!(MemberChainCell, link_count) as i32),
        );
        let map_cell_name = self.builder.ins().uextend(types::I64, map_cell_name);
        let map_id_ok = self.builder.ins().icmp(IntCC::Equal, map_cell_id, map_id);
        let map_name_ok = self
            .builder
            .ins()
            .icmp(IntCC::Equal, map_cell_name, name_imm);
        let map_count_ok = self
            .builder
            .ins()
            .icmp_imm_u(IntCC::Equal, map_cell_count, 1);
        let map_ok = self.builder.ins().band(map_id_ok, map_name_ok);
        let map_ok = self.builder.ins().band(map_ok, map_count_ok);
        self.builder
            .ins()
            .brif(map_ok, walk, &[map_cell_ptr.into()], miss, &[]);
        self.builder.switch_to_block(walk);
        self.builder.seal_block(walk);
        let cell = self.builder.block_params(walk)[0];
        let cell_link_id = self.builder.ins().load(
            types::I64,
            MemFlagsData::new(),
            cell,
            Offset32::new(std::mem::offset_of!(MemberChainCell, links) as i32),
        );
        let cell_link_gen = self.builder.ins().load(
            types::I32,
            MemFlagsData::new(),
            cell,
            Offset32::new(std::mem::offset_of!(MemberChainCell, links) as i32 + 8),
        );
        // The first (and only) link: the receiver's [[Prototype]] must still be
        // the object whose own property the cell recorded.
        let proto = self.builder.ins().load(
            types::I64,
            MemFlagsData::new(),
            ptr,
            Offset32::new(std::mem::offset_of!(crux::JsObject, prototype) as i32),
        );
        let has_proto = self.builder.ins().icmp_imm_u(IntCC::NotEqual, proto, 0);
        let link = self.builder.create_block();
        self.builder.ins().brif(has_proto, link, &[], miss, &[]);
        self.builder.switch_to_block(link);
        self.builder.seal_block(link);
        let proto_ptr = self
            .builder
            .ins()
            .iadd_imm_s(proto, crux::heap::GCBOX_DATA_OFFSET as i64);
        let proto_id = self.builder.ins().load(
            types::I64,
            MemFlagsData::new(),
            proto_ptr,
            Offset32::new(std::mem::offset_of!(crux::JsObject, id) as i32),
        );
        let proto_gen = self.builder.ins().load(
            types::I32,
            MemFlagsData::new(),
            proto_ptr,
            Offset32::new(std::mem::offset_of!(crux::JsObject, generation) as i32),
        );
        let link_id_ok = self
            .builder
            .ins()
            .icmp(IntCC::Equal, proto_id, cell_link_id);
        let link_gen_ok = self
            .builder
            .ins()
            .icmp(IntCC::Equal, proto_gen, cell_link_gen);
        let link_ok = self.builder.ins().band(link_id_ok, link_gen_ok);
        let value = self.builder.create_block();
        self.builder.ins().brif(link_ok, value, &[], miss, &[]);
        self.builder.switch_to_block(value);
        self.builder.seal_block(value);
        // The found link's own data value: its member value cell (kept current
        // by every warm store and by every structural bump), else the helper —
        // which re-warms the cell, so a cold cell costs one helper call, not
        // one per read.
        let values = self.builder.ins().load(
            types::I64,
            MemFlagsData::new(),
            ctx,
            Offset32::new(std::mem::offset_of!(JitCallContext, member_value_cells) as i32),
        );
        let vcell =
            crate::cells::member_value_cell_addr(&mut self.builder, values, proto_id, name_imm);
        let v_ok = crate::cells::member_value_cell_valid(
            &mut self.builder,
            vcell,
            proto_id,
            name,
            proto_gen,
        );
        let hit = self.builder.create_block();
        self.builder.ins().brif(v_ok, hit, &[], miss, &[]);
        self.builder.switch_to_block(hit);
        self.builder.seal_block(hit);
        let bits = crate::cells::member_value_cell_value(&mut self.builder, vcell);
        self.builder.def_var(value_var, bits);
        self.builder.ins().jump(merge, &[]);
        self.builder.seal_block(merge);
        self.builder.switch_to_block(merge);
        Ok(self.builder.use_var(value_var))
    }

    /// LICM: whether a value can re-enter user code or throw when coerced. An
    /// object or a function always can (`valueOf`/`toString`). When `strict`,
    /// BigInt and Symbol also count — they are the primitives whose arithmetic
    /// coercion can throw, which matters for a value feeding a hoisted RHS
    /// computed before the loop's test.
    fn emit_value_dangerous(&mut self, value: ClifValue, strict: bool) -> ClifValue {
        let heap = self.builder.ins().band_imm_u(value, crux::TAG_MASK as i64);
        let is_heap = self
            .builder
            .ins()
            .icmp_imm_u(IntCC::Equal, heap, crux::TAG_PREFIX as i64);
        let tag = self.builder.ins().ushr_imm_u(value, 44);
        let tag = self.builder.ins().band_imm_u(tag, 0xF);
        let tag_obj = self
            .builder
            .ins()
            .icmp_imm_u(IntCC::Equal, tag, crux::TAG_OBJECT as i64);
        let tag_fun = self
            .builder
            .ins()
            .icmp_imm_u(IntCC::Equal, tag, crux::TAG_FUNCTION as i64);
        let mut bad = self.builder.ins().bor(tag_obj, tag_fun);
        if strict {
            let tag_big = self
                .builder
                .ins()
                .icmp_imm_u(IntCC::Equal, tag, crux::TAG_BIGINT as i64);
            let tag_sym = self
                .builder
                .ins()
                .icmp_imm_u(IntCC::Equal, tag, crux::TAG_SYMBOL as i64);
            let big_or_sym = self.builder.ins().bor(tag_big, tag_sym);
            bad = self.builder.ins().bor(bad, big_or_sym);
        }
        self.builder.ins().band(is_heap, bad)
    }

    /// The member-store shape gate (Slice 2), shared by the compiled member-
    /// store paths: probe the shared `(map id, name)` map cells — recorded by
    /// the interpreter's own-data reads and every fresh store — and route a
    /// hit to the narrow `set_member_slot` write. A hit pins "the receiver's
    /// CURRENT map describes `name`" (a map id pins the descriptor layout; a
    /// structural change — delete of a mapped key, accessor conversion —
    /// drops or transitions the object off the map), so the property is an
    /// own data property whose writability `set_member_slot` checks
    /// authoritatively (a hit on a non-writable property or a presize hole
    /// falls to the helper's full [[Set]] — correct, just slower). The read
    /// map cells are the reliable shape record for stores: the interpreter's
    /// direct own-data fallback never calls the full [[Set]] that records the
    /// L2 shape WRITE cells, so those stay cold on pure store loops. The
    /// current block is the probe entry; a hit jumps to `hit`, any failure
    /// (no map — dictionary mode, an unrecorded shape) to `miss`. Every probe
    /// block is terminated here; the current block is unspecified on return.
    fn emit_shape_store_probe(
        &mut self,
        object: ClifValue,
        name_imm: ClifValue,
        hit: Block,
        miss: Block,
    ) -> Result<(), Unsupported> {
        let obj_ptr = self
            .builder
            .ins()
            .band_imm_u(object, crux::PAYLOAD_MASK as i64);
        let obj_ptr = self.builder.ins().ishl_imm_u(obj_ptr, 4);
        let obj_ptr = self
            .builder
            .ins()
            .iadd_imm_s(obj_ptr, crux::heap::GCBOX_DATA_OFFSET as i64);
        let map_handle = self.builder.ins().load(
            types::I64,
            MemFlagsData::new(),
            obj_ptr,
            Offset32::new(std::mem::offset_of!(crux::JsObject, map) as i32),
        );
        let has_map = self
            .builder
            .ins()
            .icmp_imm_u(IntCC::NotEqual, map_handle, 0);
        let shape_map = self.builder.create_block();
        self.builder.ins().brif(has_map, shape_map, &[], miss, &[]);
        self.builder.switch_to_block(shape_map);
        let map_data = self
            .builder
            .ins()
            .iadd_imm_s(map_handle, crux::heap::GCBOX_DATA_OFFSET as i64);
        let map_id = self.builder.ins().load(
            types::I64,
            MemFlagsData::new(),
            map_data,
            Offset32::new(crux::map::MAP_ID_OFFSET as i32),
        );
        let ctx = self.vm();
        let cells = self.builder.ins().load(
            types::I64,
            MemFlagsData::new(),
            ctx,
            Offset32::new(std::mem::offset_of!(JitCallContext, member_map_cells) as i32),
        );
        let cell_slot = crate::cells::member_map_cell_slot(&mut self.builder, map_id, name_imm);
        let index_bytes = self
            .builder
            .ins()
            .imul_imm_s(cell_slot, std::mem::size_of::<MemberMapCell>() as i64);
        let cell = self.builder.ins().iadd(cells, index_bytes);
        let cell_map_id = self.builder.ins().load(
            types::I64,
            MemFlagsData::new(),
            cell,
            Offset32::new(std::mem::offset_of!(MemberMapCell, map_id) as i32),
        );
        let cell_name = self.builder.ins().load(
            types::I32,
            MemFlagsData::new(),
            cell,
            Offset32::new(std::mem::offset_of!(MemberMapCell, name) as i32),
        );
        let map_ok = self.builder.ins().icmp(IntCC::Equal, cell_map_id, map_id);
        let cell_name = self.builder.ins().uextend(types::I64, cell_name);
        let cell_name_ok = self.builder.ins().icmp(IntCC::Equal, cell_name, name_imm);
        let shape_ok = self.builder.ins().band(map_ok, cell_name_ok);
        self.builder.ins().brif(shape_ok, hit, &[], miss, &[]);
        Ok(())
    }

    /// The compiled plain member-name store (Slice 2), shared by the register
    /// body's `StoreMemberNameLocal` (frame-slot object) and `StoreMemberName`
    /// (accumulator object): an ordinary-object receiver whose member value
    /// cell validates (an own data property at the current generation — the
    /// run's preceding read, or a prior store, warmed it) writes through
    /// `set_member_slot` (no generation bump, no [[Set]] walk). On a
    /// value-cell miss a shape gate (see `emit_shape_store_probe`) routes a
    /// map-described key — any object whose CURRENT map pins it, so no
    /// per-object identity or generation — to the same narrow write, keeping
    /// a store loop whose object working set exceeds the 16-entry value cells
    /// O(1) with no full-helper round trip. A vector-free (deferred) receiver
    /// whose map describes an unwritten presize hole — the fresh-constructor
    /// fill — is served entirely inline (see below): the shape-gate hit,
    /// the field-hole + higher-fields check, then a machine `in_fields`
    /// write with the interpreter's fill generation bump. Every other receiver falls to the
    /// full `SetMemberName` helper (nullish check + assign machinery), which
    /// is also the authoritative fallback when `set_member_slot`'s own
    /// writable check fails (a read-warmed cell never checked it, and a
    /// map-cell hit pins only data-ness, not writability). The store's result
    /// is discarded by the run truncate; the merge block is sealed and
    /// current on return.
    fn emit_validated_member_store(
        &mut self,
        object: ClifValue,
        value: ClifValue,
        name: crux::AtomId,
    ) -> Result<(), Unsupported> {
        let name_imm = self.builder.ins().iconst(types::I64, name as i64);
        let ctx = self.vm();
        // The object-kind gate (mirrors the read probe): the payload must
        // point at an object before the cell probe dereferences it.
        let obj_ok = crate::cells::is_plain_object(&mut self.builder, object);
        let validate = self.builder.create_block();
        let slow = self.builder.create_block();
        let merge = self.builder.create_block();
        let fast = self.builder.create_block();
        let shape = self.builder.create_block();
        let shape_hit = self.builder.create_block();
        self.builder.ins().brif(obj_ok, validate, &[], slow, &[]);
        // The value-cell probe (mirrors `GetMemberName`/the step store): the
        // live id/generation must match the cell the run's read or a prior
        // store warmed on an own data-property write.
        self.builder.switch_to_block(validate);
        let cells = self.builder.ins().load(
            types::I64,
            MemFlagsData::new(),
            ctx,
            Offset32::new(std::mem::offset_of!(JitCallContext, member_value_cells) as i32),
        );
        let ptr = crate::cells::object_data_ptr(&mut self.builder, object);
        let live_id = self.builder.ins().load(
            types::I64,
            MemFlagsData::new(),
            ptr,
            Offset32::new(std::mem::offset_of!(crux::JsObject, id) as i32),
        );
        let live_gen = self.builder.ins().load(
            types::I32,
            MemFlagsData::new(),
            ptr,
            Offset32::new(std::mem::offset_of!(crux::JsObject, generation) as i32),
        );
        let cell =
            crate::cells::member_value_cell_addr(&mut self.builder, cells, live_id, name_imm);
        let ok =
            crate::cells::member_value_cell_valid(&mut self.builder, cell, live_id, name, live_gen);
        let deferred = self.builder.create_block();
        self.builder.ins().brif(ok, deferred, &[], shape, &[]);
        // The value-cell hit: a vector-free (Option-3) receiver takes the
        // inline field store (the write the read just warmed, but the
        // descriptor-resolving helper would otherwise still charge); every
        // other receiver keeps the narrow `set_member_slot` helper.
        self.builder.switch_to_block(deferred);
        self.emit_deferred_inline_store(object, name_imm, value, name, fast, merge)?;
        // The shape store: on a value-cell miss (a working set larger than
        // the cell), a map-described key is gated by the shared (map id,
        // name) cells; the vector-free field store is then served inline (see
        // `emit_deferred_field_store`), and every other shape falls to the
        // narrow `set_member_slot` write (`set_member_slot`'s own writable
        // check stays the authoritative backstop).
        self.builder.switch_to_block(shape);
        self.emit_shape_store_probe(object, name_imm, shape_hit, slow)?;
        self.builder.switch_to_block(shape_hit);
        self.emit_deferred_field_store(object, name_imm, value, name, fast, merge)?;
        // The fast path: the helper writes the property vector in place and
        // refreshes the cell (no generation bump). The store's result is
        // discarded by the run truncate.
        self.builder.switch_to_block(fast);
        let _stored = self.call_slow(
            self.sig_set_name,
            Helper::SetMemberSlot,
            &[object, name_imm, value],
        )?;
        self.builder.ins().jump(merge, &[]);
        // The slow path: the full member store helper (nullish check +
        // assign machinery).
        self.builder.switch_to_block(slow);
        let _stored = self.call_slow(
            self.sig_set_name,
            Helper::SetMemberName,
            &[object, name_imm, value],
        )?;
        self.builder.ins().jump(merge, &[]);
        self.builder.seal_block(merge);
        self.builder.switch_to_block(merge);
        Ok(())
    }

    /// Whether the GC box at `box_ptr` is young (A2): the `flags` word at the
    /// box's offset 0 has the young bit set. An inline store into a young
    /// container cannot create an old->young edge, so it needs no write
    /// barrier and may stay in machine code.
    fn box_ptr_is_young(&mut self, box_ptr: ClifValue) -> ClifValue {
        let flags =
            self.builder
                .ins()
                .load(types::I32, MemFlagsData::new(), box_ptr, Offset32::new(0));
        let young = self
            .builder
            .ins()
            .band_imm_u(flags, crux::heap::GC_FLAG_YOUNG as i64);
        self.builder.ins().icmp_imm_u(IntCC::NotEqual, young, 0)
    }

    /// [`Self::box_ptr_is_young`] for the box behind a heap `Value` operand:
    /// the box base is the NaN-boxing payload shifted up by the tag width.
    fn value_box_is_young(&mut self, object: ClifValue) -> ClifValue {
        let box_ptr = self
            .builder
            .ins()
            .band_imm_u(object, crux::PAYLOAD_MASK as i64);
        let box_ptr = self.builder.ins().ishl_imm_u(box_ptr, 4);
        self.box_ptr_is_young(box_ptr)
    }

    /// The vector-free machine member store, shared by the step and register
    /// member-store paths (the register `StoreMemberName*` ops and the step
    /// `AssignMemberName` both route a shape-gate hit here). Entry: the
    /// current block is the shape-gate HIT block — the shared (map id,
    /// name) cells matched the receiver's live map, so its CURRENT map
    /// describes `name`. For a vector-free (deferred) receiver
    /// `in_fields[field_slot]` is the authoritative value slot (there is no
    /// property-vector copy), so the store is a machine field write:
    ///
    /// - An unwritten presize hole with every higher field also a hole (fills
    ///   ascend the ordinals; a fill below an already-written descriptor must
    ///   materialize to preserve creation order) is the interpreter's
    ///   `define_fresh` described-key fill: write the field, bump the
    ///   generation, refresh the (object id, name) value cell at the new
    ///   generation.
    /// - A WRITTEN, writable field is the interpreter's `deferred_field_write`
    ///   in-place update: an own writable data property shadows the whole
    ///   chain (spec 7.3.3), so no chain gate is needed — write the field and
    ///   refresh the value cell at the UNCHANGED generation (the L1c no-bump
    ///   discipline). The store needs no write barrier (a young receiver or a
    ///   non-heap value); a receiver that is the global object declines (a
    ///   no-bump write would leave the name-keyed global-value cell stale).
    ///
    /// Any other receiver — vector-authoritative (`props_deferred` clear), an
    /// at-or-above-`INLINE_FIELDS` slot, a non-writable descriptor, an
    /// out-of-order fill, or a barrier-needing store — jumps to `fallback`
    /// (the narrow `set_member_slot` write, whose own checks are the
    /// authoritative backstop). A successful store jumps to `ok`. The current
    /// block is unspecified on return (every path is terminated).
    fn emit_deferred_field_store(
        &mut self,
        object: ClifValue,
        name_imm: ClifValue,
        value: ClifValue,
        name: crux::AtomId,
        fallback: Block,
        ok: Block,
    ) -> Result<(), Unsupported> {
        let ctx = self.vm();
        let fill = self.builder.create_block();
        // The gates below are emitted into the CURRENT (shape-gate hit)
        // block.
        let obj_ptr = self
            .builder
            .ins()
            .band_imm_u(object, crux::PAYLOAD_MASK as i64);
        let obj_ptr = self.builder.ins().ishl_imm_u(obj_ptr, 4);
        let obj_ptr = self
            .builder
            .ins()
            .iadd_imm_s(obj_ptr, crux::heap::GCBOX_DATA_OFFSET as i64);
        let deferred_bit = self.builder.ins().load(
            types::I8,
            MemFlagsData::new(),
            obj_ptr,
            Offset32::new(std::mem::offset_of!(crux::JsObject, props_deferred) as i32),
        );
        let deferred_ok = self
            .builder
            .ins()
            .icmp_imm_u(IntCC::NotEqual, deferred_bit, 0);
        // Re-derive the cell's recorded descriptor slot (the probe validated
        // the (map id, name) pair; the map cell is direct-mapped, so the
        // slot must be re-read under the validated map id).
        let map_handle = self.builder.ins().load(
            types::I64,
            MemFlagsData::new(),
            obj_ptr,
            Offset32::new(std::mem::offset_of!(crux::JsObject, map) as i32),
        );
        let map_data = self
            .builder
            .ins()
            .iadd_imm_s(map_handle, crux::heap::GCBOX_DATA_OFFSET as i64);
        let map_id = self.builder.ins().load(
            types::I64,
            MemFlagsData::new(),
            map_data,
            Offset32::new(crux::map::MAP_ID_OFFSET as i32),
        );
        let cells = self.builder.ins().load(
            types::I64,
            MemFlagsData::new(),
            ctx,
            Offset32::new(std::mem::offset_of!(JitCallContext, member_map_cells) as i32),
        );
        let cell_index = crate::cells::member_map_cell_slot(&mut self.builder, map_id, name_imm);
        let cell_index = self
            .builder
            .ins()
            .imul_imm_s(cell_index, std::mem::size_of::<MemberMapCell>() as i64);
        let cell = self.builder.ins().iadd(cells, cell_index);
        let field_slot = self.builder.ins().load(
            types::I64,
            MemFlagsData::new(),
            cell,
            Offset32::new(std::mem::offset_of!(MemberMapCell, slot) as i32),
        );
        let writable = self.builder.ins().load(
            types::I32,
            MemFlagsData::new(),
            cell,
            Offset32::new(std::mem::offset_of!(MemberMapCell, writable) as i32),
        );
        let slot_inline = self.builder.ins().icmp_imm_u(
            IntCC::UnsignedLessThan,
            field_slot,
            crux::object::INLINE_FIELDS as i64,
        );
        let field_base = self.builder.ins().iadd_imm_s(
            obj_ptr,
            std::mem::offset_of!(crux::JsObject, in_fields) as i64,
        );
        let field_bytes = self.builder.ins().ishl_imm_u(field_slot, 3);
        let field_addr = self.builder.ins().iadd(field_base, field_bytes);
        let field_bits = self.builder.ins().load(
            types::I64,
            MemFlagsData::new(),
            field_addr,
            Offset32::new(0),
        );
        let is_hole = self.builder.ins().icmp_imm_u(
            IntCC::Equal,
            field_bits,
            crux::value::UNINITIALIZED_BITS as i64,
        );
        // The higher-field check: every field above `field_slot` must be an
        // unwritten hole. `INLINE_FIELDS` is 7, so fields 1..6 always exist
        // and the loads below are in bounds for any validated slot; field i
        // only constrains the fill when the fill targets a slot below i
        // (`hole_i` OR `field_slot >= i`).
        let gate = self.builder.ins().band(deferred_ok, slot_inline);
        let gate = self.builder.ins().band(gate, is_hole);
        // The higher-field check: every field above `field_slot` must be an
        // unwritten hole. Only map-described ordinals can hold a written
        // field (the map is immutable for its id), so the scan is bounded by
        // the map's descriptor count; a constructor fill targets the last
        // described field and loads nothing.
        let cell_count = self.builder.ins().load(
            types::I32,
            MemFlagsData::new(),
            cell,
            Offset32::new(std::mem::offset_of!(MemberMapCell, count) as i32),
        );
        let count64 = self.builder.ins().uextend(types::I64, cell_count);
        let inline_cap = self
            .builder
            .ins()
            .iconst(types::I64, crux::object::INLINE_FIELDS as i64);
        let over_cap =
            self.builder
                .ins()
                .icmp(IntCC::UnsignedGreaterThanOrEqual, count64, inline_cap);
        let end = self.builder.ins().select(over_cap, inline_cap, count64);
        let first_above = self.builder.ins().iadd_imm_u(field_slot, 1);
        let above_index = self.builder.declare_var(types::I64);
        let above_gate = self.builder.declare_var(types::I8);
        self.builder.def_var(above_index, first_above);
        self.builder.def_var(above_gate, gate);
        let check = self.builder.create_block();
        let after_checks = self.builder.create_block();
        let no_checks =
            self.builder
                .ins()
                .icmp(IntCC::UnsignedGreaterThanOrEqual, first_above, end);
        self.builder
            .ins()
            .brif(no_checks, after_checks, &[], check, &[]);
        self.builder.switch_to_block(check);
        let above = self.builder.use_var(above_index);
        let above_bytes = self.builder.ins().ishl_imm_u(above, 3);
        let above_addr = self.builder.ins().iadd(field_base, above_bytes);
        let above_bits = self.builder.ins().load(
            types::I64,
            MemFlagsData::new(),
            above_addr,
            Offset32::new(0),
        );
        let above_hole = self.builder.ins().icmp_imm_u(
            IntCC::Equal,
            above_bits,
            crux::value::UNINITIALIZED_BITS as i64,
        );
        let gate_so_far = self.builder.use_var(above_gate);
        let next_gate = self.builder.ins().band(gate_so_far, above_hole);
        self.builder.def_var(above_gate, next_gate);
        let next = self.builder.ins().iadd_imm_u(above, 1);
        self.builder.def_var(above_index, next);
        let more = self.builder.ins().icmp(IntCC::UnsignedLessThan, next, end);
        self.builder.ins().brif(more, check, &[], after_checks, &[]);
        self.builder.seal_block(check);
        self.builder.switch_to_block(after_checks);
        self.builder.seal_block(after_checks);
        let gate = self.builder.use_var(above_gate);
        // The prototype-chain gate: the map-cell record carries chain
        // provenance only from a chain-verified fill (`clean`), and only for
        // the recording receiver's DIRECT prototype (id, generation). A
        // fill-time receiver with no prototype (an empty chain) is always
        // exact; otherwise the live direct prototype must be the same,
        // unchanged object the clean record captured — a mutation (an
        // accessor conversion, a defineProperty, a setPrototypeOf) bumps its
        // generation or changes its identity and declines the fill to the
        // exact helper, which re-runs the interpreter's full chain check.
        let proto_handle = self.builder.ins().load(
            types::I64,
            MemFlagsData::new(),
            obj_ptr,
            Offset32::new(std::mem::offset_of!(crux::JsObject, prototype) as i32),
        );
        let no_proto = self.builder.ins().icmp_imm_u(IntCC::Equal, proto_handle, 0);
        let has_proto = self
            .builder
            .ins()
            .icmp_imm_u(IntCC::NotEqual, proto_handle, 0);
        let clean = self.builder.ins().load(
            types::I32,
            MemFlagsData::new(),
            cell,
            Offset32::new(std::mem::offset_of!(MemberMapCell, clean) as i32),
        );
        let clean_ok = self.builder.ins().icmp_imm_u(IntCC::NotEqual, clean, 0);
        let clean_gate = self.builder.ins().bor(no_proto, clean_ok);
        let gate = self.builder.ins().band(gate, clean_gate);
        // The direct-prototype identity/generation deref checks run only when
        // a prototype exists (dereferencing the null handle would fault);
        // the no-proto path defaults the deref gate to true.
        let gate_var = self.builder.declare_var(types::I8);
        let deref_var = self.builder.declare_var(types::I8);
        self.builder.def_var(gate_var, gate);
        let one = self.builder.ins().iconst(types::I8, 1);
        self.builder.def_var(deref_var, one);
        let proto_check = self.builder.create_block();
        let proto_merge = self.builder.create_block();
        self.builder
            .ins()
            .brif(has_proto, proto_check, &[], proto_merge, &[]);
        self.builder.switch_to_block(proto_check);
        let proto_data = self
            .builder
            .ins()
            .iadd_imm_s(proto_handle, crux::heap::GCBOX_DATA_OFFSET as i64);
        let proto_id = self.builder.ins().load(
            types::I64,
            MemFlagsData::new(),
            proto_data,
            Offset32::new(std::mem::offset_of!(crux::JsObject, id) as i32),
        );
        let proto_gen = self.builder.ins().load(
            types::I32,
            MemFlagsData::new(),
            proto_data,
            Offset32::new(std::mem::offset_of!(crux::JsObject, generation) as i32),
        );
        let cell_proto_id = self.builder.ins().load(
            types::I64,
            MemFlagsData::new(),
            cell,
            Offset32::new(std::mem::offset_of!(MemberMapCell, proto_id) as i32),
        );
        let cell_proto_gen = self.builder.ins().load(
            types::I32,
            MemFlagsData::new(),
            cell,
            Offset32::new(std::mem::offset_of!(MemberMapCell, proto_gen) as i32),
        );
        let id_ok = self
            .builder
            .ins()
            .icmp(IntCC::Equal, proto_id, cell_proto_id);
        let gen_ok = self
            .builder
            .ins()
            .icmp(IntCC::Equal, proto_gen, cell_proto_gen);
        let deref_ok = self.builder.ins().band(id_ok, gen_ok);
        self.builder.def_var(deref_var, deref_ok);
        self.builder.ins().jump(proto_merge, &[]);
        self.builder.switch_to_block(proto_merge);
        self.builder.seal_block(proto_merge);
        let gate = self.builder.use_var(gate_var);
        let deref_ok = self.builder.use_var(deref_var);
        let gate = self.builder.ins().band(gate, deref_ok);
        // A2: an inline field store into an OLD receiver would need the write
        // barrier; a young one cannot hold an old->young edge. Bail to the
        // helper (which runs the barrier) for an old receiver.
        let young = self.value_box_is_young(object);
        let fill_gate = self.builder.ins().band(gate, young);
        // The in-place UPDATE of an already-written field: an own writable
        // data property shadows the whole chain (spec 7.3.3), so the only
        // gates are the recorded writability (pinned by the map id), the
        // field being written, a store that needs no write barrier, and a
        // receiver that is not the global object (a no-bump field write
        // cannot refresh the global-value cell the helper does).
        let not_hole = self.builder.ins().icmp_imm_u(
            IntCC::NotEqual,
            field_bits,
            crux::value::UNINITIALIZED_BITS as i64,
        );
        let writable_ok = self.builder.ins().icmp_imm_u(IntCC::NotEqual, writable, 0);
        let value_tag = self.builder.ins().band_imm_u(value, crux::TAG_MASK as i64);
        let value_not_heap =
            self.builder
                .ins()
                .icmp_imm_u(IntCC::NotEqual, value_tag, crux::TAG_PREFIX as i64);
        let barrier_ok = self.builder.ins().bor(young, value_not_heap);
        let global = self.builder.ins().load(
            types::I64,
            MemFlagsData::new(),
            ctx,
            Offset32::new(std::mem::offset_of!(JitCallContext, global_object) as i32),
        );
        let not_global = self.builder.ins().icmp(IntCC::NotEqual, obj_ptr, global);
        let deferred_inline = self.builder.ins().band(deferred_ok, slot_inline);
        let upd = self.builder.ins().band(deferred_inline, not_hole);
        let upd = self.builder.ins().band(upd, writable_ok);
        let upd = self.builder.ins().band(upd, barrier_ok);
        let upd = self.builder.ins().band(upd, not_global);
        let update = self.builder.create_block();
        let decide = self.builder.create_block();
        self.builder.ins().brif(upd, update, &[], decide, &[]);
        self.builder.switch_to_block(decide);
        self.builder.ins().brif(fill_gate, fill, &[], fallback, &[]);
        // The update: write the field, and refresh the (object id, name)
        // value cell at the UNCHANGED generation (the L1c no-bump discipline)
        // so the store-then-read pattern stays warm.
        self.builder.switch_to_block(update);
        self.builder
            .ins()
            .store(MemFlagsData::new(), value, field_addr, Offset32::new(0));
        let upd_id = self.builder.ins().load(
            types::I64,
            MemFlagsData::new(),
            obj_ptr,
            Offset32::new(std::mem::offset_of!(crux::JsObject, id) as i32),
        );
        let upd_gen = self.builder.ins().load(
            types::I32,
            MemFlagsData::new(),
            obj_ptr,
            Offset32::new(std::mem::offset_of!(crux::JsObject, generation) as i32),
        );
        let vcells = self.builder.ins().load(
            types::I64,
            MemFlagsData::new(),
            ctx,
            Offset32::new(std::mem::offset_of!(JitCallContext, member_value_cells) as i32),
        );
        let vindex = crate::cells::member_value_cell_slot(&mut self.builder, upd_id, name_imm);
        let vindex = self
            .builder
            .ins()
            .imul_imm_s(vindex, std::mem::size_of::<MemberValueCell>() as i64);
        let vcell = self.builder.ins().iadd(vcells, vindex);
        self.builder.ins().store(
            MemFlagsData::new(),
            upd_id,
            vcell,
            Offset32::new(std::mem::offset_of!(MemberValueCell, id) as i32),
        );
        let name_imm32 = self.builder.ins().iconst(types::I32, name as i64);
        self.builder.ins().store(
            MemFlagsData::new(),
            name_imm32,
            vcell,
            Offset32::new(std::mem::offset_of!(MemberValueCell, name) as i32),
        );
        self.builder.ins().store(
            MemFlagsData::new(),
            upd_gen,
            vcell,
            Offset32::new(std::mem::offset_of!(MemberValueCell, generation) as i32),
        );
        self.builder.ins().store(
            MemFlagsData::new(),
            value,
            vcell,
            Offset32::new(std::mem::offset_of!(MemberValueCell, value) as i32),
        );
        self.builder.ins().jump(ok, &[]);
        // The fill: write the field, bump the generation (the interpreter's
        // `define_fresh` fill bumps; the cells refreshed below are recorded
        // at the new generation), then refresh the (object id, name) value
        // cell exactly like the runtime fast-store paths so the
        // store-then-read pattern stays warm.
        self.builder.switch_to_block(fill);
        self.builder
            .ins()
            .store(MemFlagsData::new(), value, field_addr, Offset32::new(0));
        let live_gen = self.builder.ins().load(
            types::I32,
            MemFlagsData::new(),
            obj_ptr,
            Offset32::new(std::mem::offset_of!(crux::JsObject, generation) as i32),
        );
        let gen1 = self.builder.ins().iadd_imm_u(live_gen, 1);
        self.builder.ins().store(
            MemFlagsData::new(),
            gen1,
            obj_ptr,
            Offset32::new(std::mem::offset_of!(crux::JsObject, generation) as i32),
        );
        let live_id = self.builder.ins().load(
            types::I64,
            MemFlagsData::new(),
            obj_ptr,
            Offset32::new(std::mem::offset_of!(crux::JsObject, id) as i32),
        );
        let vcells = self.builder.ins().load(
            types::I64,
            MemFlagsData::new(),
            ctx,
            Offset32::new(std::mem::offset_of!(JitCallContext, member_value_cells) as i32),
        );
        let vindex = crate::cells::member_value_cell_slot(&mut self.builder, live_id, name_imm);
        let vindex = self
            .builder
            .ins()
            .imul_imm_s(vindex, std::mem::size_of::<MemberValueCell>() as i64);
        let vcell = self.builder.ins().iadd(vcells, vindex);
        self.builder.ins().store(
            MemFlagsData::new(),
            live_id,
            vcell,
            Offset32::new(std::mem::offset_of!(MemberValueCell, id) as i32),
        );
        let name_imm32 = self.builder.ins().iconst(types::I32, name as i64);
        self.builder.ins().store(
            MemFlagsData::new(),
            name_imm32,
            vcell,
            Offset32::new(std::mem::offset_of!(MemberValueCell, name) as i32),
        );
        self.builder.ins().store(
            MemFlagsData::new(),
            gen1,
            vcell,
            Offset32::new(std::mem::offset_of!(MemberValueCell, generation) as i32),
        );
        self.builder.ins().store(
            MemFlagsData::new(),
            value,
            vcell,
            Offset32::new(std::mem::offset_of!(MemberValueCell, value) as i32),
        );
        self.builder.ins().jump(ok, &[]);
        Ok(())
    }

    /// Route a member store whose receiver may be vector-free (Option-3) to
    /// the machine field write (see [`Self::emit_deferred_field_store`]).
    /// Entry: the current block is the store site. A receiver with
    /// `props_deferred` clear, or a shape the shared (map id, name) cells do
    /// not pin, jumps to `fallback` (the narrow `set_member_slot` helper); a
    /// stored value jumps to `ok`. Used from the value-cell HIT path of both
    /// the register and step stores, where the receiver's read has warmed the
    /// value cell but the write still pays the descriptor-resolving helper.
    /// The current block is unspecified on return (every path is terminated).
    fn emit_deferred_inline_store(
        &mut self,
        object: ClifValue,
        name_imm: ClifValue,
        value: ClifValue,
        name: crux::AtomId,
        fallback: Block,
        ok: Block,
    ) -> Result<(), Unsupported> {
        let probe = self.builder.create_block();
        let hit = self.builder.create_block();
        let obj_ptr = self
            .builder
            .ins()
            .band_imm_u(object, crux::PAYLOAD_MASK as i64);
        let obj_ptr = self.builder.ins().ishl_imm_u(obj_ptr, 4);
        let obj_ptr = self
            .builder
            .ins()
            .iadd_imm_s(obj_ptr, crux::heap::GCBOX_DATA_OFFSET as i64);
        let deferred_bit = self.builder.ins().load(
            types::I8,
            MemFlagsData::new(),
            obj_ptr,
            Offset32::new(std::mem::offset_of!(crux::JsObject, props_deferred) as i32),
        );
        let deferred_ok = self
            .builder
            .ins()
            .icmp_imm_u(IntCC::NotEqual, deferred_bit, 0);
        self.builder
            .ins()
            .brif(deferred_ok, probe, &[], fallback, &[]);
        self.builder.switch_to_block(probe);
        self.emit_shape_store_probe(object, name_imm, hit, fallback)?;
        self.builder.switch_to_block(hit);
        self.emit_deferred_field_store(object, name_imm, value, name, fallback, ok)?;
        Ok(())
    }

    /// The machine typed-array length read (gap-close M6), shared by every
    /// compiled `GetMemberName` site whose name is `length` (the step and
    /// register paths both lower through [`Self::emit_member_cell_read`]):
    /// gate the receiver to an Integer-Indexed object over a fixed, live,
    /// writable buffer (the `typed_array` mirror — cleared when an own
    /// `length` shadows the accessor, so the gate implies the accessor
    /// semantics), then serve `slots.array_length` as a Number straight
    /// from the box — no per-read FFI probe. The gates re-read the live
    /// buffer geometry every read, so a helper that detaches or resizes the
    /// buffer between reads is picked up (the mirror + fixed-view checks are
    /// exact for the same receivers the interpreter's `get_member_name`
    /// shortcut serves). Any gate failure jumps to `miss` — the caller's
    /// exact FFI probe (`typed_array_length`), which covers the auto/
    /// detached/resizable/own-length-shadow receivers. The internal blocks
    /// are created and sealed here; on return the current block is the
    /// sealed hit block (it defined `value_var` and jumped to `merge`).
    /// internal blocks are created and sealed here; on return the current
    /// block is the sealed hit block (it defined `value_var` and jumped to
    /// `merge`).
    ///
    /// Emitted in both builds: the value is the engine-side `array_length`
    /// and the flags are one-byte fields with the same offset in either cfg,
    /// so no block byte is touched (a shared buffer's length is fixed too —
    /// only a resizable buffer tracks, and that declines to `miss`).
    fn emit_typed_array_length_inline(
        &mut self,
        object: ClifValue,
        value_var: Variable,
        miss: Block,
        merge: Block,
    ) -> Result<(), Unsupported> {
        let inline = self.builder.create_block();
        let mirror = self.builder.create_block();
        let state = self.builder.create_block();
        let hit = self.builder.create_block();
        self.builder.ins().jump(inline, &[]);
        // Object tag: heap prefix + Object tag (same gate as the inline
        // element store — the receiver may be a plain value).
        self.builder.switch_to_block(inline);
        let is_heap = self.builder.ins().band_imm_u(object, crux::TAG_MASK as i64);
        let is_heap = self
            .builder
            .ins()
            .icmp_imm_u(IntCC::Equal, is_heap, crux::TAG_PREFIX as i64);
        let tag = self.builder.ins().ushr_imm_u(object, 44);
        let tag = self.builder.ins().band_imm_u(tag, 0xF);
        let tag_obj = self
            .builder
            .ins()
            .icmp_imm_u(IntCC::Equal, tag, crux::TAG_OBJECT as i64);
        let obj_ok = self.builder.ins().band(is_heap, tag_obj);
        self.builder.ins().brif(obj_ok, mirror, &[], miss, &[]);
        self.builder.seal_block(inline);
        // The typed-array gate: the object's `typed_array` cell (the slots
        // box base, or 0 when the object is not Integer-Indexed — or an own
        // `length` define cleared it).
        self.builder.switch_to_block(mirror);
        let obj_ptr = self
            .builder
            .ins()
            .band_imm_u(object, crux::PAYLOAD_MASK as i64);
        let obj_ptr = self.builder.ins().ishl_imm_u(obj_ptr, 4);
        let obj_ptr = self
            .builder
            .ins()
            .iadd_imm_s(obj_ptr, crux::heap::GCBOX_DATA_OFFSET as i64);
        let slots_base = self.builder.ins().load(
            types::I64,
            MemFlagsData::new(),
            obj_ptr,
            Offset32::new(std::mem::offset_of!(crux::JsObject, typed_array) as i32),
        );
        let slots_ok = self
            .builder
            .ins()
            .icmp_imm_u(IntCC::NotEqual, slots_base, 0);
        self.builder.ins().brif(slots_ok, state, &[], miss, &[]);
        self.builder.seal_block(mirror);
        // The fixed-view gate: not a length-tracking (auto) view over a
        // detached or resizable buffer — the effective length of such views
        // tracks the live buffer, so the FFI probe computes it.
        self.builder.switch_to_block(state);
        let slots_ptr = self
            .builder
            .ins()
            .iadd_imm_s(slots_base, crux::heap::GCBOX_DATA_OFFSET as i64);
        let auto_len = self.builder.ins().load(
            types::I8,
            MemFlagsData::new(),
            slots_ptr,
            Offset32::new(std::mem::offset_of!(crux::object::TypedArraySlots, auto_length) as i32),
        );
        const FLAGS_OFFSET: usize = std::mem::offset_of!(crux::object::TypedArraySlots, buffer)
            + std::mem::offset_of!(crux::typed_array::SharedBuffer, flags);
        let flags_addr = self.builder.ins().load(
            types::I64,
            MemFlagsData::new(),
            slots_ptr,
            Offset32::new(FLAGS_OFFSET as i32),
        );
        let detached = self.builder.ins().load(
            types::I8,
            MemFlagsData::new(),
            flags_addr,
            Offset32::new(std::mem::offset_of!(crux::typed_array::BufferFlags, detached) as i32),
        );
        let resizable = self.builder.ins().load(
            types::I8,
            MemFlagsData::new(),
            flags_addr,
            Offset32::new(std::mem::offset_of!(crux::typed_array::BufferFlags, resizable) as i32),
        );
        let arr_len = self.builder.ins().load(
            types::I64,
            MemFlagsData::new(),
            slots_ptr,
            Offset32::new(std::mem::offset_of!(crux::object::TypedArraySlots, array_length) as i32),
        );
        let auto_ok = self.builder.ins().icmp_imm_u(IntCC::Equal, auto_len, 0);
        let det_ok = self.builder.ins().icmp_imm_u(IntCC::Equal, detached, 0);
        let res_ok = self.builder.ins().icmp_imm_u(IntCC::Equal, resizable, 0);
        let fixed = self.builder.ins().band(auto_ok, det_ok);
        let fixed = self.builder.ins().band(fixed, res_ok);
        self.builder.ins().brif(fixed, hit, &[], miss, &[]);
        self.builder.seal_block(state);
        // The value: `array_length` as a Number (a small non-negative f64,
        // whose bits are the raw NaN-boxed Number — no reserved-tag form).
        self.builder.switch_to_block(hit);
        let len_f = crate::index_gate::number_from_index(&mut self.builder, arr_len);
        let len_bits = self
            .builder
            .ins()
            .bitcast(types::I64, MemFlagsData::new(), len_f);
        self.builder.def_var(value_var, len_bits);
        self.builder.ins().jump(merge, &[]);
        self.builder.seal_block(hit);
        Ok(())
    }

    /// The inline computed element read (`a[i]` / `ta[k]` / `o[k]`), shared by
    /// the step `GetMemberComputed` and the register `GetMemberComputed`/
    /// `GetMemberComputedLocal` (the fast-loop shape). A dense Array's buffer
    /// element and a numeric TypedArray's element are served from machine code;
    /// a String-keyed own-data read on a plain object or an Array is served
    /// from the computed-read cell (G8); every other shape falls to the
    /// `get_member_computed` helper (which re-resolves the key and serves a
    /// prototype element / accessor / an unsupported element kind).
    ///
    /// The two inline element shapes are mutually exclusive — `array_dense` is
    /// non-null iff the receiver is a dense Array, `typed_array` iff it is
    /// Integer-Indexed — so the `kind` block dispatches on `array_dense` and
    /// each arm declines into the next, then into the cell probe. `value_var` is
    /// shared; the cell probe, the helper block and `merge` are created and
    /// sealed here on return.
    fn emit_element_read(
        &mut self,
        object: ClifValue,
        key: ClifValue,
    ) -> Result<ClifValue, Unsupported> {
        let value_var = self.builder.declare_var(types::I64);
        let merge = self.builder.create_block();
        let slow = self.builder.create_block();
        let kind = self.builder.create_block();
        let dense = self.builder.create_block();
        let typed = self.builder.create_block();
        let cell = self.builder.create_block();
        let probe = self.builder.create_block();
        let member = self.builder.create_block();
        // Object tag: a tagged value is `TAG_PREFIX | (tag << 44) | payload`,
        // so shifting the top 20 bits down and comparing against the packed
        // prefix+Object pattern checks the heap prefix AND the Object tag in
        // one compare. Only an Object-tagged receiver can own a computed-read
        // cell (the interpreter gates the cell on `ValueKind::Object`), so a
        // Function or a primitive skips the probe straight to the helper.
        let object_pattern = (crux::TAG_PREFIX >> 44) | crux::TAG_OBJECT;
        let tag_bits = self.builder.ins().ushr_imm_u(object, 44);
        let obj_ok = self
            .builder
            .ins()
            .icmp_imm_u(IntCC::Equal, tag_bits, object_pattern as i64);
        self.builder.ins().brif(obj_ok, kind, &[], slow, &[]);
        self.builder.seal_block(kind);
        self.builder.switch_to_block(kind);
        let obj_ptr = self
            .builder
            .ins()
            .band_imm_u(object, crux::PAYLOAD_MASK as i64);
        let obj_ptr = self.builder.ins().ishl_imm_u(obj_ptr, 4);
        let obj_ptr = self
            .builder
            .ins()
            .iadd_imm_s(obj_ptr, crux::heap::GCBOX_DATA_OFFSET as i64);
        let dense_base = self.builder.ins().load(
            types::I64,
            MemFlagsData::new(),
            obj_ptr,
            Offset32::new(std::mem::offset_of!(crux::JsObject, array_dense) as i32),
        );
        let is_dense = self
            .builder
            .ins()
            .icmp_imm_u(IntCC::NotEqual, dense_base, 0);
        self.builder.ins().brif(is_dense, dense, &[], typed, &[]);
        self.builder.seal_block(dense);
        self.builder.seal_block(typed);
        self.emit_dense_element_read_into(dense_base, key, dense, value_var, cell, merge)?;
        self.emit_typed_array_read_into(key, obj_ptr, typed, value_var, cell, merge)?;
        // G8: the computed-read key cache, the machine twin of the interpreter's
        // `get_member_computed` key resolution. A dense-Array or TypedArray
        // decline lands here (and only an Object-tagged receiver reaches this
        // dispatch), so a String-keyed read on a plain object or an Array — the
        // shape the two element arms cannot serve — resolves its name with no
        // `intern` and no helper. The cell maps the key Value's identity (a
        // String box; immutable) to its interned atom, so the probe runs BEFORE
        // any key conversion; the VALUE then comes from `member_value_cells`, the
        // cell the store paths maintain (an in-place value write refreshes it at
        // the unchanged generation; a structural change bumps the generation and
        // invalidates it), so this read is exactly the interpreter's own
        // `member_cell_get`.
        self.builder.seal_block(cell);
        self.builder.switch_to_block(cell);
        let key_is_string = self.is_string(key);
        self.builder
            .ins()
            .brif(key_is_string, probe, &[], slow, &[]);
        self.builder.seal_block(probe);
        self.builder.switch_to_block(probe);
        let ctx = self.vm();
        let cells = self.builder.ins().load(
            types::I64,
            MemFlagsData::new(),
            ctx,
            Offset32::new(std::mem::offset_of!(JitCallContext, computed_read_cells) as i32),
        );
        // `runtime::ir::computed_read_cell_index` hashes the key's bits into
        // the table size; the emitter and the runtime must compute the
        // identical slot (a divergence is silent: the probe never hits).
        let cell_slot = emit_computed_read_slot(self, key);
        let index_bytes = self
            .builder
            .ins()
            .imul_imm_s(cell_slot, std::mem::size_of::<ComputedReadCell>() as i64);
        let cell_ptr = self.builder.ins().iadd(cells, index_bytes);
        let cell_key = self.builder.ins().load(
            types::I64,
            MemFlagsData::new(),
            cell_ptr,
            Offset32::new(std::mem::offset_of!(ComputedReadCell, key) as i32),
        );
        let key_ok = self.builder.ins().icmp(IntCC::Equal, cell_key, key);
        self.builder.ins().brif(key_ok, member, &[], slow, &[]);
        // The member-value cell (id + name + generation validation): a hit is an
        // own data property, current under the store paths' refresh discipline.
        self.builder.seal_block(member);
        self.builder.switch_to_block(member);
        let atom = self.builder.ins().load(
            types::I32,
            MemFlagsData::new(),
            cell_ptr,
            Offset32::new(std::mem::offset_of!(ComputedReadCell, atom) as i32),
        );
        let live_id = self.builder.ins().load(
            types::I64,
            MemFlagsData::new(),
            obj_ptr,
            Offset32::new(std::mem::offset_of!(crux::JsObject, id) as i32),
        );
        let live_gen = self.builder.ins().load(
            types::I32,
            MemFlagsData::new(),
            obj_ptr,
            Offset32::new(std::mem::offset_of!(crux::JsObject, generation) as i32),
        );
        let member_cells = self.builder.ins().load(
            types::I64,
            MemFlagsData::new(),
            ctx,
            Offset32::new(std::mem::offset_of!(JitCallContext, member_value_cells) as i32),
        );
        let atom_bits = self.builder.ins().uextend(types::I64, atom);
        let member_slot =
            crate::cells::member_value_cell_slot(&mut self.builder, live_id, atom_bits);
        let member_bytes = self
            .builder
            .ins()
            .imul_imm_s(member_slot, std::mem::size_of::<MemberValueCell>() as i64);
        let member_cell = self.builder.ins().iadd(member_cells, member_bytes);
        let member_id = self.builder.ins().load(
            types::I64,
            MemFlagsData::new(),
            member_cell,
            Offset32::new(std::mem::offset_of!(MemberValueCell, id) as i32),
        );
        let member_name = self.builder.ins().load(
            types::I32,
            MemFlagsData::new(),
            member_cell,
            Offset32::new(std::mem::offset_of!(MemberValueCell, name) as i32),
        );
        let member_gen = self.builder.ins().load(
            types::I32,
            MemFlagsData::new(),
            member_cell,
            Offset32::new(std::mem::offset_of!(MemberValueCell, generation) as i32),
        );
        let member_value = self.builder.ins().load(
            types::I64,
            MemFlagsData::new(),
            member_cell,
            Offset32::new(std::mem::offset_of!(MemberValueCell, value) as i32),
        );
        let id_ok = self.builder.ins().icmp(IntCC::Equal, member_id, live_id);
        let name_ok = self.builder.ins().icmp(IntCC::Equal, member_name, atom);
        let gen_ok = self.builder.ins().icmp(IntCC::Equal, member_gen, live_gen);
        let id_name_ok = self.builder.ins().band(id_ok, name_ok);
        let ok = self.builder.ins().band(id_name_ok, gen_ok);
        self.builder.def_var(value_var, member_value);
        self.builder.ins().brif(ok, merge, &[], slow, &[]);
        // The helper: the full Get interns the key, serves a prototype element /
        // accessor / an unsupported element kind, and repopulates the member
        // element cell.
        self.builder.seal_block(slow);
        self.builder.switch_to_block(slow);
        let res = self.call_slow(self.sig_get_comp, Helper::GetMemberComputed, &[object, key])?;
        self.builder.def_var(value_var, res);
        self.builder.ins().jump(merge, &[]);
        self.builder.seal_block(merge);
        self.builder.switch_to_block(merge);
        Ok(self.builder.use_var(value_var))
    }

    /// The dense-Array arm of [`Self::emit_element_read`]: `dense_base` is the
    /// receiver's `array_dense` cursor (non-null iff the dense representation
    /// is active — a spill clears both it and `dense`), and `entry` is the
    /// caller's already-sealed dispatch block. The key must be a canonical
    /// index Number and the index below `elem_len` (the authoritative
    /// materialized length; the buffer `[0, elem_len)` is initialized); the
    /// element must not be a hole. A hole is spec-absent, so the chain must be
    /// consulted (a stored `undefined` is a real value and IS served), and
    /// while dense every element is a writable data property (a non-w/e/c
    /// element descriptor spills the array), so an own buffer element shadows
    /// the whole prototype chain. Any decline jumps to `miss`; a hit writes
    /// `value_var` and jumps to `merge`.
    fn emit_dense_element_read_into(
        &mut self,
        dense_base: ClifValue,
        key: ClifValue,
        entry: Block,
        value_var: Variable,
        miss: Block,
        merge: Block,
    ) -> Result<(), Unsupported> {
        let bounds = self.builder.create_block();
        let load_blk = self.builder.create_block();
        let hit = self.builder.create_block();
        // The canonical-index gate (see `index_gate::canonical_index`).
        self.builder.switch_to_block(entry);
        let num = self.value_as_f64(key);
        let (idx, key_ok) = crate::index_gate::canonical_index(&mut self.builder, num);
        self.builder.ins().brif(key_ok, bounds, &[], miss, &[]);
        self.builder.seal_block(bounds);
        // The bounds gate: `elem_len` is the authoritative materialized length.
        self.builder.switch_to_block(bounds);
        let slots_ptr = self
            .builder
            .ins()
            .iadd_imm_s(dense_base, crux::heap::GCBOX_DATA_OFFSET as i64);
        let elem_len = self.builder.ins().load(
            types::I64,
            MemFlagsData::new(),
            slots_ptr,
            Offset32::new(std::mem::offset_of!(crux::object::ArraySlots, elem_len) as i32),
        );
        let in_bounds = self
            .builder
            .ins()
            .icmp(IntCC::UnsignedLessThan, idx, elem_len);
        self.builder.ins().brif(in_bounds, load_blk, &[], miss, &[]);
        self.builder.seal_block(load_blk);
        // The element load: a hole is spec-absent.
        self.builder.switch_to_block(load_blk);
        let elem_ptr = self.builder.ins().load(
            types::I64,
            MemFlagsData::new(),
            slots_ptr,
            Offset32::new(std::mem::offset_of!(crux::object::ArraySlots, elem_ptr) as i32),
        );
        let offset = self.builder.ins().ishl_imm_u(idx, 3);
        let addr = self.builder.ins().iadd(elem_ptr, offset);
        let bits = self
            .builder
            .ins()
            .load(types::I64, MemFlagsData::new(), addr, Offset32::new(0));
        let is_hole =
            self.builder
                .ins()
                .icmp_imm_u(IntCC::Equal, bits, crux::value::HOLE_BITS as i64);
        self.builder.ins().brif(is_hole, miss, &[], hit, &[]);
        self.builder.seal_block(hit);
        self.builder.switch_to_block(hit);
        self.builder.def_var(value_var, bits);
        self.builder.ins().jump(merge, &[]);
        Ok(())
    }

    /// The extracted `%Array.prototype.at%` fast path for a dense Array
    /// receiver and a Number index. Mirrors `builtins::array::at_dense`: an
    /// out-of-range index answers `undefined` (a real result), while a hole or
    /// an index past the materialized prefix declines to the general call,
    /// which consults the prototype chain.
    fn emit_array_at_inline(
        &mut self,
        dense_base: ClifValue,
        index: ClifValue,
        entry: Block,
        slow: Block,
        merge: Block,
        this_ptr: ClifValue,
    ) -> Result<(), Unsupported> {
        let in_range = self.builder.create_block();
        let load_blk = self.builder.create_block();
        let hit = self.builder.create_block();
        let out_of_range = self.builder.create_block();
        self.builder.switch_to_block(entry);
        let slots_ptr = self
            .builder
            .ins()
            .iadd_imm_s(dense_base, crux::heap::GCBOX_DATA_OFFSET as i64);
        let num = self.value_as_f64(index);
        // ToIntegerOrInfinity of a Number: truncate toward zero, and map NaN
        // to +0 (the saturating conversion's NaN result is not the spec's).
        let trunc_i = self.builder.ins().fcvt_to_sint_sat(types::I64, num);
        let trunc = self.builder.ins().fcvt_from_sint(types::F64, trunc_i);
        let zero = self.builder.ins().f64const(0.0);
        let nan = self.builder.ins().fcmp(FloatCC::NotEqual, num, num);
        let trunc = self.builder.ins().select(nan, zero, trunc);
        let length = self.builder.ins().load(
            types::F64,
            MemFlagsData::new(),
            slots_ptr,
            Offset32::new(std::mem::offset_of!(crux::object::ArraySlots, length) as i32),
        );
        let negative = self.builder.ins().fcmp(FloatCC::LessThan, trunc, zero);
        let shifted = self.builder.ins().fadd(length, trunc);
        let k = self.builder.ins().select(negative, shifted, trunc);
        let non_negative = self
            .builder
            .ins()
            .fcmp(FloatCC::GreaterThanOrEqual, k, zero);
        let below = self.builder.ins().fcmp(FloatCC::LessThan, k, length);
        let in_bounds = self.builder.ins().band(non_negative, below);
        self.builder
            .ins()
            .brif(in_bounds, in_range, &[], out_of_range, &[]);
        self.builder.seal_block(in_range);
        self.builder.seal_block(out_of_range);

        // `length` can exceed the materialized prefix when the tail is holes;
        // those elements miss in `at_dense` and must reach the chain.
        self.builder.switch_to_block(in_range);
        let k = crate::index_gate::index_from_number(&mut self.builder, k);
        let elem_len = self.builder.ins().load(
            types::I64,
            MemFlagsData::new(),
            slots_ptr,
            Offset32::new(std::mem::offset_of!(crux::object::ArraySlots, elem_len) as i32),
        );
        let materialized = self
            .builder
            .ins()
            .icmp(IntCC::UnsignedLessThan, k, elem_len);
        self.builder
            .ins()
            .brif(materialized, load_blk, &[], slow, &[]);
        self.builder.seal_block(load_blk);

        self.builder.switch_to_block(load_blk);
        let elem_ptr = self.builder.ins().load(
            types::I64,
            MemFlagsData::new(),
            slots_ptr,
            Offset32::new(std::mem::offset_of!(crux::object::ArraySlots, elem_ptr) as i32),
        );
        let offset = self.builder.ins().ishl_imm_u(k, 3);
        let addr = self.builder.ins().iadd(elem_ptr, offset);
        let bits = self
            .builder
            .ins()
            .load(types::I64, MemFlagsData::new(), addr, Offset32::new(0));
        let is_hole =
            self.builder
                .ins()
                .icmp_imm_u(IntCC::Equal, bits, crux::value::HOLE_BITS as i64);
        self.builder.ins().brif(is_hole, slow, &[], hit, &[]);
        self.builder.seal_block(hit);
        self.builder.switch_to_block(hit);
        self.emit_intrinsic_value(bits, merge, this_ptr);

        self.builder.switch_to_block(out_of_range);
        let undefined = self.builder.ins().iconst(types::I64, self.undef_bits);
        self.emit_intrinsic_value(undefined, merge, this_ptr);
        Ok(())
    }

    /// Store an intrinsic's result on the call region and continue at `merge`
    /// (the sentinel-free half of [`Self::emit_intrinsic_hit`]).
    fn emit_intrinsic_value(&mut self, value: ClifValue, merge: Block, this_ptr: ClifValue) {
        let offset = self.stack_offset(this_ptr);
        self.set_sp_offset(offset);
        self.push(value);
        self.builder.ins().jump(merge, &[]);
    }

    /// The `%Array.prototype.push%` inline append (the per-step mirror of
    /// `opt_lower::emit_array_push_inline`). A dense Array with cursor room
    /// appends one element in place and answers the new length; a grow, a
    /// hole, a spilled buffer, or a stale clean-chain verdict jumps to
    /// `helper` (the narrow `array_push` helper, whose hole sentinel then
    /// takes the general call).
    fn emit_array_push_inline(
        &mut self,
        object: ClifValue,
        value: ClifValue,
        slow: Block,
        merge: Block,
        this_ptr: ClifValue,
    ) -> Result<(), Unsupported> {
        let kind = self.builder.create_block();
        let gated = self.builder.create_block();
        let verdict = self.builder.create_block();
        let room = self.builder.create_block();
        let write = self.builder.create_block();
        let helper = self.builder.create_block();

        let object_pattern = (crux::TAG_PREFIX >> 44) | crux::TAG_OBJECT;
        let tag_bits = self.builder.ins().ushr_imm_u(object, 44);
        let obj_ok = self
            .builder
            .ins()
            .icmp_imm_u(IntCC::Equal, tag_bits, object_pattern as i64);
        self.builder.ins().brif(obj_ok, kind, &[], helper, &[]);
        self.builder.seal_block(kind);
        self.builder.switch_to_block(kind);
        let obj_ptr = self
            .builder
            .ins()
            .band_imm_u(object, crux::PAYLOAD_MASK as i64);
        let obj_ptr = self.builder.ins().ishl_imm_u(obj_ptr, 4);
        let obj_ptr = self
            .builder
            .ins()
            .iadd_imm_s(obj_ptr, crux::heap::GCBOX_DATA_OFFSET as i64);
        let slots_base = self.builder.ins().load(
            types::I64,
            MemFlagsData::new(),
            obj_ptr,
            Offset32::new(std::mem::offset_of!(crux::JsObject, array_dense) as i32),
        );
        let dense = self
            .builder
            .ins()
            .icmp_imm_u(IntCC::NotEqual, slots_base, 0);
        self.builder.ins().brif(dense, gated, &[], helper, &[]);
        self.builder.seal_block(gated);
        self.builder.switch_to_block(gated);
        let extensible = self.builder.ins().load(
            types::I8,
            MemFlagsData::new(),
            obj_ptr,
            Offset32::new(std::mem::offset_of!(crux::JsObject, extensible) as i32),
        );
        let is_prototype = self.builder.ins().load(
            types::I8,
            MemFlagsData::new(),
            obj_ptr,
            Offset32::new(std::mem::offset_of!(crux::JsObject, is_prototype) as i32),
        );
        let ext_ok = self
            .builder
            .ins()
            .icmp_imm_u(IntCC::NotEqual, extensible, 0);
        let not_prototype = self.builder.ins().icmp_imm_u(IntCC::Equal, is_prototype, 0);
        let gate_ok = self.builder.ins().band(ext_ok, not_prototype);
        self.builder.ins().brif(gate_ok, verdict, &[], helper, &[]);
        self.builder.seal_block(verdict);
        self.builder.switch_to_block(verdict);
        let recorded = self.builder.ins().load(
            types::I64,
            MemFlagsData::new(),
            obj_ptr,
            Offset32::new(std::mem::offset_of!(crux::JsObject, store_chain_clean) as i32),
        );
        let epoch_addr = self.builder.ins().iconst(
            types::I64,
            std::ptr::addr_of!(crux::object::PROTOTYPE_EPOCH) as i64,
        );
        let epoch = self
            .builder
            .ins()
            .load(types::I64, MemFlagsData::new(), epoch_addr, 0);
        let has_verdict = self.builder.ins().icmp_imm_u(IntCC::NotEqual, recorded, 0);
        let epoch_ok = self.builder.ins().icmp(IntCC::Equal, recorded, epoch);
        let verdict_ok = self.builder.ins().band(has_verdict, epoch_ok);
        self.builder.ins().brif(verdict_ok, room, &[], helper, &[]);
        self.builder.seal_block(room);
        self.builder.switch_to_block(room);
        let slots_ptr = self
            .builder
            .ins()
            .iadd_imm_s(slots_base, crux::heap::GCBOX_DATA_OFFSET as i64);
        let length = self.builder.ins().load(
            types::F64,
            MemFlagsData::new(),
            slots_ptr,
            Offset32::new(std::mem::offset_of!(crux::object::ArraySlots, length) as i32),
        );
        let max = self.builder.ins().f64const(9007199254740991.0);
        let len_ok = self.builder.ins().fcmp(FloatCC::LessThan, length, max);
        let elem_len = self.builder.ins().load(
            types::I64,
            MemFlagsData::new(),
            slots_ptr,
            Offset32::new(std::mem::offset_of!(crux::object::ArraySlots, elem_len) as i32),
        );
        let elem_cap = self.builder.ins().load(
            types::I64,
            MemFlagsData::new(),
            slots_ptr,
            Offset32::new(std::mem::offset_of!(crux::object::ArraySlots, elem_cap) as i32),
        );
        let len_u = crate::index_gate::index_from_number(&mut self.builder, length);
        let at_end = self.builder.ins().icmp(IntCC::Equal, elem_len, len_u);
        let has_room = self
            .builder
            .ins()
            .icmp(IntCC::UnsignedLessThan, elem_len, elem_cap);
        let slots_young = self.box_ptr_is_young(slots_base);
        let value_tag = self.builder.ins().band_imm_u(value, crux::TAG_MASK as i64);
        let value_not_heap =
            self.builder
                .ins()
                .icmp_imm_u(IntCC::NotEqual, value_tag, crux::TAG_PREFIX as i64);
        let barrier_ok = self.builder.ins().bor(slots_young, value_not_heap);
        let ok = self.builder.ins().band(len_ok, at_end);
        let ok = self.builder.ins().band(ok, has_room);
        let ok = self.builder.ins().band(ok, barrier_ok);
        self.builder.ins().brif(ok, write, &[], helper, &[]);
        self.builder.seal_block(write);
        self.builder.switch_to_block(write);
        let elem_ptr = self.builder.ins().load(
            types::I64,
            MemFlagsData::new(),
            slots_ptr,
            Offset32::new(std::mem::offset_of!(crux::object::ArraySlots, elem_ptr) as i32),
        );
        let offset = self.builder.ins().ishl_imm_u(elem_len, 3);
        let dest = self.builder.ins().iadd(elem_ptr, offset);
        self.builder
            .ins()
            .store(MemFlagsData::new(), value, dest, Offset32::new(0));
        let new_len = self.builder.ins().iadd_imm_u(elem_len, 1);
        self.builder.ins().store(
            MemFlagsData::new(),
            new_len,
            slots_ptr,
            Offset32::new(std::mem::offset_of!(crux::object::ArraySlots, elem_len) as i32),
        );
        let one = self.builder.ins().f64const(1.0);
        let new_length = self.builder.ins().fadd(length, one);
        self.builder.ins().store(
            MemFlagsData::new(),
            new_length,
            slots_ptr,
            Offset32::new(std::mem::offset_of!(crux::object::ArraySlots, length) as i32),
        );
        let generation = self.builder.ins().load(
            types::I32,
            MemFlagsData::new(),
            obj_ptr,
            Offset32::new(std::mem::offset_of!(crux::JsObject, generation) as i32),
        );
        let new_generation = self.builder.ins().iadd_imm_u(generation, 1);
        self.builder.ins().store(
            MemFlagsData::new(),
            new_generation,
            obj_ptr,
            Offset32::new(std::mem::offset_of!(crux::JsObject, generation) as i32),
        );
        let bits = self
            .builder
            .ins()
            .bitcast(types::I64, MemFlagsData::new(), new_length);
        self.emit_intrinsic_value(bits, merge, this_ptr);
        self.builder.seal_block(helper);
        self.builder.switch_to_block(helper);
        let pushed = self.emit_raw_call(self.sig_get_name, Helper::ArrayPush, &[object, value])?;
        self.emit_intrinsic_hit(pushed, Value::hole().bits() as i64, slow, merge, this_ptr);
        Ok(())
    }

    /// The `%Array.prototype.pop%` inline (the per-step mirror of
    /// `opt_lower::emit_array_pop_inline`). A dense Array whose tail element is
    /// materialized and not a hole pops it in place: the cursor shrinks, the
    /// length cell and the generation follow, and the popped element is the
    /// answer. Everything else jumps to `helper` (the narrow `array_pop`
    /// helper, whose hole sentinel then takes the general call) — an empty
    /// array, a hole (spec-absent, so the prototype chain would be consulted),
    /// a spilled buffer, a tail that is holes rather than elements, and a
    /// prototype receiver.
    ///
    /// A prototype receiver must reach the helper because the compiled path
    /// writes `generation` directly while `bump_generation` also advances
    /// `PROTOTYPE_EPOCH` for a registered prototype — the same reason the
    /// compiled append declines one.
    ///
    /// Unlike the append, the popping store needs no write barrier (it only
    /// removes an element) and no [[Extensible]] check (`length` is an existing
    /// own data property). The vacated slot is NOT holed: the buffer's geometry
    /// is the cursor, so `[elem_len, cap)` is neither traced nor readable.
    fn emit_array_pop_inline(
        &mut self,
        object: ClifValue,
        slow: Block,
        merge: Block,
        this_ptr: ClifValue,
    ) -> Result<(), Unsupported> {
        let kind = self.builder.create_block();
        let dense_blk = self.builder.create_block();
        let probe = self.builder.create_block();
        let write = self.builder.create_block();
        let helper = self.builder.create_block();

        let object_pattern = (crux::TAG_PREFIX >> 44) | crux::TAG_OBJECT;
        let tag_bits = self.builder.ins().ushr_imm_u(object, 44);
        let obj_ok = self
            .builder
            .ins()
            .icmp_imm_u(IntCC::Equal, tag_bits, object_pattern as i64);
        self.builder.ins().brif(obj_ok, kind, &[], helper, &[]);
        self.builder.seal_block(kind);
        self.builder.switch_to_block(kind);
        let obj_ptr = self
            .builder
            .ins()
            .band_imm_u(object, crux::PAYLOAD_MASK as i64);
        let obj_ptr = self.builder.ins().ishl_imm_u(obj_ptr, 4);
        let obj_ptr = self
            .builder
            .ins()
            .iadd_imm_s(obj_ptr, crux::heap::GCBOX_DATA_OFFSET as i64);
        let slots_base = self.builder.ins().load(
            types::I64,
            MemFlagsData::new(),
            obj_ptr,
            Offset32::new(std::mem::offset_of!(crux::JsObject, array_dense) as i32),
        );
        let dense = self
            .builder
            .ins()
            .icmp_imm_u(IntCC::NotEqual, slots_base, 0);
        self.builder.ins().brif(dense, dense_blk, &[], helper, &[]);
        self.builder.seal_block(dense_blk);
        self.builder.switch_to_block(dense_blk);
        let is_prototype = self.builder.ins().load(
            types::I8,
            MemFlagsData::new(),
            obj_ptr,
            Offset32::new(std::mem::offset_of!(crux::JsObject, is_prototype) as i32),
        );
        let not_prototype = self.builder.ins().icmp_imm_u(IntCC::Equal, is_prototype, 0);
        self.builder
            .ins()
            .brif(not_prototype, probe, &[], helper, &[]);
        self.builder.seal_block(probe);
        self.builder.switch_to_block(probe);
        let slots_ptr = self
            .builder
            .ins()
            .iadd_imm_s(slots_base, crux::heap::GCBOX_DATA_OFFSET as i64);
        let length = self.builder.ins().load(
            types::F64,
            MemFlagsData::new(),
            slots_ptr,
            Offset32::new(std::mem::offset_of!(crux::object::ArraySlots, length) as i32),
        );
        let elem_len = self.builder.ins().load(
            types::I64,
            MemFlagsData::new(),
            slots_ptr,
            Offset32::new(std::mem::offset_of!(crux::object::ArraySlots, elem_len) as i32),
        );
        // The tail element must be the last materialized one: `length ==
        // elem_len` rules out a tail of holes (whose last index would be
        // spec-absent), and `elem_len != 0` rules out the empty array (which
        // the helper answers with `undefined`).
        let len_u = crate::index_gate::index_from_number(&mut self.builder, length);
        let at_end = self.builder.ins().icmp(IntCC::Equal, elem_len, len_u);
        let non_empty = self.builder.ins().icmp_imm_u(IntCC::NotEqual, elem_len, 0);
        let tail_ok = self.builder.ins().band(at_end, non_empty);
        self.builder.ins().brif(tail_ok, write, &[], helper, &[]);
        self.builder.seal_block(write);
        self.builder.switch_to_block(write);
        let idx = self.builder.ins().iadd_imm_s(elem_len, -1);
        let elem_ptr = self.builder.ins().load(
            types::I64,
            MemFlagsData::new(),
            slots_ptr,
            Offset32::new(std::mem::offset_of!(crux::object::ArraySlots, elem_ptr) as i32),
        );
        let offset = self.builder.ins().ishl_imm_u(idx, 3);
        let addr = self.builder.ins().iadd(elem_ptr, offset);
        let popped =
            self.builder
                .ins()
                .load(types::I64, MemFlagsData::new(), addr, Offset32::new(0));
        // A hole is spec-absent: its read consults the prototype chain, which
        // only the general machinery can do.
        let hole =
            self.builder
                .ins()
                .icmp_imm_u(IntCC::Equal, popped, crux::value::HOLE_BITS as i64);
        let loaded = self.builder.create_block();
        let miss = self.builder.create_block();
        self.builder.ins().brif(hole, miss, &[], loaded, &[]);
        self.builder.seal_block(loaded);
        self.builder.seal_block(miss);
        self.builder.switch_to_block(loaded);
        self.builder.ins().store(
            MemFlagsData::new(),
            idx,
            slots_ptr,
            Offset32::new(std::mem::offset_of!(crux::object::ArraySlots, elem_len) as i32),
        );
        let new_length = crate::index_gate::number_from_index(&mut self.builder, idx);
        self.builder.ins().store(
            MemFlagsData::new(),
            new_length,
            slots_ptr,
            Offset32::new(std::mem::offset_of!(crux::object::ArraySlots, length) as i32),
        );
        let generation = self.builder.ins().load(
            types::I32,
            MemFlagsData::new(),
            obj_ptr,
            Offset32::new(std::mem::offset_of!(crux::JsObject, generation) as i32),
        );
        let new_generation = self.builder.ins().iadd_imm_u(generation, 1);
        self.builder.ins().store(
            MemFlagsData::new(),
            new_generation,
            obj_ptr,
            Offset32::new(std::mem::offset_of!(crux::JsObject, generation) as i32),
        );
        self.emit_intrinsic_value(popped, merge, this_ptr);
        self.builder.switch_to_block(miss);
        self.builder.ins().jump(helper, &[]);
        self.builder.seal_block(helper);
        self.builder.switch_to_block(helper);
        let result = self.emit_raw_call(self.sig_bool, Helper::ArrayPop, &[object])?;
        self.emit_intrinsic_hit(result, Value::hole().bits() as i64, slow, merge, this_ptr);
        Ok(())
    }

    /// The dense-Array OVERWRITE arm of the compiled computed store (G20): a
    /// canonical index Number below the materialized length writes an EXISTING
    /// element in place. The append arm only serves `index == length`, so
    /// `a[i] = v` over a filled array took the general helper on every store
    /// (`SetMemberComputed` 4.8M in `opcost/element_write.js` alone).
    ///
    /// The gates mirror `emit_dense_element_read_into` (the canonical index, the
    /// bounds, the non-hole element — a hole is spec-absent, so a fill needs
    /// [[Extensible]] and the chain verdict) plus the append arm's write
    /// discipline: while dense every element is a writable data property that
    /// shadows the whole chain, so there is no attribute or chain check; a
    /// registered prototype declines (the generation bump advances the elements
    /// protector for a prototype); and the store stays in machine code only when
    /// no write barrier can be needed (a young container or a non-heap value).
    /// The write is `elem_ptr[idx] = value` plus the generation bump — no length
    /// or cursor change, exactly the interpreter's `array_element_write_dense`
    /// in-place branch. Any decline jumps to `slow`; the write jumps to `merge`.
    fn emit_dense_element_store_into(
        &mut self,
        object: ClifValue,
        key: ClifValue,
        value: ClifValue,
        slow: Block,
        merge: Block,
    ) -> Result<(), Unsupported> {
        let inline = self.builder.create_block();
        let probe = self.builder.create_block();
        let key_ok_check = self.builder.create_block();
        let bounds = self.builder.create_block();
        let hole_check = self.builder.create_block();
        let value_check = self.builder.create_block();
        let fast_write = self.builder.create_block();
        self.builder.ins().jump(inline, &[]);
        self.builder.switch_to_block(inline);
        // Object tag: the packed prefix+Object pattern in one compare.
        let object_pattern = (crux::TAG_PREFIX >> 44) | crux::TAG_OBJECT;
        let tag_bits = self.builder.ins().ushr_imm_u(object, 44);
        let obj_ok = self
            .builder
            .ins()
            .icmp_imm_u(IntCC::Equal, tag_bits, object_pattern as i64);
        self.builder.ins().brif(obj_ok, probe, &[], slow, &[]);
        self.builder.seal_block(inline);
        // The dense gate: the object's `array_dense` cursor (non-null iff it is
        // a dense Array).
        self.builder.switch_to_block(probe);
        let obj_ptr = self
            .builder
            .ins()
            .band_imm_u(object, crux::PAYLOAD_MASK as i64);
        let obj_ptr = self.builder.ins().ishl_imm_u(obj_ptr, 4);
        let obj_ptr = self
            .builder
            .ins()
            .iadd_imm_s(obj_ptr, crux::heap::GCBOX_DATA_OFFSET as i64);
        let slots_base = self.builder.ins().load(
            types::I64,
            MemFlagsData::new(),
            obj_ptr,
            Offset32::new(std::mem::offset_of!(crux::JsObject, array_dense) as i32),
        );
        let slots_ok = self
            .builder
            .ins()
            .icmp_imm_u(IntCC::NotEqual, slots_base, 0);
        self.builder
            .ins()
            .brif(slots_ok, key_ok_check, &[], slow, &[]);
        self.builder.seal_block(probe);
        // The canonical-index gate (mirrors the read arm's).
        self.builder.switch_to_block(key_ok_check);
        let num = self.value_as_f64(key);
        let (idx, key_ok) = crate::index_gate::canonical_index(&mut self.builder, num);
        self.builder.ins().brif(key_ok, bounds, &[], slow, &[]);
        self.builder.seal_block(key_ok_check);
        // The bounds gate: `elem_len` is the authoritative materialized length.
        self.builder.switch_to_block(bounds);
        let slots_ptr = self
            .builder
            .ins()
            .iadd_imm_s(slots_base, crux::heap::GCBOX_DATA_OFFSET as i64);
        let elem_len = self.builder.ins().load(
            types::I64,
            MemFlagsData::new(),
            slots_ptr,
            Offset32::new(std::mem::offset_of!(crux::object::ArraySlots, elem_len) as i32),
        );
        let in_bounds = self
            .builder
            .ins()
            .icmp(IntCC::UnsignedLessThan, idx, elem_len);
        self.builder
            .ins()
            .brif(in_bounds, hole_check, &[], slow, &[]);
        self.builder.seal_block(bounds);
        // The element load: a hole is spec-absent (a fill is a define).
        self.builder.switch_to_block(hole_check);
        let elem_ptr = self.builder.ins().load(
            types::I64,
            MemFlagsData::new(),
            slots_ptr,
            Offset32::new(std::mem::offset_of!(crux::object::ArraySlots, elem_ptr) as i32),
        );
        let offset = self.builder.ins().ishl_imm_u(idx, 3);
        let addr = self.builder.ins().iadd(elem_ptr, offset);
        let bits = self
            .builder
            .ins()
            .load(types::I64, MemFlagsData::new(), addr, Offset32::new(0));
        let is_hole =
            self.builder
                .ins()
                .icmp_imm_u(IntCC::Equal, bits, crux::value::HOLE_BITS as i64);
        self.builder
            .ins()
            .brif(is_hole, slow, &[], value_check, &[]);
        self.builder.seal_block(hole_check);
        // The write discipline: no barrier needed, and not a registered
        // prototype (its generation bump advances the elements protector).
        self.builder.switch_to_block(value_check);
        let is_prototype = self.builder.ins().load(
            types::I8,
            MemFlagsData::new(),
            obj_ptr,
            Offset32::new(std::mem::offset_of!(crux::JsObject, is_prototype) as i32),
        );
        let not_prototype = self.builder.ins().icmp_imm_u(IntCC::Equal, is_prototype, 0);
        let value_tag = self.builder.ins().band_imm_u(value, crux::TAG_MASK as i64);
        let value_not_heap =
            self.builder
                .ins()
                .icmp_imm_u(IntCC::NotEqual, value_tag, crux::TAG_PREFIX as i64);
        let slots_young = self.box_ptr_is_young(slots_base);
        let barrier_ok = self.builder.ins().bor(slots_young, value_not_heap);
        let store_ok = self.builder.ins().band(not_prototype, barrier_ok);
        self.builder
            .ins()
            .brif(store_ok, fast_write, &[], slow, &[]);
        self.builder.seal_block(value_check);
        // The in-place write: `elements[idx] = value` and the generation bump
        // (the interpreter's discipline — invalidate the generation-keyed
        // element/length read cells). The length and the cursor are unchanged.
        self.builder.switch_to_block(fast_write);
        self.builder
            .ins()
            .store(MemFlagsData::new(), value, addr, 0);
        let generation_off = Offset32::new(std::mem::offset_of!(crux::JsObject, generation) as i32);
        let generation =
            self.builder
                .ins()
                .load(types::I32, MemFlagsData::new(), obj_ptr, generation_off);
        let new_generation = self.builder.ins().iadd_imm_u(generation, 1);
        self.builder
            .ins()
            .store(MemFlagsData::new(), new_generation, obj_ptr, generation_off);
        self.builder.ins().jump(merge, &[]);
        self.builder.seal_block(fast_write);
        Ok(())
    }

    /// The compiled fast-array cursor's inline advance (G17). `ForOfBegin`
    /// seeded `(array_slot, index_slot)` with the dense-Array fast verdict, so
    /// the common `for (const v of arr)` step reads the element straight from
    /// the array buffer — the index loop's shape — with no helper call. The
    /// gate mirrors `emit_dense_element_read_into` (a live `array_dense`
    /// cursor, the index below `elem_len`, a non-hole element). Any decline
    /// abandons the cursor (the array slot is set to `undefined`, so every
    /// later step takes the helper) after handing the Vm entry the index the
    /// inline path reached: `for_of_fast_next` syncs the entry and advances it
    /// through the shared `for_of_advance` core.
    fn emit_for_of_fast_bind(
        &mut self,
        slot: usize,
        back: Block,
        done: Block,
        cursor: (usize, usize),
    ) -> Result<(), Unsupported> {
        let (array_slot, index_slot) = cursor;
        let array = self.load_slot(array_slot);
        let object_pattern = (crux::TAG_PREFIX >> 44) | crux::TAG_OBJECT;
        let tag_bits = self.builder.ins().ushr_imm_u(array, 44);
        let obj_ok = self
            .builder
            .ins()
            .icmp_imm_u(IntCC::Equal, tag_bits, object_pattern as i64);
        let dense = self.builder.create_block();
        let helper_plain = self.builder.create_block();
        self.builder
            .ins()
            .brif(obj_ok, dense, &[], helper_plain, &[]);
        self.builder.seal_block(dense);
        self.builder.seal_block(helper_plain);
        // The live dense cursor: non-null iff the receiver is a dense Array.
        self.builder.switch_to_block(dense);
        let obj_ptr = self
            .builder
            .ins()
            .band_imm_u(array, crux::PAYLOAD_MASK as i64);
        let obj_ptr = self.builder.ins().ishl_imm_u(obj_ptr, 4);
        let obj_ptr = self
            .builder
            .ins()
            .iadd_imm_s(obj_ptr, crux::heap::GCBOX_DATA_OFFSET as i64);
        let dense_base = self.builder.ins().load(
            types::I64,
            MemFlagsData::new(),
            obj_ptr,
            Offset32::new(std::mem::offset_of!(crux::JsObject, array_dense) as i32),
        );
        let dense_ok = self
            .builder
            .ins()
            .icmp_imm_u(IntCC::NotEqual, dense_base, 0);
        let bounds = self.builder.create_block();
        let helper_sync = self.builder.create_block();
        self.builder
            .ins()
            .brif(dense_ok, bounds, &[], helper_sync, &[]);
        self.builder.seal_block(bounds);
        // The bounds gate: `elem_len` is the materialized length; a spilled
        // array or an index past it (a trailing hole) declines.
        self.builder.switch_to_block(bounds);
        let slots_ptr = self
            .builder
            .ins()
            .iadd_imm_s(dense_base, crux::heap::GCBOX_DATA_OFFSET as i64);
        let idx = self.load_slot(index_slot);
        let elem_len = self.builder.ins().load(
            types::I64,
            MemFlagsData::new(),
            slots_ptr,
            Offset32::new(std::mem::offset_of!(crux::object::ArraySlots, elem_len) as i32),
        );
        let in_bounds = self
            .builder
            .ins()
            .icmp(IntCC::UnsignedLessThan, idx, elem_len);
        let load_blk = self.builder.create_block();
        self.builder
            .ins()
            .brif(in_bounds, load_blk, &[], helper_sync, &[]);
        self.builder.seal_block(load_blk);
        // The element load: a hole is spec-absent and declines to the shared
        // core (a stored `undefined` is a real value and IS served).
        self.builder.switch_to_block(load_blk);
        let elem_ptr = self.builder.ins().load(
            types::I64,
            MemFlagsData::new(),
            slots_ptr,
            Offset32::new(std::mem::offset_of!(crux::object::ArraySlots, elem_ptr) as i32),
        );
        let offset = self.builder.ins().ishl_imm_u(idx, 3);
        let addr = self.builder.ins().iadd(elem_ptr, offset);
        let bits = self
            .builder
            .ins()
            .load(types::I64, MemFlagsData::new(), addr, Offset32::new(0));
        let is_hole =
            self.builder
                .ins()
                .icmp_imm_u(IntCC::Equal, bits, crux::value::HOLE_BITS as i64);
        let hit = self.builder.create_block();
        self.builder.ins().brif(is_hole, helper_sync, &[], hit, &[]);
        self.builder.seal_block(helper_sync);
        self.builder.seal_block(hit);
        // The hit: bind the frame slot, bump the cursor, and take the back edge
        // (no per-element helper call and no value-stack round trip).
        self.builder.switch_to_block(hit);
        self.store_slot(slot, bits);
        let next = self.builder.ins().iadd_imm_u(idx, 1);
        self.store_slot(index_slot, next);
        self.builder.ins().jump(back, &[]);
        // The first decline: abandon the cursor so every later step runs the
        // helper, after handing the entry the index the inline path reached.
        self.builder.switch_to_block(helper_sync);
        let undefined = self
            .builder
            .ins()
            .iconst(types::I64, Value::Undefined.bits() as i64);
        self.store_slot(array_slot, undefined);
        let slot_imm = self.builder.ins().iconst(types::I64, slot as i64);
        let sync_idx = self.load_slot(index_slot);
        let code = self.call_slow(
            self.sig_get_name,
            Helper::ForOfFastNext,
            &[slot_imm, sync_idx],
        )?;
        let is_elem = self.builder.ins().icmp_imm_u(IntCC::Equal, code, 1);
        self.builder.ins().brif(is_elem, back, &[], done, &[]);
        // The cursor is already gone (a non-Array receiver): the plain helper.
        self.builder.switch_to_block(helper_plain);
        let slot_imm = self.builder.ins().iconst(types::I64, slot as i64);
        let code = self.call_slow(self.sig_bool, Helper::ForOfNextBindLocal, &[slot_imm])?;
        let is_elem = self.builder.ins().icmp_imm_u(IntCC::Equal, code, 1);
        self.builder.ins().brif(is_elem, back, &[], done, &[]);
        Ok(())
    }

    /// The numeric-TypedArray arm of [`Self::emit_element_read`]: the read
    /// mirror of `emit_typed_array_store_inline` (which is Uint8-only; this
    /// serves every Number-content element kind). `obj_ptr` is the receiver's
    /// data pointer and `entry` the caller's already-sealed dispatch block.
    ///
    /// The gate mirrors the store's geometry check but is a READ gate: a
    /// detached buffer covers no element (the helper returns `undefined`), a
    /// RESIZABLE buffer is declined because a fixed view's `array_length` is
    /// only the effective length while the buffer has not shrunk below it, and
    /// a null data pointer declines before any load. `immutable` is
    /// deliberately NOT checked — reads of an immutable buffer are allowed.
    /// A *shared* buffer declines too: another agent thread may touch its
    /// bytes, so the helper reads them with per-byte relaxed atomics; every
    /// other block reads inline in both builds. The canonical-index key gate is
    /// the same as the dense arm's, and `idx < array_length` is
    /// `IsValidIntegerIndex` exactly: a non-resizable buffer's fixed view cannot
    /// shrink, and a non-resizable buffer's view is never auto-length.
    ///
    /// The element kind then dispatches to one conversion block per supported
    /// kind; Float16 (a soft-float decode) and BigInt64/BigUint64 (a BigInt
    /// allocation) are absent and decline. Any failure jumps to `legacy`; a hit
    /// writes `value_var` and jumps to `merge` (neither sealed here).
    #[allow(clippy::too_many_arguments)]
    fn emit_typed_array_read_into(
        &mut self,
        key: ClifValue,
        obj_ptr: ClifValue,
        entry: Block,
        value_var: Variable,
        legacy: Block,
        merge: Block,
    ) -> Result<(), Unsupported> {
        // (discriminant, element width in bytes, signed, float).
        const KINDS: [(u8, u8, bool, bool); 9] = [
            (crux::typed_array::ElementType::Uint8 as u8, 1, false, false),
            (
                crux::typed_array::ElementType::Uint8Clamped as u8,
                1,
                false,
                false,
            ),
            (crux::typed_array::ElementType::Int8 as u8, 1, true, false),
            (crux::typed_array::ElementType::Int16 as u8, 2, true, false),
            (
                crux::typed_array::ElementType::Uint16 as u8,
                2,
                false,
                false,
            ),
            (crux::typed_array::ElementType::Int32 as u8, 4, true, false),
            (
                crux::typed_array::ElementType::Uint32 as u8,
                4,
                false,
                false,
            ),
            (
                crux::typed_array::ElementType::Float32 as u8,
                4,
                false,
                true,
            ),
            (
                crux::typed_array::ElementType::Float64 as u8,
                8,
                false,
                true,
            ),
        ];
        self.builder.switch_to_block(entry);
        let geom = self.builder.create_block();
        let key_gate = self.builder.create_block();
        let mut tests: Vec<Block> = Vec::with_capacity(KINDS.len());
        let mut convs: Vec<Block> = Vec::with_capacity(KINDS.len());
        for _ in 0..KINDS.len() {
            tests.push(self.builder.create_block());
            convs.push(self.builder.create_block());
        }
        // The typed-array gate: the object's `typed_array` cell (the slots box
        // base, or 0 when the object is not Integer-Indexed).
        let slots_base = self.builder.ins().load(
            types::I64,
            MemFlagsData::new(),
            obj_ptr,
            Offset32::new(std::mem::offset_of!(crux::JsObject, typed_array) as i32),
        );
        let slots_ok = self
            .builder
            .ins()
            .icmp_imm_u(IntCC::NotEqual, slots_base, 0);
        self.builder.ins().brif(slots_ok, geom, &[], legacy, &[]);
        self.builder.seal_block(geom);
        self.builder.switch_to_block(geom);
        let slots_ptr = self
            .builder
            .ins()
            .iadd_imm_s(slots_base, crux::heap::GCBOX_DATA_OFFSET as i64);
        let etype = self.builder.ins().load(
            types::I8,
            MemFlagsData::new(),
            slots_ptr,
            Offset32::new(std::mem::offset_of!(crux::object::TypedArraySlots, element_type) as i32),
        );
        const STATE_OFFSET: usize = std::mem::offset_of!(crux::object::TypedArraySlots, buffer)
            + std::mem::offset_of!(crux::typed_array::SharedBuffer, state);
        const FLAGS_OFFSET: usize = std::mem::offset_of!(crux::object::TypedArraySlots, buffer)
            + std::mem::offset_of!(crux::typed_array::SharedBuffer, flags);
        let state_addr = self.builder.ins().load(
            types::I64,
            MemFlagsData::new(),
            slots_ptr,
            Offset32::new(STATE_OFFSET as i32),
        );
        let flags_addr = self.builder.ins().load(
            types::I64,
            MemFlagsData::new(),
            slots_ptr,
            Offset32::new(FLAGS_OFFSET as i32),
        );
        let data = self.builder.ins().load(
            types::I64,
            MemFlagsData::new(),
            state_addr,
            Offset32::new(std::mem::offset_of!(crux::typed_array::BlockState, data) as i32),
        );
        let detached = self.builder.ins().load(
            types::I8,
            MemFlagsData::new(),
            flags_addr,
            Offset32::new(std::mem::offset_of!(crux::typed_array::BufferFlags, detached) as i32),
        );
        let resizable = self.builder.ins().load(
            types::I8,
            MemFlagsData::new(),
            flags_addr,
            Offset32::new(std::mem::offset_of!(crux::typed_array::BufferFlags, resizable) as i32),
        );
        // A SharedArrayBuffer may be touched by another agent thread, so its
        // non-atomic inline read would race; the helper reads a shared block
        // with per-byte relaxed atomics. Every other block takes the plain
        // inline read in both builds.
        let is_shared = self.builder.ins().load(
            types::I8,
            MemFlagsData::new(),
            flags_addr,
            Offset32::new(std::mem::offset_of!(crux::typed_array::BufferFlags, is_shared) as i32),
        );
        let arr_len = self.builder.ins().load(
            types::I64,
            MemFlagsData::new(),
            slots_ptr,
            Offset32::new(std::mem::offset_of!(crux::object::TypedArraySlots, array_length) as i32),
        );
        let byte_offset = self.builder.ins().load(
            types::I64,
            MemFlagsData::new(),
            slots_ptr,
            Offset32::new(std::mem::offset_of!(crux::object::TypedArraySlots, byte_offset) as i32),
        );
        let det_ok = self.builder.ins().icmp_imm_u(IntCC::Equal, detached, 0);
        let res_ok = self.builder.ins().icmp_imm_u(IntCC::Equal, resizable, 0);
        let shared_ok = self.builder.ins().icmp_imm_u(IntCC::Equal, is_shared, 0);
        let has_data = self.builder.ins().icmp_imm_u(IntCC::NotEqual, data, 0);
        let geom_ok = self.builder.ins().band(det_ok, res_ok);
        let geom_ok = self.builder.ins().band(geom_ok, shared_ok);
        let geom_ok = self.builder.ins().band(geom_ok, has_data);
        self.builder.ins().brif(geom_ok, key_gate, &[], legacy, &[]);
        self.builder.seal_block(key_gate);
        // The key gate + bounds (identical to the dense arm's gate, plus the
        // element-count bound).
        self.builder.switch_to_block(key_gate);
        let num = self.value_as_f64(key);
        let (idx, key_ok) = crate::index_gate::canonical_index(&mut self.builder, num);
        let in_bounds = self
            .builder
            .ins()
            .icmp(IntCC::UnsignedLessThan, idx, arr_len);
        let read_ok = self.builder.ins().band(key_ok, in_bounds);
        let base = self.builder.ins().iadd(data, byte_offset);
        self.builder.ins().brif(read_ok, tests[0], &[], legacy, &[]);
        self.builder.seal_block(tests[0]);
        // The element-kind dispatch: one test per supported kind, chained; the
        // last kind's miss is `legacy`.
        for i in 0..KINDS.len() {
            self.builder.switch_to_block(tests[i]);
            let matches = self
                .builder
                .ins()
                .icmp_imm_u(IntCC::Equal, etype, KINDS[i].0 as i64);
            let next = if i + 1 < KINDS.len() {
                tests[i + 1]
            } else {
                legacy
            };
            self.builder.ins().brif(matches, convs[i], &[], next, &[]);
            self.builder.seal_block(convs[i]);
            if i + 1 < KINDS.len() {
                self.builder.seal_block(tests[i + 1]);
            }
        }
        for (i, &(_, width, signed, float)) in KINDS.iter().enumerate() {
            self.builder.switch_to_block(convs[i]);
            let shift = match width {
                1 => 0,
                2 => 1,
                4 => 2,
                _ => 3,
            };
            let scaled = if shift == 0 {
                idx
            } else {
                self.builder.ins().ishl_imm_u(idx, shift)
            };
            let addr = self.builder.ins().iadd(base, scaled);
            let bits = if float {
                self.emit_typed_element_float(addr, width)
            } else {
                self.emit_typed_element_number(addr, width, signed)
            };
            self.builder.def_var(value_var, bits);
            self.builder.ins().jump(merge, &[]);
        }
        Ok(())
    }

    /// Load a numeric TypedArray element at `addr` and convert it to NaN-boxed
    /// Number bits: `width` bytes, `signed` selecting sign- vs zero-extension.
    /// Only the integer kinds reach here (a float kind goes through
    /// [`Self::emit_typed_element_float`]), so `width` is 1, 2, or 4.
    fn emit_typed_element_number(&mut self, addr: ClifValue, width: u8, signed: bool) -> ClifValue {
        debug_assert!(width < 8, "8-byte integer elements are BigInt (declined)");
        let loaded = match width {
            1 => self
                .builder
                .ins()
                .load(types::I8, MemFlagsData::new(), addr, Offset32::new(0)),
            2 => self
                .builder
                .ins()
                .load(types::I16, MemFlagsData::new(), addr, Offset32::new(0)),
            _ => self
                .builder
                .ins()
                .load(types::I32, MemFlagsData::new(), addr, Offset32::new(0)),
        };
        let wide = if signed {
            self.builder.ins().sextend(types::I64, loaded)
        } else {
            self.builder.ins().uextend(types::I64, loaded)
        };
        let num = if signed {
            self.builder.ins().fcvt_from_sint(types::F64, wide)
        } else {
            crate::index_gate::number_from_index(&mut self.builder, wide)
        };
        self.builder
            .ins()
            .bitcast(types::I64, MemFlagsData::new(), num)
    }

    /// Load a Float32/Float64 TypedArray element at `addr` as NaN-boxed Number
    /// bits (a Float64's stored bytes are already its Number bits; a Float32
    /// widens). The raw bits are canonicalized because a buffer can hold a
    /// quiet NaN whose pattern collides with the tag region (see
    /// [`crate::index_gate::canonical_float_bits`]).
    fn emit_typed_element_float(&mut self, addr: ClifValue, width: u8) -> ClifValue {
        let bits = if width == 4 {
            let raw =
                self.builder
                    .ins()
                    .load(types::I32, MemFlagsData::new(), addr, Offset32::new(0));
            let narrow = self
                .builder
                .ins()
                .bitcast(types::F32, MemFlagsData::new(), raw);
            let wide = self.builder.ins().fpromote(types::F64, narrow);
            self.builder
                .ins()
                .bitcast(types::I64, MemFlagsData::new(), wide)
        } else {
            self.builder
                .ins()
                .load(types::I64, MemFlagsData::new(), addr, Offset32::new(0))
        };
        crate::index_gate::canonical_float_bits(&mut self.builder, bits)
    }

    /// The inline dense-array append gate (gap-close M1 C), shared by the
    /// step `AssignMemberComputed` and the register `StoreMemberComputed`
    /// emissions: verify the receiver is a dense Array (`array_dense`), the
    /// key a canonical index Number equal to `slots.length`, then run the
    /// stateful append through the narrow `dense_array_append` helper. A
    /// stored append jumps to `merge`; any gate failure or a helper 0 jumps
    /// to `legacy` (the caller emits its fallback there). The gate blocks
    /// are created and sealed; on return the current block is the sealed
    /// `append` block — the caller then emits `legacy` and switches to
    /// `merge` (both created by the caller; their predecessors are the
    /// gate's exits plus the caller's legacy fall-through, so they seal at
    /// `seal_all_blocks`).
    fn emit_dense_array_append_inline(
        &mut self,
        object: ClifValue,
        key: ClifValue,
        value: ClifValue,
        legacy: Block,
        merge: Block,
    ) -> Result<(), Unsupported> {
        let inline = self.builder.create_block();
        let probe = self.builder.create_block();
        let key_ok_check = self.builder.create_block();
        let len_check = self.builder.create_block();
        let append = self.builder.create_block();
        let verdict = self.builder.create_block();
        let room = self.builder.create_block();
        let fast_write = self.builder.create_block();
        let helper = self.builder.create_block();
        let idx_var = self.builder.declare_var(types::I64);
        self.builder.ins().jump(inline, &[]);
        // Object tag: a tagged value is `TAG_PREFIX | (tag << 44) | payload`,
        // so shifting the top 20 bits down and comparing against the packed
        // prefix+Object-tag pattern checks the heap prefix AND the Object tag
        // in one compare.
        self.builder.switch_to_block(inline);
        let object_pattern = (crux::TAG_PREFIX >> 44) | crux::TAG_OBJECT;
        let tag_bits = self.builder.ins().ushr_imm_u(object, 44);
        let obj_ok = self
            .builder
            .ins()
            .icmp_imm_u(IntCC::Equal, tag_bits, object_pattern as i64);
        self.builder.ins().brif(obj_ok, probe, &[], legacy, &[]);
        self.builder.seal_block(inline);
        // The dense gate: the object's `array_dense` cell (the ArraySlots
        // box base, or 0 when not a dense Array).
        self.builder.switch_to_block(probe);
        let obj_ptr = self
            .builder
            .ins()
            .band_imm_u(object, crux::PAYLOAD_MASK as i64);
        let obj_ptr = self.builder.ins().ishl_imm_u(obj_ptr, 4);
        let obj_ptr = self
            .builder
            .ins()
            .iadd_imm_s(obj_ptr, crux::heap::GCBOX_DATA_OFFSET as i64);
        let slots_base = self.builder.ins().load(
            types::I64,
            MemFlagsData::new(),
            obj_ptr,
            Offset32::new(std::mem::offset_of!(crux::JsObject, array_dense) as i32),
        );
        let slots_ok = self
            .builder
            .ins()
            .icmp_imm_u(IntCC::NotEqual, slots_base, 0);
        self.builder
            .ins()
            .brif(slots_ok, key_ok_check, &[], legacy, &[]);
        self.builder.seal_block(probe);
        // The canonical-index gate (see `index_gate::canonical_index`).
        self.builder.switch_to_block(key_ok_check);
        let num = self.value_as_f64(key);
        let (idx, key_ok) = crate::index_gate::canonical_index(&mut self.builder, num);
        self.builder.def_var(idx_var, idx);
        self.builder.ins().brif(key_ok, len_check, &[], legacy, &[]);
        self.builder.seal_block(key_ok_check);
        // The append gate: index == slots.length (the key is the canonical
        // dense-append position; updates, hole-fills, and grows fall
        // through to the caller's legacy path).
        self.builder.switch_to_block(len_check);
        let slots_ptr = self
            .builder
            .ins()
            .iadd_imm_s(slots_base, crux::heap::GCBOX_DATA_OFFSET as i64);
        let length = self.builder.ins().load(
            types::F64,
            MemFlagsData::new(),
            slots_ptr,
            Offset32::new(std::mem::offset_of!(crux::object::ArraySlots, length) as i32),
        );
        let idx = self.builder.use_var(idx_var);
        // `idx` round-trips back to the key exactly (the gate proved it), so
        // the append-position test compares against the key's own f64.
        let back = crate::index_gate::number_from_index(&mut self.builder, idx);
        let append_ok = self.builder.ins().fcmp(FloatCC::Equal, back, length);
        // A2/A6: this store writes without the write barrier, which is sound
        // exactly when the edge it could create cannot exist — only a *heap*
        // value is an edge at all, and only into an *old* container. Testing the
        // value's tag first keeps primitive appends inline whatever the array's
        // age; a container-only guard sent every append to the helper once the
        // array had been promoted (measured 17ms vs 11ms per 1M appends, vs 11ms
        // for the same loop against a young array). The check lives here, not in
        // the earlier gate: `slots_base` is only known to be non-null past the
        // dense gate above (Cranelift evaluates the load eagerly, so testing it
        // earlier would fault on a non-array receiver).
        let value_tag = self.builder.ins().band_imm_u(value, crux::TAG_MASK as i64);
        let value_not_heap =
            self.builder
                .ins()
                .icmp_imm_u(IntCC::NotEqual, value_tag, crux::TAG_PREFIX as i64);
        let slots_young = self.box_ptr_is_young(slots_base);
        let keep_inline = self.builder.ins().bor(slots_young, value_not_heap);
        let append_ok = self.builder.ins().band(append_ok, keep_inline);
        self.builder.ins().brif(append_ok, append, &[], legacy, &[]);
        self.builder.seal_block(len_check);
        // The inline append (Phase C). The gate has proved a dense Array with
        // a canonical index equal to its length; re-verify the two things the
        // `DenseArrayAppend` helper would otherwise check — [[Extensible]] and
        // the cached clean-chain verdict — then write the element and update
        // the cursor / length / generation in machine code. The FFI call
        // boundary (spill and reload of every live loop value) was the
        // dominant cost of the store; every failure falls to `helper` (the
        // narrow append) and then to `legacy`.
        self.builder.switch_to_block(append);
        let extensible = self.builder.ins().load(
            types::I8,
            MemFlagsData::new(),
            obj_ptr,
            Offset32::new(std::mem::offset_of!(crux::JsObject, extensible) as i32),
        );
        let is_prototype = self.builder.ins().load(
            types::I8,
            MemFlagsData::new(),
            obj_ptr,
            Offset32::new(std::mem::offset_of!(crux::JsObject, is_prototype) as i32),
        );
        let ext_ok = self
            .builder
            .ins()
            .icmp_imm_u(IntCC::NotEqual, extensible, 0);
        // A registered prototype's own element writes advance the elements
        // protector (the interpreter does it through `bump_generation`), which
        // the inline fast path does not, so it must fall to the helper.
        let not_prototype = self.builder.ins().icmp_imm_u(IntCC::Equal, is_prototype, 0);
        let gate_ok = self.builder.ins().band(ext_ok, not_prototype);
        self.builder.ins().brif(gate_ok, verdict, &[], helper, &[]);
        // The verdict: the epoch at which the clean two-link chain was recorded
        // is still the live elements-protector epoch, so no registered
        // prototype gained an index property and no prototype link was
        // reassigned since. One load + compare replaces the two-link walk; a
        // mismatch falls to the helper (which re-walks and re-records).
        let scc = std::mem::offset_of!(crux::JsObject, store_chain_clean) as i32;
        let generation_off = Offset32::new(std::mem::offset_of!(crux::JsObject, generation) as i32);
        self.builder.switch_to_block(verdict);
        let recorded =
            self.builder
                .ins()
                .load(types::I64, MemFlagsData::new(), obj_ptr, Offset32::new(scc));
        let epoch_addr = self.builder.ins().iconst(
            types::I64,
            std::ptr::addr_of!(crux::object::PROTOTYPE_EPOCH) as i64,
        );
        let epoch = self
            .builder
            .ins()
            .load(types::I64, MemFlagsData::new(), epoch_addr, 0);
        let has_verdict = self.builder.ins().icmp_imm_u(IntCC::NotEqual, recorded, 0);
        let epoch_ok = self.builder.ins().icmp(IntCC::Equal, recorded, epoch);
        let verdict_ok = self.builder.ins().band(has_verdict, epoch_ok);
        self.builder.ins().brif(verdict_ok, room, &[], helper, &[]);
        self.builder.seal_block(verdict);
        // The cursor: the append must land at the materialized end with the
        // buffer already holding capacity (a grow falls to the helper).
        self.builder.switch_to_block(room);
        let elem_len = self.builder.ins().load(
            types::I64,
            MemFlagsData::new(),
            slots_ptr,
            Offset32::new(std::mem::offset_of!(crux::object::ArraySlots, elem_len) as i32),
        );
        let elem_cap = self.builder.ins().load(
            types::I64,
            MemFlagsData::new(),
            slots_ptr,
            Offset32::new(std::mem::offset_of!(crux::object::ArraySlots, elem_cap) as i32),
        );
        let at_end = self.builder.ins().icmp(IntCC::Equal, elem_len, idx);
        let has_room = self
            .builder
            .ins()
            .icmp(IntCC::UnsignedLessThan, elem_len, elem_cap);
        let room_ok = self.builder.ins().band(at_end, has_room);
        self.builder
            .ins()
            .brif(room_ok, fast_write, &[], helper, &[]);
        self.builder.seal_block(room);
        // fast_write: elements[len] = value; len += 1; length = idx + 1;
        // generation += 1 (the interpreter discipline — invalidate the
        // generation-keyed element/length read cells).
        self.builder.switch_to_block(fast_write);
        let elem_ptr = self.builder.ins().load(
            types::I64,
            MemFlagsData::new(),
            slots_ptr,
            Offset32::new(std::mem::offset_of!(crux::object::ArraySlots, elem_ptr) as i32),
        );
        let elem_size = self
            .builder
            .ins()
            .iconst(types::I64, std::mem::size_of::<crux::value::Value>() as i64);
        let byte_off = self.builder.ins().imul(elem_len, elem_size);
        let dest = self.builder.ins().iadd(elem_ptr, byte_off);
        self.builder
            .ins()
            .store(MemFlagsData::new(), value, dest, 0);
        let one = self.builder.ins().iconst(types::I64, 1);
        let new_len = self.builder.ins().iadd(elem_len, one);
        self.builder.ins().store(
            MemFlagsData::new(),
            new_len,
            slots_ptr,
            Offset32::new(std::mem::offset_of!(crux::object::ArraySlots, elem_len) as i32),
        );
        let one_f = self.builder.ins().f64const(1.0);
        let new_length = self.builder.ins().fadd(back, one_f);
        self.builder.ins().store(
            MemFlagsData::new(),
            new_length,
            slots_ptr,
            Offset32::new(std::mem::offset_of!(crux::object::ArraySlots, length) as i32),
        );
        let generation =
            self.builder
                .ins()
                .load(types::I32, MemFlagsData::new(), obj_ptr, generation_off);
        let new_generation = self.builder.ins().iadd_imm_u(generation, 1);
        self.builder
            .ins()
            .store(MemFlagsData::new(), new_generation, obj_ptr, generation_off);
        self.builder.ins().jump(merge, &[]);
        self.builder.seal_block(fast_write);
        // The narrow append helper (raw — it cannot set the pending byte):
        // re-runs the checks above for a grow, a spilled buffer, or a
        // stale/re-corded chain verdict.
        self.builder.switch_to_block(helper);
        let idx = self.builder.use_var(idx_var);
        let ok = self.emit_raw_call(
            self.sig_binary,
            Helper::DenseArrayAppend,
            &[object, idx, value],
        )?;
        let hit = self.builder.ins().icmp_imm_u(IntCC::Equal, ok, 1);
        self.builder.ins().brif(hit, merge, &[], legacy, &[]);
        self.builder.seal_block(helper);
        Ok(())
    }

    /// The machine typed-array element store (gap-close M5c), shared by the
    /// step `AssignMemberComputed` and the register `StoreMemberComputed`
    /// emissions: gate the receiver to a fixed-length `Uint8Array` over a
    /// live, writable, non-resizable buffer, the key to a canonical index
    /// Number below `slots.array_length`, and the value to an integral
    /// Number in [0, 255]; then write the byte straight into the block at
    /// `data + byte_offset + index`.
    ///
    /// The gate re-reads the live buffer geometry (the byte base and the
    /// detached/immutable/resizable flags) from the shared `BlockState` box
    /// on every store, so a helper that detaches, freezes, or resizes the
    /// buffer between stores is picked up; the machine write is a pure byte
    /// store (no coercion ran — the value is a Number, and the write never
    /// runs user code), so a gate failure can always fall back to `legacy`
    /// (the caller re-runs the full IntegerIndexedElementSet and nothing
    /// observable happened on the fast attempt).
    ///
    /// Emitted in both builds. A *shared* buffer's bytes may be touched by
    /// another agent thread, so its non-atomic machine write would race; the
    /// gate reads the live `is_shared` flag and declines it to the helper
    /// (which does per-byte relaxed atomics). Every other block takes the
    /// plain write, exactly as the runtime's own `write` does. The internal
    /// blocks are created and sealed here; on return the current block is the
    /// sealed `store` block — the caller emits `legacy` and switches to
    /// `merge` (both created by the caller; their predecessors are this
    /// gate's exits plus the caller's other paths, so they seal at
    /// `seal_all_blocks`).
    fn emit_typed_array_store_inline(
        &mut self,
        object: ClifValue,
        key: ClifValue,
        value: ClifValue,
        legacy: Block,
        merge: Block,
    ) -> Result<(), Unsupported> {
        // (discriminant, element width in bytes, signed, float, min, max) —
        // the same table the optimizing tier's store and the read's
        // `emit_typed_array_read_into` use, so both tiers cover the same Number
        // element kinds. An integer kind inlines only an integral value inside
        // [min, max] (the helper wraps otherwise); a float kind inlines a
        // finite Number (the helper handles NaN/inf and a non-Number's
        // coercion).
        const KINDS: [(u8, u8, bool, bool, f64, f64); 9] = [
            (
                crux::typed_array::ElementType::Uint8 as u8,
                1,
                false,
                false,
                0.0,
                255.0,
            ),
            (
                crux::typed_array::ElementType::Uint8Clamped as u8,
                1,
                false,
                false,
                0.0,
                255.0,
            ),
            (
                crux::typed_array::ElementType::Int8 as u8,
                1,
                true,
                false,
                -128.0,
                127.0,
            ),
            (
                crux::typed_array::ElementType::Int16 as u8,
                2,
                true,
                false,
                -32768.0,
                32767.0,
            ),
            (
                crux::typed_array::ElementType::Uint16 as u8,
                2,
                false,
                false,
                0.0,
                65535.0,
            ),
            (
                crux::typed_array::ElementType::Int32 as u8,
                4,
                true,
                false,
                -2147483648.0,
                2147483647.0,
            ),
            (
                crux::typed_array::ElementType::Uint32 as u8,
                4,
                false,
                false,
                0.0,
                4294967295.0,
            ),
            (
                crux::typed_array::ElementType::Float32 as u8,
                4,
                false,
                true,
                f64::NEG_INFINITY,
                f64::INFINITY,
            ),
            (
                crux::typed_array::ElementType::Float64 as u8,
                8,
                false,
                true,
                f64::NEG_INFINITY,
                f64::INFINITY,
            ),
        ];
        let tag = self.builder.create_block();
        let probe = self.builder.create_block();
        let loads = self.builder.create_block();
        let key_gate = self.builder.create_block();
        // `SLAG_TA_STORE_ALL_KINDS=0` restores the pre-extension Uint8-only gate
        // for a same-binary A/B (the dispatch then only ever admits Uint8).
        let all_kinds = {
            static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
            *ON.get_or_init(|| std::env::var("SLAG_TA_STORE_ALL_KINDS").map_or(true, |v| v != "0"))
        };
        let mut tests = Vec::with_capacity(KINDS.len());
        let mut bodies = Vec::with_capacity(KINDS.len());
        for _ in 0..KINDS.len() {
            tests.push(self.builder.create_block());
            bodies.push(self.builder.create_block());
        }
        self.builder.ins().jump(tag, &[]);
        // Object tag: heap prefix + Object tag (same gate as the dense
        // append — the object here may be a plain value).
        self.builder.switch_to_block(tag);
        let is_heap = self.builder.ins().band_imm_u(object, crux::TAG_MASK as i64);
        let is_heap = self
            .builder
            .ins()
            .icmp_imm_u(IntCC::Equal, is_heap, crux::TAG_PREFIX as i64);
        let tag_bits = self.builder.ins().ushr_imm_u(object, 44);
        let tag_bits = self.builder.ins().band_imm_u(tag_bits, 0xF);
        let tag_obj =
            self.builder
                .ins()
                .icmp_imm_u(IntCC::Equal, tag_bits, crux::TAG_OBJECT as i64);
        let obj_ok = self.builder.ins().band(is_heap, tag_obj);
        self.builder.ins().brif(obj_ok, probe, &[], legacy, &[]);
        self.builder.seal_block(tag);
        // The typed-array gate: the object's `typed_array` cell (the slots
        // box base, or 0 when the object is not Integer-Indexed).
        self.builder.switch_to_block(probe);
        let obj_ptr = self
            .builder
            .ins()
            .band_imm_u(object, crux::PAYLOAD_MASK as i64);
        let obj_ptr = self.builder.ins().ishl_imm_u(obj_ptr, 4);
        let obj_ptr = self
            .builder
            .ins()
            .iadd_imm_s(obj_ptr, crux::heap::GCBOX_DATA_OFFSET as i64);
        let slots_base = self.builder.ins().load(
            types::I64,
            MemFlagsData::new(),
            obj_ptr,
            Offset32::new(std::mem::offset_of!(crux::JsObject, typed_array) as i32),
        );
        let slots_ok = self
            .builder
            .ins()
            .icmp_imm_u(IntCC::NotEqual, slots_base, 0);
        self.builder.ins().brif(slots_ok, loads, &[], legacy, &[]);
        self.builder.seal_block(probe);
        // The geometry block: all the per-store loads issue together, right
        // after the slots pointer is known, so their latencies overlap the
        // key/value gates below. The element type (Uint8 only — a
        // byte-valued Number writes its own byte), the buffer geometry from
        // the shared BlockState box (the live data base; not
        // detached/immutable/resizable — a helper that detaches, freezes, or
        // resizes the buffer mid-run is picked up here), the view's fixed
        // length, and the byte offset.
        self.builder.switch_to_block(loads);
        let slots_ptr = self
            .builder
            .ins()
            .iadd_imm_s(slots_base, crux::heap::GCBOX_DATA_OFFSET as i64);
        let etype = self.builder.ins().load(
            types::I8,
            MemFlagsData::new(),
            slots_ptr,
            Offset32::new(std::mem::offset_of!(crux::object::TypedArraySlots, element_type) as i32),
        );
        // `etype` feeds the element-kind dispatch below.
        const STATE_OFFSET: usize = std::mem::offset_of!(crux::object::TypedArraySlots, buffer)
            + std::mem::offset_of!(crux::typed_array::SharedBuffer, state);
        const FLAGS_OFFSET: usize = std::mem::offset_of!(crux::object::TypedArraySlots, buffer)
            + std::mem::offset_of!(crux::typed_array::SharedBuffer, flags);
        let state_addr = self.builder.ins().load(
            types::I64,
            MemFlagsData::new(),
            slots_ptr,
            Offset32::new(STATE_OFFSET as i32),
        );
        let flags_addr = self.builder.ins().load(
            types::I64,
            MemFlagsData::new(),
            slots_ptr,
            Offset32::new(FLAGS_OFFSET as i32),
        );
        let data = self.builder.ins().load(
            types::I64,
            MemFlagsData::new(),
            state_addr,
            Offset32::new(std::mem::offset_of!(crux::typed_array::BlockState, data) as i32),
        );
        let detached = self.builder.ins().load(
            types::I8,
            MemFlagsData::new(),
            flags_addr,
            Offset32::new(std::mem::offset_of!(crux::typed_array::BufferFlags, detached) as i32),
        );
        let immutable = self.builder.ins().load(
            types::I8,
            MemFlagsData::new(),
            flags_addr,
            Offset32::new(std::mem::offset_of!(crux::typed_array::BufferFlags, immutable) as i32),
        );
        let resizable = self.builder.ins().load(
            types::I8,
            MemFlagsData::new(),
            flags_addr,
            Offset32::new(std::mem::offset_of!(crux::typed_array::BufferFlags, resizable) as i32),
        );
        // A SharedArrayBuffer may be touched by another agent thread; the
        // helper does its per-byte atomic stores, so the non-atomic inline
        // write declines it. Every other block takes the plain inline write in
        // both builds.
        let is_shared = self.builder.ins().load(
            types::I8,
            MemFlagsData::new(),
            flags_addr,
            Offset32::new(std::mem::offset_of!(crux::typed_array::BufferFlags, is_shared) as i32),
        );
        let arr_len = self.builder.ins().load(
            types::I64,
            MemFlagsData::new(),
            slots_ptr,
            Offset32::new(std::mem::offset_of!(crux::object::TypedArraySlots, array_length) as i32),
        );
        let byte_offset = self.builder.ins().load(
            types::I64,
            MemFlagsData::new(),
            slots_ptr,
            Offset32::new(std::mem::offset_of!(crux::object::TypedArraySlots, byte_offset) as i32),
        );
        let det_ok = self.builder.ins().icmp_imm_u(IntCC::Equal, detached, 0);
        let imm_ok = self.builder.ins().icmp_imm_u(IntCC::Equal, immutable, 0);
        let res_ok = self.builder.ins().icmp_imm_u(IntCC::Equal, resizable, 0);
        let shared_ok = self.builder.ins().icmp_imm_u(IntCC::Equal, is_shared, 0);
        let clear_ok = self.builder.ins().band(det_ok, imm_ok);
        let clear_ok = self.builder.ins().band(clear_ok, res_ok);
        let clear_ok = self.builder.ins().band(clear_ok, shared_ok);
        let has_data = self.builder.ins().icmp_imm_u(IntCC::NotEqual, data, 0);
        let geom_ok = self.builder.ins().band(clear_ok, has_data);
        let geom_ok = if all_kinds {
            geom_ok
        } else {
            let is_u8 = self
                .builder
                .ins()
                .icmp_imm_u(IntCC::Equal, etype, KINDS[0].0 as i64);
            self.builder.ins().band(geom_ok, is_u8)
        };
        self.builder.ins().brif(geom_ok, key_gate, &[], legacy, &[]);
        self.builder.seal_block(loads);
        // The canonical-index key gate (the same as the dense arm's, plus the
        // element-count bound). `canonical_index` rejects a non-integral or
        // out-of-range Number (a heap key's bits decode as NaN, which also
        // fails), so no float-to-int conversion runs on a non-Number.
        self.builder.switch_to_block(key_gate);
        let base = self.builder.ins().iadd(data, byte_offset);
        let num = self.value_as_f64(key);
        let (idx, key_ok) = crate::index_gate::canonical_index(&mut self.builder, num);
        let in_bounds = self
            .builder
            .ins()
            .icmp(IntCC::UnsignedLessThan, idx, arr_len);
        let write_ok = self.builder.ins().band(key_ok, in_bounds);
        self.builder
            .ins()
            .brif(write_ok, tests[0], &[], legacy, &[]);
        // The element-kind dispatch: one test per supported kind, chained; the
        // last kind's miss is `legacy`.
        self.builder.seal_block(tests[0]);
        for i in 0..KINDS.len() {
            self.builder.switch_to_block(tests[i]);
            let matches = self
                .builder
                .ins()
                .icmp_imm_u(IntCC::Equal, etype, KINDS[i].0 as i64);
            let next = if i + 1 < KINDS.len() {
                tests[i + 1]
            } else {
                legacy
            };
            self.builder.ins().brif(matches, bodies[i], &[], next, &[]);
            self.builder.seal_block(bodies[i]);
            if i + 1 < KINDS.len() {
                self.builder.seal_block(tests[i + 1]);
            }
        }
        // The value gate + store, one body per kind. A Number's bits decode as
        // an f64; a non-Number's bits decode as NaN, which every gate below
        // rejects (the finite-range float test and the integer round trip), so
        // the helper keeps the coercion of a true non-Number value.
        for (i, &(_, width, signed, float, vmin, vmax)) in KINDS.iter().enumerate() {
            self.builder.switch_to_block(bodies[i]);
            let vnum = self.value_as_f64(value);
            let lo = self.builder.ins().f64const(vmin);
            let hi = self.builder.ins().f64const(vmax);
            let write = self.builder.create_block();
            let mut int_conv: Option<ClifValue> = None;
            if float {
                // A finite Number only: an ordered comparison is false for NaN
                // (also how a heap value's bits decode) and the infinities, so
                // those go to the helper.
                let gt = self.builder.ins().fcmp(FloatCC::GreaterThan, vnum, lo);
                let lt = self.builder.ins().fcmp(FloatCC::LessThan, vnum, hi);
                let ok = self.builder.ins().band(gt, lt);
                self.builder.ins().brif(ok, write, &[], legacy, &[]);
            } else {
                let ge = self
                    .builder
                    .ins()
                    .fcmp(FloatCC::GreaterThanOrEqual, vnum, lo);
                let le = self.builder.ins().fcmp(FloatCC::LessThanOrEqual, vnum, hi);
                // The saturating conversion never traps on a heap value's NaN
                // bits; the round trip then rejects them, and an out-of-range
                // or fractional value declines to the helper (which wraps).
                let conv = if signed {
                    self.builder.ins().fcvt_to_sint_sat(types::I64, vnum)
                } else {
                    crate::index_gate::index_from_number(&mut self.builder, vnum)
                };
                int_conv = Some(conv);
                let vback = crate::index_gate::number_from_index(&mut self.builder, conv);
                let integral = self.builder.ins().fcmp(FloatCC::Equal, vback, vnum);
                let in_range = self.builder.ins().band(ge, le);
                let ok = self.builder.ins().band(in_range, integral);
                self.builder.ins().brif(ok, write, &[], legacy, &[]);
            }
            self.builder.seal_block(write);
            self.builder.switch_to_block(write);
            let shift = match width {
                1 => 0,
                2 => 1,
                4 => 2,
                _ => 3,
            };
            let scaled = if shift == 0 {
                idx
            } else {
                self.builder.ins().ishl_imm_u(idx, shift)
            };
            let addr = self.builder.ins().iadd(base, scaled);
            if float {
                if width == 4 {
                    let narrow = self.builder.ins().fdemote(types::F32, vnum);
                    let bits = self
                        .builder
                        .ins()
                        .bitcast(types::I32, MemFlagsData::new(), narrow);
                    self.builder
                        .ins()
                        .store(MemFlagsData::new(), bits, addr, Offset32::new(0));
                } else {
                    self.builder
                        .ins()
                        .store(MemFlagsData::new(), value, addr, Offset32::new(0));
                }
            } else {
                // The conversion is defined in the `bodies[i]` block above,
                // which dominates this `write` block.
                let conv = int_conv.expect("integer element kind converts");
                let narrowed = match width {
                    1 => self.builder.ins().ireduce(types::I8, conv),
                    2 => self.builder.ins().ireduce(types::I16, conv),
                    _ => self.builder.ins().ireduce(types::I32, conv),
                };
                self.builder
                    .ins()
                    .store(MemFlagsData::new(), narrowed, addr, Offset32::new(0));
            }
            self.builder.ins().jump(merge, &[]);
        }
        Ok(())
    }

    /// Cut 36: the direct-mapped global-value fast-cell read (the inline
    /// `LoadGlobal` kernel): validate the cell's name and captured version
    /// against the global object's LIVE identity/generation (re-read from
    /// the per-call context), so a helper that mutated the global mid-run
    /// bumps the generation and the fast path misses to `get_global` —
    /// which re-resolves and repopulates the cell. A null global (a bare
    /// test context) also falls through. The merge block is sealed and
    /// current on return. Used by `LoadGlobal` and the `TailCallFastGlobal`
    /// callee read.
    fn emit_global_read(&mut self, name: crux::AtomId) -> Result<ClifValue, Unsupported> {
        self.emit_global_read_probe(name, None)
    }

    /// `Step::StoreGlobal`'s compiled store: validate the direct-mapped
    /// global-value cell (name + the global's LIVE id/generation + a resolved
    /// slot), update the cell's cached value (keeping the compiled `LoadGlobal`
    /// fast path warm — a plain cached write does not bump the generation), and
    /// hand the property-vector write to `set_global_slot` with the validated
    /// slot. A stale cell, an unknown slot, or a null global falls through to
    /// `set_global`, which re-resolves and mirrors the cell for the next read.
    /// Leaves the builder in the merge block, so a caller that emits several
    /// stores in one step can chain them.
    fn emit_global_store(
        &mut self,
        name: crux::AtomId,
        value: ClifValue,
    ) -> Result<(), Unsupported> {
        let ctx = self.vm();
        let global = self.builder.ins().load(
            types::I64,
            MemFlagsData::new(),
            ctx,
            Offset32::new(std::mem::offset_of!(JitCallContext, global_object) as i32),
        );
        let cells = self.builder.ins().load(
            types::I64,
            MemFlagsData::new(),
            ctx,
            Offset32::new(std::mem::offset_of!(JitCallContext, global_value_cells) as i32),
        );
        let name_imm = self.builder.ins().iconst(types::I64, name as i64);
        let probe = self.builder.create_block();
        let fast = self.builder.create_block();
        let slow = self.builder.create_block();
        let merge = self.builder.create_block();
        let has_global = self.builder.ins().icmp_imm_u(IntCC::NotEqual, global, 0);
        let has_global_64 = self.bint(has_global);
        self.builder
            .ins()
            .brif(has_global_64, probe, &[], slow, &[]);
        self.builder.switch_to_block(probe);
        let live_id = self.builder.ins().load(
            types::I64,
            MemFlagsData::new(),
            global,
            Offset32::new(std::mem::offset_of!(crux::JsObject, id) as i32),
        );
        let live_gen = self.builder.ins().load(
            types::I32,
            MemFlagsData::new(),
            global,
            Offset32::new(std::mem::offset_of!(crux::JsObject, generation) as i32),
        );
        let cell = self.builder.ins().iadd_imm_s(
            cells,
            ((name as usize & (GLOBAL_CELLS - 1)) * std::mem::size_of::<GlobalValueCell>()) as i64,
        );
        let cell_name = self.builder.ins().load(
            types::I32,
            MemFlagsData::new(),
            cell,
            Offset32::new(std::mem::offset_of!(GlobalValueCell, name) as i32),
        );
        let cell_id = self.builder.ins().load(
            types::I64,
            MemFlagsData::new(),
            cell,
            Offset32::new(std::mem::offset_of!(GlobalValueCell, global_id) as i32),
        );
        let cell_gen = self.builder.ins().load(
            types::I32,
            MemFlagsData::new(),
            cell,
            Offset32::new(std::mem::offset_of!(GlobalValueCell, generation) as i32),
        );
        let cell_slot = self.builder.ins().load(
            types::I32,
            MemFlagsData::new(),
            cell,
            Offset32::new(std::mem::offset_of!(GlobalValueCell, slot) as i32),
        );
        let name_ok = self
            .builder
            .ins()
            .icmp_imm_u(IntCC::Equal, cell_name, name as i64);
        let id_ok = self.builder.ins().icmp(IntCC::Equal, cell_id, live_id);
        let gen_ok = self.builder.ins().icmp(IntCC::Equal, cell_gen, live_gen);
        // A load-only cell (its slot never resolved) stays valid for
        // reads but cannot serve the store's vector write.
        let cell_slot_64 = self.builder.ins().uextend(types::I64, cell_slot);
        let slot_ok = self
            .builder
            .ins()
            .icmp_imm_u(IntCC::NotEqual, cell_slot_64, u32::MAX as i64);
        let name_id_ok = self.builder.ins().band(name_ok, id_ok);
        let name_id_gen_ok = self.builder.ins().band(name_id_ok, gen_ok);
        let ok = self.builder.ins().band(name_id_gen_ok, slot_ok);
        self.builder.ins().brif(ok, fast, &[], slow, &[]);
        // The fast path: update the cached value, then write the
        // property vector through the validated slot.
        self.builder.switch_to_block(fast);
        self.builder.ins().store(
            MemFlagsData::new(),
            value,
            cell,
            Offset32::new(std::mem::offset_of!(GlobalValueCell, value) as i32),
        );
        let _stored = self.call_slow(
            self.sig_set_name,
            Helper::SetGlobalSlot,
            &[name_imm, cell_slot_64, value],
        )?;
        self.builder.ins().jump(merge, &[]);
        // The slow path: re-resolve through the runtime (which also
        // mirrors the cell for the next read).
        self.builder.switch_to_block(slow);
        let _stored = self.call_slow(self.sig_update, Helper::SetGlobal, &[name_imm, value])?;
        self.builder.ins().jump(merge, &[]);
        self.builder.seal_block(merge);
        self.builder.switch_to_block(merge);
        Ok(())
    }

    /// As `emit_global_read`, but a cell miss branches to `miss` (caller-owned,
    /// left unsealed) instead of emitting the `get_global` fallback — the LICM
    /// global guard takes the general loop on a miss. The merge block is sealed
    /// and current on return.
    fn emit_global_read_probe(
        &mut self,
        name: crux::AtomId,
        miss: Option<Block>,
    ) -> Result<ClifValue, Unsupported> {
        let ctx = self.vm();
        let global = self.builder.ins().load(
            types::I64,
            MemFlagsData::new(),
            ctx,
            Offset32::new(std::mem::offset_of!(JitCallContext, global_object) as i32),
        );
        let cells = self.builder.ins().load(
            types::I64,
            MemFlagsData::new(),
            ctx,
            Offset32::new(std::mem::offset_of!(JitCallContext, global_value_cells) as i32),
        );
        let name_imm = self.builder.ins().iconst(types::I64, name as i64);
        let value_var = self.builder.declare_var(types::I64);
        let slow = match miss {
            Some(block) => block,
            None => self.builder.create_block(),
        };
        let merge = self.builder.create_block();
        let has_global = self.builder.ins().icmp_imm_u(IntCC::NotEqual, global, 0);
        let has_global_64 = self.bint(has_global);
        let probe = self.builder.create_block();
        self.builder
            .ins()
            .brif(has_global_64, probe, &[], slow, &[]);
        // The fast path: the cell's name and captured version must match the
        // live global (a stale cell, another realm's global, or a mid-run
        // mutation all miss).
        self.builder.switch_to_block(probe);
        let live_id = self.builder.ins().load(
            types::I64,
            MemFlagsData::new(),
            global,
            Offset32::new(std::mem::offset_of!(crux::JsObject, id) as i32),
        );
        let live_gen = self.builder.ins().load(
            types::I32,
            MemFlagsData::new(),
            global,
            Offset32::new(std::mem::offset_of!(crux::JsObject, generation) as i32),
        );
        let cell = self.builder.ins().iadd_imm_s(
            cells,
            ((name as usize & (GLOBAL_CELLS - 1)) * std::mem::size_of::<GlobalValueCell>()) as i64,
        );
        let cell_name = self.builder.ins().load(
            types::I32,
            MemFlagsData::new(),
            cell,
            Offset32::new(std::mem::offset_of!(GlobalValueCell, name) as i32),
        );
        let cell_id = self.builder.ins().load(
            types::I64,
            MemFlagsData::new(),
            cell,
            Offset32::new(std::mem::offset_of!(GlobalValueCell, global_id) as i32),
        );
        let cell_gen = self.builder.ins().load(
            types::I32,
            MemFlagsData::new(),
            cell,
            Offset32::new(std::mem::offset_of!(GlobalValueCell, generation) as i32),
        );
        let cell_value = self.builder.ins().load(
            types::I64,
            MemFlagsData::new(),
            cell,
            Offset32::new(std::mem::offset_of!(GlobalValueCell, value) as i32),
        );
        let name_ok = self
            .builder
            .ins()
            .icmp_imm_u(IntCC::Equal, cell_name, name as i64);
        let id_ok = self.builder.ins().icmp(IntCC::Equal, cell_id, live_id);
        let gen_ok = self.builder.ins().icmp(IntCC::Equal, cell_gen, live_gen);
        let name_ok_64 = self.bint(name_ok);
        let id_ok_64 = self.bint(id_ok);
        let gen_ok_64 = self.bint(gen_ok);
        let name_id_ok = self.builder.ins().band(name_ok_64, id_ok_64);
        let ok = self.builder.ins().band(name_id_ok, gen_ok_64);
        self.builder.def_var(value_var, cell_value);
        self.builder.ins().brif(ok, merge, &[], slow, &[]);
        // The slow path (only when no external miss block was given):
        // re-resolve through the runtime (which also repopulates the cell for
        // the next read).
        if miss.is_none() {
            self.builder.switch_to_block(slow);
            let res = self.call_slow(self.sig_bool, Helper::GetGlobal, &[name_imm])?;
            self.builder.def_var(value_var, res);
            self.builder.ins().jump(merge, &[]);
        }
        self.builder.seal_block(merge);
        self.builder.switch_to_block(merge);
        Ok(self.builder.use_var(value_var))
    }

    fn load_slot(&mut self, slot: usize) -> ClifValue {
        let frame = self.builder.use_var(self.frame_var);
        self.builder.ins().load(
            types::I64,
            MemFlagsData::new(),
            frame,
            Offset32::new((slot as i32) * 8),
        )
    }

    fn store_slot(&mut self, slot: usize, value: ClifValue) {
        let frame = self.builder.use_var(self.frame_var);
        self.builder.ins().store(
            MemFlagsData::new(),
            value,
            frame,
            Offset32::new((slot as i32) * 8),
        );
    }

    /// Whether the slot holds a lexical binding (`ScopeInfo::tdz_store` marks
    /// `let`/`const` slots; params/`var`s are never the uninitialized marker,
    /// so only lexical slots need the marker check).
    fn slot_is_lexical(&self, slot: usize) -> bool {
        self.scope
            .and_then(|s| s.tdz_store.get(slot).copied())
            .unwrap_or(false)
    }

    // ----- helpers -----

    fn vm(&mut self) -> ClifValue {
        self.builder.use_var(self.vm_var)
    }

    /// Load the running `Vm` pointer (the ctx's `vm` field) — the machine
    /// code's handle for writing the interpreter's completion register.
    fn vm_ptr(&mut self) -> ClifValue {
        let ctx = self.vm();
        self.builder.ins().load(
            types::I64,
            MemFlagsData::new(),
            ctx,
            Offset32::new(std::mem::offset_of!(JitCallContext, vm) as i32),
        )
    }

    /// Write the interpreter's completion register (`Vm::completion` plus
    /// `completion_is_empty`) from machine code — the script path's
    /// fall-off-end completion reads it (`run_inner_inner`'s `None` arm), and
    /// the interpreter's completion steps are the source of truth the compiled
    /// code must mirror. Both fields are traced/reset with the Vm, so the
    /// stored value stays rooted and the pool clears it between runs. The
    /// write is skipped when the ctx's `vm` pointer is null — the scaffold's
    /// bare-ctx test harness (which never dereferences it) calls the compiled
    /// code with a null `vm`.
    fn emit_completion_store(&mut self, value: ClifValue, is_empty: bool) {
        let vm = self.vm_ptr();
        let has_vm = self.builder.ins().icmp_imm_u(IntCC::NotEqual, vm, 0);
        let has_vm_64 = self.bint(has_vm);
        let store = self.builder.create_block();
        let skip = self.builder.create_block();
        self.builder.ins().brif(has_vm_64, store, &[], skip, &[]);
        self.builder.switch_to_block(store);
        self.builder.ins().store(
            MemFlagsData::new(),
            value,
            vm,
            Offset32::new(VM_COMPLETION_OFFSET as i32),
        );
        let empty = self.builder.ins().iconst(types::I8, is_empty as i64);
        self.builder.ins().store(
            MemFlagsData::new(),
            empty,
            vm,
            Offset32::new(VM_COMPLETION_IS_EMPTY_OFFSET as i32),
        );
        self.builder.ins().jump(skip, &[]);
        self.builder.seal_block(store);
        self.builder.switch_to_block(skip);
        self.builder.seal_block(skip);
    }

    /// The compiled depth-0 context-slot read.
    ///
    /// The read walks the live environment record in machine code instead of
    /// consulting a resolved-run cache: the environment a compiled body
    /// addresses is its own fixed-shape capture context (a `Declarative`
    /// `EnvRecord`), so the slot run is reached by fixed offsets from the box.
    /// A polymorphic call site (many closures alternating) made the old
    /// single-entry run cache thrash, taking the helper on every read. The walk
    /// validates the record's tag and its `slots`/`run_len` cells, and declines
    /// to `helper` whenever anything does not match — a non-declarative record,
    /// a dynamic `bindings` record, a materialized run, an out-of-bounds slot,
    /// or an uninitialized (TDZ) slot. A declined read must never produce a
    /// value; the helper re-resolves through the env machinery.
    ///
    /// `key_from_body` selects the environment walked: a capture-context read
    /// walks `body_context` (a null body context declines — the interpreter's
    /// `context_chain_env` base is then a transparent lexical env this walk
    /// does not model), while a per-iteration read walks `lexical_env` itself.
    /// `run_offset` is retained for the callers' symmetry but is unused now.
    fn emit_context_slot_read(
        &mut self,
        _run_offset: usize,
        key_from_body: bool,
        index: usize,
        helper: Helper,
    ) -> Result<ClifValue, Unsupported> {
        let value_var = self.builder.declare_var(types::I64);
        let base_var = self.builder.declare_var(types::I64);
        let vm_ptr = self.vm_ptr();
        let slow = self.builder.create_block();
        let merge = self.builder.create_block();
        if !ctx_walk_enabled() {
            self.builder.ins().jump(slow, &[]);
        } else {
            let look = self.builder.create_block();
            // A null `vm` (the scaffold's bare ctx) has nothing to read: never
            // dereference it — the helper answers for that harness.
            let has_vm = self.builder.ins().icmp_imm_u(IntCC::NotEqual, vm_ptr, 0);
            self.builder.ins().brif(has_vm, look, &[], slow, &[]);
            self.builder.switch_to_block(look);
            self.builder.seal_block(look);
            let pick = self.builder.create_block();
            if key_from_body {
                let body = self.builder.ins().load(
                    types::I64,
                    MemFlagsData::new(),
                    vm_ptr,
                    Offset32::new(VM_BODY_CONTEXT_OFFSET as i32),
                );
                let present = self.builder.ins().icmp_imm_u(IntCC::NotEqual, body, 0);
                let cap = self.builder.create_block();
                self.builder.ins().brif(present, cap, &[], slow, &[]);
                self.builder.switch_to_block(cap);
                self.builder.seal_block(cap);
                self.builder.def_var(base_var, body);
                self.builder.ins().jump(pick, &[]);
            } else {
                let lexical = self.builder.ins().load(
                    types::I64,
                    MemFlagsData::new(),
                    vm_ptr,
                    Offset32::new(VM_LEXICAL_ENV_OFFSET as i32),
                );
                self.builder.def_var(base_var, lexical);
                self.builder.ins().jump(pick, &[]);
            }
            self.builder.switch_to_block(pick);
            self.builder.seal_block(pick);
            let base = self.builder.use_var(base_var);
            // `base` is a `Gc<EnvRecord>` box pointer; the record begins past the
            // box header.
            let record = self
                .builder
                .ins()
                .iadd_imm_s(base, runtime::jit::env_record_offset() as i64);
            // The environment must be a `Declarative` record (the only shape a
            // certified body's capture context takes). Anything else declines.
            let tag = self.builder.ins().load(
                types::I8,
                MemFlagsData::new(),
                record,
                Offset32::new(ENV_TAG_OFFSET as i32),
            );
            let is_decl =
                self.builder
                    .ins()
                    .icmp_imm_u(IntCC::Equal, tag, ENV_DECLARATIVE_TAG as i64);
            let probe = self.builder.create_block();
            self.builder.ins().brif(is_decl, probe, &[], slow, &[]);
            self.builder.switch_to_block(probe);
            self.builder.seal_block(probe);
            let decl = self.builder.ins().iadd_imm_s(
                record,
                runtime::jit::env_declarative_payload_offset() as i64,
            );
            let slots = self.builder.ins().load(
                types::I64,
                MemFlagsData::new(),
                decl,
                Offset32::new(ENV_DECL_SLOTS_OFFSET as i32),
            );
            let len32 = self.builder.ins().load(
                types::I32,
                MemFlagsData::new(),
                decl,
                Offset32::new(ENV_DECL_RUN_LEN_OFFSET as i32),
            );
            let len = self.builder.ins().uextend(types::I64, len32);
            let has_slots = self.builder.ins().icmp_imm_u(IntCC::NotEqual, slots, 0);
            let in_bounds =
                self.builder
                    .ins()
                    .icmp_imm_u(IntCC::UnsignedGreaterThan, len, index as i64);
            let ok = self.builder.ins().band(has_slots, in_bounds);
            let deref = self.builder.create_block();
            self.builder.ins().brif(ok, deref, &[], slow, &[]);
            self.builder.switch_to_block(deref);
            self.builder.seal_block(deref);
            let value = self.builder.ins().load(
                types::I64,
                MemFlagsData::new(),
                slots,
                Offset32::new((index * std::mem::size_of::<Value>()) as i32),
            );
            let initialized = self.builder.ins().icmp_imm_u(
                IntCC::NotEqual,
                value,
                crux::value::UNINITIALIZED_BITS as i64,
            );
            self.builder.def_var(value_var, value);
            self.builder.ins().brif(initialized, merge, &[], slow, &[]);
        }
        self.builder.seal_block(slow);
        self.builder.switch_to_block(slow);
        let depth_imm = self.builder.ins().iconst(types::I64, 0);
        let index_imm = self.builder.ins().iconst(types::I64, index as i64);
        let res = self.call_slow(self.sig_get_name, helper, &[depth_imm, index_imm])?;
        self.builder.def_var(value_var, res);
        self.builder.ins().jump(merge, &[]);
        self.builder.seal_block(merge);
        self.builder.switch_to_block(merge);
        Ok(self.builder.use_var(value_var))
    }

    /// The env lane's machine-code fast path (G13 continuation): the
    /// `body_context`/`lexical_env` swap `leaf_call_env` performs, emitted
    /// around a direct call to the leaf's entry instead of a helper round trip.
    ///
    /// `env` is the LIVE callee's [[Environment]] (`cells::callee_environment`),
    /// not the record's: a per-iteration closure is a fresh box each call, so
    /// the environment the record captured belongs to an earlier closure of the
    /// same body site.
    ///
    /// Only the frame shape the machine code can build itself qualifies: an
    /// ALIASED frame (the frame IS the argument region, so there is nothing to
    /// fill) with room for the leaf's working area. Everything else — a
    /// non-aliased frame, a record without an environment, a null `vm` (the
    /// scaffold) — branches to `slow`, the helper path.
    ///
    /// The two interpreter stack lengths are restored shrink-only, exactly what
    /// `leaf_call_env`'s `truncate` calls do; the swap is undone BEFORE the
    /// pending check in `emit_leaf_result_tail`, so a throwing leaf leaves the
    /// caller's environment in place.
    #[allow(clippy::too_many_arguments)]
    fn emit_env_leaf_fast(
        &mut self,
        cache: ClifValue,
        entry: ClifValue,
        env: ClifValue,
        args_ptr: ClifValue,
        argc: ClifValue,
        pre_call_offset: ClifValue,
        merge: Block,
        slow: Block,
    ) -> Result<(), Unsupported> {
        let ctx = self.vm();
        let vm_ptr = self.vm_ptr();
        let load = |sel: &mut Self, field: usize, ty: Type| {
            sel.builder.ins().load(
                ty,
                MemFlagsData::new(),
                cache,
                Offset32::new(leaf_inline_offset(field) as i32),
            )
        };
        let frame_size = load(
            self,
            std::mem::offset_of!(LeafInlineInfo, frame_size),
            types::I32,
        );
        let arity = load(
            self,
            std::mem::offset_of!(LeafInlineInfo, arity),
            types::I32,
        );
        let stack_usage = load(
            self,
            std::mem::offset_of!(LeafInlineInfo, stack_usage),
            types::I64,
        );
        let needs_env = load(
            self,
            std::mem::offset_of!(LeafInlineInfo, needs_env),
            types::I32,
        );
        let has_env = self.builder.ins().icmp_imm_u(IntCC::NotEqual, env, 0);
        let has_env = self.bint(has_env);
        let has_vm = self.builder.ins().icmp_imm_u(IntCC::NotEqual, vm_ptr, 0);
        let has_vm = self.bint(has_vm);
        let frame_size_64 = self.builder.ins().uextend(types::I64, frame_size);
        let fs_eq_ar = self.builder.ins().icmp(IntCC::Equal, frame_size, arity);
        let argc_ge = self
            .builder
            .ins()
            .icmp(IntCC::UnsignedLessThanOrEqual, frame_size_64, argc);
        let aliased = self.builder.ins().band(fs_eq_ar, argc_ge);
        let aliased = self.bint(aliased);
        let buf_end = self.builder.ins().load(
            types::I64,
            MemFlagsData::new(),
            ctx,
            Offset32::new(std::mem::offset_of!(JitCallContext, buf_end) as i32),
        );
        let argc_bytes = self.builder.ins().imul_imm_s(argc, 8);
        let args_top = self.builder.ins().iadd(args_ptr, argc_bytes);
        let stack_bytes = self.builder.ins().imul_imm_s(stack_usage, 8);
        let top_needed = self.builder.ins().iadd(args_top, stack_bytes);
        let fits = self
            .builder
            .ins()
            .icmp(IntCC::UnsignedLessThanOrEqual, top_needed, buf_end);
        let fits = self.bint(fits);
        let ok = self.builder.ins().band(has_env, has_vm);
        let ok = self.builder.ins().band(ok, aliased);
        let ok = self.builder.ins().band(ok, fits);
        let fast = self.builder.create_block();
        self.builder.ins().brif(ok, fast, &[], slow, &[]);
        self.builder.switch_to_block(fast);
        self.builder.seal_block(fast);
        let saved_body = self.builder.ins().load(
            types::I64,
            MemFlagsData::new(),
            vm_ptr,
            Offset32::new(VM_BODY_CONTEXT_OFFSET as i32),
        );
        let saved_lex = self.builder.ins().load(
            types::I64,
            MemFlagsData::new(),
            vm_ptr,
            Offset32::new(VM_LEXICAL_ENV_OFFSET as i32),
        );
        let saved_stack = self.builder.ins().load(
            types::I64,
            MemFlagsData::new(),
            vm_ptr,
            Offset32::new(VM_STACK_LEN_OFFSET as i32),
        );
        let saved_index = self.builder.ins().load(
            types::I64,
            MemFlagsData::new(),
            vm_ptr,
            Offset32::new(VM_ARRAY_INDEX_STACK_LEN_OFFSET as i32),
        );
        // A leaf that reads a per-iteration binding resolves it against
        // `lexical_env`, so only that shape swaps the second field.
        let needs_env = self.builder.ins().icmp_imm_u(IntCC::NotEqual, needs_env, 0);
        let new_lex = self.builder.ins().select(needs_env, env, saved_lex);
        self.builder.ins().store(
            MemFlagsData::new(),
            env,
            vm_ptr,
            Offset32::new(VM_BODY_CONTEXT_OFFSET as i32),
        );
        self.builder.ins().store(
            MemFlagsData::new(),
            new_lex,
            vm_ptr,
            Offset32::new(VM_LEXICAL_ENV_OFFSET as i32),
        );
        let frame_bytes = self.builder.ins().imul_imm_s(frame_size_64, 8);
        let stack_ptr = self.builder.ins().iadd(args_ptr, frame_bytes);
        let inst =
            self.builder
                .ins()
                .call_indirect(self.sig_entry, entry, &[args_ptr, stack_ptr, ctx]);
        let result = self.builder.func.dfg.inst_results(inst)[0];
        self.builder.ins().store(
            MemFlagsData::new(),
            saved_body,
            vm_ptr,
            Offset32::new(VM_BODY_CONTEXT_OFFSET as i32),
        );
        self.builder.ins().store(
            MemFlagsData::new(),
            saved_lex,
            vm_ptr,
            Offset32::new(VM_LEXICAL_ENV_OFFSET as i32),
        );
        self.restore_stack_len(vm_ptr, VM_STACK_LEN_OFFSET, saved_stack);
        self.restore_stack_len(vm_ptr, VM_ARRAY_INDEX_STACK_LEN_OFFSET, saved_index);
        self.emit_leaf_result_tail(result, pre_call_offset, merge)
    }

    /// Truncate one of the interpreter stacks back to `saved` (shrink-only, what
    /// `Vec::truncate` does).
    fn restore_stack_len(&mut self, vm_ptr: ClifValue, offset: usize, saved: ClifValue) {
        let current = self.builder.ins().load(
            types::I64,
            MemFlagsData::new(),
            vm_ptr,
            Offset32::new(offset as i32),
        );
        let shrink = self
            .builder
            .ins()
            .icmp(IntCC::UnsignedLessThan, saved, current);
        let out = self.builder.ins().select(shrink, saved, current);
        self.builder.ins().store(
            MemFlagsData::new(),
            out,
            vm_ptr,
            Offset32::new(offset as i32),
        );
    }

    fn call_slow(
        &mut self,
        sig: SigRef,
        helper: Helper,
        args: &[ClifValue],
    ) -> Result<ClifValue, Unsupported> {
        let result = self.emit_raw_call(sig, helper, args)?;
        // The error ABI: a helper that hit an interpreter error sets the
        // context's `pending` byte (offset 0). Without try machinery, bail
        // the whole body out immediately (returning `undefined` — the
        // runtime surfaces the pending error) so no further side effect runs
        // with the placeholder value. With try machinery, the error routes
        // through the handler table like the interpreter's Err arm: a
        // covering catch/finally dispatches to its block, an uncovered one
        // re-sets the pending error and returns.
        let vm = self.vm();
        let pending = self
            .builder
            .ins()
            .load(types::I8, MemFlagsData::new(), vm, Offset32::new(0));
        let ok = self.builder.ins().icmp_imm_u(IntCC::Equal, pending, 0);
        let cont = self.builder.create_block();
        let err = self.builder.create_block();
        self.builder.ins().brif(ok, cont, &[], err, &[]);
        self.builder.switch_to_block(err);
        // Flush an active append-loop builder first so a `catch` observing the
        // accumulator sees the string built so far, not the unmaterialized seed.
        // A no-op when no builder is active (the common case), so every helper's
        // error path can carry it. The materialize allocates, which is fine with
        // the pending error already set.
        self.emit_raw_call(self.sig_tdz, Helper::BuilderUnwind, &[])?;
        if self.has_try {
            // A register body's transient stack use is unwound to its entry
            // depth before the error propagates (the interpreter truncates
            // before returning); the catch block reads the sp at the step.
            if let Some(offset) = self.error_sp {
                self.set_sp_offset(offset);
            }
            let ip = self
                .builder
                .ins()
                .iconst(types::I64, (self.current_step + 1) as i64);
            let res = self.emit_raw_call(self.sig_bool, Helper::DispatchError, &[ip])?;
            self.bump_leaf_epoch();
            self.emit_dispatch(res);
        } else if self.has_for_of || self.has_destructure {
            // A helper error inside a for-of/destructuring body escapes with
            // the iterator(s) open on this Vm (the callee's stacks are
            // discarded when the error surfaces) — close them first,
            // mirroring `run_inner`'s uncovered-error close (the destructure
            // close runs first, matching the interpreter's Err arm order).
            // The raw calls skip the pending check (the pending error is
            // already set; the closes swallow or replace per spec 7.4.11).
            if self.has_destructure {
                self.emit_raw_call(self.sig_tdz, Helper::DestructureCloseAll, &[])?;
            }
            if self.has_for_of {
                self.emit_raw_call(self.sig_tdz, Helper::ForOfCloseAll, &[])?;
            }
            let undef = self.builder.ins().iconst(types::I64, self.undef_bits);
            self.builder.ins().return_(&[undef]);
        } else {
            let undef = self.builder.ins().iconst(types::I64, self.undef_bits);
            self.builder.ins().return_(&[undef]);
        }
        self.builder.seal_block(err);
        self.builder.switch_to_block(cont);
        // Cut 39: a helper that can re-enter the interpreter may disturb the
        // Vm stacks / realm count the leaf-call probe's eligibility checks,
        // so bump the leaf-eligibility epoch — any cached leaf verdict from
        // before the helper is invalidated (the next call site re-probes).
        if helper.disturbs_leaf_eligibility() {
            self.bump_leaf_epoch();
        }
        Ok(result)
    }

    /// The raw helper call: no pending check, no epoch bump. Used by
    /// `call_slow` (which adds the error ABI) and the control-dispatch
    /// helpers (which manage their own pending/error state and return a
    /// dispatch code instead of a value).
    fn emit_raw_call(
        &mut self,
        sig: SigRef,
        helper: Helper,
        args: &[ClifValue],
    ) -> Result<ClifValue, Unsupported> {
        let f = self
            .helpers
            .get(helper)
            .ok_or(Unsupported::Helper(helper.name()))?;
        // Temporary instrumentation: one inline increment per helper call,
        // indexed by the helper's discriminant into `JIT_HELPER_COUNTS`. Four
        // instructions, emitted only when `JIT_HELPER_STATS` is set.
        debug_assert!((helper as usize) < HELPER_COUNT);
        if self.helper_stats {
            let base = self
                .builder
                .ins()
                .iconst(types::I64, JIT_HELPER_COUNTS.base() as i64);
            let off = Offset32::new(((helper as usize) * 8) as i32);
            let count = self
                .builder
                .ins()
                .load(types::I64, MemFlagsData::new(), base, off);
            let next = self.builder.ins().iadd_imm_u(count, 1);
            self.builder
                .ins()
                .store(MemFlagsData::new(), next, base, off);
        }
        let callee = self.builder.ins().iconst(types::I64, f as i64);
        // The vm pointer is the implicit first argument of every helper.
        let mut all_args = Vec::with_capacity(args.len() + 1);
        all_args.push(self.vm());
        all_args.extend_from_slice(args);
        let inst = self.builder.ins().call_indirect(sig, callee, &all_args);
        Ok(self.builder.func.dfg.inst_results(inst)[0])
    }

    /// Bump the ctx's leaf-eligibility epoch: the caller's Vm stacks / env
    /// chain / realm count may have changed in a way the leaf-call probe's
    /// cached verdicts assume stable, so any cached verdict must be re-probed.
    fn bump_leaf_epoch(&mut self) {
        let vm = self.vm();
        let epoch = self.builder.ins().load(
            types::I32,
            MemFlagsData::new(),
            vm,
            Offset32::new(std::mem::offset_of!(JitCallContext, leaf_epoch) as i32),
        );
        let bumped = self.builder.ins().iadd_imm_u(epoch, 1);
        self.builder.ins().store(
            MemFlagsData::new(),
            bumped,
            vm,
            Offset32::new(std::mem::offset_of!(JitCallContext, leaf_epoch) as i32),
        );
    }

    /// Emit a control-dispatch helper call: the raw call, an epoch bump (the
    /// dispatch mutates the try/pending/env stacks the leaf-call probe
    /// reads), then the dispatch on the returned code.
    fn emit_dispatch_call(
        &mut self,
        sig: SigRef,
        helper: Helper,
        args: &[ClifValue],
    ) -> Result<(), Unsupported> {
        let res = self.emit_raw_call(sig, helper, args)?;
        self.bump_leaf_epoch();
        self.emit_dispatch(res);
        Ok(())
    }

    /// The compiled `Step::SwitchTest` comparison (G19): the inlined
    /// strictly-equal fast paths, falling to the `switch_test` helper for the
    /// rest. Returns a 0/1 value in the current block.
    fn emit_switch_test(&mut self, case: usize, test: ClifValue) -> Result<ClifValue, Unsupported> {
        let var = self.builder.declare_var(types::I8);
        let vm = self.vm_ptr();
        let disc = self.load_vm(vm, VM_SWITCH_DISC_OFFSET);
        let num = self.builder.create_block();
        let bits = self.builder.create_block();
        let same = self.builder.create_block();
        let helper = self.builder.create_block();
        let done = self.builder.create_block();
        let disc_num = self.is_number(disc);
        let test_num = self.is_number(test);
        let both_num = self.builder.ins().band(disc_num, test_num);
        self.builder.ins().brif(both_num, num, &[], bits, &[]);
        // Two Numbers: `===` is the f64 compare (NaN unequal, +0 === -0).
        self.builder.seal_block(num);
        self.builder.switch_to_block(num);
        let a = self.value_as_f64(disc);
        let b = self.value_as_f64(test);
        let eq = self.builder.ins().fcmp(FloatCC::Equal, a, b);
        self.builder.def_var(var, eq);
        self.builder.ins().jump(done, &[]);
        // Not both Numbers: identical bits are the same value (an object, a
        // symbol, a string box, a BigInt box, a boolean, null, undefined).
        self.builder.seal_block(bits);
        self.builder.switch_to_block(bits);
        let same_bits = self.builder.ins().icmp(IntCC::Equal, disc, test);
        self.builder.ins().brif(same_bits, same, &[], helper, &[]);
        self.builder.seal_block(same);
        self.builder.switch_to_block(same);
        let one = self.builder.ins().iconst(types::I8, 1);
        self.builder.def_var(var, one);
        self.builder.ins().jump(done, &[]);
        // The helper: distinct string/BigInt boxes with equal content, and the
        // mixed-kind cases the fast paths decline.
        self.builder.seal_block(helper);
        self.builder.switch_to_block(helper);
        let case_imm = self.builder.ins().iconst(types::I64, case as i64);
        let res = self.call_slow(self.sig_update, Helper::SwitchTest, &[case_imm, test])?;
        let nz = self.builder.ins().icmp_imm_u(IntCC::NotEqual, res, 0);
        self.builder.def_var(var, nz);
        self.builder.ins().jump(done, &[]);
        self.builder.seal_block(done);
        self.builder.switch_to_block(done);
        Ok(self.builder.use_var(var))
    }

    /// A `Vm` field load, from the vm pointer machine code already holds.
    fn load_vm(&mut self, vm: ClifValue, offset: usize) -> ClifValue {
        self.builder.ins().load(
            types::I64,
            MemFlagsData::new(),
            vm,
            Offset32::new(offset as i32),
        )
    }

    /// A `Vm` field store, from the vm pointer machine code already holds.
    fn store_vm(&mut self, vm: ClifValue, offset: usize, value: ClifValue) {
        self.builder
            .ins()
            .store(MemFlagsData::new(), value, vm, Offset32::new(offset as i32));
    }

    /// The compiled `EnterTry`: push the handler's `TryFrame` in machine code
    /// when the try stack has room for it, falling back to the helper to grow
    /// it. The push itself is three stores and a length bump — the helper call
    /// around them (an indirect call through the ctx, plus the working-region
    /// spill and reload at every call boundary) cost more than the push in a
    /// hot loop's per-iteration `try`.
    ///
    /// Both try fast paths open with a `vm` null check for the scaffold's
    /// bare-context test harness, which runs compiled bodies with a null `vm`
    /// (its helper doubles never dereference it); such bodies take the helper
    /// path exactly as before.
    fn emit_enter_try(&mut self, handler: usize) -> Result<(), Unsupported> {
        let vm = self.vm_ptr();
        let has_vm = self.builder.ins().icmp_imm_u(IntCC::NotEqual, vm, 0);
        let probe = self.builder.create_block();
        let push = self.builder.create_block();
        let slow = self.builder.create_block();
        let merge = self.builder.create_block();
        self.builder.ins().brif(has_vm, probe, &[], slow, &[]);
        self.builder.switch_to_block(probe);
        let len = self.load_vm(vm, VM_TRY_STACK_LEN_OFFSET);
        let cap = self.load_vm(vm, VM_TRY_STACK_CAP_OFFSET);
        let room = self.builder.ins().icmp(IntCC::UnsignedLessThan, len, cap);
        self.builder.ins().brif(room, push, &[], slow, &[]);
        self.builder.switch_to_block(push);
        let ptr = self.load_vm(vm, VM_TRY_STACK_PTR_OFFSET);
        let size = self.builder.ins().iconst(types::I64, TRY_FRAME_SIZE as i64);
        let offset = self.builder.ins().imul(len, size);
        let frame = self.builder.ins().iadd(ptr, offset);
        let handler_imm = self.builder.ins().iconst(types::I64, handler as i64);
        self.builder.ins().store(
            MemFlagsData::new(),
            handler_imm,
            frame,
            Offset32::new(TRY_FRAME_HANDLER_OFFSET as i32),
        );
        let saved_env = self.load_vm(vm, VM_LEXICAL_ENV_OFFSET);
        self.builder.ins().store(
            MemFlagsData::new(),
            saved_env,
            frame,
            Offset32::new(TRY_FRAME_SAVED_ENV_OFFSET as i32),
        );
        let env_depth = self.load_vm(vm, VM_ENV_STACK_LEN_OFFSET);
        self.builder.ins().store(
            MemFlagsData::new(),
            env_depth,
            frame,
            Offset32::new(TRY_FRAME_ENV_DEPTH_OFFSET as i32),
        );
        // `saved_strict` is a `bool`: leaving it unwritten left arbitrary
        // heap bytes in the frame, and an invalid bool is UB the optimizer
        // catches on any later read/copy of the frame.
        let saved_strict = self.builder.ins().load(
            types::I8,
            MemFlagsData::new(),
            vm,
            Offset32::new(VM_STRICT_OFFSET as i32),
        );
        self.builder.ins().store(
            MemFlagsData::new(),
            saved_strict,
            frame,
            Offset32::new(TRY_FRAME_SAVED_STRICT_OFFSET as i32),
        );
        let next = self.builder.ins().iadd_imm_s(len, 1);
        self.store_vm(vm, VM_TRY_STACK_LEN_OFFSET, next);
        self.builder.ins().jump(merge, &[]);
        self.builder.switch_to_block(slow);
        let handler_imm = self.builder.ins().iconst(types::I64, handler as i64);
        let _res = self.call_slow(self.sig_bool, Helper::EnterTry, &[handler_imm])?;
        self.builder.ins().jump(merge, &[]);
        self.builder.switch_to_block(merge);
        Ok(())
    }

    /// The compiled `Exit` for a handler with no finally: a normal completion
    /// that leaves it is `control_transfer`'s `None` arm, i.e. popping this
    /// handler's frame and jumping to `after`. The machine code pops in place
    /// when the try stack holds exactly that frame; everything else keeps the
    /// helper, which scans — an enclosing try whose finally or catch must run
    /// (the stack is deeper than one frame), or a frame an inner throw already
    /// removed (the handler comparison fails).
    fn emit_exit_try(
        &mut self,
        index: usize,
        after: usize,
        handler: usize,
    ) -> Result<(), Unsupported> {
        let vm = self.vm_ptr();
        let has_vm = self.builder.ins().icmp_imm_u(IntCC::NotEqual, vm, 0);
        let count = self.builder.create_block();
        let top = self.builder.create_block();
        let pop = self.builder.create_block();
        let slow = self.builder.create_block();
        self.builder.ins().brif(has_vm, count, &[], slow, &[]);
        self.builder.switch_to_block(count);
        let len = self.load_vm(vm, VM_TRY_STACK_LEN_OFFSET);
        let single = self.builder.ins().icmp_imm_u(IntCC::Equal, len, 1);
        self.builder.ins().brif(single, top, &[], slow, &[]);
        self.builder.switch_to_block(top);
        let ptr = self.load_vm(vm, VM_TRY_STACK_PTR_OFFSET);
        let frame_handler = self.builder.ins().load(
            types::I64,
            MemFlagsData::new(),
            ptr,
            Offset32::new(TRY_FRAME_HANDLER_OFFSET as i32),
        );
        let handler_imm = self.builder.ins().iconst(types::I64, handler as i64);
        let ours = self
            .builder
            .ins()
            .icmp(IntCC::Equal, frame_handler, handler_imm);
        self.builder.ins().brif(ours, pop, &[], slow, &[]);
        self.builder.switch_to_block(pop);
        let empty = self.builder.ins().iconst(types::I64, 0);
        self.store_vm(vm, VM_TRY_STACK_LEN_OFFSET, empty);
        let after_imm = self.builder.ins().iconst(types::I64, after as i64);
        self.store_vm(vm, VM_IP_OFFSET, after_imm);
        // Parity with the helper path, which dispatches through
        // `emit_dispatch_call`: the mutation invalidates the leaf-call
        // verdicts that require the try stack at rest.
        self.bump_leaf_epoch();
        let target = self.ensure_block(after);
        self.builder.ins().jump(target, &[]);
        self.builder.switch_to_block(slow);
        let ip = self.builder.ins().iconst(types::I64, (index + 1) as i64);
        let after_imm = self.builder.ins().iconst(types::I64, after as i64);
        self.emit_dispatch_call(self.sig_update, Helper::ExitTry, &[ip, after_imm])?;
        Ok(())
    }

    /// Interpret a control-dispatch result (Cut 55): `u64::MAX` signals an
    /// escaping throw (the pending error is set — return `undefined` and let
    /// the runtime surface it); `u64::MAX - 1` signals a completed return
    /// (return the value from `ctx.dispatch_value`); any other value is a
    /// step index to jump to — a compare chain over the body's static
    /// transfer targets.
    fn emit_dispatch(&mut self, res: ClifValue) {
        let ctx = self.vm();
        let propagate = self
            .builder
            .ins()
            .icmp_imm_u(IntCC::Equal, res, u64::MAX as i64);
        let done = self
            .builder
            .ins()
            .icmp_imm_u(IntCC::Equal, res, (u64::MAX - 1) as i64);
        let cont = self.builder.create_block();
        let done_cont = self.builder.create_block();
        let propagate_block = self.builder.create_block();
        let done_block = self.builder.create_block();
        self.builder
            .ins()
            .brif(propagate, propagate_block, &[], cont, &[]);
        self.builder.switch_to_block(propagate_block);
        let undef = self.builder.ins().iconst(types::I64, self.undef_bits);
        self.builder.ins().return_(&[undef]);
        self.builder.seal_block(propagate_block);
        self.builder.switch_to_block(cont);
        self.builder
            .ins()
            .brif(done, done_block, &[], done_cont, &[]);
        self.builder.switch_to_block(done_block);
        let value = self.builder.ins().load(
            types::I64,
            MemFlagsData::new(),
            ctx,
            Offset32::new(std::mem::offset_of!(JitCallContext, dispatch_value) as i32),
        );
        self.builder.ins().return_(&[value]);
        self.builder.seal_block(done_block);
        self.builder.switch_to_block(done_cont);
        self.emit_jump_to_step(res);
    }

    /// Jump to the block for a runtime step index: a compare chain over the
    /// body's static dispatch targets (the control helpers only ever return
    /// an `Exit`'s `after`, a `Break`/`Continue` target, or a handler's
    /// catch/finally start). A target outside the set is an invariant
    /// violation — the machine code returns `undefined` defensively.
    fn emit_jump_to_step(&mut self, target: ClifValue) {
        if self.dispatch_targets.is_empty() {
            let undef = self.builder.ins().iconst(types::I64, self.undef_bits);
            self.builder.ins().return_(&[undef]);
            return;
        }
        let default = self.builder.create_block();
        let mut chain = self.builder.create_block();
        self.builder.ins().jump(chain, &[]);
        let targets: Vec<usize> = self.dispatch_targets.clone();
        for (i, t) in targets.iter().enumerate() {
            self.builder.switch_to_block(chain);
            let eq = self
                .builder
                .ins()
                .icmp_imm_u(IntCC::Equal, target, *t as i64);
            let block = self.ensure_block(*t);
            if i + 1 == self.dispatch_targets.len() {
                self.builder.ins().brif(eq, block, &[], default, &[]);
            } else {
                let next = self.builder.create_block();
                self.builder.ins().brif(eq, block, &[], next, &[]);
                chain = next;
            }
        }
        self.builder.switch_to_block(default);
        let undef = self.builder.ins().iconst(types::I64, self.undef_bits);
        self.builder.ins().return_(&[undef]);
        self.builder.seal_block(default);
    }

    /// Emit a call step with the leaf-inline probe (Cut 37) and its
    /// per-call-site cache (Cut 39): the probe validates the callee (a
    /// this-less, env-free leaf whose compiled body fits in the working
    /// buffer) and fills its frame above the arguments; on a hit the machine
    /// code calls the leaf's compiled entry directly in-frame — no
    /// `call_slow`, no interpreter call machinery, no Vm-stack round trip —
    /// and on a miss falls back to `call_slow` unchanged. A cached verdict
    /// (this site, this callee, unchanged leaf-eligibility epoch) skips the
    /// probe helper entirely on repeat visits. `pre_call_sp` is the stack
    /// pointer the result replaces (the call's argument region base).
    /// Cut 68: re-validate the leaf-eligibility state is AT REST — the
    /// `Vm::can_inline_leaf` conditions plus the realm count, exactly what
    /// `leaf_call_probe` checks. The compiled leaf-cache gate re-runs this
    /// when the epoch is stale (a disturbing helper ran) instead of
    /// re-probing: if the state never left at-rest, the cached verdict —
    /// positive (the entry is a pure function of the unchanged callee) or
    /// negative (the slow path is always correct) — is still valid and the
    /// epoch is simply re-stamped.
    /// The Vm stacks the probe's verdicts assume EMPTY, plus the single-realm
    /// gate — everything `emit_leaf_state_at_rest` checks except the environment
    /// depth. The certified lane needs these (a pending error from a nested run
    /// is attributed through the caller's try/boundary stacks), while the env
    /// depth only matters to the in-frame lane, which runs the callee's frame in
    /// the caller's buffer.
    fn emit_leaf_stacks_clear(&mut self, include_env: bool) -> ClifValue {
        let vm = self.vm_ptr();
        let mut ok = self.builder.ins().iconst(types::I64, 1);
        for offset in [
            VM_TRY_STACK_LEN_OFFSET,
            VM_PENDING_LEN_OFFSET,
            VM_FOR_OF_STACK_LEN_OFFSET,
            VM_FOR_OF_BOUNDARIES_LEN_OFFSET,
            VM_FOR_IN_STACK_LEN_OFFSET,
            VM_ASYNC_FOR_OF_STACK_LEN_OFFSET,
            VM_DESTRUCTURE_STACK_LEN_OFFSET,
        ] {
            let len = self.builder.ins().load(
                types::I64,
                MemFlagsData::new(),
                vm,
                Offset32::new(offset as i32),
            );
            let empty = self.builder.ins().icmp_imm_u(IntCC::Equal, len, 0);
            let empty_64 = self.bint(empty);
            ok = self.builder.ins().band(ok, empty_64);
        }
        let ctx = self.vm();
        let agent = self.builder.ins().load(
            types::I64,
            MemFlagsData::new(),
            ctx,
            Offset32::new(std::mem::offset_of!(JitCallContext, agent) as i32),
        );
        let realm = self.builder.ins().load(
            types::I64,
            MemFlagsData::new(),
            agent,
            Offset32::new(AGENT_REALM_COUNT_OFFSET as i32),
        );
        let realm_ok = self.builder.ins().icmp_imm_u(IntCC::Equal, realm, 1);
        let realm_ok_64 = self.bint(realm_ok);
        let ok = self.builder.ins().band(ok, realm_ok_64);
        if !include_env {
            return ok;
        }
        // The body's own environment only: a per-iteration or nested env makes
        // the in-frame lane's assumption (the probe's env base) untrue.
        let env_len = self.builder.ins().load(
            types::I64,
            MemFlagsData::new(),
            vm,
            Offset32::new(VM_ENV_STACK_LEN_OFFSET as i32),
        );
        let env_ok = self.builder.ins().icmp_imm_u(IntCC::Equal, env_len, 1);
        let env_ok_64 = self.bint(env_ok);
        self.builder.ins().band(ok, env_ok_64)
    }

    /// The in-frame lane's precondition: every stack clear AND the body's own
    /// environment only.
    fn emit_leaf_state_at_rest(&mut self) -> ClifValue {
        self.emit_leaf_stacks_clear(true)
    }

    /// The certified lane's precondition: the stacks and realm, without the
    /// environment depth (a nested run swaps the env itself).
    fn emit_leaf_cert_ready(&mut self) -> ClifValue {
        self.emit_leaf_stacks_clear(false)
    }

    /// The `Step::LoadIdent` read: the inline global-value cell probe with the
    /// full `load_ident` resolve as its cold path. Shared with the fused
    /// `CallFastIdent` callee read so both agree on every binding kind.
    fn emit_ident_read(&mut self, name: crux::AtomId) -> Result<ClifValue, Unsupported> {
        // Cut 36: the certified body's global read (`BindingLoc::Env` — a name
        // the scope analysis proved resolves at the global env). The compiled
        // code probes the same direct-mapped global-value cell as `LoadGlobal`,
        // gated on the ctx's `globals_unshadowed` (a hit returns the GLOBAL
        // binding's value, and the cell table is shared by name across bodies,
        // so the body's own reads must not be shadowed by its chain), and falls
        // back to the full `load_ident` resolve on a miss. `load_ident` warms
        // the cell when it lands on the global environment record, so the
        // second read of a hot loop hits the native load.
        let ctx = self.vm();
        let clean = self.builder.ins().load(
            types::I8,
            MemFlagsData::new(),
            ctx,
            Offset32::new(std::mem::offset_of!(JitCallContext, globals_unshadowed) as i32),
        );
        let global = self.builder.ins().load(
            types::I64,
            MemFlagsData::new(),
            ctx,
            Offset32::new(std::mem::offset_of!(JitCallContext, global_object) as i32),
        );
        let cells = self.builder.ins().load(
            types::I64,
            MemFlagsData::new(),
            ctx,
            Offset32::new(std::mem::offset_of!(JitCallContext, global_value_cells) as i32),
        );
        let name_imm = self.builder.ins().iconst(types::I64, name as i64);
        let value_var = self.builder.declare_var(types::I64);
        let slow = self.builder.create_block();
        let merge = self.builder.create_block();
        let has_global = self.builder.ins().icmp_imm_u(IntCC::NotEqual, global, 0);
        let clean_ok = self.builder.ins().icmp_imm_u(IntCC::NotEqual, clean, 0);
        let has_global_64 = self.bint(has_global);
        let clean_ok_64 = self.bint(clean_ok);
        let gate = self.builder.ins().band(has_global_64, clean_ok_64);
        let probe = self.builder.create_block();
        self.builder.ins().brif(gate, probe, &[], slow, &[]);
        // The fast path: the cell's name and captured version must match the
        // live global (a stale cell, another realm's global, or a mid-run
        // mutation all miss).
        self.builder.switch_to_block(probe);
        let live_id = self.builder.ins().load(
            types::I64,
            MemFlagsData::new(),
            global,
            Offset32::new(std::mem::offset_of!(crux::JsObject, id) as i32),
        );
        let live_gen = self.builder.ins().load(
            types::I32,
            MemFlagsData::new(),
            global,
            Offset32::new(std::mem::offset_of!(crux::JsObject, generation) as i32),
        );
        let cell = self.builder.ins().iadd_imm_s(
            cells,
            ((name as usize & (GLOBAL_CELLS - 1)) * std::mem::size_of::<GlobalValueCell>()) as i64,
        );
        let cell_name = self.builder.ins().load(
            types::I32,
            MemFlagsData::new(),
            cell,
            Offset32::new(std::mem::offset_of!(GlobalValueCell, name) as i32),
        );
        let cell_id = self.builder.ins().load(
            types::I64,
            MemFlagsData::new(),
            cell,
            Offset32::new(std::mem::offset_of!(GlobalValueCell, global_id) as i32),
        );
        let cell_gen = self.builder.ins().load(
            types::I32,
            MemFlagsData::new(),
            cell,
            Offset32::new(std::mem::offset_of!(GlobalValueCell, generation) as i32),
        );
        let cell_value = self.builder.ins().load(
            types::I64,
            MemFlagsData::new(),
            cell,
            Offset32::new(std::mem::offset_of!(GlobalValueCell, value) as i32),
        );
        let name_ok = self
            .builder
            .ins()
            .icmp_imm_u(IntCC::Equal, cell_name, name as i64);
        let id_ok = self.builder.ins().icmp(IntCC::Equal, cell_id, live_id);
        let gen_ok = self.builder.ins().icmp(IntCC::Equal, cell_gen, live_gen);
        let name_id_ok = self.builder.ins().band(name_ok, id_ok);
        let ok = self.builder.ins().band(name_id_ok, gen_ok);
        self.builder.def_var(value_var, cell_value);
        self.builder.ins().brif(ok, merge, &[], slow, &[]);
        // The slow path: the full resolve (which also warms the cell for the
        // next read when the binding is a global data property).
        self.builder.switch_to_block(slow);
        let res = self.call_slow(self.sig_bool, Helper::LoadIdent, &[name_imm])?;
        self.builder.def_var(value_var, res);
        self.builder.ins().jump(merge, &[]);
        self.builder.seal_block(merge);
        self.builder.switch_to_block(merge);
        Ok(self.builder.use_var(value_var))
    }

    #[allow(clippy::too_many_arguments)]
    fn emit_call(
        &mut self,
        index: usize,
        callee: ClifValue,
        this: ClifValue,
        args_ptr: ClifValue,
        argc: ClifValue,
        pre_call_sp: ClifValue,
        direct_eval: bool,
        emit_fall_through: bool,
    ) -> Result<(), Unsupported> {
        let ctx = self.vm();
        // The call-result region base as an offset from the working-region base
        // (C0a-i). Callers pass the absolute pointer.
        let pre_call_sp = self.stack_offset(pre_call_sp);
        // G21 (Phase 2): a call whose callee IS the running closure skips the
        // leaf-probe machinery and takes the slow lane straight to `call_slow`'s
        // compiled self-call path. The probe could only refuse such a callee
        // (the running body contains this very call step, so it is not a leaf),
        // and its ~20-instruction gate is pure per-call overhead on the hottest
        // recursive shape. The identity is the full 64 NaN-box bits;
        // `current_function` is 0 outside a function body, which no real callee
        // equals (a script has no scope, so the gate is omitted there).
        let slow = self.builder.create_block();
        let merge = self.builder.create_block();
        // C1: the certified-callee lane. A leaf miss is first offered to the
        // record's cached certified verdict; only a direct-eval call skips it
        // (a direct eval must run the interpreter with the caller's env).
        let cert = (!direct_eval).then(|| self.builder.create_block());
        let miss = cert.unwrap_or(slow);
        if self.scope.is_some() {
            let cf = self.builder.ins().load(
                types::I64,
                MemFlagsData::new(),
                ctx,
                Offset32::new(std::mem::offset_of!(JitCallContext, current_function) as i32),
            );
            let is_self = self.builder.ins().icmp(IntCC::Equal, callee, cf);
            let non_null = self.builder.ins().icmp_imm_u(IntCC::NotEqual, cf, 0);
            let gate = self.builder.ins().band(is_self, non_null);
            let leaf = self.builder.create_block();
            self.builder.ins().brif(gate, slow, &[], leaf, &[]);
            self.builder.switch_to_block(leaf);
        }
        let site = crate::cells::callee_body_site(&mut self.builder, callee);
        let slot = emit_leaf_record_slot(self, site);
        let slot_bytes = self
            .builder
            .ins()
            .imul_imm_s(slot, std::mem::size_of::<LeafCallRecord>() as i64);
        // The record table lives on the agent (`JitCallContext::leaf_records`):
        // load its base and index by the callee's slot.
        let records_base = self.builder.ins().load(
            types::I64,
            MemFlagsData::new(),
            ctx,
            Offset32::new(std::mem::offset_of!(JitCallContext, leaf_records) as i32),
        );
        let cache = self.builder.ins().iadd(records_base, slot_bytes);
        // The record-reuse gate: the record's code generation matches this run
        // (no compile evicted the callee's entry since it was written), the
        // leaf-eligibility epoch is unchanged since the probe wrote it (no
        // JS-running helper ran), and the live callee's NaN-box identity
        // (`bits >> 44` + `bits & PAYLOAD_MASK`, together all 64 bits)
        // matches the probed callee.
        let code_gen = self.builder.ins().load(
            types::I32,
            MemFlagsData::new(),
            ctx,
            Offset32::new(std::mem::offset_of!(JitCallContext, leaf_gen) as i32),
        );
        let cached_gen = self.builder.ins().load(
            types::I32,
            MemFlagsData::new(),
            cache,
            Offset32::new(std::mem::offset_of!(LeafCallRecord, code_gen) as i32),
        );
        let gen_ok = self.builder.ins().icmp(IntCC::Equal, code_gen, cached_gen);
        let epoch = self.builder.ins().load(
            types::I32,
            MemFlagsData::new(),
            ctx,
            Offset32::new(std::mem::offset_of!(JitCallContext, leaf_epoch) as i32),
        );
        let cached_epoch = self.builder.ins().load(
            types::I32,
            MemFlagsData::new(),
            cache,
            Offset32::new(std::mem::offset_of!(LeafCallRecord, epoch) as i32),
        );
        let epoch_ok = self.builder.ins().icmp(IntCC::Equal, epoch, cached_epoch);
        let cached_site = self.builder.ins().load(
            types::I64,
            MemFlagsData::new(),
            cache,
            Offset32::new(std::mem::offset_of!(LeafCallRecord, body_site) as i32),
        );
        let site_ok = self.builder.ins().icmp(IntCC::Equal, site, cached_site);
        let stable = self.builder.ins().band(site_ok, gen_ok);
        let hit = self.builder.ins().band(stable, epoch_ok);
        let cached_entry = self.builder.ins().load(
            types::I64,
            MemFlagsData::new(),
            cache,
            Offset32::new(leaf_inline_offset(std::mem::offset_of!(LeafInlineInfo, entry)) as i32),
        );
        let hit_block = self.builder.create_block();
        let stable_check = self.builder.create_block();
        let stale_block = self.builder.create_block();
        let probe_block = self.builder.create_block();
        // The env lane is also entered from the stale-epoch route below (a
        // per-iteration closure's loop keeps an env open), so it is declared
        // here.
        let env_lane = self.builder.create_block();
        self.builder
            .ins()
            .brif(hit, hit_block, &[], stable_check, &[]);
        // Cut 68: a miss is either a different site/callee (probe) or a stale
        // epoch — a disturbing helper (a getter, a `valueOf`, a nested call)
        // ran since the probe. If the eligibility state is STILL at rest (the
        // helper didn't actually change any stack or the realm count), the
        // cached verdict is still valid: re-stamp the epoch and reuse it
        // instead of re-running the full probe every iteration (the
        // monomorphic-hot-call-next-to-a-getter shape previously re-probed
        // per iteration).
        self.builder.switch_to_block(stable_check);
        self.builder
            .ins()
            .brif(stable, stale_block, &[], probe_block, &[]);
        self.builder.switch_to_block(stale_block);
        let state_ok = self.emit_leaf_state_at_rest();
        let restamp = self.builder.create_block();
        // Not at rest. The in-frame and env lanes need the probe's at-rest
        // assumptions, but the CERTIFIED lane re-validates per call and needs
        // only the Vm stacks clear: a pending error from its nested run is
        // attributed through the caller's try/boundary stacks, which is why this
        // route is gated on `cert_ready` rather than on the env depth alone. A
        // capturing per-iteration closure lands exactly here — its loop keeps a
        // per-iteration environment open, so `state_at_rest` can never hold,
        // while `cert_ready` can.
        let cert_ready = self.emit_leaf_cert_ready();
        let cert_route = self.builder.create_block();
        self.builder
            .ins()
            .brif(state_ok, restamp, &[], cert_route, &[]);
        self.builder.switch_to_block(cert_route);
        // The env lane does not need the at-rest environment: it swaps
        // `body_context`/`lexical_env` itself and restores them around the
        // direct call, so a per-iteration closure (a fresh box at this site,
        // whose live environment the lane loads from the callee) takes machine
        // code here instead of the certified lane. Anything else, and any state
        // with a Vm stack live, keeps the certified route.
        let retry = self.builder.create_block();
        self.builder
            .ins()
            .brif(cert_ready, retry, &[], probe_block, &[]);
        self.builder.switch_to_block(retry);
        let retry_env = self.builder.ins().load(
            types::I32,
            MemFlagsData::new(),
            cache,
            Offset32::new(
                leaf_inline_offset(std::mem::offset_of!(LeafInlineInfo, uses_env)) as i32,
            ),
        );
        let retry_env = self.builder.ins().icmp_imm_u(IntCC::NotEqual, retry_env, 0);
        let retry_entry = self
            .builder
            .ins()
            .icmp_imm_u(IntCC::NotEqual, cached_entry, 0);
        let retry_ok = self.builder.ins().band(retry_env, retry_entry);
        self.builder.ins().brif(retry_ok, env_lane, &[], miss, &[]);
        self.builder.seal_block(cert_route);
        self.builder.seal_block(retry);
        self.builder.switch_to_block(restamp);
        self.builder.ins().store(
            MemFlagsData::new(),
            epoch,
            cache,
            Offset32::new(std::mem::offset_of!(LeafCallRecord, epoch) as i32),
        );
        self.builder.ins().jump(hit_block, &[]);
        self.builder.seal_block(restamp);
        self.builder.seal_block(stale_block);
        self.builder.seal_block(stable_check);
        // A cache hit. The record is keyed by the callee's BODY SITE, not its
        // identity: a per-iteration closure is a fresh box each iteration, and
        // everything the lanes read (entry, frame shape, `uses_env`/`needs_env`)
        // is body-static. The one per-closure value, the environment, is loaded
        // from the live callee. So a body-only hit takes the same lanes as an
        // identity hit; a cached zero entry is still a stable rejection.
        // A cache hit. The record is keyed by the callee's BODY SITE, not its
        // identity: a per-iteration closure is a fresh box each iteration, and
        // everything the lanes read (entry, frame shape, `uses_env`/`needs_env`)
        // is body-static. The one per-closure value, the environment, is loaded
        // from the live callee. So a body-only hit takes the same lanes as an
        // identity hit; a cached zero entry is still a stable rejection.
        self.builder.switch_to_block(hit_block);
        let lane = self.builder.create_block();
        self.builder.ins().jump(lane, &[]);
        self.builder.seal_block(hit_block);
        self.builder.switch_to_block(lane);
        // A cached zero entry is a stable rejection on BOTH lanes: an env leaf
        // the probe declined (a frame wider than the record's TDZ mask, or a
        // body that builds its own capture context) records `uses_env` with
        // entry 0, so the split below must never call it directly.
        let entry_zero = self.builder.ins().icmp_imm_u(IntCC::Equal, cached_entry, 0);
        let live = self.builder.create_block();
        self.builder.ins().brif(entry_zero, miss, &[], live, &[]);
        self.builder.switch_to_block(live);
        let uses_env = self.builder.ins().load(
            types::I32,
            MemFlagsData::new(),
            cache,
            Offset32::new(
                leaf_inline_offset(std::mem::offset_of!(LeafInlineInfo, uses_env)) as i32,
            ),
        );
        let env_ok = self.builder.ins().icmp_imm_u(IntCC::NotEqual, uses_env, 0);
        let fast = self.builder.create_block();
        self.builder.ins().brif(env_ok, env_lane, &[], fast, &[]);
        // G14: a hit splits on the frame shape. An ALIASED frame (the leaf's
        // frame IS the argument region — `frame_size == arity` with all args
        // present) is called in-frame directly behind the room check. Any
        // other frame (a `this` slot, or a `var`/lexical slot past the
        // params) must be rebuilt above the arguments: `leaf_call_fill` does
        // the fill from the cached verdict without re-running the probe's
        // eligibility checks, which is what a non-aliased site paid on every
        // call before.
        self.builder.switch_to_block(fast);
        let frame_size = self.builder.ins().load(
            types::I32,
            MemFlagsData::new(),
            cache,
            Offset32::new(
                leaf_inline_offset(std::mem::offset_of!(LeafInlineInfo, frame_size)) as i32,
            ),
        );
        let arity = self.builder.ins().load(
            types::I32,
            MemFlagsData::new(),
            cache,
            Offset32::new(leaf_inline_offset(std::mem::offset_of!(LeafInlineInfo, arity)) as i32),
        );
        let stack_usage = self.builder.ins().load(
            types::I64,
            MemFlagsData::new(),
            cache,
            Offset32::new(
                leaf_inline_offset(std::mem::offset_of!(LeafInlineInfo, stack_usage)) as i32,
            ),
        );
        let fs_eq_ar = self.builder.ins().icmp(IntCC::Equal, frame_size, arity);
        let frame_size_64 = self.builder.ins().uextend(types::I64, frame_size);
        let argc_ge_fs =
            self.builder
                .ins()
                .icmp(IntCC::UnsignedLessThanOrEqual, frame_size_64, argc);
        let aliased = self.builder.ins().band(fs_eq_ar, argc_ge_fs);
        let room = self.builder.create_block();
        let not_aliased = self.builder.create_block();
        self.builder
            .ins()
            .brif(aliased, room, &[], not_aliased, &[]);
        // The inline frame + working area must fit above the argument
        // region's top in the caller's working buffer (the probe checked it
        // once; the stack pointer at a merged-CFG call site can differ across
        // visits, so re-check before trusting the cached verdict). The probe
        // re-checks the identical condition, so a miss here means the probe
        // would refuse too — go straight to `call_slow`.
        self.builder.switch_to_block(room);
        let buf_end = self.builder.ins().load(
            types::I64,
            MemFlagsData::new(),
            ctx,
            Offset32::new(std::mem::offset_of!(JitCallContext, buf_end) as i32),
        );
        let argc_bytes = self.builder.ins().imul_imm_s(argc, 8);
        let args_top = self.builder.ins().iadd(args_ptr, argc_bytes);
        let stack_bytes = self.builder.ins().imul_imm_s(stack_usage, 8);
        let top_needed = self.builder.ins().iadd(args_top, stack_bytes);
        let fits = self
            .builder
            .ins()
            .icmp(IntCC::UnsignedLessThanOrEqual, top_needed, buf_end);
        let inline = self.builder.create_block();
        self.builder.ins().brif(fits, inline, &[], miss, &[]);
        self.builder.switch_to_block(inline);
        let frame_size_64 = self.builder.ins().uextend(types::I64, frame_size);
        let frame_bytes = self.builder.ins().imul_imm_s(frame_size_64, 8);
        let stack_ptr = self.builder.ins().iadd(args_ptr, frame_bytes);
        self.emit_leaf_call_tail(cached_entry, args_ptr, stack_ptr, pre_call_sp, merge)?;
        // The non-aliased hit: the probe's verdict stays valid, but only a
        // frame the record can describe is rebuildable without the probe
        // (`fill_ok`). A frame wider than the record's TDZ mask keeps the old
        // probe fallback rather than mis-filling.
        self.builder.switch_to_block(not_aliased);
        let fill_ok = self.builder.ins().load(
            types::I32,
            MemFlagsData::new(),
            cache,
            Offset32::new(leaf_inline_offset(std::mem::offset_of!(LeafInlineInfo, fill_ok)) as i32),
        );
        let fill_ok = self.builder.ins().icmp_imm_u(IntCC::NotEqual, fill_ok, 0);
        let fill = self.builder.create_block();
        self.builder
            .ins()
            .brif(fill_ok, fill, &[], probe_block, &[]);
        // `leaf_call_fill` rebuilds the frame from the recorded descriptor
        // (the callee only selects the record slot; no `leaf_lookup`) and
        // returns the cached entry, or 0 when it no longer fits.
        self.builder.switch_to_block(fill);
        let filled = self.emit_raw_call(
            self.sig_call_slow,
            Helper::LeafCallFill,
            &[callee, this, args_ptr, argc, slot],
        )?;
        let fill_ok = self.builder.ins().icmp_imm_u(IntCC::NotEqual, filled, 0);
        let inline_filled = self.builder.create_block();
        self.builder
            .ins()
            .brif(fill_ok, inline_filled, &[], miss, &[]);
        self.builder.switch_to_block(inline_filled);
        let argc_bytes = self.builder.ins().imul_imm_s(argc, 8);
        let frame_base = self.builder.ins().iadd(args_ptr, argc_bytes);
        let frame_size_64 = self.builder.ins().uextend(types::I64, frame_size);
        let frame_bytes = self.builder.ins().imul_imm_s(frame_size_64, 8);
        let stack_ptr = self.builder.ins().iadd(frame_base, frame_bytes);
        self.emit_leaf_call_tail(filled, frame_base, stack_ptr, pre_call_sp, merge)?;
        // The env lane (G13): the record says the leaf reads its environment,
        // which the machine code could not call in-frame — the
        // `body_context`/`lexical_env` swap has to span the call. It can now do
        // that itself for an aliased frame (see `emit_env_leaf_fast`); every
        // other shape takes the helper, which rebuilds the frame and performs
        // the whole call in one round trip.
        self.builder.switch_to_block(env_lane);
        let env_slow = self.builder.create_block();
        let env = crate::cells::callee_environment(&mut self.builder, callee);
        self.emit_env_leaf_fast(
            cache,
            cached_entry,
            env,
            args_ptr,
            argc,
            pre_call_sp,
            merge,
            env_slow,
        )?;
        self.builder.switch_to_block(env_slow);
        self.builder.seal_block(env_slow);
        let value = self.emit_raw_call(
            self.sig_call_slow,
            Helper::LeafCallEnv,
            &[callee, this, args_ptr, argc, slot],
        )?;
        // The helper returns `u64::MAX` (no `Value` encoding) to fall back.
        let env_failed = self.builder.ins().icmp_imm_u(IntCC::Equal, value, -1);
        let env_done = self.builder.create_block();
        self.builder
            .ins()
            .brif(env_failed, miss, &[], env_done, &[]);
        self.builder.switch_to_block(env_done);
        self.emit_leaf_result_tail(value, pre_call_sp, merge)?;
        // The probe path: the full validation + lookups + frame fill (Cut
        // 37); the probe records the cache identity so repeat visits skip it.
        self.builder.switch_to_block(probe_block);
        // `sig_call_slow` (six params) carries the receiver as well — the probe
        // binds it with OrdinaryCallBindThis and fills the callee's `this` slot
        // from the result.
        let probe = self.call_slow(
            self.sig_call_slow,
            Helper::LeafCallProbe,
            &[callee, this, args_ptr, argc, slot],
        )?;
        let hit = self.builder.ins().icmp_imm_u(IntCC::NotEqual, probe, 0);
        let inline2 = self.builder.create_block();
        self.builder.ins().brif(hit, inline2, &[], miss, &[]);
        self.builder.switch_to_block(inline2);
        let info = self.builder.ins().iadd_imm_s(
            cache,
            std::mem::offset_of!(LeafCallRecord, leaf_inline) as i64,
        );
        let frame_size = self.builder.ins().load(
            types::I32,
            MemFlagsData::new(),
            info,
            Offset32::new(std::mem::offset_of!(LeafInlineInfo, frame_size) as i32),
        );
        let arity = self.builder.ins().load(
            types::I32,
            MemFlagsData::new(),
            info,
            Offset32::new(std::mem::offset_of!(LeafInlineInfo, arity) as i32),
        );
        let sp = self.builder.use_var(self.sp_var);
        let fs_eq_ar = self.builder.ins().icmp(IntCC::Equal, frame_size, arity);
        let frame_size_64 = self.builder.ins().uextend(types::I64, frame_size);
        let argc_ge_fs =
            self.builder
                .ins()
                .icmp(IntCC::UnsignedLessThanOrEqual, frame_size_64, argc);
        let aliased = self.builder.ins().band(fs_eq_ar, argc_ge_fs);
        let frame_ptr = self.builder.ins().select(aliased, args_ptr, sp);
        let frame_size_64 = self.builder.ins().uextend(types::I64, frame_size);
        let frame_bytes = self.builder.ins().imul_imm_s(frame_size_64, 8);
        let stack_ptr = self.builder.ins().iadd(frame_ptr, frame_bytes);
        self.emit_leaf_call_tail(probe, frame_ptr, stack_ptr, pre_call_sp, merge)?;
        // The slow path: the interpreter's call machinery (unchanged). The
        // `direct_eval` flag rides along (Cut 62): a direct-eval callee
        // must run `perform_eval` with the caller's environment intact.
        self.builder.switch_to_block(slow);
        let direct_eval_imm = self
            .builder
            .ins()
            .iconst(types::I64, i64::from(direct_eval));
        let res = self.call_slow(
            self.sig_call_slow,
            Helper::CallSlow,
            &[callee, this, argc, args_ptr, direct_eval_imm],
        )?;
        self.set_sp_offset(pre_call_sp);
        self.push(res);
        self.builder.ins().jump(merge, &[]);
        // C1: the certified-callee lane. It runs only when the record carries a
        // certified verdict (a nonzero entry), so a callee that is neither a
        // leaf nor a certified body (a builtin, a polymorphic miss) still goes
        // straight to the interpreter funnel with one extra load + branch. The
        // helper re-validates the record identity and returns `u64::MAX` to
        // fall back.
        if let Some(cert) = cert {
            self.builder.switch_to_block(cert);
            let cert_entry = self.builder.ins().load(
                types::I64,
                MemFlagsData::new(),
                cache,
                Offset32::new(
                    certified_offset(std::mem::offset_of!(CertifiedInlineInfo, entry)) as i32,
                ),
            );
            let has_cert = self
                .builder
                .ins()
                .icmp_imm_u(IntCC::NotEqual, cert_entry, 0);
            let cert_run = self.builder.create_block();
            self.builder.ins().brif(has_cert, cert_run, &[], slow, &[]);
            self.builder.switch_to_block(cert_run);
            // S7: name the call step for `certified_call`, which records the
            // site's monomorphism into the caller body so the body can be
            // recompiled with a warm site map. One store, and only while the
            // trial inliner is armed.
            if respec_wanted() {
                let step = self.builder.ins().iconst(types::I64, index as i64);
                self.builder.ins().store(
                    MemFlagsData::new(),
                    step,
                    ctx,
                    Offset32::new(runtime::jit::CTX_SPEC_STEP_OFFSET as i32),
                );
            }
            let result = self.emit_raw_call(
                self.sig_call_slow,
                Helper::CertifiedCall,
                &[callee, this, args_ptr, argc, slot],
            )?;
            let fallback = self.builder.ins().icmp_imm_u(IntCC::Equal, result, -1);
            let cert_done = self.builder.create_block();
            self.builder.ins().brif(fallback, slow, &[], cert_done, &[]);
            self.builder.switch_to_block(cert_done);
            self.emit_leaf_result_tail(result, pre_call_sp, merge)?;
            self.builder.seal_block(cert_done);
            self.builder.seal_block(cert_run);
            self.builder.seal_block(cert);
        }
        self.builder.seal_block(merge);
        self.builder.switch_to_block(merge);
        if emit_fall_through {
            self.fall_through(index);
        }
        Ok(())
    }

    /// The in-frame leaf tail shared by the cache-hit and probe paths: call
    /// `entry` with `(frame_ptr, stack_ptr, ctx)`, then land the result through
    /// [`Self::emit_leaf_result_tail`].
    fn emit_leaf_call_tail(
        &mut self,
        entry: ClifValue,
        frame_ptr: ClifValue,
        stack_ptr: ClifValue,
        pre_call_offset: ClifValue,
        merge: Block,
    ) -> Result<(), Unsupported> {
        let ctx = self.vm();
        let inst =
            self.builder
                .ins()
                .call_indirect(self.sig_entry, entry, &[frame_ptr, stack_ptr, ctx]);
        let result = self.builder.func.dfg.inst_results(inst)[0];
        self.emit_leaf_result_tail(result, pre_call_offset, merge)
    }

    /// Land a leaf call's result: check the pending byte (a throwing leaf slow
    /// path bails the whole body), then push `result` on the value stack and
    /// jump to `merge`. Shared by the in-frame call above and the env lane,
    /// where the helper performed the call and the result is already in hand.
    fn emit_leaf_result_tail(
        &mut self,
        result: ClifValue,
        pre_call_offset: ClifValue,
        merge: Block,
    ) -> Result<(), Unsupported> {
        let ctx = self.vm();
        let pending =
            self.builder
                .ins()
                .load(types::I8, MemFlagsData::new(), ctx, Offset32::new(0));
        let ok = self.builder.ins().icmp_imm_u(IntCC::Equal, pending, 0);
        let cont = self.builder.create_block();
        let err = self.builder.create_block();
        self.builder.ins().brif(ok, cont, &[], err, &[]);
        self.builder.switch_to_block(err);
        let undef = self.builder.ins().iconst(types::I64, self.undef_bits);
        self.builder.ins().return_(&[undef]);
        self.builder.seal_block(err);
        self.builder.switch_to_block(cont);
        self.set_sp_offset(pre_call_offset);
        self.push(result);
        self.builder.ins().jump(merge, &[]);
        Ok(())
    }

    /// Cut 46/47: rebind the frame for a self-tail-call re-entry — params
    /// from the arguments at `[sp - argc*8, sp)`, missing params and the
    /// var/lexical/`this` slots back to their entry state (tdz-aware) — then
    /// jump to the body's re-entry block, which re-seeds the working-stack
    /// base and the per-run variables. Shared by `TailCallSelf` (the static
    /// self-binding form) and `TailCallSelfCheck`'s identity-match path.
    fn emit_self_rebind(&mut self, scope: &ScopeInfo, argc: usize, sp: ClifValue) {
        for slot in 0..scope.frame_size {
            let value = if slot < scope.arity && slot < argc {
                let ptr = self
                    .builder
                    .ins()
                    .iadd_imm_s(sp, -(((argc - slot) as i64) * 8));
                self.builder
                    .ins()
                    .load(types::I64, MemFlagsData::new(), ptr, Offset32::new(0))
            } else if scope.tdz_store.get(slot).copied().unwrap_or(false) {
                self.builder.ins().iconst(types::I64, self.uninit_bits)
            } else {
                self.builder.ins().iconst(types::I64, self.undef_bits)
            };
            self.store_slot(slot, value);
        }
        let entry = self
            .reentry_block
            .expect("a self-tail-call body always has a re-entry block");
        self.builder.ins().jump(entry, &[]);
    }

    /// Cut 45: the shared tail-call tail — call the `tail_call` helper with
    /// the callee/this/arg-region and return its result as this body's
    /// completion value. The helper either replaced the current frame on the
    /// Vm (the runtime loops on the new body) or ran the callee as a normal
    /// call; either way the JIT body terminates here.
    fn emit_tail_call(
        &mut self,
        callee: ClifValue,
        this: ClifValue,
        argc: usize,
        args_ptr: ClifValue,
        direct_eval: bool,
    ) -> Result<(), Unsupported> {
        let argc_imm = self.builder.ins().iconst(types::I64, argc as i64);
        let direct_eval_imm = self
            .builder
            .ins()
            .iconst(types::I64, i64::from(direct_eval));
        let result = self.call_slow(
            self.sig_tail,
            Helper::TailCall,
            &[callee, this, argc_imm, args_ptr, direct_eval_imm],
        )?;
        self.builder.ins().return_(&[result]);
        Ok(())
    }

    fn const_value(&mut self, value: &Value) -> Result<ClifValue, Unsupported> {
        if value.is_undefined() {
            Ok(self.builder.ins().iconst(types::I64, self.undef_bits))
        } else if value.is_null() {
            Ok(self.builder.ins().iconst(types::I64, self.null_bits))
        } else if value.is_boolean() {
            let bits = if value.as_boolean().unwrap_or(false) {
                self.true_bits
            } else {
                self.false_bits
            };
            Ok(self.builder.ins().iconst(types::I64, bits))
        } else if let Some(n) = value.as_number() {
            Ok(self
                .builder
                .ins()
                .iconst(types::I64, Value::Number(n).bits() as i64))
        } else {
            // Cut 62: a heap constant (a string/bigint literal) embeds its
            // NaN-boxed pointer bits directly. Sound because the box never
            // moves (the GC's `Gc` handles are Copy — the weak-table
            // compaction only clears entries) and the value stays alive for
            // the code's lifetime: the step's `Push`/`LoadConst` holds it,
            // the compiled body is traced (the function-site cache, or the
            // active-run tracer while a script body runs), and the cache
            // entry that frees the code also drops the body.
            Ok(self.builder.ins().iconst(types::I64, value.bits() as i64))
        }
    }

    // ----- inline kernels -----

    /// `bits & TAG_MASK != TAG_PREFIX` — the double check (I8).
    fn is_double(&mut self, bits: ClifValue) -> ClifValue {
        let masked = self.builder.ins().band_imm_u(bits, crux::TAG_MASK as i64);
        self.builder
            .ins()
            .icmp_imm_u(IntCC::NotEqual, masked, crux::TAG_PREFIX as i64)
    }

    /// The Number check (I8). Every Number is a double: the inline smi is
    /// scaffolding for a future representation flip and nothing produces one,
    /// so testing for it here would bake a dead select into every decode.
    fn is_number(&mut self, bits: ClifValue) -> ClifValue {
        self.is_double(bits)
    }

    /// Decode a Number-typed `bits` to its `f64` value. The caller must have
    /// proven `is_number(bits)` first (a non-Number passes garbage, exactly as
    /// the old bitcast-after-`is_double` did).
    fn value_as_f64(&mut self, bits: ClifValue) -> ClifValue {
        self.builder
            .ins()
            .bitcast(types::F64, MemFlagsData::new(), bits)
    }

    /// `bits & TAG_MASK == TAG_PREFIX` and `(bits >> 44) & 0xF == TAG_STRING`
    /// — the string check (I8). The heap-prefix test runs first: a double
    /// can carry the tag bits by coincidence (same discipline as the member
    /// probe's object check).
    fn is_string(&mut self, bits: ClifValue) -> ClifValue {
        let is_heap = self.builder.ins().band_imm_u(bits, crux::TAG_MASK as i64);
        let is_heap = self
            .builder
            .ins()
            .icmp_imm_u(IntCC::Equal, is_heap, crux::TAG_PREFIX as i64);
        let tag = self.builder.ins().ushr_imm_u(bits, 44);
        let tag = self.builder.ins().band_imm_u(tag, 0xF);
        let is_str = self
            .builder
            .ins()
            .icmp_imm_u(IntCC::Equal, tag, crux::TAG_STRING as i64);
        self.builder.ins().band(is_heap, is_str)
    }

    /// `bits & TAG_MASK == TAG_PREFIX` and the tag is `TAG_OBJECT` or
    /// `TAG_FUNCTION` — the values whose `ToPropertyKey` can run user code
    /// (every other primitive key converts idempotently).
    fn is_object_or_function(&mut self, bits: ClifValue) -> ClifValue {
        let is_heap = self.builder.ins().band_imm_u(bits, crux::TAG_MASK as i64);
        let is_heap = self
            .builder
            .ins()
            .icmp_imm_u(IntCC::Equal, is_heap, crux::TAG_PREFIX as i64);
        let tag = self.builder.ins().ushr_imm_u(bits, 44);
        let tag = self.builder.ins().band_imm_u(tag, 0xF);
        let is_obj = self
            .builder
            .ins()
            .icmp_imm_u(IntCC::Equal, tag, crux::TAG_OBJECT as i64);
        let is_fn = self
            .builder
            .ins()
            .icmp_imm_u(IntCC::Equal, tag, crux::TAG_FUNCTION as i64);
        let either = self.builder.ins().bor(is_obj, is_fn);
        self.builder.ins().band(is_heap, either)
    }

    /// `bits & TAG_MASK == TAG_PREFIX` and `(bits >> 44) & 0xF ==
    /// TAG_BIGINT` — the BigInt check (I8). BigInt/BigInt `===` compares by
    /// value, so the inline strict-equality path declines it to the helper.
    fn is_bigint(&mut self, bits: ClifValue) -> ClifValue {
        let is_heap = self.builder.ins().band_imm_u(bits, crux::TAG_MASK as i64);
        let is_heap = self
            .builder
            .ins()
            .icmp_imm_u(IntCC::Equal, is_heap, crux::TAG_PREFIX as i64);
        let tag = self.builder.ins().ushr_imm_u(bits, 44);
        let tag = self.builder.ins().band_imm_u(tag, 0xF);
        let is_big = self
            .builder
            .ins()
            .icmp_imm_u(IntCC::Equal, tag, crux::TAG_BIGINT as i64);
        self.builder.ins().band(is_heap, is_big)
    }

    /// `bits & TAG_MASK == TAG_PREFIX` and `(bits >> 44) & 0xF ==
    /// TAG_SYMBOL` — the Symbol check (I8). Two Symbols are the same value
    /// only when their `id`s match, and `Symbol.for` hands out a fresh box
    /// (with the stored id) per call, so equal-box is not the test: the inline
    /// strict-equality path declines Symbol/Symbol to the helper.
    fn is_symbol(&mut self, bits: ClifValue) -> ClifValue {
        let is_heap = self.builder.ins().band_imm_u(bits, crux::TAG_MASK as i64);
        let is_heap = self
            .builder
            .ins()
            .icmp_imm_u(IntCC::Equal, is_heap, crux::TAG_PREFIX as i64);
        let tag = self.builder.ins().ushr_imm_u(bits, 44);
        let tag = self.builder.ins().band_imm_u(tag, 0xF);
        let is_sym = self
            .builder
            .ins()
            .icmp_imm_u(IntCC::Equal, tag, crux::TAG_SYMBOL as i64);
        self.builder.ins().band(is_heap, is_sym)
    }

    /// `bits & TAG_MASK == TAG_PREFIX` and `(bits >> 44) & 0xF ==
    /// TAG_FUNCTION` — the function check (M10: the compiled `CallApply`
    /// fast path's callee gate — a non-function receiver must keep the slow
    /// path's exact `do_call_apply` TypeError). Same discipline as
    /// `is_string` (the heap-prefix test first).
    fn is_function(&mut self, bits: ClifValue) -> ClifValue {
        let is_heap = self.builder.ins().band_imm_u(bits, crux::TAG_MASK as i64);
        let is_heap = self
            .builder
            .ins()
            .icmp_imm_u(IntCC::Equal, is_heap, crux::TAG_PREFIX as i64);
        let tag = self.builder.ins().ushr_imm_u(bits, 44);
        let tag = self.builder.ins().band_imm_u(tag, 0xF);
        let is_fn = self
            .builder
            .ins()
            .icmp_imm_u(IntCC::Equal, tag, crux::TAG_FUNCTION as i64);
        self.builder.ins().band(is_heap, is_fn)
    }

    /// I8 bool → I64 0/1 (cranelift 0.137's `bint` is `uextend`).
    fn bint(&mut self, cond: ClifValue) -> ClifValue {
        self.builder.ins().uextend(types::I64, cond)
    }

    /// Canonicalize a computed double's bits: a quiet NaN whose top 16 bits
    /// collide with the tag region would read as a tag — replace it with the
    /// canonical NaN, exactly like `Value::Number`.
    fn canon(&mut self, bits: ClifValue) -> ClifValue {
        let masked = self.builder.ins().band_imm_u(bits, crux::TAG_MASK as i64);
        let collides = self
            .builder
            .ins()
            .icmp_imm_u(IntCC::Equal, masked, crux::TAG_PREFIX as i64);
        let canon = self.builder.ins().iconst(types::I64, self.canon_nan_bits);
        self.builder.ins().select(collides, canon, bits)
    }

    /// The compiled `CallIntrinsic` fast-path tail for a helper that reports a
    /// fall-back with a sentinel bit pattern: when `result == sentinel`, route
    /// to `slow` (the general call); otherwise store the result and jump to
    /// `merge`.
    fn emit_intrinsic_hit(
        &mut self,
        result: ClifValue,
        sentinel: i64,
        slow: Block,
        merge: Block,
        this_ptr: ClifValue,
    ) {
        let offset = self.stack_offset(this_ptr);
        let sentinel = self.builder.ins().iconst(types::I64, sentinel);
        let fallback = self.builder.ins().icmp(IntCC::Equal, result, sentinel);
        let hit = self.builder.create_block();
        self.builder.ins().brif(fallback, slow, &[], hit, &[]);
        self.builder.switch_to_block(hit);
        self.set_sp_offset(offset);
        self.push(result);
        self.builder.ins().jump(merge, &[]);
    }

    /// The loop counter as a `Value` (`Value::Number(f64)` with the NaN
    /// canonicalization).
    fn counter_bits(&mut self) -> ClifValue {
        let cur = self.builder.use_var(self.counter_var);
        let bits = self
            .builder
            .ins()
            .bitcast(types::I64, MemFlagsData::new(), cur);
        self.canon(bits)
    }

    fn inc_counter(&mut self, delta: f64) {
        let cur = self.builder.use_var(self.counter_var);
        let d = self.builder.ins().f64const(delta);
        let next = self.builder.ins().fadd(cur, d);
        self.builder.def_var(self.counter_var, next);
    }

    // ----- steps -----

    /// The compiled GC safe point, emitted at the top of a loop-header block
    /// (see the `emit_step` gate). Two independent conditions lead to
    /// `gc_safepoint`:
    ///
    /// - **Collections** ride the heap's allocation counter, exactly as the
    ///   interpreter's back edge does: read the counter inline (its address
    ///   comes from the ctx) and poll once it reaches `ALLOC_BUDGET`. This has
    ///   to be the quantity, not an iteration countdown — a body is entered
    ///   with a fresh countdown, so a program whose compiled loops each run
    ///   fewer than the interval's iterations per call never polls, and its
    ///   cohort is paced by the nursery threshold alone.
    /// - **Termination** rides the per-run iteration countdown: a compiled loop
    ///   is the only check point a host's request has to reach, and a
    ///   non-allocating loop would otherwise never stop.
    ///
    /// The helper runs the collection trigger when the budget is exceeded and
    /// bails the body out when a termination request is outstanding, which is
    /// why the call goes through `call_slow`: the pending byte is the channel.
    /// No leaf-epoch bump is needed (the helper clears the leaf-call-cache
    /// records itself when it collects).
    fn emit_gc_probe(&mut self) -> Result<(), Unsupported> {
        let ctx = self.vm();
        let counter_off = Offset32::new(std::mem::offset_of!(JitCallContext, alloc_count) as i32);
        let counter = self
            .builder
            .ins()
            .load(types::I64, MemFlagsData::new(), ctx, counter_off);
        let allocated =
            self.builder
                .ins()
                .load(types::I64, MemFlagsData::new(), counter, Offset32::new(0));
        let budget = self
            .builder
            .ins()
            .iconst(types::I64, crux::heap::ALLOC_BUDGET as i64);
        let alloc_due =
            self.builder
                .ins()
                .icmp(IntCC::UnsignedGreaterThanOrEqual, allocated, budget);
        let offset = Offset32::new(std::mem::offset_of!(JitCallContext, gc_ticks) as i32);
        let ticks = self
            .builder
            .ins()
            .load(types::I64, MemFlagsData::new(), ctx, offset);
        let next = self.builder.ins().iadd_imm_s(ticks, -1);
        self.builder
            .ins()
            .store(MemFlagsData::new(), next, ctx, offset);
        let ticks_due = self.builder.ins().icmp_imm_u(IntCC::Equal, next, 0);
        let due = self.builder.ins().bor(alloc_due, ticks_due);
        let slow = self.builder.create_block();
        let cont = self.builder.create_block();
        self.builder.ins().brif(due, slow, &[], cont, &[]);
        self.builder.switch_to_block(slow);
        let interval = self
            .builder
            .ins()
            .iconst(types::I64, JIT_GC_PROBE_INTERVAL as i64);
        self.builder
            .ins()
            .store(MemFlagsData::new(), interval, ctx, offset);
        let _ = self.call_slow(self.sig_tdz, Helper::GcSafepoint, &[])?;
        self.builder.ins().jump(cont, &[]);
        self.builder.switch_to_block(cont);
        self.builder.seal_block(cont);
        Ok(())
    }

    /// Stage O diagnostic (`SLAG_JIT_DEOPT_PROBE`): at the named step
    /// boundary emit a guard that bails to the interpreter. A step boundary
    /// is the operand stack's interpreter mirror, so the runtime rebuilds
    /// `vm.stack` from the working region and resumes at `index`. Off unless
    /// the environment names this exact step; leaf, suspension, and
    /// fused-loop steps are excluded (their state is not memory-mirrored).
    fn emit_deopt_probe(&mut self, index: usize) {
        if !self.deopt_probe_ok
            || self.probe_forbidden.contains(&index)
            || JIT_DEOPT_PROBE.load(std::sync::atomic::Ordering::Relaxed) != index as i64
        {
            return;
        }
        let deopt = self.builder.create_block();
        let cont = self.builder.create_block();
        // A constant-true branch: the deopt block returns, and the
        // continuation stays declared so the step's own lowering emits into a
        // live block (Cranelift drops the now-unreachable continuation).
        let guard = self.builder.ins().iconst(types::I8, 1);
        self.builder.ins().brif(guard, deopt, &[], cont, &[]);
        self.builder.switch_to_block(deopt);
        self.builder.seal_block(deopt);
        let ctx = self.vm();
        let sp = self.builder.use_var(self.sp_var);
        self.builder.ins().store(
            MemFlagsData::new(),
            sp,
            ctx,
            Offset32::new(std::mem::offset_of!(JitCallContext, suspend_sp) as i32),
        );
        let vm = self.vm_ptr();
        let ip = self.builder.ins().iconst(types::I64, index as i64);
        self.store_vm(vm, VM_IP_OFFSET, ip);
        let sentinel = self.builder.ins().iconst(types::I64, DISPATCH_DEOPT as i64);
        self.builder.ins().return_(&[sentinel]);
        self.builder.switch_to_block(cont);
        self.builder.seal_block(cont);
    }

    fn emit_step(&mut self, index: usize, step: &Step) -> Result<(), Unsupported> {
        // Cut 55: the pending-error dispatch and the control helpers pass the
        // interpreter's ip for this step (the loop-top increment means a
        // step's error/transfer is attributed to `index + 1`).
        self.current_step = index;
        // A step boundary drops the register-op accumulator provenance; only a
        // `RunRegBody` (which re-seeds the accumulator) re-establishes it.
        self.acc_is_number = false;
        // Cut 70: a catch/finally entry step resumes at the handler's
        // try-entry sp (saved at `EnterTry`). A helper error inside the try
        // leaves the erroring step's operands on the working stack — the
        // interpreter's covered error keeps them on its growing Vec (an
        // invisible leak), but the JIT's fixed buffer would overflow as a
        // hot catch/finally loop drifts +operands per iteration. The catch
        // and finally regions never read values from the try body, so
        // resuming at the entry depth is unobservable and bounds the buffer.
        // Skipped for suspension bodies: a resume restores the working
        // region into a FRESH buffer, so a pre-suspension try-entry sp (and
        // every other absolute sp) is stale after the resume.
        if !self.has_suspension
            && let Some(handler) = self.handler_entry_steps.get(&index)
        {
            let offset = self.builder.use_var(self.handler_sp_vars[*handler]);
            let base = self.builder.use_var(self.base_var);
            let entry = self.builder.ins().iadd(base, offset);
            self.builder.def_var(self.sp_var, entry);
        }
        // The compiled GC safe point: a block that runs once per iteration —
        // a back-edge target or the certified `FastLoopHead` — polls the heap's
        // allocation counter (the interpreter's own back-edge trigger) and the
        // ctx's termination ticker.
        if (matches!(step, Step::FastLoopHead { .. }) || self.back_targets.contains(&index))
            && !self.probe_suppressed.contains(&index)
        {
            self.emit_gc_probe()?;
        }
        self.emit_deopt_probe(index);
        match step {
            Step::Push(value) => {
                let bits = match self.const_value(value) {
                    Ok(bits) => bits,
                    // Cut 54: the step-index fallback reads the payload back
                    // from the running body. Since Cut 62 `const_value`
                    // embeds a heap constant's bits directly (a plain
                    // string/bigint literal — `compile_literal` emits
                    // `Push(Value::String(..))`, only templates use
                    // `PushStr`), this arm is a safety net for any exotic
                    // value a `Push` should never carry.
                    Err(_) => {
                        let step_imm = self.builder.ins().iconst(types::I64, index as i64);
                        self.call_slow(self.sig_step, Helper::PushConst, &[step_imm])?
                    }
                };
                self.push(bits);
                self.fall_through(index);
            }
            Step::PushConst(pool) => {
                // The pool is traced by the body, so embedding its bits is
                // sound for the code's lifetime (same as a `Push(Value)` heap
                // constant).
                let value = match self.consts.get(*pool as usize) {
                    Some(value) => *value,
                    None => return Err(Unsupported::Step("PushConst pool index")),
                };
                let bits = self.const_value(&value)?;
                self.push(bits);
                self.fall_through(index);
            }
            Step::Pop => {
                self.pop();
                self.fall_through(index);
            }
            Step::Dup => {
                self.dup();
                self.fall_through(index);
            }
            Step::Dup2 => {
                // `[.., a, b]` -> `[.., a, b, a, b]` (the computed
                // compound/update path's duplicated `(object, key)` pair).
                let sp = self.builder.use_var(self.sp_var);
                let base = self.builder.ins().iadd_imm_s(sp, -16);
                let a = self.builder.ins().load(
                    types::I64,
                    MemFlagsData::new(),
                    base,
                    Offset32::new(0),
                );
                let b = self.builder.ins().load(
                    types::I64,
                    MemFlagsData::new(),
                    base,
                    Offset32::new(8),
                );
                self.builder
                    .ins()
                    .store(MemFlagsData::new(), a, sp, Offset32::new(0));
                self.builder
                    .ins()
                    .store(MemFlagsData::new(), b, sp, Offset32::new(8));
                let next = self.builder.ins().iadd_imm_s(sp, 16);
                self.builder.def_var(self.sp_var, next);
                self.fall_through(index);
            }
            Step::Binary(op) => {
                let rhs = self.pop();
                let lhs = self.pop();
                let res = self.emit_binary(*op, lhs, rhs)?;
                self.push(res);
                self.fall_through(index);
            }
            Step::BinaryImm { op, imm } => {
                let lhs = self.pop();
                let rhs = self.const_value(&Value::Number(*imm))?;
                let res = self.emit_binary(*op, lhs, rhs)?;
                self.push(res);
                self.fall_through(index);
            }
            Step::AddChain { count } => {
                // The operands sit in the machine-code working region in
                // source order (first deepest): pass the region base and
                // count to the `add_chain` helper, drop the consumed operands
                // and push the result. Like `ArrayFast`, the helper reads the
                // region the compiled code already rooted.
                let n = *count as usize;
                let sp = self.builder.use_var(self.sp_var);
                let args = self.builder.ins().iadd_imm_s(sp, -8 * (n as i64));
                let count_imm = self.builder.ins().iconst(types::I64, i64::from(*count));
                let res =
                    self.call_slow(self.sig_get_name, Helper::AddChain, &[args, count_imm])?;
                self.builder.def_var(self.sp_var, args);
                self.push(res);
                self.fall_through(index);
            }
            Step::Unary(op) => {
                let value = self.pop();
                let res = match op {
                    // `!x` cannot call user code and cannot throw
                    // (`ToBoolean`), so it lowers to the same truthiness test
                    // `JumpIfFalse` uses plus a select between the two
                    // Boolean tags — no slow-path call, no leaf-epoch bump.
                    UnaryOp::Not => {
                        let falsy = self.emit_truthiness(value)?;
                        let t = self.builder.ins().iconst(types::I64, self.true_bits);
                        let f = self.builder.ins().iconst(types::I64, self.false_bits);
                        let is_falsy = self.builder.ins().icmp_imm_u(IntCC::Equal, falsy, 1);
                        self.builder.ins().select(is_falsy, t, f)
                    }
                    // The coercing kinds (`+x`, `-x`, `~x`) may call user
                    // code and may throw, so they take the interpreter's
                    // `eval_unary_value` through `unary_slow`. `delete`/
                    // `void`/`typeof` never reach this arm (`compile_expr`
                    // lowers each to its own steps); the helper mirrors the
                    // interpreter's error for a stray one.
                    _ => {
                        let op_imm = self.builder.ins().iconst(types::I64, *op as i64);
                        self.call_slow(self.sig_get_name, Helper::UnarySlow, &[op_imm, value])?
                    }
                };
                self.push(res);
                self.fall_through(index);
            }
            Step::LoadLocal { slot } => {
                let bits = self.load_slot(*slot);
                if self.slot_is_lexical(*slot) {
                    self.emit_tdz_check(bits)?;
                }
                self.push(bits);
                self.fall_through(index);
            }
            Step::StoreLocal { slot } | Step::FusedStoreLocal { slot } => {
                let value = self.pop();
                if self.slot_is_lexical(*slot) {
                    let current = self.load_slot(*slot);
                    self.emit_tdz_check(current)?;
                }
                self.store_slot(*slot, value);
                // The interpreter's `FusedStoreLocal` also sets the statement
                // completion (a statement-position `x = v`); `StoreLocal` does
                // not — its result is popped by a following `SetCompletion`.
                if matches!(step, Step::FusedStoreLocal { .. }) {
                    self.emit_completion_store(value, false);
                }
                self.fall_through(index);
            }
            Step::InitLocal { slot } => {
                let value = self.pop();
                self.store_slot(*slot, value);
                self.fall_through(index);
            }
            Step::ResetTdz { slots } => {
                // The uninitialized marker is a plain bit pattern (`Value::
                // uninitialized()`), so re-arming a slot is one immediate
                // store per slot with no helper call.
                let marker = self
                    .builder
                    .ins()
                    .iconst(types::I64, Value::uninitialized().bits() as i64);
                for slot in slots {
                    self.store_slot(*slot, marker);
                }
                self.fall_through(index);
            }
            Step::Inc { slot } => {
                self.emit_update(*slot, UpdateOp::Increment, false, false, index)?
            }
            Step::Dec { slot } => {
                self.emit_update(*slot, UpdateOp::Decrement, false, false, index)?
            }
            Step::UpdateLocal { slot, op, prefix } => {
                self.emit_update(*slot, *op, *prefix, true, index)?
            }
            Step::LoadContextSlot { depth, index: slot } => {
                // Depth 0 reads the run the helper cached for this activation;
                // a deeper chain position stays on the shared env machinery.
                let res = if *depth == 0 {
                    self.emit_context_slot_read(
                        VM_CTX_RUN_OFFSET,
                        true,
                        *slot,
                        Helper::LoadContext,
                    )?
                } else {
                    let depth_imm = self.builder.ins().iconst(types::I64, *depth as i64);
                    let slot_imm = self.builder.ins().iconst(types::I64, *slot as i64);
                    self.call_slow(
                        self.sig_get_name,
                        Helper::LoadContext,
                        &[depth_imm, slot_imm],
                    )?
                };
                self.push(res);
                self.fall_through(index);
            }
            Step::StoreContextSlot { depth, index: slot } => {
                let value = self.pop();
                let depth_imm = self.builder.ins().iconst(types::I64, *depth as i64);
                let slot_imm = self.builder.ins().iconst(types::I64, *slot as i64);
                let _res = self.call_slow(
                    self.sig_set_name,
                    Helper::StoreContext,
                    &[depth_imm, slot_imm, value],
                )?;
                self.fall_through(index);
            }
            Step::InitContextSlot { index: slot } => {
                let value = self.pop();
                let slot_imm = self.builder.ins().iconst(types::I64, *slot as i64);
                let _res =
                    self.call_slow(self.sig_get_name, Helper::InitContext, &[slot_imm, value])?;
                self.fall_through(index);
            }
            Step::UpdateContextSlot {
                depth,
                index: slot,
                op,
                prefix,
            } => {
                let depth_imm = self.builder.ins().iconst(types::I64, *depth as i64);
                let slot_imm = self.builder.ins().iconst(types::I64, *slot as i64);
                let op_imm = self.builder.ins().iconst(types::I64, *op as i64);
                let prefix_imm = self.builder.ins().iconst(types::I64, *prefix as i64);
                let res = self.call_slow(
                    self.sig_call,
                    Helper::UpdateContext,
                    &[depth_imm, slot_imm, op_imm, prefix_imm],
                )?;
                self.push(res);
                self.fall_through(index);
            }
            Step::LoadPerIteration { depth, index: slot } => {
                // Depth 0 reads the run cached for the live per-iteration env
                // (a captured for-head binding's fresh copy); a deeper walk
                // stays on the shared env machinery.
                let res = if *depth == 0 {
                    self.emit_context_slot_read(
                        VM_LEX_RUN_OFFSET,
                        false,
                        *slot,
                        Helper::LoadPerIter,
                    )?
                } else {
                    let depth_imm = self.builder.ins().iconst(types::I64, *depth as i64);
                    let slot_imm = self.builder.ins().iconst(types::I64, *slot as i64);
                    self.call_slow(
                        self.sig_get_name,
                        Helper::LoadPerIter,
                        &[depth_imm, slot_imm],
                    )?
                };
                self.push(res);
                self.fall_through(index);
            }
            Step::StorePerIteration { depth, index: slot } => {
                let value = self.pop();
                let depth_imm = self.builder.ins().iconst(types::I64, *depth as i64);
                let slot_imm = self.builder.ins().iconst(types::I64, *slot as i64);
                let _res = self.call_slow(
                    self.sig_set_name,
                    Helper::StorePerIter,
                    &[depth_imm, slot_imm, value],
                )?;
                self.fall_through(index);
            }
            Step::UpdatePerIteration {
                depth,
                index: slot,
                op,
                prefix,
            } => {
                let depth_imm = self.builder.ins().iconst(types::I64, *depth as i64);
                let slot_imm = self.builder.ins().iconst(types::I64, *slot as i64);
                let op_imm = self.builder.ins().iconst(types::I64, *op as i64);
                let prefix_imm = self.builder.ins().iconst(types::I64, *prefix as i64);
                let res = self.call_slow(
                    self.sig_call,
                    Helper::UpdatePerIter,
                    &[depth_imm, slot_imm, op_imm, prefix_imm],
                )?;
                self.push(res);
                self.fall_through(index);
            }
            Step::GetVarReference => {
                // The reference stack's top read (no pop — the write path
                // consumes it); the value goes on the JIT stack.
                let res = self.call_slow(self.sig_tdz, Helper::GetVarReference, &[])?;
                self.push(res);
                self.fall_through(index);
            }
            Step::UpdateVarReference { op, prefix } => {
                let old = self.pop();
                let op_imm = self.builder.ins().iconst(types::I64, *op as i64);
                let prefix_imm = self.builder.ins().iconst(types::I64, *prefix as i64);
                let res = self.call_slow(
                    self.sig_set_name,
                    Helper::UpdateVarReference,
                    &[op_imm, prefix_imm, old],
                )?;
                self.push(res);
                self.fall_through(index);
            }
            Step::PutVarReferenceOp { op } => {
                let value = self.pop();
                let old = self.pop();
                let op_imm = self.builder.ins().iconst(types::I64, *op as i64);
                let res = self.call_slow(
                    self.sig_set_name,
                    Helper::PutVarReferenceOp,
                    &[op_imm, old, value],
                )?;
                self.push(res);
                self.fall_through(index);
            }
            Step::PopVarReference => {
                let _res = self.call_slow(self.sig_tdz, Helper::PopVarReference, &[])?;
                self.fall_through(index);
            }
            Step::Jump(target) => {
                let block = self.ensure_block(*target);
                self.builder.ins().jump(block, &[]);
            }
            Step::TypedArrayLengthHoist { target } => {
                // The hoisted-loop guard (gap-close M6 slice 2): pop the
                // receiver, probe its typed-array length; on a probe hit
                // push the length and fall through (the next step stores it
                // in the hidden hoist slot), else jump to the general
                // per-iteration loop (nothing pushed there).
                let object = self.pop();
                let len = self.emit_raw_call(self.sig_bool, Helper::TypedArrayLength, &[object])?;
                let sentinel = self
                    .builder
                    .ins()
                    .iconst(types::I64, TYPED_ARRAY_LENGTH_SENTINEL as i64);
                let hit = self.builder.ins().icmp(IntCC::NotEqual, len, sentinel);
                let hit_block = self.builder.create_block();
                let miss = self.ensure_block(*target);
                self.builder.ins().brif(hit, hit_block, &[], miss, &[]);
                self.builder.switch_to_block(hit_block);
                self.push(len);
                self.fall_through(index);
                self.builder.seal_block(hit_block);
            }
            Step::HoistMemberGuard {
                reads,
                prim_slots,
                numbers,
                int_slots,
                target,
            } => {
                // LICM: verify every value-operand slot holds a non-object
                // primitive, then probe each invariant read. A full hit stores
                // the values in the hidden frame slots and falls through; any
                // miss jumps to the general per-iteration loop (nothing
                // stored there matters).
                let miss = self.ensure_block(*target);
                let mut bad: Option<ClifValue> = None;
                for slot in prim_slots {
                    let value = self.load_slot(*slot);
                    let bad_slot = if *numbers {
                        // The RHS result must be a Number for the raw-f64
                        // num-slot reduction.
                        let is_num = self.is_number(value);
                        let is_num = self.bint(is_num);
                        self.builder.ins().icmp_imm_u(IntCC::Equal, is_num, 0)
                    } else {
                        self.emit_value_dangerous(value, false)
                    };
                    bad = Some(match bad {
                        Some(prev) => self.builder.ins().bor(prev, bad_slot),
                        None => bad_slot,
                    });
                }
                for slot in int_slots {
                    // The int32 loop-accumulator plan's guard: the slot must be
                    // a double that is an exact i32 (the saturating round trip
                    // rejects NaN, a fraction, and anything out of range).
                    let value = self.load_slot(*slot);
                    let is_num = self.is_number(value);
                    let is_num = self.bint(is_num);
                    let num = self.value_as_f64(value);
                    let int = self.builder.ins().fcvt_to_sint_sat(types::I32, num);
                    let back = self.builder.ins().fcvt_from_sint(types::F64, int);
                    let exact = self.builder.ins().fcmp(FloatCC::Equal, back, num);
                    let exact = self.bint(exact);
                    let good = self.builder.ins().band(is_num, exact);
                    let bad_slot = self.builder.ins().icmp_imm_u(IntCC::Equal, good, 0);
                    bad = Some(match bad {
                        Some(prev) => self.builder.ins().bor(prev, bad_slot),
                        None => bad_slot,
                    });
                }
                if let Some(bad) = bad {
                    let ok = self.builder.create_block();
                    self.builder.ins().brif(bad, miss, &[], ok, &[]);
                    self.builder.switch_to_block(ok);
                    self.builder.seal_block(ok);
                }
                for (recv_slot, name, hoist_slot, strict) in reads {
                    let object = self.load_slot(*recv_slot);
                    let value = self.emit_member_cell_probe(object, *name, Some(miss))?;
                    let danger = self.emit_value_dangerous(value, *strict);
                    let cont = self.builder.create_block();
                    self.builder.ins().brif(danger, miss, &[], cont, &[]);
                    self.builder.switch_to_block(cont);
                    self.store_slot(*hoist_slot, value);
                    self.builder.seal_block(cont);
                }
                self.fall_through(index);
            }
            Step::HoistGlobalGuard { reads, env, target } => {
                // LICM: probe each invariant global's data cell; a hit with a
                // non-object value stores it in the hidden slot, any miss
                // jumps to the general per-iteration loop. An `env` read is
                // only a global read when the body's own reads are unshadowed
                // (the `LoadIdent` fast-path gate), so gate the whole probe on
                // the ctx's `globals_unshadowed`.
                let miss = self.ensure_block(*target);
                if *env {
                    let ctx = self.vm();
                    let clean = self.builder.ins().load(
                        types::I8,
                        MemFlagsData::new(),
                        ctx,
                        Offset32::new(
                            std::mem::offset_of!(JitCallContext, globals_unshadowed) as i32
                        ),
                    );
                    let clean_ok = self.builder.ins().icmp_imm_u(IntCC::NotEqual, clean, 0);
                    let cont = self.builder.create_block();
                    self.builder.ins().brif(clean_ok, cont, &[], miss, &[]);
                    self.builder.switch_to_block(cont);
                    self.builder.seal_block(cont);
                }
                for (name, hoist_slot) in reads {
                    let value = self.emit_global_read_probe(*name, Some(miss))?;
                    let danger = self.emit_value_dangerous(value, false);
                    let cont = self.builder.create_block();
                    self.builder.ins().brif(danger, miss, &[], cont, &[]);
                    self.builder.switch_to_block(cont);
                    self.store_slot(*hoist_slot, value);
                    self.builder.seal_block(cont);
                }
                self.fall_through(index);
            }
            Step::JumpIfFalse(target) => {
                let bits = self.pop();
                let falsy = self.emit_truthiness(bits)?;
                let block = self.ensure_block(*target);
                self.cond_jump(falsy, true, block, index + 1);
            }
            Step::JumpIfTrue(target) => {
                let bits = self.pop();
                let falsy = self.emit_truthiness(bits)?;
                let block = self.ensure_block(*target);
                self.cond_jump(falsy, false, block, index + 1);
            }
            Step::JumpIfFalseKeep(target) => {
                let bits = self.top();
                let falsy = self.emit_truthiness(bits)?;
                let block = self.ensure_block(*target);
                self.cond_jump(falsy, true, block, index + 1);
            }
            Step::JumpIfTrueKeep(target) => {
                let bits = self.top();
                let falsy = self.emit_truthiness(bits)?;
                let block = self.ensure_block(*target);
                self.cond_jump(falsy, false, block, index + 1);
            }
            Step::JumpIfNullishKeep(target) => {
                // Interpreter pops first and re-pushes only on the nullish
                // branch; the non-nullish fallthrough sees the value consumed.
                let bits = self.pop();
                let nullish = self.emit_nullish(bits);
                let target_block = self.ensure_block(*target);
                let next_block = self.ensure_block(index + 1);
                let pushed = self.builder.create_block();
                let cond = self.builder.ins().icmp_imm_u(IntCC::NotEqual, nullish, 0);
                self.builder.ins().brif(cond, pushed, &[], next_block, &[]);
                self.builder.switch_to_block(pushed);
                self.builder.seal_block(pushed);
                self.push(bits);
                self.builder.ins().jump(target_block, &[]);
            }
            Step::JumpIfNotNullishKeep(target) => {
                let bits = self.top();
                let nullish = self.emit_nullish(bits);
                let block = self.ensure_block(*target);
                self.cond_jump(nullish, false, block, index + 1);
            }
            Step::JumpIfLtImm { slot, imm, target } => {
                self.emit_rel_test_jump(*slot, *imm, BinaryOp::LessThan, *target, index + 1)?
            }
            Step::JumpIfEqImm { slot, imm, target } => {
                self.emit_strict_eq_jump(*slot, *imm, false, *target, index + 1)?
            }
            Step::JumpIfNeqImm { slot, imm, target } => {
                self.emit_strict_eq_jump(*slot, *imm, true, *target, index + 1)?
            }
            Step::JumpIfLeImm { slot, imm, target } => {
                self.emit_rel_test_jump(*slot, *imm, BinaryOp::LessEqual, *target, index + 1)?
            }
            Step::JumpIfGtImm { slot, imm, target } => {
                self.emit_rel_test_jump(*slot, *imm, BinaryOp::GreaterThan, *target, index + 1)?
            }
            Step::JumpIfGeImm { slot, imm, target } => {
                self.emit_rel_test_jump(*slot, *imm, BinaryOp::GreaterEqual, *target, index + 1)?
            }
            Step::JumpIfRelLimit {
                op,
                slot,
                limit,
                target,
            } => {
                // The fused loop test with a fast-binding limit (`i < n`
                // where `n` is a slot/global). The head label is the loop's
                // back-edge target, so this runs once per ITERATION for the
                // general loop shape (`for (let i = 0; i < n; i++)` whose
                // head is not a `FastLoopHead`): the both-number comparison
                // must be inline, with `relational_slow` only for a
                // non-Number operand. The counter and the limit slots are
                // TDZ-checked like `LoadLocal`.
                let counter = self.load_slot(*slot);
                if self.slot_is_lexical(*slot) {
                    self.emit_tdz_check(counter)?;
                }
                let limit_bits = match limit {
                    RelLimit::Imm(_) => {
                        unreachable!("the literal limit uses the JumpIf*Imm steps")
                    }
                    RelLimit::Slot(limit_slot) => {
                        let bits = self.load_slot(*limit_slot);
                        if self.slot_is_lexical(*limit_slot) {
                            self.emit_tdz_check(bits)?;
                        }
                        bits
                    }
                    RelLimit::Global(name) => self.emit_global_read(*name)?,
                };
                let test = self.emit_rel_test2(*op, counter, limit_bits)?;
                let block = self.ensure_block(*target);
                self.cond_jump(test, false, block, index + 1);
            }
            Step::FastLoopBind { var, num } => {
                self.emit_fast_loop_bind(*var)?;
                if let Some(slot) = num {
                    if self.int_slot_var(*slot).is_some() {
                        self.seed_int_slot(*slot);
                    } else {
                        self.seed_num_slot(*slot);
                    }
                }
                self.fall_through(index);
            }
            Step::FastLoopStore { var, num } => {
                self.emit_fast_loop_store(*var)?;
                if let Some(slot) = num {
                    if self.int_slot_var(*slot).is_some() {
                        self.flush_int_slot(*slot);
                    } else {
                        self.flush_num_slot(*slot);
                    }
                }
                self.fall_through(index);
            }
            // Seed/flush the per-Vm string builder around a planned
            // append loop; the inert placeholder (`None`) is a no-op.
            Step::BuilderBind { slot } => {
                if let Some(slot) = slot {
                    let slot_imm = self.builder.ins().iconst(types::I64, *slot as i64);
                    self.call_slow(self.sig_bool, Helper::BuilderBind, &[slot_imm])?;
                }
                self.fall_through(index);
            }
            Step::BuilderStore { slot } => {
                if let Some(slot) = slot {
                    let slot_imm = self.builder.ins().iconst(types::I64, *slot as i64);
                    self.call_slow(self.sig_bool, Helper::BuilderStore, &[slot_imm])?;
                }
                self.fall_through(index);
            }
            Step::FastLoopHead {
                var,
                op,
                limit,
                inc,
                body_start,
                after,
            } => self.emit_fast_loop_head(*var, *op, *limit, *inc, *body_start, *after)?,
            Step::RunRegBody { ops } => {
                let sp = self.builder.use_var(self.sp_var);
                let entry_sp = self.stack_offset(sp);
                self.seed_acc_undefined();
                let returns = matches!(ops.last(), Some(LeafOp::ReturnAcc));
                // Cut 55: a helper error inside the run must truncate the
                // transient stack use to the entry depth before the pending
                // dispatch (the interpreter truncates before propagating).
                self.error_sp = Some(entry_sp);
                for (op_index, op) in ops.iter().enumerate() {
                    self.emit_leaf_op(index, op_index, op)?;
                }
                self.error_sp = None;
                if returns {
                    // `ReturnAcc` already terminated the block.
                    return Ok(());
                }
                // The interpreter truncates the register body's transient
                // stack use to the entry length.
                self.set_sp_offset(entry_sp);
                self.fall_through(index);
            }
            Step::PushAcc => {
                let bits = self.counter_bits();
                self.push(bits);
                self.fall_through(index);
            }
            Step::PopAcc => {
                let bits = self.pop();
                let num = self.value_as_f64(bits);
                let is_num = self.is_number(bits);
                let zero = self.builder.ins().f64const(0.0);
                let sel = self.builder.ins().select(is_num, num, zero);
                self.builder.def_var(self.counter_var, sel);
                self.fall_through(index);
            }
            Step::IncAcc => {
                self.inc_counter(1.0);
                self.fall_through(index);
            }
            Step::DecAcc => {
                self.inc_counter(-1.0);
                self.fall_through(index);
            }
            Step::GetMemberName { name } => {
                let object = self.pop();
                let value = self.emit_member_read_chained(object, *name)?;
                self.push(value);
                self.fall_through(index);
            }
            Step::GetMemberComputed => {
                let key = self.pop();
                let object = self.pop();
                let res = self.emit_element_read(object, key)?;
                self.push(res);
                self.fall_through(index);
            }
            Step::GetMemberComputedKeep => {
                // Compound/update: the `(object, key)` pair was duplicated; the
                // read consumes one copy and the original key stays below for
                // the write. A primitive key needs no conversion (ToPropertyKey
                // is idempotent and side-effect free), so the read keeps the
                // raw numeric key and stays on the inline element path. An
                // Object/Function key runs ToPrimitive, which must happen
                // exactly once: convert here and store the converted key into
                // the write copy. A nullish receiver throws before any
                // conversion (spec 13.3.3 step 3 precedes step 6).
                let key = self.pop();
                let object = self.pop();
                let value_var = self.builder.declare_var(types::I64);
                let nullish_blk = self.builder.create_block();
                let ktest = self.builder.create_block();
                let convert = self.builder.create_block();
                let prim = self.builder.create_block();
                let merge = self.builder.create_block();
                let nullish = self.emit_nullish(object);
                self.builder
                    .ins()
                    .brif(nullish, nullish_blk, &[], ktest, &[]);
                // Nullish: the read helper raises the TypeError itself.
                self.builder.switch_to_block(nullish_blk);
                let _ =
                    self.call_slow(self.sig_get_comp, Helper::GetMemberComputed, &[object, key])?;
                self.builder.ins().jump(merge, &[]);
                // Object/Function key? Those can run user code in ToPrimitive.
                self.builder.switch_to_block(ktest);
                let needs = self.is_object_or_function(key);
                self.builder.ins().brif(needs, convert, &[], prim, &[]);
                self.builder.switch_to_block(convert);
                let converted =
                    self.call_slow(self.sig_bool, Helper::ObjectKeyToPropertyKey, &[key])?;
                let sp = self.builder.use_var(self.sp_var);
                let out = self.builder.ins().iadd_imm_s(sp, -8);
                self.builder
                    .ins()
                    .store(MemFlagsData::new(), converted, out, Offset32::new(0));
                let res = self.emit_element_read(object, converted)?;
                self.builder.def_var(value_var, res);
                self.builder.ins().jump(merge, &[]);
                self.builder.switch_to_block(prim);
                let res = self.emit_element_read(object, key)?;
                self.builder.def_var(value_var, res);
                self.builder.ins().jump(merge, &[]);
                self.builder.seal_block(nullish_blk);
                self.builder.seal_block(ktest);
                self.builder.seal_block(convert);
                self.builder.seal_block(prim);
                self.builder.seal_block(merge);
                self.builder.switch_to_block(merge);
                let value = self.builder.use_var(value_var);
                self.push(value);
                self.fall_through(index);
            }
            Step::AssignMemberName { name, op } => {
                // `[object, old?, value]` — the compound forms carry the
                // cached GetValue (the `Dup` + `GetMemberName` the compiler
                // emitted) between the object and the value.
                let value = self.pop();
                let old = if is_compound_assign(op) {
                    Some(self.pop())
                } else {
                    None
                };
                let object = self.pop();
                let op_imm = self.builder.ins().iconst(types::I64, *op as i64);
                let name_imm = self.builder.ins().iconst(types::I64, *name as i64);
                let old_imm = match old {
                    Some(bits) => bits,
                    None => self.builder.ins().iconst(types::I64, self.undef_bits),
                };
                // Cut 40: inline the write for a plain-object receiver whose
                // member value cell validates (the property is an own
                // writable data property since the cell was warmed): the
                // compound's new value is computed here when both operands
                // are numbers with an inline op (the f64 op is exact), then
                // `set_member_slot` writes the property vector in place —
                // no `assign_member_name` helper, no [[Set]] chain walk.
                // Non-number compounds, non-inline ops, cold cells, and
                // non-object receivers fall back to the full helper (which
                // applies the op).
                let ctx = self.vm();
                let compound = is_compound_assign(op);
                let inline_compound = compound
                    && matches!(
                        op,
                        AssignOp::AddAssign
                            | AssignOp::SubAssign
                            | AssignOp::MulAssign
                            | AssignOp::DivAssign
                    );
                let is_heap = self.builder.ins().band_imm_u(object, crux::TAG_MASK as i64);
                let is_obj =
                    self.builder
                        .ins()
                        .icmp_imm_u(IntCC::Equal, is_heap, crux::TAG_PREFIX as i64);
                let tag = self.builder.ins().ushr_imm_u(object, 44);
                let tag = self.builder.ins().band_imm_u(tag, 0xF);
                let tag_obj =
                    self.builder
                        .ins()
                        .icmp_imm_u(IntCC::Equal, tag, crux::TAG_OBJECT as i64);
                let obj_ok = self.builder.ins().band(is_obj, tag_obj);
                let gate = if inline_compound {
                    let old_bits = old.expect("compound assigns carry the cached old value");
                    let old_num = self.is_number(old_bits);
                    let value_num = self.is_number(value);
                    let nums = self.builder.ins().band(old_num, value_num);
                    self.builder.ins().band(obj_ok, nums)
                } else if compound {
                    // A compound op the machine code cannot inline
                    // (rem/exp/bitwise/shifts, or non-number operands): the
                    // helper applies it.
                    self.builder.ins().iconst(types::I8, 0)
                } else {
                    obj_ok
                };
                let new_var = self.builder.declare_var(types::I64);
                let fast_prep = self.builder.create_block();
                let slow = self.builder.create_block();
                let merge = self.builder.create_block();
                self.builder.ins().brif(gate, fast_prep, &[], slow, &[]);
                // The inline new-value computation, then the member-cell
                // probe (mirrors `GetMemberName`): the live id/generation
                // must match the cell the interpreter warmed on an own
                // data-property read.
                self.builder.switch_to_block(fast_prep);
                let new = if inline_compound {
                    let old_bits = old.expect("compound assigns carry the cached old value");
                    let old_f = self.value_as_f64(old_bits);
                    let value_f = self.value_as_f64(value);
                    let res = match op {
                        AssignOp::AddAssign => self.builder.ins().fadd(old_f, value_f),
                        AssignOp::SubAssign => self.builder.ins().fsub(old_f, value_f),
                        AssignOp::MulAssign => self.builder.ins().fmul(old_f, value_f),
                        AssignOp::DivAssign => self.builder.ins().fdiv(old_f, value_f),
                        _ => unreachable!("the gate restricted the compound op"),
                    };
                    let res_bits = self
                        .builder
                        .ins()
                        .bitcast(types::I64, MemFlagsData::new(), res);
                    self.canon(res_bits)
                } else {
                    value
                };
                self.builder.def_var(new_var, new);
                let cells = self.builder.ins().load(
                    types::I64,
                    MemFlagsData::new(),
                    ctx,
                    Offset32::new(std::mem::offset_of!(JitCallContext, member_value_cells) as i32),
                );
                let ptr = self
                    .builder
                    .ins()
                    .band_imm_u(object, crux::PAYLOAD_MASK as i64);
                let ptr = self.builder.ins().ishl_imm_u(ptr, 4);
                // The payload stores the `GcBox` base; the `JsObject` sits
                // after the box header (`mark` + `size`).
                let ptr = self
                    .builder
                    .ins()
                    .iadd_imm_s(ptr, crux::heap::GCBOX_DATA_OFFSET as i64);
                let live_id = self.builder.ins().load(
                    types::I64,
                    MemFlagsData::new(),
                    ptr,
                    Offset32::new(std::mem::offset_of!(crux::JsObject, id) as i32),
                );
                let live_gen = self.builder.ins().load(
                    types::I32,
                    MemFlagsData::new(),
                    ptr,
                    Offset32::new(std::mem::offset_of!(crux::JsObject, generation) as i32),
                );
                let cell_slot =
                    crate::cells::member_value_cell_slot(&mut self.builder, live_id, name_imm);
                let index_bytes = self
                    .builder
                    .ins()
                    .imul_imm_s(cell_slot, std::mem::size_of::<MemberValueCell>() as i64);
                let cell = self.builder.ins().iadd(cells, index_bytes);
                let cell_id = self.builder.ins().load(
                    types::I64,
                    MemFlagsData::new(),
                    cell,
                    Offset32::new(std::mem::offset_of!(MemberValueCell, id) as i32),
                );
                let cell_name = self.builder.ins().load(
                    types::I32,
                    MemFlagsData::new(),
                    cell,
                    Offset32::new(std::mem::offset_of!(MemberValueCell, name) as i32),
                );
                let cell_gen = self.builder.ins().load(
                    types::I32,
                    MemFlagsData::new(),
                    cell,
                    Offset32::new(std::mem::offset_of!(MemberValueCell, generation) as i32),
                );
                let id_ok = self.builder.ins().icmp(IntCC::Equal, cell_id, live_id);
                let name_ok = self
                    .builder
                    .ins()
                    .icmp_imm_u(IntCC::Equal, cell_name, *name as i64);
                let gen_ok = self.builder.ins().icmp(IntCC::Equal, cell_gen, live_gen);
                let id_name_ok = self.builder.ins().band(id_ok, name_ok);
                let ok = self.builder.ins().band(id_name_ok, gen_ok);
                let fast = self.builder.create_block();
                let deferred_check = self.builder.create_block();
                let deferred_done = self.builder.create_block();
                if compound {
                    // Compounds keep the old miss-to-helper behavior (their
                    // cached old value came from the value-cell-validated
                    // read); a value-cell hit routes through the vector-free
                    // field store first (the computed `new` is the stored
                    // value).
                    self.builder.ins().brif(ok, deferred_check, &[], slow, &[]);
                    self.builder.switch_to_block(deferred_check);
                    self.emit_deferred_inline_store(
                        object,
                        name_imm,
                        new,
                        *name,
                        fast,
                        deferred_done,
                    )?;
                } else {
                    // Slice 2: on a value-cell miss a map-described key
                    // routes through the shared (map id, name) cells; the
                    // vector-free field store is served inline
                    // (`emit_deferred_field_store`), and every other shape
                    // falls to the narrow `set_member_slot` write below (the
                    // helper's own writable check is the backstop) or the
                    // full assign helper. The value-cell hit routes through
                    // the same vector-free store first.
                    let shape = self.builder.create_block();
                    let shape_hit = self.builder.create_block();
                    self.builder.ins().brif(ok, deferred_check, &[], shape, &[]);
                    self.builder.switch_to_block(deferred_check);
                    self.emit_deferred_inline_store(
                        object,
                        name_imm,
                        value,
                        *name,
                        fast,
                        deferred_done,
                    )?;
                    self.builder.switch_to_block(shape);
                    self.emit_shape_store_probe(object, name_imm, shape_hit, slow)?;
                    self.builder.switch_to_block(shape_hit);
                    self.emit_deferred_field_store(
                        object,
                        name_imm,
                        value,
                        *name,
                        fast,
                        deferred_done,
                    )?;
                }
                // The inline field store's result is the stored value.
                self.builder.switch_to_block(deferred_done);
                if compound {
                    self.push(new);
                } else {
                    self.push(value);
                }
                self.builder.ins().jump(merge, &[]);
                // The fast path: the helper writes the property vector in
                // place and refreshes the cell (the write does not bump the
                // generation, so the next read probe stays warm). The result
                // is the stored value.
                self.builder.switch_to_block(fast);
                let new = self.builder.use_var(new_var);
                let stored = self.call_slow(
                    self.sig_set_name,
                    Helper::SetMemberSlot,
                    &[object, name_imm, new],
                )?;
                self.push(stored);
                self.builder.ins().jump(merge, &[]);
                // The slow path: the full helper (applies the op with the
                // general machinery).
                self.builder.switch_to_block(slow);
                let res = self.call_slow(
                    self.sig_assign,
                    Helper::AssignMemberName,
                    &[op_imm, object, name_imm, old_imm, value],
                )?;
                self.push(res);
                self.builder.ins().jump(merge, &[]);
                self.builder.seal_block(merge);
                self.builder.switch_to_block(merge);
                self.fall_through(index);
            }
            Step::AssignMemberComputed { op } => {
                // `[object, key, old?, value]`.
                let value = self.pop();
                let old = if is_compound_assign(op) {
                    Some(self.pop())
                } else {
                    None
                };
                let key = self.pop();
                let object = self.pop();
                let op_imm = self.builder.ins().iconst(types::I64, *op as i64);
                let old_imm = match old {
                    Some(bits) => bits,
                    None => self.builder.ins().iconst(types::I64, self.undef_bits),
                };
                if !is_compound_assign(op) {
                    // The inline dense-array append (gap-close M1 C): gate
                    // on the receiver being a dense Array (`array_dense`),
                    // the key a canonical index Number equal to
                    // `slots.length`, then run the stateful append through
                    // the narrow `dense_array_append` helper (extensibility,
                    // chain-clean, push, length + mirror, generation). The
                    // in-place-update / hole-fill / spill shapes and the
                    // typed-array stores fall through to the inline typed
                    // gate / `fast_array_element_write`, and anything else to
                    // `assign_member_computed` — the fallback re-runs the
                    // checks and the [[Set]] machinery correctly (nothing
                    // observable ran on the fast paths).
                    let ta_gate = self.builder.create_block();
                    let overwrite = self.builder.create_block();
                    let fast = self.builder.create_block();
                    let fallback = self.builder.create_block();
                    let merge = self.builder.create_block();
                    self.emit_dense_array_append_inline(object, key, value, ta_gate, merge)?;
                    // The machine typed-array store (gap-close M5c): a fixed
                    // Uint8Array element store with a byte-valued Number key
                    // + value writes the byte straight into the block; the
                    // other typed-array shapes fall to the legacy helper.
                    self.builder.switch_to_block(ta_gate);
                    self.emit_typed_array_store_inline(object, key, value, overwrite, merge)?;
                    // The in-place overwrite arm (G20): a canonical index below
                    // the length writes an existing dense element in machine
                    // code (the append arm only serves `index == length`).
                    self.builder.switch_to_block(overwrite);
                    self.emit_dense_element_store_into(object, key, value, fast, merge)?;
                    // The legacy helper: typed arrays, hole-fills,
                    // spilled/non-dense arrays, and non-canonical keys (the
                    // pre-existing inline element-store fast path).
                    self.builder.switch_to_block(fast);
                    let ok = self.emit_raw_call(
                        self.sig_binary,
                        Helper::FastArrayElementWrite,
                        &[object, key, value],
                    )?;
                    let hit = self.builder.ins().icmp_imm_u(IntCC::Equal, ok, 1);
                    self.builder.ins().brif(hit, merge, &[], fallback, &[]);
                    self.builder.seal_block(fast);
                    self.builder.switch_to_block(fallback);
                    self.call_slow(
                        self.sig_assign,
                        Helper::AssignMemberComputed,
                        &[op_imm, object, key, old_imm, value],
                    )?;
                    // The slow path's stored value is the RHS for a plain
                    // `=` — the merge below pushes `value` for ALL paths, so
                    // the fallback must not push its result too (an extra
                    // slot would leave the working stack one deeper than
                    // `max_stack_usage` accounts and overrun the buffer).
                    self.builder.ins().jump(merge, &[]);
                    self.builder.seal_block(fallback);
                    self.builder.switch_to_block(merge);
                    self.push(value);
                    self.fall_through(index);
                } else {
                    // Compound computed assign (`a[k] op= v`). For a dense
                    // Array receiver, a canonical index, and two numeric
                    // operands the new value is computed inline and written
                    // through the inline element store (the register tier's
                    // `CompoundMemberComputedLocal` shape). Every other shape —
                    // a string/object operand, a non-`+ - * /` op, a hole, a
                    // spilled array, or a String key — keeps the full
                    // `AssignMemberComputed` helper.
                    let old_bits = old.expect("compound assigns carry the cached old value");
                    let result_var = self.builder.declare_var(types::I64);
                    let merge = self.builder.create_block();
                    let helper = self.builder.create_block();
                    let inline_op = matches!(
                        op,
                        AssignOp::AddAssign
                            | AssignOp::SubAssign
                            | AssignOp::MulAssign
                            | AssignOp::DivAssign
                    );
                    if inline_op {
                        let calc = self.builder.create_block();
                        let old_num = self.is_number(old_bits);
                        let value_num = self.is_number(value);
                        let nums = self.builder.ins().band(old_num, value_num);
                        self.builder.ins().brif(nums, calc, &[], helper, &[]);
                        self.builder.switch_to_block(calc);
                        let old_f = self.value_as_f64(old_bits);
                        let value_f = self.value_as_f64(value);
                        let res = match op {
                            AssignOp::AddAssign => self.builder.ins().fadd(old_f, value_f),
                            AssignOp::SubAssign => self.builder.ins().fsub(old_f, value_f),
                            AssignOp::MulAssign => self.builder.ins().fmul(old_f, value_f),
                            AssignOp::DivAssign => self.builder.ins().fdiv(old_f, value_f),
                            _ => unreachable!("the gate restricted the compound op"),
                        };
                        let res_bits =
                            self.builder
                                .ins()
                                .bitcast(types::I64, MemFlagsData::new(), res);
                        let new = self.canon(res_bits);
                        self.builder.def_var(result_var, new);
                        self.emit_dense_element_store_into(object, key, new, helper, merge)?;
                        self.builder.seal_block(calc);
                    } else {
                        self.builder.ins().jump(helper, &[]);
                    }
                    self.builder.switch_to_block(helper);
                    let res = self.call_slow(
                        self.sig_assign,
                        Helper::AssignMemberComputed,
                        &[op_imm, object, key, old_imm, value],
                    )?;
                    self.builder.def_var(result_var, res);
                    self.builder.ins().jump(merge, &[]);
                    self.builder.seal_block(helper);
                    self.builder.seal_block(merge);
                    self.builder.switch_to_block(merge);
                    let result = self.builder.use_var(result_var);
                    self.push(result);
                    self.fall_through(index);
                }
            }
            Step::CallFast {
                argc,
                direct_eval,
                span: _,
            } => {
                // `[..., this, callee, a1..aN]` on the JIT stack; the probe
                // reads the callee by address, and the in-frame leaf path
                // (when the callee is an inlineable leaf) replaces the whole
                // region with the result. The slow path passes the argument
                // region by pointer (the helper copies it out before running
                // the interpreter's call machinery). `direct_eval` (Cut 62:
                // the compiler never emits a true flag — a direct eval
                // always takes the vector form — but the slow path routes
                // it correctly if one appears).
                let sp = self.builder.use_var(self.sp_var);
                let args_ptr = self.builder.ins().iadd_imm_s(sp, -((*argc as i64) * 8));
                let callee_ptr = self.builder.ins().iadd_imm_s(sp, -((*argc as i64 + 1) * 8));
                let this_ptr = self.builder.ins().iadd_imm_s(sp, -((*argc as i64 + 2) * 8));
                let callee = self.builder.ins().load(
                    types::I64,
                    MemFlagsData::new(),
                    callee_ptr,
                    Offset32::new(0),
                );
                let this = self.builder.ins().load(
                    types::I64,
                    MemFlagsData::new(),
                    this_ptr,
                    Offset32::new(0),
                );
                let argc_imm = self.builder.ins().iconst(types::I64, i64::from(*argc));
                self.emit_call(
                    index,
                    callee,
                    this,
                    args_ptr,
                    argc_imm,
                    this_ptr,
                    *direct_eval,
                    true,
                )?;
            }
            Step::CallIntrinsic {
                kind,
                argc,
                span: _,
            } => {
                // Stage B: `[..., this, callee, a1..aN]` with the callee the
                // member read's result. When it is the realm's `%`-named
                // intrinsic for `kind` (`intrinsic_bits[kind]`, 0 when the body
                // has none) and the receiver/argument shapes allow, the machine
                // code computes the operation in place; otherwise it falls to
                // `emit_call`. The identity check is the retirement: a
                // reassigned method no longer matches.
                let sp = self.builder.use_var(self.sp_var);
                let args_ptr = self.builder.ins().iadd_imm_s(sp, -((*argc as i64) * 8));
                let callee_ptr = self.builder.ins().iadd_imm_s(sp, -((*argc as i64 + 1) * 8));
                let this_ptr = self.builder.ins().iadd_imm_s(sp, -((*argc as i64 + 2) * 8));
                let callee = self.builder.ins().load(
                    types::I64,
                    MemFlagsData::new(),
                    callee_ptr,
                    Offset32::new(0),
                );
                let this = self.builder.ins().load(
                    types::I64,
                    MemFlagsData::new(),
                    this_ptr,
                    Offset32::new(0),
                );
                let argc_imm = self.builder.ins().iconst(types::I64, i64::from(*argc));
                let ctx = self.vm();
                let bits_ptr = self.builder.ins().load(
                    types::I64,
                    MemFlagsData::new(),
                    ctx,
                    Offset32::new(std::mem::offset_of!(JitCallContext, intrinsic_bits) as i32),
                );
                let expected = self.builder.ins().load(
                    types::I64,
                    MemFlagsData::new(),
                    bits_ptr,
                    Offset32::new((*kind as usize * 8) as i32),
                );
                let non_zero = self.builder.ins().icmp_imm_u(IntCC::NotEqual, expected, 0);
                let callee_ok = self.builder.ins().icmp(IntCC::Equal, callee, expected);
                let arg1 = self.builder.ins().load(
                    types::I64,
                    MemFlagsData::new(),
                    args_ptr,
                    Offset32::new(0),
                );
                let arg_ok = self.is_number(arg1);
                let callee_gate = self.builder.ins().band(non_zero, callee_ok);
                let mut set_has_map_ok = None;
                let mut string_index_of_ok = None;
                let gate = match kind {
                    // `get`/`set`/`at`/`includes` validate their receiver (and
                    // the index/`from`) in the helper, so only the callee
                    // identity is guarded here.
                    Intrinsic::MapGet
                    | Intrinsic::SetAdd
                    | Intrinsic::MapSet
                    | Intrinsic::ArrayAt
                    | Intrinsic::ArrayIncludes
                    | Intrinsic::ArrayPush
                    | Intrinsic::ArrayPop
                    | Intrinsic::ArrayReverse
                    | Intrinsic::StringSlice => callee_gate,
                    // `indexOf` is shared between Array and String: accept either
                    // identity and branch to the matching helper below.
                    Intrinsic::ArrayIndexOf => {
                        let str_bits = self.builder.ins().load(
                            types::I64,
                            MemFlagsData::new(),
                            bits_ptr,
                            Offset32::new((Intrinsic::StringIndexOf as usize * 8) as i32),
                        );
                        let str_ok = self.builder.ins().icmp(IntCC::Equal, callee, str_bits);
                        string_index_of_ok = Some(str_ok);
                        let any = self.builder.ins().bor(callee_ok, str_ok);
                        self.builder.ins().band(non_zero, any)
                    }
                    // `has` is shared between Set and Map: accept either identity
                    // here and branch to the matching helper below. The
                    // `map_ok` value is reused in the fast block to pick the
                    // branch.
                    Intrinsic::SetHas => {
                        let map_bits = self.builder.ins().load(
                            types::I64,
                            MemFlagsData::new(),
                            bits_ptr,
                            Offset32::new((Intrinsic::MapHas as usize * 8) as i32),
                        );
                        let map_ok = self.builder.ins().icmp(IntCC::Equal, callee, map_bits);
                        set_has_map_ok = Some(map_ok);
                        let any = self.builder.ins().bor(callee_ok, map_ok);
                        self.builder.ins().band(non_zero, any)
                    }
                    // A `this`-reading string method also needs a String
                    // primitive receiver and a Number position.
                    Intrinsic::StringCharCodeAt => {
                        let arg = self.builder.ins().band(callee_gate, arg_ok);
                        let this_ok = self.is_string(this);
                        self.builder.ins().band(arg, this_ok)
                    }
                    // `split`'s `this` and separator are both String primitives
                    // (the helper declines everything else, so a non-string
                    // shape never reaches it — the number `arg_ok` above does
                    // not apply).
                    Intrinsic::StringSplit => {
                        let sep_ok = self.is_string(arg1);
                        let gate = self.builder.ins().band(callee_gate, sep_ok);
                        let this_ok = self.is_string(this);
                        self.builder.ins().band(gate, this_ok)
                    }
                    // The `Math` unaries ignore `this` and need a Number argument.
                    _ => self.builder.ins().band(callee_gate, arg_ok),
                };
                let fast = self.builder.create_block();
                let slow = self.builder.create_block();
                let merge = self.builder.create_block();
                self.builder.ins().brif(gate, fast, &[], slow, &[]);
                // The fast path: compute the operation (a pure `Math` instruction
                // or a helper) and replace the whole call region.
                self.builder.switch_to_block(fast);
                match kind {
                    Intrinsic::ArrayIndexOf => {
                        // The helper reads the optional `fromIndex`; the machine
                        // code passes `undefined` when the call has one argument,
                        // so the helper's default matches the spec.
                        let from = if *argc >= 2 {
                            self.builder.ins().load(
                                types::I64,
                                MemFlagsData::new(),
                                args_ptr,
                                Offset32::new(8),
                            )
                        } else {
                            self.builder
                                .ins()
                                .iconst(types::I64, Value::Undefined.bits() as i64)
                        };
                        // `indexOf` is shared between Array and String: branch on
                        // which identity the gate matched and call the matching
                        // helper. Both return `undefined` (never a valid index) to
                        // fall back.
                        let str_ok = string_index_of_ok
                            .expect("the ArrayIndexOf gate set the String.indexOf identity");
                        let str_blk = self.builder.create_block();
                        let arr_blk = self.builder.create_block();
                        self.builder.ins().brif(str_ok, str_blk, &[], arr_blk, &[]);
                        self.builder.seal_block(str_blk);
                        self.builder.seal_block(arr_blk);
                        self.builder.switch_to_block(str_blk);
                        let str_result = self.emit_raw_call(
                            self.sig_binary,
                            Helper::StringIndexOf,
                            &[this, arg1, from],
                        )?;
                        self.emit_intrinsic_hit(
                            str_result,
                            Value::Undefined.bits() as i64,
                            slow,
                            merge,
                            this_ptr,
                        );
                        self.builder.switch_to_block(arr_blk);
                        let arr_result = self.emit_raw_call(
                            self.sig_binary,
                            Helper::ArrayIndexOf,
                            &[this, arg1, from],
                        )?;
                        self.emit_intrinsic_hit(
                            arr_result,
                            Value::Undefined.bits() as i64,
                            slow,
                            merge,
                            this_ptr,
                        );
                    }
                    Intrinsic::MapGet => {
                        let result =
                            self.emit_raw_call(self.sig_get_name, Helper::MapGet, &[this, arg1])?;
                        // The hole (never a valid map value) is the fall-back
                        // sentinel for a non-Map receiver.
                        self.emit_intrinsic_hit(
                            result,
                            Value::hole().bits() as i64,
                            slow,
                            merge,
                            this_ptr,
                        );
                    }
                    Intrinsic::MapSet => {
                        let value = if *argc >= 2 {
                            self.builder.ins().load(
                                types::I64,
                                MemFlagsData::new(),
                                args_ptr,
                                Offset32::new(8),
                            )
                        } else {
                            self.builder
                                .ins()
                                .iconst(types::I64, Value::Undefined.bits() as i64)
                        };
                        let result = self.emit_raw_call(
                            self.sig_binary,
                            Helper::MapSet,
                            &[this, arg1, value],
                        )?;
                        self.emit_intrinsic_hit(
                            result,
                            Value::hole().bits() as i64,
                            slow,
                            merge,
                            this_ptr,
                        );
                    }
                    Intrinsic::SetAdd => {
                        // `(this, value)` is `sig_get_name` (ctx + 2 args). The
                        // hole result routes a non-Set receiver to the general
                        // call, which throws the spec's TypeError.
                        let result =
                            self.emit_raw_call(self.sig_get_name, Helper::SetAdd, &[this, arg1])?;
                        self.emit_intrinsic_hit(
                            result,
                            Value::hole().bits() as i64,
                            slow,
                            merge,
                            this_ptr,
                        );
                    }
                    Intrinsic::SetHas => {
                        // `has` is shared between Set and Map: branch on which
                        // identity the gate matched and call the matching
                        // helper. Each declines a receiver of the other kind, so
                        // the aliasing case (a `Set.has` callee on a Map)
                        // falls back and throws.
                        let map_ok =
                            set_has_map_ok.expect("the SetHas gate set the Map.has identity");
                        let set_blk = self.builder.create_block();
                        let map_blk = self.builder.create_block();
                        self.builder.ins().brif(map_ok, map_blk, &[], set_blk, &[]);
                        self.builder.seal_block(map_blk);
                        self.builder.seal_block(set_blk);
                        self.builder.switch_to_block(set_blk);
                        let set_result =
                            self.emit_raw_call(self.sig_get_name, Helper::SetHas, &[this, arg1])?;
                        self.emit_intrinsic_hit(
                            set_result,
                            Value::hole().bits() as i64,
                            slow,
                            merge,
                            this_ptr,
                        );
                        self.builder.switch_to_block(map_blk);
                        let map_result =
                            self.emit_raw_call(self.sig_get_name, Helper::MapHas, &[this, arg1])?;
                        self.emit_intrinsic_hit(
                            map_result,
                            Value::hole().bits() as i64,
                            slow,
                            merge,
                            this_ptr,
                        );
                    }
                    Intrinsic::ArrayAt => {
                        // A Number index and a dense Array receiver take the
                        // inline read; every other shape goes to the general
                        // call (the runtime fast path declines it too).
                        let obj_blk = self.builder.create_block();
                        let kind_blk = self.builder.create_block();
                        let dense_blk = self.builder.create_block();
                        let index_ok = self.is_number(arg1);
                        self.builder.ins().brif(index_ok, obj_blk, &[], slow, &[]);
                        self.builder.seal_block(obj_blk);
                        self.builder.switch_to_block(obj_blk);
                        let object_pattern = (crux::TAG_PREFIX >> 44) | crux::TAG_OBJECT;
                        let tag_bits = self.builder.ins().ushr_imm_u(this, 44);
                        let obj_ok = self.builder.ins().icmp_imm_u(
                            IntCC::Equal,
                            tag_bits,
                            object_pattern as i64,
                        );
                        self.builder.ins().brif(obj_ok, kind_blk, &[], slow, &[]);
                        self.builder.seal_block(kind_blk);
                        self.builder.switch_to_block(kind_blk);
                        let obj_ptr = self
                            .builder
                            .ins()
                            .band_imm_u(this, crux::PAYLOAD_MASK as i64);
                        let obj_ptr = self.builder.ins().ishl_imm_u(obj_ptr, 4);
                        let obj_ptr = self
                            .builder
                            .ins()
                            .iadd_imm_s(obj_ptr, crux::heap::GCBOX_DATA_OFFSET as i64);
                        let dense_base = self.builder.ins().load(
                            types::I64,
                            MemFlagsData::new(),
                            obj_ptr,
                            Offset32::new(std::mem::offset_of!(crux::JsObject, array_dense) as i32),
                        );
                        let is_dense =
                            self.builder
                                .ins()
                                .icmp_imm_u(IntCC::NotEqual, dense_base, 0);
                        self.builder.ins().brif(is_dense, dense_blk, &[], slow, &[]);
                        self.builder.seal_block(dense_blk);
                        self.emit_array_at_inline(
                            dense_base, arg1, dense_blk, slow, merge, this_ptr,
                        )?;
                    }
                    Intrinsic::ArrayIncludes => {
                        let from = if *argc >= 2 {
                            self.builder.ins().load(
                                types::I64,
                                MemFlagsData::new(),
                                args_ptr,
                                Offset32::new(8),
                            )
                        } else {
                            self.builder
                                .ins()
                                .iconst(types::I64, Value::Undefined.bits() as i64)
                        };
                        let result = self.emit_raw_call(
                            self.sig_binary,
                            Helper::ArrayIncludes,
                            &[this, arg1, from],
                        )?;
                        self.emit_intrinsic_hit(
                            result,
                            Value::hole().bits() as i64,
                            slow,
                            merge,
                            this_ptr,
                        );
                    }
                    Intrinsic::ArrayPush => {
                        self.emit_array_push_inline(this, arg1, slow, merge, this_ptr)?;
                    }
                    Intrinsic::ArrayPop => {
                        self.emit_array_pop_inline(this, slow, merge, this_ptr)?;
                    }
                    Intrinsic::ArrayReverse => {
                        let result =
                            self.emit_raw_call(self.sig_bool, Helper::ArrayReverse, &[this])?;
                        self.emit_intrinsic_hit(
                            result,
                            Value::hole().bits() as i64,
                            slow,
                            merge,
                            this_ptr,
                        );
                    }
                    Intrinsic::StringCharCodeAt => {
                        if crate::char_code_at_inline_enabled() {
                            // A leaf String receiver (Flat/Small) reads its
                            // code unit inline; any other shape (a rope, a
                            // sliced view) goes to the narrow helper. Both
                            // deliver the same NaN-boxed Number.
                            let helper = self.builder.create_block();
                            let hit = crate::char_code_at::emit_char_code_at_inline(
                                &mut self.builder,
                                this,
                                arg1,
                                helper,
                            );
                            self.builder.switch_to_block(hit);
                            let value = self.builder.block_params(hit)[0];
                            self.emit_intrinsic_value(value, merge, this_ptr);
                            self.builder.seal_block(helper);
                            self.builder.switch_to_block(helper);
                            let value = self.emit_raw_call(
                                self.sig_get_name,
                                Helper::CharCodeAt,
                                &[this, arg1],
                            )?;
                            self.emit_intrinsic_value(value, merge, this_ptr);
                        } else {
                            let value = self.emit_raw_call(
                                self.sig_get_name,
                                Helper::CharCodeAt,
                                &[this, arg1],
                            )?;
                            self.emit_intrinsic_value(value, merge, this_ptr);
                        }
                    }
                    Intrinsic::StringSplit => {
                        let result = self.emit_raw_call(
                            self.sig_get_name,
                            Helper::StringSplit,
                            &[this, arg1],
                        )?;
                        self.emit_intrinsic_hit(
                            result,
                            Value::hole().bits() as i64,
                            slow,
                            merge,
                            this_ptr,
                        );
                    }
                    Intrinsic::StringSlice => {
                        // `(this, start, end)` is `sig_binary` (ctx + 3 args).
                        // The helper declines a non-String receiver or a
                        // non-Number bound, so `undefined` (never a slice result)
                        // routes it to the general call (an Array `.slice`).
                        let end = if *argc >= 2 {
                            self.builder.ins().load(
                                types::I64,
                                MemFlagsData::new(),
                                args_ptr,
                                Offset32::new(8),
                            )
                        } else {
                            self.builder
                                .ins()
                                .iconst(types::I64, Value::Undefined.bits() as i64)
                        };
                        let result = self.emit_raw_call(
                            self.sig_binary,
                            Helper::StringSlice,
                            &[this, arg1, end],
                        )?;
                        self.emit_intrinsic_hit(
                            result,
                            Value::Undefined.bits() as i64,
                            slow,
                            merge,
                            this_ptr,
                        );
                    }
                    _ => {
                        let num = self.value_as_f64(arg1);
                        let result = match kind {
                            Intrinsic::MathAbs => self.builder.ins().fabs(num),
                            Intrinsic::MathCeil => self.builder.ins().ceil(num),
                            Intrinsic::MathFloor => self.builder.ins().floor(num),
                            Intrinsic::MathTrunc => self.builder.ins().trunc(num),
                            _ => self.builder.ins().sqrt(num),
                        };
                        let bits =
                            self.builder
                                .ins()
                                .bitcast(types::I64, MemFlagsData::new(), result);
                        let value = self.canon(bits);
                        let offset = self.stack_offset(this_ptr);
                        self.set_sp_offset(offset);
                        self.push(value);
                        self.builder.ins().jump(merge, &[]);
                    }
                }
                // The fallback: the general call machinery (a shadowed method,
                // a non-`Math`/non-String receiver, or a non-Number argument).
                self.builder.switch_to_block(slow);
                self.emit_call(
                    index, callee, this, args_ptr, argc_imm, this_ptr, false, false,
                )?;
                self.builder.ins().jump(merge, &[]);
                self.builder.seal_block(fast);
                self.builder.seal_block(slow);
                self.builder.seal_block(merge);
                self.builder.switch_to_block(merge);
                self.fall_through(index);
            }
            Step::CallApply {
                argc,
                kind,
                span: _,
            } => {
                // M10: `[..., f, apply/call, thisArg, a1..aN]` — the `CallFast`
                // layout with `argc` = N+1. When the member read resolved the
                // realm's intrinsic `apply`/`call` (compared against the ctx's
                // per-run snapshot) and the receiver `f` is a Function, the
                // machine code rebuilds the direct-call layout and routes into
                // the `emit_call` leaf machinery — skipping the `call_apply`
                // slow-path round trip, the vm.stack rebuild, and the
                // helper's re-checks. Everything else falls back to the
                // `call_apply` helper (the interpreter's `do_call_apply` — a
                // shadowed `apply`/`call` or a non-function receiver keeps
                // its exact behavior).
                let argc_usize = *argc as usize;
                let sp = self.builder.use_var(self.sp_var);
                let args_ptr = self
                    .builder
                    .ins()
                    .iadd_imm_s(sp, -((argc_usize as i64) * 8));
                let resolved_ptr = self
                    .builder
                    .ins()
                    .iadd_imm_s(sp, -(((argc_usize + 1) as i64) * 8));
                let callee_ptr = self
                    .builder
                    .ins()
                    .iadd_imm_s(sp, -(((argc_usize + 2) as i64) * 8));
                let resolved = self.builder.ins().load(
                    types::I64,
                    MemFlagsData::new(),
                    resolved_ptr,
                    Offset32::new(0),
                );
                let callee = self.builder.ins().load(
                    types::I64,
                    MemFlagsData::new(),
                    callee_ptr,
                    Offset32::new(0),
                );
                let pre_call_sp = callee_ptr;
                // The absolute pointer stays for `emit_call` (which converts
                // it); this offset serves the direct `call_apply` reset below.
                let pre_call_offset = self.stack_offset(pre_call_sp);
                if *kind == ApplyKind::OwnArguments {
                    // No machine fast path for the forwarded-own-arguments
                    // form (it has no argArray slot): go straight to the
                    // `call_apply` helper with kind code 2.
                    let argc_imm = self.builder.ins().iconst(types::I64, i64::from(*argc));
                    let kind_imm = self.builder.ins().iconst(types::I64, 2);
                    let result = self.call_slow(
                        self.sig_call_apply,
                        Helper::CallApply,
                        &[resolved, callee, argc_imm, args_ptr, kind_imm],
                    )?;
                    self.set_sp_offset(pre_call_offset);
                    self.push(result);
                    self.fall_through(index);
                    return Ok(());
                }
                let ctx = self.vm();
                let intrinsic_offset = match kind {
                    ApplyKind::Apply => {
                        std::mem::offset_of!(JitCallContext, apply_builtin_bits)
                    }
                    ApplyKind::Call => std::mem::offset_of!(JitCallContext, call_builtin_bits),
                    ApplyKind::OwnArguments => {
                        std::mem::offset_of!(JitCallContext, apply_builtin_bits)
                    }
                };
                let intrinsic = self.builder.ins().load(
                    types::I64,
                    MemFlagsData::new(),
                    ctx,
                    Offset32::new(intrinsic_offset as i32),
                );
                let is_intrinsic = self.builder.ins().icmp(IntCC::Equal, resolved, intrinsic);
                let is_fn = self.is_function(callee);
                let gate = self.builder.ins().band(is_intrinsic, is_fn);
                let fast = self.builder.create_block();
                let slow = self.builder.create_block();
                self.builder.ins().brif(gate, fast, &[], slow, &[]);
                // The fast path: `this` for the direct call is the
                // `thisArg` (args[0]; `undefined` when the site has no
                // arguments — `do_call_apply` reads the default).
                self.builder.switch_to_block(fast);
                let this = if argc_usize == 0 {
                    self.builder.ins().iconst(types::I64, self.undef_bits)
                } else {
                    self.builder.ins().load(
                        types::I64,
                        MemFlagsData::new(),
                        args_ptr,
                        Offset32::new(0),
                    )
                };
                match kind {
                    ApplyKind::Call => {
                        // `f.call(thisArg, a1..aN)`: `this` is args[0], the
                        // direct call's arguments are a1..aN, already
                        // contiguous above it — no copy, just the region
                        // shift.
                        if argc_usize == 0 {
                            let zero = self.builder.ins().iconst(types::I64, 0);
                            self.emit_call(
                                index,
                                callee,
                                this,
                                sp,
                                zero,
                                pre_call_sp,
                                false,
                                true,
                            )?;
                        } else {
                            let args_ptr_new = self.builder.ins().iadd_imm_s(args_ptr, 8);
                            let argc_new = self
                                .builder
                                .ins()
                                .iconst(types::I64, (argc_usize - 1) as i64);
                            self.emit_call(
                                index,
                                callee,
                                this,
                                args_ptr_new,
                                argc_new,
                                pre_call_sp,
                                false,
                                true,
                            )?;
                        }
                    }
                    ApplyKind::OwnArguments => {
                        unreachable!("OwnArguments lowered through the slow helper above")
                    }
                    ApplyKind::Apply => {
                        // `f.apply(thisArg, argArray)`: the direct arguments
                        // come from argArray (args[1]; `undefined` when the
                        // site has fewer than two). A nullish argArray is an
                        // empty argument list; a dense Array's elements are
                        // copied to the buffer top by the fill helper (the
                        // one heap read the machine code cannot do inline);
                        // any other shape falls back to the slow path (no
                        // writes on the reject).
                        let arg_array = if argc_usize >= 2 {
                            let ptr = self.builder.ins().iadd_imm_s(args_ptr, 8);
                            self.builder.ins().load(
                                types::I64,
                                MemFlagsData::new(),
                                ptr,
                                Offset32::new(0),
                            )
                        } else {
                            self.builder.ins().iconst(types::I64, self.undef_bits)
                        };
                        let nullish = self.emit_nullish(arg_array);
                        let zero = self.builder.create_block();
                        let fill = self.builder.create_block();
                        self.builder.ins().brif(nullish, zero, &[], fill, &[]);
                        self.builder.switch_to_block(zero);
                        let zero_argc = self.builder.ins().iconst(types::I64, 0);
                        self.emit_call(
                            index,
                            callee,
                            this,
                            sp,
                            zero_argc,
                            pre_call_sp,
                            false,
                            true,
                        )?;
                        self.builder.switch_to_block(fill);
                        let count = self.call_slow(
                            self.sig_apply_args,
                            Helper::ApplyArgsFill,
                            &[arg_array, sp],
                        )?;
                        let not_fast =
                            self.builder
                                .ins()
                                .icmp_imm_u(IntCC::Equal, count, u64::MAX as i64);
                        let filled = self.builder.create_block();
                        self.builder.ins().brif(not_fast, slow, &[], filled, &[]);
                        self.builder.seal_block(fill);
                        self.builder.switch_to_block(filled);
                        self.emit_call(index, callee, this, sp, count, pre_call_sp, false, true)?;
                    }
                }
                // The slow path: the `call_apply` helper with the original
                // region (the fast path never wrote it — the fill rejects
                // before any write).
                self.builder.switch_to_block(slow);
                let argc_imm = self.builder.ins().iconst(types::I64, i64::from(*argc));
                let kind_imm = self.builder.ins().iconst(
                    types::I64,
                    match kind {
                        ApplyKind::Apply => 0,
                        ApplyKind::Call => 1,
                        ApplyKind::OwnArguments => 2,
                    },
                );
                let result = self.call_slow(
                    self.sig_call_apply,
                    Helper::CallApply,
                    &[resolved, callee, argc_imm, args_ptr, kind_imm],
                )?;
                self.set_sp_offset(pre_call_offset);
                self.push(result);
                self.fall_through(index);
                self.builder.seal_block(slow);
            }
            Step::CallFastSlot {
                slot,
                argc,
                span: _,
            } => {
                // `[..., a1..aN]` — the fused slot call (`do_call_fast_slot`
                // reads the callee from the frame and passes `undefined` as
                // `this`; the fuse guards rule out an argument that writes
                // the slot). A leaf callee at the slot runs in-frame.
                let sp = self.builder.use_var(self.sp_var);
                let args_ptr = self.builder.ins().iadd_imm_s(sp, -((*argc as i64) * 8));
                let callee = self.load_slot(*slot);
                let this = self.builder.ins().iconst(types::I64, self.undef_bits);
                let argc_imm = self.builder.ins().iconst(types::I64, i64::from(*argc));
                self.emit_call(
                    index, callee, this, args_ptr, argc_imm, args_ptr, false, true,
                )?;
            }
            Step::CallFastGlobal {
                name,
                argc,
                direct_eval,
                span: _,
            } => {
                // Cut 65: `[..., a1..aN]` — the fused global call
                // (`do_call_fast_global` reads the callee from the global
                // fast cell and passes `undefined` as `this`; the fuse
                // guarantees the never-assigned global is stable). The
                // machine-code cell read (`emit_global_read`) feeds the
                // same leaf-probe machinery as the stack/slot forms.
                let sp = self.builder.use_var(self.sp_var);
                let args_ptr = self.builder.ins().iadd_imm_s(sp, -((*argc as i64) * 8));
                let callee = self.emit_global_read(*name)?;
                let this = self.builder.ins().iconst(types::I64, self.undef_bits);
                let argc_imm = self.builder.ins().iconst(types::I64, i64::from(*argc));
                self.emit_call(
                    index,
                    callee,
                    this,
                    args_ptr,
                    argc_imm,
                    args_ptr,
                    *direct_eval,
                    true,
                )?;
            }
            Step::CallFastIdent {
                name,
                argc,
                span: _,
            } => {
                // The fused environment-path call: `[..., a1..aN]`, the callee
                // from the same inline read `LoadIdent` compiles to, and
                // `undefined` as the receiver.
                let sp = self.builder.use_var(self.sp_var);
                let args_ptr = self.builder.ins().iadd_imm_s(sp, -((*argc as i64) * 8));
                let callee = self.emit_ident_read(*name)?;
                let this = self.builder.ins().iconst(types::I64, self.undef_bits);
                let argc_imm = self.builder.ins().iconst(types::I64, i64::from(*argc));
                self.emit_call(
                    index, callee, this, args_ptr, argc_imm, args_ptr, false, true,
                )?;
            }
            Step::CallFastSlotStore {
                arg_slots,
                store_slot,
                ..
            }
            | Step::CallFastGlobalStore {
                arg_slots,
                store_slot,
                ..
            } => {
                // Cut 65: the fused `x = f(args)` — materialize the arg
                // slots onto the working stack (TDZ-checked in order, the
                // `LoadLocal` semantics), run the slot/global-callee call
                // over the region, and store the result to the target (the
                // `FusedStoreLocal` TDZ check). The global form reads the
                // callee from the fast cell; the slot form from the frame.
                for &slot in arg_slots {
                    let bits = self.load_slot(slot);
                    if self.slot_is_lexical(slot) {
                        self.emit_tdz_check(bits)?;
                    }
                    self.push(bits);
                }
                let sp = self.builder.use_var(self.sp_var);
                let args_ptr = self
                    .builder
                    .ins()
                    .iadd_imm_s(sp, -((arg_slots.len() as i64) * 8));
                let callee = match step {
                    Step::CallFastSlotStore { callee_slot, .. } => self.load_slot(*callee_slot),
                    Step::CallFastGlobalStore { name, .. } => self.emit_global_read(*name)?,
                    _ => unreachable!("the or-pattern matched a fused store"),
                };
                let this = self.builder.ins().iconst(types::I64, self.undef_bits);
                let argc_imm = self
                    .builder
                    .ins()
                    .iconst(types::I64, arg_slots.len() as i64);
                self.emit_call(
                    index, callee, this, args_ptr, argc_imm, args_ptr, false, false,
                )?;
                let result = self.pop();
                if self.slot_is_lexical(*store_slot) {
                    let current = self.load_slot(*store_slot);
                    self.emit_tdz_check(current)?;
                }
                self.store_slot(*store_slot, result);
                self.fall_through(index);
            }
            // Cut 49: the vector call form (≥3 args or a spread). The
            // arguments build in `Vm::args` through the helpers (the same
            // channel the interpreter's vector `Call`/`TailCall` handlers
            // read), so the work stack holds only `[this, callee]` at the
            // call step. `ArgsPush`/`ArgsSpread` consume their value.
            Step::ArgsBase => {
                self.call_slow(self.sig_tdz, Helper::ArgsBase, &[])?;
                self.fall_through(index);
            }
            Step::ArgsPush => {
                let value = self.pop();
                self.call_slow(self.sig_bool, Helper::ArgsPush, &[value])?;
                self.fall_through(index);
            }
            Step::ArgsSpread => {
                let iterable = self.pop();
                self.call_slow(self.sig_bool, Helper::ArgsSpread, &[iterable])?;
                self.fall_through(index);
            }
            Step::Call {
                direct_eval,
                span: _,
            } => {
                // The vector `Call`: `[this, callee]` on the work stack, the
                // arguments in `Vm::args`. The helper bridges both onto
                // `vm.stack` and runs the interpreter's vector `do_call`.
                let callee = self.pop();
                let this = self.pop();
                let direct_eval_imm = self
                    .builder
                    .ins()
                    .iconst(types::I64, i64::from(*direct_eval));
                let result = self.call_slow(
                    self.sig_set_name,
                    Helper::CallVector,
                    &[this, callee, direct_eval_imm],
                )?;
                self.push(result);
                self.fall_through(index);
            }
            Step::ConstructFast { argc, span: _ } => {
                // The plain-argument construct: `[..., callee, a1..aN]` in the
                // compiled working region below `sp`. The `construct_args`
                // helper runs the shared construct core with the arguments in
                // place (no `ArgsBase`/`ArgsPush` vector, no VM argument
                // boundary), and its result replaces the whole region.
                let sp = self.builder.use_var(self.sp_var);
                let args_ptr = self.builder.ins().iadd_imm_s(sp, -((*argc as i64) * 8));
                let callee_ptr = self.builder.ins().iadd_imm_s(sp, -((*argc as i64 + 1) * 8));
                let callee = self.builder.ins().load(
                    types::I64,
                    MemFlagsData::new(),
                    callee_ptr,
                    Offset32::new(0),
                );
                let argc_imm = self.builder.ins().iconst(types::I64, i64::from(*argc));
                let pre_call_offset = self.stack_offset(callee_ptr);
                let result = self.call_slow(
                    self.sig_construct_args,
                    Helper::ConstructArgs,
                    &[callee, args_ptr, argc_imm, callee_ptr],
                )?;
                self.set_sp_offset(pre_call_offset);
                self.push(result);
                self.fall_through(index);
            }
            Step::Construct { .. } => {
                // The vector-form construct: `[callee]` on the work stack,
                // the arguments in `Vm::args` (built by `ArgsBase`/
                // `ArgsPush`/`ArgsSpread` through the helpers). The helper
                // pops the argument boundary and runs the interpreter's
                // construct machinery (the construct-inline leaf fast path
                // or the general path), returning the constructed value.
                // The current working `sp` rides along so an
                // environment-free leaf body can run on THIS ctx with a
                // frame carved from the buffer above `sp` (no per-construct
                // ctx rebuild).
                let callee = self.pop();
                let sp = self.builder.use_var(self.sp_var);
                let result = self.call_slow(self.sig_get_name, Helper::Construct, &[callee, sp])?;
                self.push(result);
                self.fall_through(index);
            }
            Step::TaggedTemplate(_) => {
                // Cut 78: mirror `Construct` — the machine pushed `[this,
                // tag]` (a plain tag's `this` is undefined, a member tag's is
                // its base), the substitutions sit in `Vm::args` above an
                // `ArgsBase` boundary, and the helper reads the
                // `TemplateLiteral` payload from the step. It pops the
                // boundary, splits the substitutions, and runs the tag via
                // the general call machinery.
                let tag = self.pop();
                let this = self.pop();
                let step_imm = self.builder.ins().iconst(types::I64, index as i64);
                let result =
                    self.call_slow(self.sig_rel, Helper::TaggedTemplate, &[tag, this, step_imm])?;
                self.push(result);
                self.fall_through(index);
            }
            // Proper tail calls (Cut 45): the machine code hands the
            // callee/args to the `tail_call` helper and returns its result —
            // an ordinary certified callee replaces the current frame on the
            // Vm (the runtime loops on the new body), anything else is a
            // normal call whose result completes this body's return. The
            // JIT body always terminates here, so no `fall_through`.
            Step::TailCall { direct_eval } => {
                // Cut 49: the vector form — `[this, callee]` on the work
                // stack, the arguments in `Vm::args`. The helper mirrors
                // `tail_call` reading them from the vector.
                let callee = self.pop();
                let this = self.pop();
                let direct_eval_imm = self
                    .builder
                    .ins()
                    .iconst(types::I64, i64::from(*direct_eval));
                let result = self.call_slow(
                    self.sig_set_name,
                    Helper::TailCallVector,
                    &[this, callee, direct_eval_imm],
                )?;
                self.builder.ins().return_(&[result]);
            }
            Step::TailCallFast { argc, direct_eval } => {
                // `[..., this, callee, a1..aN]`.
                let sp = self.builder.use_var(self.sp_var);
                let args_ptr = self.builder.ins().iadd_imm_s(sp, -((*argc as i64) * 8));
                let callee_ptr = self.builder.ins().iadd_imm_s(sp, -((*argc as i64 + 1) * 8));
                let this_ptr = self.builder.ins().iadd_imm_s(sp, -((*argc as i64 + 2) * 8));
                let callee = self.builder.ins().load(
                    types::I64,
                    MemFlagsData::new(),
                    callee_ptr,
                    Offset32::new(0),
                );
                let this = self.builder.ins().load(
                    types::I64,
                    MemFlagsData::new(),
                    this_ptr,
                    Offset32::new(0),
                );
                self.emit_tail_call(callee, this, *argc as usize, args_ptr, *direct_eval)?;
            }
            Step::TailCallFastSlot { slot, argc } => {
                // `[..., a1..aN]`; the callee comes from the frame slot with
                // an `undefined` receiver.
                let sp = self.builder.use_var(self.sp_var);
                let args_ptr = self.builder.ins().iadd_imm_s(sp, -((*argc as i64) * 8));
                let callee = self.load_slot(*slot);
                let this = self.builder.ins().iconst(types::I64, self.undef_bits);
                self.emit_tail_call(callee, this, *argc as usize, args_ptr, false)?;
            }
            Step::TailCallFastGlobal { name, argc } => {
                // `[..., a1..aN]`; the callee comes from the global fast cell
                // (the `LoadGlobal` inline read) with an `undefined` receiver.
                let sp = self.builder.use_var(self.sp_var);
                let args_ptr = self.builder.ins().iadd_imm_s(sp, -((*argc as i64) * 8));
                let callee = self.emit_global_read(*name)?;
                let this = self.builder.ins().iconst(types::I64, self.undef_bits);
                self.emit_tail_call(callee, this, *argc as usize, args_ptr, false)?;
            }
            Step::TailCallSelf { argc } => {
                // Cut 46: the callee is the named-function-expression
                // self-binding — statically the running body itself. The
                // arguments sit alone at `[sp - argc*8, sp)` (the compiler
                // skipped the this/callee pushes). Rebind the frame in place
                // exactly like the runtime's fresh-run setup (params from the
                // arguments, missing params and the var/lexical/`this` slots
                // back to their entry state), reset the working stack to the
                // entry base, and jump back to the body's entry — the whole
                // self-recursive tail chain runs in ONE machine-code
                // invocation, no runtime round-trip. The Vm state the machine
                // code and its helpers leave between steps is exactly the
                // entry state for a certified capture-free body (every helper
                // restores the shared stacks; the body has no env/iterator
                // machinery), so the re-entry needs only the frame rebind and
                // the working-stack reset.
                let scope = self
                    .scope
                    .ok_or(Unsupported::Step("TailCallSelf without a certified scope"))?;
                let argc = *argc as usize;
                let sp = self.builder.use_var(self.sp_var);
                self.emit_self_rebind(scope, argc, sp);
            }
            Step::TailCallSelfCheck { argc } => {
                // Cut 47: a tail call to the enclosing function's own name in
                // a body that is NOT a named expression (a declaration — the
                // name resolves through the global/outer env and could have
                // been reassigned). The callee/this/args sit on the stack as
                // for `TailCallFast`; the machine code compares the resolved
                // callee against the running closure (`ctx.current_function`,
                // set at entry from the Vm's `current_function` and exact —
                // the bits match iff the callee IS the running body). On a
                // match the frame is rebound and the body re-enters its start
                // (the whole self-recursive chain in one invocation);
                // otherwise the general `tail_call` helper runs.
                let scope = self.scope.ok_or(Unsupported::Step(
                    "TailCallSelfCheck without a certified scope",
                ))?;
                let argc = *argc as usize;
                let sp = self.builder.use_var(self.sp_var);
                let args_ptr = self.builder.ins().iadd_imm_s(sp, -((argc as i64) * 8));
                let callee_ptr = self
                    .builder
                    .ins()
                    .iadd_imm_s(sp, -(((argc + 1) as i64) * 8));
                let this_ptr = self
                    .builder
                    .ins()
                    .iadd_imm_s(sp, -(((argc + 2) as i64) * 8));
                let callee = self.builder.ins().load(
                    types::I64,
                    MemFlagsData::new(),
                    callee_ptr,
                    Offset32::new(0),
                );
                let this = self.builder.ins().load(
                    types::I64,
                    MemFlagsData::new(),
                    this_ptr,
                    Offset32::new(0),
                );
                let ctx = self.vm();
                let current = self.builder.ins().load(
                    types::I64,
                    MemFlagsData::new(),
                    ctx,
                    Offset32::new(std::mem::offset_of!(JitCallContext, current_function) as i32),
                );
                let is_self = self.builder.ins().icmp(IntCC::Equal, callee, current);
                let self_block = self.builder.create_block();
                let helper_block = self.builder.create_block();
                self.builder
                    .ins()
                    .brif(is_self, self_block, &[], helper_block, &[]);
                // The self path: rebind the frame with the new arguments and
                // re-enter the body's start.
                self.builder.switch_to_block(self_block);
                self.emit_self_rebind(scope, argc, sp);
                self.builder.seal_block(self_block);
                // The general path: the `tail_call` helper with the resolved
                // callee (a reassigned name, or a cross-body call).
                self.builder.switch_to_block(helper_block);
                self.emit_tail_call(callee, this, argc, args_ptr, false)?;
                self.builder.seal_block(helper_block);
            }
            Step::TailCallSelfVector => {
                // Cut 51: the vector-form self-tail-call — the arguments sit
                // in the Vm's vector (the vector-build steps consumed their
                // operands), no receiver/callee on the work stack. The
                // helper pops the boundary, rebinds the frame in place from
                // the argument vector, and returns 1; the machine code then
                // jumps back to the body's re-entry block — the same
                // single-invocation self-chain as the fast-form jump. On a
                // helper error (0) the block terminates instead: the pending
                // error surfaces when the JIT run returns, and the re-entry
                // must NOT run again.
                let ok = self.call_slow(self.sig_tdz, Helper::TailCallSelfVector, &[])?;
                let entry = self.reentry_block.ok_or(Unsupported::Step(
                    "TailCallSelfVector without a re-entry block",
                ))?;
                let ok_block = self.builder.create_block();
                let err_block = self.builder.create_block();
                let is_ok = self.builder.ins().icmp_imm_u(IntCC::NotEqual, ok, 0);
                self.builder
                    .ins()
                    .brif(is_ok, ok_block, &[], err_block, &[]);
                self.builder.switch_to_block(ok_block);
                self.builder.ins().jump(entry, &[]);
                self.builder.seal_block(ok_block);
                self.builder.switch_to_block(err_block);
                self.builder.ins().return_(&[ok]);
                self.builder.seal_block(err_block);
            }
            Step::TailCallSelfCheckVector => {
                // Cut 51: the vector-form checked self-tail-call — `[this,
                // callee]` on the work stack, the arguments in the Vm's
                // vector. The machine code compares the resolved callee
                // against the running closure (`ctx.current_function`); on a
                // match the frame is rebound from the vector and the body
                // re-enters its start (the whole chain in one invocation);
                // otherwise the general vector `tail_call` helper runs.
                let sp = self.builder.use_var(self.sp_var);
                let callee_ptr = self.builder.ins().iadd_imm_s(sp, -8);
                let this_ptr = self.builder.ins().iadd_imm_s(sp, -16);
                let callee = self.builder.ins().load(
                    types::I64,
                    MemFlagsData::new(),
                    callee_ptr,
                    Offset32::new(0),
                );
                let this = self.builder.ins().load(
                    types::I64,
                    MemFlagsData::new(),
                    this_ptr,
                    Offset32::new(0),
                );
                let ctx = self.vm();
                let current = self.builder.ins().load(
                    types::I64,
                    MemFlagsData::new(),
                    ctx,
                    Offset32::new(std::mem::offset_of!(JitCallContext, current_function) as i32),
                );
                let is_self = self.builder.ins().icmp(IntCC::Equal, callee, current);
                let self_block = self.builder.create_block();
                let helper_block = self.builder.create_block();
                self.builder
                    .ins()
                    .brif(is_self, self_block, &[], helper_block, &[]);
                // The self path: rebind the frame from the argument vector
                // and re-enter the body's start.
                self.builder.switch_to_block(self_block);
                let ok = self.call_slow(self.sig_tdz, Helper::TailCallSelfVector, &[])?;
                let entry = self.reentry_block.ok_or(Unsupported::Step(
                    "TailCallSelfCheckVector without a re-entry block",
                ))?;
                let ok_block = self.builder.create_block();
                let err_block = self.builder.create_block();
                let is_ok = self.builder.ins().icmp_imm_u(IntCC::NotEqual, ok, 0);
                self.builder
                    .ins()
                    .brif(is_ok, ok_block, &[], err_block, &[]);
                self.builder.switch_to_block(ok_block);
                self.builder.ins().jump(entry, &[]);
                self.builder.seal_block(ok_block);
                self.builder.switch_to_block(err_block);
                self.builder.ins().return_(&[ok]);
                self.builder.seal_block(err_block);
                self.builder.seal_block(self_block);
                // The general path: the vector `tail_call` helper with the
                // resolved callee (a reassigned name, or a cross-body call).
                self.builder.switch_to_block(helper_block);
                let zero = self.builder.ins().iconst(types::I64, 0);
                let result = self.call_slow(
                    self.sig_set_name,
                    Helper::TailCallVector,
                    &[this, callee, zero],
                )?;
                self.builder.ins().return_(&[result]);
                self.builder.seal_block(helper_block);
            }
            Step::LoadGlobal { name } => {
                let value = self.emit_global_read(*name)?;
                self.push(value);
                self.fall_through(index);
            }
            Step::StoreGlobal { name } | Step::FusedStoreGlobal { name } => {
                let value = self.pop();
                self.emit_global_store(*name, value)?;
                // The interpreter's `FusedStoreGlobal` also sets the statement
                // completion (a statement-position `x = v` on a declared
                // global); `StoreGlobal` does not — its result is popped by a
                // following `SetCompletion`.
                if matches!(step, Step::FusedStoreGlobal { .. }) {
                    self.emit_completion_store(value, false);
                }
                self.fall_through(index);
            }
            Step::LoadIdent { name } => {
                let value = self.emit_ident_read(*name)?;
                self.push(value);
                self.fall_through(index);
            }
            Step::ResolveVarIdent { name } => {
                // The reference goes on the Vm's reference stack (the write
                // path's `put_var_reference` pops it); no JIT stack effect.
                let name_imm = self.builder.ins().iconst(types::I64, *name as i64);
                let _res = self.call_slow(self.sig_bool, Helper::ResolveVarIdent, &[name_imm])?;
                self.fall_through(index);
            }
            Step::ResolveIdentStore { name } => {
                // Resolve the store target before the RHS only when the
                // runtime chain is shadowed; the clean path skips the walk
                // entirely (the machine code branches on the ctx flag).
                let ctx = self.vm();
                let clean = self.builder.ins().load(
                    types::I8,
                    MemFlagsData::new(),
                    ctx,
                    Offset32::new(std::mem::offset_of!(JitCallContext, globals_unshadowed) as i32),
                );
                let merge = self.builder.create_block();
                let slow = self.builder.create_block();
                let clean_ok = self.builder.ins().icmp_imm_u(IntCC::NotEqual, clean, 0);
                let clean_ok_64 = self.bint(clean_ok);
                self.builder.ins().brif(clean_ok_64, merge, &[], slow, &[]);
                self.builder.switch_to_block(slow);
                let name_imm = self.builder.ins().iconst(types::I64, *name as i64);
                let _res = self.call_slow(self.sig_bool, Helper::ResolveVarIdent, &[name_imm])?;
                self.builder.ins().jump(merge, &[]);
                self.builder.seal_block(merge);
                self.builder.switch_to_block(merge);
                self.fall_through(index);
            }
            Step::PutVarReference => {
                // The assignment's value is re-pushed after the store (the
                // interpreter's handler pushes it back).
                let value = self.pop();
                let stored = self.call_slow(self.sig_bool, Helper::PutVarReference, &[value])?;
                self.push(stored);
                self.fall_through(index);
            }
            Step::StoreIdent { name } => {
                // The certified body's environment-resolved store. The cell
                // probe is inlined like `StoreGlobal`, gated on the ctx's
                // `globals_unshadowed`: a shadowed chain must use the
                // pre-resolved reference, and a cell miss may be a
                // declarative binding — both go to `store_ident`, never to
                // `set_global` (which writes a global-object property).
                let value = self.pop();
                let ctx = self.vm();
                let clean = self.builder.ins().load(
                    types::I8,
                    MemFlagsData::new(),
                    ctx,
                    Offset32::new(std::mem::offset_of!(JitCallContext, globals_unshadowed) as i32),
                );
                let global = self.builder.ins().load(
                    types::I64,
                    MemFlagsData::new(),
                    ctx,
                    Offset32::new(std::mem::offset_of!(JitCallContext, global_object) as i32),
                );
                let cells = self.builder.ins().load(
                    types::I64,
                    MemFlagsData::new(),
                    ctx,
                    Offset32::new(std::mem::offset_of!(JitCallContext, global_value_cells) as i32),
                );
                let name_imm = self.builder.ins().iconst(types::I64, *name as i64);
                let probe = self.builder.create_block();
                let fast = self.builder.create_block();
                let slow = self.builder.create_block();
                let merge = self.builder.create_block();
                let has_global = self.builder.ins().icmp_imm_u(IntCC::NotEqual, global, 0);
                let clean_ok = self.builder.ins().icmp_imm_u(IntCC::NotEqual, clean, 0);
                let has_global_64 = self.bint(has_global);
                let clean_ok_64 = self.bint(clean_ok);
                let gate = self.builder.ins().band(has_global_64, clean_ok_64);
                self.builder.ins().brif(gate, probe, &[], slow, &[]);
                self.builder.switch_to_block(probe);
                let live_id = self.builder.ins().load(
                    types::I64,
                    MemFlagsData::new(),
                    global,
                    Offset32::new(std::mem::offset_of!(crux::JsObject, id) as i32),
                );
                let live_gen = self.builder.ins().load(
                    types::I32,
                    MemFlagsData::new(),
                    global,
                    Offset32::new(std::mem::offset_of!(crux::JsObject, generation) as i32),
                );
                let cell = self.builder.ins().iadd_imm_s(
                    cells,
                    ((*name as usize & (GLOBAL_CELLS - 1)) * std::mem::size_of::<GlobalValueCell>())
                        as i64,
                );
                let cell_name = self.builder.ins().load(
                    types::I32,
                    MemFlagsData::new(),
                    cell,
                    Offset32::new(std::mem::offset_of!(GlobalValueCell, name) as i32),
                );
                let cell_id = self.builder.ins().load(
                    types::I64,
                    MemFlagsData::new(),
                    cell,
                    Offset32::new(std::mem::offset_of!(GlobalValueCell, global_id) as i32),
                );
                let cell_gen = self.builder.ins().load(
                    types::I32,
                    MemFlagsData::new(),
                    cell,
                    Offset32::new(std::mem::offset_of!(GlobalValueCell, generation) as i32),
                );
                let cell_slot = self.builder.ins().load(
                    types::I32,
                    MemFlagsData::new(),
                    cell,
                    Offset32::new(std::mem::offset_of!(GlobalValueCell, slot) as i32),
                );
                let cell_declarative = self.builder.ins().load(
                    types::I32,
                    MemFlagsData::new(),
                    cell,
                    Offset32::new(std::mem::offset_of!(GlobalValueCell, declarative) as i32),
                );
                let name_ok = self
                    .builder
                    .ins()
                    .icmp_imm_u(IntCC::Equal, cell_name, *name as i64);
                let id_ok = self.builder.ins().icmp(IntCC::Equal, cell_id, live_id);
                let gen_ok = self.builder.ins().icmp(IntCC::Equal, cell_gen, live_gen);
                let cell_slot_64 = self.builder.ins().uextend(types::I64, cell_slot);
                let slot_ok =
                    self.builder
                        .ins()
                        .icmp_imm_u(IntCC::NotEqual, cell_slot_64, u32::MAX as i64);
                let not_declarative =
                    self.builder
                        .ins()
                        .icmp_imm_u(IntCC::Equal, cell_declarative, 0);
                let name_id_ok = self.builder.ins().band(name_ok, id_ok);
                let name_id_gen_ok = self.builder.ins().band(name_id_ok, gen_ok);
                let object_ok = self.builder.ins().band(name_id_gen_ok, slot_ok);
                let ok = self.builder.ins().band(object_ok, not_declarative);
                self.builder.ins().brif(ok, fast, &[], slow, &[]);
                self.builder.switch_to_block(fast);
                self.builder.ins().store(
                    MemFlagsData::new(),
                    value,
                    cell,
                    Offset32::new(std::mem::offset_of!(GlobalValueCell, value) as i32),
                );
                let _stored = self.call_slow(
                    self.sig_set_name,
                    Helper::SetGlobalSlot,
                    &[name_imm, cell_slot_64, value],
                )?;
                self.builder.ins().jump(merge, &[]);
                self.builder.switch_to_block(slow);
                let _stored =
                    self.call_slow(self.sig_update, Helper::StoreIdent, &[name_imm, value])?;
                self.builder.ins().jump(merge, &[]);
                self.builder.seal_block(merge);
                self.builder.switch_to_block(merge);
                self.push(value);
                self.fall_through(index);
            }
            Step::UpdateIdent { name, op, prefix } => {
                let old = self.pop();
                let name_imm = self.builder.ins().iconst(types::I64, *name as i64);
                let op_imm = self.builder.ins().iconst(types::I64, *op as i64);
                let prefix_imm = self.builder.ins().iconst(types::I64, *prefix as i64);
                let res = self.call_slow(
                    self.sig_call,
                    Helper::UpdateIdent,
                    &[name_imm, op_imm, prefix_imm, old],
                )?;
                self.push(res);
                self.fall_through(index);
            }
            Step::UpdateMemberName { name, op, prefix } => {
                // `[object, old]` -> the update's result. A Number old value is
                // `ToNumeric(old) == old` and `old ± 1` is exact and
                // side-effect free, so the new value and the result are computed
                // inline and the store runs through the validated named-store
                // path. Any other old value (a BigInt, a string/object needing a
                // user-code `valueOf`) takes the helper, which applies
                // `update_value` and stores with the general [[Set]] machinery.
                let old = self.pop();
                let object = self.pop();
                let result_var = self.builder.declare_var(types::I64);
                let calc = self.builder.create_block();
                let helper = self.builder.create_block();
                let merge = self.builder.create_block();
                let is_num = self.is_number(old);
                self.builder.ins().brif(is_num, calc, &[], helper, &[]);
                self.builder.switch_to_block(calc);
                let old_f = self.value_as_f64(old);
                let one = self.builder.ins().f64const(1.0);
                let new_f = match op {
                    UpdateOp::Increment => self.builder.ins().fadd(old_f, one),
                    UpdateOp::Decrement => self.builder.ins().fsub(old_f, one),
                };
                let new_bits = self
                    .builder
                    .ins()
                    .bitcast(types::I64, MemFlagsData::new(), new_f);
                let new = self.canon(new_bits);
                let result = if *prefix { new } else { old };
                self.builder.def_var(result_var, result);
                self.emit_validated_member_store(object, new, *name)?;
                self.builder.ins().jump(merge, &[]);
                self.builder.seal_block(calc);
                self.builder.switch_to_block(helper);
                let name_imm = self.builder.ins().iconst(types::I64, *name as i64);
                let op_imm = self.builder.ins().iconst(types::I64, *op as i64);
                let prefix_imm = self.builder.ins().iconst(types::I64, *prefix as i64);
                let res = self.call_slow(
                    self.sig_call_slow,
                    Helper::UpdateMemberName,
                    &[op_imm, prefix_imm, object, name_imm, old],
                )?;
                self.builder.def_var(result_var, res);
                self.builder.ins().jump(merge, &[]);
                self.builder.seal_block(helper);
                self.builder.seal_block(merge);
                self.builder.switch_to_block(merge);
                let value = self.builder.use_var(result_var);
                self.push(value);
                self.fall_through(index);
            }
            Step::UpdateMemberComputed { op, prefix } => {
                // `[object, key, old]` -> the update's result. `GetMemberComputedKeep`
                // already converted the write copy of the key (and
                // `to_property_key` is idempotent on a primitive key). A Number
                // old value is `ToNumeric(old) == old` and `old ± 1` is exact
                // and side-effect free, so the new value and the result are
                // computed inline and the store runs through the computed-key
                // assign path. Any other old value (a BigInt, or a string/object
                // needing a user-code `valueOf`) takes the helper, which checks
                // the receiver before the coercion and applies `update_value`,
                // the key conversion, and the general [[Set]] machinery.
                let old = self.pop();
                let key = self.pop();
                let object = self.pop();
                let result_var = self.builder.declare_var(types::I64);
                let calc = self.builder.create_block();
                let helper = self.builder.create_block();
                let merge = self.builder.create_block();
                let is_num = self.is_number(old);
                self.builder.ins().brif(is_num, calc, &[], helper, &[]);
                self.builder.switch_to_block(calc);
                let old_f = self.value_as_f64(old);
                let one = self.builder.ins().f64const(1.0);
                let new_f = match op {
                    UpdateOp::Increment => self.builder.ins().fadd(old_f, one),
                    UpdateOp::Decrement => self.builder.ins().fsub(old_f, one),
                };
                let new_bits = self
                    .builder
                    .ins()
                    .bitcast(types::I64, MemFlagsData::new(), new_f);
                let new = self.canon(new_bits);
                let result = if *prefix { new } else { old };
                self.builder.def_var(result_var, result);
                let _stored = self.call_slow(
                    self.sig_set_comp,
                    Helper::SetMemberComputed,
                    &[object, key, new],
                )?;
                self.builder.ins().jump(merge, &[]);
                self.builder.seal_block(calc);
                self.builder.switch_to_block(helper);
                let op_imm = self.builder.ins().iconst(types::I64, *op as i64);
                let prefix_imm = self.builder.ins().iconst(types::I64, i64::from(*prefix));
                let res = self.call_slow(
                    self.sig_call_slow,
                    Helper::UpdateMemberComputed,
                    &[op_imm, prefix_imm, object, key, old],
                )?;
                self.builder.def_var(result_var, res);
                self.builder.ins().jump(merge, &[]);
                self.builder.seal_block(helper);
                self.builder.seal_block(merge);
                self.builder.switch_to_block(merge);
                let value = self.builder.use_var(result_var);
                self.push(value);
                self.fall_through(index);
            }
            Step::Return => {
                let value = self.pop();
                if self.has_try || self.has_for_of || self.has_for_in {
                    // A return inside a try must run any finally first
                    // (and a finally's pending-return overrides an outer
                    // control); a return in a for-of body must close the
                    // active iterator before the body completes (spec
                    // 14.7.5.6 step 7). Both route through
                    // `return_control`, which runs `control_transfer`.
                    let ip = self.builder.ins().iconst(types::I64, (index + 1) as i64);
                    self.emit_dispatch_call(self.sig_update, Helper::ReturnControl, &[ip, value])?;
                } else {
                    self.builder.ins().return_(&[value]);
                }
            }
            Step::Throw { .. } => {
                let value = self.pop();
                let ip = self.builder.ins().iconst(types::I64, (index + 1) as i64);
                self.emit_dispatch_call(self.sig_update, Helper::ThrowControl, &[ip, value])?;
            }
            Step::Break { target } => {
                // G18: with no try/finally to route through and no for-of
                // iterator to close (`control_transfer` does nothing else for
                // a `Break`), the transfer is exactly `ip = target` — jump
                // directly, skipping the helper call and its epoch bump (the
                // dispatch mutated no stack the leaf-call probe reads).
                if !self.has_try && !self.has_for_of && !self.has_async_for_of && !self.has_for_in {
                    let block = self.ensure_block(*target);
                    self.builder.ins().jump(block, &[]);
                } else {
                    let ip = self.builder.ins().iconst(types::I64, (index + 1) as i64);
                    let target_imm = self.builder.ins().iconst(types::I64, *target as i64);
                    self.emit_dispatch_call(
                        self.sig_update,
                        Helper::BreakControl,
                        &[ip, target_imm],
                    )?;
                }
            }
            Step::Continue { target } => {
                if !self.has_try && !self.has_for_of && !self.has_async_for_of && !self.has_for_in {
                    let block = self.ensure_block(*target);
                    self.builder.ins().jump(block, &[]);
                } else {
                    let ip = self.builder.ins().iconst(types::I64, (index + 1) as i64);
                    let target_imm = self.builder.ins().iconst(types::I64, *target as i64);
                    self.emit_dispatch_call(
                        self.sig_update,
                        Helper::ContinueControl,
                        &[ip, target_imm],
                    )?;
                }
            }
            Step::EnterTry { handler } => {
                // Cut 70: snapshot the working-sp at the try entry — a
                // covered error resumes the catch/finally at this depth
                // (see the reset at the handler-entry steps). Stored as an
                // offset from the region base (C0a-i).
                let sp = self.builder.use_var(self.sp_var);
                let base = self.builder.use_var(self.base_var);
                let offset = self.builder.ins().isub(sp, base);
                self.builder.def_var(self.handler_sp_vars[*handler], offset);
                self.emit_enter_try(*handler)?;
                self.fall_through(index);
            }
            Step::Exit { after } => match self.exit_fast_handlers.get(&index).copied() {
                Some(handler) => self.emit_exit_try(index, *after, handler)?,
                None => {
                    // A handler with a finally (or an Exit outside a handler's
                    // table): the helper's own `try`/`finally` fast path needs
                    // the handler index.
                    let ip = self.builder.ins().iconst(types::I64, (index + 1) as i64);
                    let after_imm = self.builder.ins().iconst(types::I64, *after as i64);
                    let handler = self.exit_handlers.get(&index).copied().unwrap_or(0);
                    let handler_imm = self.builder.ins().iconst(types::I64, handler as i64);
                    self.emit_dispatch_call(
                        self.sig_binary,
                        Helper::ExitTry,
                        &[ip, after_imm, handler_imm],
                    )?;
                }
            },
            Step::FinallyEnd => {
                let ip = self.builder.ins().iconst(types::I64, (index + 1) as i64);
                self.emit_dispatch_call(self.sig_bool, Helper::FinallyEnd, &[ip])?;
            }
            // Suspension (Cut 58): `Yield`/`Await` pop the value, record
            // the suspension (value + working-sp + continuation step) via
            // the helper, and return `DISPATCH_SUSPEND` — the machine code
            // ends the segment; the driver saves the Vm (with the working
            // region) and `run_jit_resume` re-enters at the continuation.
            Step::Yield { delegate } => {
                let value = self.pop();
                let sp = self.builder.use_var(self.sp_var);
                let ip = self.builder.ins().iconst(types::I64, (index + 1) as i64);
                let delegate_imm = self.builder.ins().iconst(types::I64, i64::from(*delegate));
                let res = self.emit_raw_call(
                    self.sig_call,
                    Helper::YieldSuspend,
                    &[sp, value, delegate_imm, ip],
                )?;
                self.builder.ins().return_(&[res]);
            }
            Step::Await { span: _ } => {
                let value = self.pop();
                let sp = self.builder.use_var(self.sp_var);
                let ip = self.builder.ins().iconst(types::I64, (index + 1) as i64);
                let res =
                    self.emit_raw_call(self.sig_rel, Helper::AwaitSuspend, &[sp, value, ip])?;
                self.builder.ins().return_(&[res]);
            }
            // Destructuring (Cut 59): the primitive `Destructure*` steps
            // drive the pattern's iterator / object machinery through helpers
            // that mirror the interpreter handlers exactly (the shared Vm
            // stacks they manage are the authoritative state). The element /
            // key / rest values ride the working stack.
            Step::DestructureBegin => {
                let value = self.pop();
                let _res = self.call_slow(self.sig_bool, Helper::DestructureBegin, &[value])?;
                self.fall_through(index);
            }
            Step::DestructureNext => {
                let res = self.call_slow(self.sig_tdz, Helper::DestructureNext, &[])?;
                self.push(res);
                self.fall_through(index);
            }
            Step::DestructureUndef { use_default } => {
                // Pop the value; if it is undefined, consume it and jump to
                // the default initializer (its own block — a static target);
                // otherwise leave it on the stack and fall through. The
                // consume happens in a dedicated block so the fall-through's
                // sp is untouched.
                let value = self.top();
                let is_undef = self
                    .builder
                    .ins()
                    .icmp_imm_u(IntCC::Equal, value, self.undef_bits);
                let default_block = self.ensure_block(*use_default);
                let next_block = self.ensure_block(index + 1);
                let pop_block = self.builder.create_block();
                self.builder
                    .ins()
                    .brif(is_undef, pop_block, &[], next_block, &[]);
                self.builder.switch_to_block(pop_block);
                self.pop();
                self.builder.ins().jump(default_block, &[]);
                self.builder.seal_block(pop_block);
            }
            Step::DestructureRest => {
                let res = self.call_slow(self.sig_tdz, Helper::DestructureRest, &[])?;
                self.push(res);
                self.fall_through(index);
            }
            Step::DestructureObjCoercible => {
                let value = self.pop();
                let _res =
                    self.call_slow(self.sig_bool, Helper::DestructureObjCoercible, &[value])?;
                self.fall_through(index);
            }
            Step::DestructureObjKey { .. } => {
                let step_imm = self.builder.ins().iconst(types::I64, index as i64);
                let res = self.call_slow(self.sig_step, Helper::DestructureObjKey, &[step_imm])?;
                self.push(res);
                self.fall_through(index);
            }
            Step::DestructureObjKeyComputed => {
                let key = self.pop();
                let res =
                    self.call_slow(self.sig_bool, Helper::DestructureObjKeyComputed, &[key])?;
                self.push(res);
                self.fall_through(index);
            }
            Step::DestructureObjKeyStore => {
                let key = self.pop();
                let _res = self.call_slow(self.sig_bool, Helper::DestructureObjKeyStore, &[key])?;
                self.fall_through(index);
            }
            Step::DestructureObjKeyGet => {
                let res = self.call_slow(self.sig_tdz, Helper::DestructureObjKeyGet, &[])?;
                self.push(res);
                self.fall_through(index);
            }
            Step::DestructureObjRest { .. } => {
                let step_imm = self.builder.ins().iconst(types::I64, index as i64);
                let res = self.call_slow(self.sig_step, Helper::DestructureObjRest, &[step_imm])?;
                self.push(res);
                self.fall_through(index);
            }
            Step::DestructureClose => {
                let _res = self.call_slow(self.sig_tdz, Helper::DestructureClose, &[])?;
                self.fall_through(index);
            }
            Step::DestructureObjEnd => {
                let _res = self.call_slow(self.sig_tdz, Helper::DestructureObjEnd, &[])?;
                self.fall_through(index);
            }
            // Arguments object (Cut 60): `CreateArguments` builds the
            // body's `arguments` object (sloppy mapped — aliasing the
            // formals through the capture context — or strict unmapped) and
            // stores it into the frame slot; a step-index helper reads the
            // `slot`/`mapped` payload. Emitted once at body entry.
            // The general loop path's fused compound update (`for (...; ...;
            // j += i)`): the same machine code as the `LoadLocal` + `LoadLocal` +
            // `Binary` + `Dup` + `StoreLocal` + `Pop` sequence it replaces, with
            // the RHS read straight from its slot (or the loop counter).
            Step::FusedCompoundLocal { slot, op, rhs } => {
                let lhs = self.load_slot(*slot);
                let rhs = match rhs {
                    CompoundRhs::Imm(imm) => self.const_value(&Value::Number(*imm))?,
                    CompoundRhs::Slot(rhs_slot) => self.load_slot(*rhs_slot),
                    CompoundRhs::Global(name) => self.emit_global_read(*name)?,
                    CompoundRhs::Counter => self.counter_bits(),
                };
                let res = self.emit_binary(*op, lhs, rhs)?;
                self.store_slot(*slot, res);
                self.fall_through(index);
            }
            Step::CreateArguments { .. } => {
                let step_imm = self.builder.ins().iconst(types::I64, index as i64);
                let _res = self.call_slow(self.sig_step, Helper::CreateArguments, &[step_imm])?;
                self.fall_through(index);
            }
            Step::DeferArguments => {
                let _res = self.call_slow(self.sig_tdz, Helper::DeferArguments, &[])?;
                self.fall_through(index);
            }
            // The certified script's sync point (`Compiler::script_sync_point`):
            // the flush/reload pair loops fused into one step each, so a
            // top-level loop that calls something does not pay a dispatch per
            // declared name. The compiled code re-expands them into exactly the
            // unfused `LoadLocal`+`StoreGlobal` / `LoadGlobal`+`InitLocal`
            // per-name sequences, so the fused form costs the interpreter less
            // and machine code the same.
            Step::ScriptGlobalFlush { pairs } => {
                for &(slot, name) in pairs.iter() {
                    let value = self.load_slot(slot);
                    if self.slot_is_lexical(slot) {
                        self.emit_tdz_check(value)?;
                    }
                    self.emit_global_store(name, value)?;
                }
                self.fall_through(index);
            }
            Step::ScriptGlobalReload { pairs } => {
                for &(slot, name) in pairs.iter() {
                    let value = self.emit_global_read(name)?;
                    self.store_slot(slot, value);
                }
                self.fall_through(index);
            }
            // `typeof` of a value operand (Cut 60): a pure helper — pops the
            // value, pushes the `typeof` string.
            Step::TypeofTop => {
                let value = self.pop();
                let res = self.emit_raw_call(self.sig_bool, Helper::TypeofTop, &[value])?;
                self.push(res);
                self.fall_through(index);
            }
            // `typeof` of a name resolved through the environment chain (Cut 93):
            // the `BindingLoc::Env` form. Spec 13.5.3.2 step 1 makes an
            // unresolvable reference `"undefined"` rather than a
            // ReferenceError, which is why this is not `LoadIdent` +
            // `TypeofTop`; `name` is an `AtomId` immediate. The helper can
            // re-enter (an accessor on the global object), so it goes through
            // `call_slow`'s pending check and its leaf-epoch bump. The step is
            // leaf-excluded (`steps_are_leaf`) because an inlined leaf would
            // resolve against the caller's environment.
            Step::TypeofIdent { name } => {
                let name_imm = self.builder.ins().iconst(types::I64, *name as i64);
                let res = self.call_slow(self.sig_bool, Helper::TypeofIdent, &[name_imm])?;
                self.push(res);
                self.fall_through(index);
            }
            // Super property access (Cut 61): the helpers mirror the
            // interpreter handlers, branching the this binding / base between
            // the certified frame slot + home-object prototype and the
            // env-path Function env. The base rides the working stack; the
            // computed Keep leaves the CONVERTED key for the write (the
            // helper writes it at the passed sp; the machine code advances sp
            // past it, then pushes the read value).
            Step::GetSuperBase => {
                let res = self.call_slow(self.sig_tdz, Helper::GetSuperBase, &[])?;
                self.push(res);
                self.fall_through(index);
            }
            Step::SuperThisCheck => {
                // The SuperProperty this-binding check pushes nothing: read the
                // this value (the helper's check) and discard it.
                let res = self.call_slow(self.sig_tdz, Helper::ThisValue, &[])?;
                self.push(res);
                self.pop();
                self.fall_through(index);
            }
            Step::ThisValue => {
                let res = self.call_slow(self.sig_tdz, Helper::ThisValue, &[])?;
                self.push(res);
                self.fall_through(index);
            }
            Step::GetSuperName { name } => {
                let base = self.pop();
                let name_imm = self.builder.ins().iconst(types::I64, *name as i64);
                let res =
                    self.call_slow(self.sig_get_name, Helper::GetSuperName, &[base, name_imm])?;
                self.push(res);
                self.fall_through(index);
            }
            Step::GetSuperComputed => {
                let key = self.pop();
                let base = self.pop();
                let res =
                    self.call_slow(self.sig_get_name, Helper::GetSuperComputed, &[base, key])?;
                self.push(res);
                self.fall_through(index);
            }
            Step::GetSuperComputedKeep => {
                // `[base, key, base, key]` → `[base, key', value]`: pop the
                // top key + base + the write-copy key; the helper converts
                // the key once (the base stays the GetSuperBase capture) and
                // writes the converted key at the current sp; the machine
                // advances sp past it and pushes the read value.
                let key = self.pop();
                let base = self.pop();
                let _write_copy = self.pop();
                let sp = self.builder.use_var(self.sp_var);
                let res = self.call_slow(
                    self.sig_set_name,
                    Helper::GetSuperComputedKeep,
                    &[sp, base, key],
                )?;
                let sp2 = self.builder.ins().iadd_imm_s(sp, 8);
                self.builder.def_var(self.sp_var, sp2);
                self.push(res);
                self.fall_through(index);
            }
            Step::AssignSuperName { name, op } => {
                // `[base, old?, value]` → `[result]`.
                let value = self.pop();
                let old = if is_compound_assign(op) {
                    self.pop()
                } else {
                    self.builder.ins().iconst(types::I64, self.undef_bits)
                };
                let base = self.pop();
                let op_imm = self.builder.ins().iconst(types::I64, *op as u8 as i64);
                let name_imm = self.builder.ins().iconst(types::I64, *name as i64);
                let res = self.call_slow(
                    self.sig_assign,
                    Helper::AssignSuperName,
                    &[op_imm, base, name_imm, old, value],
                )?;
                self.push(res);
                self.fall_through(index);
            }
            Step::AssignSuperComputed { op } => {
                // `[base, key, old?, value]` → `[result]`.
                let value = self.pop();
                let old = if is_compound_assign(op) {
                    self.pop()
                } else {
                    self.builder.ins().iconst(types::I64, self.undef_bits)
                };
                let key = self.pop();
                let base = self.pop();
                let op_imm = self.builder.ins().iconst(types::I64, *op as u8 as i64);
                let res = self.call_slow(
                    self.sig_assign,
                    Helper::AssignSuperComputed,
                    &[op_imm, base, key, old, value],
                )?;
                self.push(res);
                self.fall_through(index);
            }
            Step::UpdateSuperName { name, op, prefix } => {
                // `[base, old]` → `[result]`.
                let old = self.pop();
                let base = self.pop();
                let op_imm = self.builder.ins().iconst(types::I64, *op as u8 as i64);
                let prefix_imm = self.builder.ins().iconst(types::I64, i64::from(*prefix));
                let name_imm = self.builder.ins().iconst(types::I64, *name as i64);
                let res = self.call_slow(
                    self.sig_assign,
                    Helper::UpdateSuperName,
                    &[op_imm, prefix_imm, base, name_imm, old],
                )?;
                self.push(res);
                self.fall_through(index);
            }
            Step::UpdateSuperComputed { op, prefix } => {
                // `[base, key, old]` → `[result]`.
                let old = self.pop();
                let key = self.pop();
                let base = self.pop();
                let op_imm = self.builder.ins().iconst(types::I64, *op as u8 as i64);
                let prefix_imm = self.builder.ins().iconst(types::I64, i64::from(*prefix));
                let res = self.call_slow(
                    self.sig_assign,
                    Helper::UpdateSuperComputed,
                    &[op_imm, prefix_imm, base, key, old],
                )?;
                self.push(res);
                self.fall_through(index);
            }
            Step::DeleteSuper => {
                // `delete super.x` always errors — the pending path surfaces
                // the ReferenceError.
                let _res = self.call_slow(self.sig_tdz, Helper::DeleteSuper, &[])?;
                self.fall_through(index);
            }
            Step::ResolveSuperRefName { name } => {
                let name_imm = self.builder.ins().iconst(types::I64, *name as i64);
                let _res =
                    self.call_slow(self.sig_bool, Helper::ResolveSuperRefName, &[name_imm])?;
                self.fall_through(index);
            }
            Step::ResolveSuperRefComputed => {
                let key = self.pop();
                let base = self.pop();
                let _res = self.call_slow(
                    self.sig_get_name,
                    Helper::ResolveSuperRefComputed,
                    &[base, key],
                )?;
                self.fall_through(index);
            }
            Step::CatchBind { .. } => {
                let step_imm = self.builder.ins().iconst(types::I64, index as i64);
                let _res = self.call_slow(self.sig_bool, Helper::CatchBind, &[step_imm])?;
                self.fall_through(index);
            }
            Step::EnterBlock { .. } => {
                let step_imm = self.builder.ins().iconst(types::I64, index as i64);
                let _res = self.call_slow(self.sig_bool, Helper::EnterBlock, &[step_imm])?;
                self.fall_through(index);
            }
            Step::LeaveBlock => {
                let _res = self.call_slow(self.sig_tdz, Helper::LeaveBlock, &[])?;
                self.fall_through(index);
            }
            Step::SaveCompletion { handler } => {
                // The statement-completion register is unobservable in the
                // certified model, but the pending-control snapshot is not:
                // a nested finally that overrides the control this one is
                // draining must be able to put it back when it completes
                // normally (see the interpreter's `SaveCompletion`).
                let handler_imm = self.builder.ins().iconst(types::I64, *handler as i64);
                let _res = self.call_slow(self.sig_bool, Helper::SaveCompletion, &[handler_imm])?;
                self.fall_through(index);
            }
            Step::RestoreCompletion { handler } => {
                let handler_imm = self.builder.ins().iconst(types::I64, *handler as i64);
                let _res =
                    self.call_slow(self.sig_bool, Helper::RestoreCompletion, &[handler_imm])?;
                self.fall_through(index);
            }
            Step::SwitchDisc => {
                // G19: the discriminant lands in the Vm (raw `Value` bits + the
                // presence byte) with two stores, so the compiled `SwitchTest`
                // reads it with one load and the interpreter and the helper
                // fallback share the field (a register would not survive a
                // suspension inside a case expression).
                let disc = self.pop();
                let vm = self.vm_ptr();
                self.store_vm(vm, VM_SWITCH_DISC_OFFSET, disc);
                let set = self.builder.ins().iconst(types::I8, 1);
                self.store_vm(vm, VM_SWITCH_DISC_SET_OFFSET, set);
                self.fall_through(index);
            }
            Step::SwitchTest { case } => {
                let test = self.pop();
                let matched = self.emit_switch_test(*case, test)?;
                let target = self.ensure_block(*case);
                self.cond_jump(matched, true, target, index + 1);
            }
            // for-in/for-of machinery (Cut 57): the begin steps open the
            // enumeration/iteration (the RHS was pushed by the head
            // expression); the fetch steps advance it — the helper writes
            // the element to the working stack (or the fused slot) and
            // returns 1, or returns 0 on exhaustion, and the machine code
            // jumps to `back`/`done` with static conditional branches (the
            // Cut 56 switch pattern); the binds land the element; the close
            // pops the boundary + iterator. `EnterPerIteration`/
            // `PerIteration` create the certified loop's per-iteration envs
            // (step-index helpers, the Cut 44 pattern).
            Step::ForInBegin { .. } => {
                let value = self.pop();
                let step_imm = self.builder.ins().iconst(types::I64, index as i64);
                let _res =
                    self.call_slow(self.sig_get_name, Helper::ForInBegin, &[step_imm, value])?;
                self.fall_through(index);
            }
            Step::ForInNext { done, back } => {
                self.emit_for_fetch(*back, *done, Helper::ForInNext)?;
            }
            Step::ForOfBegin { .. } => {
                let value = self.pop();
                let step_imm = self.builder.ins().iconst(types::I64, index as i64);
                let _res =
                    self.call_slow(self.sig_get_name, Helper::ForOfBegin, &[step_imm, value])?;
                self.fall_through(index);
            }
            Step::ForOfNext { done, back } => {
                self.emit_for_fetch(*back, *done, Helper::ForOfNext)?;
            }
            Step::ForOfNextBindLocal {
                slot,
                done,
                back,
                cursor,
            } => {
                let back_block = self.ensure_block(*back);
                let done_block = self.ensure_block(*done);
                if cursor.0 == usize::MAX {
                    let slot_imm = self.builder.ins().iconst(types::I64, *slot as i64);
                    let code =
                        self.call_slow(self.sig_bool, Helper::ForOfNextBindLocal, &[slot_imm])?;
                    let is_elem = self.builder.ins().icmp_imm_u(IntCC::Equal, code, 1);
                    self.builder
                        .ins()
                        .brif(is_elem, back_block, &[], done_block, &[]);
                } else {
                    self.emit_for_of_fast_bind(*slot, back_block, done_block, *cursor)?;
                }
            }
            Step::ForOfBindLocal { slot } => {
                // The element writes the frame slot directly (the write IS
                // the initialization — no TDZ check), mirroring the
                // interpreter handler.
                let value = self.pop();
                self.store_slot(*slot, value);
                self.fall_through(index);
            }
            Step::ForOfBindGlobal { name } => {
                // `store_global_value` — the `set_global` helper's exact
                // semantics (a declared global write through the cell
                // machinery).
                let value = self.pop();
                let name_imm = self.builder.ins().iconst(types::I64, *name as i64);
                let _res =
                    self.call_slow(self.sig_get_name, Helper::SetGlobal, &[name_imm, value])?;
                self.fall_through(index);
            }
            Step::ForOfClose => {
                let _res = self.call_slow(self.sig_tdz, Helper::ForOfClose, &[])?;
                self.fall_through(index);
            }
            Step::EnterPerIteration { .. } => {
                let step_imm = self.builder.ins().iconst(types::I64, index as i64);
                let _res = self.call_slow(self.sig_step, Helper::EnterPerIteration, &[step_imm])?;
                self.fall_through(index);
            }
            Step::PerIteration { .. } => {
                let step_imm = self.builder.ins().iconst(types::I64, index as i64);
                let _res = self.call_slow(self.sig_step, Helper::PerIteration, &[step_imm])?;
                self.fall_through(index);
            }
            // Closure creation (Cut 44): the helper reads the step's payload
            // (the function AST, strictness, and the enclosing-chain layouts)
            // back out of the running body by index and instantiates the
            // closure against the CURRENT lexical environment — exactly the
            // interpreter's `Step::CreateFunction`/`CreateArrow` arms. The
            // created closure's own body compiles separately (the per-site
            // shared compiled body), so a loop creating closures now runs
            // entirely in machine code.
            Step::CreateFunction { .. } => {
                let step_imm = self.builder.ins().iconst(types::I64, index as i64);
                let res = self.call_slow(self.sig_step, Helper::CreateFunction, &[step_imm])?;
                self.push(res);
                self.fall_through(index);
            }
            Step::CreateArrow { .. } => {
                let step_imm = self.builder.ins().iconst(types::I64, index as i64);
                let res = self.call_slow(self.sig_step, Helper::CreateArrow, &[step_imm])?;
                self.push(res);
                self.fall_through(index);
            }
            // The hoisted declaration stores into its frame or context slot
            // inside the helper (mirrors the interpreter arm); the step
            // completes with no value.
            Step::FunctionDeclInit { .. } => {
                let step_imm = self.builder.ins().iconst(types::I64, index as i64);
                let _res =
                    self.call_slow(self.sig_step, Helper::CreateFunctionDecl, &[step_imm])?;
                self.fall_through(index);
            }
            Step::NewTarget => {
                let res = self.call_slow(self.sig_tdz, Helper::NewTarget, &[])?;
                self.push(res);
                self.fall_through(index);
            }
            Step::RegExpLiteral { .. } => {
                let step_imm = self.builder.ins().iconst(types::I64, index as i64);
                let res = self.call_slow(self.sig_step, Helper::RegExpLiteral, &[step_imm])?;
                self.push(res);
                self.fall_through(index);
            }
            // Array literals (Cut 52): one helper per step, mirroring the
            // interpreter's handlers — `ArrayBegin` creates the array and
            // opens an index on the Vm's array-index stack; the element/
            // spread helpers define elements at that index; `ArrayEnd` pops
            // it and sets `length`. The array rides the work stack between
            // the steps (a heap object, so it cannot be a register value).
            Step::ArrayBegin => {
                let array = self.call_slow(self.sig_tdz, Helper::ArrayBegin, &[])?;
                self.push(array);
                self.fall_through(index);
            }
            Step::ArrayElement => {
                let value = self.pop();
                let array = self.pop();
                let array =
                    self.call_slow(self.sig_get_comp, Helper::ArrayElement, &[array, value])?;
                self.push(array);
                self.fall_through(index);
            }
            Step::ArrayHole => {
                // Only the index moves — the array stays on the work stack.
                self.call_slow(self.sig_tdz, Helper::ArrayHole, &[])?;
                self.fall_through(index);
            }
            Step::ArraySpread => {
                let iterable = self.pop();
                let array = self.pop();
                let array =
                    self.call_slow(self.sig_get_comp, Helper::ArraySpread, &[array, iterable])?;
                self.push(array);
                self.fall_through(index);
            }
            Step::ArrayEnd => {
                let array = self.pop();
                let array = self.call_slow(self.sig_bool, Helper::ArrayEnd, &[array])?;
                self.push(array);
                self.fall_through(index);
            }
            Step::ArrayFast { count } => {
                // The interpreter's fused whole-literal create lowers to ONE
                // helper call: the n values sit below the machine-code
                // working `sp` in source order, the helper creates the array
                // and appends them, and the machine code drops the consumed
                // values and pushes the returned array.
                let n = *count as usize;
                let sp = self.builder.use_var(self.sp_var);
                let count_imm = self.builder.ins().iconst(types::I64, *count as i64);
                let array =
                    self.call_slow(self.sig_step_sp, Helper::ArrayFast, &[count_imm, sp])?;
                let base = self.builder.ins().iadd_imm_s(sp, -8 * (n as i64));
                self.builder.def_var(self.sp_var, base);
                self.push(array);
                self.fall_through(index);
            }
            // Object literals (Cut 53): one helper per step, mirroring the
            // interpreter's handlers — `ObjectBegin` creates the plain
            // object; the init/method/accessor steps define the properties
            // with the object riding the work stack; `ObjectSpread` copies a
            // source's own enumerable properties. The method/accessor steps
            // pass their step index (the function/param/body payload is read
            // back from the running body, the Cut 44 pattern).
            Step::ObjectBegin => {
                let object = self.call_slow(self.sig_tdz, Helper::ObjectBegin, &[])?;
                self.push(object);
                self.fall_through(index);
            }
            Step::ObjectFast { names } => {
                // Cut 72: the interpreter's fused whole-literal create lowers
                // to ONE helper call — `object_fast` reads the names payload
                // back from the running body and the n values from the
                // working region below the current sp, creates the object on
                // the pre-forked shape, and adopts all fields (previously the
                // step expanded into `ObjectBegin` + N per-key
                // `ObjectInitName` calls, which made the JIT slower than the
                // interpreter on literal loops). The values are dropped and
                // the returned object replaces them on the stack.
                let n = names.len();
                let sp = self.builder.use_var(self.sp_var);
                let step_imm = self.builder.ins().iconst(types::I64, index as i64);
                let object =
                    self.call_slow(self.sig_step_sp, Helper::ObjectFast, &[step_imm, sp])?;
                let base = self.builder.ins().iadd_imm_s(sp, -8 * (n as i64));
                self.builder.def_var(self.sp_var, base);
                self.push(object);
                self.fall_through(index);
            }
            Step::ObjectInitName {
                name,
                set_name,
                shorthand,
            } => {
                let value = self.pop();
                let object = self.pop();
                let name_imm = self.builder.ins().iconst(types::I64, *name as i64);
                let set_imm = self.builder.ins().iconst(types::I64, i64::from(*set_name));
                let short_imm = self.builder.ins().iconst(types::I64, i64::from(*shorthand));
                let object = self.call_slow(
                    self.sig_assign,
                    Helper::ObjectInitName,
                    &[object, name_imm, set_imm, short_imm, value],
                )?;
                self.push(object);
                self.fall_through(index);
            }
            Step::ObjectInitComputed { set_name } => {
                let value = self.pop();
                let key = self.pop();
                let object = self.pop();
                let set_imm = self.builder.ins().iconst(types::I64, i64::from(*set_name));
                let object = self.call_slow(
                    self.sig_call,
                    Helper::ObjectInitComputed,
                    &[object, key, set_imm, value],
                )?;
                self.push(object);
                self.fall_through(index);
            }
            Step::ObjectKeyToPropertyKey => {
                let key = self.pop();
                let key = self.call_slow(self.sig_bool, Helper::ObjectKeyToPropertyKey, &[key])?;
                self.push(key);
                self.fall_through(index);
            }
            Step::ObjectMethodName { .. } => {
                let object = self.pop();
                let step_imm = self.builder.ins().iconst(types::I64, index as i64);
                let object = self.call_slow(
                    self.sig_get_name,
                    Helper::ObjectMethodName,
                    &[object, step_imm],
                )?;
                self.push(object);
                self.fall_through(index);
            }
            Step::ObjectMethodComputed { .. } => {
                let key = self.pop();
                let object = self.pop();
                let step_imm = self.builder.ins().iconst(types::I64, index as i64);
                let object = self.call_slow(
                    self.sig_set_name,
                    Helper::ObjectMethodComputed,
                    &[object, key, step_imm],
                )?;
                self.push(object);
                self.fall_through(index);
            }
            Step::ObjectAccessorName { .. } => {
                let object = self.pop();
                let step_imm = self.builder.ins().iconst(types::I64, index as i64);
                let object = self.call_slow(
                    self.sig_get_name,
                    Helper::ObjectAccessorName,
                    &[object, step_imm],
                )?;
                self.push(object);
                self.fall_through(index);
            }
            Step::ObjectAccessorComputed { .. } => {
                let key = self.pop();
                let object = self.pop();
                let step_imm = self.builder.ins().iconst(types::I64, index as i64);
                let object = self.call_slow(
                    self.sig_set_name,
                    Helper::ObjectAccessorComputed,
                    &[object, key, step_imm],
                )?;
                self.push(object);
                self.fall_through(index);
            }
            Step::ObjectSpread => {
                let from = self.pop();
                let object = self.pop();
                let object =
                    self.call_slow(self.sig_get_comp, Helper::ObjectSpread, &[object, from])?;
                self.push(object);
                self.fall_through(index);
            }
            // String literals (Cut 54): `PushStr` reads the literal's
            // `JsString` back from the running body and wraps it in a value;
            // `TemplateSub` runs a substitution's `ToString` in place and
            // `TemplateJoin` assembles the whole literal in ONE helper call
            // from the substitution values below the working `sp`.
            Step::PushStr(_) => {
                let step_imm = self.builder.ins().iconst(types::I64, index as i64);
                let value = self.call_slow(self.sig_step, Helper::PushStr, &[step_imm])?;
                self.push(value);
                self.fall_through(index);
            }
            Step::TemplateSub => {
                let value = self.pop();
                let coerced = self.call_slow(self.sig_bool, Helper::TemplateSub, &[value])?;
                self.push(coerced);
                self.fall_through(index);
            }
            Step::TemplateJoin { quasis } => {
                let n = quasis.len().saturating_sub(1);
                let sp = self.builder.use_var(self.sp_var);
                let step_imm = self.builder.ins().iconst(types::I64, index as i64);
                let text =
                    self.call_slow(self.sig_step_sp, Helper::TemplateJoin, &[step_imm, sp])?;
                let base = self.builder.ins().iadd_imm_s(sp, -8 * (n as i64));
                self.builder.def_var(self.sp_var, base);
                self.push(text);
                self.fall_through(index);
            }
            // Completion bookkeeping: `ResetCompletion`/`NormalizeCompletion`
            // (and the list scopes) only touch the completion register, but
            // `SetCompletion` POPS the statement's value — a no-op would
            // leave the slot and drift the JIT stack one entry per
            // expression statement (catastrophic in a loop). Cut 65: a
            // certified SCRIPT completes through the register at fall-off-end,
            // so the write steps mirror the interpreter and store the real
            // value/empty flag into `vm.completion`/`completion_is_empty`
            // (functions never observe the register — their result comes from
            // the machine-code return — so the stores are harmless there).
            // `NormalizeCompletion` and the list scopes stay no-ops: in a
            // certified body the register is unobservable mid-run, and at
            // fall-off-end `Empty` and `Normal(undefined)` (what a normalize
            // of an empty register produces) convert to the same top-level
            // value, so skipping the normalize and the list save/restore
            // cannot change the completed value.
            Step::SetCompletion => {
                let value = self.pop();
                self.emit_completion_store(value, false);
                self.fall_through(index);
            }
            Step::ResetCompletion => {
                let undef = self.builder.ins().iconst(types::I64, self.undef_bits);
                self.emit_completion_store(undef, true);
                self.fall_through(index);
            }
            Step::NormalizeCompletion | Step::ListBegin | Step::ListEnd => {
                self.fall_through(index);
            }
            // The debug point (§14.4). A no-op here is correct rather than a
            // placeholder: a session refuses to compile at all
            // (`lookup_info_for`), so a compiled body can never be running when
            // one is attached, and a body compiled without one has nothing to
            // stop for.
            Step::DebugCheck { .. } => {
                self.fall_through(index);
            }
            _ => return Err(Unsupported::Step(step_name(step))),
        }
        Ok(())
    }

    /// The fused `slot <op> imm` loop test: `emit_rel_test` then jump to
    /// `target` when the test is FALSE (the loop exit).
    fn emit_rel_test_jump(
        &mut self,
        slot: usize,
        imm: f64,
        op: BinaryOp,
        target: usize,
        next: usize,
    ) -> Result<(), Unsupported> {
        let bits = self.load_slot(slot);
        if self.slot_is_lexical(slot) {
            self.emit_tdz_check(bits)?;
        }
        let test = self.emit_rel_test(op, bits, imm)?;
        let block = self.ensure_block(target);
        self.cond_jump(test, false, block, next);
        Ok(())
    }

    /// The fused strict-equality branch (`JumpIfEqImm`/`JumpIfNeqImm`):
    /// strict equality of the frame slot against the numeric literal — a
    /// non-Number is never `===` a Number, so the test is the double tag
    /// check + f64 compare with NO slow path — and jump to `target` when
    /// the encoded test is FALSE (the family convention: `JumpIfEqImm`
    /// jumps when `slot === imm` is false, `JumpIfNeqImm` when `slot !==
    /// imm` is false). The TDZ check mirrors `LoadLocal`.
    fn emit_strict_eq_jump(
        &mut self,
        slot: usize,
        imm: f64,
        jump_when_equal: bool,
        target: usize,
        next: usize,
    ) -> Result<(), Unsupported> {
        let bits = self.load_slot(slot);
        if self.slot_is_lexical(slot) {
            self.emit_tdz_check(bits)?;
        }
        let is_num = self.is_number(bits);
        let num = self.value_as_f64(bits);
        let imm_c = self.builder.ins().f64const(imm);
        let eq = self.builder.ins().fcmp(FloatCC::Equal, num, imm_c);
        let is_num_64 = self.bint(is_num);
        let eq_64 = self.bint(eq);
        let equal = self.builder.ins().band(is_num_64, eq_64);
        let jump = if jump_when_equal {
            equal
        } else {
            let one = self.builder.ins().iconst(types::I64, 1);
            self.builder.ins().bxor(equal, one)
        };
        let block = self.ensure_block(target);
        self.cond_jump(jump, true, block, next);
        Ok(())
    }

    /// The for-in/for-of protocol fetch (Cut 57): call the advance helper
    /// with the current working-stack pointer — on an element (code 1) it
    /// wrote the value at `sp[0]`, so advance the stack and jump to `back`
    /// (the head bind / body start); on exhaustion (code 0) jump to `done`.
    /// `done` is always a forward label (the certified loop places it after
    /// the loop), so its block is sealed at its own visit; `back` may be a
    /// back edge (the loop-bottom fetch's do-while target), already in
    /// `back_targets` via `step_targets`.
    fn emit_for_fetch(
        &mut self,
        back: usize,
        done: usize,
        helper: Helper,
    ) -> Result<(), Unsupported> {
        let sp = self.builder.use_var(self.sp_var);
        let code = self.call_slow(self.sig_bool, helper, &[sp])?;
        let back_block = self.ensure_block(back);
        let done_block = self.ensure_block(done);
        let elem_block = self.builder.create_block();
        let is_elem = self.builder.ins().icmp_imm_u(IntCC::Equal, code, 1);
        self.builder
            .ins()
            .brif(is_elem, elem_block, &[], done_block, &[]);
        self.builder.switch_to_block(elem_block);
        let sp = self.builder.use_var(self.sp_var);
        let next = self.builder.ins().iadd_imm_s(sp, 8);
        self.builder.def_var(self.sp_var, next);
        self.builder.ins().jump(back_block, &[]);
        self.builder.seal_block(elem_block);
        Ok(())
    }

    /// Cut 58: the entry's abrupt-resume path — restore the working sp,
    /// then route the resume value through the throw/return control
    /// machinery (mirroring `vm.run_abrupt` for a resumed plain
    /// `yield`/`await`). The machinery returns a step index or a completion
    /// sentinel; the dispatch branches over the body's static transfer
    /// targets.
    fn emit_resume_abrupt(&mut self, helper: Helper) -> Result<(), Unsupported> {
        let vm = self.vm();
        let sp = self.builder.ins().load(
            types::I64,
            MemFlagsData::new(),
            vm,
            Offset32::new(std::mem::offset_of!(JitCallContext, resume_sp) as i32),
        );
        self.builder.def_var(self.sp_var, sp);
        let ip = self.builder.ins().load(
            types::I64,
            MemFlagsData::new(),
            vm,
            Offset32::new(std::mem::offset_of!(JitCallContext, resume_ip) as i32),
        );
        let value = self.builder.ins().load(
            types::I64,
            MemFlagsData::new(),
            vm,
            Offset32::new(std::mem::offset_of!(JitCallContext, resume_value) as i32),
        );
        let res = self.emit_raw_call(self.sig_update, helper, &[ip, value])?;
        self.bump_leaf_epoch();
        self.emit_dispatch(res);
        Ok(())
    }

    /// Cut 58: the entry's normal-resume compare chain — jump to the block
    /// for the suspension continuation `resume_ip` matches (a target outside
    /// the body's static suspension set returns `undefined` defensively —
    /// the driver only resumes at a continuation).
    fn emit_resume_chain(&mut self, resume_ip: ClifValue) {
        let targets: Vec<usize> = self.suspension_targets.clone();
        if targets.is_empty() {
            let undef = self.builder.ins().iconst(types::I64, self.undef_bits);
            self.builder.ins().return_(&[undef]);
            return;
        }
        let default = self.builder.create_block();
        let mut chain = self.builder.create_block();
        self.builder.ins().jump(chain, &[]);
        for (i, t) in targets.iter().enumerate() {
            self.builder.switch_to_block(chain);
            let eq = self
                .builder
                .ins()
                .icmp_imm_u(IntCC::Equal, resume_ip, *t as i64);
            let block = self.ensure_block(*t);
            if i + 1 == targets.len() {
                self.builder.ins().brif(eq, block, &[], default, &[]);
            } else {
                let next = self.builder.create_block();
                self.builder.ins().brif(eq, block, &[], next, &[]);
                chain = next;
            }
        }
        self.builder.switch_to_block(default);
        let undef = self.builder.ins().iconst(types::I64, self.undef_bits);
        self.builder.ins().return_(&[undef]);
        self.builder.seal_block(default);
    }

    /// The JS relational test `value <op> imm` as a 0/1 I64: the number fast
    /// path inline, the non-Number path through `relational_slow`.
    fn emit_rel_test(
        &mut self,
        op: BinaryOp,
        bits: ClifValue,
        imm: f64,
    ) -> Result<ClifValue, Unsupported> {
        let cc = rel_cc(op)?;
        let is_num = self.is_number(bits);
        let num = self.value_as_f64(bits);
        let imm_num = self.builder.ins().f64const(imm);
        let cmp = self.builder.ins().fcmp(cc, num, imm_num);
        let test_fast = self.bint(cmp);
        let imm_bits = self.const_value(&Value::Number(imm))?;
        let test_var = self.builder.declare_var(types::I64);
        self.builder.def_var(test_var, test_fast);
        let merge = self.builder.create_block();
        let slow = self.builder.create_block();
        self.builder.ins().brif(is_num, merge, &[], slow, &[]);
        self.builder.switch_to_block(slow);
        let op_imm = self.builder.ins().iconst(types::I64, op as i64);
        let test_slow = self.call_slow(
            self.sig_rel,
            Helper::RelationalSlow,
            &[op_imm, bits, imm_bits],
        )?;
        self.builder.def_var(test_var, test_slow);
        self.builder.ins().jump(merge, &[]);
        self.builder.seal_block(merge);
        self.builder.switch_to_block(merge);
        Ok(self.builder.use_var(test_var))
    }

    fn emit_fast_loop_bind(&mut self, var: FastLoopVar) -> Result<(), Unsupported> {
        match var {
            // The counter prologue: load the binding's Number into the f64
            // counter (the acc-path gate guarantees a Number; the fallback
            // matches `fast_loop_bind`'s release-mode `unwrap_or(0.0)`).
            FastLoopVar::Slot(slot) => {
                let bits = self.load_slot(slot);
                let num = self.value_as_f64(bits);
                let is_num = self.is_number(bits);
                let zero = self.builder.ins().f64const(0.0);
                let sel = self.builder.ins().select(is_num, num, zero);
                self.builder.def_var(self.counter_var, sel);
                Ok(())
            }
            FastLoopVar::Global(_) => Err(Unsupported::Step("FastLoopBind Global")),
            FastLoopVar::Counter => Err(Unsupported::Step("FastLoopBind Counter")),
        }
    }

    fn emit_fast_loop_store(&mut self, var: FastLoopVar) -> Result<(), Unsupported> {
        match var {
            FastLoopVar::Slot(slot) => {
                let value = self.counter_bits();
                self.store_slot(slot, value);
                Ok(())
            }
            FastLoopVar::Global(_) => Err(Unsupported::Step("FastLoopStore Global")),
            FastLoopVar::Counter => Err(Unsupported::Step("FastLoopStore Counter")),
        }
    }

    /// The fused canonical loop's back edge: increment, re-test, branch back
    /// to `body_start` (pass) or `after` (fail). The limit is a literal, a
    /// frame slot, or a declared global — the binding forms re-read it every
    /// iteration, matching the general path's per-iteration evaluation (a
    /// body can mutate the limit).
    fn emit_fast_loop_head(
        &mut self,
        var: FastLoopVar,
        op: BinaryOp,
        limit: RelLimit,
        inc: UpdateOp,
        body_start: usize,
        after: usize,
    ) -> Result<(), Unsupported> {
        let body_block = self.ensure_block(body_start);
        match var {
            // The accumulator counter is a raw f64 — the number test inline
            // (the acc-path gate admits only Number inits/stores).
            FastLoopVar::Counter => {
                let delta = if matches!(inc, UpdateOp::Increment) {
                    1.0
                } else {
                    -1.0
                };
                self.inc_counter(delta);
                let cur = self.builder.use_var(self.counter_var);
                match limit {
                    RelLimit::Imm(imm) => {
                        let cc = rel_cc(op)?;
                        let imm_num = self.builder.ins().f64const(imm);
                        let cmp = self.builder.ins().fcmp(cc, cur, imm_num);
                        self.cond_jump_i8(cmp, true, body_block, after);
                        Ok(())
                    }
                    _ => {
                        let limit_bits = self.emit_rel_limit_bits(limit)?;
                        let counter_bits = self.counter_bits();
                        let test = self.emit_rel_test2(op, counter_bits, limit_bits)?;
                        self.cond_jump(test, true, body_block, after);
                        Ok(())
                    }
                }
            }
            // A frame-slot counter may be a non-Number: `fast_loop_inc`'s
            // general path plus `fast_loop_test`'s relational fallback.
            FastLoopVar::Slot(slot) => {
                let old = self.load_slot(slot);
                let is_num = self.is_number(old);
                let num = self.value_as_f64(old);
                let delta = if matches!(inc, UpdateOp::Increment) {
                    1.0
                } else {
                    -1.0
                };
                let delta_c = self.builder.ins().f64const(delta);
                let new_num = self.builder.ins().fadd(num, delta_c);
                let new_bits = self
                    .builder
                    .ins()
                    .bitcast(types::I64, MemFlagsData::new(), new_num);
                let new_fast = self.canon(new_bits);
                // The limit, read once per iteration (a body can mutate it):
                // a constant for the literal shape, else the binding value
                // and its number-ness for the fast-path gate.
                let limit_bits = self.emit_rel_limit_bits(limit)?;
                let limit_is_num = match limit {
                    RelLimit::Imm(_) => self.builder.ins().iconst(types::I8, 1),
                    _ => self.is_number(limit_bits),
                };
                let both = self.builder.ins().band(is_num, limit_is_num);
                let cc = rel_cc(op)?;
                let limit_num = self.value_as_f64(limit_bits);
                let cmp = self.builder.ins().fcmp(cc, new_num, limit_num);
                let test_fast = self.bint(cmp);
                let new_var = self.builder.declare_var(types::I64);
                let test_var = self.builder.declare_var(types::I64);
                self.builder.def_var(new_var, new_fast);
                self.builder.def_var(test_var, test_fast);
                let merge = self.builder.create_block();
                let slow = self.builder.create_block();
                self.builder.ins().brif(both, merge, &[], slow, &[]);
                self.builder.switch_to_block(slow);
                let inc_imm = self.builder.ins().iconst(types::I64, inc as i64);
                let new_slow =
                    self.call_slow(self.sig_update, Helper::UpdateValueSlow, &[inc_imm, old])?;
                let op_imm = self.builder.ins().iconst(types::I64, op as i64);
                let test_slow = self.call_slow(
                    self.sig_rel,
                    Helper::RelationalSlow,
                    &[op_imm, new_slow, limit_bits],
                )?;
                self.builder.def_var(new_var, new_slow);
                self.builder.def_var(test_var, test_slow);
                self.builder.ins().jump(merge, &[]);
                self.builder.seal_block(merge);
                self.builder.switch_to_block(merge);
                let new_value = self.builder.use_var(new_var);
                let test = self.builder.use_var(test_var);
                self.store_slot(slot, new_value);
                self.cond_jump(test, true, body_block, after);
                Ok(())
            }
            FastLoopVar::Global(_) => Err(Unsupported::Step("FastLoopHead Global")),
        }
    }

    /// The limit operand of a fused relational loop head/test: the value
    /// bits of a frame slot or declared global (a literal is handled by the
    /// `JumpIf*Imm`/imm head paths — this is only called for the binding
    /// forms, except the Slot head's uniform path which also passes the
    /// literal).
    fn emit_rel_limit_bits(&mut self, limit: RelLimit) -> Result<ClifValue, Unsupported> {
        match limit {
            RelLimit::Imm(imm) => self.const_value(&Value::Number(imm)),
            RelLimit::Slot(slot) => {
                let bits = self.load_slot(slot);
                if self.slot_is_lexical(slot) {
                    self.emit_tdz_check(bits)?;
                }
                Ok(bits)
            }
            RelLimit::Global(name) => self.emit_global_read(name),
        }
    }

    /// The JS relational test `left <op> right` as a 0/1 I64: the
    /// both-number fast path inline, otherwise `relational_slow` (the
    /// two-value sibling of `emit_rel_test`, which compares against a
    /// constant).
    fn emit_rel_test2(
        &mut self,
        op: BinaryOp,
        left: ClifValue,
        right: ClifValue,
    ) -> Result<ClifValue, Unsupported> {
        let cc = rel_cc(op)?;
        let left_num = self.is_number(left);
        let right_num = self.is_number(right);
        let both = self.builder.ins().band(left_num, right_num);
        let left_f = self.value_as_f64(left);
        let right_f = self.value_as_f64(right);
        let cmp = self.builder.ins().fcmp(cc, left_f, right_f);
        let test_fast = self.bint(cmp);
        let test_var = self.builder.declare_var(types::I64);
        self.builder.def_var(test_var, test_fast);
        let merge = self.builder.create_block();
        let slow = self.builder.create_block();
        self.builder.ins().brif(both, merge, &[], slow, &[]);
        self.builder.switch_to_block(slow);
        let op_imm = self.builder.ins().iconst(types::I64, op as i64);
        let test_slow =
            self.call_slow(self.sig_rel, Helper::RelationalSlow, &[op_imm, left, right])?;
        self.builder.def_var(test_var, test_slow);
        self.builder.ins().jump(merge, &[]);
        self.builder.seal_block(merge);
        self.builder.switch_to_block(merge);
        Ok(self.builder.use_var(test_var))
    }

    /// `Inc`/`Dec`/`UpdateLocal`: read the slot, apply `++`/`--`, store, and
    /// optionally push the result (old for postfix, new for prefix — the
    /// value-discarding forms push nothing).
    fn emit_update(
        &mut self,
        slot: usize,
        op: UpdateOp,
        prefix: bool,
        push_result: bool,
        index: usize,
    ) -> Result<(), Unsupported> {
        let old = self.load_slot(slot);
        if self.slot_is_lexical(slot) {
            self.emit_tdz_check(old)?;
        }
        let is_num = self.is_number(old);
        let num = self.value_as_f64(old);
        let delta = if matches!(op, UpdateOp::Increment) {
            1.0
        } else {
            -1.0
        };
        let delta_c = self.builder.ins().f64const(delta);
        let new_num = self.builder.ins().fadd(num, delta_c);
        let new_bits = self
            .builder
            .ins()
            .bitcast(types::I64, MemFlagsData::new(), new_num);
        let new_fast = self.canon(new_bits);
        let new_var = self.builder.declare_var(types::I64);
        self.builder.def_var(new_var, new_fast);
        let postfix = push_result && !prefix;
        let result_var = postfix.then(|| self.builder.declare_var(types::I64));
        if let Some(result_var) = result_var {
            // A Number's raw bits are its own ToNumeric value.
            self.builder.def_var(result_var, old);
        }
        let merge = self.builder.create_block();
        let slow = self.builder.create_block();
        self.builder.ins().brif(is_num, merge, &[], slow, &[]);
        self.builder.switch_to_block(slow);
        let inc_imm = self.builder.ins().iconst(types::I64, op as i64);
        if let Some(result_var) = result_var {
            // Postfix yields ToNumeric(old); the helper writes it into the
            // working-region slot this step's push will occupy.
            let sp = self.builder.use_var(self.sp_var);
            let new_slow = self.call_slow(
                self.sig_update_with_old,
                Helper::UpdateValueSlowWithOld,
                &[inc_imm, old, sp],
            )?;
            self.builder.def_var(new_var, new_slow);
            let old_numeric =
                self.builder
                    .ins()
                    .load(types::I64, MemFlagsData::new(), sp, Offset32::new(0));
            self.builder.def_var(result_var, old_numeric);
        } else {
            let new_slow =
                self.call_slow(self.sig_update, Helper::UpdateValueSlow, &[inc_imm, old])?;
            self.builder.def_var(new_var, new_slow);
        }
        self.builder.ins().jump(merge, &[]);
        self.builder.seal_block(merge);
        self.builder.switch_to_block(merge);
        let new_value = self.builder.use_var(new_var);
        self.store_slot(slot, new_value);
        if push_result {
            if prefix {
                self.push(new_value);
            } else if let Some(result_var) = result_var {
                let old_numeric = self.builder.use_var(result_var);
                self.push(old_numeric);
            }
        }
        self.fall_through(index);
        Ok(())
    }

    /// JS `ToBoolean` as a 0/1 I64 of FALSINESS: doubles inline (0, -0, NaN),
    /// the falsy/truthy tags inline, and any other heap value (an empty
    /// string is falsy per spec) through `to_boolean_slow`.
    fn emit_truthiness(&mut self, bits: ClifValue) -> Result<ClifValue, Unsupported> {
        let is_number = self.is_number(bits);
        let num = self.value_as_f64(bits);
        let zero = self.builder.ins().f64const(0.0);
        let eq0 = self.builder.ins().fcmp(FloatCC::Equal, num, zero);
        let nan = self.builder.ins().fcmp(FloatCC::Unordered, num, num);
        let eq0_64 = self.bint(eq0);
        let nan_64 = self.bint(nan);
        let falsy_num = self.builder.ins().bor(eq0_64, nan_64);
        let f = self
            .builder
            .ins()
            .icmp_imm_u(IntCC::Equal, bits, self.false_bits);
        let n = self
            .builder
            .ins()
            .icmp_imm_u(IntCC::Equal, bits, self.null_bits);
        let u = self
            .builder
            .ins()
            .icmp_imm_u(IntCC::Equal, bits, self.undef_bits);
        let f_64 = self.bint(f);
        let n_64 = self.bint(n);
        let u_64 = self.bint(u);
        let f_or_n = self.builder.ins().bor(f_64, n_64);
        let falsy_tag = self.builder.ins().bor(f_or_n, u_64);
        let true_cmp = self
            .builder
            .ins()
            .icmp_imm_u(IntCC::Equal, bits, self.true_bits);
        let is_true = self.bint(true_cmp);
        let known = self.builder.ins().bor(falsy_tag, is_true);
        let fast_falsy = self.builder.ins().select(is_number, falsy_num, falsy_tag);
        // Slow path: a heap value that is not one of the known tags
        // (bigint/string/symbol/object/function — the empty string is falsy).
        let is_double64 = self.bint(is_number);
        let not_dbl_cmp = self.builder.ins().icmp_imm_u(IntCC::Equal, is_double64, 0);
        let not_double = self.bint(not_dbl_cmp);
        let unknown_cmp = self.builder.ins().icmp_imm_u(IntCC::Equal, known, 0);
        let unknown = self.bint(unknown_cmp);
        let needs_slow = self.builder.ins().band(not_double, unknown);
        let falsy_var = self.builder.declare_var(types::I64);
        self.builder.def_var(falsy_var, fast_falsy);
        let merge = self.builder.create_block();
        let slow = self.builder.create_block();
        self.builder.ins().brif(needs_slow, slow, &[], merge, &[]);
        self.builder.switch_to_block(slow);
        let truthy = self.call_slow(self.sig_bool, Helper::ToBooleanSlow, &[bits])?;
        let falsy_cmp = self.builder.ins().icmp_imm_u(IntCC::Equal, truthy, 0);
        let falsy_slow = self.bint(falsy_cmp);
        self.builder.def_var(falsy_var, falsy_slow);
        self.builder.ins().jump(merge, &[]);
        self.builder.seal_block(merge);
        self.builder.switch_to_block(merge);
        Ok(self.builder.use_var(falsy_var))
    }

    /// `nullish` — a pure tag comparison (undefined or null), no helper.
    fn emit_nullish(&mut self, bits: ClifValue) -> ClifValue {
        let u = self
            .builder
            .ins()
            .icmp_imm_u(IntCC::Equal, bits, self.undef_bits);
        let n = self
            .builder
            .ins()
            .icmp_imm_u(IntCC::Equal, bits, self.null_bits);
        self.builder.ins().bor(u, n)
    }

    /// Throw the TDZ ReferenceError when `bits` is the uninitialized marker.
    fn emit_tdz_check(&mut self, bits: ClifValue) -> Result<(), Unsupported> {
        let is_uninit = self
            .builder
            .ins()
            .icmp_imm_u(IntCC::Equal, bits, self.uninit_bits);
        let merge = self.builder.create_block();
        let slow = self.builder.create_block();
        self.builder.ins().brif(is_uninit, slow, &[], merge, &[]);
        self.builder.switch_to_block(slow);
        // The helper throws; the trap catches a (buggy) return.
        let _ = self.call_slow(self.sig_tdz, Helper::TdzError, &[])?;
        self.builder
            .ins()
            .trap(TrapCode::user(1).expect("user trap code 1"));
        self.builder.seal_block(merge);
        self.builder.switch_to_block(merge);
        Ok(())
    }

    /// `emit_binary`: the number-number inline for the arithmetic/comparison
    /// shapes, `binary_slow` for everything else (and for non-Number
    /// operands).
    fn emit_binary(
        &mut self,
        op: BinaryOp,
        lhs: ClifValue,
        rhs: ClifValue,
    ) -> Result<ClifValue, Unsupported> {
        self.emit_binary_known(op, lhs, rhs, false, false)
    }

    /// Lower `%` for two Numbers as an integer `srem` when both are in-range
    /// integers and the divisor is nonzero — where the spec's `fmod` equals the
    /// integer remainder — else `BinarySlow`. Cranelift has no `frem`, and f64
    /// `%` is a libm `fmod` (~8 ns); `srem` measures ~3.8 ns.
    fn emit_mod_int(
        &mut self,
        lhs: ClifValue,
        rhs: ClifValue,
        lhs_known: bool,
        rhs_known: bool,
    ) -> Result<ClifValue, Unsupported> {
        let lhs_num = self.value_as_f64(lhs);
        let rhs_num = self.value_as_f64(rhs);
        let (l_wide, _) = self.trunc_i32(lhs_num);
        let (r_wide, _) = self.trunc_i32(rhs_num);
        let l_back = self.builder.ins().fcvt_from_sint(types::F64, l_wide);
        let r_back = self.builder.ins().fcvt_from_sint(types::F64, r_wide);
        let l_int = self.builder.ins().fcmp(FloatCC::Equal, l_back, lhs_num);
        let r_int = self.builder.ins().fcmp(FloatCC::Equal, r_back, rhs_num);
        // The truncation to i32 is exact only for |x| <= 2^31-1; a larger
        // integer would take the low 32 bits of the *rounded* value, which is
        // not `a % b`. Require the int32 range explicitly.
        let bound = self.builder.ins().f64const(2147483647.0);
        let l_abs = self.builder.ins().fabs(lhs_num);
        let r_abs = self.builder.ins().fabs(rhs_num);
        let l_in_i32 = self
            .builder
            .ins()
            .fcmp(FloatCC::LessThanOrEqual, l_abs, bound);
        let r_in_i32 = self
            .builder
            .ins()
            .fcmp(FloatCC::LessThanOrEqual, r_abs, bound);
        let l = self.builder.ins().ireduce(types::I32, l_wide);
        let r = self.builder.ins().ireduce(types::I32, r_wide);
        let r_nonzero = self.builder.ins().icmp_imm_u(IntCC::NotEqual, r, 0);
        let lhs_dbl = if lhs_known {
            self.builder.ins().iconst(types::I8, 1)
        } else {
            self.is_number(lhs)
        };
        let rhs_dbl = if rhs_known {
            self.builder.ins().iconst(types::I8, 1)
        } else {
            self.is_number(rhs)
        };
        let mut guard = self.builder.ins().band(lhs_dbl, rhs_dbl);
        guard = self.builder.ins().band(guard, l_int);
        guard = self.builder.ins().band(guard, r_int);
        guard = self.builder.ins().band(guard, l_in_i32);
        guard = self.builder.ins().band(guard, r_in_i32);
        guard = self.builder.ins().band(guard, r_nonzero);
        let res_var = self.builder.declare_var(types::I64);
        let merge = self.builder.create_block();
        let fast = self.builder.create_block();
        let slow = self.builder.create_block();
        self.builder.ins().brif(guard, fast, &[], slow, &[]);
        // The integer remainder runs only on the fast path: `srem` by zero
        // traps, so the nonzero guard has to gate the instruction itself.
        self.builder.switch_to_block(fast);
        let rem = self.builder.ins().srem(l, r);
        let wide = self.builder.ins().sextend(types::I64, rem);
        let rem_f = self.builder.ins().fcvt_from_sint(types::F64, wide);
        // `fmod` takes the dividend's sign; `srem` matches except for a zero
        // result (which it makes +0), so copy the dividend's sign onto it.
        let rem_f = self.builder.ins().fcopysign(rem_f, lhs_num);
        let bits = self
            .builder
            .ins()
            .bitcast(types::I64, MemFlagsData::new(), rem_f);
        let fast_res = self.canon(bits);
        self.builder.def_var(res_var, fast_res);
        self.builder.ins().jump(merge, &[]);
        self.builder.switch_to_block(slow);
        let op_imm = self.builder.ins().iconst(types::I64, BinaryOp::Rem as i64);
        let slow_res = self.call_slow(self.sig_binary, Helper::BinarySlow, &[op_imm, lhs, rhs])?;
        self.builder.def_var(res_var, slow_res);
        self.builder.ins().jump(merge, &[]);
        self.builder.seal_block(fast);
        self.builder.seal_block(slow);
        self.builder.seal_block(merge);
        self.builder.switch_to_block(merge);
        Ok(self.builder.use_var(res_var))
    }

    /// Inline `===`/`!==` for every shape a tag check can decide (the per-step
    /// twin of `opt_lower::emit_strict_eq`): equal bits are equal unless they
    /// are a Number NaN; a Number pair compares as f64 (`+0 === -0`); every
    /// other unequal-bit pair is unequal, because only String/String, Symbol/
    /// Symbol and BigInt/BigInt compare by content and those fall to the
    /// helper.
    fn emit_strict_eq_inline(
        &mut self,
        op: BinaryOp,
        lhs: ClifValue,
        rhs: ClifValue,
    ) -> Result<ClifValue, Unsupported> {
        let same = self.builder.ins().icmp(IntCC::Equal, lhs, rhs);
        let lf = self.value_as_f64(lhs);
        let rf = self.value_as_f64(rhs);
        let l_dbl = self.is_number(lhs);
        let l_nan = self.builder.ins().fcmp(FloatCC::Unordered, lf, lf);
        let l_nan = self.builder.ins().band(l_nan, l_dbl);
        // Comparison results are i8 0/1, so a negation is `bxor 1` (`bnot`
        // would answer 0xFE, which `select` still reads as true).
        let one = self.builder.ins().iconst(types::I8, 1);
        let not_nan = self.builder.ins().bxor(l_nan, one);
        let same_non_nan = self.builder.ins().band(same, not_nan);
        // Two Numbers compare by value: a smi and a double can hold the same
        // number with different bits (`2 === 2.0`), and `+0 === -0`. A NaN
        // (only ever a double) is never equal to anything, which the fcmp
        // already answers.
        let r_dbl = self.is_number(rhs);
        let both_num = self.builder.ins().band(l_dbl, r_dbl);
        let num_eq = self.builder.ins().fcmp(FloatCC::Equal, lf, rf);
        let numeric = self.builder.ins().band(both_num, num_eq);
        let mut eq = self.builder.ins().bor(same_non_nan, numeric);
        if op == BinaryOp::StrictNotEqual {
            eq = self.builder.ins().bxor(eq, one);
        }
        let l_str = self.is_string(lhs);
        let r_str = self.is_string(rhs);
        let both_str = self.builder.ins().band(l_str, r_str);
        let l_big = self.is_bigint(lhs);
        let r_big = self.is_bigint(rhs);
        let both_big = self.builder.ins().band(l_big, r_big);
        let l_sym = self.is_symbol(lhs);
        let r_sym = self.is_symbol(rhs);
        let both_sym = self.builder.ins().band(l_sym, r_sym);
        let big_or_sym = self.builder.ins().bor(both_big, both_sym);
        let needs_helper = self.builder.ins().bor(both_str, big_or_sym);
        let res_var = self.builder.declare_var(types::I64);
        let fast = self.builder.create_block();
        let slow = self.builder.create_block();
        let merge = self.builder.create_block();
        self.builder.ins().brif(needs_helper, slow, &[], fast, &[]);
        self.builder.switch_to_block(fast);
        let t = self.builder.ins().iconst(types::I64, self.true_bits);
        let f = self.builder.ins().iconst(types::I64, self.false_bits);
        let answer = self.builder.ins().select(eq, t, f);
        self.builder.def_var(res_var, answer);
        self.builder.ins().jump(merge, &[]);
        self.builder.switch_to_block(slow);
        let op_imm = self.builder.ins().iconst(types::I64, op as i64);
        let slow_res = self.call_slow(self.sig_binary, Helper::BinarySlow, &[op_imm, lhs, rhs])?;
        self.builder.def_var(res_var, slow_res);
        self.builder.ins().jump(merge, &[]);
        self.builder.seal_block(fast);
        self.builder.seal_block(slow);
        self.builder.seal_block(merge);
        self.builder.switch_to_block(merge);
        Ok(self.builder.use_var(res_var))
    }

    /// `emit_binary` with compile-time knowledge that an operand is already a
    /// canonical `Value::Number` (the register executor's accumulator
    /// provenance, or a Number constant). A known operand's tag check is
    /// dropped, and when BOTH operands are known the fast result is returned
    /// with no slow block and no branch — the `i * 2` of a numeric reduction
    /// lowers to a bare `fmul`. Sound because a canonical Number bit-casts to
    /// its f64 and can never take the slow path. The integer operators
    /// ([`IntOp`]) are the exception: their fast result is the spec's answer
    /// only when both *values* are in the truncating-conversion's range, which
    /// is a run-time fact rather than a tag, so they always keep the slow block
    /// and branch on a range guard.
    fn emit_binary_known(
        &mut self,
        op: BinaryOp,
        lhs: ClifValue,
        rhs: ClifValue,
        lhs_known: bool,
        rhs_known: bool,
    ) -> Result<ClifValue, Unsupported> {
        if op == BinaryOp::Rem {
            return self.emit_mod_int(lhs, rhs, lhs_known, rhs_known);
        }
        // Strict equality has a complete inline for every operand shape; only
        // the both-known-Number case is cheaper as a bare f64 compare, so the
        // general path takes over whenever either side is unproven.
        if matches!(op, BinaryOp::StrictEqual | BinaryOp::StrictNotEqual)
            && !(lhs_known && rhs_known)
            && crate::strict_eq_inline_enabled()
        {
            return self.emit_strict_eq_inline(op, lhs, rhs);
        }
        let Some(inline) = inline_binary(op) else {
            let op_imm = self.builder.ins().iconst(types::I64, op as i64);
            return self.call_slow(self.sig_binary, Helper::BinarySlow, &[op_imm, lhs, rhs]);
        };
        let lhs_num = self.value_as_f64(lhs);
        let rhs_num = self.value_as_f64(rhs);
        // `int_guard` is the extra run-time condition the integer shapes need
        // (both operands inside the truncating conversion's range); `None` for
        // the float shapes, whose fast result is exact for any two Numbers.
        let (fast, int_guard) = match inline {
            InlineBin::Arith(arith) => {
                let res = match arith {
                    ArithOp::Add => self.builder.ins().fadd(lhs_num, rhs_num),
                    ArithOp::Sub => self.builder.ins().fsub(lhs_num, rhs_num),
                    ArithOp::Mul => self.builder.ins().fmul(lhs_num, rhs_num),
                    ArithOp::Div => self.builder.ins().fdiv(lhs_num, rhs_num),
                };
                let bits = self
                    .builder
                    .ins()
                    .bitcast(types::I64, MemFlagsData::new(), res);
                (self.canon(bits), None)
            }
            InlineBin::Cmp(cc) => {
                let c = self.builder.ins().fcmp(cc, lhs_num, rhs_num);
                let t = self.builder.ins().iconst(types::I64, self.true_bits);
                let f = self.builder.ins().iconst(types::I64, self.false_bits);
                (self.builder.ins().select(c, t, f), None)
            }
            InlineBin::Int(int_op) => {
                let (bits, guard) = self.emit_int_binary(int_op, lhs_num, rhs_num);
                (bits, Some(guard))
            }
        };
        if lhs_known && rhs_known && int_guard.is_none() {
            return Ok(fast);
        }
        let lhs_dbl = if lhs_known {
            self.builder.ins().iconst(types::I8, 1)
        } else {
            self.is_number(lhs)
        };
        let rhs_dbl = if rhs_known {
            self.builder.ins().iconst(types::I8, 1)
        } else {
            self.is_number(rhs)
        };
        let both = self.builder.ins().band(lhs_dbl, rhs_dbl);
        let both = match int_guard {
            Some(guard) => self.builder.ins().band(both, guard),
            None => both,
        };
        let res_var = self.builder.declare_var(types::I64);
        self.builder.def_var(res_var, fast);
        let merge = self.builder.create_block();
        let slow = self.builder.create_block();
        self.builder.ins().brif(both, merge, &[], slow, &[]);
        self.builder.switch_to_block(slow);
        // Abstract equality against `null`/`undefined` (`x == null`, `x != null`)
        // is decided by the tag alone: a nullish operand compares true only
        // with another nullish operand, and no coercion runs (`null == obj` is
        // false, not a ToPrimitive). Without this the very common `== null`
        // guard paid a `binary_slow` call per iteration (richards: ~0.7M slow
        // binary calls per run, essentially its whole runtime).
        if matches!(op, BinaryOp::Equal | BinaryOp::NotEqual) {
            let l_null = self.emit_nullish(lhs);
            let r_null = self.emit_nullish(rhs);
            let either = self.builder.ins().bor(l_null, r_null);
            let nullish_blk = self.builder.create_block();
            let cmp_slow = self.builder.create_block();
            self.builder
                .ins()
                .brif(either, nullish_blk, &[], cmp_slow, &[]);
            self.builder.switch_to_block(nullish_blk);
            let both_null = self.builder.ins().band(l_null, r_null);
            let one = self.builder.ins().iconst(types::I8, 1);
            let answer = if op == BinaryOp::Equal {
                both_null
            } else {
                self.builder.ins().bxor(both_null, one)
            };
            let t = self.builder.ins().iconst(types::I64, self.true_bits);
            let f = self.builder.ins().iconst(types::I64, self.false_bits);
            let bits = self.builder.ins().select(answer, t, f);
            self.builder.def_var(res_var, bits);
            self.builder.ins().jump(merge, &[]);
            self.builder.seal_block(nullish_blk);
            self.builder.seal_block(cmp_slow);
            self.builder.switch_to_block(cmp_slow);
        }
        if op == BinaryOp::Add {
            let lhs_str = self.is_string(lhs);
            let rhs_str = self.is_string(rhs);
            let both_str = self.builder.ins().band(lhs_str, rhs_str);
            let concat = self.builder.create_block();
            let str_slow = self.builder.create_block();
            self.builder
                .ins()
                .brif(both_str, concat, &[], str_slow, &[]);
            self.builder.switch_to_block(concat);
            let concat_res =
                self.call_slow(self.sig_get_name, Helper::ConcatStrings, &[lhs, rhs])?;
            self.builder.def_var(res_var, concat_res);
            self.builder.ins().jump(merge, &[]);
            self.builder.switch_to_block(str_slow);
        }
        let op_imm = self.builder.ins().iconst(types::I64, op as i64);
        let slow_res = self.call_slow(self.sig_binary, Helper::BinarySlow, &[op_imm, lhs, rhs])?;
        self.builder.def_var(res_var, slow_res);
        self.builder.ins().jump(merge, &[]);
        self.builder.seal_block(merge);
        self.builder.switch_to_block(merge);
        Ok(self.builder.use_var(res_var))
    }

    /// Seed the accumulator's scratch state at a run/body entry: `undefined`
    /// bits, the deferred numeric register, and the provenance flags.
    fn seed_acc_undefined(&mut self) {
        let undef = self.builder.ins().iconst(types::I64, self.undef_bits);
        self.builder.def_var(self.acc_var, undef);
        let zero = self.builder.ins().f64const(0.0);
        self.builder.def_var(self.acc_num_var, zero);
        self.acc_is_number = false;
        self.acc_bits_valid = true;
    }

    /// Record that the accumulator now holds the f64 `num` (a known Number).
    /// The `Value`-bits form is deferred until a consumer needs it.
    fn set_acc_num(&mut self, num: ClifValue) {
        self.builder.def_var(self.acc_num_var, num);
        self.acc_is_number = true;
        self.acc_bits_valid = false;
    }

    /// Record that the accumulator now holds the arbitrary `Value` `bits`.
    fn set_acc_bits(&mut self, bits: ClifValue) {
        self.builder.def_var(self.acc_var, bits);
        self.acc_is_number = false;
        self.acc_bits_valid = true;
    }

    /// The accumulator as `Value` bits, materializing the canonical form when
    /// the numeric representation is the live one (slice C).
    fn acc_bits(&mut self) -> ClifValue {
        if self.acc_is_number && !self.acc_bits_valid {
            let num = self.builder.use_var(self.acc_num_var);
            let bits = self
                .builder
                .ins()
                .bitcast(types::I64, MemFlagsData::new(), num);
            let value = self.canon(bits);
            self.builder.def_var(self.acc_var, value);
            self.acc_bits_valid = true;
        }
        self.builder.use_var(self.acc_var)
    }

    /// The accumulator as an f64: the live numeric register when it is a known
    /// Number, else the bitcast of the `Value` bits (already canonical).
    fn acc_f64(&mut self) -> ClifValue {
        if self.acc_is_number {
            self.builder.use_var(self.acc_num_var)
        } else {
            let bits = self.builder.use_var(self.acc_var);
            self.value_as_f64(bits)
        }
    }

    /// The accumulator's binary-operand form: the live numeric register when
    /// it is a known Number (bits deferred), else the ready `Value` bits.
    fn acc_form(&mut self) -> BinForm {
        if self.acc_is_number {
            BinForm::Num(self.builder.use_var(self.acc_num_var))
        } else {
            BinForm::Bits(self.builder.use_var(self.acc_var))
        }
    }

    fn bin_form_bits(&mut self, form: BinForm) -> ClifValue {
        match form {
            BinForm::Bits(bits) => bits,
            BinForm::Num(num) => {
                let bits = self
                    .builder
                    .ins()
                    .bitcast(types::I64, MemFlagsData::new(), num);
                self.canon(bits)
            }
        }
    }

    fn bin_form_num(&mut self, form: BinForm) -> ClifValue {
        match form {
            BinForm::Bits(bits) => self.value_as_f64(bits),
            BinForm::Num(num) => num,
        }
    }

    /// The inlined integer operators ([`IntOp`]) for two Numbers. Each operand
    /// is truncated toward zero by the f64→i64 conversion (`cvttsd2si`), and the
    /// `ireduce` to `i32` is exactly `ToInt32`'s modulo-2^32 step; the shift
    /// count takes the spec's `& 0x1F` reduction for free, since cranelift
    /// masks a shift amount to the operand size.
    ///
    /// Returns the result's `Value` bits plus the guard that BOTH operands are
    /// inside the conversion's range. The guard is required, not an
    /// optimisation: outside it (`|x| >= 2^63`, and so `NaN` and the
    /// infinities) the conversion saturates and would compute a different low
    /// 32 bits than the spec's wrap-around, so the caller must fall back to
    /// `BinarySlow`, which runs the interpreter's exact `ToInt32`.
    fn emit_int_binary(
        &mut self,
        op: IntOp,
        lhs_num: ClifValue,
        rhs_num: ClifValue,
    ) -> (ClifValue, ClifValue) {
        let (l_wide, l_range) = self.trunc_i32(lhs_num);
        let (r_wide, r_range) = self.trunc_i32(rhs_num);
        let l = self.builder.ins().ireduce(types::I32, l_wide);
        let r = self.builder.ins().ireduce(types::I32, r_wide);
        // The shift count needs no `& 0x1F`: cranelift documents `ishl`/`sshr`/
        // `ushr` as masking the amount to the operand size, which is the
        // spec's own reduction.
        let (res, unsigned) = match op {
            IntOp::BitAnd => (self.builder.ins().band(l, r), false),
            IntOp::BitXor => (self.builder.ins().bxor(l, r), false),
            IntOp::BitOr => (self.builder.ins().bor(l, r), false),
            IntOp::LeftShift => (self.builder.ins().ishl(l, r), false),
            IntOp::RightShift => (self.builder.ins().sshr(l, r), false),
            IntOp::UnsignedRightShift => (self.builder.ins().ushr(l, r), true),
        };
        // `>>>` answers a `ToUint32` (`0..2^32-1`); the others a signed `i32`.
        let res = if unsigned {
            let wide = self.builder.ins().uextend(types::I64, res);
            crate::index_gate::number_from_index(&mut self.builder, wide)
        } else {
            self.builder.ins().fcvt_from_sint(types::F64, res)
        };
        // The result is an integer-valued f64 in `[-2^31, 2^32)`, so its bits
        // can never fall in the NaN-box tag-prefix space and `canon` would be
        // the identity — skip it rather than sit three cycles on the chain.
        let bits = self
            .builder
            .ins()
            .bitcast(types::I64, MemFlagsData::new(), res);
        let range = self.builder.ins().band(l_range, r_range);
        (bits, range)
    }

    /// Truncate an f64 toward zero to `i64` and report whether it is inside the
    /// conversion's range (`|x| < 2^63`). Outside it — and for `NaN`, whose
    /// compare is false — the saturating conversion's low 32 bits differ from
    /// `ToInt32`'s wrap-around, so the caller takes the helper instead.
    fn trunc_i32(&mut self, num: ClifValue) -> (ClifValue, ClifValue) {
        let magnitude = self.builder.ins().fabs(num);
        let bound = self.builder.ins().f64const(9223372036854775808.0);
        let in_range = self.builder.ins().fcmp(FloatCC::LessThan, magnitude, bound);
        let int = self.builder.ins().fcvt_to_sint_sat(types::I64, num);
        (int, in_range)
    }

    /// The bare float op for the `InlineBin::Arith` shapes.
    fn emit_arith(
        &mut self,
        op: BinaryOp,
        lhs: ClifValue,
        rhs: ClifValue,
    ) -> Result<ClifValue, Unsupported> {
        let res = match inline_binary(op) {
            Some(InlineBin::Arith(ArithOp::Add)) => self.builder.ins().fadd(lhs, rhs),
            Some(InlineBin::Arith(ArithOp::Sub)) => self.builder.ins().fsub(lhs, rhs),
            Some(InlineBin::Arith(ArithOp::Mul)) => self.builder.ins().fmul(lhs, rhs),
            Some(InlineBin::Arith(ArithOp::Div)) => self.builder.ins().fdiv(lhs, rhs),
            _ => return Err(Unsupported::Step("non-arith binary")),
        };
        Ok(res)
    }

    /// A binary update of the accumulator where the operand knownness is known
    /// at compile time (slice C). With BOTH operands known and an arithmetic
    /// op the whole thing stays in the f64 domain — the `Value`-bits form is
    /// deferred and no tag check, canonicalization, or branch is emitted. A
    /// comparison of two known Numbers yields a Boolean; anything else falls
    /// back to `emit_binary_known` (materializing the deferred operand first).
    fn emit_acc_binary(
        &mut self,
        op: BinaryOp,
        lhs: BinForm,
        rhs: BinForm,
        lhs_known: bool,
        rhs_known: bool,
    ) -> Result<(), Unsupported> {
        if lhs_known && rhs_known {
            match inline_binary(op) {
                Some(InlineBin::Arith(_)) => {
                    let l = self.bin_form_num(lhs);
                    let r = self.bin_form_num(rhs);
                    let res = self.emit_arith(op, l, r)?;
                    self.set_acc_num(res);
                }
                Some(InlineBin::Cmp(cc)) => {
                    let l = self.bin_form_num(lhs);
                    let r = self.bin_form_num(rhs);
                    let c = self.builder.ins().fcmp(cc, l, r);
                    let t = self.builder.ins().iconst(types::I64, self.true_bits);
                    let f = self.builder.ins().iconst(types::I64, self.false_bits);
                    let value = self.builder.ins().select(c, t, f);
                    self.set_acc_bits(value);
                }
                None | Some(InlineBin::Int(_)) => {
                    let l = self.bin_form_bits(lhs);
                    let r = self.bin_form_bits(rhs);
                    let res = self.emit_binary_known(op, l, r, true, true)?;
                    self.set_acc_bits(res);
                }
            }
            return Ok(());
        }
        let l = self.bin_form_bits(lhs);
        let r = self.bin_form_bits(rhs);
        let res = self.emit_binary_known(op, l, r, lhs_known, rhs_known)?;
        // At least one operand was unknown, so an arithmetic result is not
        // provably a Number.
        self.set_acc_bits(res);
        Ok(())
    }

    // ----- register body (LeafOp) lowering -----

    fn num_slot_var(&self, slot: usize) -> Option<Variable> {
        self.num_slots
            .iter()
            .find(|num| num.slot == slot)
            .map(|num| num.var)
    }

    /// Route B: seed the loop-carried Number register for `slot` from the frame
    /// (the compiler proved the slot holds a canonical Number here).
    fn seed_num_slot(&mut self, slot: usize) {
        let Some(var) = self.num_slot_var(slot) else {
            return;
        };
        let bits = self.load_slot(slot);
        let num = self.value_as_f64(bits);
        let is_num = self.is_number(bits);
        let zero = self.builder.ins().f64const(0.0);
        let sel = self.builder.ins().select(is_num, num, zero);
        self.builder.def_var(var, sel);
    }

    /// Route B: flush the loop-carried Number register for `slot` back to the
    /// frame as a canonical `Value::Number`.
    fn flush_num_slot(&mut self, slot: usize) {
        let Some(var) = self.num_slot_var(slot) else {
            return;
        };
        let num = self.builder.use_var(var);
        let bits = self
            .builder
            .ins()
            .bitcast(types::I64, MemFlagsData::new(), num);
        let value = self.canon(bits);
        self.store_slot(slot, value);
    }

    fn int_slot_var(&self, slot: usize) -> Option<Variable> {
        self.int_slots
            .iter()
            .find(|num| num.slot == slot)
            .map(|num| num.var)
    }

    /// Seed the int32 register for `slot` from the frame word (a Number the
    /// plan proved int32-valued).
    fn seed_int_slot(&mut self, slot: usize) {
        let Some(var) = self.int_slot_var(slot) else {
            return;
        };
        let bits = self.load_slot(slot);
        let num = self.value_as_f64(bits);
        let wide = self.builder.ins().fcvt_to_sint_sat(types::I64, num);
        let int = self.builder.ins().ireduce(types::I32, wide);
        self.builder.def_var(var, int);
    }

    /// Flush the int32 register for `slot` back to the frame as a canonical
    /// `Value::Number`.
    fn flush_int_slot(&mut self, slot: usize) {
        let Some(var) = self.int_slot_var(slot) else {
            return;
        };
        let int = self.builder.use_var(var);
        let wide = self.builder.ins().sextend(types::I64, int);
        let num = self.builder.ins().fcvt_from_sint(types::F64, wide);
        let bits = self
            .builder
            .ins()
            .bitcast(types::I64, MemFlagsData::new(), num);
        let value = self.canon(bits);
        self.store_slot(slot, value);
    }

    /// Slice B (Route A): `var = var fop acc`, the result re-canonicalized into
    /// the accumulator. Both operands are proven Numbers, so no tag check and
    /// no slow path are emitted.
    fn emit_num_slot_rmw(
        &mut self,
        op: BinaryOp,
        var: Variable,
        rhs: NumRhs,
    ) -> Result<(), Unsupported> {
        let left = self.builder.use_var(var);
        let right = match rhs {
            NumRhs::Acc => self.acc_f64(),
            NumRhs::Imm(imm) => self.builder.ins().f64const(imm),
            NumRhs::Counter => self.builder.use_var(self.counter_var),
            NumRhs::CounterImm { op, imm } => {
                let counter = self.builder.use_var(self.counter_var);
                let imm = self.builder.ins().f64const(imm);
                self.emit_arith(op, counter, imm)?
            }
            NumRhs::CounterImm2 {
                op1,
                imm1,
                op2,
                imm2,
            } => {
                let counter = self.builder.use_var(self.counter_var);
                let first = self.builder.ins().f64const(imm1);
                let mid = self.emit_arith(op1, counter, first)?;
                let second = self.builder.ins().f64const(imm2);
                self.emit_arith(op2, mid, second)?
            }
            NumRhs::Slot(slot) => {
                // A guard-proven Number slot (the LICM RHS hoist): its frame
                // word IS an f64 — no tag check, no canonicalization.
                let bits = self.load_slot(slot);
                self.value_as_f64(bits)
            }
        };
        let res = self.emit_arith(op, left, right)?;
        self.builder.def_var(var, res);
        self.set_acc_num(res);
        Ok(())
    }

    fn emit_leaf_op(
        &mut self,
        step: usize,
        op_index: usize,
        op: &LeafOp,
    ) -> Result<(), Unsupported> {
        match op {
            // A branch makes the register program a whole-body executor. The
            // JIT's per-step tier lowers register bodies as straight-line op
            // runs, so a branching program bails the body to the interpreter
            // (which now runs it as a program). The JIT is a consumer of the
            // bytecode, not a constraint on it.
            LeafOp::Jump(_) | LeafOp::JumpIfFalsy(_) => {
                return Err(Unsupported::Step("RunRegBody"));
            }
            LeafOp::LoadReg { slot, tdz } => {
                let bits = self.load_slot(*slot);
                if *tdz {
                    self.emit_tdz_check(bits)?;
                }
                self.set_acc_bits(bits);
            }
            LeafOp::LoadContext { depth, index } => {
                // Depth-0 capture-context read through the run cache. A
                // depth>0 read only appears in a whole-body leaf program,
                // which the interpreter runs itself (a `RunRegBody` loop
                // body's lowering keeps depth 0).
                if *depth != 0 {
                    return Err(Unsupported::Step("RunRegBody"));
                }
                let res = self.emit_context_slot_read(
                    VM_CTX_RUN_OFFSET,
                    true,
                    *index as usize,
                    Helper::LoadContext,
                )?;
                self.set_acc_bits(res);
            }
            LeafOp::LoadPerIter { index } => {
                // Depth-0 per-iteration read (the leaf's `lexical_env` is its
                // captured per-iteration env).
                let res = self.emit_context_slot_read(
                    VM_LEX_RUN_OFFSET,
                    false,
                    *index,
                    Helper::LoadPerIter,
                )?;
                self.set_acc_bits(res);
            }
            LeafOp::LoadCounter => {
                // Slice C: the counter already IS an f64 — no `Value`
                // canonicalization until a consumer needs the bits.
                let num = self.builder.use_var(self.counter_var);
                self.set_acc_num(num);
            }
            LeafOp::LoadConst(value) => {
                if let Some(n) = value.as_number() {
                    let num = self.builder.ins().f64const(n);
                    self.set_acc_num(num);
                } else {
                    let bits = self.const_bits(value, step, op_index, 0)?;
                    self.set_acc_bits(bits);
                }
            }
            LeafOp::BinReg { op, slot, tdz } => {
                let right = self.load_slot(*slot);
                if *tdz {
                    self.emit_tdz_check(right)?;
                }
                let left_known = self.acc_is_number;
                let left = self.acc_form();
                // The right operand is a frame slot, whose type is unknown
                // until the loop-carried analysis (slice B).
                self.emit_acc_binary(*op, left, BinForm::Bits(right), left_known, false)?;
            }
            LeafOp::BinContext { op, depth, index } => {
                // `acc = acc op context[index]` (the fused `LoadContext` +
                // binary — the register executor's evaluation order).
                if *depth != 0 {
                    return Err(Unsupported::Step("RunRegBody"));
                }
                let right = self.emit_context_slot_read(
                    VM_CTX_RUN_OFFSET,
                    true,
                    *index as usize,
                    Helper::LoadContext,
                )?;
                let left_known = self.acc_is_number;
                let left = self.acc_form();
                self.emit_acc_binary(*op, left, BinForm::Bits(right), left_known, false)?;
            }
            LeafOp::BinPerIter { op, index } => {
                // `acc = acc op per-iteration[index]` (depth 0).
                let right = self.emit_context_slot_read(
                    VM_LEX_RUN_OFFSET,
                    false,
                    *index,
                    Helper::LoadPerIter,
                )?;
                let left_known = self.acc_is_number;
                let left = self.acc_form();
                self.emit_acc_binary(*op, left, BinForm::Bits(right), left_known, false)?;
            }
            LeafOp::BinCtxReg {
                op,
                depth,
                index,
                slot,
                tdz,
            } => {
                // `acc = context[index] op frame[slot]` (captured left,
                // frame-slot right — the step path's evaluation order).
                if *depth != 0 {
                    return Err(Unsupported::Step("RunRegBody"));
                }
                let left = self.emit_context_slot_read(
                    VM_CTX_RUN_OFFSET,
                    true,
                    *index,
                    Helper::LoadContext,
                )?;
                let right = self.load_slot(*slot);
                if *tdz {
                    self.emit_tdz_check(right)?;
                }
                self.emit_acc_binary(*op, BinForm::Bits(left), BinForm::Bits(right), false, false)?;
            }
            LeafOp::BinImm { op, imm } => {
                let left_known = self.acc_is_number;
                let left = self.acc_form();
                let right = BinForm::Num(self.builder.ins().f64const(*imm));
                self.emit_acc_binary(*op, left, right, left_known, true)?;
            }
            LeafOp::BinConst { op, value } => {
                let left_known = self.acc_is_number;
                let left = self.acc_form();
                let (right, right_known) = if let Some(n) = value.as_number() {
                    (BinForm::Num(self.builder.ins().f64const(n)), true)
                } else {
                    (
                        BinForm::Bits(self.const_bits(value, step, op_index, 0)?),
                        false,
                    )
                };
                self.emit_acc_binary(*op, left, right, left_known, right_known)?;
            }
            LeafOp::BinImmLocal { op, slot, tdz, imm } => {
                let left = self.load_slot(*slot);
                if *tdz {
                    self.emit_tdz_check(left)?;
                }
                let right = BinForm::Num(self.builder.ins().f64const(*imm));
                self.emit_acc_binary(*op, BinForm::Bits(left), right, false, true)?;
            }
            LeafOp::BinAccPop { op } => {
                let left = self.pop();
                let right_known = self.acc_is_number;
                let right = self.acc_form();
                self.emit_acc_binary(*op, BinForm::Bits(left), right, false, right_known)?;
            }
            LeafOp::UpdateAcc { op } => {
                // acc = ToNumeric(acc) ± 1 (`o.x++`'s update half): the
                // number case is the inline f64 add (mirrors `emit_update`),
                // anything else falls to the general `UpdateValueSlow`. A
                // Number input always yields a Number.
                let delta = if matches!(op, syntax::ast::UpdateOp::Increment) {
                    1.0
                } else {
                    -1.0
                };
                if self.acc_is_number {
                    let num = self.acc_f64();
                    let delta_c = self.builder.ins().f64const(delta);
                    let new_num = self.builder.ins().fadd(num, delta_c);
                    self.set_acc_num(new_num);
                } else {
                    let old = self.builder.use_var(self.acc_var);
                    let is_num = self.is_number(old);
                    let num = self.value_as_f64(old);
                    let delta_c = self.builder.ins().f64const(delta);
                    let new_num = self.builder.ins().fadd(num, delta_c);
                    let new_bits =
                        self.builder
                            .ins()
                            .bitcast(types::I64, MemFlagsData::new(), new_num);
                    let new_fast = self.canon(new_bits);
                    let new_var = self.builder.declare_var(types::I64);
                    self.builder.def_var(new_var, new_fast);
                    let merge = self.builder.create_block();
                    let slow = self.builder.create_block();
                    self.builder.ins().brif(is_num, merge, &[], slow, &[]);
                    self.builder.switch_to_block(slow);
                    let inc_imm = self.builder.ins().iconst(types::I64, *op as i64);
                    let new_slow =
                        self.call_slow(self.sig_update, Helper::UpdateValueSlow, &[inc_imm, old])?;
                    self.builder.def_var(new_var, new_slow);
                    self.builder.ins().jump(merge, &[]);
                    self.builder.seal_block(merge);
                    self.builder.switch_to_block(merge);
                    let new_value = self.builder.use_var(new_var);
                    self.set_acc_bits(new_value);
                }
            }
            LeafOp::UpdateReg { slot, tdz, op } => {
                // frame[slot] = ToNumeric(frame[slot]) ± 1 (a
                // statement-position local update — the result is
                // discarded, so no push): the number case is the inline
                // f64 add (mirrors `emit_update`), anything else falls to
                // the general `UpdateValueSlow`.
                let old = self.load_slot(*slot);
                if *tdz {
                    self.emit_tdz_check(old)?;
                }
                let is_num = self.is_number(old);
                let num = self.value_as_f64(old);
                let delta = if matches!(op, syntax::ast::UpdateOp::Increment) {
                    1.0
                } else {
                    -1.0
                };
                let delta_c = self.builder.ins().f64const(delta);
                let new_num = self.builder.ins().fadd(num, delta_c);
                let new_bits = self
                    .builder
                    .ins()
                    .bitcast(types::I64, MemFlagsData::new(), new_num);
                let new_fast = self.canon(new_bits);
                let new_var = self.builder.declare_var(types::I64);
                self.builder.def_var(new_var, new_fast);
                let merge = self.builder.create_block();
                let slow = self.builder.create_block();
                self.builder.ins().brif(is_num, merge, &[], slow, &[]);
                self.builder.switch_to_block(slow);
                let inc_imm = self.builder.ins().iconst(types::I64, *op as i64);
                let new_slow =
                    self.call_slow(self.sig_update, Helper::UpdateValueSlow, &[inc_imm, old])?;
                self.builder.def_var(new_var, new_slow);
                self.builder.ins().jump(merge, &[]);
                self.builder.seal_block(merge);
                self.builder.switch_to_block(merge);
                let new_value = self.builder.use_var(new_var);
                self.store_slot(*slot, new_value);
            }
            LeafOp::BinLeftReg { op, slot } => {
                let left = self.load_slot(*slot);
                let right_known = self.acc_is_number;
                let right = self.acc_form();
                self.emit_acc_binary(*op, BinForm::Bits(left), right, false, right_known)?;
            }
            LeafOp::BinStoreReg { op, slot } => {
                // The fused tail of a slot-left binary stored back into the
                // SAME slot (`[BinLeftReg, StoreReg]`): combine the slot with
                // the accumulator and write the result back, one op.
                let left = self.load_slot(*slot);
                let right_known = self.acc_is_number;
                let right = self.acc_form();
                let l = self.bin_form_bits(BinForm::Bits(left));
                let r = self.bin_form_bits(right);
                let res = self.emit_binary_known(*op, l, r, false, right_known)?;
                self.store_slot(*slot, res);
                self.set_acc_bits(res);
            }
            // The 1-unit append fast path, inlined. When the
            // builder is active for `slot` and its cached operand matches the
            // accumulator (a loop-invariant `s += x`), append the cached code
            // unit straight into the builder's buffer; otherwise the helper
            // (which decodes, caches, or runs the exact generic add).
            LeafOp::BuilderAppend { slot } => {
                let right = self.acc_bits();
                let slot_imm = self.builder.ins().iconst(types::I64, *slot as i64);
                let vm = self.vm_ptr();
                let has_vm = self.builder.ins().icmp_imm_u(IntCC::NotEqual, vm, 0);
                let has_vm = self.bint(has_vm);

                let res_var = self.builder.declare_var(types::I64);
                let merge = self.builder.create_block();
                let slow = self.builder.create_block();
                let check = self.builder.create_block();
                let fast = self.builder.create_block();
                let store = self.builder.create_block();

                self.builder.ins().brif(has_vm, check, &[], slow, &[]);

                let builder = VM_BUILDER_OFFSET;
                let buf_off = builder + BUILDER_BUF_OFFSET;
                let len_off = (builder + BUILDER_LEN_OFFSET) as i32;
                let cap_off = (builder + BUILDER_CAP_OFFSET) as i32;

                // check: active builder + matching cached 1-unit operand.
                self.builder.switch_to_block(check);
                let owner = self.builder.ins().load(
                    types::I64,
                    MemFlagsData::new(),
                    vm,
                    Offset32::new((builder + BUILDER_OWNER_OFFSET) as i32),
                );
                let owner_ok = self.builder.ins().icmp(IntCC::Equal, owner, slot_imm);
                let enabled = self.builder.ins().load(
                    types::I8,
                    MemFlagsData::new(),
                    vm,
                    Offset32::new((builder + BUILDER_ENABLED_OFFSET) as i32),
                );
                let enabled_ok = self.builder.ins().icmp_imm_u(IntCC::NotEqual, enabled, 0);
                let rhs_ok = self.builder.ins().load(
                    types::I8,
                    MemFlagsData::new(),
                    vm,
                    Offset32::new((builder + BUILDER_RHS_OK_OFFSET) as i32),
                );
                let rhs_ok = self.builder.ins().icmp_imm_u(IntCC::NotEqual, rhs_ok, 0);
                let rhs_bits = self.builder.ins().load(
                    types::I64,
                    MemFlagsData::new(),
                    vm,
                    Offset32::new((builder + BUILDER_RHS_BITS_OFFSET) as i32),
                );
                let rhs_match = self.builder.ins().icmp(IntCC::Equal, rhs_bits, right);
                let mut cond = self.builder.ins().band(owner_ok, enabled_ok);
                cond = self.builder.ins().band(cond, rhs_ok);
                cond = self.builder.ins().band(cond, rhs_match);
                let cond = self.bint(cond);
                self.builder.ins().brif(cond, fast, &[], slow, &[]);

                // fast: capacity check.
                self.builder.switch_to_block(fast);
                let len = self.builder.ins().load(
                    types::I64,
                    MemFlagsData::new(),
                    vm,
                    Offset32::new(len_off),
                );
                let cap = self.builder.ins().load(
                    types::I64,
                    MemFlagsData::new(),
                    vm,
                    Offset32::new(cap_off),
                );
                let has_cap = self.builder.ins().icmp(IntCC::UnsignedLessThan, len, cap);
                let has_cap = self.bint(has_cap);
                self.builder.ins().brif(has_cap, store, &[], slow, &[]);

                // store: units[len] = cached unit; len += 1.
                self.builder.switch_to_block(store);
                let ptr = self.builder.ins().load(
                    types::I64,
                    MemFlagsData::new(),
                    vm,
                    Offset32::new(buf_off as i32),
                );
                let unit = self.builder.ins().load(
                    types::I16,
                    MemFlagsData::new(),
                    vm,
                    Offset32::new((builder + BUILDER_RHS_UNIT_OFFSET) as i32),
                );
                let two = self.builder.ins().iconst(types::I64, 2);
                let byte_off = self.builder.ins().imul(len, two);
                let dest = self.builder.ins().iadd(ptr, byte_off);
                self.builder.ins().store(MemFlagsData::new(), unit, dest, 0);
                let one = self.builder.ins().iconst(types::I64, 1);
                let new_len = self.builder.ins().iadd(len, one);
                self.builder
                    .ins()
                    .store(MemFlagsData::new(), new_len, vm, Offset32::new(len_off));
                self.builder.def_var(res_var, right);
                self.builder.ins().jump(merge, &[]);

                // slow: the helper decodes, caches, or runs the generic add.
                self.builder.switch_to_block(slow);
                let res =
                    self.call_slow(self.sig_get_name, Helper::BuilderAppend, &[slot_imm, right])?;
                self.builder.def_var(res_var, res);
                self.builder.ins().jump(merge, &[]);

                self.builder.seal_block(check);
                self.builder.seal_block(fast);
                self.builder.seal_block(store);
                self.builder.seal_block(slow);
                self.builder.seal_block(merge);
                self.builder.switch_to_block(merge);
                let merged = self.builder.use_var(res_var);
                self.set_acc_bits(merged);
            }
            // The in-loop `s.length` of a planned append loop: the builder
            // owning `slot` serves its live cursor length (the frame slot still
            // holds the unmaterialized seed); the helper falls back to the exact
            // `slot.length` when the builder is not owning it.
            LeafOp::BuilderLength { slot } => {
                let slot_imm = self.builder.ins().iconst(types::I64, *slot as i64);
                let len = self.call_slow(self.sig_bool, Helper::BuilderLength, &[slot_imm])?;
                self.set_acc_bits(len);
            }
            LeafOp::BinStoreNum { op, rhs, slot } => {
                // Route B: the loop-carried Number slot lives in an f64
                // register; the compiler proved both operands Number.
                if let Some(var) = self.num_slot_var(*slot) {
                    self.emit_num_slot_rmw(*op, var, *rhs)?;
                } else {
                    return Err(Unsupported::Step("BinStoreNum without a plan"));
                }
            }
            LeafOp::BinStoreInt {
                op,
                rhs,
                slot,
                mask,
            } => {
                // Route B (int32): the carried slot lives in an i32 register. A
                // proven rhs runs as a wrapping i32 op (exactly the spec's
                // `ToInt32`); the unproven `CounterChecked` guards the counter's
                // conversion and computes the f64 op + `ToInt32` exactly outside
                // the guard.
                let Some(var) = self.int_slot_var(*slot) else {
                    return Err(Unsupported::Step("BinStoreInt without a plan"));
                };
                let left = self.builder.use_var(var);
                let res_var = self.builder.declare_var(types::I32);
                let checked = matches!(rhs, IntRhs::CounterChecked);
                let (fast_block, slow_block, merge_block) = if checked {
                    let fast = self.builder.create_block();
                    let slow = self.builder.create_block();
                    let merge = self.builder.create_block();
                    // `|counter| < 2^52` keeps `f64(slot) op counter` exact, so
                    // the wrapping i32 op is `ToInt32`; outside it the slow
                    // block computes the spec's f64 op then `ToInt32`.
                    let counter = self.builder.use_var(self.counter_var);
                    let abs = self.builder.ins().fabs(counter);
                    let bound = self.builder.ins().f64const(4503599627370496.0);
                    let ok = self.builder.ins().fcmp(FloatCC::LessThan, abs, bound);
                    self.builder.ins().brif(ok, fast, &[], slow, &[]);
                    self.builder.switch_to_block(fast);
                    (Some(fast), Some(slow), Some(merge))
                } else {
                    (None, None, None)
                };
                let right = match rhs {
                    IntRhs::Imm(i) => self.builder.ins().iconst(types::I32, *i as i64),
                    IntRhs::Counter | IntRhs::CounterChecked => {
                        // The counter is in int32 range by the plan's proof (or,
                        // for `Checked`, by the guard just emitted).
                        let counter = self.builder.use_var(self.counter_var);
                        let wide = self.builder.ins().fcvt_to_sint_sat(types::I64, counter);
                        self.builder.ins().ireduce(types::I32, wide)
                    }
                    IntRhs::CounterBit { op: bit, imm } => {
                        let counter = self.builder.use_var(self.counter_var);
                        let wide = self.builder.ins().fcvt_to_sint_sat(types::I64, counter);
                        let c = self.builder.ins().ireduce(types::I32, wide);
                        let m = self.builder.ins().iconst(types::I32, *imm as i64);
                        match bit {
                            BinaryOp::BitAnd => self.builder.ins().band(c, m),
                            BinaryOp::BitXor => self.builder.ins().bxor(c, m),
                            BinaryOp::BitOr => self.builder.ins().bor(c, m),
                            BinaryOp::LeftShift => self.builder.ins().ishl(c, m),
                            BinaryOp::RightShift => self.builder.ins().sshr(c, m),
                            BinaryOp::UnsignedRightShift => self.builder.ins().ushr(c, m),
                            _ => return Err(Unsupported::Step("non-bitwise CounterBit")),
                        }
                    }
                    IntRhs::Acc => {
                        // A2: the leading ops left the right operand in the
                        // accumulator (a canonical Number, proven `Int` at plan
                        // time); convert it to the i32 register.
                        let num = self.acc_f64();
                        let wide = self.builder.ins().fcvt_to_sint_sat(types::I64, num);
                        self.builder.ins().ireduce(types::I32, wide)
                    }
                };
                let wrapped = match op {
                    BinaryOp::Add => self.builder.ins().iadd(left, right),
                    BinaryOp::Sub => self.builder.ins().isub(left, right),
                    BinaryOp::Mul => self.builder.ins().imul(left, right),
                    _ => return Err(Unsupported::Step("non-int BinStoreInt")),
                };
                let masked = if *mask == -1 {
                    wrapped
                } else {
                    let m = self.builder.ins().iconst(types::I32, *mask as i64);
                    self.builder.ins().band(wrapped, m)
                };
                let res = if let (Some(fast), Some(slow), Some(merge)) =
                    (fast_block, slow_block, merge_block)
                {
                    self.builder.def_var(res_var, masked);
                    self.builder.ins().jump(merge, &[]);
                    self.builder.seal_block(fast);
                    // The exact `ToInt32(f64(slot) op counter) & mask`.
                    self.builder.switch_to_block(slow);
                    let left_f = self.builder.ins().fcvt_from_sint(types::F64, left);
                    let counter = self.builder.use_var(self.counter_var);
                    let combined = match op {
                        BinaryOp::Add => self.builder.ins().fadd(left_f, counter),
                        BinaryOp::Sub => self.builder.ins().fsub(left_f, counter),
                        BinaryOp::Mul => self.builder.ins().fmul(left_f, counter),
                        _ => return Err(Unsupported::Step("non-int BinStoreInt")),
                    };
                    let combined_bits =
                        self.builder
                            .ins()
                            .bitcast(types::I64, MemFlagsData::new(), combined);
                    let combined_val = self.canon(combined_bits);
                    let zero_bits = self
                        .builder
                        .ins()
                        .iconst(types::I64, Value::Number(0.0).bits() as i64);
                    let to_int = self.emit_binary_known(
                        BinaryOp::BitOr,
                        combined_val,
                        zero_bits,
                        false,
                        true,
                    )?;
                    let to_int_f =
                        self.builder
                            .ins()
                            .bitcast(types::F64, MemFlagsData::new(), to_int);
                    let wide = self.builder.ins().fcvt_to_sint_sat(types::I64, to_int_f);
                    let ti = self.builder.ins().ireduce(types::I32, wide);
                    let slow_res = if *mask == -1 {
                        ti
                    } else {
                        let m = self.builder.ins().iconst(types::I32, *mask as i64);
                        self.builder.ins().band(ti, m)
                    };
                    self.builder.def_var(res_var, slow_res);
                    self.builder.ins().jump(merge, &[]);
                    self.builder.seal_block(slow);
                    self.builder.seal_block(merge);
                    self.builder.switch_to_block(merge);
                    self.builder.use_var(res_var)
                } else {
                    masked
                };
                self.builder.def_var(var, res);
                // acc = the result as a deferred Number (materialized only if
                // consumed); the source value is an integer Number.
                let wide = self.builder.ins().sextend(types::I64, res);
                let res_f = self.builder.ins().fcvt_from_sint(types::F64, wide);
                self.set_acc_num(res_f);
            }
            LeafOp::StoreReg { slot, tdz } => {
                if *tdz {
                    let current = self.load_slot(*slot);
                    self.emit_tdz_check(current)?;
                }
                let value = self.acc_bits();
                self.store_slot(*slot, value);
            }
            LeafOp::StoreMemberName { name, value } => {
                // The object is the accumulator, the value a register/const
                // operand: the shared inline validated store (see
                // `emit_validated_member_store`).
                let object = self.acc_bits();
                let value = self.leaf_operand(step, op_index, 1, value)?;
                self.emit_validated_member_store(object, value, *name)?;
            }
            LeafOp::StoreMemberNameLocal { object_slot, name } => {
                // The object is the frame slot (read at store time), the
                // value the accumulator: the shared inline validated store
                // (see `emit_validated_member_store`).
                let object = self.load_slot(*object_slot);
                let value = self.acc_bits();
                self.emit_validated_member_store(object, value, *name)?;
            }
            LeafOp::CompoundMemberNameLocal {
                object_slot,
                name,
                op,
                rhs,
            } => {
                // The read, the combine, and the store the three register ops
                // this collapses perform, in that order: the receiver is
                // captured once, before the read (the step path captured the
                // reference before the RHS evaluated).
                let object = self.load_slot(*object_slot);
                let old = self.emit_member_cell_read(object, *name)?;
                let (right, right_known) = match rhs {
                    RegOperand::Const(value) => match value.as_number() {
                        Some(n) => (BinForm::Num(self.builder.ins().f64const(n)), true),
                        None => (
                            BinForm::Bits(self.const_bits(value, step, op_index, 7)?),
                            false,
                        ),
                    },
                    rhs => (
                        BinForm::Bits(self.leaf_operand(step, op_index, 7, rhs)?),
                        false,
                    ),
                };
                self.emit_acc_binary(*op, BinForm::Bits(old), right, false, right_known)?;
                let value = self.acc_bits();
                self.emit_validated_member_store(object, value, *name)?;
            }
            LeafOp::StoreMemberComputed { key, value } => {
                let object = self.acc_bits();
                let key = self.leaf_operand(step, op_index, 3, key)?;
                let value = self.leaf_operand(step, op_index, 4, value)?;
                self.emit_computed_store(object, key, value)?;
            }
            LeafOp::StoreMemberComputedSlot {
                object_slot,
                key,
                value,
            } => {
                // The fused object-load + computed store: the object is the
                // frame slot (read at store time), the key and value direct
                // operands. Same store tail as `StoreMemberComputed`.
                let object = self.load_slot(*object_slot);
                let key = self.leaf_operand(step, op_index, 3, key)?;
                let value = self.leaf_operand(step, op_index, 4, value)?;
                self.emit_computed_store(object, key, value)?;
            }
            LeafOp::StoreMemberComputedLocal { object_slot, key } => {
                // The object is the frame slot (read at store time — the
                // late-read contract), the key a `Reg`/`Const` operand, the
                // value the accumulator. Same gates as `StoreMemberComputed`.
                let object = self.load_slot(*object_slot);
                let key = self.leaf_operand(step, op_index, 5, key)?;
                let value = self.acc_bits();
                self.emit_computed_store(object, key, value)?;
            }
            LeafOp::CompoundMemberComputedLocal {
                object_slot,
                key,
                op,
                rhs,
            } => {
                // One slow call: the helper converts the key once, reads the
                // old value, applies the compound to the RHS, and stores
                // through the same key. The key and the RHS are pure
                // operands (loaded here — stable across the helper's read).
                let object = self.load_slot(*object_slot);
                let key = self.leaf_operand(step, op_index, 6, key)?;
                let value = self.leaf_operand(step, op_index, 5, rhs)?;
                let op = self.builder.ins().iconst(types::I64, *op as i64);
                let _res = self.call_slow(
                    self.sig_rmw,
                    Helper::RmwCompoundComputed,
                    &[object, key, value, op],
                )?;
            }
            LeafOp::UpdateMemberComputedLocal {
                object_slot,
                key,
                op,
            } => {
                // One slow call: the helper converts the key once, applies
                // the ToNumeric update, and stores through the same key.
                let object = self.load_slot(*object_slot);
                let key = self.leaf_operand(step, op_index, 5, key)?;
                let op = self.builder.ins().iconst(types::I64, *op as i64);
                let _res = self.call_slow(
                    self.sig_set_comp,
                    Helper::RmwUpdateComputed,
                    &[object, key, op],
                )?;
            }
            LeafOp::GetMemberName { name } => {
                let object = self.acc_bits();
                let value = self.emit_member_read_chained(object, *name)?;
                self.set_acc_bits(value);
            }
            LeafOp::GetMemberComputed { key } => {
                let object = self.acc_bits();
                let key = self.leaf_operand(step, op_index, 2, key)?;
                let res = self.emit_element_read(object, key)?;
                self.set_acc_bits(res);
            }
            LeafOp::GetMemberNameLocal {
                object_slot,
                tdz,
                name,
            } => {
                let object = self.load_slot(*object_slot);
                if *tdz {
                    self.emit_tdz_check(object)?;
                }
                let value = self.emit_member_read_chained(object, *name)?;
                self.set_acc_bits(value);
            }
            LeafOp::GetMemberComputedLocal {
                object_slot,
                tdz,
                key,
            } => {
                let object = self.load_slot(*object_slot);
                if *tdz {
                    self.emit_tdz_check(object)?;
                }
                let key = self.leaf_operand(step, op_index, 2, key)?;
                let res = self.emit_element_read(object, key)?;
                self.set_acc_bits(res);
            }
            LeafOp::PushAcc => {
                // The register executor pushes the accumulator (Cut 35 slice
                // 10 spill) — NOT the loop counter (that is `Step::PushAcc`,
                // which lowers to `LoadCounter` instead).
                let bits = self.acc_bits();
                self.push(bits);
            }
            LeafOp::PushReg { slot, tdz } => {
                // The register lane's argument materialization: the frame
                // slot lands on the value stack without touching the
                // accumulator (a live accumulator value under the argument
                // list survives).
                let bits = self.load_slot(*slot);
                if *tdz {
                    self.emit_tdz_check(bits)?;
                }
                self.push(bits);
            }
            LeafOp::CallFastSlot {
                callee_slot,
                argc,
                span: _,
            } => {
                // `Step::CallFastSlot`'s lowering, minus the fall-through: the
                // call's continuation is the NEXT OP of this register run, not
                // the next step, so `emit_call` leaves the builder on its
                // merge block (sp restored to the region under the arguments,
                // the result pushed) and the run keeps emitting.
                let sp = self.builder.use_var(self.sp_var);
                let args_ptr = self.builder.ins().iadd_imm_s(sp, -((*argc as i64) * 8));
                let callee = self.load_slot(*callee_slot);
                let this = self.builder.ins().iconst(types::I64, self.undef_bits);
                let argc_imm = self.builder.ins().iconst(types::I64, i64::from(*argc));
                self.emit_call(
                    step, callee, this, args_ptr, argc_imm, args_ptr, false, false,
                )?;
                let result = self.pop();
                self.set_acc_bits(result);
            }
            LeafOp::CallFast {
                argc,
                direct_eval,
                span: _,
            } => {
                // The stack form: `[this, callee, a1..aN]` under the sp, the
                // same region `Step::CallFast` lowers, with the continuation
                // rule above.
                let sp = self.builder.use_var(self.sp_var);
                let args_ptr = self.builder.ins().iadd_imm_s(sp, -((*argc as i64) * 8));
                let callee_ptr = self.builder.ins().iadd_imm_s(sp, -((*argc as i64 + 1) * 8));
                let this_ptr = self.builder.ins().iadd_imm_s(sp, -((*argc as i64 + 2) * 8));
                let callee = self.builder.ins().load(
                    types::I64,
                    MemFlagsData::new(),
                    callee_ptr,
                    Offset32::new(0),
                );
                let this = self.builder.ins().load(
                    types::I64,
                    MemFlagsData::new(),
                    this_ptr,
                    Offset32::new(0),
                );
                let argc_imm = self.builder.ins().iconst(types::I64, i64::from(*argc));
                self.emit_call(
                    step,
                    callee,
                    this,
                    args_ptr,
                    argc_imm,
                    this_ptr,
                    *direct_eval,
                    false,
                )?;
                let result = self.pop();
                self.set_acc_bits(result);
            }
            LeafOp::CallFastIdent {
                name,
                argc,
                env_constant: _,
                span: _,
            } => {
                // The environment-callee form: `[..., a1..aN]` with the callee
                // from the same inline read `Step::CallFastIdent` compiles to
                // (`emit_ident_read` — the warmed global cell, else the env
                // walk) and `undefined` as the receiver, with the register
                // run's continuation rule.
                let sp = self.builder.use_var(self.sp_var);
                let args_ptr = self.builder.ins().iadd_imm_s(sp, -((*argc as i64) * 8));
                let callee = self.emit_ident_read(*name)?;
                let this = self.builder.ins().iconst(types::I64, self.undef_bits);
                let argc_imm = self.builder.ins().iconst(types::I64, i64::from(*argc));
                self.emit_call(
                    step, callee, this, args_ptr, argc_imm, args_ptr, false, false,
                )?;
                let result = self.pop();
                self.set_acc_bits(result);
            }
            LeafOp::BinRemConst { divisor } => {
                // A proven-integral `% <const>`: the spec's `fmod` is the
                // truncated integer remainder, so an `srem` is exact for
                // `|acc| < 2^63`. One range guard stands in for the generic
                // `%` lowering's per-operand integrality AND range checks; a
                // value outside the conversion's domain falls to the exact
                // `binary_slow`.
                let lhs = self.acc_bits();
                let num = self.value_as_f64(lhs);
                let abs = self.builder.ins().fabs(num);
                let bound = self.builder.ins().f64const(9223372036854775808.0);
                let in_range = self.builder.ins().fcmp(FloatCC::LessThan, abs, bound);
                let res_var = self.builder.declare_var(types::I64);
                let merge = self.builder.create_block();
                let fast = self.builder.create_block();
                let slow = self.builder.create_block();
                self.builder.ins().brif(in_range, fast, &[], slow, &[]);
                self.builder.switch_to_block(fast);
                let l = self.builder.ins().fcvt_to_sint_sat(types::I64, num);
                let r = self.builder.ins().iconst(types::I64, i64::from(*divisor));
                let rem = self.builder.ins().srem(l, r);
                let rem_f = self.builder.ins().fcvt_from_sint(types::F64, rem);
                let bits = self
                    .builder
                    .ins()
                    .bitcast(types::I64, MemFlagsData::new(), rem_f);
                let fast_res = self.canon(bits);
                self.builder.def_var(res_var, fast_res);
                self.builder.ins().jump(merge, &[]);
                self.builder.switch_to_block(slow);
                let op_imm = self.builder.ins().iconst(types::I64, BinaryOp::Rem as i64);
                let rhs_bits = self
                    .builder
                    .ins()
                    .iconst(types::I64, Value::Number(f64::from(*divisor)).bits() as i64);
                let slow_res = self.call_slow(
                    self.sig_binary,
                    Helper::BinarySlow,
                    &[op_imm, lhs, rhs_bits],
                )?;
                self.builder.def_var(res_var, slow_res);
                self.builder.ins().jump(merge, &[]);
                self.builder.seal_block(fast);
                self.builder.seal_block(slow);
                self.builder.seal_block(merge);
                self.builder.switch_to_block(merge);
                let merged = self.builder.use_var(res_var);
                self.set_acc_bits(merged);
            }
            LeafOp::ReturnAcc => {
                let value = self.acc_bits();
                self.builder.ins().return_(&[value]);
            }
        }
        Ok(())
    }

    /// The shared computed-member store tail (the register `StoreMemberComputed`
    /// and `StoreMemberComputedLocal` ops): the inline dense-array append gate
    /// (shared with the step path, gap-close M1 C), then the machine
    /// typed-array store (gap-close M5c), then the in-place dense overwrite
    /// (G20); the remaining path is the full `SetMemberComputed` slow call (the
    /// register executor discards the store's result, so no push/merge value).
    /// `object`/`key`/`value` are already materialized values.
    fn emit_computed_store(
        &mut self,
        object: ClifValue,
        key: ClifValue,
        value: ClifValue,
    ) -> Result<(), Unsupported> {
        let ta_gate = self.builder.create_block();
        let overwrite = self.builder.create_block();
        let slow = self.builder.create_block();
        let merge = self.builder.create_block();
        self.emit_dense_array_append_inline(object, key, value, ta_gate, merge)?;
        self.builder.switch_to_block(ta_gate);
        self.emit_typed_array_store_inline(object, key, value, overwrite, merge)?;
        self.builder.switch_to_block(overwrite);
        self.emit_dense_element_store_into(object, key, value, slow, merge)?;
        self.builder.switch_to_block(slow);
        self.call_slow(
            self.sig_set_comp,
            Helper::SetMemberComputed,
            &[object, key, value],
        )?;
        self.builder.ins().jump(merge, &[]);
        self.builder.seal_block(slow);
        self.builder.switch_to_block(merge);
        Ok(())
    }

    /// Load a `RegOperand` (a member op's key/value): a frame slot (with its
    /// `tdz` check), a constant, or the loop counter. `step`/`op_index`
    /// locate the register op in the running body and `field` the
    /// const-bearing field, for the heap-constant fallback (Cut 54).
    fn leaf_operand(
        &mut self,
        step: usize,
        op_index: usize,
        field: u64,
        operand: &RegOperand,
    ) -> Result<ClifValue, Unsupported> {
        match operand {
            RegOperand::Reg { slot, tdz } => {
                let bits = self.load_slot(*slot);
                if *tdz {
                    self.emit_tdz_check(bits)?;
                }
                Ok(bits)
            }
            RegOperand::Const(value) => self.const_bits(value, step, op_index, field),
            RegOperand::Counter => Ok(self.counter_bits()),
            RegOperand::PostInc { slot, tdz, op } => {
                // A post-increment key: read the slot, write the update back,
                // yield the old value — the same fast/slow shape as
                // `emit_update` (the f64 add inlines; a non-number falls to
                // `UpdateValueSlow`). The write-back lands before the store
                // machinery runs, matching the interpreter's load ordering.
                let old = self.load_slot(*slot);
                if *tdz {
                    self.emit_tdz_check(old)?;
                }
                let is_num = self.is_number(old);
                let num = self.value_as_f64(old);
                let delta = if matches!(op, UpdateOp::Increment) {
                    1.0
                } else {
                    -1.0
                };
                let delta_c = self.builder.ins().f64const(delta);
                let new_num = self.builder.ins().fadd(num, delta_c);
                let new_bits = self
                    .builder
                    .ins()
                    .bitcast(types::I64, MemFlagsData::new(), new_num);
                let new_fast = self.canon(new_bits);
                let new_var = self.builder.declare_var(types::I64);
                self.builder.def_var(new_var, new_fast);
                let merge = self.builder.create_block();
                let slow = self.builder.create_block();
                self.builder.ins().brif(is_num, merge, &[], slow, &[]);
                self.builder.switch_to_block(slow);
                let inc_imm = self.builder.ins().iconst(types::I64, *op as i64);
                let new_slow =
                    self.call_slow(self.sig_update, Helper::UpdateValueSlow, &[inc_imm, old])?;
                self.builder.def_var(new_var, new_slow);
                self.builder.ins().jump(merge, &[]);
                self.builder.seal_block(merge);
                self.builder.switch_to_block(merge);
                let new_value = self.builder.use_var(new_var);
                self.store_slot(*slot, new_value);
                Ok(old)
            }
            RegOperand::Ctx { depth, index } => {
                // A captured binding as a member key/value: the depth-0 context
                // read through the run cache. A depth>0 operand only appears
                // in a whole-body leaf program, which the interpreter runs
                // itself (a `RunRegBody` loop body's lowering keeps depth 0).
                if *depth != 0 {
                    return Err(Unsupported::Leaf("outer context operand"));
                }
                self.emit_context_slot_read(
                    VM_CTX_RUN_OFFSET,
                    true,
                    *index as usize,
                    Helper::LoadContext,
                )
            }
            RegOperand::PerIter { index } => {
                // A captured for-head binding as a member key/value.
                self.emit_context_slot_read(VM_LEX_RUN_OFFSET, false, *index, Helper::LoadPerIter)
            }
            RegOperand::Acc => Ok(self.acc_bits()),
            RegOperand::Spilled => Err(Unsupported::Leaf("member operand shape")),
        }
    }

    /// Inline a constant's bits when it is a non-heap value, else read it
    /// back from the running body's register op at `(step, op_index)` via the
    /// `load_const` helper (`field` selects the const-bearing field). The
    /// compiled body holds the strong ref, mirroring the register executor's
    /// `RegOperand::Const(value) => Ok(*value)`.
    fn const_bits(
        &mut self,
        value: &Value,
        step: usize,
        op_index: usize,
        field: u64,
    ) -> Result<ClifValue, Unsupported> {
        match self.const_value(value) {
            Ok(bits) => Ok(bits),
            Err(_) => {
                let step_imm = self.builder.ins().iconst(types::I64, step as i64);
                let op_imm = self.builder.ins().iconst(types::I64, op_index as i64);
                let field_imm = self.builder.ins().iconst(types::I64, field as i64);
                self.call_slow(
                    self.sig_set_name,
                    Helper::LoadConst,
                    &[step_imm, op_imm, field_imm],
                )
            }
        }
    }
}

#[cfg(test)]
mod stack_map_tests {
    use super::*;
    use cranelift_codegen::ir::stackslot::{StackSlotData, StackSlotKind};
    use cranelift_codegen::ir::{InstBuilder, UserFuncName, UserStackMapEntry};
    use cranelift_frontend::{FunctionBuilder, FunctionBuilderContext};

    /// C2's foundation: a safepoint can carry a user stack map, and the map
    /// survives compilation as an SP-relative reference the collector can walk.
    /// Nothing in the tier attaches one yet (that needs the liveness the next
    /// slice adds), so this pins the mechanism itself: Cranelift records the
    /// entry against the call, and `compile_fn` reports it.
    #[test]
    fn a_safepoint_round_trips_its_user_stack_map() {
        let engine = JitEngine::with_opt(false).expect("native isa");
        let mut sig = jit_sig(platform_call_conv(&*engine.isa));
        sig.params.clear();

        let mut func = Function::with_name_signature(UserFuncName::user(0, 0), sig.clone());
        let mut ctx = FunctionBuilderContext::new();
        {
            let mut b = FunctionBuilder::new(&mut func, &mut ctx);
            let entry = b.create_block();
            b.switch_to_block(entry);
            b.seal_block(entry);
            // The value a stack map would name: held in a sized slot, so its
            // frame offset is known after regalloc.
            let held = b.ins().iconst(types::I64, 0x4142_4143);
            let slot =
                b.create_sized_stack_slot(StackSlotData::new(StackSlotKind::ExplicitSlot, 8, 0));
            b.ins().stack_store(types::I64, held, slot, 0);
            // A safepoint: any non-tail call. The callee is never run, so a
            // null entry is enough to compile.
            let mut help_sig = sig.clone();
            help_sig.params.push(AbiParam::new(types::I64));
            let callee_sig = b.import_signature(help_sig);
            let callee = b.ins().iconst(types::I64, 0);
            let call = b.ins().call_indirect(callee_sig, callee, &[held]);
            let result = b.func.dfg.inst_results(call)[0];
            b.func.dfg.append_user_stack_map_entry(
                call,
                UserStackMapEntry {
                    ty: types::I64,
                    slot,
                    offset: 0,
                },
            );
            b.ins().return_(&[result]);
            b.finalize(engine.isa.frontend_config());
        }

        let compiled = assemble(&*engine.isa, func, 0, false).expect("compiles");
        assert_eq!(
            compiled.maps.len(),
            1,
            "one safepoint, one map: {:?}",
            compiled.maps
        );
        let map = &compiled.maps[0];
        assert_eq!(map.entries.len(), 1, "one live reference: {map:?}");
        assert_eq!(map.entries[0].width, 8, "a NaN-boxed Value is 8 bytes");
    }
}

#[cfg(test)]
mod tier_gate_tests {
    use super::*;

    fn nested_stencil_steps() -> Vec<Step> {
        let mut steps = vec![Step::LoadLocal { slot: 0 }, Step::LoadLocal { slot: 1 }];
        steps.extend([
            Step::LoadLocal { slot: 2 },
            Step::GetMemberComputed,
            Step::LoadLocal { slot: 3 },
            Step::Binary(BinaryOp::Mul),
            Step::Binary(BinaryOp::Add),
            Step::AssignMemberComputed {
                op: AssignOp::Assign,
            },
            Step::UpdateLocal {
                slot: 2,
                op: UpdateOp::Increment,
                prefix: false,
            },
        ]);
        steps.push(Step::Jump(1));
        steps.push(Step::Jump(0));
        steps
    }

    #[test]
    fn the_opt_gate_requires_a_nested_numeric_stencil_and_fits_the_cap() {
        let stencil = nested_stencil_steps();
        assert!(opt_beneficial_steps(&stencil));
        let len = stencil.len();
        assert!(opt_recommended_with_cap(&stencil, len));
        assert!(opt_recommended_with_cap(&stencil, 0));
        assert!(!opt_recommended_with_cap(&stencil, len - 1));

        let sequential = vec![
            Step::LoadLocal { slot: 0 },
            Step::Binary(BinaryOp::Add),
            Step::Binary(BinaryOp::Mul),
            Step::GetMemberComputed,
            Step::AssignMemberComputed {
                op: AssignOp::Assign,
            },
            Step::Jump(0),
        ];
        assert!(!opt_beneficial_steps(&sequential));

        let fused = vec![
            Step::RunRegBody { ops: Box::new([]) },
            Step::FastLoopHead {
                var: FastLoopVar::Counter,
                op: BinaryOp::LessThan,
                limit: RelLimit::Imm(10.0),
                inc: UpdateOp::Increment,
                body_start: 0,
                after: 2,
            },
        ];
        assert!(!opt_beneficial_steps(&fused));
    }
}
