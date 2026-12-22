//! The IR -> Cranelift lowering (`.notes/archive/perf/optimizing-tier-impl.md` §4).
//!
//! Increment I1: an identity lowering of the lifted straight-line IR, reusing
//! the helper table and the `JitCallContext` ABI unchanged, so a body lowered
//! here is interchangeable with a per-step one at a call boundary. Gated by
//! `SLAG_OPT` (see [`JitEngine`](crate::JitEngine)); a body `opt::lift` refuses
//! — or that this lowerer then declines — keeps the per-step path.

use cranelift_codegen::ir::condcodes::{FloatCC, IntCC};
use cranelift_codegen::ir::immediates::Offset32;
use cranelift_codegen::ir::{
    Block, BlockArg, Function, InstBuilder, MemFlagsData, SigRef, UserFuncName, Value as ClifValue,
    types,
};
use cranelift_codegen::isa::{CallConv, TargetIsa};
use cranelift_frontend::{FunctionBuilder, FunctionBuilderContext, Variable};
use crux::Value as JsValue;
use runtime::ir::{
    COMPUTED_READ_CELLS, COMPUTED_READ_INDEX_MUL, COMPUTED_READ_INDEX_SHIFT, ComputedReadCell,
    GLOBAL_CELLS, INTRINSICS, Intrinsic, MEMBER_CELLS, MemberChainCell, MemberMapCell,
    MemberReadRecord, MemberStoreRecord, MemberValueCell,
};
use runtime::jit::{
    ACT_BODY_CONTEXT_OFFSET, ACT_COMPLETION_IS_EMPTY_OFFSET, ACT_COMPLETION_OFFSET, ACT_IP_OFFSET,
    ACT_LEXICAL_ENV_OFFSET, ACT_LOOP_COUNTER_OFFSET, ACT_STRICT_OFFSET, ACT_SWITCH_DISC_OFFSET,
    ACT_SWITCH_DISC_SET_OFFSET, AGENT_REALM_COUNT_OFFSET, CertifiedInlineInfo, DISPATCH_DEOPT,
    DISPATCH_RESUME, ENV_DECL_RUN_LEN_OFFSET, ENV_DECL_SLOTS_OFFSET, ENV_DECLARATIVE_TAG,
    ENV_TAG_OFFSET, GlobalValueCell, HELPER_COUNT, JIT_GC_PROBE_INTERVAL, JIT_HELPER_COUNTS,
    JitCallContext, LEAF_CALL_RECORD_SHIFT, LIST_STACK_EMPTY_OFFSET, LIST_STACK_ENTRY_SIZE,
    LIST_STACK_VALUE_OFFSET, LeafCallRecord, LeafInlineInfo, VM_ARRAY_INDEX_STACK_LEN_OFFSET,
    VM_ASYNC_FOR_OF_STACK_LEN_OFFSET, VM_DESTRUCTURE_STACK_LEN_OFFSET, VM_ENV_STACK_LEN_OFFSET,
    VM_FOR_IN_STACK_LEN_OFFSET, VM_FOR_OF_BOUNDARIES_LEN_OFFSET, VM_FOR_OF_STACK_LEN_OFFSET,
    VM_LIST_STACK_CAP_OFFSET, VM_LIST_STACK_LEN_OFFSET, VM_LIST_STACK_PTR_OFFSET,
    VM_PENDING_LEN_OFFSET, VM_STACK_LEN_OFFSET, VM_TRY_STACK_CAP_OFFSET, VM_TRY_STACK_LEN_OFFSET,
    VM_TRY_STACK_PTR_OFFSET,
};

const TRY_FRAME_SIZE: usize = std::mem::size_of::<runtime::ir::TryFrame>();
const TRY_FRAME_HANDLER_OFFSET: usize = std::mem::offset_of!(runtime::ir::TryFrame, handler);
const TRY_FRAME_SAVED_ENV_OFFSET: usize = std::mem::offset_of!(runtime::ir::TryFrame, saved_env);
const TRY_FRAME_ENV_DEPTH_OFFSET: usize = std::mem::offset_of!(runtime::ir::TryFrame, env_depth);
const TRY_FRAME_SAVED_STRICT_OFFSET: usize =
    std::mem::offset_of!(runtime::ir::TryFrame, saved_strict);
use syntax::ast::{BinaryOp, UnaryOp, UpdateOp};

use crate::Compiled;
use crate::compiler::{Unsupported, assemble, helper_sig, jit_sig, platform_call_conv};
use crate::helpers::{Helper, JitHelpers};
use crate::opt::ir::{BlockId, Function as IrFunction, Imm, Inst, Op, Term, Type, ValueId};

/// How many bodies the optimizing tier has lowered (test introspection).
#[cfg(test)]
pub(crate) static OPT_COMPILED: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

/// The number of `Op::Call` instructions the identity lowering has emitted
/// (test introspection: a calling body lowered through the tier).
#[cfg(test)]
pub(crate) static OPT_CALLS: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

/// The number of `Op::Intrinsic` instructions the lowering has emitted (test
/// introspection: a body with an intrinsic lowered through the tier).
#[cfg(test)]
pub(crate) static OPT_INTRINSICS: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

// The number of deopt-only slot flushes the lowering placed in cold branches
// (test introspection, per-thread so parallel tests do not share it).
#[cfg(test)]
thread_local! {
    pub(crate) static OPT_DEOPT_STORES: std::cell::Cell<usize> =
        const { std::cell::Cell::new(0) };
}

/// Lower a lifted straight-line IR function to executable code, or `None` when
/// the IR uses a shape this increment does not handle (the caller keeps the
/// per-step path).
pub fn compile(
    isa: &dyn TargetIsa,
    ir: &IrFunction,
    helpers: &JitHelpers,
    max_stack: usize,
) -> Option<Compiled> {
    let conv = platform_call_conv(isa);
    if runtime::diag::enabled(runtime::diag::Channel::Live) {
        for site in crate::opt::live::safepoint_roots(ir) {
            runtime::diag!(
                Live,
                "b{} i{} roots {:?}",
                site.block,
                site.index,
                site.roots
            );
        }
    }
    let mut func =
        Function::with_name_signature(UserFuncName::testcase("jit_opt_body"), jit_sig(conv));
    let mut fctx = FunctionBuilderContext::new();
    let lower_start = std::time::Instant::now();
    let stack_usage = match lower(ir, helpers, &mut func, &mut fctx, conv, max_stack) {
        Ok(usage) => usage,
        Err(reason) => {
            if crate::compiler::dump_wanted() {
                eprintln!("opt-lower bail: {reason:?}");
            }
            return None;
        }
    };
    let lower_ms = lower_start.elapsed().as_secs_f64() * 1e3;
    let assemble_start = std::time::Instant::now();
    let compiled = match assemble(isa, func, stack_usage, ir_has_deopt(ir)) {
        Some(compiled) => compiled,
        None => {
            if crate::compiler::dump_wanted() {
                eprintln!("opt assemble failed");
            }
            return None;
        }
    };
    if crate::compiler::breakdown_enabled() {
        eprintln!(
            "jit-breakdown stage=opt site={} lower_ms={:.3} assemble_ms={:.3}",
            crate::compiler::CURRENT_BODY_SITE.load(std::sync::atomic::Ordering::Relaxed),
            lower_ms,
            assemble_start.elapsed().as_secs_f64() * 1e3
        );
    }
    #[cfg(test)]
    OPT_COMPILED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    Some(compiled)
}

/// The entry ABI a lowered op reads: the frame base, the working-region base,
/// the `JitCallContext` pointer, and the shared helper signatures.
///
/// Each helper signature's parameter count must be **one more** than the
/// explicit argument list the call site passes: the lowered call prepends
/// `vm`. `call_helper` asserts it, because a signature whose arity disagrees
/// with the call is rejected by Cranelift's verifier at assembly time, and
/// `compile` answers that with `None` — the body silently drops back to the
/// per-step tier, which is a performance cliff rather than an error.
struct Abi {
    frame: ClifValue,
    /// The working-region base handed to the compiled body (the second
    /// parameter of the entry signature). A guard mirrors the operand stack
    /// here before it resumes the interpreter.
    work: ClifValue,
    /// Byte offset of one reserved traced working-region slot above the
    /// operand-stack scratch, used by the core-JIT postfix update to hand its
    /// old numeric value to a following `WorkLoad` across the update helper.
    scratch_offset: i64,
    vm: ClifValue,
    sig_binary: SigRef,
    sig_unary: SigRef,
    sig_bool: SigRef,
    /// `(vm, record, map_id, slot, name)` — the `SLAG_PROP_IC` L0 record fill.
    sig_record_fill: SigRef,
    sig_tdz: SigRef,
    /// The `(vm, a, b, c, d)` signature of a four-argument helper (the fused
    /// context/per-iteration update).
    sig_quaternary: SigRef,
    /// The `(vm, callee, args, argc, sp)` signature of the fused
    /// `construct_args` helper (`Op::ConstructArgs`).
    sig_construct_args: SigRef,
    /// The `(vm, callee, this, argc, args, direct_eval)` signature of the
    /// general `call_slow` helper.
    sig_call_slow: SigRef,
    /// The `(frame, stack, ctx) -> value` signature of a compiled body's entry —
    /// the in-frame leaf lane calls the callee's entry with it directly.
    sig_entry: SigRef,
    /// Which per-activation cleanup a helper-error escape runs before the body
    /// returns `undefined` (the opt-tier mirror of `compiler.rs::call_slow`'s
    /// error ABI): [`ERROR_BUILDER_UNWIND`], [`ERROR_CLOSE_DESTRUCTURE`], or
    /// [`ERROR_CLOSE_FOR_OF`]. Derived from the lifted body's ops.
    error_cleanup: u8,
    /// Resolved addresses for those cleanup helpers (0 when not needed), in
    /// the same order as the flags: builder unwind, destructure close, for-of
    /// close.
    error_helpers: [u64; 3],
    /// The core continuation `ip` of the instruction currently being lowered
    /// (`u32::MAX` for a Step-lifted/synthesized instruction). A helper error's
    /// cold path writes it to `Activation::ip` so the core error router finds
    /// the covering handler in core-instruction space.
    core_ip: std::cell::Cell<u32>,
    /// Whether the lowered body is a core body with a `try` handler table
    /// entered through `CoreEnterTry`. A helper error must then dispatch
    /// through the instruction-indexed handler table (the core interpreter's
    /// `dispatch_error`), not escape the compiled body to the caller.
    core_handlers: bool,
    /// Resolved `dispatch_error` helper address (0 when the body has no
    /// handlers).
    dispatch_error: u64,
}

/// The body owns a string-builder loop: a helper error must materialize the
/// builder before the error escapes so a catching caller observes the slot.
const ERROR_BUILDER_UNWIND: u8 = 1;
/// The body may hold an active destructure iterator.
const ERROR_CLOSE_DESTRUCTURE: u8 = 2;
/// The body may hold an active `for-of` iterator.
const ERROR_CLOSE_FOR_OF: u8 = 4;

/// Whether the IR is a lowered core body with a `try` handler table entered in
/// reachable code. Such a body routes helper errors through the handler table
/// (`dispatch_error`) rather than returning them to its caller.
fn ir_core_handlers(ir: &IrFunction) -> bool {
    (0..ir.block_count() as BlockId).any(|block| {
        ir.block(block).insts.iter().any(|inst| {
            matches!(
                inst.op,
                Op::CoreEnterTry | Op::CoreExitTry | Op::CoreFinallyEnd
            )
        })
    })
}

/// The cleanup set a compiled body needs on its helper-error exit, from the
/// lifted ops (mirrors the per-step emitter's `has_for_of`/`has_destructure`
/// gates). A body that cannot open one of these stacks never runs its
/// cleanup, so a throwing callee cannot disturb a caller's open loop.
fn ir_error_cleanup(ir: &IrFunction) -> u8 {
    let mut flags = 0u8;
    for block in 0..ir.block_count() as BlockId {
        for inst in &ir.block(block).insts {
            match inst.op {
                Op::BuilderBind | Op::BuilderStore | Op::BuilderAppend | Op::BuilderLength => {
                    flags |= ERROR_BUILDER_UNWIND;
                }
                Op::ForOfBegin
                | Op::ForOfNextBindLocal
                | Op::ForOfClose
                | Op::ForOfBindLocal
                | Op::CoreForOfBegin
                | Op::CoreForOfNextStack => {
                    flags |= ERROR_CLOSE_FOR_OF;
                }
                _ => {}
            }
        }
    }
    flags
}

/// Run the body's helper-error cleanup: the raw calls skip the pending check
/// (the error is already set; a throwing close is swallowed or replaces the
/// error per spec 7.4.11) and mirror `compiler.rs::call_slow`'s order.
fn emit_error_cleanup(builder: &mut FunctionBuilder, abi: &Abi) {
    let call = |builder: &mut FunctionBuilder, slot: usize| {
        let callee = builder
            .ins()
            .iconst(types::I64, abi.error_helpers[slot] as i64);
        builder.ins().call_indirect(abi.sig_tdz, callee, &[abi.vm]);
    };
    if abi.error_cleanup & ERROR_BUILDER_UNWIND != 0 {
        call(builder, 0);
    }
    if abi.error_cleanup & ERROR_CLOSE_DESTRUCTURE != 0 {
        call(builder, 1);
    }
    if abi.error_cleanup & ERROR_CLOSE_FOR_OF != 0 {
        call(builder, 2);
    }
}

/// The helper-error exit shared by every lowered helper call site: the caller
/// entered this block with `ctx.pending` set and `ctx.error` carrying the
/// engine error.
///
/// A Step-lifted body (or a core body with no `try` handlers) cleans up and
/// returns `undefined` with the error still pending — the runtime surfaces it
/// (or the caller's own error path routes it). A core body that has handlers
/// must instead route the error through the instruction-indexed handler table:
/// `dispatch_error` consumes the pending error and either completes the body
/// (`DISPATCH_DONE`), propagates an escaping throw (`ctx.pending` re-set), or
/// transfers to the core interpreter at the catch/finally instruction it
/// selected (the remainder of the body runs interpreted, since the catch and
/// finally bodies are not lowered).
fn emit_error_exit(builder: &mut FunctionBuilder, abi: &Abi) {
    if abi.core_handlers {
        // Only the string-builder unwind runs before dispatch: the handler
        // machinery itself closes destructure/for-of iterators on the right
        // path (a caught error inside a loop keeps its iterator open).
        if abi.error_cleanup & ERROR_BUILDER_UNWIND != 0 {
            let callee = builder
                .ins()
                .iconst(types::I64, abi.error_helpers[0] as i64);
            builder.ins().call_indirect(abi.sig_tdz, callee, &[abi.vm]);
        }
        let ip = builder.ins().iconst(types::I64, abi.core_ip.get() as i64);
        let callee = builder.ins().iconst(types::I64, abi.dispatch_error as i64);
        let call = builder
            .ins()
            .call_indirect(abi.sig_bool, callee, &[abi.vm, ip]);
        let result = builder.func.dfg.inst_results(call)[0];
        bump_leaf_epoch(builder, abi.vm);
        let pending = builder
            .ins()
            .load(types::I8, MemFlagsData::new(), abi.vm, Offset32::new(0));
        let failed = builder.ins().icmp_imm_u(IntCC::NotEqual, pending, 0);
        let fail_block = builder.create_block();
        let check_done = builder.create_block();
        builder.ins().brif(failed, fail_block, &[], check_done, &[]);
        builder.switch_to_block(fail_block);
        let undef = builder
            .ins()
            .iconst(types::I64, JsValue::Undefined.bits() as i64);
        builder.ins().return_(&[undef]);
        builder.seal_block(fail_block);
        builder.switch_to_block(check_done);
        let done = builder
            .ins()
            .icmp_imm_u(IntCC::Equal, result, (u64::MAX - 1) as i64);
        let done_block = builder.create_block();
        let resume_block = builder.create_block();
        builder.ins().brif(done, done_block, &[], resume_block, &[]);
        builder.seal_block(check_done);
        builder.switch_to_block(done_block);
        let value = builder.ins().load(
            types::I64,
            MemFlagsData::new(),
            abi.vm,
            Offset32::new(std::mem::offset_of!(JitCallContext, dispatch_value) as i32),
        );
        builder.ins().return_(&[value]);
        builder.seal_block(done_block);
        builder.switch_to_block(resume_block);
        // The catch/finally bodies are not lowered, so the interpreter owns the
        // remainder from the target instruction with a cleared operand stack
        // (statement boundaries are the only places handlers begin).
        builder.ins().store(
            MemFlagsData::new(),
            abi.work,
            abi.vm,
            Offset32::new(std::mem::offset_of!(JitCallContext, suspend_sp) as i32),
        );
        let sentinel = builder.ins().iconst(types::I64, DISPATCH_RESUME as i64);
        builder.ins().return_(&[sentinel]);
        builder.seal_block(resume_block);
        return;
    }
    emit_error_cleanup(builder, abi);
    let core_ip = abi.core_ip.get();
    if core_ip != u32::MAX {
        let act = act_ptr(builder, abi.vm);
        let ip = builder.ins().iconst(types::I64, core_ip as i64);
        store_act(builder, act, ACT_IP_OFFSET, ip);
    }
    let undef = builder
        .ins()
        .iconst(types::I64, JsValue::Undefined.bits() as i64);
    builder.ins().return_(&[undef]);
}

fn lower(
    ir: &IrFunction,
    helpers: &JitHelpers,
    func: &mut Function,
    fctx: &mut FunctionBuilderContext,
    conv: CallConv,
    max_stack: usize,
) -> Result<usize, Unsupported> {
    let mut builder = FunctionBuilder::new(func, fctx);
    // Cranelift forbids jumping to the entry block, so when anything targets IR
    // block 0 (a loop back to the body start) the function entry is a prologue
    // that binds the parameters and jumps to a separate block 0.
    let loops_to_entry = (0..ir.block_count() as BlockId).any(|b| match &ir.block(b).term {
        Some(Term::Jump { target, .. }) => *target == 0,
        Some(Term::Branch {
            then_block,
            else_block,
            ..
        }) => *then_block == 0 || *else_block == 0,
        _ => false,
    });
    let func_entry = builder.create_block();
    builder.append_block_params_for_function_params(func_entry);
    // One Cranelift block per IR block; every block takes its IR parameters as
    // Cranelift block parameters.
    let mut clif: Vec<Block> = Vec::with_capacity(ir.block_count());
    if loops_to_entry {
        clif.push(builder.create_block());
    } else {
        clif.push(func_entry);
    }
    for b in 1..ir.block_count() as BlockId {
        let block = builder.create_block();
        for &p in &ir.block(b).params {
            builder.append_block_param(block, repr(ir.value_type(p)));
        }
        clif.push(block);
    }

    builder.switch_to_block(func_entry);
    let entry_params = builder.block_params(func_entry).to_vec();
    let error_cleanup = ir_error_cleanup(ir);
    let resolve_cleanup = |flag: u8, helper: Helper| -> Result<u64, Unsupported> {
        if error_cleanup & flag == 0 {
            return Ok(0);
        }
        helpers
            .get(helper)
            .ok_or(Unsupported::Helper(helper.name()))
    };
    let error_helpers = [
        resolve_cleanup(ERROR_BUILDER_UNWIND, Helper::BuilderUnwind)?,
        resolve_cleanup(ERROR_CLOSE_DESTRUCTURE, Helper::DestructureCloseAll)?,
        resolve_cleanup(ERROR_CLOSE_FOR_OF, Helper::ForOfCloseAll)?,
    ];
    let core_handlers = ir_core_handlers(ir);
    let dispatch_error = if core_handlers {
        helpers
            .get(Helper::DispatchError)
            .ok_or(Unsupported::Helper(Helper::DispatchError.name()))?
    } else {
        0
    };
    let abi = Abi {
        frame: entry_params[0],
        work: entry_params[1],
        scratch_offset: (max_stack.saturating_sub(1)).saturating_mul(8) as i64,
        vm: entry_params[2],
        sig_binary: builder.import_signature(helper_sig(&[types::I64; 4], conv)),
        sig_unary: builder.import_signature(helper_sig(&[types::I64; 3], conv)),
        sig_bool: builder.import_signature(helper_sig(&[types::I64; 2], conv)),
        sig_record_fill: builder.import_signature(helper_sig(&[types::I64; 5], conv)),
        sig_tdz: builder.import_signature(helper_sig(&[types::I64; 1], conv)),
        sig_quaternary: builder.import_signature(helper_sig(&[types::I64; 5], conv)),
        sig_construct_args: builder.import_signature(helper_sig(&[types::I64; 5], conv)),
        sig_call_slow: builder.import_signature(helper_sig(&[types::I64; 6], conv)),
        sig_entry: builder.import_signature(helper_sig(&[types::I64; 3], conv)),
        error_cleanup,
        error_helpers,
        core_ip: std::cell::Cell::new(u32::MAX),
        core_handlers,
        dispatch_error,
    };
    let undefined = JsValue::Undefined.bits() as i64;
    // GC roots for the optimizing tier: every heap-typed value live across a
    // call is mirrored into a slot in the **traced** working region (a segment
    // of `vm.stack`), because the tier otherwise keeps it only in a register
    // the precise collector cannot see. The slots start as `undefined` (always
    // a valid `Value`), are written at the value's definition and at each
    // block parameter, and are never cleared — so a slot may still name a value
    // that is dead at a later safepoint, which retains it but can never free a
    // live one. The slots sit above the operand/argument scratch (`max_stack`)
    // and above the helper-push slack, so neither can overwrite a root.
    let spill_base = max_stack + runtime::jit::JIT_STACK_SLACK;
    let mut spill_slots: Vec<(ValueId, usize)> = Vec::new();
    if !std::env::var("SLAG_OPT_ROOTS").is_ok_and(|v| v == "0") {
        let mut values_to_map = std::collections::BTreeSet::new();
        for site in crate::opt::live::safepoint_roots(ir) {
            values_to_map.extend(site.roots);
        }
        for value in values_to_map {
            spill_slots.push((value, spill_slots.len()));
        }
    }
    if loops_to_entry {
        builder.ins().jump(clif[0], &[]);
    }

    let mut values: Vec<Option<ClifValue>> = vec![None; ir.value_count() as usize];
    let types = ir.value_types();
    // The GC/termination tick counter lives in the context, but a load + store
    // of it on every loop iteration is the loop's only memory dependency (the
    // rest is register work). Carry it in a variable inside the body, seeded
    // from the context in the entry block and written back at every exit — see
    // `emit_gc_probe` and `store_gc_ticks`.
    let gc_ticks = builder.declare_var(types::I64);
    // A loop header is the target of a back edge (an edge to a block at or
    // before its own index). Each one carries a GC safe point: the optimizing
    // tier lowered none before 2026-10-10, so a lifted allocating loop never
    // collected — the young cohort ballooned and the eventual collection was a
    // huge pause (see `emit_gc_probe`).
    let mut loop_headers: std::collections::HashSet<BlockId> = std::collections::HashSet::new();
    for s in 0..ir.block_count() as BlockId {
        match &ir.block(s).term {
            Some(Term::Jump { target, .. }) => {
                if *target <= s {
                    loop_headers.insert(*target);
                }
            }
            Some(Term::Branch {
                then_block,
                else_block,
                ..
            }) => {
                if *then_block <= s {
                    loop_headers.insert(*then_block);
                }
                if *else_block <= s {
                    loop_headers.insert(*else_block);
                }
            }
            _ => {}
        }
    }
    // Only a body with a loop header uses the counter: emitting the seed load and
    // the exit write-back for every straight-line body would add a load and a
    // store per call to bodies that never poll (measured as a ~5% loss on a
    // call-heavy workload's hot methods).
    let has_loop = !loop_headers.is_empty();
    for b in 0..ir.block_count() as BlockId {
        let block = ir.block(b);
        builder.switch_to_block(clif[b as usize]);
        if b == 0 {
            // Initialize the root slots in the entry block (not before the
            // first `switch_to_block`: an instruction in the pre-switch block
            // leaves it unfilled, which Cranelift rejects on the switch).
            for &(_, index) in &spill_slots {
                let empty = builder.ins().iconst(types::I64, undefined);
                spill_store(&mut builder, &abi, spill_base, index, empty);
            }
            if has_loop {
                let ticks = builder
                    .ins()
                    .load(types::I64, MemFlagsData::new(), abi.vm, tick_off());
                builder.def_var(gc_ticks, ticks);
            }
        }
        let raw_params = builder.block_params(clif[b as usize]).to_vec();
        // A GC probe (or any helper) can collect, and a block parameter is
        // live across it in a register, so mirror the heap-typed parameters
        // into their root slots before the probe runs.
        for (i, p) in block.params.iter().enumerate() {
            if let Some(&(_, index)) = spill_slots.iter().find(|(v, _)| v == p) {
                spill_store(&mut builder, &abi, spill_base, index, raw_params[i]);
            }
        }
        let params = if loop_headers.contains(&b) {
            emit_gc_probe(&mut builder, &abi, helpers, &raw_params, gc_ticks)?
        } else {
            raw_params
        };
        for (i, p) in block.params.iter().enumerate() {
            values[*p as usize] = Some(params[i]);
        }
        // `Op::DeoptStore` instructions sit immediately before the guard they
        // belong to; they are never emitted on the hot path. Instead they are
        // collected here and materialized in that guard's cold deopt branch.
        let mut pending_flushes: Vec<(u32, ValueId)> = Vec::new();
        for inst in &block.insts {
            if inst.op == Op::DeoptStore {
                let Imm::Slot(slot) = inst.imm else {
                    return Err(Unsupported::Step("opt:deopt-store"));
                };
                let [value] = inst.args.as_slice() else {
                    return Err(Unsupported::Step("opt:deopt-store"));
                };
                pending_flushes.push((slot, *value));
                continue;
            }
            let flushes = if matches!(
                inst.op,
                Op::Check | Op::GuardType | Op::GuardCallee | Op::CoreSuspend
            ) {
                std::mem::take(&mut pending_flushes)
            } else {
                Vec::new()
            };
            abi.core_ip.set(inst.core_ip);
            let result = lower_inst(&mut builder, inst, &abi, helpers, &values, types, &flushes)?;
            if let Some(id) = inst.result {
                values[id as usize] = Some(result);
                if let Some(&(_, index)) = spill_slots.iter().find(|(v, _)| *v == id) {
                    spill_store(&mut builder, &abi, spill_base, index, result);
                }
            }
        }
        if !pending_flushes.is_empty() {
            return Err(Unsupported::Step("opt:deopt-store-unconsumed"));
        }
        match &block.term {
            Some(Term::Return(value)) => {
                let v = match value {
                    Some(id) => {
                        let v = value_of(&values, *id)?;
                        // The return ABI is a `Value` word; an `Int` result
                        // converts back from its i32 register and a raw float
                        // (defensively: the unbox pass canonicalizes every
                        // return) from its f64 register.
                        match ir.value_type(*id) {
                            Type::Int => int_to_bits(&mut builder, v),
                            Type::Float => {
                                builder.ins().bitcast(types::I64, MemFlagsData::new(), v)
                            }
                            _ => v,
                        }
                    }
                    None => builder.ins().iconst(types::I64, undefined),
                };
                if has_loop {
                    store_gc_ticks(&mut builder, &abi, gc_ticks, tick_off());
                }
                builder.ins().return_(&[v]);
            }
            Some(Term::Jump { target, args }) => {
                let vals = resolve(&mut builder, ir, *target, args, &values)?;
                builder.ins().jump(clif[*target as usize], &vals);
            }
            Some(Term::Branch {
                cond,
                then_block,
                then_args,
                else_block,
                else_args,
            }) => {
                let c = value_of(&values, *cond)?;
                let c = match ir.value_type(*cond) {
                    Type::Int => int_to_bits(&mut builder, c),
                    Type::Float => builder.ins().bitcast(types::I64, MemFlagsData::new(), c),
                    _ => c,
                };
                // A `Bool`-typed condition is already a canonical boolean, so
                // the truthiness test is a compare against `false` — no helper
                // call and no interpreter round-trip per branch (the loop test).
                let test = if ir.value_type(*cond) == Type::Bool {
                    builder.ins().icmp_imm_u(
                        IntCC::NotEqual,
                        c,
                        JsValue::Boolean(false).bits() as i64,
                    )
                } else {
                    let falsy = emit_falsy(&mut builder, helpers, &abi, c)?;
                    builder.ins().icmp_imm_u(IntCC::Equal, falsy, 0)
                };
                let then_vals = resolve(&mut builder, ir, *then_block, then_args, &values)?;
                let else_vals = resolve(&mut builder, ir, *else_block, else_args, &values)?;
                builder.ins().brif(
                    test,
                    clif[*then_block as usize],
                    &then_vals,
                    clif[*else_block as usize],
                    &else_vals,
                );
            }
            Some(Term::Throw { value, ip }) => {
                let v = value_of(&values, *value)?;
                let v = match ir.value_type(*value) {
                    Type::Int => int_to_bits(&mut builder, v),
                    Type::Float => builder.ins().bitcast(types::I64, MemFlagsData::new(), v),
                    _ => v,
                };
                let ip = builder.ins().iconst(types::I64, *ip as i64);
                // The machinery sets `ctx.pending` and signals propagation; the
                // caller checks it before the returned word is read.
                call_helper(
                    &mut builder,
                    helpers,
                    &abi,
                    abi.sig_unary,
                    Helper::ThrowControl,
                    &[ip, v],
                )?;
                let undef = builder.ins().iconst(types::I64, undefined);
                if has_loop {
                    store_gc_ticks(&mut builder, &abi, gc_ticks, tick_off());
                }
                builder.ins().return_(&[undef]);
            }
            _ => return Err(Unsupported::Step("opt:term")),
        }
    }
    builder.seal_all_blocks();
    Ok(if spill_slots.is_empty() {
        max_stack
    } else {
        spill_base + spill_slots.len()
    })
}

/// Mirror one GC root into its slot in the working region (see [`lower`]).
fn spill_store(
    builder: &mut FunctionBuilder,
    abi: &Abi,
    spill_base: usize,
    index: usize,
    value: ClifValue,
) {
    builder.ins().store(
        MemFlagsData::new(),
        value,
        abi.work,
        Offset32::new(((spill_base + index) * 8) as i32),
    );
}

/// Resolve an edge's argument values to CLIF block arguments, converting an
/// `Int` argument to its `Value`-word form when the target parameter is not an
/// int32 (a mixed parameter the join typed away from `Int`, e.g. `Int | Unknown`
/// → `Unknown`). A non-`Int` value never feeds an `Int` parameter: the join
/// would not be `Int` if it did.
fn resolve(
    builder: &mut FunctionBuilder,
    ir: &IrFunction,
    target: BlockId,
    args: &[ValueId],
    values: &[Option<ClifValue>],
) -> Result<Vec<BlockArg>, Unsupported> {
    let params = &ir.block(target).params;
    args.iter()
        .enumerate()
        .map(|(i, id)| {
            let v = value_of(values, *id)?;
            let from = ir.value_type(*id);
            let to = params.get(i).map(|p| ir.value_type(*p));
            let v = match (from, to) {
                (Type::Int, Some(Type::Int)) => v,
                (Type::Int, Some(Type::Float)) => builder.ins().fcvt_from_sint(types::F64, v),
                (Type::Int, _) => int_to_bits(builder, v),
                (Type::Float, Some(Type::Float)) => v,
                // A raw float never reaches a non-float parameter (the unbox
                // pass canonicalizes that edge); keep the word well-formed.
                (Type::Float, _) => builder.ins().bitcast(types::I64, MemFlagsData::new(), v),
                (_, Some(Type::Float)) => value_as_f64(builder, v),
                _ => v,
            };
            Ok(v.into())
        })
        .collect()
}

/// Whether the lowered IR contains a speculation guard, so the machine code can
/// return `DISPATCH_DEOPT` (and must not be inlined by a compiled caller).
fn ir_has_deopt(ir: &IrFunction) -> bool {
    (0..ir.block_count() as BlockId).any(|b| {
        ir.block(b)
            .insts
            .iter()
            .any(|inst| matches!(inst.op, Op::GuardType | Op::Check))
    })
}

/// Whether the per-site monomorphic read IC (L0) is enabled (`SLAG_PROP_IC=0`
/// restores the object-id value-cell probe). Read once per process.
fn prop_ic_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("SLAG_PROP_IC").is_none_or(|v| v != "0"))
}

/// Allocate a fresh per-site read-record index (masked into the table). A
/// process-global counter so each compiled `Op::MemberRead` site bakes a
/// distinct index; a collision after the table wraps is sound (the record is
/// validated by map id + name) and only costs a miss-and-refill.
fn alloc_member_read_site() -> usize {
    use std::sync::atomic::{AtomicUsize, Ordering};
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    NEXT.fetch_add(1, Ordering::Relaxed) & (runtime::ir::MEMBER_READ_RECORDS - 1)
}

/// Allocate a fresh per-site store-record index (the write half). A collision is
/// sound (validated by map id) and only costs a miss-and-refill.
fn alloc_member_store_site() -> usize {
    use std::sync::atomic::{AtomicUsize, Ordering};
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    NEXT.fetch_add(1, Ordering::Relaxed) & (runtime::ir::MEMBER_STORE_RECORDS - 1)
}

/// The hoist-guard member probe: a value or the uninitialized sentinel.
///
/// Mirrors the runtime's `Vm::member_cell_warm_probe`, which probes the
/// identity-keyed value cell and then falls back to the map-keyed shape cell
/// (`member_cell_get_map`): a fresh object instance of a warm shape hits the
/// shared map cell, so a per-call literal's invariant read still proves the
/// hoist guard. A miss returns `UNINITIALIZED_BITS`, which the covering
/// `HoistValueCheck` rejects (bit 2) and the guard takes its general copy.
fn emit_member_cell_probe_value(
    builder: &mut FunctionBuilder,
    abi: &Abi,
    object: ClifValue,
    atom: crux::AtomId,
) -> ClifValue {
    let name = builder.ins().iconst(types::I64, atom as i64);
    let cells = builder.ins().load(
        types::I64,
        MemFlagsData::new(),
        abi.vm,
        Offset32::new(std::mem::offset_of!(JitCallContext, member_value_cells) as i32),
    );
    let result = builder.declare_var(types::I64);
    let missing = builder
        .ins()
        .iconst(types::I64, crux::value::UNINITIALIZED_BITS as i64);
    builder.def_var(result, missing);
    let probe = builder.create_block();
    let shape = builder.create_block();
    let map_present = builder.create_block();
    let field = builder.create_block();
    let hit = builder.create_block();
    let merge = builder.create_block();
    let obj_ok = crate::cells::is_plain_object(builder, object);
    builder.ins().brif(obj_ok, probe, &[], merge, &[]);
    builder.switch_to_block(probe);
    let ptr = crate::cells::object_data_ptr(builder, object);
    let live_id = builder.ins().load(
        types::I64,
        MemFlagsData::new(),
        ptr,
        Offset32::new(std::mem::offset_of!(crux::JsObject, id) as i32),
    );
    let live_gen = builder.ins().load(
        types::I32,
        MemFlagsData::new(),
        ptr,
        Offset32::new(std::mem::offset_of!(crux::JsObject, generation) as i32),
    );
    let cell = crate::cells::member_value_cell_addr(builder, cells, live_id, name);
    let value = crate::cells::member_value_cell_value(builder, cell);
    let valid = crate::cells::member_value_cell_valid(builder, cell, live_id, atom, live_gen);
    let cell_hit = builder.create_block();
    builder.ins().brif(valid, cell_hit, &[], shape, &[]);
    builder.switch_to_block(cell_hit);
    builder.def_var(result, value);
    builder.ins().jump(merge, &[]);
    // The map-keyed shape arm: a map id pins the descriptor layout for every
    // instance of the shape, so a slot below `INLINE_FIELDS` is a direct
    // in-fields read valid for any object count.
    builder.switch_to_block(shape);
    let map_handle = builder.ins().load(
        types::I64,
        MemFlagsData::new(),
        ptr,
        Offset32::new(std::mem::offset_of!(crux::JsObject, map) as i32),
    );
    let has_map = builder.ins().icmp_imm_u(IntCC::NotEqual, map_handle, 0);
    builder.ins().brif(has_map, map_present, &[], merge, &[]);
    builder.switch_to_block(map_present);
    let map_data = builder
        .ins()
        .iadd_imm_s(map_handle, crux::heap::GCBOX_DATA_OFFSET as i64);
    let map_id = builder.ins().load(
        types::I64,
        MemFlagsData::new(),
        map_data,
        Offset32::new(crux::map::MAP_ID_OFFSET as i32),
    );
    let map_cells = builder.ins().load(
        types::I64,
        MemFlagsData::new(),
        abi.vm,
        Offset32::new(std::mem::offset_of!(JitCallContext, member_map_cells) as i32),
    );
    let mcell = crate::cells::member_map_cell_addr(builder, map_cells, map_id, name);
    let cell_map_id = builder.ins().load(
        types::I64,
        MemFlagsData::new(),
        mcell,
        Offset32::new(std::mem::offset_of!(MemberMapCell, map_id) as i32),
    );
    let cell_name = builder.ins().load(
        types::I32,
        MemFlagsData::new(),
        mcell,
        Offset32::new(std::mem::offset_of!(MemberMapCell, name) as i32),
    );
    let field_slot = builder.ins().load(
        types::I64,
        MemFlagsData::new(),
        mcell,
        Offset32::new(std::mem::offset_of!(MemberMapCell, slot) as i32),
    );
    let map_ok = builder.ins().icmp(IntCC::Equal, cell_map_id, map_id);
    let name_ok = builder
        .ins()
        .icmp_imm_u(IntCC::Equal, cell_name, atom as i64);
    let slot_inline = builder.ins().icmp_imm_u(
        IntCC::UnsignedLessThan,
        field_slot,
        crux::object::INLINE_FIELDS as i64,
    );
    let described = builder.ins().band(map_ok, name_ok);
    let ok = builder.ins().band(described, slot_inline);
    builder.ins().brif(ok, field, &[], merge, &[]);
    builder.switch_to_block(field);
    let field_bytes = builder.ins().ishl_imm_u(field_slot, 3);
    let field_base = builder
        .ins()
        .iadd_imm_s(ptr, std::mem::offset_of!(crux::JsObject, in_fields) as i64);
    let field_addr = builder.ins().iadd(field_base, field_bytes);
    let field_value = builder.ins().load(
        types::I64,
        MemFlagsData::new(),
        field_addr,
        Offset32::new(0),
    );
    let not_hole = builder.ins().icmp_imm_u(
        IntCC::NotEqual,
        field_value,
        crux::value::UNINITIALIZED_BITS as i64,
    );
    builder.ins().brif(not_hole, hit, &[], merge, &[]);
    builder.switch_to_block(hit);
    builder.def_var(result, field_value);
    builder.ins().jump(merge, &[]);
    builder.seal_block(probe);
    builder.seal_block(cell_hit);
    builder.seal_block(shape);
    builder.seal_block(map_present);
    builder.seal_block(field);
    builder.seal_block(hit);
    builder.seal_block(merge);
    builder.switch_to_block(merge);
    builder.use_var(result)
}

/// Emit the `SLAG_PROP_IC` L0 per-site record probe for a fused `Op::MemberRead`
/// on `object`. Enters at `entry` (reached from the `check` value-cell miss),
/// falls to `miss` (the slow path) on any record miss, and serves a hit into
/// `merge`/`result`. The guard set, all required for the inline
/// `in_fields[slot]` load:
/// receiver tag is Object; `obj.map` is present; `record.map_id == obj.map.id`;
/// `record.name == atom`; `slot < INLINE_FIELDS`; `in_fields[slot]` is not the
/// uninitialized hole. The record is only ever filled for a map-described DATA
/// property (map ids are immutable, and `map_field` declines accessors and
/// holes before the fill), so a hit is a data-property value from the object's
/// own storage.
/// Returns the record's per-site `index` so the slow path can recompute the
/// record address locally (carrying the address across the whole slow path
/// trips a Cranelift egraph bug).
#[allow(clippy::too_many_arguments)]
fn emit_member_read_l0(
    builder: &mut FunctionBuilder,
    abi: &Abi,
    object: ClifValue,
    atom: crux::AtomId,
    index: usize,
    entry: Block,
    miss: Block,
    merge: Block,
    result: Variable,
) -> usize {
    builder.switch_to_block(entry);
    let obj_ptr = crate::cells::object_data_ptr(builder, object);
    let table = builder.ins().load(
        types::I64,
        MemFlagsData::new(),
        abi.vm,
        Offset32::new(std::mem::offset_of!(JitCallContext, member_read_records) as i32),
    );
    let rec = builder.ins().iadd_imm_s(
        table,
        (index * std::mem::size_of::<MemberReadRecord>()) as i64,
    );
    let map_handle = builder.ins().load(
        types::I64,
        MemFlagsData::new(),
        obj_ptr,
        Offset32::new(std::mem::offset_of!(crux::JsObject, map) as i32),
    );
    let has_map = builder.ins().icmp_imm_u(IntCC::NotEqual, map_handle, 0);
    let map_blk = builder.create_block();
    builder.ins().brif(has_map, map_blk, &[], miss, &[]);
    builder.seal_block(entry);
    builder.switch_to_block(map_blk);
    let map_data = builder
        .ins()
        .iadd_imm_s(map_handle, crux::heap::GCBOX_DATA_OFFSET as i64);
    let map_id = builder.ins().load(
        types::I64,
        MemFlagsData::new(),
        map_data,
        Offset32::new(crux::map::MAP_ID_OFFSET as i32),
    );
    let rec_map = builder.ins().load(
        types::I64,
        MemFlagsData::new(),
        rec,
        Offset32::new(std::mem::offset_of!(MemberReadRecord, map_id) as i32),
    );
    let rec_name = builder.ins().load(
        types::I32,
        MemFlagsData::new(),
        rec,
        Offset32::new(std::mem::offset_of!(MemberReadRecord, name) as i32),
    );
    let map_ok = builder.ins().icmp(IntCC::Equal, rec_map, map_id);
    let name_ok = builder
        .ins()
        .icmp_imm_u(IntCC::Equal, rec_name, atom as i64);
    let hit = builder.ins().band(map_ok, name_ok);
    let slot_blk = builder.create_block();
    builder.ins().brif(hit, slot_blk, &[], miss, &[]);
    builder.seal_block(map_blk);
    builder.switch_to_block(slot_blk);
    let slot = builder.ins().load(
        types::I32,
        MemFlagsData::new(),
        rec,
        Offset32::new(std::mem::offset_of!(MemberReadRecord, slot) as i32),
    );
    let slot_ok = builder.ins().icmp_imm_u(
        IntCC::UnsignedLessThan,
        slot,
        crux::object::INLINE_FIELDS as i64,
    );
    let field_blk = builder.create_block();
    builder.ins().brif(slot_ok, field_blk, &[], miss, &[]);
    builder.seal_block(slot_blk);
    builder.switch_to_block(field_blk);
    let slot64 = builder.ins().uextend(types::I64, slot);
    let field_bytes = builder.ins().ishl_imm_u(slot64, 3);
    let field_base = builder.ins().iadd_imm_s(
        obj_ptr,
        std::mem::offset_of!(crux::JsObject, in_fields) as i64,
    );
    let field_addr = builder.ins().iadd(field_base, field_bytes);
    let value = builder.ins().load(
        types::I64,
        MemFlagsData::new(),
        field_addr,
        Offset32::new(0),
    );
    let not_hole = builder.ins().icmp_imm_u(
        IntCC::NotEqual,
        value,
        crux::value::UNINITIALIZED_BITS as i64,
    );
    let hit_blk = builder.create_block();
    builder.ins().brif(not_hole, hit_blk, &[], miss, &[]);
    builder.seal_block(field_blk);
    builder.switch_to_block(hit_blk);
    builder.def_var(result, value);
    builder.ins().jump(merge, &[]);
    builder.seal_block(hit_blk);
    index
}

fn lower_inst(
    builder: &mut FunctionBuilder,
    inst: &Inst,
    abi: &Abi,
    helpers: &JitHelpers,
    values: &[Option<ClifValue>],
    types: &[Type],
    flushes: &[(u32, ValueId)],
) -> Result<ClifValue, Unsupported> {
    // `arg!` yields an operand in its i64 `Value`-word form, converting an
    // `Int` operand (an i32 register) at the boundary — the form every helper
    // and memory write expects. The int-native ops read `values` directly.
    macro_rules! arg {
        ($i:expr) => {{
            let id = inst.args[$i];
            let v = value_of(values, id)?;
            match types.get(id as usize) {
                Some(&Type::Int) => int_to_bits(builder, v),
                Some(&Type::Float) => builder.ins().bitcast(types::I64, MemFlagsData::new(), v),
                _ => v,
            }
        }};
    }
    Ok(match inst.op {
        Op::Canon => {
            let v = value_of(values, inst.args[0])?;
            let bits = builder.ins().bitcast(types::I64, MemFlagsData::new(), v);
            canon_double(builder, bits)
        }
        Op::Const => {
            if inst.ty == Type::Int {
                let value = match &inst.imm {
                    Imm::Int(i) => *i,
                    Imm::Float(f) => *f as i32,
                    _ => return Err(Unsupported::Step("opt:const")),
                };
                return Ok(builder.ins().iconst(types::I32, value as i64));
            }
            let bits = match &inst.imm {
                Imm::Float(f) => JsValue::Number(*f).bits() as i64,
                Imm::Int(i) => JsValue::Number(*i as f64).bits() as i64,
                Imm::Bool(b) => JsValue::Boolean(*b).bits() as i64,
                // Raw NaN-boxed bits (a boxed `Value` constant, e.g. a callee
                // guard's expected function identity).
                Imm::U64(v) => *v as i64,
                _ => return Err(Unsupported::Step("opt:const")),
            };
            builder.ins().iconst(types::I64, bits)
        }
        Op::FrameLoad => {
            let Imm::Slot(slot) = &inst.imm else {
                return Err(Unsupported::Step("opt:frame"));
            };
            let bits = builder.ins().load(
                types::I64,
                MemFlagsData::new(),
                abi.frame,
                Offset32::new((*slot as i32) * 8),
            );
            // `narrow` types a load of an int slot `Int`; the stored word is
            // proven an int32, so the representation conversion is exact.
            if inst.ty == Type::Int {
                return Ok(bits_to_int(builder, bits));
            }
            bits
        }
        Op::FrameStore => {
            let Imm::Slot(slot) = &inst.imm else {
                return Err(Unsupported::Step("opt:frame"));
            };
            let value = arg!(0);
            // A promoted slot's flush (mem2reg's guard materialization) may
            // carry an `Int` register; the frame holds `Value` words, so widen
            // exactly as a guard's deopt mirror does.
            let value = if builder.func.dfg.value_type(value) == types::I32 {
                int_to_bits(builder, value)
            } else {
                value
            };
            builder.ins().store(
                MemFlagsData::new(),
                value,
                abi.frame,
                Offset32::new((*slot as i32) * 8),
            );
            // An effect-only op has no result; the caller ignores the return.
            builder
                .ins()
                .iconst(types::I64, JsValue::Undefined.bits() as i64)
        }
        // `in` and `instanceof` have no numeric fast path: the property-key
        // conversion, the non-object TypeError and `@@hasInstance` user code
        // all belong to the shared binary helper, exactly as the interpreter.
        Op::In | Op::Instanceof => {
            for &id in &inst.args {
                if types.get(id as usize) == Some(&Type::Float) {
                    return Err(Unsupported::Step("opt:raw-float-boundary"));
                }
            }
            let disc = if inst.op == Op::In {
                BinaryOp::In
            } else {
                BinaryOp::Instanceof
            } as i64;
            let op_imm = builder.ins().iconst(types::I64, disc);
            let lhs = arg!(0);
            let rhs = arg!(1);
            call_helper(
                builder,
                helpers,
                abi,
                abi.sig_binary,
                Helper::BinarySlow,
                &[op_imm, lhs, rhs],
            )?
        }
        Op::Add
        | Op::Sub
        | Op::Mul
        | Op::Div
        | Op::Mod
        | Op::Pow
        | Op::BitAnd
        | Op::BitOr
        | Op::BitXor
        | Op::Shl
        | Op::Shr
        | Op::UShr
        | Op::Eq
        | Op::StrictEq
        | Op::Lt
        | Op::Le
        | Op::Gt
        | Op::Ge => {
            let disc = binary_op(inst.op).ok_or(Unsupported::Step("opt:binary"))?;
            let lhs_ty = types[inst.args[0] as usize];
            let rhs_ty = types[inst.args[1] as usize];
            let (lhs, rhs) = (arg!(0), arg!(1));
            // `x === undefined` (either order) is a bits comparison against the
            // unique `undefined` sentinel, so it needs no helper. Sound because
            // `undefined` is not a Number: no `+0`/`-0`/NaN aliasing applies,
            // and the type pass proves the constant side exactly.
            if inst.op == Op::StrictEq {
                let l_undef = types.get(inst.args[0] as usize) == Some(&Type::Undefined);
                let r_undef = types.get(inst.args[1] as usize) == Some(&Type::Undefined);
                if l_undef || r_undef {
                    let value = if l_undef { rhs } else { lhs };
                    let eq = builder.ins().icmp_imm_u(
                        IntCC::Equal,
                        value,
                        JsValue::Undefined.bits() as i64,
                    );
                    return Ok(canonical_bool(builder, eq));
                }
            }
            let numeric = matches!(
                inst.op,
                Op::Add | Op::Sub | Op::Mul | Op::Div | Op::Eq | Op::Lt | Op::Le | Op::Gt | Op::Ge
            );
            // With both operands proven Numbers (the narrowing pass), the
            // arithmetic/comparison is a bare f64 op with no tag check, no slow
            // block and no branch — the same shape the per-step path reaches
            // with a known-number operand. When only one side is proven, the
            // checked path still skips that side's tag check.
            let known_lhs = matches!(lhs_ty, Type::Number | Type::Int | Type::Float);
            let known_rhs = matches!(rhs_ty, Type::Number | Type::Int | Type::Float);
            let both_known = known_lhs && known_rhs;
            let known = numeric && both_known;
            // A raw float is not a canonical `Value` word; it may only feed
            // the bare numeric path, which consumes f64s directly. The unbox
            // pass canonicalizes every other use, so reaching here is a bug
            // (refuse rather than hand a NaN that decodes as a tag to a
            // helper or a tag test).
            let raw_operand = lhs_ty == Type::Float || rhs_ty == Type::Float;
            if raw_operand && !known {
                return Err(Unsupported::Step("opt:raw-float-boundary"));
            }
            if known {
                let lhs_native = value_of(values, inst.args[0])?;
                let rhs_native = value_of(values, inst.args[1])?;
                emit_bare_numeric(
                    builder,
                    inst.op,
                    lhs_native,
                    lhs_ty,
                    rhs_native,
                    rhs_ty,
                    inst.ty != Type::Float,
                )
            } else if numeric {
                call_numeric_binary(
                    builder,
                    helpers,
                    abi,
                    inst.op,
                    disc as i64,
                    (lhs, rhs, (known_lhs, known_rhs)),
                )?
            } else if inst.op == Op::Mod {
                // `%` needs the integer fast path the arithmetic ops do not: a
                // proven Number still has to satisfy the integrality, i32-range
                // and nonzero-divisor guards before `srem` is the spec's `fmod`.
                call_mod_int(builder, helpers, abi, disc as i64, lhs, rhs, both_known)?
            } else if matches!(
                inst.op,
                Op::BitAnd | Op::BitOr | Op::BitXor | Op::Shl | Op::Shr | Op::UShr
            ) {
                // An operand the typer proves an int32 rides in an i32 register
                // (no conversion); a `Number` operand truncates behind its
                // `|x| < 2^63` guard. An `Int` result stays i32, so a chain of
                // bit ops (a `| 0`/`& mask` chain) never round-trips through f64;
                // `>>>` (`UShr`, typed `Number`) converts back to a value word.
                let lhs_native = value_of(values, inst.args[0])?;
                let rhs_native = value_of(values, inst.args[1])?;
                let int_l = types.get(inst.args[0] as usize) == Some(&Type::Int);
                let int_r = types.get(inst.args[1] as usize) == Some(&Type::Int);
                call_int_binary(
                    builder,
                    helpers,
                    abi,
                    inst.op,
                    disc as i64,
                    lhs_native,
                    rhs_native,
                    known_lhs,
                    known_rhs,
                    int_l,
                    int_r,
                    inst.ty == Type::Int,
                )?
            } else if inst.op == Op::StrictEq && crate::strict_eq_inline_enabled() {
                emit_strict_eq(builder, helpers, abi, lhs, rhs)?
            } else {
                let op = builder.ins().iconst(types::I64, disc as i64);
                call_helper(
                    builder,
                    helpers,
                    abi,
                    abi.sig_binary,
                    Helper::BinarySlow,
                    &[op, lhs, rhs],
                )?
            }
        }
        // Wrapping i32 arithmetic (`IntAdd`/`IntSub`/`IntMul`): both operands are
        // i32 registers (the lift's register-body plan proved them int32), and
        // the op is exactly the spec's `ToInt32` of the f64 arithmetic, so it
        // stays in i32 with no conversion. That premise is the op's *contract*:
        // a pass that demotes a producer to a `Value` word (`narrow` does this
        // to a bit op whose slot the whole-body prover cannot pin, which a body
        // holding two copies of a loop — a hoist guard's guarded and general
        // copies — makes likely) leaves an `Int` op over word registers, where
        // `iadd` would compute on tag bits. Refuse instead of miscompiling.
        Op::IntAdd | Op::IntSub | Op::IntMul => {
            // `narrow` may demote the `ToInt32` producer feeding a wrapping i32
            // op to a `Value` word (a body with a hoist guard carries two
            // copies of its loop, so the whole-body prover cannot pin the
            // slot). Its contract is still `ToInt32` of each operand, so a
            // non-`Int` operand converts through the same checked `| 0` path
            // as a bit op instead of miscompiling on tag bits.
            let disc = binary_op(Op::BitOr).ok_or(Unsupported::Step("opt:int-operand"))? as i64;
            let to_i32 =
                |builder: &mut FunctionBuilder, id: ValueId| -> Result<ClifValue, Unsupported> {
                    let ty = types.get(id as usize).copied().unwrap_or(Type::Unknown);
                    if ty == Type::Int {
                        return value_of(values, id);
                    }
                    let known = matches!(ty, Type::Number | Type::Float);
                    let mut bits = value_of(values, id)?;
                    if ty == Type::Float {
                        bits = canon_double(builder, bits);
                    }
                    let zero = builder
                        .ins()
                        .iconst(types::I64, JsValue::Number(0.0).bits() as i64);
                    call_int_binary(
                        builder,
                        helpers,
                        abi,
                        Op::BitOr,
                        disc,
                        bits,
                        zero,
                        known,
                        true,
                        false,
                        false,
                        true,
                    )
                };
            let lhs = to_i32(builder, inst.args[0])?;
            let rhs = to_i32(builder, inst.args[1])?;
            match inst.op {
                Op::IntAdd => builder.ins().iadd(lhs, rhs),
                Op::IntSub => builder.ins().isub(lhs, rhs),
                _ => builder.ins().imul(lhs, rhs),
            }
        }
        Op::ToNumber | Op::Neg | Op::BitNot | Op::Not => {
            // `!b` on a proven Boolean `Value` is a flip of the canonical bits
            // — the `select` the branch terminator folds, no helper.
            if inst.op == Op::Not {
                if types.get(inst.args[0] as usize) == Some(&Type::Bool) {
                    let value = arg!(0);
                    let is_false = builder.ins().icmp_imm_u(
                        IntCC::Equal,
                        value,
                        JsValue::Boolean(false).bits() as i64,
                    );
                    return Ok(canonical_bool(builder, is_false));
                }
                // `!x` IS the falsiness of `x`, so a non-`Bool` operand needs no
                // helper either (see `emit_falsy`).
                let value = arg!(0);
                let falsy = emit_falsy(builder, helpers, abi, value)?;
                let flag = builder.ins().icmp_imm_u(IntCC::NotEqual, falsy, 0);
                return Ok(canonical_bool(builder, flag));
            }
            let disc = unary_op(inst.op).ok_or(Unsupported::Step("opt:unary"))?;
            let op = builder.ins().iconst(types::I64, disc as i64);
            let value = arg!(0);
            let res = call_helper(
                builder,
                helpers,
                abi,
                abi.sig_unary,
                Helper::UnarySlow,
                &[op, value],
            )?;
            // `~x` is typed `Int` (`narrow`); the helper answers a Number, so an
            // `Int` result must return to the i32 representation.
            if inst.ty == Type::Int {
                bits_to_int(builder, res)
            } else {
                res
            }
        }
        // A speculation guard. `args[0]` is the condition (exit when falsy),
        // `args[1..]` the live operand stack (bottom to top), and `imm` the
        // step to resume at. The deopt block mirrors the stack into the working
        // region, points the context and `vm.ip` at the resume step, and
        // returns `DISPATCH_DEOPT`; `run_jit_body` rebuilds `vm.stack` from the
        // region and the interpreter re-executes the step (see
        // `.notes/archive/perf/tier-resume-fidelity.md`). The continuation is a separate
        // block, so a guard may sit mid-block with the CFG intact.
        // The continuation is a separate block, so a guard may sit mid-block
        // with the CFG intact.
        Op::Check => {
            let resume = match inst.imm {
                Imm::CoreResume { ip, depth } => {
                    if depth as usize != inst.args.len().saturating_sub(1) {
                        return Err(Unsupported::Step("opt:core-resume-depth"));
                    }
                    GuardResume::Core { ip }
                }
                Imm::CoreInterp { ip, depth } => {
                    if depth as usize != inst.args.len().saturating_sub(1) {
                        return Err(Unsupported::Step("opt:core-interp-depth"));
                    }
                    GuardResume::CoreInterp { ip }
                }
                Imm::Int(step) => GuardResume::Step {
                    step,
                    reg_op: None,
                    counter: None,
                },
                _ => return Err(Unsupported::Step("opt:check")),
            };
            let cond = arg!(0);
            let truthy = if types.get(inst.args[0] as usize) == Some(&Type::Bool) {
                builder.ins().icmp_imm_u(
                    IntCC::NotEqual,
                    cond,
                    JsValue::Boolean(false).bits() as i64,
                )
            } else {
                let t = call_helper(
                    builder,
                    helpers,
                    abi,
                    abi.sig_bool,
                    Helper::ToBooleanSlow,
                    &[cond],
                )?;
                builder.ins().icmp_imm_u(IntCC::NotEqual, t, 0)
            };
            emit_guard(
                builder,
                abi,
                truthy,
                resume,
                &inst.args[1..],
                flushes,
                values,
            )?;
            builder
                .ins()
                .iconst(types::I64, JsValue::Undefined.bits() as i64)
        }
        // A type guard (`.notes/archive/perf/tier-typer.md` T1): `args[0]`'s runtime value
        // is asserted to have the result type, so a dominated op on it may
        // lower tag-free; the guarded value is the same bits re-typed, so the
        // success path emits no work. Only `Number` is checked for now — the
        // type the bare arithmetic path (`emit_bare_numeric`) keys on; any
        // other type is a refusal (the per-step path), never a silent guess.
        Op::GuardType => {
            // A step-lifted guard resumes the interpreter at a step; one inside
            // a fused register body resumes the interpreter at that step and the
            // body's op within it (`Imm::RegResume`); a core-lifted guard resumes
            // the core interpreter at a core instruction (`Imm::CoreResume`).
            let resume = match inst.imm {
                Imm::CoreResume { ip, depth } => {
                    if depth as usize != inst.args.len().saturating_sub(1) {
                        return Err(Unsupported::Step("opt:core-resume-depth"));
                    }
                    GuardResume::Core { ip }
                }
                Imm::Int(step) => GuardResume::Step {
                    step,
                    reg_op: None,
                    counter: None,
                },
                Imm::RegResume { step, op, counter } => GuardResume::Step {
                    step: step as i32,
                    reg_op: Some(op),
                    counter: (counter != u32::MAX).then_some(counter),
                },
                _ => return Err(Unsupported::Step("opt:guard")),
            };
            let value = arg!(0);
            let ok = match inst.ty {
                Type::Number => is_number(builder, value),
                _ => return Err(Unsupported::Step("opt:guard-type")),
            };
            emit_guard(builder, abi, ok, resume, &inst.args[1..], flushes, values)?;
            value
        }
        // A callee guard (I5c-2b): the success path is the callee value
        // unchanged; a mismatch retires the body via the same deopt block
        // `Op::GuardType` uses. `args[2..]` is the live operand stack.
        Op::GuardCallee => {
            let resume = match inst.imm {
                Imm::CoreResume { ip, depth } => {
                    if depth as usize != inst.args.len().saturating_sub(2) {
                        return Err(Unsupported::Step("opt:core-resume-depth"));
                    }
                    GuardResume::Core { ip }
                }
                Imm::Int(step) => GuardResume::Step {
                    step,
                    reg_op: None,
                    counter: None,
                },
                _ => return Err(Unsupported::Step("opt:guard-callee")),
            };
            if inst.args.len() < 2 {
                return Err(Unsupported::Step("opt:guard-callee"));
            }
            let callee = arg!(0);
            let expected = arg!(1);
            let ok = builder.ins().icmp(IntCC::Equal, callee, expected);
            emit_guard(builder, abi, ok, resume, &inst.args[2..], flushes, values)?;
            callee
        }
        // The `for (let ... in/of ...)` per-iteration environment, and the
        // block-scope exit / `typeof` that sit beside it: the same helpers the
        // per-step path calls. The enter forms read their payload (the binding
        // names) from the running body by step index.
        Op::PerIterEnter | Op::PerIterNext => {
            let Imm::Int(step) = inst.imm else {
                return Err(Unsupported::Step("opt:per-iter"));
            };
            let step = builder.ins().iconst(types::I64, step as i64);
            let helper = if inst.op == Op::PerIterEnter {
                Helper::EnterPerIteration
            } else {
                Helper::PerIteration
            };
            call_helper(builder, helpers, abi, abi.sig_bool, helper, &[step])?;
            builder
                .ins()
                .iconst(types::I64, JsValue::Undefined.bits() as i64)
        }
        Op::PerIterLoad => {
            let Imm::Context { depth, index } = inst.imm else {
                return Err(Unsupported::Step("opt:per-iter-load"));
            };
            if depth == 0 {
                emit_env_slot_read(builder, helpers, abi, index, false, Helper::LoadPerIter)?
            } else {
                let depth = builder.ins().iconst(types::I64, depth as i64);
                let index = builder.ins().iconst(types::I64, index as i64);
                call_helper(
                    builder,
                    helpers,
                    abi,
                    abi.sig_unary,
                    Helper::LoadPerIter,
                    &[depth, index],
                )?
            }
        }
        Op::PerIterStore => {
            let Imm::Context { depth, index } = inst.imm else {
                return Err(Unsupported::Step("opt:per-iter-store"));
            };
            let depth = builder.ins().iconst(types::I64, depth as i64);
            let index = builder.ins().iconst(types::I64, index as i64);
            let value = arg!(0);
            call_helper(
                builder,
                helpers,
                abi,
                abi.sig_binary,
                Helper::StorePerIter,
                &[depth, index, value],
            )?;
            builder
                .ins()
                .iconst(types::I64, JsValue::Undefined.bits() as i64)
        }
        Op::LeaveBlock => {
            call_helper(builder, helpers, abi, abi.sig_tdz, Helper::LeaveBlock, &[])?;
            builder
                .ins()
                .iconst(types::I64, JsValue::Undefined.bits() as i64)
        }
        Op::TypeofTop => {
            let value = arg!(0);
            call_helper(
                builder,
                helpers,
                abi,
                abi.sig_bool,
                Helper::TypeofTop,
                &[value],
            )?
        }
        // A callee identity comparison for a splice's mismatch branch: the same
        // bits comparison the callee guard makes, materialized as a value so the
        // splice can take the ordinary call instead of deopting.
        Op::CalleeEq => {
            let callee = arg!(0);
            let expected = arg!(1);
            let ok = builder.ins().icmp(IntCC::Equal, callee, expected);
            canonical_bool(builder, ok)
        }
        // A TDZ guard: throw when the slot holds the uninitialized marker. The
        // helper sets the pending error and the body bails with `undefined`,
        // which the runtime surfaces as the `ReferenceError` (mirrors the
        // per-step `emit_tdz_check`).
        Op::TdzCheck => {
            let Imm::Slot(slot) = &inst.imm else {
                return Err(Unsupported::Step("opt:tdz"));
            };
            let bits = builder.ins().load(
                types::I64,
                MemFlagsData::new(),
                abi.frame,
                Offset32::new((*slot as i32) * 8),
            );
            let is_uninit = builder.ins().icmp_imm_u(
                IntCC::Equal,
                bits,
                crux::value::UNINITIALIZED_BITS as i64,
            );
            let throw = builder.create_block();
            let cont = builder.create_block();
            builder.ins().brif(is_uninit, throw, &[], cont, &[]);
            builder.switch_to_block(throw);
            let f = helpers
                .get(Helper::TdzError)
                .ok_or(Unsupported::Helper(Helper::TdzError.name()))?;
            let callee = builder.ins().iconst(types::I64, f as i64);
            builder.ins().call_indirect(abi.sig_tdz, callee, &[abi.vm]);
            emit_error_exit(builder, abi);
            builder.seal_block(throw);
            builder.switch_to_block(cont);
            builder.seal_block(cont);
            builder
                .ins()
                .iconst(types::I64, JsValue::Undefined.bits() as i64)
        }
        Op::CompletionReset => {
            let undefined = builder
                .ins()
                .iconst(types::I64, JsValue::Undefined.bits() as i64);
            emit_completion_store(builder, abi.vm, undefined, true);
            undefined
        }
        Op::CompletionStore => {
            let value = arg!(0);
            emit_completion_store(builder, abi.vm, value, false);
            value
        }
        Op::CompletionNormalize => {
            emit_completion_normalize(builder, abi.vm);
            builder
                .ins()
                .iconst(types::I64, JsValue::Undefined.bits() as i64)
        }
        Op::SwitchDisc => {
            let value = arg!(0);
            let act = act_ptr(builder, abi.vm);
            builder.ins().store(
                MemFlagsData::new(),
                value,
                act,
                Offset32::new(ACT_SWITCH_DISC_OFFSET as i32),
            );
            let one = builder.ins().iconst(types::I8, 1);
            builder.ins().store(
                MemFlagsData::new(),
                one,
                act,
                Offset32::new(ACT_SWITCH_DISC_SET_OFFSET as i32),
            );
            builder
                .ins()
                .iconst(types::I64, JsValue::Undefined.bits() as i64)
        }
        // The inline strictly-equal switch test (mirrors the per-step
        // `emit_switch_test`): two Numbers compare as f64 (NaN unequal, +0 ===
        // -0), identical bits are the same value, and only distinct string/
        // BigInt boxes or a missing discriminant take the helper.
        Op::SwitchTest => {
            let Imm::Int(case) = inst.imm else {
                return Err(Unsupported::Step("opt:switch-test"));
            };
            let test = arg!(0);
            let act = act_ptr(builder, abi.vm);
            let set = builder.ins().load(
                types::I8,
                MemFlagsData::new(),
                act,
                Offset32::new(ACT_SWITCH_DISC_SET_OFFSET as i32),
            );
            let set_ok = builder.ins().icmp_imm_u(IntCC::NotEqual, set, 0);
            let disc = builder.ins().load(
                types::I64,
                MemFlagsData::new(),
                act,
                Offset32::new(ACT_SWITCH_DISC_OFFSET as i32),
            );
            let result = builder.declare_var(types::I64);
            let num = builder.create_block();
            let bits = builder.create_block();
            let same = builder.create_block();
            let helper_blk = builder.create_block();
            let done = builder.create_block();
            let disc_num = is_number(builder, disc);
            let test_num = is_number(builder, test);
            let both_num = builder.ins().band(disc_num, test_num);
            let compare = builder.create_block();
            builder.ins().brif(set_ok, compare, &[], helper_blk, &[]);
            builder.seal_block(compare);
            builder.switch_to_block(compare);
            builder.ins().brif(both_num, num, &[], bits, &[]);
            builder.seal_block(num);
            builder.switch_to_block(num);
            let a = value_as_f64(builder, disc);
            let b = value_as_f64(builder, test);
            let eq = builder.ins().fcmp(FloatCC::Equal, a, b);
            let eq_val = canonical_bool(builder, eq);
            builder.def_var(result, eq_val);
            builder.ins().jump(done, &[]);
            builder.seal_block(bits);
            builder.switch_to_block(bits);
            let same_bits = builder.ins().icmp(IntCC::Equal, disc, test);
            builder.ins().brif(same_bits, same, &[], helper_blk, &[]);
            builder.seal_block(same);
            builder.switch_to_block(same);
            let one = builder
                .ins()
                .iconst(types::I64, JsValue::Boolean(true).bits() as i64);
            builder.def_var(result, one);
            builder.ins().jump(done, &[]);
            builder.seal_block(helper_blk);
            builder.switch_to_block(helper_blk);
            let case_imm = builder.ins().iconst(types::I64, case as i64);
            let res = call_helper(
                builder,
                helpers,
                abi,
                abi.sig_unary,
                Helper::SwitchTest,
                &[case_imm, test],
            )?;
            let matched = builder.ins().icmp_imm_u(IntCC::NotEqual, res, 0);
            let matched_val = canonical_bool(builder, matched);
            builder.def_var(result, matched_val);
            builder.ins().jump(done, &[]);
            builder.seal_block(done);
            builder.switch_to_block(done);
            builder.use_var(result)
        }
        // A speculative member-value cell load (see `crate::cells`): the cell's
        // value for `(object.id, atom)`, loaded behind an object-tag check so a
        // non-Object receiver never dereferences. The value is only used under a
        // covering `Op::MemberGuard`, which re-validates the cell and its value.
        Op::MemberCellLoad => {
            let Imm::Atom(atom) = &inst.imm else {
                return Err(Unsupported::Step("opt:member-cell"));
            };
            let object = arg!(0);
            let name = builder.ins().iconst(types::I64, *atom as i64);
            let cells = builder.ins().load(
                types::I64,
                MemFlagsData::new(),
                abi.vm,
                Offset32::new(std::mem::offset_of!(JitCallContext, member_value_cells) as i32),
            );
            let result = builder.declare_var(types::I64);
            let dummy = builder
                .ins()
                .iconst(types::I64, JsValue::Undefined.bits() as i64);
            builder.def_var(result, dummy);
            let load = builder.create_block();
            // `length` on a string is an own virtual property (the helper serves
            // it straight from the string), so it has no prototype cell — the
            // lane would only add a probe before the helper.
            let string = (*atom != crux::string::length_atom()).then(|| builder.create_block());
            let merge = builder.create_block();
            let obj_ok = crate::cells::is_plain_object(builder, object);
            builder
                .ins()
                .brif(obj_ok, load, &[], string.unwrap_or(merge), &[]);
            builder.switch_to_block(load);
            let ptr = crate::cells::object_data_ptr(builder, object);
            let live_id = builder.ins().load(
                types::I64,
                MemFlagsData::new(),
                ptr,
                Offset32::new(std::mem::offset_of!(crux::JsObject, id) as i32),
            );
            let cell = crate::cells::member_value_cell_addr(builder, cells, live_id, name);
            let value = crate::cells::member_value_cell_value(builder, cell);
            builder.def_var(result, value);
            builder.ins().jump(merge, &[]);
            builder.seal_block(load);
            // A primitive string reads its non-index members off the realm's
            // %String.prototype% cell (see `string_proto_cell`); the value is
            // speculative, so the covering `Op::MemberGuard` re-validates it.
            if let Some(string) = string {
                builder.switch_to_block(string);
                let str_load = builder.create_block();
                let is_str = is_string(builder, object);
                let proto_bits = builder.ins().load(
                    types::I64,
                    MemFlagsData::new(),
                    abi.vm,
                    Offset32::new(
                        std::mem::offset_of!(JitCallContext, string_prototype_bits) as i32
                    ),
                );
                let has_proto = builder.ins().icmp_imm_u(IntCC::NotEqual, proto_bits, 0);
                let str_gate = builder.ins().band(is_str, has_proto);
                builder.ins().brif(str_gate, str_load, &[], merge, &[]);
                builder.seal_block(str_load);
                builder.switch_to_block(str_load);
                let (str_value, _) = crate::cells::string_proto_cell(builder, abi.vm, *atom, name);
                builder.def_var(result, str_value);
                builder.ins().jump(merge, &[]);
                builder.seal_block(string);
            }
            builder.switch_to_block(merge);
            builder.seal_block(merge);
            builder.use_var(result)
        }
        // The validity guard for a preceding `Op::MemberCellLoad`: when the cell
        // still matches `object`'s live id, name and generation and holds the
        // speculative value (arg 1), that value is the read; otherwise the full
        // `get_member_name` helper serves it. Never traps.
        Op::MemberGuard | Op::MemberRead => {
            let Imm::Atom(atom) = &inst.imm else {
                return Err(Unsupported::Step("opt:member-guard"));
            };
            let object = arg!(0);
            // `MemberGuard` re-checks the speculative load's value; `MemberRead`
            // (the fused load+guard) serves the validated cell's live value, so it
            // has no speculative operand and no re-check.
            let spec = if inst.op == Op::MemberGuard {
                Some(arg!(1))
            } else {
                None
            };
            let name = builder.ins().iconst(types::I64, *atom as i64);
            let cells = builder.ins().load(
                types::I64,
                MemFlagsData::new(),
                abi.vm,
                Offset32::new(std::mem::offset_of!(JitCallContext, member_value_cells) as i32),
            );
            let result = builder.declare_var(types::I64);
            let check = builder.create_block();
            // `length` on a string is an own virtual property with no prototype
            // cell, so it takes the narrow string-length helper instead.
            let string = (*atom != crux::string::length_atom()).then(|| builder.create_block());
            let mut string_len = None;
            let slow = builder.create_block();
            let merge = builder.create_block();
            // The per-site L0 record probe (fused `MemberRead` only): a direct
            // map-id record compare tried on a value-cell miss (see below),
            // before the shape/chain slow path.
            let l0_index =
                (inst.op == Op::MemberRead && prop_ic_enabled()).then(alloc_member_read_site);
            let l0_entry = l0_index.map(|_| builder.create_block());
            let obj_ok = crate::cells::is_plain_object(builder, object);
            let non_plain = match string {
                Some(block) => block,
                None if crate::string_length_fast_enabled() => {
                    let block = builder.create_block();
                    string_len = Some(block);
                    block
                }
                None => slow,
            };
            // The probe is placed AFTER the value cell (see the `check` miss
            // below), so it never taxes a warm single-object read; a
            // many-distinct-object read thrashes the object-id value cell, so it
            // reaches the probe and hits its map-keyed record with no hash.
            builder.ins().brif(obj_ok, check, &[], non_plain, &[]);
            builder.switch_to_block(check);
            let ptr = crate::cells::object_data_ptr(builder, object);
            let live_id = builder.ins().load(
                types::I64,
                MemFlagsData::new(),
                ptr,
                Offset32::new(std::mem::offset_of!(crux::JsObject, id) as i32),
            );
            let live_gen = builder.ins().load(
                types::I32,
                MemFlagsData::new(),
                ptr,
                Offset32::new(std::mem::offset_of!(crux::JsObject, generation) as i32),
            );
            let cell = crate::cells::member_value_cell_addr(builder, cells, live_id, name);
            let cell_ok =
                crate::cells::member_value_cell_valid(builder, cell, live_id, *atom, live_gen);
            let cell_value = crate::cells::member_value_cell_value(builder, cell);
            let ok = match spec {
                Some(spec) => {
                    let value_ok = builder.ins().icmp(IntCC::Equal, cell_value, spec);
                    builder.ins().band(cell_ok, value_ok)
                }
                None => cell_ok,
            };
            builder.def_var(result, spec.unwrap_or(cell_value));
            // On a value-cell miss, try the per-site L0 record BEFORE the slow
            // shape machinery. It lives after the value cell (not before) so a
            // warm single-object read never pays a doomed L0 probe: the value
            // cell is pre-warmed by the per-step tier, so an L0-first probe
            // would miss and never fill (its fill is downstream of the value
            // cell). Many-distinct-object reads thrash the object-id value cell,
            // so they reach L0 and hit its map-keyed record with no hash.
            let cell_miss = l0_entry.unwrap_or(slow);
            builder.ins().brif(ok, merge, &[], cell_miss, &[]);
            builder.seal_block(check);
            if let (Some(entry), Some(index)) = (l0_entry, l0_index) {
                emit_member_read_l0(
                    builder, abi, object, *atom, index, entry, slow, merge, result,
                );
            }
            // A primitive string re-validates the %String.prototype% cell the
            // speculative load read; a still-valid cell that holds the
            // speculative value is the read (see `string_proto_cell`).
            if let Some(string) = string {
                builder.switch_to_block(string);
                let str_check = builder.create_block();
                let is_str = is_string(builder, object);
                let proto_bits = builder.ins().load(
                    types::I64,
                    MemFlagsData::new(),
                    abi.vm,
                    Offset32::new(
                        std::mem::offset_of!(JitCallContext, string_prototype_bits) as i32
                    ),
                );
                let has_proto = builder.ins().icmp_imm_u(IntCC::NotEqual, proto_bits, 0);
                let str_gate = builder.ins().band(is_str, has_proto);
                builder.ins().brif(str_gate, str_check, &[], slow, &[]);
                builder.seal_block(str_check);
                builder.switch_to_block(str_check);
                let (str_value, str_cell_ok) =
                    crate::cells::string_proto_cell(builder, abi.vm, *atom, name);
                let str_ok = match spec {
                    Some(spec) => {
                        let str_value_ok = builder.ins().icmp(IntCC::Equal, str_value, spec);
                        builder.ins().band(str_cell_ok, str_value_ok)
                    }
                    None => str_cell_ok,
                };
                builder.def_var(result, spec.unwrap_or(str_value));
                builder.ins().brif(str_ok, merge, &[], slow, &[]);
                builder.seal_block(string);
            }
            if let Some(string_len) = string_len {
                // A String receiver serves `length` from the box through the
                // narrow helper; any other receiver falls to the general path.
                builder.switch_to_block(string_len);
                let is_str = is_string(builder, object);
                let str_len = builder.create_block();
                builder.ins().brif(is_str, str_len, &[], slow, &[]);
                builder.seal_block(str_len);
                builder.switch_to_block(str_len);
                let len = call_helper(
                    builder,
                    helpers,
                    abi,
                    abi.sig_bool,
                    Helper::StringLength,
                    &[object],
                )?;
                builder.def_var(result, len);
                builder.ins().jump(merge, &[]);
                builder.seal_block(string_len);
            }
            builder.switch_to_block(slow);
            // `slow` is reached both for a non-object receiver (the tag gate
            // above) and for a plain object whose value cell missed, so
            // re-check the tag before dereferencing — the map load below would
            // fault on a primitive.
            let map_present = builder.create_block();
            let map_hit = builder.create_block();
            let field = builder.create_block();
            let overflow = builder.create_block();
            let fallback = builder.create_block();
            let shape_done = builder.create_block();
            builder.append_block_param(shape_done, types::I64);
            let plain_here = crate::cells::is_plain_object(builder, object);
            let plain_entry = builder.create_block();
            let chain_entry = builder.create_block();
            let shape_probe = builder.create_block();
            builder
                .ins()
                .brif(plain_here, plain_entry, &[], fallback, &[]);
            builder.seal_block(slow);
            // A dense Array's `length` is the slots cell (the compiled dense
            // append updates it in machine code), so the own-property read
            // needs no helper and no generation-validated value cell.
            builder.switch_to_block(plain_entry);
            // One data pointer for both arms and for the chain probe below: the
            // tag was already checked here, so the probe can skip its own
            // object/function gate.
            let obj_ptr = crate::cells::object_data_ptr(builder, object);
            if *atom == crux::string::length_atom() {
                let dense = builder.ins().load(
                    types::I64,
                    MemFlagsData::new(),
                    obj_ptr,
                    Offset32::new(std::mem::offset_of!(crux::JsObject, array_dense) as i32),
                );
                let dense_ok = builder.ins().icmp_imm_u(IntCC::NotEqual, dense, 0);
                let len_hit = builder.create_block();
                // A typed array's `length` is a prototype accessor; the per-step
                // compiler serves it from the slots box (`emit_typed_array_
                // length_inline`), but the opt lift used to decline it to the
                // general helper on every read. Gate the receiver to a fixed
                // typed-array view (the mirror is cleared when an own `length`
                // shadows the accessor) and read `array_length` directly; any
                // non-fixed view (auto-length, detached, resizable) falls
                // through to the helper, which handles the live geometry.
                let typed_entry = builder.create_block();
                let typed_check = builder.create_block();
                let typed_hit = builder.create_block();
                builder.ins().brif(dense_ok, len_hit, &[], typed_entry, &[]);
                builder.seal_block(len_hit);
                builder.switch_to_block(len_hit);
                let slots_ptr = builder
                    .ins()
                    .iadd_imm_s(dense, crux::heap::GCBOX_DATA_OFFSET as i64);
                let length = builder.ins().load(
                    types::F64,
                    MemFlagsData::new(),
                    slots_ptr,
                    Offset32::new(std::mem::offset_of!(crux::object::ArraySlots, length) as i32),
                );
                let bits = builder
                    .ins()
                    .bitcast(types::I64, MemFlagsData::new(), length);
                builder.def_var(result, bits);
                builder.ins().jump(merge, &[]);
                builder.switch_to_block(typed_entry);
                let ta_slots = builder.ins().load(
                    types::I64,
                    MemFlagsData::new(),
                    obj_ptr,
                    Offset32::new(std::mem::offset_of!(crux::JsObject, typed_array) as i32),
                );
                let ta_ok = builder.ins().icmp_imm_u(IntCC::NotEqual, ta_slots, 0);
                builder
                    .ins()
                    .brif(ta_ok, typed_check, &[], chain_entry, &[]);
                builder.seal_block(typed_entry);
                builder.switch_to_block(typed_check);
                let ta_ptr = builder
                    .ins()
                    .iadd_imm_s(ta_slots, crux::heap::GCBOX_DATA_OFFSET as i64);
                let auto_len = builder.ins().load(
                    types::I8,
                    MemFlagsData::new(),
                    ta_ptr,
                    Offset32::new(
                        std::mem::offset_of!(crux::object::TypedArraySlots, auto_length) as i32,
                    ),
                );
                const TA_FLAGS_OFFSET: usize =
                    std::mem::offset_of!(crux::object::TypedArraySlots, buffer)
                        + std::mem::offset_of!(crux::typed_array::SharedBuffer, flags);
                let flags_addr = builder.ins().load(
                    types::I64,
                    MemFlagsData::new(),
                    ta_ptr,
                    Offset32::new(TA_FLAGS_OFFSET as i32),
                );
                let detached = builder.ins().load(
                    types::I8,
                    MemFlagsData::new(),
                    flags_addr,
                    Offset32::new(
                        std::mem::offset_of!(crux::typed_array::BufferFlags, detached) as i32,
                    ),
                );
                let resizable = builder.ins().load(
                    types::I8,
                    MemFlagsData::new(),
                    flags_addr,
                    Offset32::new(
                        std::mem::offset_of!(crux::typed_array::BufferFlags, resizable) as i32,
                    ),
                );
                let arr_len = builder.ins().load(
                    types::I64,
                    MemFlagsData::new(),
                    ta_ptr,
                    Offset32::new(
                        std::mem::offset_of!(crux::object::TypedArraySlots, array_length) as i32,
                    ),
                );
                let auto_ok = builder.ins().icmp_imm_u(IntCC::Equal, auto_len, 0);
                let det_ok = builder.ins().icmp_imm_u(IntCC::Equal, detached, 0);
                let res_ok = builder.ins().icmp_imm_u(IntCC::Equal, resizable, 0);
                let fixed = builder.ins().band(auto_ok, det_ok);
                let fixed = builder.ins().band(fixed, res_ok);
                builder.ins().brif(fixed, typed_hit, &[], chain_entry, &[]);
                builder.seal_block(typed_check);
                builder.seal_block(typed_hit);
                builder.switch_to_block(typed_hit);
                let len_f = crate::index_gate::number_from_index(builder, arr_len);
                let len_bits = builder
                    .ins()
                    .bitcast(types::I64, MemFlagsData::new(), len_f);
                builder.def_var(result, len_bits);
                builder.ins().jump(merge, &[]);
            } else {
                // The shape probe runs first: a map-described own property is
                // the common case for the object loops (many instances of one
                // shape), and the chain probe's gate would only bail on them.
                builder.ins().jump(shape_probe, &[]);
            }
            builder.switch_to_block(shape_probe);
            // The map-keyed shape fast path (the opt-tier mirror of
            // `compiler.rs::emit_member_cell_probe`'s `shape` arm). The value
            // cell above is keyed by the object id, so a loop over many
            // instances of one shape misses it on nearly every read; the map
            // cell is keyed by the shape's map, so every instance shares one
            // entry. A hit needs no per-object identity or generation (a map
            // id pins the descriptor layout; a structural change transitions
            // or drops the object off the map).
            let map_handle = builder.ins().load(
                types::I64,
                MemFlagsData::new(),
                obj_ptr,
                Offset32::new(std::mem::offset_of!(crux::JsObject, map) as i32),
            );
            let has_map = builder.ins().icmp_imm_u(IntCC::NotEqual, map_handle, 0);
            builder
                .ins()
                .brif(has_map, map_present, &[], chain_entry, &[]);
            builder.seal_block(shape_probe);
            builder.switch_to_block(map_present);
            let map_data = builder
                .ins()
                .iadd_imm_s(map_handle, crux::heap::GCBOX_DATA_OFFSET as i64);
            let map_id = builder.ins().load(
                types::I64,
                MemFlagsData::new(),
                map_data,
                Offset32::new(crux::map::MAP_ID_OFFSET as i32),
            );
            let map_cells = builder.ins().load(
                types::I64,
                MemFlagsData::new(),
                abi.vm,
                Offset32::new(std::mem::offset_of!(JitCallContext, member_map_cells) as i32),
            );
            let cell = crate::cells::member_map_cell_addr(builder, map_cells, map_id, name);
            let cell_map_id = builder.ins().load(
                types::I64,
                MemFlagsData::new(),
                cell,
                Offset32::new(std::mem::offset_of!(MemberMapCell, map_id) as i32),
            );
            let cell_name = builder.ins().load(
                types::I32,
                MemFlagsData::new(),
                cell,
                Offset32::new(std::mem::offset_of!(MemberMapCell, name) as i32),
            );
            let field_slot = builder.ins().load(
                types::I64,
                MemFlagsData::new(),
                cell,
                Offset32::new(std::mem::offset_of!(MemberMapCell, slot) as i32),
            );
            let map_ok = builder.ins().icmp(IntCC::Equal, cell_map_id, map_id);
            let name_ok = builder
                .ins()
                .icmp_imm_u(IntCC::Equal, cell_name, *atom as i64);
            let described = builder.ins().band(map_ok, name_ok);
            builder
                .ins()
                .brif(described, map_hit, &[], chain_entry, &[]);
            builder.seal_block(map_present);
            builder.switch_to_block(map_hit);
            let slot_inline = builder.ins().icmp_imm_u(
                IntCC::UnsignedLessThan,
                field_slot,
                crux::object::INLINE_FIELDS as i64,
            );
            builder.ins().brif(slot_inline, field, &[], overflow, &[]);
            builder.seal_block(map_hit);
            builder.switch_to_block(field);
            let field_bytes = builder.ins().ishl_imm_u(field_slot, 3);
            let field_base = builder.ins().iadd_imm_s(
                obj_ptr,
                std::mem::offset_of!(crux::JsObject, in_fields) as i64,
            );
            let field_addr = builder.ins().iadd(field_base, field_bytes);
            let field_value = builder.ins().load(
                types::I64,
                MemFlagsData::new(),
                field_addr,
                Offset32::new(0),
            );
            let is_hole = builder.ins().icmp_imm_u(
                IntCC::Equal,
                field_value,
                crux::value::UNINITIALIZED_BITS as i64,
            );
            match l0_index {
                Some(index) => {
                    // Fill the L0 record from the resolved shape so the next
                    // same-shape read is served by the direct record compare. A
                    // hole is not a written data field, so it skips the fill and
                    // keeps the chain fallback (a filled hole would only thrash).
                    // The write goes through a cold helper: an inline `store` in
                    // this branch trips a Cranelift egraph bug (`elaborate.rs`
                    // "elaborating effectful instructions").
                    let fill = builder.create_block();
                    builder.ins().brif(is_hole, chain_entry, &[], fill, &[]);
                    builder.seal_block(field);
                    builder.switch_to_block(fill);
                    // A FRESH local record address, not one carried across the
                    // slow path from the probe block: using a value that flows
                    // from the probe into this deep call-bearing block trips a
                    // Cranelift egraph bug.
                    let table = builder.ins().load(
                        types::I64,
                        MemFlagsData::new(),
                        abi.vm,
                        Offset32::new(
                            std::mem::offset_of!(JitCallContext, member_read_records) as i32
                        ),
                    );
                    let rec = builder.ins().iadd_imm_s(
                        table,
                        (index * std::mem::size_of::<MemberReadRecord>()) as i64,
                    );
                    let name64 = builder.ins().iconst(types::I64, *atom as i64);
                    let _ = call_helper(
                        builder,
                        helpers,
                        abi,
                        abi.sig_record_fill,
                        Helper::FillMemberReadRecord,
                        &[rec, map_id, field_slot, name64],
                    )?;
                    builder.ins().jump(shape_done, &[field_value.into()]);
                    builder.seal_block(fill);
                }
                None => {
                    builder.ins().brif(
                        is_hole,
                        chain_entry,
                        &[],
                        shape_done,
                        &[field_value.into()],
                    );
                    builder.seal_block(field);
                }
            }
            builder.switch_to_block(overflow);
            let slot_value = call_helper(
                builder,
                helpers,
                abi,
                abi.sig_binary,
                Helper::GetMemberMapSlot,
                &[object, name, field_slot],
            )?;
            builder.ins().jump(shape_done, &[slot_value.into()]);
            builder.seal_block(overflow);
            // The prototype-method read last: a dense Array with no
            // string-keyed own property resolves through the shared chain
            // cell. Reached only after the own-shape probe declines (a method
            // read), so the object loops pay no chain-probe gate.
            builder.seal_block(chain_entry);
            let ptr = if crate::opt::chain_slim_enabled() {
                Some(obj_ptr)
            } else {
                None
            };
            emit_chain_probe(
                builder,
                abi,
                object,
                *atom,
                chain_entry,
                merge,
                fallback,
                result,
                ptr,
            );
            builder.switch_to_block(fallback);
            let res = call_helper(
                builder,
                helpers,
                abi,
                abi.sig_unary,
                Helper::GetMemberName,
                &[object, name],
            )?;
            builder.ins().jump(shape_done, &[res.into()]);
            builder.seal_block(fallback);
            builder.switch_to_block(shape_done);
            let shape_value = builder.block_params(shape_done)[0];
            builder.def_var(result, shape_value);
            builder.ins().jump(merge, &[]);
            builder.seal_block(shape_done);
            builder.switch_to_block(merge);
            builder.seal_block(merge);
            builder.use_var(result)
        }
        // A lifted `o.x`: the same `get_member_name` helper the per-step path
        // calls on its slow path, so an optimizing body and a per-step one mean
        // the same thing at the call boundary.
        Op::MemberLoad => {
            let Imm::Atom(atom) = &inst.imm else {
                return Err(Unsupported::Step("opt:member"));
            };
            let object = arg!(0);
            // An index-like atom never reaches the chain probe: an own dense
            // element can appear without touching `named_version`, so those
            // reads keep the exact helper (the element paths serve them).
            if crux::object::is_canonical_index_key(&crux::PropertyKey::String(*atom)) {
                let name = builder.ins().iconst(types::I64, *atom as i64);
                call_helper(
                    builder,
                    helpers,
                    abi,
                    abi.sig_unary,
                    Helper::GetMemberName,
                    &[object, name],
                )?
            } else {
                emit_member_chain_read(builder, helpers, abi, object, *atom)?
            }
        }
        // A lifted member store (`o.x = v`): the validated store — the
        // member-value cell probe → the narrow `set_member_slot`, falling back
        // to the full `set_member_name` helper. `args = [object, value]`,
        // `Imm::Atom(name)`; effect-only.
        Op::MemberStore => {
            let Imm::Atom(atom) = &inst.imm else {
                return Err(Unsupported::Step("opt:member-store"));
            };
            let object = arg!(0);
            let value = arg!(1);
            let store_site = prop_ic_enabled().then(alloc_member_store_site);
            emit_member_store(builder, helpers, abi, object, value, *atom, store_site)?;
            builder
                .ins()
                .iconst(types::I64, JsValue::Undefined.bits() as i64)
        }
        // A lifted `o.x++` / `o.x--`: a Number old value updates inline
        // (`ToNumeric(old) == old`) and stores through the validated named
        // store; the result is the new value for the prefix form and the old
        // value for the postfix form. Anything else (a BigInt, a string/object
        // needing a user-code `valueOf`) takes the runtime helper, which applies
        // `update_value` and the general [[Set]] machinery.
        Op::MemberUpdate => {
            let Imm::MemberUpdate { name, op, prefix } = inst.imm else {
                return Err(Unsupported::Step("opt:member-update"));
            };
            let object = arg!(0);
            let old = arg!(1);
            let result = builder.declare_var(types::I64);
            let fast = builder.create_block();
            let slow = builder.create_block();
            let merge = builder.create_block();
            let is_num = is_number(builder, old);
            builder.ins().brif(is_num, fast, &[], slow, &[]);
            builder.switch_to_block(fast);
            let num = value_as_f64(builder, old);
            let delta = if op == UpdateOp::Increment as i32 {
                1.0
            } else {
                -1.0
            };
            let delta = builder.ins().f64const(delta);
            let new_f = builder.ins().fadd(num, delta);
            let bits = builder
                .ins()
                .bitcast(types::I64, MemFlagsData::new(), new_f);
            let new = canon_double(builder, bits);
            let store_site = prop_ic_enabled().then(alloc_member_store_site);
            emit_member_store(builder, helpers, abi, object, new, name, store_site)?;
            let fast_result = if prefix { new } else { old };
            builder.def_var(result, fast_result);
            builder.ins().jump(merge, &[]);
            builder.switch_to_block(slow);
            let op_imm = builder.ins().iconst(types::I64, i64::from(op));
            let prefix_imm = builder.ins().iconst(types::I64, i64::from(prefix));
            let name_imm = builder.ins().iconst(types::I64, i64::from(name));
            let slow_res = call_helper(
                builder,
                helpers,
                abi,
                abi.sig_call_slow,
                Helper::UpdateMemberName,
                &[op_imm, prefix_imm, object, name_imm, old],
            )?;
            builder.def_var(result, slow_res);
            builder.ins().jump(merge, &[]);
            builder.seal_block(fast);
            builder.seal_block(slow);
            builder.switch_to_block(merge);
            builder.seal_block(merge);
            builder.use_var(result)
        }
        // The prepared write key for a computed compound read/write
        // (`a[k] += v`, `a[k]++`): `args = [object, key]`, result the key shared
        // by the covering `ElementLoad` and `ElementStore`. A nullish receiver
        // throws before any conversion (spec 13.3.3 step 3 precedes step 6); an
        // Object/Function key runs `ToPropertyKey` exactly once; a primitive key
        // passes through raw so the read keeps its inline numeric-index path.
        Op::ElementKey => {
            let object = arg!(0);
            let key = arg!(1);
            let undef = builder
                .ins()
                .iconst(types::I64, JsValue::Undefined.bits() as i64);
            let null = builder
                .ins()
                .iconst(types::I64, JsValue::Null.bits() as i64);
            let is_undef = builder.ins().icmp(IntCC::Equal, object, undef);
            let is_null = builder.ins().icmp(IntCC::Equal, object, null);
            let nullish = builder.ins().bor(is_undef, is_null);
            let ktest = builder.create_block();
            let throw_blk = builder.create_block();
            let convert = builder.create_block();
            let prim = builder.create_block();
            let merge = builder.create_block();
            builder.append_block_param(merge, types::I64);
            builder.ins().brif(nullish, throw_blk, &[], ktest, &[]);
            // Nullish: the read helper raises the receiver's TypeError itself.
            builder.switch_to_block(throw_blk);
            let _ = call_helper(
                builder,
                helpers,
                abi,
                abi.sig_unary,
                Helper::GetMemberComputed,
                &[object, key],
            )?;
            // `call_helper` left us in its continuation; the helper always errors
            // on a nullish receiver, so this edge is dead but needs a terminator.
            let dead = builder
                .ins()
                .iconst(types::I64, JsValue::Undefined.bits() as i64);
            builder.ins().jump(merge, &[dead.into()]);
            builder.seal_block(throw_blk);
            builder.switch_to_block(ktest);
            let needs = is_object_or_function(builder, key);
            builder.ins().brif(needs, convert, &[], prim, &[]);
            builder.seal_block(ktest);
            builder.switch_to_block(convert);
            let converted = call_helper(
                builder,
                helpers,
                abi,
                abi.sig_bool,
                Helper::ObjectKeyToPropertyKey,
                &[key],
            )?;
            builder.ins().jump(merge, &[converted.into()]);
            builder.seal_block(convert);
            builder.switch_to_block(prim);
            builder.ins().jump(merge, &[key.into()]);
            builder.seal_block(prim);
            builder.switch_to_block(merge);
            builder.seal_block(merge);
            builder.block_params(merge)[0]
        }
        // A lifted `o[k]`: the inline dense element read (the read mirror of
        // the append), falling back to `get_member_computed` for every other
        // receiver, key, or a hole.
        Op::ElementLoad => {
            let object = arg!(0);
            // The key reaches the dense/typed arms as its native register when it
            // is a proven int32 (the canonical-index gate collapses to a sign
            // extension); every other type keeps the `Value` word the cold arms
            // and the helper take.
            let key_id = inst.args[1];
            let key_ty = types.get(key_id as usize).copied().unwrap_or(Type::Unknown);
            let key_int = key_ty == Type::Int && crate::opt::elem_int_enabled();
            let key = if key_int {
                value_of(values, key_id)?
            } else {
                arg!(1)
            };
            emit_element_read(builder, helpers, abi, object, key, key_int)?
        }
        // A lifted `a[k] = v`: the inline dense-Array element store (the write
        // mirror of `emit_element_read`), falling back to `set_member_computed`
        // for every other receiver, key, or a hole. `args = [object, key,
        // value]`; effect-only.
        Op::ElementStore => {
            let object = arg!(0);
            // The key rides in its own register when it is a proven int32 (see
            // `Op::ElementLoad` and `emit_element_store`); every other type keeps
            // the `Value` word the cold paths and the helper take.
            let key_id = inst.args[1];
            let key_ty = types.get(key_id as usize).copied().unwrap_or(Type::Unknown);
            let key_int = key_ty == Type::Int && crate::opt::elem_int_enabled();
            let key = if key_int {
                value_of(values, key_id)?
            } else {
                arg!(1)
            };
            let value = arg!(2);
            emit_element_store(builder, helpers, abi, object, key, key_int, value)?;
            builder
                .ins()
                .iconst(types::I64, JsValue::Undefined.bits() as i64)
        }
        // A lifted `LoadGlobal`: the inline direct-mapped global-value cell (the
        // read mirror of the per-step `emit_global_read`), falling back to the
        // `get_global` helper on a miss.
        Op::GlobalLoad => {
            let Imm::Atom(atom) = &inst.imm else {
                return Err(Unsupported::Step("opt:global"));
            };
            emit_global_read(builder, helpers, abi, *atom, false, Helper::GetGlobal)?
        }
        Op::GlobalStore => {
            let Imm::Atom(atom) = &inst.imm else {
                return Err(Unsupported::Step("opt:global-store"));
            };
            let value = arg!(0);
            let name_imm = builder.ins().iconst(types::I64, *atom as i64);
            let global = builder.ins().load(
                types::I64,
                MemFlagsData::new(),
                abi.vm,
                Offset32::new(std::mem::offset_of!(JitCallContext, global_object) as i32),
            );
            let cells = builder.ins().load(
                types::I64,
                MemFlagsData::new(),
                abi.vm,
                Offset32::new(std::mem::offset_of!(JitCallContext, global_value_cells) as i32),
            );
            let result = builder.declare_var(types::I64);
            let probe = builder.create_block();
            let fast = builder.create_block();
            let slow = builder.create_block();
            let merge = builder.create_block();
            let has_global = builder.ins().icmp_imm_u(IntCC::NotEqual, global, 0);
            builder.ins().brif(has_global, probe, &[], slow, &[]);
            builder.switch_to_block(probe);
            let live_id = builder.ins().load(
                types::I64,
                MemFlagsData::new(),
                global,
                Offset32::new(std::mem::offset_of!(crux::JsObject, id) as i32),
            );
            let live_gen = builder.ins().load(
                types::I32,
                MemFlagsData::new(),
                global,
                Offset32::new(std::mem::offset_of!(crux::JsObject, generation) as i32),
            );
            let cell = builder.ins().iadd_imm_s(
                cells,
                ((*atom as usize & (GLOBAL_CELLS - 1)) * std::mem::size_of::<GlobalValueCell>())
                    as i64,
            );
            let cell_name = builder.ins().load(
                types::I32,
                MemFlagsData::new(),
                cell,
                Offset32::new(std::mem::offset_of!(GlobalValueCell, name) as i32),
            );
            let cell_id = builder.ins().load(
                types::I64,
                MemFlagsData::new(),
                cell,
                Offset32::new(std::mem::offset_of!(GlobalValueCell, global_id) as i32),
            );
            let cell_gen = builder.ins().load(
                types::I32,
                MemFlagsData::new(),
                cell,
                Offset32::new(std::mem::offset_of!(GlobalValueCell, generation) as i32),
            );
            let cell_slot = builder.ins().load(
                types::I32,
                MemFlagsData::new(),
                cell,
                Offset32::new(std::mem::offset_of!(GlobalValueCell, slot) as i32),
            );
            let name_ok = builder
                .ins()
                .icmp_imm_u(IntCC::Equal, cell_name, *atom as i64);
            let id_ok = builder.ins().icmp(IntCC::Equal, cell_id, live_id);
            let gen_ok = builder.ins().icmp(IntCC::Equal, cell_gen, live_gen);
            let cell_slot_64 = builder.ins().uextend(types::I64, cell_slot);
            let slot_ok = builder
                .ins()
                .icmp_imm_u(IntCC::NotEqual, cell_slot_64, u32::MAX as i64);
            let ok = builder.ins().band(name_ok, id_ok);
            let ok = builder.ins().band(ok, gen_ok);
            let ok = builder.ins().band(ok, slot_ok);
            builder.ins().brif(ok, fast, &[], slow, &[]);
            builder.seal_block(probe);
            builder.switch_to_block(fast);
            builder.ins().store(
                MemFlagsData::new(),
                value,
                cell,
                Offset32::new(std::mem::offset_of!(GlobalValueCell, value) as i32),
            );
            let stored = call_helper(
                builder,
                helpers,
                abi,
                abi.sig_binary,
                Helper::SetGlobalSlot,
                &[name_imm, cell_slot_64, value],
            )?;
            builder.def_var(result, stored);
            builder.ins().jump(merge, &[]);
            builder.seal_block(fast);
            builder.seal_block(slow);
            builder.switch_to_block(slow);
            let res = call_helper(
                builder,
                helpers,
                abi,
                abi.sig_unary,
                Helper::SetGlobal,
                &[name_imm, value],
            )?;
            builder.def_var(result, res);
            builder.ins().jump(merge, &[]);
            builder.seal_block(merge);
            builder.switch_to_block(merge);
            builder.use_var(result)
        }
        // A lifted `LoadIdent` (an env-resolved global read, `BindingLoc::Env`):
        // the same inline cell probe, gated on the ctx's `globals_unshadowed` (a
        // hit returns the GLOBAL binding's value, so the body's own reads must not
        // be shadowed by its chain), falling back to the `load_ident` helper.
        Op::IdentLoad => {
            let Imm::Atom(atom) = &inst.imm else {
                return Err(Unsupported::Step("opt:ident"));
            };
            emit_global_read(builder, helpers, abi, *atom, true, Helper::LoadIdent)?
        }
        // A lifted `LoadContextSlot`: the depth-0 run cache, else the shared
        // env-walk helper. `Imm::Context` carries (depth, index).
        Op::ContextLoad => {
            let Imm::Context { depth, index } = &inst.imm else {
                return Err(Unsupported::Step("opt:context"));
            };
            if *depth == 0 {
                emit_context_read(builder, helpers, abi, *index)?
            } else {
                let depth = builder.ins().iconst(types::I64, *depth as i64);
                let slot = builder.ins().iconst(types::I64, *index as i64);
                call_helper(
                    builder,
                    helpers,
                    abi,
                    abi.sig_unary,
                    Helper::LoadContext,
                    &[depth, slot],
                )?
            }
        }
        // A lifted `StoreContextSlot`: `args = [value]`.
        Op::ContextStore => {
            let Imm::Context { depth, index } = &inst.imm else {
                return Err(Unsupported::Step("opt:context"));
            };
            let value = arg!(0);
            let depth = builder.ins().iconst(types::I64, *depth as i64);
            let slot = builder.ins().iconst(types::I64, *index as i64);
            call_helper(
                builder,
                helpers,
                abi,
                abi.sig_binary,
                Helper::StoreContext,
                &[depth, slot, value],
            )?;
            builder
                .ins()
                .iconst(types::I64, JsValue::Undefined.bits() as i64)
        }
        // A fused context-slot update (`LoadContext` + `UpdateValue` +
        // `StoreContext` lowered from `UpdateContextSlot`, or the per-iteration
        // triple): the shared update helper applies ToNumeric and the TDZ/
        // const checks and returns the prefix new / postfix old value.
        Op::ContextUpdate | Op::PerIterUpdate => {
            let Imm::ContextUpdate {
                depth,
                index,
                op,
                prefix,
            } = inst.imm
            else {
                return Err(Unsupported::Step("opt:context-update"));
            };
            let depth = builder.ins().iconst(types::I64, depth as i64);
            let index = builder.ins().iconst(types::I64, index as i64);
            let op_imm = builder.ins().iconst(types::I64, op as i64);
            let prefix_imm = builder.ins().iconst(types::I64, if prefix { 1 } else { 0 });
            let helper = if inst.op == Op::ContextUpdate {
                Helper::UpdateContext
            } else {
                Helper::UpdatePerIter
            };
            call_helper(
                builder,
                helpers,
                abi,
                abi.sig_quaternary,
                helper,
                &[depth, index, op_imm, prefix_imm],
            )?
        }
        // A lifted `InitContextSlot`: `args = [value]` (depth 0).
        Op::ContextInit => {
            let Imm::Context { index, .. } = &inst.imm else {
                return Err(Unsupported::Step("opt:context"));
            };
            let value = arg!(0);
            let slot = builder.ins().iconst(types::I64, *index as i64);
            call_helper(
                builder,
                helpers,
                abi,
                abi.sig_unary,
                Helper::InitContext,
                &[slot, value],
            )?;
            builder
                .ins()
                .iconst(types::I64, JsValue::Undefined.bits() as i64)
        }
        // The template-literal literals (`PushStr`/`TemplateSub`/
        // `TemplateJoin`) and `TaggedTemplate`: the same helpers the
        // per-step route calls, with the quasi payload read back from the
        // running body by step index.
        Op::StringPush => {
            let Imm::Int(step) = &inst.imm else {
                return Err(Unsupported::Step("opt:string"));
            };
            let step_imm = builder.ins().iconst(types::I64, *step as i64);
            call_helper(
                builder,
                helpers,
                abi,
                abi.sig_bool,
                Helper::PushStr,
                &[step_imm],
            )?
        }
        Op::StringSub => {
            let value = arg!(0);
            call_helper(
                builder,
                helpers,
                abi,
                abi.sig_bool,
                Helper::TemplateSub,
                &[value],
            )?
        }
        Op::StringTemplate => {
            let Imm::Int(step) = &inst.imm else {
                return Err(Unsupported::Step("opt:string"));
            };
            let mut values = Vec::with_capacity(inst.args.len());
            for i in 0..inst.args.len() {
                values.push(arg!(i));
            }
            emit_template_join(builder, helpers, abi, *step, &values)?
        }
        Op::TaggedTemplate => {
            let Imm::Int(step) = &inst.imm else {
                return Err(Unsupported::Step("opt:tagged-template"));
            };
            let this = arg!(0);
            let tag = arg!(1);
            let step_imm = builder.ins().iconst(types::I64, *step as i64);
            call_helper(
                builder,
                helpers,
                abi,
                abi.sig_binary,
                Helper::TaggedTemplate,
                &[tag, this, step_imm],
            )?
        }
        // A lifted `CreateFunction`/`FunctionDeclInit`: the closure helper
        // reads the step's payload by index (the same helpers the per-step path
        // calls) and instantiates against the current lexical environment.
        Op::NewClosure => {
            let Imm::Int(step) = &inst.imm else {
                return Err(Unsupported::Step("opt:closure"));
            };
            let step_imm = builder.ins().iconst(types::I64, *step as i64);
            call_helper(
                builder,
                helpers,
                abi,
                abi.sig_bool,
                Helper::CreateFunction,
                &[step_imm],
            )?
        }
        Op::FunctionDecl => {
            let Imm::Int(step) = &inst.imm else {
                return Err(Unsupported::Step("opt:closure"));
            };
            let step_imm = builder.ins().iconst(types::I64, *step as i64);
            call_helper(
                builder,
                helpers,
                abi,
                abi.sig_bool,
                Helper::CreateFunctionDecl,
                &[step_imm],
            )?;
            builder
                .ins()
                .iconst(types::I64, JsValue::Undefined.bits() as i64)
        }
        // A general call (I5c-0 launcher, G lane): `args = [this, callee,
        // a1..aN]`. The args materialize at the working-region base and the
        // call lowers through [`emit_leaf_call`] — the per-step leaf-call lane
        // (record gate, probe, in-frame/env/certified lanes, `call_slow`
        // fallback) — so a certified leaf callee inlines in machine code
        // instead of paying `call_slow` per iteration.
        Op::Call => {
            if inst.args.len() < 2 {
                return Err(Unsupported::Step("opt:call"));
            }
            #[cfg(test)]
            OPT_CALLS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let this = arg!(0);
            let callee = arg!(1);
            let argc = inst.args.len() - 2;
            for k in 0..argc {
                let a = arg!(2 + k);
                builder.ins().store(
                    MemFlagsData::new(),
                    a,
                    abi.work,
                    Offset32::new((k * 8) as i32),
                );
            }
            let argc_imm = builder.ins().iconst(types::I64, argc as i64);
            let step = match inst.imm {
                Imm::Int(step) => step as u64,
                _ => u64::MAX,
            };
            emit_leaf_call(
                builder, helpers, abi, callee, this, abi.work, argc_imm, step,
            )?
        }
        // A lifted `Function.prototype.apply`/`call` site: `args = [callee,
        // resolved, thisArg, a1..aN]`, `imm` = 0 (apply) or 1 (call). The
        // arguments materialize at the working-region base and the shared
        // `call_apply` helper runs the intrinsic check and the direct call.
        Op::CallApply => {
            if inst.args.len() < 2 {
                return Err(Unsupported::Step("opt:call-apply"));
            }
            let Imm::Int(kind) = inst.imm else {
                return Err(Unsupported::Step("opt:call-apply"));
            };
            let callee = arg!(0);
            let resolved = arg!(1);
            let argc = inst.args.len() - 2;
            for k in 0..argc {
                let a = arg!(2 + k);
                builder.ins().store(
                    MemFlagsData::new(),
                    a,
                    abi.work,
                    Offset32::new((k * 8) as i32),
                );
            }
            let argc_imm = builder.ins().iconst(types::I64, argc as i64);
            let kind_imm = builder.ins().iconst(types::I64, kind as i64);
            // The inline intrinsic fast path (mirrors the per-step `CallApply`
            // lowering): the realm's `apply`/`call` identity and a function
            // receiver rebuild the direct-call layout in machine code and enter
            // the shared leaf/certified call lanes; every other shape (a
            // shadowed apply/call or non-function receiver) falls to the
            // `call_apply` helper, which keeps its exact TypeError.
            let result = builder.declare_var(types::I64);
            let fast = builder.create_block();
            let slow = builder.create_block();
            let merge = builder.create_block();
            let intrinsic_offset = if kind == 0 {
                std::mem::offset_of!(JitCallContext, apply_builtin_bits)
            } else {
                std::mem::offset_of!(JitCallContext, call_builtin_bits)
            };
            let intrinsic = builder.ins().load(
                types::I64,
                MemFlagsData::new(),
                abi.vm,
                Offset32::new(intrinsic_offset as i32),
            );
            let is_intrinsic = builder.ins().icmp(IntCC::Equal, resolved, intrinsic);
            let is_fn = crate::cells::is_function(builder, callee);
            let gate = builder.ins().band(is_intrinsic, is_fn);
            builder.ins().brif(gate, fast, &[], slow, &[]);
            builder.switch_to_block(fast);
            let undef_bits = JsValue::Undefined.bits() as i64;
            let undef = builder.ins().iconst(types::I64, undef_bits);
            let this = if argc == 0 {
                undef
            } else {
                builder
                    .ins()
                    .load(types::I64, MemFlagsData::new(), abi.work, Offset32::new(0))
            };
            if kind == 1 {
                let (args_ptr, count) = if argc <= 1 {
                    (abi.work, builder.ins().iconst(types::I64, 0))
                } else {
                    let ptr = builder.ins().iadd_imm_s(abi.work, 8);
                    let count = builder.ins().iconst(types::I64, (argc - 1) as i64);
                    (ptr, count)
                };
                let value = emit_leaf_call(
                    builder,
                    helpers,
                    abi,
                    callee,
                    this,
                    args_ptr,
                    count,
                    u64::MAX,
                )?;
                builder.def_var(result, value);
                builder.ins().jump(merge, &[]);
                builder.seal_block(fast);
            } else {
                let arg_array = if argc >= 2 {
                    builder
                        .ins()
                        .load(types::I64, MemFlagsData::new(), abi.work, Offset32::new(8))
                } else {
                    undef
                };
                let null_bits = JsValue::Null.bits() as i64;
                let is_undef = builder
                    .ins()
                    .icmp_imm_u(IntCC::Equal, arg_array, undef_bits);
                let is_null = builder.ins().icmp_imm_u(IntCC::Equal, arg_array, null_bits);
                let nullish = builder.ins().bor(is_undef, is_null);
                let zero_blk = builder.create_block();
                let fill_blk = builder.create_block();
                builder.ins().brif(nullish, zero_blk, &[], fill_blk, &[]);
                builder.seal_block(fast);
                builder.switch_to_block(zero_blk);
                let zero = builder.ins().iconst(types::I64, 0);
                let value = emit_leaf_call(
                    builder,
                    helpers,
                    abi,
                    callee,
                    this,
                    abi.work,
                    zero,
                    u64::MAX,
                )?;
                builder.def_var(result, value);
                builder.ins().jump(merge, &[]);
                builder.seal_block(zero_blk);
                builder.switch_to_block(fill_blk);
                let count = call_helper(
                    builder,
                    helpers,
                    abi,
                    abi.sig_unary,
                    Helper::ApplyArgsFill,
                    &[arg_array, abi.work],
                )?;
                let not_fast = builder
                    .ins()
                    .icmp_imm_u(IntCC::Equal, count, u64::MAX as i64);
                let filled_blk = builder.create_block();
                builder.ins().brif(not_fast, slow, &[], filled_blk, &[]);
                builder.switch_to_block(filled_blk);
                let value = emit_leaf_call(
                    builder,
                    helpers,
                    abi,
                    callee,
                    this,
                    abi.work,
                    count,
                    u64::MAX,
                )?;
                builder.def_var(result, value);
                builder.ins().jump(merge, &[]);
                builder.seal_block(filled_blk);
            }
            builder.switch_to_block(slow);
            let value = call_helper(
                builder,
                helpers,
                abi,
                abi.sig_call_slow,
                Helper::CallApply,
                &[resolved, callee, argc_imm, abi.work, kind_imm],
            )?;
            builder.def_var(result, value);
            builder.ins().jump(merge, &[]);
            builder.seal_block(merge);
            builder.switch_to_block(merge);
            builder.use_var(result)
        }
        // A lifted direct-eval call: `args = [this, callee, a1..aN]`. The
        // `call_slow` helper's direct-eval arm skips the inline lanes and runs
        // the interpreter's eval path with the caller's environment.
        Op::CallEval => {
            if inst.args.len() < 2 {
                return Err(Unsupported::Step("opt:call-eval"));
            }
            let this = arg!(0);
            let callee = arg!(1);
            let argc = inst.args.len() - 2;
            for k in 0..argc {
                let a = arg!(2 + k);
                builder.ins().store(
                    MemFlagsData::new(),
                    a,
                    abi.work,
                    Offset32::new((k * 8) as i32),
                );
            }
            let argc_imm = builder.ins().iconst(types::I64, argc as i64);
            let dir_imm = builder.ins().iconst(types::I64, 1);
            call_helper(
                builder,
                helpers,
                abi,
                abi.sig_call_slow,
                Helper::CallSlow,
                &[callee, this, argc_imm, abi.work, dir_imm],
            )?
        }
        // A lifted proper tail call: `args = [this, callee, a1..aN]`, `imm` =
        // direct-eval flag. The helper either replaces the current frame (the
        // runtime loops on the replacement) or runs the callee as a normal call
        // whose result is this body's completion.
        Op::TailCall => {
            if inst.args.len() < 2 {
                return Err(Unsupported::Step("opt:tail-call"));
            }
            let Imm::Int(direct) = inst.imm else {
                return Err(Unsupported::Step("opt:tail-call"));
            };
            let this = arg!(0);
            let callee = arg!(1);
            let argc = inst.args.len() - 2;
            for k in 0..argc {
                let a = arg!(2 + k);
                builder.ins().store(
                    MemFlagsData::new(),
                    a,
                    abi.work,
                    Offset32::new((k * 8) as i32),
                );
            }
            let argc_imm = builder.ins().iconst(types::I64, argc as i64);
            let dir_imm = builder.ins().iconst(types::I64, direct as i64);
            call_helper(
                builder,
                helpers,
                abi,
                abi.sig_call_slow,
                Helper::TailCall,
                &[callee, this, argc_imm, abi.work, dir_imm],
            )?
        }
        // A lifted `x.f(a, ...)` intrinsic (I4a): `args = [this, callee, a1..aN]`,
        // `imm` the `Intrinsic` discriminant. The lowering reproduces the
        // per-step fast path (the `%`-identity gate, an inline `Math` op or a
        // narrow helper) and falls back to the general call.
        Op::Intrinsic => {
            let Imm::Int(disc) = inst.imm else {
                return Err(Unsupported::Step("opt:intrinsic"));
            };
            if inst.args.len() < 2 {
                return Err(Unsupported::Step("opt:intrinsic"));
            }
            let kind = INTRINSICS
                .get(disc as usize)
                .copied()
                .ok_or(Unsupported::Step("opt:intrinsic"))?;
            #[cfg(test)]
            OPT_INTRINSICS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let this = arg!(0);
            let callee = arg!(1);
            let mut call_args = Vec::with_capacity(inst.args.len() - 2);
            for i in 2..inst.args.len() {
                call_args.push(arg!(i));
            }
            emit_intrinsic(builder, helpers, abi, kind, this, callee, &call_args)?
        }
        // A lifted whole-literal array create (`Step::ArrayFast`): the args are
        // the element values in source order. Materialize them at the working
        // region base and run the same `array_fast` helper the per-step path
        // uses (I6-0a).
        Op::NewArray => {
            let mut values = Vec::with_capacity(inst.args.len());
            for i in 0..inst.args.len() {
                values.push(arg!(i));
            }
            emit_new_array(builder, helpers, abi, &values)?
        }
        // A lifted whole-literal object create (`Step::ObjectFast`): the args are
        // the property values in source order; the `names` payload stays in the
        // running body and the helper reads it back via the step index (`imm`).
        Op::NewObject => {
            let Imm::Int(step) = inst.imm else {
                return Err(Unsupported::Step("opt:new-object"));
            };
            let mut values = Vec::with_capacity(inst.args.len());
            for i in 0..inst.args.len() {
                values.push(arg!(i));
            }
            emit_new_object(builder, helpers, abi, step, &values)?
        }
        // The non-fused array literal steps (I6-0b): the same `array_*` helpers
        // the per-step path calls, with the container threaded as an SSA value
        // (the VM's `array_index_stack` tracks the element index between steps).
        Op::ArrayBegin => call_helper(builder, helpers, abi, abi.sig_tdz, Helper::ArrayBegin, &[])?,
        Op::ArrayElement => {
            let array = arg!(0);
            let value = arg!(1);
            call_helper(
                builder,
                helpers,
                abi,
                abi.sig_unary,
                Helper::ArrayElement,
                &[array, value],
            )?
        }
        Op::ArrayEnd => {
            let array = arg!(0);
            call_helper(
                builder,
                helpers,
                abi,
                abi.sig_bool,
                Helper::ArrayEnd,
                &[array],
            )?
        }
        // The non-fused object literal steps (I6-0b). `ObjectInitName`'s payload
        // (name, set_name, shorthand) rides as the last three SSA args.
        Op::ObjectBegin => {
            call_helper(builder, helpers, abi, abi.sig_tdz, Helper::ObjectBegin, &[])?
        }
        Op::ObjectInitName => {
            let object = arg!(0);
            let value = arg!(1);
            let name = arg!(2);
            let set = arg!(3);
            let short = arg!(4);
            call_helper(
                builder,
                helpers,
                abi,
                abi.sig_call_slow,
                Helper::ObjectInitName,
                &[object, name, set, short, value],
            )?
        }
        // The vector-call argument steps (I-vector): the same `args_*` helpers
        // the per-step path calls (the vector lives in the VM).
        Op::ArgsBase => {
            call_helper(builder, helpers, abi, abi.sig_tdz, Helper::ArgsBase, &[])?;
            builder
                .ins()
                .iconst(types::I64, JsValue::Undefined.bits() as i64)
        }
        Op::ArgsPush => {
            let value = arg!(0);
            call_helper(
                builder,
                helpers,
                abi,
                abi.sig_bool,
                Helper::ArgsPush,
                &[value],
            )?;
            builder
                .ins()
                .iconst(types::I64, JsValue::Undefined.bits() as i64)
        }
        Op::ArgsSpread => {
            let iterable = arg!(0);
            call_helper(
                builder,
                helpers,
                abi,
                abi.sig_bool,
                Helper::ArgsSpread,
                &[iterable],
            )?;
            builder
                .ins()
                .iconst(types::I64, JsValue::Undefined.bits() as i64)
        }
        // The vector-form construct (`[callee]` on the stack, the args in the
        // VM vector): the helper runs the construct machinery; `sp` is the
        // working-region base (a soft carve base — an out-of-room `sp` falls back
        // to `run_jit_leaf`).
        Op::Construct => {
            let callee = arg!(0);
            call_helper(
                builder,
                helpers,
                abi,
                abi.sig_unary,
                Helper::Construct,
                &[callee, abi.work],
            )?
        }
        // The fused plain-argument construct: `args = [callee, a1..aN]`,
        // written to the working region instead of the VM's argument vector.
        // The construct frame carves above them (`args_ptr + argc`).
        Op::ConstructArgs => {
            if inst.args.is_empty() {
                return Err(Unsupported::Step("opt:construct-args"));
            }
            let callee = arg!(0);
            let argc = inst.args.len() - 1;
            for k in 0..argc {
                let value = arg!(1 + k);
                builder.ins().store(
                    MemFlagsData::new(),
                    value,
                    abi.work,
                    Offset32::new((k * 8) as i32),
                );
            }
            let argc_imm = builder.ins().iconst(types::I64, argc as i64);
            let sp = builder.ins().iadd_imm_u(abi.work, (argc * 8) as i64);
            call_helper(
                builder,
                helpers,
                abi,
                abi.sig_construct_args,
                Helper::ConstructArgs,
                &[callee, abi.work, argc_imm, sp],
            )?
        }
        // The certified for-of/for-in heads/bind/close: opaque helpers, all
        // effect-only (the element flow never rides the SSA operand stack).
        Op::ForOfBegin => {
            let Imm::Int(step) = inst.imm else {
                return Err(Unsupported::Step("opt:for-of-begin"));
            };
            let rhs = arg!(0);
            let step_imm = builder.ins().iconst(types::I64, step as i64);
            call_helper(
                builder,
                helpers,
                abi,
                abi.sig_unary,
                Helper::ForOfBegin,
                &[step_imm, rhs],
            )?;
            builder
                .ins()
                .iconst(types::I64, JsValue::Undefined.bits() as i64)
        }
        Op::ForInBegin => {
            let Imm::Int(step) = inst.imm else {
                return Err(Unsupported::Step("opt:for-in-begin"));
            };
            let rhs = arg!(0);
            let step_imm = builder.ins().iconst(types::I64, step as i64);
            call_helper(
                builder,
                helpers,
                abi,
                abi.sig_unary,
                Helper::ForInBegin,
                &[step_imm, rhs],
            )?;
            builder
                .ins()
                .iconst(types::I64, JsValue::Undefined.bits() as i64)
        }
        Op::ForOfBindLocal => {
            let Imm::Int(slot) = inst.imm else {
                return Err(Unsupported::Step("opt:for-of-bind"));
            };
            let value = arg!(0);
            builder.ins().store(
                MemFlagsData::new(),
                value,
                abi.frame,
                Offset32::new(slot * 8),
            );
            builder
                .ins()
                .iconst(types::I64, JsValue::Undefined.bits() as i64)
        }
        // A generic `++`/`--` (`ToNumeric(x) ± 1`), the non-`Counter` fused-loop
        // head's counter update. `imm` is the `UpdateOp` discriminant. A Number
        // updates inline as an f64 ± 1 (mirrors the per-step `emit_update`, and
        // is the counter's whole cost); anything else — a BigInt, a coercible
        // object — takes the general helper.
        Op::UpdateValue => {
            let Imm::Int(inc) = inst.imm else {
                return Err(Unsupported::Step("opt:update-value"));
            };
            let delta = if inc == UpdateOp::Increment as i32 {
                1.0
            } else {
                -1.0
            };
            // `narrow` proves the result a Number iff its operand is numeric;
            // then ToNumeric is the identity and `±1` is a pure f64 add with no
            // tag check or helper fallback. Convert the operand according to its
            // own register class (`Int` is i32, `Float` is f64, otherwise a
            // `Value` word).
            if inst.ty == Type::Number {
                let &id = inst
                    .args
                    .first()
                    .ok_or(Unsupported::Step("opt:update-value"))?;
                let raw = value_of(values, id)?;
                let ty = types.get(id as usize).copied().unwrap_or(Type::Unknown);
                let num = as_f64(builder, raw, ty);
                let delta = builder.ins().f64const(delta);
                let new = builder.ins().fadd(num, delta);
                let bits = builder.ins().bitcast(types::I64, MemFlagsData::new(), new);
                return Ok(canon_double(builder, bits));
            }
            let value = arg!(0);
            let result = builder.declare_var(types::I64);
            let fast = builder.create_block();
            let slow = builder.create_block();
            let merge = builder.create_block();
            let is_num = is_number(builder, value);
            builder.ins().brif(is_num, fast, &[], slow, &[]);
            builder.switch_to_block(fast);
            let num = value_as_f64(builder, value);
            let delta = builder.ins().f64const(delta);
            let new = builder.ins().fadd(num, delta);
            let bits = builder.ins().bitcast(types::I64, MemFlagsData::new(), new);
            let bits = canon_double(builder, bits);
            builder.def_var(result, bits);
            builder.ins().jump(merge, &[]);
            builder.switch_to_block(slow);
            let inc_imm = builder.ins().iconst(types::I64, inc as i64);
            let slow_value = call_helper(
                builder,
                helpers,
                abi,
                abi.sig_unary,
                Helper::UpdateValueSlow,
                &[inc_imm, value],
            )?;
            builder.def_var(result, slow_value);
            builder.ins().jump(merge, &[]);
            builder.seal_block(merge);
            builder.switch_to_block(merge);
            builder.use_var(result)
        }
        // The postfix core-ISA update: return the new value and side-write the
        // old `ToNumeric` value into the reserved scratch slot for `WorkLoad`.
        // A Number updates inline as `f64 ± 1` and its old numeric value is the
        // operand word itself; every other value takes the helper with the
        // scratch pointer as `out_old`.
        Op::UpdateValueWithOld => {
            let Imm::Int(inc) = inst.imm else {
                return Err(Unsupported::Step("opt:update-value-old"));
            };
            let delta = if inc == UpdateOp::Increment as i32 {
                1.0
            } else {
                -1.0
            };
            let value = arg!(0);
            let scratch = builder.ins().iadd_imm_u(abi.work, abi.scratch_offset);
            let result = builder.declare_var(types::I64);
            let fast = builder.create_block();
            let slow = builder.create_block();
            let merge = builder.create_block();
            let is_num = is_number(builder, value);
            builder.ins().brif(is_num, fast, &[], slow, &[]);
            builder.switch_to_block(fast);
            builder
                .ins()
                .store(MemFlagsData::new(), value, scratch, Offset32::new(0));
            let num = value_as_f64(builder, value);
            let delta = builder.ins().f64const(delta);
            let new = builder.ins().fadd(num, delta);
            let bits = builder.ins().bitcast(types::I64, MemFlagsData::new(), new);
            let bits = canon_double(builder, bits);
            builder.def_var(result, bits);
            builder.ins().jump(merge, &[]);
            builder.switch_to_block(slow);
            let inc_imm = builder.ins().iconst(types::I64, inc as i64);
            let slow_value = call_helper(
                builder,
                helpers,
                abi,
                abi.sig_binary,
                Helper::UpdateValueSlowWithOld,
                &[inc_imm, value, scratch],
            )?;
            builder.def_var(result, slow_value);
            builder.ins().jump(merge, &[]);
            builder.seal_block(merge);
            builder.switch_to_block(merge);
            builder.use_var(result)
        }
        Op::WorkLoad => {
            let _ = inst.imm;
            let scratch = builder.ins().iadd_imm_u(abi.work, abi.scratch_offset);
            builder
                .ins()
                .load(types::I64, MemFlagsData::new(), scratch, Offset32::new(0))
        }
        Op::ForOfClose => {
            call_helper(builder, helpers, abi, abi.sig_tdz, Helper::ForOfClose, &[])?;
            builder
                .ins()
                .iconst(types::I64, JsValue::Undefined.bits() as i64)
        }
        // A fused for-of fetch: returns the code (1 element bound, 0 done).
        Op::ForOfNextBindLocal => {
            let Imm::ForOfBind { slot, cursor } = inst.imm else {
                return Err(Unsupported::Step("opt:for-of-next"));
            };
            emit_for_of_bind(builder, helpers, abi, slot, cursor)?
        }
        // A for-in fetch: returns the key, or `undefined` when done (a for-in
        // key is always a string). The key the helper wrote at the working base
        // is only meaningful when the code is 1.
        Op::ForInNext => {
            let code = call_helper(
                builder,
                helpers,
                abi,
                abi.sig_bool,
                Helper::ForInNext,
                &[abi.work],
            )?;
            let is_elem = builder.ins().icmp_imm_u(IntCC::Equal, code, 1);
            let key =
                builder
                    .ins()
                    .load(types::I64, MemFlagsData::new(), abi.work, Offset32::new(0));
            let undef = builder
                .ins()
                .iconst(types::I64, JsValue::Undefined.bits() as i64);
            builder.ins().select(is_elem, key, undef)
        }
        // ----- core-ISA object/array literal and environment ops -----
        Op::CoreObjectFast => {
            let Imm::CoreSite { site, .. } = inst.imm else {
                return Err(Unsupported::Step("opt:core-object-fast"));
            };
            let n = inst.args.len();
            for k in 0..n {
                let value = arg!(k);
                builder.ins().store(
                    MemFlagsData::new(),
                    value,
                    abi.work,
                    Offset32::new((k * 8) as i32),
                );
            }
            let site_imm = builder.ins().iconst(types::I64, site as i64);
            let sp = builder.ins().iadd_imm_u(abi.work, (n * 8) as i64);
            call_helper(
                builder,
                helpers,
                abi,
                abi.sig_unary,
                Helper::CoreObjectFast,
                &[site_imm, sp],
            )?
        }
        Op::ObjectInitComputed => {
            let Imm::Bool(set_name) = inst.imm else {
                return Err(Unsupported::Step("opt:object-init-computed"));
            };
            let object = arg!(0);
            let key = arg!(1);
            let value = arg!(2);
            let set_imm = builder.ins().iconst(types::I64, i64::from(set_name));
            call_helper(
                builder,
                helpers,
                abi,
                abi.sig_construct_args,
                Helper::ObjectInitComputed,
                &[object, key, set_imm, value],
            )?
        }
        Op::ObjectSpread => {
            let object = arg!(0);
            let from = arg!(1);
            call_helper(
                builder,
                helpers,
                abi,
                abi.sig_unary,
                Helper::ObjectSpread,
                &[object, from],
            )?
        }
        Op::ObjectKeyToPropertyKey => {
            let key = arg!(0);
            call_helper(
                builder,
                helpers,
                abi,
                abi.sig_bool,
                Helper::ObjectKeyToPropertyKey,
                &[key],
            )?
        }
        Op::ArraySpread => {
            let array = arg!(0);
            let iterable = arg!(1);
            call_helper(
                builder,
                helpers,
                abi,
                abi.sig_unary,
                Helper::ArraySpread,
                &[array, iterable],
            )?
        }
        Op::ArrayHole => {
            call_helper(builder, helpers, abi, abi.sig_tdz, Helper::ArrayHole, &[])?;
            builder
                .ins()
                .iconst(types::I64, JsValue::Undefined.bits() as i64)
        }
        Op::CoreClosure => {
            let Imm::CoreSite { site, .. } = inst.imm else {
                return Err(Unsupported::Step("opt:core-closure"));
            };
            let site_imm = builder.ins().iconst(types::I64, site as i64);
            let undef = builder
                .ins()
                .iconst(types::I64, JsValue::Undefined.bits() as i64);
            let arg0 = if inst.args.is_empty() { undef } else { arg!(0) };
            let arg1 = if inst.args.len() < 2 { undef } else { arg!(1) };
            call_helper(
                builder,
                helpers,
                abi,
                abi.sig_binary,
                Helper::CoreClosure,
                &[site_imm, arg0, arg1],
            )?
        }
        Op::CoreEnterBlock => {
            let Imm::CoreSite { site, .. } = inst.imm else {
                return Err(Unsupported::Step("opt:core-enter-block"));
            };
            let site_imm = builder.ins().iconst(types::I64, site as i64);
            call_helper(
                builder,
                helpers,
                abi,
                abi.sig_bool,
                Helper::CoreEnterBlock,
                &[site_imm],
            )?;
            builder
                .ins()
                .iconst(types::I64, JsValue::Undefined.bits() as i64)
        }
        Op::CorePerIteration => {
            let Imm::CoreSite { site, mode } = inst.imm else {
                return Err(Unsupported::Step("opt:core-per-iteration"));
            };
            let site_imm = builder.ins().iconst(types::I64, site as i64);
            let mode_imm = builder.ins().iconst(types::I64, mode as i64);
            call_helper(
                builder,
                helpers,
                abi,
                abi.sig_unary,
                Helper::CorePerIteration,
                &[site_imm, mode_imm],
            )?;
            builder
                .ins()
                .iconst(types::I64, JsValue::Undefined.bits() as i64)
        }
        Op::CoreForInBegin | Op::CoreForOfBegin => {
            let Imm::CoreIndices {
                first,
                second,
                cursor,
            } = inst.imm
            else {
                return Err(Unsupported::Step("opt:core-for-head"));
            };
            let rhs = arg!(0);
            let top = builder.ins().iconst(types::I64, first as i64);
            let end = builder.ins().iconst(types::I64, second as i64);
            let helper = if inst.op == Op::CoreForInBegin {
                Helper::CoreForInBegin
            } else {
                Helper::CoreForOfBegin
            };
            if inst.op == Op::CoreForInBegin {
                call_helper(
                    builder,
                    helpers,
                    abi,
                    abi.sig_binary,
                    helper,
                    &[top, end, rhs],
                )?;
            } else {
                let packed = if cursor == (u32::MAX, u32::MAX) {
                    u64::MAX
                } else {
                    (cursor.0 as u64) | ((cursor.1 as u64) << 32)
                };
                let cursor_imm = builder.ins().iconst(types::I64, packed as i64);
                call_helper(
                    builder,
                    helpers,
                    abi,
                    abi.sig_construct_args,
                    helper,
                    &[top, end, rhs, cursor_imm],
                )?;
            }
            builder
                .ins()
                .iconst(types::I64, JsValue::Undefined.bits() as i64)
        }
        Op::CoreForOfNextStack => {
            let scratch = builder.ins().iadd_imm_u(abi.work, abi.scratch_offset);
            let code = call_helper(
                builder,
                helpers,
                abi,
                abi.sig_bool,
                Helper::ForOfNext,
                &[scratch],
            )?;
            raw_code_to_bool(builder, code)
        }
        Op::CoreForBinding => {
            let Imm::CoreSite { site, .. } = inst.imm else {
                return Err(Unsupported::Step("opt:core-for-binding"));
            };
            let site_imm = builder.ins().iconst(types::I64, site as i64);
            let value = arg!(0);
            call_helper(
                builder,
                helpers,
                abi,
                abi.sig_unary,
                Helper::CoreForBinding,
                &[site_imm, value],
            )?;
            builder
                .ins()
                .iconst(types::I64, JsValue::Undefined.bits() as i64)
        }
        Op::CoreRestorePerIteration => {
            call_helper(
                builder,
                helpers,
                abi,
                abi.sig_tdz,
                Helper::CoreRestorePerIteration,
                &[],
            )?;
            builder
                .ins()
                .iconst(types::I64, JsValue::Undefined.bits() as i64)
        }
        // ----- core-ISA reference machinery and helpers -----
        Op::ResolveVarIdent => {
            let Imm::Atom(atom) = inst.imm else {
                return Err(Unsupported::Step("opt:resolve-var-ident"));
            };
            let name = builder.ins().iconst(types::I64, atom as i64);
            call_helper(
                builder,
                helpers,
                abi,
                abi.sig_bool,
                Helper::ResolveVarIdent,
                &[name],
            )?;
            builder
                .ins()
                .iconst(types::I64, JsValue::Undefined.bits() as i64)
        }
        Op::ResolveIdentStore => {
            let Imm::Atom(atom) = inst.imm else {
                return Err(Unsupported::Step("opt:resolve-ident-store"));
            };
            let name = builder.ins().iconst(types::I64, atom as i64);
            call_helper(
                builder,
                helpers,
                abi,
                abi.sig_bool,
                Helper::CoreResolveIdentStore,
                &[name],
            )?;
            builder
                .ins()
                .iconst(types::I64, JsValue::Undefined.bits() as i64)
        }
        Op::StoreIdent => {
            let Imm::Atom(atom) = inst.imm else {
                return Err(Unsupported::Step("opt:store-ident"));
            };
            let value = arg!(0);
            let name = builder.ins().iconst(types::I64, atom as i64);
            call_helper(
                builder,
                helpers,
                abi,
                abi.sig_unary,
                Helper::StoreIdent,
                &[name, value],
            )?
        }
        Op::PutVarReference => {
            let value = arg!(0);
            call_helper(
                builder,
                helpers,
                abi,
                abi.sig_bool,
                Helper::PutVarReference,
                &[value],
            )?
        }
        Op::PutVarReferenceOp => {
            let Imm::Int(op) = inst.imm else {
                return Err(Unsupported::Step("opt:put-var-reference-op"));
            };
            let old = arg!(0);
            let value = arg!(1);
            let op_imm = builder.ins().iconst(types::I64, op as i64);
            call_helper(
                builder,
                helpers,
                abi,
                abi.sig_binary,
                Helper::PutVarReferenceOp,
                &[op_imm, old, value],
            )?
        }
        Op::UpdateVarReference => {
            let Imm::Int(a) = inst.imm else {
                return Err(Unsupported::Step("opt:update-var-reference"));
            };
            let old = arg!(0);
            let op_imm = builder.ins().iconst(types::I64, i64::from(a & 1));
            let prefix_imm = builder.ins().iconst(types::I64, i64::from((a >> 1) & 1));
            call_helper(
                builder,
                helpers,
                abi,
                abi.sig_binary,
                Helper::UpdateVarReference,
                &[op_imm, prefix_imm, old],
            )?
        }
        Op::PopVarReference => {
            call_helper(
                builder,
                helpers,
                abi,
                abi.sig_tdz,
                Helper::PopVarReference,
                &[],
            )?;
            builder
                .ins()
                .iconst(types::I64, JsValue::Undefined.bits() as i64)
        }
        Op::GetVarReference => call_helper(
            builder,
            helpers,
            abi,
            abi.sig_tdz,
            Helper::GetVarReference,
            &[],
        )?,
        Op::TypeofIdent => {
            let Imm::Atom(atom) = inst.imm else {
                return Err(Unsupported::Step("opt:typeof-ident"));
            };
            let name = builder.ins().iconst(types::I64, atom as i64);
            call_helper(
                builder,
                helpers,
                abi,
                abi.sig_bool,
                Helper::TypeofIdent,
                &[name],
            )?
        }
        Op::ThisValue => call_helper(builder, helpers, abi, abi.sig_tdz, Helper::ThisValue, &[])?,
        Op::NewTarget => call_helper(builder, helpers, abi, abi.sig_tdz, Helper::NewTarget, &[])?,
        Op::SetFunctionName => {
            let Imm::Atom(atom) = inst.imm else {
                return Err(Unsupported::Step("opt:set-function-name"));
            };
            let value = arg!(0);
            let name = builder.ins().iconst(types::I64, atom as i64);
            call_helper(
                builder,
                helpers,
                abi,
                abi.sig_unary,
                Helper::CoreSetFunctionName,
                &[name, value],
            )?
        }
        Op::UpdateMemberComputed => {
            let Imm::Int(a) = inst.imm else {
                return Err(Unsupported::Step("opt:update-member-computed"));
            };
            let object = arg!(0);
            let key = arg!(1);
            let old = arg!(2);
            let op_imm = builder.ins().iconst(types::I64, i64::from(a & 1));
            let prefix_imm = builder.ins().iconst(types::I64, i64::from((a >> 1) & 1));
            call_helper(
                builder,
                helpers,
                abi,
                abi.sig_call_slow,
                Helper::UpdateMemberComputed,
                &[op_imm, prefix_imm, object, key, old],
            )?
        }
        Op::GetSuperBase => call_helper(
            builder,
            helpers,
            abi,
            abi.sig_tdz,
            Helper::GetSuperBase,
            &[],
        )?,
        Op::And => {
            if inst.args.is_empty() {
                let one = builder.ins().iconst(types::I8, 1);
                return Ok(canonical_bool(builder, one));
            }
            let true_bits = JsValue::Boolean(true).bits() as i64;
            let first = arg!(0);
            let mut acc = builder.ins().icmp_imm_u(IntCC::Equal, first, true_bits);
            for k in 1..inst.args.len() {
                let v = arg!(k);
                let is_true = builder.ins().icmp_imm_u(IntCC::Equal, v, true_bits);
                acc = builder.ins().band(acc, is_true);
            }
            canonical_bool(builder, acc)
        }
        Op::MemberCellProbe => {
            let Imm::Atom(atom) = &inst.imm else {
                return Err(Unsupported::Step("opt:member-probe"));
            };
            let object = arg!(0);
            emit_member_cell_probe_value(builder, abi, object, *atom)
        }
        Op::GlobalCellProbe => {
            let Imm::Atom(atom) = &inst.imm else {
                return Err(Unsupported::Step("opt:global-probe"));
            };
            let global = builder.ins().load(
                types::I64,
                MemFlagsData::new(),
                abi.vm,
                Offset32::new(std::mem::offset_of!(JitCallContext, global_object) as i32),
            );
            let cells = builder.ins().load(
                types::I64,
                MemFlagsData::new(),
                abi.vm,
                Offset32::new(std::mem::offset_of!(JitCallContext, global_value_cells) as i32),
            );
            let result = builder.declare_var(types::I64);
            let uninit = crux::value::UNINITIALIZED_BITS as i64;
            let missing = builder.ins().iconst(types::I64, uninit);
            builder.def_var(result, missing);
            let probe = builder.create_block();
            let merge = builder.create_block();
            let has_global = builder.ins().icmp_imm_u(IntCC::NotEqual, global, 0);
            builder.ins().brif(has_global, probe, &[], merge, &[]);
            builder.switch_to_block(probe);
            let live_id = builder.ins().load(
                types::I64,
                MemFlagsData::new(),
                global,
                Offset32::new(std::mem::offset_of!(crux::JsObject, id) as i32),
            );
            let live_gen = builder.ins().load(
                types::I32,
                MemFlagsData::new(),
                global,
                Offset32::new(std::mem::offset_of!(crux::JsObject, generation) as i32),
            );
            let cell = builder.ins().iadd_imm_s(
                cells,
                ((*atom as usize & (GLOBAL_CELLS - 1)) * std::mem::size_of::<GlobalValueCell>())
                    as i64,
            );
            let cell_name = builder.ins().load(
                types::I32,
                MemFlagsData::new(),
                cell,
                Offset32::new(std::mem::offset_of!(GlobalValueCell, name) as i32),
            );
            let cell_id = builder.ins().load(
                types::I64,
                MemFlagsData::new(),
                cell,
                Offset32::new(std::mem::offset_of!(GlobalValueCell, global_id) as i32),
            );
            let cell_gen = builder.ins().load(
                types::I32,
                MemFlagsData::new(),
                cell,
                Offset32::new(std::mem::offset_of!(GlobalValueCell, generation) as i32),
            );
            let cell_value = builder.ins().load(
                types::I64,
                MemFlagsData::new(),
                cell,
                Offset32::new(std::mem::offset_of!(GlobalValueCell, value) as i32),
            );
            let name_ok = builder
                .ins()
                .icmp_imm_u(IntCC::Equal, cell_name, *atom as i64);
            let id_ok = builder.ins().icmp(IntCC::Equal, cell_id, live_id);
            let gen_ok = builder.ins().icmp(IntCC::Equal, cell_gen, live_gen);
            let ok = builder.ins().band(name_ok, id_ok);
            let ok = builder.ins().band(ok, gen_ok);
            let value = builder.ins().select(ok, cell_value, missing);
            builder.def_var(result, value);
            builder.ins().jump(merge, &[]);
            builder.seal_block(probe);
            builder.switch_to_block(merge);
            builder.seal_block(merge);
            builder.use_var(result)
        }
        Op::HoistValueCheck => {
            let Imm::Int(mode) = inst.imm else {
                return Err(Unsupported::Step("opt:hoist-check"));
            };
            let value = arg!(0);
            let ok = hoist_value_check(builder, value, mode);
            canonical_bool(builder, ok)
        }
        Op::GlobalsUnshadowed => {
            let clean = builder.ins().load(
                types::I8,
                MemFlagsData::new(),
                abi.vm,
                Offset32::new(std::mem::offset_of!(JitCallContext, globals_unshadowed) as i32),
            );
            let clean_ok = builder.ins().icmp_imm_u(IntCC::NotEqual, clean, 0);
            canonical_bool(builder, clean_ok)
        }
        Op::BuilderBind | Op::BuilderStore => {
            let Imm::Slot(slot) = inst.imm else {
                return Err(Unsupported::Step("opt:builder"));
            };
            let slot_imm = builder.ins().iconst(types::I64, slot as i64);
            let helper = if inst.op == Op::BuilderBind {
                Helper::BuilderBind
            } else {
                Helper::BuilderStore
            };
            call_helper(builder, helpers, abi, abi.sig_bool, helper, &[slot_imm])?;
            builder
                .ins()
                .iconst(types::I64, JsValue::Undefined.bits() as i64)
        }
        Op::BuilderAppend => {
            let Imm::Slot(slot) = inst.imm else {
                return Err(Unsupported::Step("opt:builder"));
            };
            let right = arg!(0);
            emit_builder_append(builder, helpers, abi, slot, right)?;
            builder
                .ins()
                .iconst(types::I64, JsValue::Undefined.bits() as i64)
        }
        Op::BuilderLength => {
            let Imm::Slot(slot) = inst.imm else {
                return Err(Unsupported::Step("opt:builder"));
            };
            emit_builder_length(builder, helpers, abi, slot)?
        }
        Op::CoreBindPattern => {
            let Imm::CoreSite { site, mode } = inst.imm else {
                return Err(Unsupported::Step("opt:bind-pattern"));
            };
            let site_imm = builder.ins().iconst(types::I64, site as i64);
            let decl_imm = builder.ins().iconst(types::I64, mode as i64);
            let value = arg!(0);
            call_helper(
                builder,
                helpers,
                abi,
                abi.sig_binary,
                Helper::CoreBindPattern,
                &[site_imm, decl_imm, value],
            )?
        }
        Op::CoreRegExpLiteral => {
            let Imm::CoreSite { site, .. } = inst.imm else {
                return Err(Unsupported::Step("opt:regexp"));
            };
            let site_imm = builder.ins().iconst(types::I64, site as i64);
            call_helper(
                builder,
                helpers,
                abi,
                abi.sig_bool,
                Helper::CoreRegExpLiteral,
                &[site_imm],
            )?
        }
        Op::CoreEnterTry => {
            let Imm::Int(handler) = inst.imm else {
                return Err(Unsupported::Step("opt:core-enter-try"));
            };
            emit_enter_try(builder, helpers, abi, handler as u32)?;
            builder
                .ins()
                .iconst(types::I64, JsValue::Undefined.bits() as i64)
        }
        Op::CoreExitTry => {
            let Imm::CoreTry {
                ip,
                after,
                handler,
                target,
                fast_exit,
            } = inst.imm
            else {
                return Err(Unsupported::Step("opt:core-exit-try"));
            };
            if fast_exit {
                emit_exit_try_fast(builder, helpers, abi, ip, after, handler, target)?;
            } else {
                let ip_imm = builder.ins().iconst(types::I64, ip as i64);
                let after_imm = builder.ins().iconst(types::I64, after as i64);
                let handler_imm = builder.ins().iconst(types::I64, handler as i64);
                let result = call_helper(
                    builder,
                    helpers,
                    abi,
                    abi.sig_binary,
                    Helper::ExitTry,
                    &[ip_imm, after_imm, handler_imm],
                )?;
                emit_core_control_dispatch(builder, abi, result, target as u64)?;
            }
            builder
                .ins()
                .iconst(types::I64, JsValue::Undefined.bits() as i64)
        }
        Op::CoreFinallyEnd => {
            let Imm::CoreTryEnd { ip, target } = inst.imm else {
                return Err(Unsupported::Step("opt:core-finally-end"));
            };
            let ip_imm = builder.ins().iconst(types::I64, ip as i64);
            let result = call_helper(
                builder,
                helpers,
                abi,
                abi.sig_bool,
                Helper::FinallyEnd,
                &[ip_imm],
            )?;
            emit_core_control_dispatch(builder, abi, result, target as u64)?;
            builder
                .ins()
                .iconst(types::I64, JsValue::Undefined.bits() as i64)
        }
        Op::CoreSuspend => {
            let Imm::CoreSuspend { ip, mode } = inst.imm else {
                return Err(Unsupported::Step("opt:core-suspend"));
            };
            // Materialize promoted frame slots before the suspension, exactly
            // like a guard deopt, so the core interpreter sees the live frame.
            for &(slot, id) in flushes {
                let value = value_of(values, id)?;
                let word = value_word(builder, value);
                builder.ins().store(
                    MemFlagsData::new(),
                    word,
                    abi.frame,
                    Offset32::new((slot as i32) * 8),
                );
            }
            let value = value_of(values, inst.args[0])?;
            let value = value_word(builder, value);
            let live = &inst.args[1..];
            for (i, id) in live.iter().enumerate() {
                let v = value_of(values, *id)?;
                let word = value_word(builder, v);
                builder.ins().store(
                    MemFlagsData::new(),
                    word,
                    abi.work,
                    Offset32::new((i * 8) as i32),
                );
            }
            let sp = builder.ins().iadd_imm_u(abi.work, (live.len() * 8) as i64);
            let ip_imm = builder.ins().iconst(types::I64, ip as i64);
            if mode & 2 != 0 {
                call_helper(
                    builder,
                    helpers,
                    abi,
                    abi.sig_binary,
                    Helper::AwaitSuspend,
                    &[sp, value, ip_imm],
                )?
            } else {
                let delegate = builder.ins().iconst(types::I64, i64::from(mode & 1));
                call_helper(
                    builder,
                    helpers,
                    abi,
                    abi.sig_construct_args,
                    Helper::YieldSuspend,
                    &[sp, value, delegate, ip_imm],
                )?
            }
        }
        Op::CoreTemplateJoin => {
            let Imm::CoreSite { site, .. } = inst.imm else {
                return Err(Unsupported::Step("opt:core-template"));
            };
            let n = inst.args.len();
            for (k, id) in inst.args.iter().enumerate() {
                let v = value_of(values, *id)?;
                let word = value_word(builder, v);
                builder.ins().store(
                    MemFlagsData::new(),
                    word,
                    abi.work,
                    Offset32::new((k * 8) as i32),
                );
            }
            let site_imm = builder.ins().iconst(types::I64, site as i64);
            let sp = builder.ins().iadd_imm_u(abi.work, (n * 8) as i64);
            call_helper(
                builder,
                helpers,
                abi,
                abi.sig_unary,
                Helper::CoreTemplateJoin,
                &[site_imm, sp],
            )?
        }
        Op::CoreTaggedTemplate => {
            let Imm::CoreSite { site, .. } = inst.imm else {
                return Err(Unsupported::Step("opt:core-tagged-template"));
            };
            let this = arg!(0);
            let tag = arg!(1);
            let site_imm = builder.ins().iconst(types::I64, site as i64);
            call_helper(
                builder,
                helpers,
                abi,
                abi.sig_binary,
                Helper::CoreTaggedTemplate,
                &[tag, this, site_imm],
            )?
        }
        Op::CoreCallVector => {
            let Imm::Int(direct) = inst.imm else {
                return Err(Unsupported::Step("opt:core-call-vector"));
            };
            let this = arg!(0);
            let callee = arg!(1);
            let direct_imm = builder.ins().iconst(types::I64, direct as i64);
            call_helper(
                builder,
                helpers,
                abi,
                abi.sig_binary,
                Helper::CallVector,
                &[this, callee, direct_imm],
            )?
        }
        Op::CoreTailCallVector => {
            let Imm::Int(direct) = inst.imm else {
                return Err(Unsupported::Step("opt:core-tail-call-vector"));
            };
            let this = arg!(0);
            let callee = arg!(1);
            let direct_imm = builder.ins().iconst(types::I64, direct as i64);
            call_helper(
                builder,
                helpers,
                abi,
                abi.sig_binary,
                Helper::TailCallVector,
                &[this, callee, direct_imm],
            )?
        }
        Op::CoreConstructVector => {
            let callee = arg!(0);
            call_helper(
                builder,
                helpers,
                abi,
                abi.sig_unary,
                Helper::Construct,
                &[callee, abi.work],
            )?
        }
        Op::CompletionSave => {
            let Imm::Int(handler) = inst.imm else {
                return Err(Unsupported::Step("opt:completion-save"));
            };
            let handler_imm = builder.ins().iconst(types::I64, handler as i64);
            call_helper(
                builder,
                helpers,
                abi,
                abi.sig_bool,
                Helper::CoreCompletionSave,
                &[handler_imm],
            )?;
            builder
                .ins()
                .iconst(types::I64, JsValue::Undefined.bits() as i64)
        }
        Op::CompletionListBegin => {
            emit_completion_list_begin(builder, helpers, abi)?;
            builder
                .ins()
                .iconst(types::I64, JsValue::Undefined.bits() as i64)
        }
        Op::CompletionListEnd => {
            emit_completion_list_end(builder, helpers, abi)?;
            builder
                .ins()
                .iconst(types::I64, JsValue::Undefined.bits() as i64)
        }
        Op::CompletionRestore => {
            let Imm::Int(handler) = inst.imm else {
                return Err(Unsupported::Step("opt:completion-restore"));
            };
            let handler_imm = builder.ins().iconst(types::I64, handler as i64);
            call_helper(
                builder,
                helpers,
                abi,
                abi.sig_bool,
                Helper::CoreCompletionRestore,
                &[handler_imm],
            )?;
            builder
                .ins()
                .iconst(types::I64, JsValue::Undefined.bits() as i64)
        }
        _ => return Err(Unsupported::Step("opt:op")),
    })
}

/// Dispatch a core control helper's result: `expected` continues in the
/// current function, `u64::MAX` propagates an escaping throw (the pending error
/// is set), `u64::MAX - 1` returns the completion value from `dispatch_value`,
/// and anything else is a target the static model did not predict — transfer to
/// the core interpreter at the helper's `activation.ip`.
fn emit_core_control_dispatch(
    builder: &mut FunctionBuilder,
    abi: &Abi,
    result: ClifValue,
    expected: u64,
) -> Result<(), Unsupported> {
    let matched = builder
        .ins()
        .icmp_imm_u(IntCC::Equal, result, expected as i64);
    let propagate = builder
        .ins()
        .icmp_imm_u(IntCC::Equal, result, u64::MAX as i64);
    let done = builder
        .ins()
        .icmp_imm_u(IntCC::Equal, result, (u64::MAX - 1) as i64);
    let cont = builder.create_block();
    let check_prop = builder.create_block();
    let check_done = builder.create_block();
    let prop_block = builder.create_block();
    let done_block = builder.create_block();
    let resume_block = builder.create_block();
    builder.ins().brif(matched, cont, &[], check_prop, &[]);
    builder.switch_to_block(check_prop);
    builder
        .ins()
        .brif(propagate, prop_block, &[], check_done, &[]);
    builder.seal_block(check_prop);
    builder.switch_to_block(prop_block);
    let undef = builder
        .ins()
        .iconst(types::I64, JsValue::Undefined.bits() as i64);
    builder.ins().return_(&[undef]);
    builder.seal_block(prop_block);
    builder.switch_to_block(check_done);
    builder.ins().brif(done, done_block, &[], resume_block, &[]);
    builder.seal_block(check_done);
    builder.switch_to_block(done_block);
    let value = builder.ins().load(
        types::I64,
        MemFlagsData::new(),
        abi.vm,
        Offset32::new(std::mem::offset_of!(JitCallContext, dispatch_value) as i32),
    );
    builder.ins().return_(&[value]);
    builder.seal_block(done_block);
    builder.switch_to_block(resume_block);
    builder.ins().store(
        MemFlagsData::new(),
        abi.work,
        abi.vm,
        Offset32::new(std::mem::offset_of!(JitCallContext, suspend_sp) as i32),
    );
    let sentinel = builder.ins().iconst(types::I64, DISPATCH_RESUME as i64);
    builder.ins().return_(&[sentinel]);
    builder.seal_block(resume_block);
    builder.seal_block(cont);
    builder.switch_to_block(cont);
    Ok(())
}

/// Convert a helper's raw `0`/`1` code into a canonical `Value` boolean, so a
/// branch terminator's `Type::Bool` lowering (which compares against the
/// NaN-boxed `false` bits) works — a raw code is not a NaN-boxed `Value`.
fn raw_code_to_bool(builder: &mut FunctionBuilder, code: ClifValue) -> ClifValue {
    let nonzero = builder.ins().icmp_imm_u(IntCC::NotEqual, code, 0);
    canonical_bool(builder, nonzero)
}

/// A canonical NaN-boxed `Value` boolean from a CLIF condition (`true` when
/// `cond` is nonzero) — what the IR's `Type::Bool` names.
fn canonical_bool(builder: &mut FunctionBuilder, cond: ClifValue) -> ClifValue {
    let t = builder
        .ins()
        .iconst(types::I64, JsValue::Boolean(true).bits() as i64);
    let f = builder
        .ins()
        .iconst(types::I64, JsValue::Boolean(false).bits() as i64);
    builder.ins().select(cond, t, f)
}

/// The register an IR value of type `ty` rides in: an `Int` is a signed int32
/// (an i32 register), a `Float` a raw f64 (an f64 register, so a Number chain
/// never round-trips through a general-purpose register), everything else an
/// i64 `Value` word. This is the whole of the representation decision — every
/// boundary conversion keys on it.
fn repr(ty: Type) -> cranelift_codegen::ir::Type {
    match ty {
        Type::Int => types::I32,
        Type::Float => types::F64,
        _ => types::I64,
    }
}

/// Convert an operand to the f64 a bare numeric op works in: a raw float is
/// already one, an int32 is converted, a `Value` word is bit-cast.
fn as_f64(builder: &mut FunctionBuilder, v: ClifValue, ty: Type) -> ClifValue {
    match ty {
        Type::Float => v,
        Type::Int => builder.ins().fcvt_from_sint(types::F64, v),
        _ => value_as_f64(builder, v),
    }
}

/// Convert an i32-represented `Int` to the i64 `Value` word an ABI boundary (a
/// frame slot, a helper argument, a return) expects. A signed int32's `f64` is
/// exact, and an integer's bits never land in the NaN-boxed tag region, so no
/// canonicalization is needed.
fn int_to_bits(builder: &mut FunctionBuilder, v: ClifValue) -> ClifValue {
    let f = builder.ins().fcvt_from_sint(types::F64, v);
    builder.ins().bitcast(types::I64, MemFlagsData::new(), f)
}

/// Convert an i64 `Value` word that is *proven* an int32 (`Type::Int`) to the
/// i32 representation. The saturating conversion is exact on an in-range value,
/// so no range guard is needed.
fn bits_to_int(builder: &mut FunctionBuilder, v: ClifValue) -> ClifValue {
    let f = value_as_f64(builder, v);
    builder.ins().fcvt_to_sint_sat(types::I32, f)
}

/// The fused for-of fetch-and-bind (`.notes/archive/perf/optimizing-tier-impl.md` §6, the
/// certified for-of lift). Returns the code the branch terminator tests: 1 when
/// an element was bound to `slot`, 0 when the iteration is done. Ports the
/// per-step `emit_for_of_fast_bind` (G17): the fast-array cursor reads the
/// element straight from the array buffer on a dense hit; any decline abandons
/// the cursor and hands the current index to `for_of_fast_next`; a cursor-less
/// head (or a non-Array receiver) runs `for_of_next_bind_local`.
fn emit_for_of_bind(
    builder: &mut FunctionBuilder,
    helpers: &JitHelpers,
    abi: &Abi,
    slot: u32,
    cursor: (u32, u32),
) -> Result<ClifValue, Unsupported> {
    let value = builder.declare_var(types::I64);
    let merge = builder.create_block();
    let plain = |builder: &mut FunctionBuilder,
                 helpers: &JitHelpers,
                 value: Variable,
                 merge: Block|
     -> Result<(), Unsupported> {
        let slot_imm = builder.ins().iconst(types::I64, slot as i64);
        let code = call_helper(
            builder,
            helpers,
            abi,
            abi.sig_bool,
            Helper::ForOfNextBindLocal,
            &[slot_imm],
        )?;
        let bits = raw_code_to_bool(builder, code);
        builder.def_var(value, bits);
        builder.ins().jump(merge, &[]);
        Ok(())
    };
    // No fused-bind cursor: the plain helper.
    if cursor.0 == u32::MAX {
        plain(builder, helpers, value, merge)?;
        builder.seal_block(merge);
        builder.switch_to_block(merge);
        return Ok(builder.use_var(value));
    }
    let (array_slot, index_slot) = cursor;
    let array = builder.ins().load(
        types::I64,
        MemFlagsData::new(),
        abi.frame,
        Offset32::new((array_slot as i32) * 8),
    );
    let object_pattern = (crux::TAG_PREFIX >> 44) | crux::TAG_OBJECT;
    let tag_bits = builder.ins().ushr_imm_u(array, 44);
    let obj_ok = builder
        .ins()
        .icmp_imm_u(IntCC::Equal, tag_bits, object_pattern as i64);
    let dense = builder.create_block();
    let helper_plain = builder.create_block();
    builder.ins().brif(obj_ok, dense, &[], helper_plain, &[]);
    builder.switch_to_block(dense);
    let obj_ptr = builder.ins().band_imm_u(array, crux::PAYLOAD_MASK as i64);
    let obj_ptr = builder.ins().ishl_imm_u(obj_ptr, 4);
    let obj_ptr = builder
        .ins()
        .iadd_imm_s(obj_ptr, crux::heap::GCBOX_DATA_OFFSET as i64);
    let dense_base = builder.ins().load(
        types::I64,
        MemFlagsData::new(),
        obj_ptr,
        Offset32::new(std::mem::offset_of!(crux::JsObject, array_dense) as i32),
    );
    let dense_ok = builder.ins().icmp_imm_u(IntCC::NotEqual, dense_base, 0);
    let bounds = builder.create_block();
    let helper_sync = builder.create_block();
    builder.ins().brif(dense_ok, bounds, &[], helper_sync, &[]);
    builder.switch_to_block(bounds);
    let slots_ptr = builder
        .ins()
        .iadd_imm_s(dense_base, crux::heap::GCBOX_DATA_OFFSET as i64);
    let idx = builder.ins().load(
        types::I64,
        MemFlagsData::new(),
        abi.frame,
        Offset32::new((index_slot as i32) * 8),
    );
    let elem_len = builder.ins().load(
        types::I64,
        MemFlagsData::new(),
        slots_ptr,
        Offset32::new(std::mem::offset_of!(crux::object::ArraySlots, elem_len) as i32),
    );
    let in_bounds = builder.ins().icmp(IntCC::UnsignedLessThan, idx, elem_len);
    let load_blk = builder.create_block();
    builder
        .ins()
        .brif(in_bounds, load_blk, &[], helper_sync, &[]);
    builder.switch_to_block(load_blk);
    let elem_ptr = builder.ins().load(
        types::I64,
        MemFlagsData::new(),
        slots_ptr,
        Offset32::new(std::mem::offset_of!(crux::object::ArraySlots, elem_ptr) as i32),
    );
    let offset = builder.ins().ishl_imm_u(idx, 3);
    let addr = builder.ins().iadd(elem_ptr, offset);
    let bits = builder
        .ins()
        .load(types::I64, MemFlagsData::new(), addr, Offset32::new(0));
    let is_hole = builder
        .ins()
        .icmp_imm_u(IntCC::Equal, bits, crux::value::HOLE_BITS as i64);
    let hit = builder.create_block();
    builder.ins().brif(is_hole, helper_sync, &[], hit, &[]);
    // The hit: bind the slot, bump the cursor, report an element.
    builder.switch_to_block(hit);
    builder.ins().store(
        MemFlagsData::new(),
        bits,
        abi.frame,
        Offset32::new((slot as i32) * 8),
    );
    let next = builder.ins().iadd_imm_u(idx, 1);
    builder.ins().store(
        MemFlagsData::new(),
        next,
        abi.frame,
        Offset32::new((index_slot as i32) * 8),
    );
    let one = builder
        .ins()
        .iconst(types::I64, JsValue::Boolean(true).bits() as i64);
    builder.def_var(value, one);
    builder.ins().jump(merge, &[]);
    // The first decline: abandon the cursor (so every later step runs the
    // helper), hand `for_of_fast_next` the index the inline path reached.
    builder.switch_to_block(helper_sync);
    let undef = builder
        .ins()
        .iconst(types::I64, JsValue::Undefined.bits() as i64);
    builder.ins().store(
        MemFlagsData::new(),
        undef,
        abi.frame,
        Offset32::new((array_slot as i32) * 8),
    );
    let slot_imm = builder.ins().iconst(types::I64, slot as i64);
    let sync_idx = builder.ins().load(
        types::I64,
        MemFlagsData::new(),
        abi.frame,
        Offset32::new((index_slot as i32) * 8),
    );
    let code = call_helper(
        builder,
        helpers,
        abi,
        abi.sig_unary,
        Helper::ForOfFastNext,
        &[slot_imm, sync_idx],
    )?;
    let bits = raw_code_to_bool(builder, code);
    builder.def_var(value, bits);
    builder.ins().jump(merge, &[]);
    // A non-Array receiver: the plain helper (the cursor is already gone).
    builder.switch_to_block(helper_plain);
    plain(builder, helpers, value, merge)?;
    builder.seal_block(merge);
    builder.switch_to_block(merge);
    Ok(builder.use_var(value))
}

/// The inline computed element read: a dense Array's canonical-index element or
/// a numeric TypedArray element, a String-keyed own-data read on a plain object
/// or an Array through the computed-read key cache, declining to
/// `get_member_computed` for every other shape. Ports the per-step
/// `emit_element_read` (`.agents/skills/slag-dense-arrays` §8).
fn emit_element_read(
    builder: &mut FunctionBuilder,
    helpers: &JitHelpers,
    abi: &Abi,
    object: ClifValue,
    key: ClifValue,
    key_int: bool,
) -> Result<ClifValue, Unsupported> {
    let value = builder.declare_var(types::I64);
    let kind = builder.create_block();
    let dense = builder.create_block();
    let typed = builder.create_block();
    let cell = builder.create_block();
    let probe = builder.create_block();
    let member = builder.create_block();
    // The cold paths take the key as a `Value` word. When the key is proven an
    // int32 the word is materialized *on those paths only*: building it in the
    // entry block would run `sextend`+`fcvt`+`bitcast` on every iteration of an
    // indexed loop, which is what the int key exists to avoid.
    let non_object = builder.create_block();
    let slow = builder.create_block();
    let merge = builder.create_block();
    builder.append_block_param(slow, types::I64);

    // Object tag: the top 20 bits equal the packed prefix+Object pattern, so
    // one compare checks the heap prefix and the Object tag.
    let object_pattern = (crux::TAG_PREFIX >> 44) | crux::TAG_OBJECT;
    let tag_bits = builder.ins().ushr_imm_u(object, 44);
    let obj_ok = builder
        .ins()
        .icmp_imm_u(IntCC::Equal, tag_bits, object_pattern as i64);
    builder.ins().brif(obj_ok, kind, &[], non_object, &[]);
    builder.seal_block(kind);
    builder.switch_to_block(non_object);
    let word = if key_int {
        int_to_bits(builder, key)
    } else {
        key
    };
    builder.ins().jump(slow, &[word.into()]);
    builder.seal_block(non_object);

    // The receiver pointer and the dense cursor: `array_dense` is non-null iff
    // the dense representation is active (a spill clears it), so it IS the
    // dense switch; otherwise the object may be a numeric TypedArray. Both
    // arms decline to the computed-read cell (a String key on an object).
    builder.switch_to_block(kind);
    let obj_ptr = builder.ins().band_imm_u(object, crux::PAYLOAD_MASK as i64);
    let obj_ptr = builder.ins().ishl_imm_u(obj_ptr, 4);
    let obj_ptr = builder
        .ins()
        .iadd_imm_s(obj_ptr, crux::heap::GCBOX_DATA_OFFSET as i64);
    let dense_base = builder.ins().load(
        types::I64,
        MemFlagsData::new(),
        obj_ptr,
        Offset32::new(std::mem::offset_of!(crux::JsObject, array_dense) as i32),
    );
    let is_dense = builder.ins().icmp_imm_u(IntCC::NotEqual, dense_base, 0);
    builder.ins().brif(is_dense, dense, &[], typed, &[]);
    builder.seal_block(dense);
    builder.seal_block(typed);
    emit_dense_element_read(
        builder,
        dense_base,
        key,
        key_int.then_some(key),
        dense,
        value,
        cell,
        merge,
    );
    emit_typed_element_read(
        builder,
        obj_ptr,
        key,
        key_int.then_some(key),
        typed,
        value,
        cell,
        merge,
    );

    // G8: the computed-read key cache (the machine twin of the interpreter's
    // `get_member_computed` name resolution) plus the member-value cell. It
    // serves a String-keyed read on a plain object or an Array — the shape the
    // element arms cannot — with no `intern` and no helper: the cell maps the
    // key Value's identity to its interned atom, and the value comes from the
    // cell the store paths maintain.
    builder.seal_block(cell);
    builder.switch_to_block(cell);
    // The cold arm needs the key as a `Value` word; an int32 key is materialized
    // here rather than in the entry block (see `non_object`).
    let key = if key_int {
        int_to_bits(builder, key)
    } else {
        key
    };
    let key_is_string = is_string(builder, key);
    builder
        .ins()
        .brif(key_is_string, probe, &[], slow, &[key.into()]);
    builder.seal_block(probe);
    builder.switch_to_block(probe);
    let cells = builder.ins().load(
        types::I64,
        MemFlagsData::new(),
        abi.vm,
        Offset32::new(std::mem::offset_of!(JitCallContext, computed_read_cells) as i32),
    );
    let cell_slot = emit_computed_read_slot(builder, key);
    let index_bytes = builder
        .ins()
        .imul_imm_s(cell_slot, std::mem::size_of::<ComputedReadCell>() as i64);
    let cell_ptr = builder.ins().iadd(cells, index_bytes);
    let cell_key = builder.ins().load(
        types::I64,
        MemFlagsData::new(),
        cell_ptr,
        Offset32::new(std::mem::offset_of!(ComputedReadCell, key) as i32),
    );
    let key_ok = builder.ins().icmp(IntCC::Equal, cell_key, key);
    builder.ins().brif(key_ok, member, &[], slow, &[key.into()]);
    builder.seal_block(member);
    builder.switch_to_block(member);
    let atom = builder.ins().load(
        types::I32,
        MemFlagsData::new(),
        cell_ptr,
        Offset32::new(std::mem::offset_of!(ComputedReadCell, atom) as i32),
    );
    let live_id = builder.ins().load(
        types::I64,
        MemFlagsData::new(),
        obj_ptr,
        Offset32::new(std::mem::offset_of!(crux::JsObject, id) as i32),
    );
    let live_gen = builder.ins().load(
        types::I32,
        MemFlagsData::new(),
        obj_ptr,
        Offset32::new(std::mem::offset_of!(crux::JsObject, generation) as i32),
    );
    let member_cells = builder.ins().load(
        types::I64,
        MemFlagsData::new(),
        abi.vm,
        Offset32::new(std::mem::offset_of!(JitCallContext, member_value_cells) as i32),
    );
    let atom_bits = builder.ins().uextend(types::I64, atom);
    let member_slot = builder.ins().bxor(live_id, atom_bits);
    let member_slot = builder
        .ins()
        .band_imm_u(member_slot, (MEMBER_CELLS - 1) as i64);
    let member_bytes = builder
        .ins()
        .imul_imm_s(member_slot, std::mem::size_of::<MemberValueCell>() as i64);
    let member_cell = builder.ins().iadd(member_cells, member_bytes);
    let member_id = builder.ins().load(
        types::I64,
        MemFlagsData::new(),
        member_cell,
        Offset32::new(std::mem::offset_of!(MemberValueCell, id) as i32),
    );
    let member_name = builder.ins().load(
        types::I32,
        MemFlagsData::new(),
        member_cell,
        Offset32::new(std::mem::offset_of!(MemberValueCell, name) as i32),
    );
    let member_gen = builder.ins().load(
        types::I32,
        MemFlagsData::new(),
        member_cell,
        Offset32::new(std::mem::offset_of!(MemberValueCell, generation) as i32),
    );
    let member_value = builder.ins().load(
        types::I64,
        MemFlagsData::new(),
        member_cell,
        Offset32::new(std::mem::offset_of!(MemberValueCell, value) as i32),
    );
    let id_ok = builder.ins().icmp(IntCC::Equal, member_id, live_id);
    let name_ok = builder.ins().icmp(IntCC::Equal, member_name, atom);
    let gen_ok = builder.ins().icmp(IntCC::Equal, member_gen, live_gen);
    let id_name_ok = builder.ins().band(id_ok, name_ok);
    let ok = builder.ins().band(id_name_ok, gen_ok);
    builder.def_var(value, member_value);
    builder.ins().brif(ok, merge, &[], slow, &[key.into()]);

    // The helper: the full `[[Get]]` interns the key, serves a prototype
    // element or accessor, and every other shape.
    builder.seal_block(slow);
    builder.switch_to_block(slow);
    let key = builder.block_params(slow)[0];
    let res = call_helper(
        builder,
        helpers,
        abi,
        abi.sig_unary,
        Helper::GetMemberComputed,
        &[object, key],
    )?;
    builder.def_var(value, res);
    builder.ins().jump(merge, &[]);

    builder.seal_block(merge);
    builder.switch_to_block(merge);
    Ok(builder.use_var(value))
}

/// The computed-read cell slot: `runtime::ir::computed_read_cell_index`'s
/// expression as machine code (a wrapping multiply, then the high bits). The
/// emitter and the runtime must compute the identical slot.
fn emit_computed_read_slot(builder: &mut FunctionBuilder, key: ClifValue) -> ClifValue {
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

/// The dense-Array arm of [`emit_element_read`]: the canonical-index gate, the
/// `idx < elem_len` bound, and the hole decline to `slow`. A hole is
/// spec-absent, so the chain may serve it — it must never be returned; a stored
/// `undefined` IS a real value and is served.
#[allow(clippy::too_many_arguments)]
fn emit_dense_element_read(
    builder: &mut FunctionBuilder,
    dense_base: ClifValue,
    key: ClifValue,
    int_key: Option<ClifValue>,
    entry: Block,
    value: Variable,
    slow: Block,
    merge: Block,
) {
    let in_len = builder.create_block();
    let load_blk = builder.create_block();
    let hit = builder.create_block();

    // The canonical-index gate (see `index_gate::canonical_index`). An int32 key
    // is already an integral index below `2^31`, so the gate collapses to a
    // sign extension, and the unsigned bounds compare below rejects a negative
    // one (it becomes a huge `u64`).
    builder.switch_to_block(entry);
    let idx = if let Some(int) = int_key {
        let idx = builder.ins().sextend(types::I64, int);
        builder.ins().jump(in_len, &[]);
        idx
    } else {
        let num = value_as_f64(builder, key);
        let (idx, ok) = crate::index_gate::canonical_index(builder, num);
        builder.ins().brif(ok, in_len, &[], slow, &[]);
        idx
    };
    builder.seal_block(in_len);

    // The bounds gate: `elem_len` is the authoritative materialized length.
    builder.switch_to_block(in_len);
    let slots_ptr = builder
        .ins()
        .iadd_imm_s(dense_base, crux::heap::GCBOX_DATA_OFFSET as i64);
    let elem_len = builder.ins().load(
        types::I64,
        MemFlagsData::new(),
        slots_ptr,
        Offset32::new(std::mem::offset_of!(crux::object::ArraySlots, elem_len) as i32),
    );
    let in_bounds = builder.ins().icmp(IntCC::UnsignedLessThan, idx, elem_len);
    builder.ins().brif(in_bounds, load_blk, &[], slow, &[]);
    builder.seal_block(load_blk);

    // The element load: a hole is spec-absent and must decline to the helper
    // (the chain may serve it), never be returned.
    builder.switch_to_block(load_blk);
    let elem_ptr = builder.ins().load(
        types::I64,
        MemFlagsData::new(),
        slots_ptr,
        Offset32::new(std::mem::offset_of!(crux::object::ArraySlots, elem_ptr) as i32),
    );
    let offset = builder.ins().ishl_imm_u(idx, 3);
    let addr = builder.ins().iadd(elem_ptr, offset);
    let bits = builder
        .ins()
        .load(types::I64, MemFlagsData::new(), addr, Offset32::new(0));
    let is_hole = builder
        .ins()
        .icmp_imm_u(IntCC::Equal, bits, crux::value::HOLE_BITS as i64);
    builder.ins().brif(is_hole, slow, &[], hit, &[]);
    builder.seal_block(hit);
    builder.switch_to_block(hit);
    builder.def_var(value, bits);
    builder.ins().jump(merge, &[]);
}

/// The extracted `%Array.prototype.at%` fast path for a dense Array receiver
/// and a Number index: `k` is ToIntegerOrInfinity(index) (truncated toward
/// zero; NaN is +0), shifted by `length` when negative. An out-of-range `k`
/// answers `undefined` — a real result, not a fallback. A hole, and any index
/// beyond the materialized prefix (where `at_dense`'s `elements.get` misses),
/// jump to `slow`: the chain may serve a hole and only the general call can.
fn emit_array_at_inline(
    builder: &mut FunctionBuilder,
    dense_base: ClifValue,
    index: ClifValue,
    entry: Block,
    slow: Block,
    merge: Block,
    value: Variable,
) {
    let in_range = builder.create_block();
    let load_blk = builder.create_block();
    let hit = builder.create_block();
    let out_of_range = builder.create_block();

    builder.switch_to_block(entry);
    let slots_ptr = builder
        .ins()
        .iadd_imm_s(dense_base, crux::heap::GCBOX_DATA_OFFSET as i64);
    let num = value_as_f64(builder, index);
    // ToIntegerOrInfinity of a Number: truncate toward zero, and map NaN to
    // +0 (the saturating conversion's NaN result is not part of the spec).
    let trunc_i = builder.ins().fcvt_to_sint_sat(types::I64, num);
    let trunc = builder.ins().fcvt_from_sint(types::F64, trunc_i);
    let zero = builder.ins().f64const(0.0);
    let nan = builder.ins().fcmp(FloatCC::NotEqual, num, num);
    let trunc = builder.ins().select(nan, zero, trunc);
    let length = builder.ins().load(
        types::F64,
        MemFlagsData::new(),
        slots_ptr,
        Offset32::new(std::mem::offset_of!(crux::object::ArraySlots, length) as i32),
    );
    let negative = builder.ins().fcmp(FloatCC::LessThan, trunc, zero);
    let shifted = builder.ins().fadd(length, trunc);
    let k = builder.ins().select(negative, shifted, trunc);
    let non_negative = builder.ins().fcmp(FloatCC::GreaterThanOrEqual, k, zero);
    let below = builder.ins().fcmp(FloatCC::LessThan, k, length);
    let in_bounds = builder.ins().band(non_negative, below);
    builder
        .ins()
        .brif(in_bounds, in_range, &[], out_of_range, &[]);
    builder.seal_block(in_range);
    builder.seal_block(out_of_range);

    // `length` can exceed the materialized prefix when the tail is holes;
    // `at_dense` misses those in `elements`, so the chain must answer.
    builder.switch_to_block(in_range);
    let k = crate::index_gate::index_from_number(builder, k);
    let elem_len = builder.ins().load(
        types::I64,
        MemFlagsData::new(),
        slots_ptr,
        Offset32::new(std::mem::offset_of!(crux::object::ArraySlots, elem_len) as i32),
    );
    let materialized = builder.ins().icmp(IntCC::UnsignedLessThan, k, elem_len);
    builder.ins().brif(materialized, load_blk, &[], slow, &[]);
    builder.seal_block(load_blk);

    builder.switch_to_block(load_blk);
    let elem_ptr = builder.ins().load(
        types::I64,
        MemFlagsData::new(),
        slots_ptr,
        Offset32::new(std::mem::offset_of!(crux::object::ArraySlots, elem_ptr) as i32),
    );
    let offset = builder.ins().ishl_imm_u(k, 3);
    let addr = builder.ins().iadd(elem_ptr, offset);
    let bits = builder
        .ins()
        .load(types::I64, MemFlagsData::new(), addr, Offset32::new(0));
    let is_hole = builder
        .ins()
        .icmp_imm_u(IntCC::Equal, bits, crux::value::HOLE_BITS as i64);
    builder.ins().brif(is_hole, slow, &[], hit, &[]);
    builder.seal_block(hit);
    builder.switch_to_block(hit);
    builder.def_var(value, bits);
    builder.ins().jump(merge, &[]);

    builder.switch_to_block(out_of_range);
    let undefined = builder
        .ins()
        .iconst(types::I64, JsValue::Undefined.bits() as i64);
    builder.def_var(value, undefined);
    builder.ins().jump(merge, &[]);
}

/// The numeric-TypedArray arm of [`emit_element_read`], the read mirror of the
/// per-step `emit_typed_array_read_into`. The geometry gate is a READ gate: a
/// detached buffer covers no element (the helper returns `undefined`), a
/// resizable buffer is declined (a fixed view's `array_length` is the effective
/// length only while the buffer has not shrunk below it), and a null data
/// pointer declines before any load. `immutable` is deliberately NOT checked —
/// reads of an immutable buffer are allowed. Float16 and the BigInt kinds are
/// absent (a soft-float decode / a BigInt allocation) and decline.
#[allow(clippy::too_many_arguments)]
fn emit_typed_element_read(
    builder: &mut FunctionBuilder,
    obj_ptr: ClifValue,
    key: ClifValue,
    int_key: Option<ClifValue>,
    entry: Block,
    value: Variable,
    slow: Block,
    merge: Block,
) {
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
    builder.switch_to_block(entry);
    let geom = builder.create_block();
    let key_gate = builder.create_block();
    let mut tests: Vec<Block> = Vec::with_capacity(KINDS.len());
    let mut convs: Vec<Block> = Vec::with_capacity(KINDS.len());
    for _ in 0..KINDS.len() {
        tests.push(builder.create_block());
        convs.push(builder.create_block());
    }
    // The typed-array gate: the object's `typed_array` cell (the slots box base,
    // or 0 when the object is not Integer-Indexed).
    let slots_base = builder.ins().load(
        types::I64,
        MemFlagsData::new(),
        obj_ptr,
        Offset32::new(std::mem::offset_of!(crux::JsObject, typed_array) as i32),
    );
    let slots_ok = builder.ins().icmp_imm_u(IntCC::NotEqual, slots_base, 0);
    builder.ins().brif(slots_ok, geom, &[], slow, &[]);
    builder.seal_block(geom);
    builder.switch_to_block(geom);
    let slots_ptr = builder
        .ins()
        .iadd_imm_s(slots_base, crux::heap::GCBOX_DATA_OFFSET as i64);
    let etype = builder.ins().load(
        types::I8,
        MemFlagsData::new(),
        slots_ptr,
        Offset32::new(std::mem::offset_of!(crux::object::TypedArraySlots, element_type) as i32),
    );
    const STATE_OFFSET: usize = std::mem::offset_of!(crux::object::TypedArraySlots, buffer)
        + std::mem::offset_of!(crux::typed_array::SharedBuffer, state);
    const FLAGS_OFFSET: usize = std::mem::offset_of!(crux::object::TypedArraySlots, buffer)
        + std::mem::offset_of!(crux::typed_array::SharedBuffer, flags);
    let state_addr = builder.ins().load(
        types::I64,
        MemFlagsData::new(),
        slots_ptr,
        Offset32::new(STATE_OFFSET as i32),
    );
    let flags_addr = builder.ins().load(
        types::I64,
        MemFlagsData::new(),
        slots_ptr,
        Offset32::new(FLAGS_OFFSET as i32),
    );
    let data = builder.ins().load(
        types::I64,
        MemFlagsData::new(),
        state_addr,
        Offset32::new(std::mem::offset_of!(crux::typed_array::BlockState, data) as i32),
    );
    // The buffer flags are four contiguous bytes at the `detached` offset (see
    // byteblock's layout assertion); a single masked `i32` load replaces the
    // byte loads + compares. The READ arm ignores `immutable` (reads are legal
    // on an immutable buffer), so its mask clears that byte; `detached`,
    // `resizable` and `is_shared` must all be clear (a resizable/shared storage
    // can move or be touched concurrently, which the plain inline read must not
    // assume).
    let arr_len = builder.ins().load(
        types::I64,
        MemFlagsData::new(),
        slots_ptr,
        Offset32::new(std::mem::offset_of!(crux::object::TypedArraySlots, array_length) as i32),
    );
    let byte_offset = builder.ins().load(
        types::I64,
        MemFlagsData::new(),
        slots_ptr,
        Offset32::new(std::mem::offset_of!(crux::object::TypedArraySlots, byte_offset) as i32),
    );
    let flags_ok = emit_buffer_flags_ok(builder, flags_addr, true);
    let has_data = builder.ins().icmp_imm_u(IntCC::NotEqual, data, 0);
    let geom_ok = builder.ins().band(flags_ok, has_data);
    builder.ins().brif(geom_ok, key_gate, &[], slow, &[]);
    builder.seal_block(key_gate);
    // The key gate + bounds (the dense arm's gate, plus the element-count bound).
    builder.switch_to_block(key_gate);
    let base = builder.ins().iadd(data, byte_offset);
    let idx = if let Some(int) = int_key {
        let idx = builder.ins().sextend(types::I64, int);
        let in_bounds = builder.ins().icmp(IntCC::UnsignedLessThan, idx, arr_len);
        builder.ins().brif(in_bounds, tests[0], &[], slow, &[]);
        idx
    } else {
        let num = value_as_f64(builder, key);
        let (idx, key_ok) = crate::index_gate::canonical_index(builder, num);
        let in_bounds = builder.ins().icmp(IntCC::UnsignedLessThan, idx, arr_len);
        let read_ok = builder.ins().band(key_ok, in_bounds);
        builder.ins().brif(read_ok, tests[0], &[], slow, &[]);
        idx
    };
    builder.seal_block(tests[0]);
    // The element-kind dispatch: one test per supported kind, chained; the last
    // kind's miss is `slow`.
    for i in 0..KINDS.len() {
        builder.switch_to_block(tests[i]);
        let matches = builder
            .ins()
            .icmp_imm_u(IntCC::Equal, etype, KINDS[i].0 as i64);
        let next = if i + 1 < KINDS.len() {
            tests[i + 1]
        } else {
            slow
        };
        builder.ins().brif(matches, convs[i], &[], next, &[]);
        builder.seal_block(convs[i]);
        if i + 1 < KINDS.len() {
            builder.seal_block(tests[i + 1]);
        }
    }
    for (i, &(_, width, signed, float)) in KINDS.iter().enumerate() {
        builder.switch_to_block(convs[i]);
        let shift = match width {
            1 => 0,
            2 => 1,
            4 => 2,
            _ => 3,
        };
        let scaled = if shift == 0 {
            idx
        } else {
            builder.ins().ishl_imm_u(idx, shift)
        };
        let addr = builder.ins().iadd(base, scaled);
        let bits = if float {
            emit_typed_element_float(builder, addr, width)
        } else {
            emit_typed_element_number(builder, addr, width, signed)
        };
        builder.def_var(value, bits);
        builder.ins().jump(merge, &[]);
    }
}

/// The numeric-TypedArray arm of [`emit_element_store`]: the write mirror of
/// [`emit_typed_element_read`]. A fixed view over a detached, immutable or
/// resizable buffer declines; so does a value that is not already a valid
/// Number of the element kind (a fractional or out-of-range Number, a heap value
/// needing ToNumber, NaN/Infinity into a float view), which the helper converts
/// with the exact observable behavior.
#[allow(clippy::too_many_arguments)]
fn emit_typed_element_store(
    builder: &mut FunctionBuilder,
    obj_ptr: ClifValue,
    key: ClifValue,
    key_int: bool,
    value: ClifValue,
    entry: Block,
    slow: Block,
    merge: Block,
) {
    // (discriminant, element width in bytes, signed, float, value min, value max).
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
    builder.switch_to_block(entry);
    let geom = builder.create_block();
    let key_gate = builder.create_block();
    let mut tests: Vec<Block> = Vec::with_capacity(KINDS.len());
    let mut bodies: Vec<Block> = Vec::with_capacity(KINDS.len());
    for _ in 0..KINDS.len() {
        tests.push(builder.create_block());
        bodies.push(builder.create_block());
    }
    // The typed-array gate: the object's `typed_array` cell.
    let slots_base = builder.ins().load(
        types::I64,
        MemFlagsData::new(),
        obj_ptr,
        Offset32::new(std::mem::offset_of!(crux::JsObject, typed_array) as i32),
    );
    let slots_ok = builder.ins().icmp_imm_u(IntCC::NotEqual, slots_base, 0);
    builder.ins().brif(slots_ok, geom, &[], slow, &[]);
    builder.seal_block(geom);
    builder.switch_to_block(geom);
    let slots_ptr = builder
        .ins()
        .iadd_imm_s(slots_base, crux::heap::GCBOX_DATA_OFFSET as i64);
    let etype = builder.ins().load(
        types::I8,
        MemFlagsData::new(),
        slots_ptr,
        Offset32::new(std::mem::offset_of!(crux::object::TypedArraySlots, element_type) as i32),
    );
    const STATE_OFFSET: usize = std::mem::offset_of!(crux::object::TypedArraySlots, buffer)
        + std::mem::offset_of!(crux::typed_array::SharedBuffer, state);
    const FLAGS_OFFSET: usize = std::mem::offset_of!(crux::object::TypedArraySlots, buffer)
        + std::mem::offset_of!(crux::typed_array::SharedBuffer, flags);
    let state_addr = builder.ins().load(
        types::I64,
        MemFlagsData::new(),
        slots_ptr,
        Offset32::new(STATE_OFFSET as i32),
    );
    let flags_addr = builder.ins().load(
        types::I64,
        MemFlagsData::new(),
        slots_ptr,
        Offset32::new(FLAGS_OFFSET as i32),
    );
    let data = builder.ins().load(
        types::I64,
        MemFlagsData::new(),
        state_addr,
        Offset32::new(std::mem::offset_of!(crux::typed_array::BlockState, data) as i32),
    );
    // The four buffer flags are four contiguous bytes at the `detached`
    // offset (see byteblock's layout assertion); one `i32` load's zero test
    // replaces four byte loads + compares. A write needs ALL four clear:
    // detached/resizable/is_shared for the same reasons as the read, and
    // `immutable` because a write through an immutable buffer must not bypass
    // the TypeError the helper raises.
    let arr_len = builder.ins().load(
        types::I64,
        MemFlagsData::new(),
        slots_ptr,
        Offset32::new(std::mem::offset_of!(crux::object::TypedArraySlots, array_length) as i32),
    );
    let byte_offset = builder.ins().load(
        types::I64,
        MemFlagsData::new(),
        slots_ptr,
        Offset32::new(std::mem::offset_of!(crux::object::TypedArraySlots, byte_offset) as i32),
    );
    let clear_ok = emit_buffer_flags_ok(builder, flags_addr, false);
    let has_data = builder.ins().icmp_imm_u(IntCC::NotEqual, data, 0);
    let geom_ok = builder.ins().band(clear_ok, has_data);
    builder.ins().brif(geom_ok, key_gate, &[], slow, &[]);
    builder.seal_block(key_gate);
    // The canonical-index key gate (same as the dense arm's, plus the
    // element-count bound).
    builder.switch_to_block(key_gate);
    let base = builder.ins().iadd(data, byte_offset);
    let idx = if key_int {
        let idx = builder.ins().sextend(types::I64, key);
        let in_bounds = builder.ins().icmp(IntCC::UnsignedLessThan, idx, arr_len);
        builder.ins().brif(in_bounds, tests[0], &[], slow, &[]);
        idx
    } else {
        let num = value_as_f64(builder, key);
        let (idx, key_ok) = crate::index_gate::canonical_index(builder, num);
        let in_bounds = builder.ins().icmp(IntCC::UnsignedLessThan, idx, arr_len);
        let write_ok = builder.ins().band(key_ok, in_bounds);
        builder.ins().brif(write_ok, tests[0], &[], slow, &[]);
        idx
    };
    builder.seal_block(tests[0]);
    // The element-kind dispatch: one test per supported kind, chained; the
    // last kind's miss is `slow`.
    for i in 0..KINDS.len() {
        builder.switch_to_block(tests[i]);
        let matches = builder
            .ins()
            .icmp_imm_u(IntCC::Equal, etype, KINDS[i].0 as i64);
        let next = if i + 1 < KINDS.len() {
            tests[i + 1]
        } else {
            slow
        };
        builder.ins().brif(matches, bodies[i], &[], next, &[]);
        builder.seal_block(bodies[i]);
        if i + 1 < KINDS.len() {
            builder.seal_block(tests[i + 1]);
        }
    }
    for (i, &(_, width, signed, float, vmin, vmax)) in KINDS.iter().enumerate() {
        builder.switch_to_block(bodies[i]);
        if float {
            // A finite Number only: an ordered comparison is false for NaN
            // (which is also how a heap value's bits decode) and for the
            // infinities, so those go to the helper, which distinguishes a
            // real NaN from the NaN-boxed non-Number tags.
            let vnum = value_as_f64(builder, value);
            let lo = builder.ins().f64const(vmin);
            let hi = builder.ins().f64const(vmax);
            let gt = builder.ins().fcmp(FloatCC::GreaterThan, vnum, lo);
            let lt = builder.ins().fcmp(FloatCC::LessThan, vnum, hi);
            let ok = builder.ins().band(gt, lt);
            let write = builder.create_block();
            builder.ins().brif(ok, write, &[], slow, &[]);
            builder.seal_block(write);
            builder.switch_to_block(write);
            let addr = typed_element_addr(builder, base, idx, width);
            if width == 4 {
                let narrow = builder.ins().fdemote(types::F32, vnum);
                let bits = builder
                    .ins()
                    .bitcast(types::I32, MemFlagsData::new(), narrow);
                builder
                    .ins()
                    .store(MemFlagsData::new(), bits, addr, Offset32::new(0));
            } else {
                builder
                    .ins()
                    .store(MemFlagsData::new(), value, addr, Offset32::new(0));
            }
            builder.ins().jump(merge, &[]);
            continue;
        }
        let vnum = value_as_f64(builder, value);
        let lo = builder.ins().f64const(vmin);
        let hi = builder.ins().f64const(vmax);
        let ge = builder.ins().fcmp(FloatCC::GreaterThanOrEqual, vnum, lo);
        let le = builder.ins().fcmp(FloatCC::LessThanOrEqual, vnum, hi);
        // The saturating conversions never trap on the NaN bits of a heap
        // value; the round trip below then rejects them. The signed pair is
        // single-instruction on x86-64 and exact inside each kind's range
        // (`vmin`/`vmax`), so the unsigned forms' software sequences buy
        // nothing.
        let (conv, vback) = if signed {
            let conv = builder.ins().fcvt_to_sint_sat(types::I64, vnum);
            let back = builder.ins().fcvt_from_sint(types::F64, conv);
            (conv, back)
        } else {
            let conv = crate::index_gate::index_from_number(builder, vnum);
            let back = crate::index_gate::number_from_index(builder, conv);
            (conv, back)
        };
        // The round trip rejects a fractional or out-of-range Number (and
        // -0.0 passes as 0, which is what ToIntegerOrInfinity(-0) is).
        let integral = builder.ins().fcmp(FloatCC::Equal, vback, vnum);
        let in_range = builder.ins().band(ge, le);
        let ok = builder.ins().band(in_range, integral);
        let write = builder.create_block();
        builder.ins().brif(ok, write, &[], slow, &[]);
        builder.seal_block(write);
        builder.switch_to_block(write);
        let addr = typed_element_addr(builder, base, idx, width);
        let narrowed = match width {
            1 => builder.ins().ireduce(types::I8, conv),
            2 => builder.ins().ireduce(types::I16, conv),
            _ => builder.ins().ireduce(types::I32, conv),
        };
        builder
            .ins()
            .store(MemFlagsData::new(), narrowed, addr, Offset32::new(0));
        builder.ins().jump(merge, &[]);
    }
}

/// The byte address of element `idx` in a TypedArray view (the element width
/// selects the shift).
fn typed_element_addr(
    builder: &mut FunctionBuilder,
    base: ClifValue,
    idx: ClifValue,
    width: u8,
) -> ClifValue {
    let shift = match width {
        1 => 0,
        2 => 1,
        4 => 2,
        _ => 3,
    };
    let scaled = if shift == 0 {
        idx
    } else {
        builder.ins().ishl_imm_u(idx, shift)
    };
    builder.ins().iadd(base, scaled)
}

/// Whether a plain inline TypedArray element access is safe: the buffer flags
/// word is clear. `detached`, `resizable`, `is_shared` must be clear always, and
/// `immutable` too for a write (`ignore_immutable` is the read arm, which the
/// spec allows on an immutable buffer). The four flags are four contiguous
/// bytes at the `detached` offset (byteblock asserts it), so one masked `i32`
/// load + zero test replaces four byte loads and compares.
fn emit_buffer_flags_ok(
    builder: &mut FunctionBuilder,
    flags_addr: ClifValue,
    ignore_immutable: bool,
) -> ClifValue {
    let word = builder.ins().load(
        types::I32,
        MemFlagsData::new(),
        flags_addr,
        Offset32::new(std::mem::offset_of!(crux::typed_array::BufferFlags, detached) as i32),
    );
    if ignore_immutable {
        // little-endian: detached@0..7, immutable@8..15, resizable@16..23,
        // is_shared@24..31. Keep every byte but clear `immutable` from the test.
        let masked = builder.ins().band_imm_u(word, 0xFFFF_00FFu32 as i64);
        builder.ins().icmp_imm_u(IntCC::Equal, masked, 0)
    } else {
        builder.ins().icmp_imm_u(IntCC::Equal, word, 0)
    }
}

/// Load a numeric TypedArray element at `addr` and convert it to NaN-boxed
/// Number bits: `width` bytes, `signed` selecting sign- vs zero-extension.
fn emit_typed_element_number(
    builder: &mut FunctionBuilder,
    addr: ClifValue,
    width: u8,
    signed: bool,
) -> ClifValue {
    debug_assert!(width < 8, "8-byte integer elements are BigInt (declined)");
    let loaded = match width {
        1 => builder
            .ins()
            .load(types::I8, MemFlagsData::new(), addr, Offset32::new(0)),
        2 => builder
            .ins()
            .load(types::I16, MemFlagsData::new(), addr, Offset32::new(0)),
        _ => builder
            .ins()
            .load(types::I32, MemFlagsData::new(), addr, Offset32::new(0)),
    };
    let wide = if signed {
        builder.ins().sextend(types::I64, loaded)
    } else {
        builder.ins().uextend(types::I64, loaded)
    };
    let num = if signed {
        builder.ins().fcvt_from_sint(types::F64, wide)
    } else {
        crate::index_gate::number_from_index(builder, wide)
    };
    builder.ins().bitcast(types::I64, MemFlagsData::new(), num)
}

/// Load a Float32/Float64 TypedArray element at `addr` as NaN-boxed Number bits
/// (a Float64's stored bytes are already its Number bits; a Float32 widens).
fn emit_typed_element_float(
    builder: &mut FunctionBuilder,
    addr: ClifValue,
    width: u8,
) -> ClifValue {
    let bits = if width == 4 {
        let raw = builder
            .ins()
            .load(types::I32, MemFlagsData::new(), addr, Offset32::new(0));
        let narrow = builder.ins().bitcast(types::F32, MemFlagsData::new(), raw);
        let wide = builder.ins().fpromote(types::F64, narrow);
        builder.ins().bitcast(types::I64, MemFlagsData::new(), wide)
    } else {
        builder
            .ins()
            .load(types::I64, MemFlagsData::new(), addr, Offset32::new(0))
    };
    crate::index_gate::canonical_float_bits(builder, bits)
}

/// The inline direct-mapped global-value read (the read mirror of the per-step
/// `emit_global_read_probe`): validate the cell's name and captured
/// identity/generation against the global object's LIVE id/generation, returning
/// the cached value on a hit and calling `fallback` (`get_global` for
/// `LoadGlobal`, `load_ident` for `LoadIdent`) on a miss. `gated` adds the
/// `globals_unshadowed` check an env-resolved read needs.
fn emit_global_read(
    builder: &mut FunctionBuilder,
    helpers: &JitHelpers,
    abi: &Abi,
    atom: u32,
    gated: bool,
    fallback: Helper,
) -> Result<ClifValue, Unsupported> {
    let value = builder.declare_var(types::I64);
    let probe = builder.create_block();
    let slow = builder.create_block();
    let merge = builder.create_block();

    let global = builder.ins().load(
        types::I64,
        MemFlagsData::new(),
        abi.vm,
        Offset32::new(std::mem::offset_of!(JitCallContext, global_object) as i32),
    );
    let cells = builder.ins().load(
        types::I64,
        MemFlagsData::new(),
        abi.vm,
        Offset32::new(std::mem::offset_of!(JitCallContext, global_value_cells) as i32),
    );
    let has_global = builder.ins().icmp_imm_u(IntCC::NotEqual, global, 0);
    let gate = if gated {
        let clean = builder.ins().load(
            types::I8,
            MemFlagsData::new(),
            abi.vm,
            Offset32::new(std::mem::offset_of!(JitCallContext, globals_unshadowed) as i32),
        );
        let clean_ok = builder.ins().icmp_imm_u(IntCC::NotEqual, clean, 0);
        builder.ins().band(has_global, clean_ok)
    } else {
        has_global
    };
    builder.ins().brif(gate, probe, &[], slow, &[]);
    builder.seal_block(probe);

    // The fast path: the cell's name and captured version must match the live
    // global (a stale cell, another realm's global, or a mid-run mutation all
    // miss).
    builder.switch_to_block(probe);
    let live_id = builder.ins().load(
        types::I64,
        MemFlagsData::new(),
        global,
        Offset32::new(std::mem::offset_of!(crux::JsObject, id) as i32),
    );
    let live_gen = builder.ins().load(
        types::I32,
        MemFlagsData::new(),
        global,
        Offset32::new(std::mem::offset_of!(crux::JsObject, generation) as i32),
    );
    let cell = builder.ins().iadd_imm_s(
        cells,
        ((atom as usize & (GLOBAL_CELLS - 1)) * std::mem::size_of::<GlobalValueCell>()) as i64,
    );
    let cell_name = builder.ins().load(
        types::I32,
        MemFlagsData::new(),
        cell,
        Offset32::new(std::mem::offset_of!(GlobalValueCell, name) as i32),
    );
    let cell_id = builder.ins().load(
        types::I64,
        MemFlagsData::new(),
        cell,
        Offset32::new(std::mem::offset_of!(GlobalValueCell, global_id) as i32),
    );
    let cell_gen = builder.ins().load(
        types::I32,
        MemFlagsData::new(),
        cell,
        Offset32::new(std::mem::offset_of!(GlobalValueCell, generation) as i32),
    );
    let cell_value = builder.ins().load(
        types::I64,
        MemFlagsData::new(),
        cell,
        Offset32::new(std::mem::offset_of!(GlobalValueCell, value) as i32),
    );
    let name_ok = builder
        .ins()
        .icmp_imm_u(IntCC::Equal, cell_name, atom as i64);
    let id_ok = builder.ins().icmp(IntCC::Equal, cell_id, live_id);
    let gen_ok = builder.ins().icmp(IntCC::Equal, cell_gen, live_gen);
    let ok = builder.ins().band(name_ok, id_ok);
    let ok = builder.ins().band(ok, gen_ok);
    builder.def_var(value, cell_value);
    builder.ins().brif(ok, merge, &[], slow, &[]);

    // The helper: the full resolve (which also warms the cell for the next
    // read when the binding is a global data property).
    builder.seal_block(slow);
    builder.switch_to_block(slow);
    let name = builder.ins().iconst(types::I64, atom as i64);
    let res = call_helper(builder, helpers, abi, abi.sig_bool, fallback, &[name])?;
    builder.def_var(value, res);
    builder.ins().jump(merge, &[]);

    builder.seal_block(merge);
    builder.switch_to_block(merge);
    Ok(builder.use_var(value))
}

/// Load the active `Activation` pointer from the ctx's `activation` field.
fn act_ptr(builder: &mut FunctionBuilder, ctx: ClifValue) -> ClifValue {
    builder.ins().load(
        types::I64,
        MemFlagsData::new(),
        ctx,
        Offset32::new(std::mem::offset_of!(JitCallContext, activation) as i32),
    )
}

/// Load an `Activation` field from an activation pointer.
fn load_act(builder: &mut FunctionBuilder, act: ClifValue, offset: usize) -> ClifValue {
    builder.ins().load(
        types::I64,
        MemFlagsData::new(),
        act,
        Offset32::new(offset as i32),
    )
}

/// Store an `Activation` field through an activation pointer.
fn store_act(builder: &mut FunctionBuilder, act: ClifValue, offset: usize, value: ClifValue) {
    builder.ins().store(
        MemFlagsData::new(),
        value,
        act,
        Offset32::new(offset as i32),
    );
}

/// The ctx's running `Vm` pointer.
fn ctx_vm_ptr(builder: &mut FunctionBuilder, ctx: ClifValue) -> ClifValue {
    builder.ins().load(
        types::I64,
        MemFlagsData::new(),
        ctx,
        Offset32::new(std::mem::offset_of!(JitCallContext, vm) as i32),
    )
}

/// Inline `Op::CompletionListBegin`: save the completion register on the
/// statement-list stack when the Vec has capacity, falling back to the helper
/// to grow the stack.
fn emit_completion_list_begin(
    builder: &mut FunctionBuilder,
    helpers: &JitHelpers,
    abi: &Abi,
) -> Result<(), Unsupported> {
    let vm = ctx_vm_ptr(builder, abi.vm);
    let has_vm = builder.ins().icmp_imm_u(IntCC::NotEqual, vm, 0);
    let probe = builder.create_block();
    let store = builder.create_block();
    let slow = builder.create_block();
    let merge = builder.create_block();
    builder.ins().brif(has_vm, probe, &[], slow, &[]);
    builder.switch_to_block(probe);
    builder.seal_block(probe);
    let len = builder.ins().load(
        types::I64,
        MemFlagsData::new(),
        vm,
        Offset32::new(VM_LIST_STACK_LEN_OFFSET as i32),
    );
    let cap = builder.ins().load(
        types::I64,
        MemFlagsData::new(),
        vm,
        Offset32::new(VM_LIST_STACK_CAP_OFFSET as i32),
    );
    let room = builder.ins().icmp(IntCC::UnsignedLessThan, len, cap);
    builder.ins().brif(room, store, &[], slow, &[]);
    builder.switch_to_block(store);
    builder.seal_block(store);
    let ptr = builder.ins().load(
        types::I64,
        MemFlagsData::new(),
        vm,
        Offset32::new(VM_LIST_STACK_PTR_OFFSET as i32),
    );
    let size = builder
        .ins()
        .iconst(types::I64, LIST_STACK_ENTRY_SIZE as i64);
    let offset = builder.ins().imul(len, size);
    let dest = builder.ins().iadd(ptr, offset);
    let act = act_ptr(builder, abi.vm);
    let value = load_act(builder, act, ACT_COMPLETION_OFFSET);
    let empty = builder.ins().load(
        types::I8,
        MemFlagsData::new(),
        act,
        Offset32::new(ACT_COMPLETION_IS_EMPTY_OFFSET as i32),
    );
    builder.ins().store(
        MemFlagsData::new(),
        value,
        dest,
        Offset32::new(LIST_STACK_VALUE_OFFSET as i32),
    );
    builder.ins().store(
        MemFlagsData::new(),
        empty,
        dest,
        Offset32::new(LIST_STACK_EMPTY_OFFSET as i32),
    );
    let undefined = builder
        .ins()
        .iconst(types::I64, JsValue::Undefined.bits() as i64);
    store_act(builder, act, ACT_COMPLETION_OFFSET, undefined);
    let one = builder.ins().iconst(types::I8, 1);
    builder.ins().store(
        MemFlagsData::new(),
        one,
        act,
        Offset32::new(ACT_COMPLETION_IS_EMPTY_OFFSET as i32),
    );
    let next = builder.ins().iadd_imm_u(len, 1);
    builder.ins().store(
        MemFlagsData::new(),
        next,
        vm,
        Offset32::new(VM_LIST_STACK_LEN_OFFSET as i32),
    );
    builder.ins().jump(merge, &[]);
    builder.switch_to_block(slow);
    builder.seal_block(slow);
    call_helper(
        builder,
        helpers,
        abi,
        abi.sig_tdz,
        Helper::CoreCompletionListBegin,
        &[],
    )?;
    builder.ins().jump(merge, &[]);
    builder.seal_block(merge);
    builder.switch_to_block(merge);
    Ok(())
}

/// Inline `Op::CompletionListEnd`: pop the statement-list completion save and
/// restore it only when the current completion is still empty (the
/// interpreter's `list_stack` rule).
fn emit_completion_list_end(
    builder: &mut FunctionBuilder,
    helpers: &JitHelpers,
    abi: &Abi,
) -> Result<(), Unsupported> {
    let vm = ctx_vm_ptr(builder, abi.vm);
    let has_vm = builder.ins().icmp_imm_u(IntCC::NotEqual, vm, 0);
    let probe = builder.create_block();
    let slow = builder.create_block();
    let merge = builder.create_block();
    builder.ins().brif(has_vm, probe, &[], slow, &[]);
    builder.switch_to_block(probe);
    builder.seal_block(probe);
    let len = builder.ins().load(
        types::I64,
        MemFlagsData::new(),
        vm,
        Offset32::new(VM_LIST_STACK_LEN_OFFSET as i32),
    );
    let nonempty = builder.ins().icmp_imm_u(IntCC::NotEqual, len, 0);
    let pop = builder.create_block();
    let done = builder.create_block();
    builder.ins().brif(nonempty, pop, &[], done, &[]);
    builder.switch_to_block(done);
    builder.seal_block(done);
    builder.ins().jump(merge, &[]);
    builder.switch_to_block(pop);
    builder.seal_block(pop);
    let one = builder.ins().iconst(types::I64, 1);
    let prev = builder.ins().isub(len, one);
    builder.ins().store(
        MemFlagsData::new(),
        prev,
        vm,
        Offset32::new(VM_LIST_STACK_LEN_OFFSET as i32),
    );
    let act = act_ptr(builder, abi.vm);
    let empty = builder.ins().load(
        types::I8,
        MemFlagsData::new(),
        act,
        Offset32::new(ACT_COMPLETION_IS_EMPTY_OFFSET as i32),
    );
    let is_empty = builder.ins().icmp_imm_u(IntCC::NotEqual, empty, 0);
    let restore = builder.create_block();
    builder.ins().brif(is_empty, restore, &[], merge, &[]);
    builder.switch_to_block(restore);
    builder.seal_block(restore);
    let ptr = builder.ins().load(
        types::I64,
        MemFlagsData::new(),
        vm,
        Offset32::new(VM_LIST_STACK_PTR_OFFSET as i32),
    );
    let size = builder
        .ins()
        .iconst(types::I64, LIST_STACK_ENTRY_SIZE as i64);
    let offset = builder.ins().imul(prev, size);
    let entry = builder.ins().iadd(ptr, offset);
    let value = builder.ins().load(
        types::I64,
        MemFlagsData::new(),
        entry,
        Offset32::new(LIST_STACK_VALUE_OFFSET as i32),
    );
    let saved_empty = builder.ins().load(
        types::I8,
        MemFlagsData::new(),
        entry,
        Offset32::new(LIST_STACK_EMPTY_OFFSET as i32),
    );
    store_act(builder, act, ACT_COMPLETION_OFFSET, value);
    builder.ins().store(
        MemFlagsData::new(),
        saved_empty,
        act,
        Offset32::new(ACT_COMPLETION_IS_EMPTY_OFFSET as i32),
    );
    builder.ins().jump(merge, &[]);
    builder.switch_to_block(slow);
    builder.seal_block(slow);
    call_helper(
        builder,
        helpers,
        abi,
        abi.sig_tdz,
        Helper::CoreCompletionListEnd,
        &[],
    )?;
    builder.ins().jump(merge, &[]);
    builder.seal_block(merge);
    builder.switch_to_block(merge);
    Ok(())
}

/// The inline 1-unit append fast path for `Op::BuilderAppend` (the mirror of
/// the per-step `LeafOp::BuilderAppend` emitter): append the cached unit
/// straight into the builder buffer when the owner, operand and capacity match,
/// else take the helper (which decodes, grows, or runs the generic `+`).
fn emit_builder_append(
    builder: &mut FunctionBuilder,
    helpers: &JitHelpers,
    abi: &Abi,
    slot: u32,
    right: ClifValue,
) -> Result<(), Unsupported> {
    let slot_imm = builder.ins().iconst(types::I64, slot as i64);
    let vm = ctx_vm_ptr(builder, abi.vm);
    let has_vm = builder.ins().icmp_imm_u(IntCC::NotEqual, vm, 0);
    let check = builder.create_block();
    let fast = builder.create_block();
    let store = builder.create_block();
    let slow = builder.create_block();
    let merge = builder.create_block();
    builder.ins().brif(has_vm, check, &[], slow, &[]);
    builder.switch_to_block(check);
    builder.seal_block(check);
    let builder_off = runtime::jit::VM_BUILDER_OFFSET;
    let owner = builder.ins().load(
        types::I64,
        MemFlagsData::new(),
        vm,
        Offset32::new((builder_off + runtime::jit::BUILDER_OWNER_OFFSET) as i32),
    );
    let owner_ok = builder.ins().icmp(IntCC::Equal, owner, slot_imm);
    let enabled = builder.ins().load(
        types::I8,
        MemFlagsData::new(),
        vm,
        Offset32::new((builder_off + runtime::jit::BUILDER_ENABLED_OFFSET) as i32),
    );
    let enabled_ok = builder.ins().icmp_imm_u(IntCC::NotEqual, enabled, 0);
    let rhs_ok = builder.ins().load(
        types::I8,
        MemFlagsData::new(),
        vm,
        Offset32::new((builder_off + runtime::jit::BUILDER_RHS_OK_OFFSET) as i32),
    );
    let rhs_ok = builder.ins().icmp_imm_u(IntCC::NotEqual, rhs_ok, 0);
    let rhs_bits = builder.ins().load(
        types::I64,
        MemFlagsData::new(),
        vm,
        Offset32::new((builder_off + runtime::jit::BUILDER_RHS_BITS_OFFSET) as i32),
    );
    let rhs_match = builder.ins().icmp(IntCC::Equal, rhs_bits, right);
    let cond = builder.ins().band(owner_ok, enabled_ok);
    let cond = builder.ins().band(cond, rhs_ok);
    let cond = builder.ins().band(cond, rhs_match);
    builder.ins().brif(cond, fast, &[], slow, &[]);
    builder.switch_to_block(fast);
    builder.seal_block(fast);
    let len_off = (builder_off + runtime::jit::BUILDER_LEN_OFFSET) as i32;
    let len = builder
        .ins()
        .load(types::I64, MemFlagsData::new(), vm, Offset32::new(len_off));
    let cap = builder.ins().load(
        types::I64,
        MemFlagsData::new(),
        vm,
        Offset32::new((builder_off + runtime::jit::BUILDER_CAP_OFFSET) as i32),
    );
    let has_cap = builder.ins().icmp(IntCC::UnsignedLessThan, len, cap);
    builder.ins().brif(has_cap, store, &[], slow, &[]);
    builder.switch_to_block(store);
    builder.seal_block(store);
    let ptr = builder.ins().load(
        types::I64,
        MemFlagsData::new(),
        vm,
        Offset32::new((builder_off + runtime::jit::BUILDER_BUF_OFFSET) as i32),
    );
    let unit = builder.ins().load(
        types::I16,
        MemFlagsData::new(),
        vm,
        Offset32::new((builder_off + runtime::jit::BUILDER_RHS_UNIT_OFFSET) as i32),
    );
    let two = builder.ins().iconst(types::I64, 2);
    let byte_off = builder.ins().imul(len, two);
    let dest = builder.ins().iadd(ptr, byte_off);
    builder.ins().store(MemFlagsData::new(), unit, dest, 0);
    let one = builder.ins().iconst(types::I64, 1);
    let next = builder.ins().iadd(len, one);
    builder
        .ins()
        .store(MemFlagsData::new(), next, vm, Offset32::new(len_off));
    builder.ins().jump(merge, &[]);
    builder.switch_to_block(slow);
    builder.seal_block(slow);
    call_helper(
        builder,
        helpers,
        abi,
        abi.sig_unary,
        Helper::BuilderAppend,
        &[slot_imm, right],
    )?;
    builder.ins().jump(merge, &[]);
    builder.seal_block(merge);
    builder.switch_to_block(merge);
    Ok(())
}

/// The inline `Op::BuilderLength`: the live builder cursor length when the
/// builder owns the slot, else the helper's exact `slot.length`.
fn emit_builder_length(
    builder: &mut FunctionBuilder,
    helpers: &JitHelpers,
    abi: &Abi,
    slot: u32,
) -> Result<ClifValue, Unsupported> {
    let slot_imm = builder.ins().iconst(types::I64, slot as i64);
    let vm = ctx_vm_ptr(builder, abi.vm);
    let has_vm = builder.ins().icmp_imm_u(IntCC::NotEqual, vm, 0);
    let check = builder.create_block();
    let fast = builder.create_block();
    let slow = builder.create_block();
    let merge = builder.create_block();
    let result = builder.declare_var(types::I64);
    builder.ins().brif(has_vm, check, &[], slow, &[]);
    builder.switch_to_block(check);
    builder.seal_block(check);
    let builder_off = runtime::jit::VM_BUILDER_OFFSET;
    let owner = builder.ins().load(
        types::I64,
        MemFlagsData::new(),
        vm,
        Offset32::new((builder_off + runtime::jit::BUILDER_OWNER_OFFSET) as i32),
    );
    let owner_ok = builder.ins().icmp(IntCC::Equal, owner, slot_imm);
    let enabled = builder.ins().load(
        types::I8,
        MemFlagsData::new(),
        vm,
        Offset32::new((builder_off + runtime::jit::BUILDER_ENABLED_OFFSET) as i32),
    );
    let enabled_ok = builder.ins().icmp_imm_u(IntCC::NotEqual, enabled, 0);
    let ok = builder.ins().band(owner_ok, enabled_ok);
    builder.ins().brif(ok, fast, &[], slow, &[]);
    builder.switch_to_block(fast);
    builder.seal_block(fast);
    let len = builder.ins().load(
        types::I64,
        MemFlagsData::new(),
        vm,
        Offset32::new((builder_off + runtime::jit::BUILDER_LEN_OFFSET) as i32),
    );
    let len_f = builder.ins().fcvt_from_sint(types::F64, len);
    let bits = builder
        .ins()
        .bitcast(types::I64, MemFlagsData::new(), len_f);
    builder.def_var(result, bits);
    builder.ins().jump(merge, &[]);
    builder.switch_to_block(slow);
    builder.seal_block(slow);
    let res = call_helper(
        builder,
        helpers,
        abi,
        abi.sig_bool,
        Helper::BuilderLength,
        &[slot_imm],
    )?;
    builder.def_var(result, res);
    builder.ins().jump(merge, &[]);
    builder.seal_block(merge);
    builder.switch_to_block(merge);
    Ok(builder.use_var(result))
}

/// The inline `CoreEnterTry`: push the handler's `TryFrame` in place when the
/// try stack has room, else grow it through the helper (the mirror of the
/// per-step `emit_enter_try`).
fn emit_enter_try(
    builder: &mut FunctionBuilder,
    helpers: &JitHelpers,
    abi: &Abi,
    handler: u32,
) -> Result<(), Unsupported> {
    let vm = ctx_vm_ptr(builder, abi.vm);
    let has_vm = builder.ins().icmp_imm_u(IntCC::NotEqual, vm, 0);
    let probe = builder.create_block();
    let push = builder.create_block();
    let slow = builder.create_block();
    let merge = builder.create_block();
    builder.ins().brif(has_vm, probe, &[], slow, &[]);
    builder.switch_to_block(probe);
    builder.seal_block(probe);
    let len = builder.ins().load(
        types::I64,
        MemFlagsData::new(),
        vm,
        Offset32::new(VM_TRY_STACK_LEN_OFFSET as i32),
    );
    let cap = builder.ins().load(
        types::I64,
        MemFlagsData::new(),
        vm,
        Offset32::new(VM_TRY_STACK_CAP_OFFSET as i32),
    );
    let room = builder.ins().icmp(IntCC::UnsignedLessThan, len, cap);
    builder.ins().brif(room, push, &[], slow, &[]);
    builder.switch_to_block(push);
    builder.seal_block(push);
    let ptr = builder.ins().load(
        types::I64,
        MemFlagsData::new(),
        vm,
        Offset32::new(VM_TRY_STACK_PTR_OFFSET as i32),
    );
    let size = builder.ins().iconst(types::I64, TRY_FRAME_SIZE as i64);
    let offset = builder.ins().imul(len, size);
    let frame = builder.ins().iadd(ptr, offset);
    let handler_imm = builder.ins().iconst(types::I64, handler as i64);
    builder.ins().store(
        MemFlagsData::new(),
        handler_imm,
        frame,
        Offset32::new(TRY_FRAME_HANDLER_OFFSET as i32),
    );
    let act = act_ptr(builder, abi.vm);
    let saved_env = load_act(builder, act, ACT_LEXICAL_ENV_OFFSET);
    builder.ins().store(
        MemFlagsData::new(),
        saved_env,
        frame,
        Offset32::new(TRY_FRAME_SAVED_ENV_OFFSET as i32),
    );
    let env_depth = builder.ins().load(
        types::I64,
        MemFlagsData::new(),
        vm,
        Offset32::new(VM_ENV_STACK_LEN_OFFSET as i32),
    );
    builder.ins().store(
        MemFlagsData::new(),
        env_depth,
        frame,
        Offset32::new(TRY_FRAME_ENV_DEPTH_OFFSET as i32),
    );
    let saved_strict = builder.ins().load(
        types::I8,
        MemFlagsData::new(),
        act,
        Offset32::new(ACT_STRICT_OFFSET as i32),
    );
    builder.ins().store(
        MemFlagsData::new(),
        saved_strict,
        frame,
        Offset32::new(TRY_FRAME_SAVED_STRICT_OFFSET as i32),
    );
    let next = builder.ins().iadd_imm_u(len, 1);
    builder.ins().store(
        MemFlagsData::new(),
        next,
        vm,
        Offset32::new(VM_TRY_STACK_LEN_OFFSET as i32),
    );
    builder.ins().jump(merge, &[]);
    builder.switch_to_block(slow);
    builder.seal_block(slow);
    let handler_imm = builder.ins().iconst(types::I64, handler as i64);
    call_helper(
        builder,
        helpers,
        abi,
        abi.sig_bool,
        Helper::EnterTry,
        &[handler_imm],
    )?;
    builder.ins().jump(merge, &[]);
    builder.seal_block(merge);
    builder.switch_to_block(merge);
    Ok(())
}

/// The inline `CoreExitTry` fast path for a handler with no finally: when this
/// try frame is the only one on the stack and matches, pop it, set the
/// continuation ip, invalidate leaf verdicts, and continue; otherwise run the
/// shared control-transfer helper and dispatch on its result.
#[allow(clippy::too_many_arguments)]
fn emit_exit_try_fast(
    builder: &mut FunctionBuilder,
    helpers: &JitHelpers,
    abi: &Abi,
    ip: u32,
    after: u32,
    handler: u32,
    target: u32,
) -> Result<(), Unsupported> {
    let vm = ctx_vm_ptr(builder, abi.vm);
    let has_vm = builder.ins().icmp_imm_u(IntCC::NotEqual, vm, 0);
    let count = builder.create_block();
    let top = builder.create_block();
    let pop = builder.create_block();
    let slow = builder.create_block();
    let merge = builder.create_block();
    builder.ins().brif(has_vm, count, &[], slow, &[]);
    builder.switch_to_block(count);
    builder.seal_block(count);
    let len = builder.ins().load(
        types::I64,
        MemFlagsData::new(),
        vm,
        Offset32::new(VM_TRY_STACK_LEN_OFFSET as i32),
    );
    let single = builder.ins().icmp_imm_u(IntCC::Equal, len, 1);
    builder.ins().brif(single, top, &[], slow, &[]);
    builder.switch_to_block(top);
    builder.seal_block(top);
    let ptr = builder.ins().load(
        types::I64,
        MemFlagsData::new(),
        vm,
        Offset32::new(VM_TRY_STACK_PTR_OFFSET as i32),
    );
    let frame_handler = builder.ins().load(
        types::I64,
        MemFlagsData::new(),
        ptr,
        Offset32::new(TRY_FRAME_HANDLER_OFFSET as i32),
    );
    let handler_imm = builder.ins().iconst(types::I64, handler as i64);
    let ours = builder.ins().icmp(IntCC::Equal, frame_handler, handler_imm);
    builder.ins().brif(ours, pop, &[], slow, &[]);
    builder.switch_to_block(pop);
    builder.seal_block(pop);
    let zero = builder.ins().iconst(types::I64, 0);
    builder.ins().store(
        MemFlagsData::new(),
        zero,
        vm,
        Offset32::new(VM_TRY_STACK_LEN_OFFSET as i32),
    );
    let act = act_ptr(builder, abi.vm);
    let after_imm = builder.ins().iconst(types::I64, after as i64);
    store_act(builder, act, ACT_IP_OFFSET, after_imm);
    bump_leaf_epoch(builder, abi.vm);
    builder.ins().jump(merge, &[]);
    builder.switch_to_block(slow);
    builder.seal_block(slow);
    let ip_imm = builder.ins().iconst(types::I64, ip as i64);
    let after_imm = builder.ins().iconst(types::I64, after as i64);
    let handler_imm = builder.ins().iconst(types::I64, handler as i64);
    let result = call_helper(
        builder,
        helpers,
        abi,
        abi.sig_binary,
        Helper::ExitTry,
        &[ip_imm, after_imm, handler_imm],
    )?;
    emit_core_control_dispatch(builder, abi, result, target as u64)?;
    builder.ins().jump(merge, &[]);
    builder.seal_block(merge);
    builder.switch_to_block(merge);
    Ok(())
}

/// The lifted depth-0 context-slot read: an inline walk of the live capture
/// context (the mirror of the per-step `emit_context_slot_read`), declining to
/// the shared env helper for any record the walk cannot serve.
fn emit_context_read(
    builder: &mut FunctionBuilder,
    helpers: &JitHelpers,
    abi: &Abi,
    index: u32,
) -> Result<ClifValue, Unsupported> {
    emit_env_slot_read(builder, helpers, abi, index, true, Helper::LoadContext)
}

fn emit_env_slot_read(
    builder: &mut FunctionBuilder,
    helpers: &JitHelpers,
    abi: &Abi,
    index: u32,
    body_context: bool,
    helper: Helper,
) -> Result<ClifValue, Unsupported> {
    let value = builder.declare_var(types::I64);
    let vm = ctx_vm_ptr(builder, abi.vm);
    let slow = builder.create_block();
    let merge = builder.create_block();
    if !crate::compiler::ctx_walk_enabled() {
        builder.ins().jump(slow, &[]);
    } else {
        let look = builder.create_block();
        let has_vm = builder.ins().icmp_imm_u(IntCC::NotEqual, vm, 0);
        builder.ins().brif(has_vm, look, &[], slow, &[]);
        builder.seal_block(look);
        builder.switch_to_block(look);
        let act = act_ptr(builder, abi.vm);
        let base = if body_context {
            let body = load_act(builder, act, ACT_BODY_CONTEXT_OFFSET);
            let present = builder.ins().icmp_imm_u(IntCC::NotEqual, body, 0);
            let probe = builder.create_block();
            builder.ins().brif(present, probe, &[], slow, &[]);
            builder.seal_block(probe);
            builder.switch_to_block(probe);
            body
        } else {
            load_act(builder, act, ACT_LEXICAL_ENV_OFFSET)
        };
        // `base` is a `Gc<EnvRecord>` box pointer; the record begins past the
        // box header.
        let record = builder
            .ins()
            .iadd_imm_s(base, runtime::jit::env_record_offset() as i64);
        let tag = builder.ins().load(
            types::I8,
            MemFlagsData::new(),
            record,
            Offset32::new(ENV_TAG_OFFSET as i32),
        );
        let is_decl = builder
            .ins()
            .icmp_imm_u(IntCC::Equal, tag, ENV_DECLARATIVE_TAG as i64);
        let deref = builder.create_block();
        builder.ins().brif(is_decl, deref, &[], slow, &[]);
        builder.seal_block(deref);
        builder.switch_to_block(deref);
        let decl = builder.ins().iadd_imm_s(
            record,
            runtime::jit::env_declarative_payload_offset() as i64,
        );
        let slots = builder.ins().load(
            types::I64,
            MemFlagsData::new(),
            decl,
            Offset32::new(ENV_DECL_SLOTS_OFFSET as i32),
        );
        let len32 = builder.ins().load(
            types::I32,
            MemFlagsData::new(),
            decl,
            Offset32::new(ENV_DECL_RUN_LEN_OFFSET as i32),
        );
        let len = builder.ins().uextend(types::I64, len32);
        let has_slots = builder.ins().icmp_imm_u(IntCC::NotEqual, slots, 0);
        let in_bounds = builder
            .ins()
            .icmp_imm_u(IntCC::UnsignedGreaterThan, len, index as i64);
        let ok = builder.ins().band(has_slots, in_bounds);
        let load = builder.create_block();
        builder.ins().brif(ok, load, &[], slow, &[]);
        builder.seal_block(load);
        builder.switch_to_block(load);
        let slot_value = builder.ins().load(
            types::I64,
            MemFlagsData::new(),
            slots,
            Offset32::new((index as usize * std::mem::size_of::<crux::Value>()) as i32),
        );
        let initialized = builder.ins().icmp_imm_u(
            IntCC::NotEqual,
            slot_value,
            crux::value::UNINITIALIZED_BITS as i64,
        );
        builder.def_var(value, slot_value);
        builder.ins().brif(initialized, merge, &[], slow, &[]);
    }
    builder.seal_block(slow);
    builder.switch_to_block(slow);
    let depth = builder.ins().iconst(types::I64, 0);
    let slot = builder.ins().iconst(types::I64, index as i64);
    let res = call_helper(builder, helpers, abi, abi.sig_unary, helper, &[depth, slot])?;
    builder.def_var(value, res);
    builder.ins().jump(merge, &[]);
    builder.seal_block(merge);
    builder.switch_to_block(merge);
    Ok(builder.use_var(value))
}

/// The fused whole-literal array create (I6-0a), the mirror of the per-step
/// `Step::ArrayFast`: materialize the element values at the working-region base
/// and run `array_fast`, which reads the `n` values below the `sp` passed here
/// (`work + 8n`).
fn emit_new_array(
    builder: &mut FunctionBuilder,
    helpers: &JitHelpers,
    abi: &Abi,
    values: &[ClifValue],
) -> Result<ClifValue, Unsupported> {
    let n = values.len();
    for (k, v) in values.iter().enumerate() {
        builder.ins().store(
            MemFlagsData::new(),
            *v,
            abi.work,
            Offset32::new((k * 8) as i32),
        );
    }
    let count = builder.ins().iconst(types::I64, n as i64);
    let sp = builder.ins().iadd_imm_u(abi.work, (n * 8) as i64);
    call_helper(
        builder,
        helpers,
        abi,
        abi.sig_unary,
        Helper::ArrayFast,
        &[count, sp],
    )
}

/// The fused whole-literal object create (I6-0a), the mirror of the per-step
/// `Step::ObjectFast`: the `names` payload is read back from the running body
/// via `step` (`step_at`), and the `n` property values are materialized at the
/// working-region base below the `sp` passed here (`work + 8n`).
fn emit_new_object(
    builder: &mut FunctionBuilder,
    helpers: &JitHelpers,
    abi: &Abi,
    step: i32,
    values: &[ClifValue],
) -> Result<ClifValue, Unsupported> {
    let n = values.len();
    for (k, v) in values.iter().enumerate() {
        builder.ins().store(
            MemFlagsData::new(),
            *v,
            abi.work,
            Offset32::new((k * 8) as i32),
        );
    }
    let step_imm = builder.ins().iconst(types::I64, step as i64);
    let sp = builder.ins().iadd_imm_u(abi.work, (n * 8) as i64);
    call_helper(
        builder,
        helpers,
        abi,
        abi.sig_unary,
        Helper::ObjectFast,
        &[step_imm, sp],
    )
}

/// The fused template-literal assembly, the mirror of the per-step
/// `Step::TemplateJoin`: the `quasis` payload is read back from the running body
/// via `step`, and the substitution values are materialized at the
/// working-region base below the `sp` passed here (`work + 8n`).
fn emit_template_join(
    builder: &mut FunctionBuilder,
    helpers: &JitHelpers,
    abi: &Abi,
    step: i32,
    values: &[ClifValue],
) -> Result<ClifValue, Unsupported> {
    let n = values.len();
    for (k, v) in values.iter().enumerate() {
        builder.ins().store(
            MemFlagsData::new(),
            *v,
            abi.work,
            Offset32::new((k * 8) as i32),
        );
    }
    let step_imm = builder.ins().iconst(types::I64, step as i64);
    let sp = builder.ins().iadd_imm_u(abi.work, (n * 8) as i64);
    call_helper(
        builder,
        helpers,
        abi,
        abi.sig_unary,
        Helper::TemplateJoin,
        &[step_imm, sp],
    )
}

/// The `%Array.prototype.push%` inline append: a dense Array with room in its
/// materialized prefix appends one element in place and answers the new length.
/// The gates mirror the interpreter's append — extensible, not a registered
/// prototype, a current clean-chain verdict, the length cap, `elem_len ==
/// length`, cursor room, and a barrier-free store (young slots or a non-heap
/// value). A grow, a hole, a spilled buffer, or a stale verdict jumps to
/// `helper` (the narrow `array_push` helper, whose result can then take the
/// sentinel fallback to the general call).
#[allow(clippy::too_many_arguments)]
fn emit_array_push_inline(
    builder: &mut FunctionBuilder,
    helpers: &JitHelpers,
    abi: &Abi,
    object: ClifValue,
    value: ClifValue,
    slow: Block,
    merge: Block,
    out: Variable,
) -> Result<(), Unsupported> {
    let kind = builder.create_block();
    let gated = builder.create_block();
    let verdict = builder.create_block();
    let room = builder.create_block();
    let write = builder.create_block();
    let helper = builder.create_block();

    let object_pattern = (crux::TAG_PREFIX >> 44) | crux::TAG_OBJECT;
    let tag_bits = builder.ins().ushr_imm_u(object, 44);
    let obj_ok = builder
        .ins()
        .icmp_imm_u(IntCC::Equal, tag_bits, object_pattern as i64);
    builder.ins().brif(obj_ok, kind, &[], helper, &[]);
    builder.seal_block(kind);
    builder.switch_to_block(kind);
    let obj_ptr = builder.ins().band_imm_u(object, crux::PAYLOAD_MASK as i64);
    let obj_ptr = builder.ins().ishl_imm_u(obj_ptr, 4);
    let obj_ptr = builder
        .ins()
        .iadd_imm_s(obj_ptr, crux::heap::GCBOX_DATA_OFFSET as i64);
    let slots_base = builder.ins().load(
        types::I64,
        MemFlagsData::new(),
        obj_ptr,
        Offset32::new(std::mem::offset_of!(crux::JsObject, array_dense) as i32),
    );
    let dense = builder.ins().icmp_imm_u(IntCC::NotEqual, slots_base, 0);
    builder.ins().brif(dense, gated, &[], helper, &[]);
    builder.seal_block(gated);
    builder.switch_to_block(gated);
    let extensible = builder.ins().load(
        types::I8,
        MemFlagsData::new(),
        obj_ptr,
        Offset32::new(std::mem::offset_of!(crux::JsObject, extensible) as i32),
    );
    let is_prototype = builder.ins().load(
        types::I8,
        MemFlagsData::new(),
        obj_ptr,
        Offset32::new(std::mem::offset_of!(crux::JsObject, is_prototype) as i32),
    );
    let ext_ok = builder.ins().icmp_imm_u(IntCC::NotEqual, extensible, 0);
    let not_prototype = builder.ins().icmp_imm_u(IntCC::Equal, is_prototype, 0);
    let gate_ok = builder.ins().band(ext_ok, not_prototype);
    builder.ins().brif(gate_ok, verdict, &[], helper, &[]);
    builder.seal_block(verdict);
    builder.switch_to_block(verdict);
    let recorded = builder.ins().load(
        types::I64,
        MemFlagsData::new(),
        obj_ptr,
        Offset32::new(std::mem::offset_of!(crux::JsObject, store_chain_clean) as i32),
    );
    let epoch_addr = builder.ins().iconst(
        types::I64,
        std::ptr::addr_of!(crux::object::PROTOTYPE_EPOCH) as i64,
    );
    let epoch = builder
        .ins()
        .load(types::I64, MemFlagsData::new(), epoch_addr, 0);
    let has_verdict = builder.ins().icmp_imm_u(IntCC::NotEqual, recorded, 0);
    let epoch_ok = builder.ins().icmp(IntCC::Equal, recorded, epoch);
    let verdict_ok = builder.ins().band(has_verdict, epoch_ok);
    builder.ins().brif(verdict_ok, room, &[], helper, &[]);
    builder.seal_block(room);
    builder.switch_to_block(room);
    let slots_ptr = builder
        .ins()
        .iadd_imm_s(slots_base, crux::heap::GCBOX_DATA_OFFSET as i64);
    let length = builder.ins().load(
        types::F64,
        MemFlagsData::new(),
        slots_ptr,
        Offset32::new(std::mem::offset_of!(crux::object::ArraySlots, length) as i32),
    );
    let max = builder.ins().f64const(9007199254740991.0);
    let len_ok = builder.ins().fcmp(FloatCC::LessThan, length, max);
    let elem_len = builder.ins().load(
        types::I64,
        MemFlagsData::new(),
        slots_ptr,
        Offset32::new(std::mem::offset_of!(crux::object::ArraySlots, elem_len) as i32),
    );
    let elem_cap = builder.ins().load(
        types::I64,
        MemFlagsData::new(),
        slots_ptr,
        Offset32::new(std::mem::offset_of!(crux::object::ArraySlots, elem_cap) as i32),
    );
    let len_u = crate::index_gate::index_from_number(builder, length);
    let at_end = builder.ins().icmp(IntCC::Equal, elem_len, len_u);
    let has_room = builder
        .ins()
        .icmp(IntCC::UnsignedLessThan, elem_len, elem_cap);
    let slots_young = box_ptr_is_young(builder, slots_base);
    let value_tag = builder.ins().band_imm_u(value, crux::TAG_MASK as i64);
    let value_not_heap =
        builder
            .ins()
            .icmp_imm_u(IntCC::NotEqual, value_tag, crux::TAG_PREFIX as i64);
    let barrier_ok = builder.ins().bor(slots_young, value_not_heap);
    let ok = builder.ins().band(len_ok, at_end);
    let ok = builder.ins().band(ok, has_room);
    let ok = builder.ins().band(ok, barrier_ok);
    builder.ins().brif(ok, write, &[], helper, &[]);
    builder.seal_block(write);
    builder.switch_to_block(write);
    let elem_ptr = builder.ins().load(
        types::I64,
        MemFlagsData::new(),
        slots_ptr,
        Offset32::new(std::mem::offset_of!(crux::object::ArraySlots, elem_ptr) as i32),
    );
    let offset = builder.ins().ishl_imm_u(elem_len, 3);
    let dest = builder.ins().iadd(elem_ptr, offset);
    builder
        .ins()
        .store(MemFlagsData::new(), value, dest, Offset32::new(0));
    let new_len = builder.ins().iadd_imm_u(elem_len, 1);
    builder.ins().store(
        MemFlagsData::new(),
        new_len,
        slots_ptr,
        Offset32::new(std::mem::offset_of!(crux::object::ArraySlots, elem_len) as i32),
    );
    let one = builder.ins().f64const(1.0);
    let new_length = builder.ins().fadd(length, one);
    builder.ins().store(
        MemFlagsData::new(),
        new_length,
        slots_ptr,
        Offset32::new(std::mem::offset_of!(crux::object::ArraySlots, length) as i32),
    );
    let generation = builder.ins().load(
        types::I32,
        MemFlagsData::new(),
        obj_ptr,
        Offset32::new(std::mem::offset_of!(crux::JsObject, generation) as i32),
    );
    let new_generation = builder.ins().iadd_imm_u(generation, 1);
    builder.ins().store(
        MemFlagsData::new(),
        new_generation,
        obj_ptr,
        Offset32::new(std::mem::offset_of!(crux::JsObject, generation) as i32),
    );
    let bits = builder
        .ins()
        .bitcast(types::I64, MemFlagsData::new(), new_length);
    builder.def_var(out, bits);
    builder.ins().jump(merge, &[]);
    builder.seal_block(helper);
    builder.switch_to_block(helper);
    let pushed = call_helper(
        builder,
        helpers,
        abi,
        abi.sig_unary,
        Helper::ArrayPush,
        &[object, value],
    )?;
    emit_intrinsic_sentinel(
        builder,
        pushed,
        JsValue::hole().bits() as i64,
        slow,
        merge,
        out,
    );
    Ok(())
}

/// The `%Array.prototype.pop%` inline (the optimizing mirror of
/// `compiler.rs::emit_array_pop_inline`). A dense Array whose tail element is
/// materialized and not a hole pops it in place: the cursor shrinks, the length
/// cell and the generation follow, and the popped element is the answer.
/// Everything else jumps to the `array_pop` helper, whose hole sentinel then
/// takes the general call — an empty array, a hole (spec-absent, so the
/// prototype chain would be consulted), a spilled buffer, a tail that is holes
/// rather than elements, and a prototype receiver (whose `bump_generation`
/// advances `PROTOTYPE_EPOCH`, which the compiled `generation` write does not).
///
/// The popping store needs no write barrier (it only removes an element) and no
/// [[Extensible]] check (`length` is an existing own data property). The vacated
/// slot is not holed: the buffer's geometry is the cursor, so `[elem_len, cap)`
/// is neither traced nor readable.
fn emit_array_pop_inline(
    builder: &mut FunctionBuilder,
    helpers: &JitHelpers,
    abi: &Abi,
    object: ClifValue,
    slow: Block,
    merge: Block,
    out: Variable,
) -> Result<(), Unsupported> {
    let kind = builder.create_block();
    let dense_blk = builder.create_block();
    let probe = builder.create_block();
    let write = builder.create_block();
    let loaded = builder.create_block();
    let miss = builder.create_block();
    let helper = builder.create_block();

    let object_pattern = (crux::TAG_PREFIX >> 44) | crux::TAG_OBJECT;
    let tag_bits = builder.ins().ushr_imm_u(object, 44);
    let obj_ok = builder
        .ins()
        .icmp_imm_u(IntCC::Equal, tag_bits, object_pattern as i64);
    builder.ins().brif(obj_ok, kind, &[], helper, &[]);
    builder.seal_block(kind);
    builder.switch_to_block(kind);
    let obj_ptr = builder.ins().band_imm_u(object, crux::PAYLOAD_MASK as i64);
    let obj_ptr = builder.ins().ishl_imm_u(obj_ptr, 4);
    let obj_ptr = builder
        .ins()
        .iadd_imm_s(obj_ptr, crux::heap::GCBOX_DATA_OFFSET as i64);
    let slots_base = builder.ins().load(
        types::I64,
        MemFlagsData::new(),
        obj_ptr,
        Offset32::new(std::mem::offset_of!(crux::JsObject, array_dense) as i32),
    );
    let dense = builder.ins().icmp_imm_u(IntCC::NotEqual, slots_base, 0);
    builder.ins().brif(dense, dense_blk, &[], helper, &[]);
    builder.seal_block(dense_blk);
    builder.switch_to_block(dense_blk);
    let is_prototype = builder.ins().load(
        types::I8,
        MemFlagsData::new(),
        obj_ptr,
        Offset32::new(std::mem::offset_of!(crux::JsObject, is_prototype) as i32),
    );
    let not_prototype = builder.ins().icmp_imm_u(IntCC::Equal, is_prototype, 0);
    builder.ins().brif(not_prototype, probe, &[], helper, &[]);
    builder.seal_block(probe);
    builder.switch_to_block(probe);
    let slots_ptr = builder
        .ins()
        .iadd_imm_s(slots_base, crux::heap::GCBOX_DATA_OFFSET as i64);
    let length = builder.ins().load(
        types::F64,
        MemFlagsData::new(),
        slots_ptr,
        Offset32::new(std::mem::offset_of!(crux::object::ArraySlots, length) as i32),
    );
    let elem_len = builder.ins().load(
        types::I64,
        MemFlagsData::new(),
        slots_ptr,
        Offset32::new(std::mem::offset_of!(crux::object::ArraySlots, elem_len) as i32),
    );
    // The tail element must be the last materialized one: `length == elem_len`
    // rules out a tail of holes (whose last index is spec-absent) and
    // `elem_len != 0` rules out the empty array.
    let len_u = crate::index_gate::index_from_number(builder, length);
    let at_end = builder.ins().icmp(IntCC::Equal, elem_len, len_u);
    let non_empty = builder.ins().icmp_imm_u(IntCC::NotEqual, elem_len, 0);
    let tail_ok = builder.ins().band(at_end, non_empty);
    builder.ins().brif(tail_ok, write, &[], helper, &[]);
    builder.seal_block(write);
    builder.switch_to_block(write);
    let idx = builder.ins().iadd_imm_s(elem_len, -1);
    let elem_ptr = builder.ins().load(
        types::I64,
        MemFlagsData::new(),
        slots_ptr,
        Offset32::new(std::mem::offset_of!(crux::object::ArraySlots, elem_ptr) as i32),
    );
    let offset = builder.ins().ishl_imm_u(idx, 3);
    let addr = builder.ins().iadd(elem_ptr, offset);
    let popped = builder
        .ins()
        .load(types::I64, MemFlagsData::new(), addr, Offset32::new(0));
    // A hole is spec-absent: its read consults the prototype chain.
    let hole = builder
        .ins()
        .icmp_imm_u(IntCC::Equal, popped, crux::value::HOLE_BITS as i64);
    builder.ins().brif(hole, miss, &[], loaded, &[]);
    builder.seal_block(loaded);
    builder.switch_to_block(loaded);
    builder.ins().store(
        MemFlagsData::new(),
        idx,
        slots_ptr,
        Offset32::new(std::mem::offset_of!(crux::object::ArraySlots, elem_len) as i32),
    );
    let new_length = crate::index_gate::number_from_index(builder, idx);
    builder.ins().store(
        MemFlagsData::new(),
        new_length,
        slots_ptr,
        Offset32::new(std::mem::offset_of!(crux::object::ArraySlots, length) as i32),
    );
    let generation = builder.ins().load(
        types::I32,
        MemFlagsData::new(),
        obj_ptr,
        Offset32::new(std::mem::offset_of!(crux::JsObject, generation) as i32),
    );
    let new_generation = builder.ins().iadd_imm_u(generation, 1);
    builder.ins().store(
        MemFlagsData::new(),
        new_generation,
        obj_ptr,
        Offset32::new(std::mem::offset_of!(crux::JsObject, generation) as i32),
    );
    builder.def_var(out, popped);
    builder.ins().jump(merge, &[]);
    builder.seal_block(miss);
    builder.switch_to_block(miss);
    builder.ins().jump(helper, &[]);
    builder.seal_block(helper);
    builder.switch_to_block(helper);
    let popped = call_helper(
        builder,
        helpers,
        abi,
        abi.sig_bool,
        Helper::ArrayPop,
        &[object],
    )?;
    emit_intrinsic_sentinel(
        builder,
        popped,
        JsValue::hole().bits() as i64,
        slow,
        merge,
        out,
    );
    Ok(())
}

/// `bits & TAG_MASK == TAG_PREFIX` and `(bits >> 44) & 0xF == TAG_STRING` — the
/// string check, mirroring the per-step `is_string` (the heap-prefix test runs
/// first: a double can carry the tag bits by coincidence).
fn is_string(builder: &mut FunctionBuilder, bits: ClifValue) -> ClifValue {
    let is_heap = builder.ins().band_imm_u(bits, crux::TAG_MASK as i64);
    let is_heap = builder
        .ins()
        .icmp_imm_u(IntCC::Equal, is_heap, crux::TAG_PREFIX as i64);
    let tag = builder.ins().ushr_imm_u(bits, 44);
    let tag = builder.ins().band_imm_u(tag, 0xF);
    let is_str = builder
        .ins()
        .icmp_imm_u(IntCC::Equal, tag, crux::TAG_STRING as i64);
    builder.ins().band(is_heap, is_str)
}

/// `is_heap && ((bits >> 44) & 0xF ∈ {TAG_OBJECT, TAG_FUNCTION})` — whether
/// `bits` is an Object or a Function, the two key kinds whose `ToPropertyKey`
/// may run user code (mirrors the per-step `is_object_or_function`).
fn is_object_or_function(builder: &mut FunctionBuilder, bits: ClifValue) -> ClifValue {
    let is_heap = builder.ins().band_imm_u(bits, crux::TAG_MASK as i64);
    let is_heap = builder
        .ins()
        .icmp_imm_u(IntCC::Equal, is_heap, crux::TAG_PREFIX as i64);
    let tag = builder.ins().ushr_imm_u(bits, 44);
    let tag = builder.ins().band_imm_u(tag, 0xF);
    let is_obj = builder
        .ins()
        .icmp_imm_u(IntCC::Equal, tag, crux::TAG_OBJECT as i64);
    let is_fn = builder
        .ins()
        .icmp_imm_u(IntCC::Equal, tag, crux::TAG_FUNCTION as i64);
    let either = builder.ins().bor(is_obj, is_fn);
    builder.ins().band(is_heap, either)
}

/// The `Step::CallIntrinsic` fast path, mirroring the per-step `emit_step` arm:
/// a `%`-identity gate on the callee (plus the shape checks each kind needs), an
/// inline `Math` op or a narrow helper with a sentinel fall-back, and the
/// general call as the fallback. `this` and `callee` are the resolved receiver
/// and callee; `args` is `a1..aN`.
fn emit_intrinsic(
    builder: &mut FunctionBuilder,
    helpers: &JitHelpers,
    abi: &Abi,
    kind: Intrinsic,
    this: ClifValue,
    callee: ClifValue,
    args: &[ClifValue],
) -> Result<ClifValue, Unsupported> {
    let value = builder.declare_var(types::I64);
    let fast = builder.create_block();
    let slow = builder.create_block();
    let merge = builder.create_block();

    let undefined = builder
        .ins()
        .iconst(types::I64, JsValue::Undefined.bits() as i64);
    let arg1 = args.first().copied().unwrap_or(undefined);

    // The gate: the callee is the realm's `%`-named intrinsic for `kind`
    // (`ctx.intrinsic_bits[kind]`, 0 when the body has none), plus the shape
    // checks each kind needs. The collection/array kinds validate their receiver
    // and index/`from` in the helper, so only the callee identity is guarded;
    // `Math` and `charCodeAt` need a Number argument, and `charCodeAt` a String
    // receiver.
    let bits_ptr = builder.ins().load(
        types::I64,
        MemFlagsData::new(),
        abi.vm,
        Offset32::new(std::mem::offset_of!(JitCallContext, intrinsic_bits) as i32),
    );
    let expected = builder.ins().load(
        types::I64,
        MemFlagsData::new(),
        bits_ptr,
        Offset32::new((kind as usize * std::mem::size_of::<u64>()) as i32),
    );
    let non_zero = builder.ins().icmp_imm_u(IntCC::NotEqual, expected, 0);
    let callee_ok = builder.ins().icmp(IntCC::Equal, callee, expected);
    let mut gate = builder.ins().band(non_zero, callee_ok);
    let mut map_has_ok: Option<ClifValue> = None;
    let mut string_index_of_ok: Option<ClifValue> = None;
    match kind {
        Intrinsic::StringCharCodeAt => {
            let arg_ok = is_number(builder, arg1);
            gate = builder.ins().band(gate, arg_ok);
            let this_ok = is_string(builder, this);
            gate = builder.ins().band(gate, this_ok);
        }
        // `has` is shared between `Set` and `Map`: accept either identity here
        // and branch to the matching helper below. A callee-driven check is
        // required (a `Set.has` callee on a Map receiver must still throw), so
        // the two helpers each decline a receiver of the other kind.
        Intrinsic::SetHas => {
            let map_bits = builder.ins().load(
                types::I64,
                MemFlagsData::new(),
                bits_ptr,
                Offset32::new((Intrinsic::MapHas as usize * std::mem::size_of::<u64>()) as i32),
            );
            let map_ok = builder.ins().icmp(IntCC::Equal, callee, map_bits);
            map_has_ok = Some(map_ok);
            let any = builder.ins().bor(callee_ok, map_ok);
            gate = builder.ins().band(non_zero, any);
        }
        // `indexOf` is shared between Array and String: accept either identity
        // and branch to the matching helper below.
        Intrinsic::ArrayIndexOf => {
            let str_bits = builder.ins().load(
                types::I64,
                MemFlagsData::new(),
                bits_ptr,
                Offset32::new(
                    (Intrinsic::StringIndexOf as usize * std::mem::size_of::<u64>()) as i32,
                ),
            );
            let str_ok = builder.ins().icmp(IntCC::Equal, callee, str_bits);
            string_index_of_ok = Some(str_ok);
            let any = builder.ins().bor(callee_ok, str_ok);
            gate = builder.ins().band(non_zero, any);
        }
        // `split`'s `this` and separator are both String primitives.
        Intrinsic::StringSplit => {
            let sep_ok = is_string(builder, arg1);
            gate = builder.ins().band(gate, sep_ok);
            let this_ok = is_string(builder, this);
            gate = builder.ins().band(gate, this_ok);
        }
        Intrinsic::MathAbs
        | Intrinsic::MathCeil
        | Intrinsic::MathFloor
        | Intrinsic::MathTrunc
        | Intrinsic::MathSqrt => {
            let arg_ok = is_number(builder, arg1);
            gate = builder.ins().band(gate, arg_ok);
        }
        Intrinsic::MapGet
        | Intrinsic::MapHas
        | Intrinsic::StringIndexOf
        | Intrinsic::StringSlice
        | Intrinsic::SetAdd
        | Intrinsic::MapSet
        | Intrinsic::ArrayAt
        | Intrinsic::ArrayIncludes
        | Intrinsic::ArrayPush
        | Intrinsic::ArrayPop
        | Intrinsic::ArrayReverse
        | Intrinsic::ArrayForEach => {}
    }
    builder.ins().brif(gate, fast, &[], slow, &[]);
    builder.seal_block(fast);

    // The fast path: an inline `Math` op (no helper) or a narrow helper whose
    // sentinel result routes to the general call.
    builder.switch_to_block(fast);
    match kind {
        Intrinsic::MathAbs
        | Intrinsic::MathCeil
        | Intrinsic::MathFloor
        | Intrinsic::MathTrunc
        | Intrinsic::MathSqrt => {
            let num = value_as_f64(builder, arg1);
            let result = match kind {
                Intrinsic::MathAbs => builder.ins().fabs(num),
                Intrinsic::MathCeil => builder.ins().ceil(num),
                Intrinsic::MathFloor => builder.ins().floor(num),
                Intrinsic::MathTrunc => builder.ins().trunc(num),
                _ => builder.ins().sqrt(num),
            };
            let bits = builder
                .ins()
                .bitcast(types::I64, MemFlagsData::new(), result);
            let bits = canon_double(builder, bits);
            builder.def_var(value, bits);
            builder.ins().jump(merge, &[]);
        }
        Intrinsic::StringCharCodeAt => {
            let result = call_helper(
                builder,
                helpers,
                abi,
                abi.sig_unary,
                Helper::CharCodeAt,
                &[this, arg1],
            )?;
            builder.def_var(value, result);
            builder.ins().jump(merge, &[]);
        }
        Intrinsic::ArrayAt => {
            // A Number index and a dense Array receiver take the inline read;
            // every other shape (a non-Number index, a spilled or non-Array
            // receiver) goes straight to the general call.
            let obj_blk = builder.create_block();
            let kind_blk = builder.create_block();
            let dense_blk = builder.create_block();
            let index_ok = is_number(builder, arg1);
            builder.ins().brif(index_ok, obj_blk, &[], slow, &[]);
            builder.seal_block(obj_blk);
            builder.switch_to_block(obj_blk);
            let object_pattern = (crux::TAG_PREFIX >> 44) | crux::TAG_OBJECT;
            let tag_bits = builder.ins().ushr_imm_u(this, 44);
            let obj_ok = builder
                .ins()
                .icmp_imm_u(IntCC::Equal, tag_bits, object_pattern as i64);
            builder.ins().brif(obj_ok, kind_blk, &[], slow, &[]);
            builder.seal_block(kind_blk);
            builder.switch_to_block(kind_blk);
            let obj_ptr = builder.ins().band_imm_u(this, crux::PAYLOAD_MASK as i64);
            let obj_ptr = builder.ins().ishl_imm_u(obj_ptr, 4);
            let obj_ptr = builder
                .ins()
                .iadd_imm_s(obj_ptr, crux::heap::GCBOX_DATA_OFFSET as i64);
            let dense_base = builder.ins().load(
                types::I64,
                MemFlagsData::new(),
                obj_ptr,
                Offset32::new(std::mem::offset_of!(crux::JsObject, array_dense) as i32),
            );
            let is_dense = builder.ins().icmp_imm_u(IntCC::NotEqual, dense_base, 0);
            builder.ins().brif(is_dense, dense_blk, &[], slow, &[]);
            builder.seal_block(dense_blk);
            emit_array_at_inline(builder, dense_base, arg1, dense_blk, slow, merge, value);
        }
        Intrinsic::ArrayPush => {
            emit_array_push_inline(builder, helpers, abi, this, arg1, slow, merge, value)?;
        }
        Intrinsic::ArrayPop => {
            emit_array_pop_inline(builder, helpers, abi, this, slow, merge, value)?;
        }
        Intrinsic::ArrayForEach => {
            // The fused loop runs in the interpreter's `do_call_intrinsic`; a
            // lifted body keeps the general call, and jumping to the shared
            // `slow` edge spells exactly that (it materializes the arguments at
            // the working-region base and goes through the leaf-call lane with
            // `call_slow` behind it). The body therefore still lifts, which is
            // what keeps this from costing the caller its tier.
            builder.ins().jump(slow, &[]);
        }
        Intrinsic::SetHas => {
            // `has` is shared between Set and Map: branch on which identity
            // matched (`map_has_ok` from the gate) and call the matching
            // helper. Each helper declines a receiver of the other kind, so the
            // aliasing case (a `Set.has` callee on a Map) still falls back and
            // throws.
            let map_ok = map_has_ok.expect("the SetHas gate set the Map.has identity");
            let set_blk = builder.create_block();
            let map_blk = builder.create_block();
            builder.ins().brif(map_ok, map_blk, &[], set_blk, &[]);
            builder.seal_block(map_blk);
            builder.seal_block(set_blk);
            builder.switch_to_block(set_blk);
            let set_result = call_helper(
                builder,
                helpers,
                abi,
                abi.sig_unary,
                Helper::SetHas,
                &[this, arg1],
            )?;
            emit_intrinsic_sentinel(
                builder,
                set_result,
                JsValue::hole().bits() as i64,
                slow,
                merge,
                value,
            );
            builder.switch_to_block(map_blk);
            let map_result = call_helper(
                builder,
                helpers,
                abi,
                abi.sig_unary,
                Helper::MapHas,
                &[this, arg1],
            )?;
            emit_intrinsic_sentinel(
                builder,
                map_result,
                JsValue::hole().bits() as i64,
                slow,
                merge,
                value,
            );
        }
        Intrinsic::ArrayIndexOf => {
            // `indexOf` is shared between Array and String: branch on which
            // identity the gate matched and call the matching helper. Both
            // return `undefined` (never a valid index) to fall back.
            let from = args.get(1).copied().unwrap_or(undefined);
            let str_ok =
                string_index_of_ok.expect("the ArrayIndexOf gate set the String.indexOf identity");
            let str_blk = builder.create_block();
            let arr_blk = builder.create_block();
            builder.ins().brif(str_ok, str_blk, &[], arr_blk, &[]);
            builder.seal_block(str_blk);
            builder.seal_block(arr_blk);
            builder.switch_to_block(str_blk);
            let str_result = call_helper(
                builder,
                helpers,
                abi,
                abi.sig_binary,
                Helper::StringIndexOf,
                &[this, arg1, from],
            )?;
            emit_intrinsic_sentinel(
                builder,
                str_result,
                JsValue::Undefined.bits() as i64,
                slow,
                merge,
                value,
            );
            builder.switch_to_block(arr_blk);
            let arr_result = call_helper(
                builder,
                helpers,
                abi,
                abi.sig_binary,
                Helper::ArrayIndexOf,
                &[this, arg1, from],
            )?;
            emit_intrinsic_sentinel(
                builder,
                arr_result,
                JsValue::Undefined.bits() as i64,
                slow,
                merge,
                value,
            );
        }
        Intrinsic::StringSlice => {
            // `slice_fast` returns `undefined` (never a slice result) for a
            // non-String receiver or a non-Number bound, so an Array `.slice`
            // routes to the general call.
            let end = args.get(1).copied().unwrap_or(undefined);
            let result = call_helper(
                builder,
                helpers,
                abi,
                abi.sig_binary,
                Helper::StringSlice,
                &[this, arg1, end],
            )?;
            emit_intrinsic_sentinel(
                builder,
                result,
                JsValue::Undefined.bits() as i64,
                slow,
                merge,
                value,
            );
        }
        _ => {
            let result = match kind {
                Intrinsic::MapGet => call_helper(
                    builder,
                    helpers,
                    abi,
                    abi.sig_unary,
                    Helper::MapGet,
                    &[this, arg1],
                )?,
                Intrinsic::SetAdd => call_helper(
                    builder,
                    helpers,
                    abi,
                    abi.sig_unary,
                    Helper::SetAdd,
                    &[this, arg1],
                )?,
                Intrinsic::MapSet => {
                    let v = args.get(1).copied().unwrap_or(undefined);
                    call_helper(
                        builder,
                        helpers,
                        abi,
                        abi.sig_binary,
                        Helper::MapSet,
                        &[this, arg1, v],
                    )?
                }
                Intrinsic::ArrayIncludes => {
                    let from = args.get(1).copied().unwrap_or(undefined);
                    call_helper(
                        builder,
                        helpers,
                        abi,
                        abi.sig_binary,
                        Helper::ArrayIncludes,
                        &[this, arg1, from],
                    )?
                }
                Intrinsic::ArrayReverse => call_helper(
                    builder,
                    helpers,
                    abi,
                    abi.sig_bool,
                    Helper::ArrayReverse,
                    &[this],
                )?,
                Intrinsic::StringSplit => call_helper(
                    builder,
                    helpers,
                    abi,
                    abi.sig_unary,
                    Helper::StringSplit,
                    &[this, arg1],
                )?,
                // Every remaining kind is handled by an outer arm above; an
                // unhandled one here is a lowering bug, not a fallback case.
                _ => return Err(Unsupported::Step("opt:intrinsic")),
            };
            // `ArrayIndexOf`'s sentinel is `undefined` (never a valid index);
            // the remaining kinds use the hole.
            let sentinel = if kind == Intrinsic::ArrayIndexOf {
                JsValue::Undefined.bits() as i64
            } else {
                JsValue::hole().bits() as i64
            };
            emit_intrinsic_sentinel(builder, result, sentinel, slow, merge, value);
        }
    }

    // The fallback: the general call (a shadowed method, or a receiver/argument
    // shape the helper declines). The args sit at the working-region base.
    //
    // The slow path goes through the SAME leaf-call lane as `Op::Call`, not
    // straight to `call_slow`: a method whose NAME matched an intrinsic but
    // whose identity did not (e.g. `p.get(k)` against `%Map.prototype.get%`)
    // is an ordinary call, and the leaf lane inlines its certified body. The
    // direct `call_slow` here made such calls ~3x slower than the per-step
    // tier, which withdraws to `fast_call_core` (the leaf lane) instead.
    builder.seal_block(slow);
    builder.switch_to_block(slow);
    for (k, a) in args.iter().enumerate() {
        builder.ins().store(
            MemFlagsData::new(),
            *a,
            abi.work,
            Offset32::new((k * 8) as i32),
        );
    }
    let argc_imm = builder.ins().iconst(types::I64, args.len() as i64);
    let res = emit_leaf_call(
        builder,
        helpers,
        abi,
        callee,
        this,
        abi.work,
        argc_imm,
        u64::MAX,
    )?;
    builder.def_var(value, res);
    builder.ins().jump(merge, &[]);

    builder.seal_block(merge);
    builder.switch_to_block(merge);
    Ok(builder.use_var(value))
}

/// The sentinel tail of an intrinsic helper: when the result equals `sentinel`
/// (the helper declined the receiver), jump to `slow` (the general call);
/// otherwise store the result and jump to `merge`.
fn emit_intrinsic_sentinel(
    builder: &mut FunctionBuilder,
    result: ClifValue,
    sentinel: i64,
    slow: Block,
    merge: Block,
    value: Variable,
) {
    let sentinel = builder.ins().iconst(types::I64, sentinel);
    let fallback = builder.ins().icmp(IntCC::Equal, result, sentinel);
    let hit = builder.create_block();
    builder.ins().brif(fallback, slow, &[], hit, &[]);
    builder.seal_block(hit);
    builder.switch_to_block(hit);
    builder.def_var(value, result);
    builder.ins().jump(merge, &[]);
}

/// Emit a helper call with the pending-error ABI: with no try machinery a
/// helper that hit an interpreter error bails the body with `undefined` (the
/// runtime surfaces the stored error). Mirrors `call_slow`'s non-try path.
/// Whether the GC box at `box_ptr` is young (A2): the `flags` word at the
/// box's offset 0 has the young bit set. An inline store into a young container
/// cannot create an old->young edge, so it needs no write barrier.
fn box_ptr_is_young(builder: &mut FunctionBuilder, box_ptr: ClifValue) -> ClifValue {
    let flags = builder
        .ins()
        .load(types::I32, MemFlagsData::new(), box_ptr, Offset32::new(0));
    let young = builder
        .ins()
        .band_imm_u(flags, crux::heap::GC_FLAG_YOUNG as i64);
    builder.ins().icmp_imm_u(IntCC::NotEqual, young, 0)
}

/// The dense arm of [`emit_element_store`] (the write mirror of the dense
/// read arm): a canonical in-bounds index, a non-hole element, and a
/// barrier-safe value write the element in place with the interpreter's
/// generation bump. `dense_base` is the receiver's live dense cursor, read by
/// the caller's dispatch; any decline jumps to `slow`, the write to `merge`.
#[allow(clippy::too_many_arguments)]
fn emit_dense_element_store_inline(
    builder: &mut FunctionBuilder,
    dense_base: ClifValue,
    obj_ptr: ClifValue,
    key: ClifValue,
    key_int: bool,
    value: ClifValue,
    entry: Block,
    slow: Block,
    merge: Block,
) -> Result<(), Unsupported> {
    let key_ok_check = builder.create_block();
    let bounds = builder.create_block();
    let hole_check = builder.create_block();
    let value_check = builder.create_block();
    let fast_write = builder.create_block();
    builder.switch_to_block(entry);
    let idx = if key_int {
        let idx = builder.ins().sextend(types::I64, key);
        builder.ins().jump(bounds, &[]);
        idx
    } else {
        let num = value_as_f64(builder, key);
        let (idx, key_ok) = crate::index_gate::canonical_index(builder, num);
        builder.ins().brif(key_ok, bounds, &[], slow, &[]);
        idx
    };
    builder.seal_block(key_ok_check);
    builder.switch_to_block(bounds);
    let slots_ptr = builder
        .ins()
        .iadd_imm_s(dense_base, crux::heap::GCBOX_DATA_OFFSET as i64);
    let elem_len = builder.ins().load(
        types::I64,
        MemFlagsData::new(),
        slots_ptr,
        Offset32::new(std::mem::offset_of!(crux::object::ArraySlots, elem_len) as i32),
    );
    let in_bounds = builder.ins().icmp(IntCC::UnsignedLessThan, idx, elem_len);
    builder.ins().brif(in_bounds, hole_check, &[], slow, &[]);
    builder.seal_block(bounds);
    builder.switch_to_block(hole_check);
    let elem_ptr = builder.ins().load(
        types::I64,
        MemFlagsData::new(),
        slots_ptr,
        Offset32::new(std::mem::offset_of!(crux::object::ArraySlots, elem_ptr) as i32),
    );
    let offset = builder.ins().ishl_imm_u(idx, 3);
    let addr = builder.ins().iadd(elem_ptr, offset);
    let bits = builder
        .ins()
        .load(types::I64, MemFlagsData::new(), addr, Offset32::new(0));
    let is_hole = builder
        .ins()
        .icmp_imm_u(IntCC::Equal, bits, crux::value::HOLE_BITS as i64);
    builder.ins().brif(is_hole, slow, &[], value_check, &[]);
    builder.seal_block(hole_check);
    builder.switch_to_block(value_check);
    let is_prototype = builder.ins().load(
        types::I8,
        MemFlagsData::new(),
        obj_ptr,
        Offset32::new(std::mem::offset_of!(crux::JsObject, is_prototype) as i32),
    );
    let not_prototype = builder.ins().icmp_imm_u(IntCC::Equal, is_prototype, 0);
    let value_tag = builder.ins().band_imm_u(value, crux::TAG_MASK as i64);
    let value_not_heap =
        builder
            .ins()
            .icmp_imm_u(IntCC::NotEqual, value_tag, crux::TAG_PREFIX as i64);
    let slots_young = box_ptr_is_young(builder, dense_base);
    let barrier_ok = builder.ins().bor(slots_young, value_not_heap);
    let store_ok = builder.ins().band(not_prototype, barrier_ok);
    builder.ins().brif(store_ok, fast_write, &[], slow, &[]);
    builder.seal_block(value_check);
    builder.switch_to_block(fast_write);
    builder.ins().store(MemFlagsData::new(), value, addr, 0);
    let generation_off = Offset32::new(std::mem::offset_of!(crux::JsObject, generation) as i32);
    let generation = builder
        .ins()
        .load(types::I32, MemFlagsData::new(), obj_ptr, generation_off);
    let new_generation = builder.ins().iadd_imm_u(generation, 1);
    builder
        .ins()
        .store(MemFlagsData::new(), new_generation, obj_ptr, generation_off);
    builder.ins().jump(merge, &[]);
    builder.seal_block(fast_write);
    Ok(())
}

/// The computed element store: the inline dense-Array write, the inline
/// numeric-TypedArray write, and the full `set_member_computed` helper for
/// every other receiver, key, or value.
fn emit_element_store(
    builder: &mut FunctionBuilder,
    helpers: &JitHelpers,
    abi: &Abi,
    object: ClifValue,
    key: ClifValue,
    key_int: bool,
    value: ClifValue,
) -> Result<(), Unsupported> {
    let slow = builder.create_block();
    let merge = builder.create_block();
    let kind = builder.create_block();
    let dense = builder.create_block();
    let typed = builder.create_block();
    // Both element arms decline to `slow`, and `slow` needs the key as a `Value`
    // word, so a decline funnels through `keyv`, which materializes it on that
    // cold path only (an int key built in the entry block would cost every
    // iteration).
    let keyv = builder.create_block();
    builder.append_block_param(slow, types::I64);
    // Object tag: the top 20 bits equal the packed prefix+Object pattern.
    let object_pattern = (crux::TAG_PREFIX >> 44) | crux::TAG_OBJECT;
    let tag_bits = builder.ins().ushr_imm_u(object, 44);
    let obj_ok = builder
        .ins()
        .icmp_imm_u(IntCC::Equal, tag_bits, object_pattern as i64);
    builder.ins().brif(obj_ok, kind, &[], keyv, &[]);
    builder.seal_block(kind);
    // A non-null `array_dense` is the dense switch; otherwise the object may
    // be a numeric TypedArray.
    builder.switch_to_block(kind);
    let obj_ptr = builder.ins().band_imm_u(object, crux::PAYLOAD_MASK as i64);
    let obj_ptr = builder.ins().ishl_imm_u(obj_ptr, 4);
    let obj_ptr = builder
        .ins()
        .iadd_imm_s(obj_ptr, crux::heap::GCBOX_DATA_OFFSET as i64);
    let dense_base = builder.ins().load(
        types::I64,
        MemFlagsData::new(),
        obj_ptr,
        Offset32::new(std::mem::offset_of!(crux::JsObject, array_dense) as i32),
    );
    let is_dense = builder.ins().icmp_imm_u(IntCC::NotEqual, dense_base, 0);
    builder.ins().brif(is_dense, dense, &[], typed, &[]);
    builder.seal_block(dense);
    builder.seal_block(typed);
    emit_dense_element_store_inline(
        builder, dense_base, obj_ptr, key, key_int, value, dense, keyv, merge,
    )?;
    emit_typed_element_store(builder, obj_ptr, key, key_int, value, typed, keyv, merge);
    builder.seal_block(keyv);
    builder.switch_to_block(keyv);
    let word = if key_int {
        int_to_bits(builder, key)
    } else {
        key
    };
    builder.ins().jump(slow, &[word.into()]);
    builder.switch_to_block(slow);
    let key = builder.block_params(slow)[0];
    call_helper(
        builder,
        helpers,
        abi,
        abi.sig_binary,
        Helper::SetMemberComputed,
        &[object, key, value],
    )?;
    builder.ins().jump(merge, &[]);
    builder.seal_block(merge);
    builder.switch_to_block(merge);
    Ok(())
}

/// The validated member-name store (mirrors the per-step lowerer's
/// `emit_validated_member_store`): a plain-object receiver whose member-value
/// cell validates writes through the narrow `set_member_slot` (no generation
/// bump, no [[Set]] walk); every other receiver falls to the full
/// `set_member_name` helper, which is also the authoritative backstop when
/// `set_member_slot`'s own writable check fails.
fn emit_member_store(
    builder: &mut FunctionBuilder,
    helpers: &JitHelpers,
    abi: &Abi,
    object: ClifValue,
    value: ClifValue,
    name: crux::AtomId,
    store_site: Option<usize>,
) -> Result<(), Unsupported> {
    let name_imm = builder.ins().iconst(types::I64, name as i64);
    let obj_ok = crate::cells::is_plain_object(builder, object);
    let validate = builder.create_block();
    let deferred = builder.create_block();
    let fast = builder.create_block();
    let slow = builder.create_block();
    let merge = builder.create_block();
    // The per-site `SLAG_PROP_IC` store record: a hash-free `record.map_id ==
    // obj.map.id` compare that serves the in-place UPDATE of a written, writable
    // inline data field. On any miss it falls to `validate` (the map-cell shape
    // probe), which re-resolves and fills the record on the update path.
    match store_site {
        Some(index) => {
            let probe = builder.create_block();
            builder.ins().brif(obj_ok, probe, &[], slow, &[]);
            builder.switch_to_block(probe);
            let obj_ptr = crate::cells::object_data_ptr(builder, object);
            let map_handle = builder.ins().load(
                types::I64,
                MemFlagsData::new(),
                obj_ptr,
                Offset32::new(std::mem::offset_of!(crux::JsObject, map) as i32),
            );
            let has_map = builder.ins().icmp_imm_u(IntCC::NotEqual, map_handle, 0);
            let check = builder.create_block();
            builder.ins().brif(has_map, check, &[], validate, &[]);
            builder.seal_block(probe);
            builder.switch_to_block(check);
            let map_data = builder
                .ins()
                .iadd_imm_s(map_handle, crux::heap::GCBOX_DATA_OFFSET as i64);
            let map_id = builder.ins().load(
                types::I64,
                MemFlagsData::new(),
                map_data,
                Offset32::new(crux::map::MAP_ID_OFFSET as i32),
            );
            let table = builder.ins().load(
                types::I64,
                MemFlagsData::new(),
                abi.vm,
                Offset32::new(std::mem::offset_of!(JitCallContext, member_store_records) as i32),
            );
            let rec = builder.ins().iadd_imm_s(
                table,
                (index * std::mem::size_of::<MemberStoreRecord>()) as i64,
            );
            let rec_map = builder.ins().load(
                types::I64,
                MemFlagsData::new(),
                rec,
                Offset32::new(std::mem::offset_of!(MemberStoreRecord, map_id) as i32),
            );
            let matched = builder.ins().icmp(IntCC::Equal, rec_map, map_id);
            let hit = builder.create_block();
            builder.ins().brif(matched, hit, &[], validate, &[]);
            builder.seal_block(check);
            builder.switch_to_block(hit);
            // The record pins `(map_id, slot)` for a written writable inline
            // data field. Re-validate the store preconditions that are NOT a
            // function of the immutable map: the receiver is vector-free (its
            // `in_fields` is authoritative), the field is still written (not a
            // hole), the store needs no barrier, and it is not the global object
            // (a no-bump write cannot refresh the name-keyed global cell).
            let slot = builder.ins().load(
                types::I32,
                MemFlagsData::new(),
                rec,
                Offset32::new(std::mem::offset_of!(MemberStoreRecord, slot) as i32),
            );
            let slot_inline = builder.ins().icmp_imm_u(
                IntCC::UnsignedLessThan,
                slot,
                crux::object::INLINE_FIELDS as i64,
            );
            let slot64 = builder.ins().uextend(types::I64, slot);
            let field_bytes = builder.ins().ishl_imm_u(slot64, 3);
            let field_base = builder.ins().iadd_imm_s(
                obj_ptr,
                std::mem::offset_of!(crux::JsObject, in_fields) as i64,
            );
            let field_addr = builder.ins().iadd(field_base, field_bytes);
            let field_bits = builder.ins().load(
                types::I64,
                MemFlagsData::new(),
                field_addr,
                Offset32::new(0),
            );
            let not_hole = builder.ins().icmp_imm_u(
                IntCC::NotEqual,
                field_bits,
                crux::value::UNINITIALIZED_BITS as i64,
            );
            let deferred_bit = builder.ins().load(
                types::I8,
                MemFlagsData::new(),
                obj_ptr,
                Offset32::new(std::mem::offset_of!(crux::JsObject, props_deferred) as i32),
            );
            let deferred_ok = builder.ins().icmp_imm_u(IntCC::NotEqual, deferred_bit, 0);
            let box_ptr = builder.ins().band_imm_u(object, crux::PAYLOAD_MASK as i64);
            let box_ptr = builder.ins().ishl_imm_u(box_ptr, 4);
            let young = box_ptr_is_young(builder, box_ptr);
            let value_tag = builder.ins().band_imm_u(value, crux::TAG_MASK as i64);
            let value_not_heap =
                builder
                    .ins()
                    .icmp_imm_u(IntCC::NotEqual, value_tag, crux::TAG_PREFIX as i64);
            let barrier_ok = builder.ins().bor(young, value_not_heap);
            let global = builder.ins().load(
                types::I64,
                MemFlagsData::new(),
                abi.vm,
                Offset32::new(std::mem::offset_of!(JitCallContext, global_object) as i32),
            );
            let not_global = builder.ins().icmp(IntCC::NotEqual, obj_ptr, global);
            let mut gate = builder.ins().band(deferred_ok, slot_inline);
            gate = builder.ins().band(gate, not_hole);
            gate = builder.ins().band(gate, barrier_ok);
            gate = builder.ins().band(gate, not_global);
            let write = builder.create_block();
            builder.ins().brif(gate, write, &[], validate, &[]);
            builder.seal_block(hit);
            builder.switch_to_block(write);
            builder
                .ins()
                .store(MemFlagsData::new(), value, field_addr, Offset32::new(0));
            emit_value_cell_refresh(builder, abi, obj_ptr, name, name_imm, value);
            builder.ins().jump(merge, &[]);
            builder.seal_block(write);
        }
        None => {
            builder.ins().brif(obj_ok, validate, &[], slow, &[]);
        }
    }
    builder.switch_to_block(validate);
    // The map-keyed shape cell pins the descriptor ordinal and writability for
    // every instance of the shape, so one probe serves both a cold value cell
    // and a warmed receiver. A hit on a vector-free receiver takes the inline
    // field update; every other shape keeps the narrow `set_member_slot`
    // helper (whose writable check is the authoritative backstop).
    emit_shape_store_probe(builder, abi, object, name_imm, deferred, slow);
    builder.switch_to_block(deferred);
    emit_deferred_update_store(
        builder, helpers, abi, object, name_imm, value, name, store_site, fast, merge,
    )?;
    builder.switch_to_block(fast);
    call_helper(
        builder,
        helpers,
        abi,
        abi.sig_binary,
        Helper::SetMemberSlot,
        &[object, name_imm, value],
    )?;
    builder.ins().jump(merge, &[]);
    builder.switch_to_block(slow);
    call_helper(
        builder,
        helpers,
        abi,
        abi.sig_binary,
        Helper::SetMemberName,
        &[object, name_imm, value],
    )?;
    builder.ins().jump(merge, &[]);
    builder.seal_block(merge);
    builder.switch_to_block(merge);
    Ok(())
}

/// Front the read-side value cell for `(obj, name)` with `value` at the
/// receiver's CURRENT generation — the L1c no-bump + refresh discipline every
/// in-place value write shares (the compiled store and the map-cell update both
/// do exactly this), so a read after the store stays warm.
fn emit_value_cell_refresh(
    builder: &mut FunctionBuilder,
    abi: &Abi,
    obj_ptr: ClifValue,
    name: crux::AtomId,
    name_imm: ClifValue,
    value: ClifValue,
) {
    let live_id = builder.ins().load(
        types::I64,
        MemFlagsData::new(),
        obj_ptr,
        Offset32::new(std::mem::offset_of!(crux::JsObject, id) as i32),
    );
    let live_gen = builder.ins().load(
        types::I32,
        MemFlagsData::new(),
        obj_ptr,
        Offset32::new(std::mem::offset_of!(crux::JsObject, generation) as i32),
    );
    let cells = builder.ins().load(
        types::I64,
        MemFlagsData::new(),
        abi.vm,
        Offset32::new(std::mem::offset_of!(JitCallContext, member_value_cells) as i32),
    );
    let vindex = builder.ins().bxor(live_id, name_imm);
    let vindex = builder.ins().band_imm_u(vindex, (MEMBER_CELLS - 1) as i64);
    let vindex = builder
        .ins()
        .imul_imm_s(vindex, std::mem::size_of::<MemberValueCell>() as i64);
    let vcell = builder.ins().iadd(cells, vindex);
    builder.ins().store(
        MemFlagsData::new(),
        live_id,
        vcell,
        Offset32::new(std::mem::offset_of!(MemberValueCell, id) as i32),
    );
    let name32 = builder.ins().iconst(types::I32, name as i64);
    builder.ins().store(
        MemFlagsData::new(),
        name32,
        vcell,
        Offset32::new(std::mem::offset_of!(MemberValueCell, name) as i32),
    );
    builder.ins().store(
        MemFlagsData::new(),
        live_gen,
        vcell,
        Offset32::new(std::mem::offset_of!(MemberValueCell, generation) as i32),
    );
    builder.ins().store(
        MemFlagsData::new(),
        value,
        vcell,
        Offset32::new(std::mem::offset_of!(MemberValueCell, value) as i32),
    );
}

/// The in-place UPDATE of a written, writable map field on a vector-free
/// receiver (the opt-tier mirror of the per-step deferred store's update arm).
/// Entry: the current block is a validated shape-cell hit, so the cell's map
/// id and name are the live pair and its `slot` is the descriptor ordinal of
/// `name`. The field must be written (a hole is a define), the descriptor
/// writable, the store barrier-free (a young receiver or a non-heap value), and
/// the receiver must not be the global object (a no-bump write cannot refresh
/// the name-keyed global cell). Any decline jumps to `fallback` (the narrow
/// `set_member_slot` helper); a completed write jumps to `ok`.
#[allow(clippy::too_many_arguments)]
fn emit_deferred_update_store(
    builder: &mut FunctionBuilder,
    helpers: &JitHelpers,
    abi: &Abi,
    object: ClifValue,
    name_imm: ClifValue,
    value: ClifValue,
    name: crux::AtomId,
    store_site: Option<usize>,
    fallback: Block,
    ok: Block,
) -> Result<(), Unsupported> {
    let obj_ptr = crate::cells::object_data_ptr(builder, object);
    let deferred_bit = builder.ins().load(
        types::I8,
        MemFlagsData::new(),
        obj_ptr,
        Offset32::new(std::mem::offset_of!(crux::JsObject, props_deferred) as i32),
    );
    let deferred_ok = builder.ins().icmp_imm_u(IntCC::NotEqual, deferred_bit, 0);
    let map_handle = builder.ins().load(
        types::I64,
        MemFlagsData::new(),
        obj_ptr,
        Offset32::new(std::mem::offset_of!(crux::JsObject, map) as i32),
    );
    let map_data = builder
        .ins()
        .iadd_imm_s(map_handle, crux::heap::GCBOX_DATA_OFFSET as i64);
    let map_id = builder.ins().load(
        types::I64,
        MemFlagsData::new(),
        map_data,
        Offset32::new(crux::map::MAP_ID_OFFSET as i32),
    );
    let map_cells = builder.ins().load(
        types::I64,
        MemFlagsData::new(),
        abi.vm,
        Offset32::new(std::mem::offset_of!(JitCallContext, member_map_cells) as i32),
    );
    let cell = crate::cells::member_map_cell_addr(builder, map_cells, map_id, name_imm);
    let field_slot = builder.ins().load(
        types::I64,
        MemFlagsData::new(),
        cell,
        Offset32::new(std::mem::offset_of!(MemberMapCell, slot) as i32),
    );
    let writable = builder.ins().load(
        types::I32,
        MemFlagsData::new(),
        cell,
        Offset32::new(std::mem::offset_of!(MemberMapCell, writable) as i32),
    );
    let slot_inline = builder.ins().icmp_imm_u(
        IntCC::UnsignedLessThan,
        field_slot,
        crux::object::INLINE_FIELDS as i64,
    );
    let field_base = builder.ins().iadd_imm_s(
        obj_ptr,
        std::mem::offset_of!(crux::JsObject, in_fields) as i64,
    );
    let field_bytes = builder.ins().ishl_imm_u(field_slot, 3);
    let field_addr = builder.ins().iadd(field_base, field_bytes);
    let field_bits = builder.ins().load(
        types::I64,
        MemFlagsData::new(),
        field_addr,
        Offset32::new(0),
    );
    let not_hole = builder.ins().icmp_imm_u(
        IntCC::NotEqual,
        field_bits,
        crux::value::UNINITIALIZED_BITS as i64,
    );
    let writable_ok = builder.ins().icmp_imm_u(IntCC::NotEqual, writable, 0);
    // A2: an inline store into an old receiver would need the write barrier;
    // a young one cannot create an old->young edge, and a non-heap value
    // needs no barrier in either direction.
    let box_ptr = builder.ins().band_imm_u(object, crux::PAYLOAD_MASK as i64);
    let box_ptr = builder.ins().ishl_imm_u(box_ptr, 4);
    let young = box_ptr_is_young(builder, box_ptr);
    let value_tag = builder.ins().band_imm_u(value, crux::TAG_MASK as i64);
    let value_not_heap =
        builder
            .ins()
            .icmp_imm_u(IntCC::NotEqual, value_tag, crux::TAG_PREFIX as i64);
    let barrier_ok = builder.ins().bor(young, value_not_heap);
    let global = builder.ins().load(
        types::I64,
        MemFlagsData::new(),
        abi.vm,
        Offset32::new(std::mem::offset_of!(JitCallContext, global_object) as i32),
    );
    let not_global = builder.ins().icmp(IntCC::NotEqual, obj_ptr, global);
    // The UPDATE gate: the field is already written, writable, and the store
    // needs no barrier.
    let update_ok = builder.ins().band(deferred_ok, slot_inline);
    let update_ok = builder.ins().band(update_ok, not_hole);
    let update_ok = builder.ins().band(update_ok, writable_ok);
    let update_ok = builder.ins().band(update_ok, barrier_ok);
    let update_ok = builder.ins().band(update_ok, not_global);
    let update = builder.create_block();
    let decide = builder.create_block();
    let fill = builder.create_block();
    builder.ins().brif(update_ok, update, &[], decide, &[]);
    builder.seal_block(update);
    // The FILL gate: a presized map described this key but the field is still
    // the unwritten hole (the receiver is born vector-free by
    // `construct_this_object`). Filling it in place is what turns a
    // constructor's first `this.x =` into a plain field write instead of the
    // descriptor-resolving `SetMemberSlot` helper. Every field BELOW the slot
    // is already written (`init_ordinary` writes no holes past the map's
    // descriptor count); every field ABOVE it must still be a hole, or the
    // vector-free layout would no longer be prefix-dense. The chain verdict
    // must be a clean record whose direct prototype is still the live one.
    builder.switch_to_block(decide);
    let is_hole = builder.ins().icmp_imm_u(
        IntCC::Equal,
        field_bits,
        crux::value::UNINITIALIZED_BITS as i64,
    );
    let fill_ok = builder.ins().band(deferred_ok, slot_inline);
    let fill_ok = builder.ins().band(fill_ok, is_hole);
    // Every field ABOVE the target must still be a hole, or the vector-free
    // layout would no longer be prefix-dense. Only map-described ordinals can
    // hold a written field (the map is immutable for its id), so the scan is
    // bounded by the map's descriptor count: a constructor fill, which targets
    // the last described field, runs no loads at all instead of the serial
    // chain of seven.
    let cell_count = builder.ins().load(
        types::I32,
        MemFlagsData::new(),
        cell,
        Offset32::new(std::mem::offset_of!(MemberMapCell, count) as i32),
    );
    let count64 = builder.ins().uextend(types::I64, cell_count);
    let inline_cap = builder
        .ins()
        .iconst(types::I64, crux::object::INLINE_FIELDS as i64);
    let over_cap = builder
        .ins()
        .icmp(IntCC::UnsignedGreaterThanOrEqual, count64, inline_cap);
    let end = builder.ins().select(over_cap, inline_cap, count64);
    let first_above = builder.ins().iadd_imm_u(field_slot, 1);
    let index_var = builder.declare_var(types::I64);
    let hole_gate = builder.declare_var(types::I8);
    builder.def_var(index_var, first_above);
    builder.def_var(hole_gate, fill_ok);
    let check = builder.create_block();
    let after_checks = builder.create_block();
    let no_checks = builder
        .ins()
        .icmp(IntCC::UnsignedGreaterThanOrEqual, first_above, end);
    builder.ins().brif(no_checks, after_checks, &[], check, &[]);
    builder.switch_to_block(check);
    let above = builder.use_var(index_var);
    let above_bytes = builder.ins().ishl_imm_u(above, 3);
    let above_addr = builder.ins().iadd(field_base, above_bytes);
    let above_bits = builder.ins().load(
        types::I64,
        MemFlagsData::new(),
        above_addr,
        Offset32::new(0),
    );
    let above_hole = builder.ins().icmp_imm_u(
        IntCC::Equal,
        above_bits,
        crux::value::UNINITIALIZED_BITS as i64,
    );
    let gate_so_far = builder.use_var(hole_gate);
    let next_gate = builder.ins().band(gate_so_far, above_hole);
    builder.def_var(hole_gate, next_gate);
    let next = builder.ins().iadd_imm_u(above, 1);
    builder.def_var(index_var, next);
    let more = builder.ins().icmp(IntCC::UnsignedLessThan, next, end);
    builder.ins().brif(more, check, &[], after_checks, &[]);
    builder.seal_block(check);
    builder.switch_to_block(after_checks);
    builder.seal_block(after_checks);
    let fill_ok = builder.use_var(hole_gate);
    let proto_handle = builder.ins().load(
        types::I64,
        MemFlagsData::new(),
        obj_ptr,
        Offset32::new(std::mem::offset_of!(crux::JsObject, prototype) as i32),
    );
    let no_proto = builder.ins().icmp_imm_u(IntCC::Equal, proto_handle, 0);
    let has_proto = builder.ins().icmp_imm_u(IntCC::NotEqual, proto_handle, 0);
    let clean = builder.ins().load(
        types::I32,
        MemFlagsData::new(),
        cell,
        Offset32::new(std::mem::offset_of!(MemberMapCell, clean) as i32),
    );
    let clean_ok = builder.ins().icmp_imm_u(IntCC::NotEqual, clean, 0);
    let fill_var = builder.declare_var(types::I8);
    let clean_gate = builder.ins().bor(no_proto, clean_ok);
    builder.def_var(fill_var, clean_gate);
    let gate = builder.use_var(fill_var);
    let fill_ok = builder.ins().band(fill_ok, gate);
    // The deref checks run only when a prototype exists (dereferencing the
    // null handle would fault).
    let proto_check = builder.create_block();
    let proto_merge = builder.create_block();
    builder
        .ins()
        .brif(has_proto, proto_check, &[], proto_merge, &[]);
    builder.switch_to_block(proto_check);
    let proto_data = builder
        .ins()
        .iadd_imm_s(proto_handle, crux::heap::GCBOX_DATA_OFFSET as i64);
    let proto_id = builder.ins().load(
        types::I64,
        MemFlagsData::new(),
        proto_data,
        Offset32::new(std::mem::offset_of!(crux::JsObject, id) as i32),
    );
    let proto_gen = builder.ins().load(
        types::I32,
        MemFlagsData::new(),
        proto_data,
        Offset32::new(std::mem::offset_of!(crux::JsObject, generation) as i32),
    );
    let cell_proto_id = builder.ins().load(
        types::I64,
        MemFlagsData::new(),
        cell,
        Offset32::new(std::mem::offset_of!(MemberMapCell, proto_id) as i32),
    );
    let cell_proto_gen = builder.ins().load(
        types::I32,
        MemFlagsData::new(),
        cell,
        Offset32::new(std::mem::offset_of!(MemberMapCell, proto_gen) as i32),
    );
    let id_ok = builder.ins().icmp(IntCC::Equal, proto_id, cell_proto_id);
    let gen_ok = builder.ins().icmp(IntCC::Equal, proto_gen, cell_proto_gen);
    let deref_ok = builder.ins().band(id_ok, gen_ok);
    let merged = builder.ins().band(fill_ok, deref_ok);
    builder.def_var(fill_var, merged);
    builder.ins().jump(proto_merge, &[]);
    builder.switch_to_block(proto_merge);
    builder.seal_block(proto_merge);
    // A fill into an OLD receiver would need the write barrier; a young one
    // cannot create an old->young edge.
    let gate = builder.use_var(fill_var);
    let fill_gate = builder.ins().band(gate, young);
    builder.ins().brif(fill_gate, fill, &[], fallback, &[]);
    builder.seal_block(decide);
    builder.seal_block(proto_check);
    builder.switch_to_block(fill);
    builder
        .ins()
        .store(MemFlagsData::new(), value, field_addr, Offset32::new(0));
    // The fill bumps the generation (a structural change: a name appeared)
    // and fronts the read-side value cell at the NEW generation.
    let fill_gen = builder.ins().load(
        types::I32,
        MemFlagsData::new(),
        obj_ptr,
        Offset32::new(std::mem::offset_of!(crux::JsObject, generation) as i32),
    );
    let gen1 = builder.ins().iadd_imm_u(fill_gen, 1);
    builder.ins().store(
        MemFlagsData::new(),
        gen1,
        obj_ptr,
        Offset32::new(std::mem::offset_of!(crux::JsObject, generation) as i32),
    );
    let fill_id = builder.ins().load(
        types::I64,
        MemFlagsData::new(),
        obj_ptr,
        Offset32::new(std::mem::offset_of!(crux::JsObject, id) as i32),
    );
    let fill_cells = builder.ins().load(
        types::I64,
        MemFlagsData::new(),
        abi.vm,
        Offset32::new(std::mem::offset_of!(JitCallContext, member_value_cells) as i32),
    );
    let fill_index = builder.ins().bxor(fill_id, name_imm);
    let fill_index = builder
        .ins()
        .band_imm_u(fill_index, (MEMBER_CELLS - 1) as i64);
    let fill_index = builder
        .ins()
        .imul_imm_s(fill_index, std::mem::size_of::<MemberValueCell>() as i64);
    let fill_cell = builder.ins().iadd(fill_cells, fill_index);
    builder.ins().store(
        MemFlagsData::new(),
        fill_id,
        fill_cell,
        Offset32::new(std::mem::offset_of!(MemberValueCell, id) as i32),
    );
    let name_imm32 = builder.ins().iconst(types::I32, name as i64);
    builder.ins().store(
        MemFlagsData::new(),
        name_imm32,
        fill_cell,
        Offset32::new(std::mem::offset_of!(MemberValueCell, name) as i32),
    );
    builder.ins().store(
        MemFlagsData::new(),
        gen1,
        fill_cell,
        Offset32::new(std::mem::offset_of!(MemberValueCell, generation) as i32),
    );
    builder.ins().store(
        MemFlagsData::new(),
        value,
        fill_cell,
        Offset32::new(std::mem::offset_of!(MemberValueCell, value) as i32),
    );
    builder.ins().jump(ok, &[]);
    builder.switch_to_block(update);
    builder
        .ins()
        .store(MemFlagsData::new(), value, field_addr, Offset32::new(0));
    // The L1c no-bump discipline: front the read-side value cell at the
    // UNCHANGED generation so the store-then-read pattern stays warm.
    let live_id = builder.ins().load(
        types::I64,
        MemFlagsData::new(),
        obj_ptr,
        Offset32::new(std::mem::offset_of!(crux::JsObject, id) as i32),
    );
    let live_gen = builder.ins().load(
        types::I32,
        MemFlagsData::new(),
        obj_ptr,
        Offset32::new(std::mem::offset_of!(crux::JsObject, generation) as i32),
    );
    let cells = builder.ins().load(
        types::I64,
        MemFlagsData::new(),
        abi.vm,
        Offset32::new(std::mem::offset_of!(JitCallContext, member_value_cells) as i32),
    );
    let vindex = builder.ins().bxor(live_id, name_imm);
    let vindex = builder.ins().band_imm_u(vindex, (MEMBER_CELLS - 1) as i64);
    let vindex = builder
        .ins()
        .imul_imm_s(vindex, std::mem::size_of::<MemberValueCell>() as i64);
    let vcell = builder.ins().iadd(cells, vindex);
    builder.ins().store(
        MemFlagsData::new(),
        live_id,
        vcell,
        Offset32::new(std::mem::offset_of!(MemberValueCell, id) as i32),
    );
    let name_imm32 = builder.ins().iconst(types::I32, name as i64);
    builder.ins().store(
        MemFlagsData::new(),
        name_imm32,
        vcell,
        Offset32::new(std::mem::offset_of!(MemberValueCell, name) as i32),
    );
    builder.ins().store(
        MemFlagsData::new(),
        live_gen,
        vcell,
        Offset32::new(std::mem::offset_of!(MemberValueCell, generation) as i32),
    );
    builder.ins().store(
        MemFlagsData::new(),
        value,
        vcell,
        Offset32::new(std::mem::offset_of!(MemberValueCell, value) as i32),
    );
    // Warm the per-site store record from the resolved shape, so the next store
    // is a hash-free map-id compare. Cold: this update path runs only while the
    // record is cold (the first store after a shape resolves, or a refill).
    if let Some(index) = store_site {
        let table = builder.ins().load(
            types::I64,
            MemFlagsData::new(),
            abi.vm,
            Offset32::new(std::mem::offset_of!(JitCallContext, member_store_records) as i32),
        );
        let rec = builder.ins().iadd_imm_s(
            table,
            (index * std::mem::size_of::<MemberStoreRecord>()) as i64,
        );
        let _ = call_helper(
            builder,
            helpers,
            abi,
            abi.sig_binary,
            Helper::FillMemberStoreRecord,
            &[rec, map_id, field_slot],
        )?;
    }
    builder.ins().jump(ok, &[]);
    builder.seal_block(fill);
    Ok(())
}

/// The compiled prototype-chain probe: an ordinary object receiver whose
/// `(id, generation)` still match a recorded resolution reads the found
/// link's value from the shared identity-keyed chain cell. `entry` is already
/// known to be a plain object (the caller ran `is_plain_object`). A validated
/// hit writes the value to `value` and jumps to `hit`; every decline jumps to
/// `miss` (the caller's shape probe or exact helper). The cell caches the
/// RESOLUTION (receiver id + generation, link count, each link's (id,
/// generation)), not the value: the found link's `member_value_cells` entry is
/// re-read under its live generation, so a prototype method's value write (a
/// no-bump warm store refreshes that cell) is observed.
///
/// This mirrors `compiler.rs::emit_chain_cell_probe` — one table
/// (`JitCallContext::member_chain_cells`), one slot arithmetic
/// (`Vm::member_chain_index`). A map-keyed key against this table never
/// matches, which is what silently disabled this probe for every lifted body.
#[allow(clippy::too_many_arguments)]
fn emit_chain_probe(
    builder: &mut FunctionBuilder,
    abi: &Abi,
    object: ClifValue,
    name: crux::AtomId,
    entry: Block,
    hit: Block,
    miss: Block,
    value: Variable,
    ptr: Option<ClifValue>,
) {
    let map_gate = builder.create_block();
    let map_cell = builder.create_block();
    let map_keyed = builder.create_block();
    let links1 = builder.create_block();
    let link1_live = builder.create_block();
    let after1 = builder.create_block();
    let links2 = builder.create_block();
    let link2_live = builder.create_block();
    let value1 = builder.create_block();
    let value2 = builder.create_block();
    // The cell pointer is a parameter: the identity probe and the map-keyed
    // probe land on the same link/value tail.
    builder.append_block_param(links1, types::I64);

    // Two chain cells, one tail. The IDENTITY cell (`Vm::member_chain_index`)
    // needs a receiver whose generation still matches; the MAP-keyed cell
    // (`Vm::member_map_cell_index`) shares one resolution across every receiver
    // of a shape and needs instead a structural proof that the receiver owns no
    // `name` (below). Both cache the RESOLUTION, not the value: the found
    // link's `member_value_cells` entry is re-read under its live generation, so
    // a prototype method's value write (a no-bump warm store refreshes that
    // cell) is observed.
    builder.switch_to_block(entry);
    let name_imm = builder.ins().iconst(types::I64, name as i64);
    // The receiver's `JsObject` pointer: an Object's own box, or a Function's
    // object part — which is the function box's payload (`Function` puts its
    // `JsObject` first), so both are the same address. `f.apply`/`f.call` is
    // the shape, and `Vm::chain_object` keys those resolutions by the object
    // part.
    //
    // `ptr` is `Some` when the caller already established the receiver is a
    // plain Object (the member guard's slow path proved `is_plain_object`, so
    // it cannot be a Function and has no deferred own properties): the whole
    // object/function/`props_pending` gate is then redundant and the pointer
    // is known.
    let ptr_join = builder.create_block();
    builder.append_block_param(ptr_join, types::I64);
    if let Some(obj_ptr) = ptr {
        builder.ins().jump(ptr_join, &[obj_ptr.into()]);
    } else {
        let ptr_fn_gate = builder.create_block();
        let ptr_fn = builder.create_block();
        let obj_direct = crate::cells::object_data_ptr(builder, object);
        let obj_ok = crate::cells::is_plain_object(builder, object);
        builder
            .ins()
            .brif(obj_ok, ptr_join, &[obj_direct.into()], ptr_fn_gate, &[]);
        builder.seal_block(ptr_fn_gate);
        builder.switch_to_block(ptr_fn_gate);
        let fn_ok = crate::cells::is_function(builder, object);
        builder.ins().brif(fn_ok, ptr_fn, &[], miss, &[]);
        builder.seal_block(ptr_fn);
        builder.switch_to_block(ptr_fn);
        let fn_ptr = crate::cells::chain_object_ptr(builder, object);
        // A deferred function has no own `length`/`name` yet, so a chain
        // resolution recorded for it would answer the prototype's (e.g.
        // `Function.prototype.name`). Decline; the helper materializes first.
        let ready = crate::cells::function_own_props_ready(builder, fn_ptr);
        builder
            .ins()
            .brif(ready, ptr_join, &[fn_ptr.into()], miss, &[]);
    }
    builder.seal_block(ptr_join);
    builder.switch_to_block(ptr_join);
    let obj_ptr = builder.block_params(ptr_join)[0];
    let dense = builder.ins().load(
        types::I64,
        MemFlagsData::new(),
        obj_ptr,
        Offset32::new(std::mem::offset_of!(crux::JsObject, array_dense) as i32),
    );
    let typed = builder.ins().load(
        types::I64,
        MemFlagsData::new(),
        obj_ptr,
        Offset32::new(std::mem::offset_of!(crux::JsObject, typed_array) as i32),
    );
    let named_version = builder.ins().load(
        types::I32,
        MemFlagsData::new(),
        obj_ptr,
        Offset32::new(std::mem::offset_of!(crux::JsObject, named_version) as i32),
    );
    let deferred = builder.ins().load(
        types::I8,
        MemFlagsData::new(),
        obj_ptr,
        Offset32::new(std::mem::offset_of!(crux::JsObject, props_deferred) as i32),
    );
    let exotic = builder.ins().bor(dense, typed);
    let plain = builder.ins().icmp_imm_u(IntCC::Equal, exotic, 0);
    let plain_body = builder.create_block();
    builder.ins().brif(plain, plain_body, &[], map_gate, &[]);
    builder.seal_block(plain_body);
    builder.switch_to_block(plain_body);
    let receiver_id = builder.ins().load(
        types::I64,
        MemFlagsData::new(),
        obj_ptr,
        Offset32::new(std::mem::offset_of!(crux::JsObject, id) as i32),
    );
    let receiver_gen = builder.ins().load(
        types::I32,
        MemFlagsData::new(),
        obj_ptr,
        Offset32::new(std::mem::offset_of!(crux::JsObject, generation) as i32),
    );
    let chain_cells = builder.ins().load(
        types::I64,
        MemFlagsData::new(),
        abi.vm,
        Offset32::new(std::mem::offset_of!(JitCallContext, member_chain_cells) as i32),
    );
    let slot = builder.ins().bxor(receiver_id, name_imm);
    let slot = builder.ins().band_imm_u(slot, (MEMBER_CELLS - 1) as i64);
    let bytes = builder
        .ins()
        .imul_imm_s(slot, std::mem::size_of::<MemberChainCell>() as i64);
    let cell = builder.ins().iadd(chain_cells, bytes);
    let cell_id = builder.ins().load(
        types::I64,
        MemFlagsData::new(),
        cell,
        Offset32::new(std::mem::offset_of!(MemberChainCell, id) as i32),
    );
    let cell_name = builder.ins().load(
        types::I32,
        MemFlagsData::new(),
        cell,
        Offset32::new(std::mem::offset_of!(MemberChainCell, name) as i32),
    );
    let cell_gen = builder.ins().load(
        types::I32,
        MemFlagsData::new(),
        cell,
        Offset32::new(std::mem::offset_of!(MemberChainCell, generation) as i32),
    );
    let cell_name = builder.ins().uextend(types::I64, cell_name);
    let id_ok = builder.ins().icmp(IntCC::Equal, cell_id, receiver_id);
    let name_ok = builder.ins().icmp(IntCC::Equal, cell_name, name_imm);
    // A mutation anywhere on the receiver bumps its generation, so a match is
    // the proof that no own `name` appeared since the resolution was recorded.
    // A receiver that has never gained or lost a string-keyed own property
    // (`named_version == 0`) needs no generation check: an internal-slot
    // mutation (Set.add, Map.set) bumps the generation without touching a
    // named property, which is exactly the shape this probe kept declining.
    let gen_ok = builder.ins().icmp(IntCC::Equal, cell_gen, receiver_gen);
    let shadow_free = builder.ins().icmp_imm_u(IntCC::Equal, named_version, 0);
    let gen_ok = builder.ins().bor(gen_ok, shadow_free);
    let cell_ok = builder.ins().band(id_ok, name_ok);
    let cell_ok = builder.ins().band(cell_ok, gen_ok);
    builder
        .ins()
        .brif(cell_ok, links1, &[cell.into()], map_gate, &[]);
    // The MAP-keyed cell: one resolution shared by every receiver of a shape,
    // which is the only cell a per-iteration-fresh receiver or a dense Array can
    // use (the identity cell needs a matchable generation). Its soundness rests
    // on the receiver owning no `name`, proven structurally instead of scanned:
    //
    // - the cell is only recorded for a name the receiver's map does NOT
    //   describe (`resolve_chain_cell`'s `map.find(..).is_none()` guard);
    // - so `name` can only be an own property of this receiver as a vector-only
    //   key, which neither shape below can hold:
    //   * `props_deferred` — the vector is empty and every own key is a map
    //     descriptor (a boilerplate-presized instance, an object literal, a
    //     filled class instance). It also implies Ordinary: `define_fresh`
    //     refuses every other kind, so no exotic can reach this arm.
    //   * a dense Array whose property vector is EMPTY (`PROPS_LEN_OFFSET ==
    //     0`) — a dense Array keeps `length` in its slots and its elements in
    //     the buffer, so an empty vector means it has never gained a
    //     string-keyed own property at all. An array that took one (or that
    //     spilled, so `array_dense` is clear) declines here.
    builder.seal_block(map_gate);
    builder.switch_to_block(map_gate);
    let deferred_ok = builder.ins().icmp_imm_u(IntCC::NotEqual, deferred, 0);
    let dense_ok = builder.ins().icmp_imm_u(IntCC::NotEqual, dense, 0);
    let own_len = builder.ins().load(
        types::I32,
        MemFlagsData::new(),
        obj_ptr,
        Offset32::new(crux::object::PROPS_LEN_OFFSET as i32),
    );
    // A dense Array keeps `length` in its slots: the vector holds at most the
    // creation's one `length` entry, and `named_version == 0` says no
    // string-keyed define or delete has happened since (the array-length write
    // is in place and does not advance it). Together they rule out any other
    // own name.
    let vector_short = builder
        .ins()
        .icmp_imm_u(IntCC::UnsignedLessThanOrEqual, own_len, 1);
    let no_named = builder.ins().icmp_imm_u(IntCC::Equal, named_version, 0);
    let array_ok = builder.ins().band(dense_ok, vector_short);
    let array_ok = builder.ins().band(array_ok, no_named);
    let own_free = builder.ins().bor(deferred_ok, array_ok);
    builder.ins().brif(own_free, map_cell, &[], miss, &[]);
    builder.seal_block(map_cell);
    builder.switch_to_block(map_cell);
    let map_handle = builder.ins().load(
        types::I64,
        MemFlagsData::new(),
        obj_ptr,
        Offset32::new(std::mem::offset_of!(crux::JsObject, map) as i32),
    );
    let has_map = builder.ins().icmp_imm_u(IntCC::NotEqual, map_handle, 0);
    builder.ins().brif(has_map, map_keyed, &[], miss, &[]);
    builder.seal_block(map_keyed);
    builder.switch_to_block(map_keyed);
    let map_data = builder
        .ins()
        .iadd_imm_s(map_handle, crux::heap::GCBOX_DATA_OFFSET as i64);
    let map_id = builder.ins().load(
        types::I64,
        MemFlagsData::new(),
        map_data,
        Offset32::new(crux::map::MAP_ID_OFFSET as i32),
    );
    let map_cells = builder.ins().load(
        types::I64,
        MemFlagsData::new(),
        abi.vm,
        Offset32::new(std::mem::offset_of!(JitCallContext, member_chain_map_cells) as i32),
    );
    let map_cell_ptr =
        crate::cells::member_chain_map_cell_addr(builder, map_cells, map_id, name_imm);
    let map_cell_id = builder.ins().load(
        types::I64,
        MemFlagsData::new(),
        map_cell_ptr,
        Offset32::new(std::mem::offset_of!(MemberChainCell, id) as i32),
    );
    let map_cell_name = builder.ins().load(
        types::I32,
        MemFlagsData::new(),
        map_cell_ptr,
        Offset32::new(std::mem::offset_of!(MemberChainCell, name) as i32),
    );
    let map_cell_name = builder.ins().uextend(types::I64, map_cell_name);
    let map_id_ok = builder.ins().icmp(IntCC::Equal, map_cell_id, map_id);
    let map_name_ok = builder.ins().icmp(IntCC::Equal, map_cell_name, name_imm);
    let map_ok = builder.ins().band(map_id_ok, map_name_ok);
    builder
        .ins()
        .brif(map_ok, links1, &[map_cell_ptr.into()], miss, &[]);
    builder.seal_block(links1);
    // The links: each cached (id, generation) is re-checked walking from the
    // receiver's direct prototype. The link_count decides whether the found
    // property is on the first or second link.
    builder.switch_to_block(links1);
    let cell = builder.block_params(links1)[0];
    let link_count = builder.ins().load(
        types::I8,
        MemFlagsData::new(),
        cell,
        Offset32::new(std::mem::offset_of!(MemberChainCell, link_count) as i32),
    );
    let link_count = builder.ins().uextend(types::I64, link_count);
    let one = builder.ins().iconst(types::I64, 1);
    let count_is_one = builder.ins().icmp(IntCC::Equal, link_count, one);
    let link0_off = std::mem::offset_of!(MemberChainCell, links) as i32;
    let link0_id = builder.ins().load(
        types::I64,
        MemFlagsData::new(),
        cell,
        Offset32::new(link0_off),
    );
    let link0_gen = builder.ins().load(
        types::I32,
        MemFlagsData::new(),
        cell,
        Offset32::new(link0_off + 8),
    );
    let proto = builder.ins().load(
        types::I64,
        MemFlagsData::new(),
        obj_ptr,
        Offset32::new(std::mem::offset_of!(crux::JsObject, prototype) as i32),
    );
    let has_proto = builder.ins().icmp_imm_u(IntCC::NotEqual, proto, 0);
    builder.ins().brif(has_proto, link1_live, &[], miss, &[]);
    builder.seal_block(link1_live);
    builder.switch_to_block(link1_live);
    let proto_data = builder
        .ins()
        .iadd_imm_s(proto, crux::heap::GCBOX_DATA_OFFSET as i64);
    let live_id1 = builder.ins().load(
        types::I64,
        MemFlagsData::new(),
        proto_data,
        Offset32::new(std::mem::offset_of!(crux::JsObject, id) as i32),
    );
    let live_gen1 = builder.ins().load(
        types::I32,
        MemFlagsData::new(),
        proto_data,
        Offset32::new(std::mem::offset_of!(crux::JsObject, generation) as i32),
    );
    let id1_ok = builder.ins().icmp(IntCC::Equal, live_id1, link0_id);
    let gen1_ok = builder.ins().icmp(IntCC::Equal, live_gen1, link0_gen);
    let link1_ok = builder.ins().band(id1_ok, gen1_ok);
    builder.ins().brif(link1_ok, after1, &[], miss, &[]);
    builder.seal_block(after1);
    builder.switch_to_block(after1);
    builder.ins().brif(count_is_one, value1, &[], links2, &[]);
    builder.seal_block(value1);
    builder.seal_block(links2);
    builder.switch_to_block(value1);
    emit_chain_value_read(
        builder, abi, name_imm, live_id1, live_gen1, value, miss, hit,
    );
    // The second link, for a method found on the prototype of the receiver's
    // prototype (Object.prototype members on an Array).
    builder.switch_to_block(links2);
    let proto2 = builder.ins().load(
        types::I64,
        MemFlagsData::new(),
        proto_data,
        Offset32::new(std::mem::offset_of!(crux::JsObject, prototype) as i32),
    );
    let has_proto2 = builder.ins().icmp_imm_u(IntCC::NotEqual, proto2, 0);
    builder.ins().brif(has_proto2, link2_live, &[], miss, &[]);
    builder.seal_block(link2_live);
    builder.switch_to_block(link2_live);
    let proto2_data = builder
        .ins()
        .iadd_imm_s(proto2, crux::heap::GCBOX_DATA_OFFSET as i64);
    let link1_off = link0_off + std::mem::size_of::<(u64, u32)>() as i32;
    let link1_id = builder.ins().load(
        types::I64,
        MemFlagsData::new(),
        cell,
        Offset32::new(link1_off),
    );
    let link1_gen = builder.ins().load(
        types::I32,
        MemFlagsData::new(),
        cell,
        Offset32::new(link1_off + 8),
    );
    let live_id2 = builder.ins().load(
        types::I64,
        MemFlagsData::new(),
        proto2_data,
        Offset32::new(std::mem::offset_of!(crux::JsObject, id) as i32),
    );
    let live_gen2 = builder.ins().load(
        types::I32,
        MemFlagsData::new(),
        proto2_data,
        Offset32::new(std::mem::offset_of!(crux::JsObject, generation) as i32),
    );
    let id2_ok = builder.ins().icmp(IntCC::Equal, live_id2, link1_id);
    let gen2_ok = builder.ins().icmp(IntCC::Equal, live_gen2, link1_gen);
    let link2_ok = builder.ins().band(id2_ok, gen2_ok);
    builder.ins().brif(link2_ok, value2, &[], miss, &[]);
    builder.seal_block(value2);
    builder.switch_to_block(value2);
    emit_chain_value_read(
        builder, abi, name_imm, live_id2, live_gen2, value, miss, hit,
    );
}

/// The named member read for a non-fused site: the chain probe, then the
/// general `get_member_name` helper.
fn emit_member_chain_read(
    builder: &mut FunctionBuilder,
    helpers: &JitHelpers,
    abi: &Abi,
    object: ClifValue,
    name: crux::AtomId,
) -> Result<ClifValue, Unsupported> {
    let value = builder.declare_var(types::I64);
    let obj_entry = builder.create_block();
    let entry = builder.create_block();
    let slow = builder.create_block();
    let merge = builder.create_block();
    // A primitive string's non-index member resolves on the realm's
    // `%String.prototype%` intrinsic, which is stable for the realm's life
    // (`ToObject` of a string uses the intrinsic, not the reassignable
    // `String.prototype` property). The shared member-value cell, keyed by that
    // prototype's id and validated by its live generation, serves the read
    // with no helper call. `length` is an own virtual property of the string
    // and has its own fast path in the helper, so the lane excludes it.
    if name != crux::string::length_atom() {
        let name_imm = builder.ins().iconst(types::I64, name as i64);
        let str_probe = builder.create_block();
        let is_str = is_string(builder, object);
        let proto_bits = builder.ins().load(
            types::I64,
            MemFlagsData::new(),
            abi.vm,
            Offset32::new(std::mem::offset_of!(JitCallContext, string_prototype_bits) as i32),
        );
        let has_proto = builder.ins().icmp_imm_u(IntCC::NotEqual, proto_bits, 0);
        let gate = builder.ins().band(is_str, has_proto);
        builder.ins().brif(gate, str_probe, &[], obj_entry, &[]);
        builder.seal_block(str_probe);
        builder.switch_to_block(str_probe);
        let (cell_value, ok) = crate::cells::string_proto_cell(builder, abi.vm, name, name_imm);
        builder.def_var(value, cell_value);
        builder.ins().brif(ok, merge, &[], slow, &[]);
        builder.seal_block(obj_entry);
        builder.switch_to_block(obj_entry);
    } else {
        // `s.length` on a String receiver: the narrow string-length helper,
        // which reads the box's length directly. A string's `length` is an own
        // virtual property (no prototype cell), and the general
        // `get_member_name` dispatch is most of a string loop's per-read cost
        // (`s.length` measured ~10.5 ns/iter against a ~2.5 ns `+=`). Any other
        // receiver keeps the general path, so an Array/object `length` still
        // resolves normally.
        if crate::string_length_fast_enabled() {
            let str_len = builder.create_block();
            let is_str = is_string(builder, object);
            builder.ins().brif(is_str, str_len, &[], obj_entry, &[]);
            builder.seal_block(str_len);
            builder.switch_to_block(str_len);
            let len = call_helper(
                builder,
                helpers,
                abi,
                abi.sig_bool,
                Helper::StringLength,
                &[object],
            )?;
            builder.def_var(value, len);
            builder.ins().jump(merge, &[]);
        } else {
            builder.ins().jump(obj_entry, &[]);
        }
        builder.seal_block(obj_entry);
        builder.switch_to_block(obj_entry);
    }
    let obj_ok = crate::cells::is_chain_receiver(builder, object);
    builder.ins().brif(obj_ok, entry, &[], slow, &[]);
    builder.seal_block(entry);
    emit_chain_probe(builder, abi, object, name, entry, merge, slow, value, None);
    builder.seal_block(slow);
    builder.switch_to_block(slow);
    let name_imm = builder.ins().iconst(types::I64, name as i64);
    let resolved = call_helper(
        builder,
        helpers,
        abi,
        abi.sig_unary,
        Helper::GetMemberName,
        &[object, name_imm],
    )?;
    builder.def_var(value, resolved);
    builder.ins().jump(merge, &[]);
    builder.seal_block(merge);
    builder.switch_to_block(merge);
    Ok(builder.use_var(value))
}

/// The chain hit's value tail: validate the found link's member value cell
/// (id + name + live generation) and land its value in `value`; a miss jumps
/// to `miss`.
#[allow(clippy::too_many_arguments)]
fn emit_chain_value_read(
    builder: &mut FunctionBuilder,
    abi: &Abi,
    name_imm: ClifValue,
    link_id: ClifValue,
    link_gen: ClifValue,
    value: Variable,
    miss: Block,
    hit: Block,
) {
    let cells = builder.ins().load(
        types::I64,
        MemFlagsData::new(),
        abi.vm,
        Offset32::new(std::mem::offset_of!(JitCallContext, member_value_cells) as i32),
    );
    let index = builder.ins().bxor(link_id, name_imm);
    let index = builder.ins().band_imm_u(index, (MEMBER_CELLS - 1) as i64);
    let bytes = builder
        .ins()
        .imul_imm_s(index, std::mem::size_of::<MemberValueCell>() as i64);
    let cell = builder.ins().iadd(cells, bytes);
    let id = builder.ins().load(
        types::I64,
        MemFlagsData::new(),
        cell,
        Offset32::new(std::mem::offset_of!(MemberValueCell, id) as i32),
    );
    let name_bits = builder.ins().load(
        types::I32,
        MemFlagsData::new(),
        cell,
        Offset32::new(std::mem::offset_of!(MemberValueCell, name) as i32),
    );
    let cell_gen = builder.ins().load(
        types::I32,
        MemFlagsData::new(),
        cell,
        Offset32::new(std::mem::offset_of!(MemberValueCell, generation) as i32),
    );
    let cell_value = builder.ins().load(
        types::I64,
        MemFlagsData::new(),
        cell,
        Offset32::new(std::mem::offset_of!(MemberValueCell, value) as i32),
    );
    let name_bits = builder.ins().uextend(types::I64, name_bits);
    let id_ok = builder.ins().icmp(IntCC::Equal, id, link_id);
    let name_ok = builder.ins().icmp(IntCC::Equal, name_bits, name_imm);
    let gen_ok = builder.ins().icmp(IntCC::Equal, cell_gen, link_gen);
    let ok = builder.ins().band(id_ok, name_ok);
    let ok = builder.ins().band(ok, gen_ok);
    builder.def_var(value, cell_value);
    builder.ins().brif(ok, hit, &[], miss, &[]);
}

/// The opt-tier mirror of `compiler.rs::emit_shape_store_probe`: the current
/// block is a plain-object value-cell miss, so a map-described key is served by
/// the shared `(map id, name)` cells — valid for ANY object count (a map id
/// pins the descriptor layout; a structural change transitions or drops the
/// object off the map). On a match jump to `hit` (the narrow store); on no map
/// or an undescribed key jump to `miss` (the full helper).
fn emit_shape_store_probe(
    builder: &mut FunctionBuilder,
    abi: &Abi,
    object: ClifValue,
    name_imm: ClifValue,
    hit: Block,
    miss: Block,
) {
    let entry = builder.current_block().expect("a current block");
    let obj_ptr = crate::cells::object_data_ptr(builder, object);
    let map_handle = builder.ins().load(
        types::I64,
        MemFlagsData::new(),
        obj_ptr,
        Offset32::new(std::mem::offset_of!(crux::JsObject, map) as i32),
    );
    let map_start = builder.create_block();
    let has_map = builder.ins().icmp_imm_u(IntCC::NotEqual, map_handle, 0);
    builder.ins().brif(has_map, map_start, &[], miss, &[]);
    builder.seal_block(entry);
    builder.switch_to_block(map_start);
    let map_data = builder
        .ins()
        .iadd_imm_s(map_handle, crux::heap::GCBOX_DATA_OFFSET as i64);
    let map_id = builder.ins().load(
        types::I64,
        MemFlagsData::new(),
        map_data,
        Offset32::new(crux::map::MAP_ID_OFFSET as i32),
    );
    let map_cells = builder.ins().load(
        types::I64,
        MemFlagsData::new(),
        abi.vm,
        Offset32::new(std::mem::offset_of!(JitCallContext, member_map_cells) as i32),
    );
    let cell = crate::cells::member_map_cell_addr(builder, map_cells, map_id, name_imm);
    let cell_map_id = builder.ins().load(
        types::I64,
        MemFlagsData::new(),
        cell,
        Offset32::new(std::mem::offset_of!(MemberMapCell, map_id) as i32),
    );
    let cell_name = builder.ins().load(
        types::I32,
        MemFlagsData::new(),
        cell,
        Offset32::new(std::mem::offset_of!(MemberMapCell, name) as i32),
    );
    let map_ok = builder.ins().icmp(IntCC::Equal, cell_map_id, map_id);
    let cell_name = builder.ins().uextend(types::I64, cell_name);
    let name_ok = builder.ins().icmp(IntCC::Equal, cell_name, name_imm);
    let shape_ok = builder.ins().band(map_ok, name_ok);
    builder.ins().brif(shape_ok, hit, &[], miss, &[]);
    builder.seal_block(map_start);
}

/// The optimizing tier's compiled GC safe point — the `opt_lower` twin of
/// `compiler.rs::emit_gc_probe`. Emitted at the top of a loop header: read the
/// heap's allocation counter (its address is in the ctx) and poll
/// `gc_safepoint` once it reaches `ALLOC_BUDGET`, which runs the collection
/// trigger for whatever the budget bought. Collections ride the counter rather
/// than an iteration countdown because a short loop is re-entered with a fresh
/// countdown — a program whose compiled loops each run fewer than the interval's
/// iterations per call would otherwise never poll. Termination keeps its own
/// per-run ticker: a compiled loop is the only check point a host's request can
/// reach, and a non-allocating loop would otherwise never stop. Without any
/// probe a lifted loop allocates without ever collecting, so the young cohort
/// balloons and one enormous collection follows. The block's parameters flow
/// through the poll's continuation (the probe needs none of them; the loop body
/// runs there).
///
/// The tick counter is carried in `tick` (a `Variable`), not re-loaded from the
/// context: a load + store on every iteration is the loop's only memory
/// dependency, and on a pure loop it dominates the body. `lower` seeds the
/// variable in the entry block and [`store_gc_ticks`] writes it back at every
/// exit, so a later loop in the run still starts from where this one stopped
/// and the host-interrupt ticker still advances.
fn emit_gc_probe(
    builder: &mut FunctionBuilder,
    abi: &Abi,
    helpers: &JitHelpers,
    params: &[ClifValue],
    tick: Variable,
) -> Result<Vec<ClifValue>, Unsupported> {
    let counter_off = Offset32::new(std::mem::offset_of!(JitCallContext, alloc_count) as i32);
    let counter = builder
        .ins()
        .load(types::I64, MemFlagsData::new(), abi.vm, counter_off);
    let allocated = builder
        .ins()
        .load(types::I64, MemFlagsData::new(), counter, Offset32::new(0));
    let budget = builder
        .ins()
        .iconst(types::I64, crux::heap::ALLOC_BUDGET as i64);
    let alloc_due = builder
        .ins()
        .icmp(IntCC::UnsignedGreaterThanOrEqual, allocated, budget);
    let ticks = if tick_in_register() {
        builder.use_var(tick)
    } else {
        builder
            .ins()
            .load(types::I64, MemFlagsData::new(), abi.vm, tick_off())
    };
    let next = builder.ins().iadd_imm_s(ticks, -1);
    if tick_in_register() {
        builder.def_var(tick, next);
    } else {
        builder
            .ins()
            .store(MemFlagsData::new(), next, abi.vm, tick_off());
    }
    let ticks_due = builder.ins().icmp_imm_u(IntCC::Equal, next, 0);
    let poll = builder.create_block();
    let ticks_check = builder.create_block();
    let cont = builder.create_block();
    // `cont`'s parameters mirror the loop header's, representation included
    // (an `Int` parameter stays an i32 register across the probe).
    let param_types: Vec<cranelift_codegen::ir::Type> = params
        .iter()
        .map(|&p| builder.func.dfg.value_type(p))
        .collect();
    for ty in param_types {
        builder.append_block_param(cont, ty);
    }
    let args: Vec<BlockArg> = params.iter().map(|&p| p.into()).collect();
    // Two branches, not one `bor` of two compares: materializing the conjunction
    // costs `setae`/`sete`/`or`/`test` on the head of every loop, and on a pure
    // loop that is most of the probe.
    if split_probe() {
        builder.ins().brif(alloc_due, poll, &[], ticks_check, &[]);
        builder.switch_to_block(ticks_check);
        builder.ins().brif(ticks_due, poll, &[], cont, &args);
        builder.seal_block(ticks_check);
    } else {
        let due = builder.ins().bor(alloc_due, ticks_due);
        builder.ins().brif(due, poll, &[], cont, &args);
    }
    builder.switch_to_block(poll);
    let interval = builder
        .ins()
        .iconst(types::I64, JIT_GC_PROBE_INTERVAL as i64);
    builder
        .ins()
        .store(MemFlagsData::new(), interval, abi.vm, tick_off());
    builder.def_var(tick, interval);
    let _ = call_helper(builder, helpers, abi, abi.sig_tdz, Helper::GcSafepoint, &[])?;
    builder.ins().jump(cont, &args);
    builder.seal_block(poll);
    builder.switch_to_block(cont);
    builder.seal_block(cont);
    Ok(builder.block_params(cont).to_vec())
}

/// The context offset of the loop tick counter.
fn tick_off() -> Offset32 {
    Offset32::new(std::mem::offset_of!(JitCallContext, gc_ticks) as i32)
}

/// Whether the probe's two conditions branch separately instead of being
/// combined with `bor` (`SLAG_SPLIT_PROBE=0` restores the combined form).
fn split_probe() -> bool {
    use std::sync::OnceLock;
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        std::env::var("SLAG_SPLIT_PROBE")
            .map(|value| value != "0")
            .unwrap_or(true)
    })
}

/// Whether the loop tick counter is carried in a CLIF variable instead of
/// being loaded and stored in the context on every back edge. `SLAG_TICK_REG=0`
/// restores the memory form — the same-binary seam for the measurement, and
/// with it off the exit write-back is skipped too (the memory form already
/// stored the decremented value).
fn tick_in_register() -> bool {
    use std::sync::OnceLock;
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        std::env::var("SLAG_TICK_REG")
            .map(|value| value != "0")
            .unwrap_or(true)
    })
}

/// Write the loop tick counter back to the context. Every body exit must do
/// this: the next loop (or the next run's resumed body) seeds its variable from
/// the context value, and the counter is what bounds a non-allocating loop so a
/// host interrupt can land.
fn store_gc_ticks(builder: &mut FunctionBuilder, abi: &Abi, tick: Variable, off: Offset32) {
    if !tick_in_register() {
        return;
    }
    let t = builder.use_var(tick);
    builder.ins().store(MemFlagsData::new(), t, abi.vm, off);
}

fn call_helper(
    builder: &mut FunctionBuilder,
    helpers: &JitHelpers,
    abi: &Abi,
    sig: SigRef,
    helper: Helper,
    args: &[ClifValue],
) -> Result<ClifValue, Unsupported> {
    let f = helpers
        .get(helper)
        .ok_or(Unsupported::Helper(helper.name()))?;
    // Temporary instrumentation (`JIT_HELPER_STATS`), the opt-tier twin of
    // `compiler.rs::emit_raw_call`'s counter: one inline increment per helper
    // call, indexed by the helper's discriminant into `JIT_HELPER_COUNTS`,
    // emitted only when the env var is set at compile time so a default build
    // is byte-for-byte unchanged. This is the only funnel for the opt tier's
    // helper calls, so the census covers it (`JIT_DUMP_HELPER_STATS` and the
    // CLI's `run_corpus` histogram print it like the per-step path's).
    if helper_stats() {
        debug_assert!((helper as usize) < HELPER_COUNT);
        let base = builder
            .ins()
            .iconst(types::I64, JIT_HELPER_COUNTS.base() as i64);
        let off = Offset32::new(((helper as usize) * 8) as i32);
        let count = builder
            .ins()
            .load(types::I64, MemFlagsData::new(), base, off);
        let next = builder.ins().iadd_imm_u(count, 1);
        builder.ins().store(MemFlagsData::new(), next, base, off);
    }
    let callee = builder.ins().iconst(types::I64, f as i64);
    let mut all = Vec::with_capacity(args.len() + 1);
    all.push(abi.vm);
    all.extend_from_slice(args);
    debug_assert_eq!(
        builder.func.dfg.signatures[sig].params.len(),
        all.len(),
        "helper {} is called with {} arguments but its signature takes {}",
        helper.name(),
        all.len(),
        builder.func.dfg.signatures[sig].params.len(),
    );
    let call = builder.ins().call_indirect(sig, callee, &all);
    let result = builder.func.dfg.inst_results(call)[0];

    let pending = builder
        .ins()
        .load(types::I8, MemFlagsData::new(), abi.vm, Offset32::new(0));
    let ok = builder.ins().icmp_imm_u(IntCC::Equal, pending, 0);
    let cont = builder.create_block();
    let err = builder.create_block();
    builder.ins().brif(ok, cont, &[], err, &[]);
    builder.switch_to_block(err);
    emit_error_exit(builder, abi);
    builder.seal_block(err);
    builder.switch_to_block(cont);
    // A helper that can re-enter the interpreter may disturb the Vm state the
    // leaf-call probe's cached verdicts assume stable.
    if helper.disturbs_leaf_eligibility() {
        bump_leaf_epoch(builder, abi.vm);
    }
    Ok(result)
}

/// Whether the temporary helper-call instrument (`JIT_HELPER_STATS`) is on,
/// read once per process (the env is set before any compile).
fn helper_stats() -> bool {
    use std::sync::OnceLock;
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var("JIT_HELPER_STATS").is_ok())
}

/// The byte offset of a `LeafInlineInfo` field inside a `LeafCallRecord`
/// (Cranelift has no `offset_of!`, so the compiled code loads the fields at
/// these fixed offsets). Mirrors `crate::compiler::leaf_inline_offset`.
fn leaf_inline_offset(field: usize) -> usize {
    std::mem::offset_of!(LeafCallRecord, leaf_inline) + field
}

/// The byte offset of a `CertifiedInlineInfo` field inside a `LeafCallRecord`.
fn certified_offset(field: usize) -> usize {
    std::mem::offset_of!(LeafCallRecord, certified) + field
}

/// The direct-mapped record slot for `callee` — the same hash the runtime's
/// `leaf_record_slot` uses, so the compiled site and the helpers agree.
fn emit_leaf_record_slot(builder: &mut FunctionBuilder, site: ClifValue) -> ClifValue {
    let k = builder
        .ins()
        .iconst(types::I64, 0x9E37_79B9_7F4A_7C15u64 as i64);
    let mixed = builder.ins().imul(site, k);
    builder
        .ins()
        .ushr_imm_u(mixed, LEAF_CALL_RECORD_SHIFT as i64)
}

/// Re-validate that the leaf-eligibility state is AT REST — the `Vm` stacks the
/// probe's verdicts assume empty and the realm count — so a stale-epoch record
/// can be re-stamped instead of re-probed. Ports the per-step
/// `emit_leaf_state_at_rest`.
fn emit_leaf_state_at_rest(
    builder: &mut FunctionBuilder,
    abi: &Abi,
    include_env: bool,
) -> ClifValue {
    let vm = builder.ins().load(
        types::I64,
        MemFlagsData::new(),
        abi.vm,
        Offset32::new(std::mem::offset_of!(JitCallContext, vm) as i32),
    );
    let mut ok = builder.ins().iconst(types::I64, 1);
    for offset in [
        VM_TRY_STACK_LEN_OFFSET,
        VM_PENDING_LEN_OFFSET,
        VM_FOR_OF_STACK_LEN_OFFSET,
        VM_FOR_OF_BOUNDARIES_LEN_OFFSET,
        VM_FOR_IN_STACK_LEN_OFFSET,
        VM_ASYNC_FOR_OF_STACK_LEN_OFFSET,
        VM_DESTRUCTURE_STACK_LEN_OFFSET,
    ] {
        let len = builder.ins().load(
            types::I64,
            MemFlagsData::new(),
            vm,
            Offset32::new(offset as i32),
        );
        let empty = builder.ins().icmp_imm_u(IntCC::Equal, len, 0);
        let empty_64 = builder.ins().uextend(types::I64, empty);
        ok = builder.ins().band(ok, empty_64);
    }
    let agent = builder.ins().load(
        types::I64,
        MemFlagsData::new(),
        abi.vm,
        Offset32::new(std::mem::offset_of!(JitCallContext, agent) as i32),
    );
    let realm = builder.ins().load(
        types::I64,
        MemFlagsData::new(),
        agent,
        Offset32::new(AGENT_REALM_COUNT_OFFSET as i32),
    );
    let realm_ok = builder.ins().icmp_imm_u(IntCC::Equal, realm, 1);
    let realm_ok_64 = builder.ins().uextend(types::I64, realm_ok);
    let ok = builder.ins().band(ok, realm_ok_64);
    if !include_env {
        return ok;
    }
    // The body's own environment only: a per-iteration or nested env makes the
    // in-frame lane's assumption (the probe's env base) untrue.
    let env_len = builder.ins().load(
        types::I64,
        MemFlagsData::new(),
        vm,
        Offset32::new(VM_ENV_STACK_LEN_OFFSET as i32),
    );
    let env_ok = builder.ins().icmp_imm_u(IntCC::Equal, env_len, 1);
    let env_ok_64 = builder.ins().uextend(types::I64, env_ok);
    builder.ins().band(ok, env_ok_64)
}

/// The certified lane's precondition: every Vm stack clear and one realm, but
/// NOT the environment depth (a nested run swaps the env itself). See
/// `emit_leaf_state_at_rest` for the in-frame lane's stricter form.
fn emit_leaf_cert_ready(builder: &mut FunctionBuilder, abi: &Abi) -> ClifValue {
    emit_leaf_state_at_rest(builder, abi, false)
}

/// The room check for the aliased in-frame carve: the argument region plus the
/// leaf's working area must fit below the caller's `buf_end` (re-checked because
/// the base can differ across visits). Ports the per-step `room` check.
fn emit_leaf_room_check(
    builder: &mut FunctionBuilder,
    abi: &Abi,
    args_ptr: ClifValue,
    argc: ClifValue,
    stack_usage: ClifValue,
) -> ClifValue {
    let buf_end = builder.ins().load(
        types::I64,
        MemFlagsData::new(),
        abi.vm,
        Offset32::new(std::mem::offset_of!(JitCallContext, buf_end) as i32),
    );
    let argc_bytes = builder.ins().imul_imm_s(argc, 8);
    let args_top = builder.ins().iadd(args_ptr, argc_bytes);
    let stack_bytes = builder.ins().imul_imm_s(stack_usage, 8);
    let top_needed = builder.ins().iadd(args_top, stack_bytes);
    builder
        .ins()
        .icmp(IntCC::UnsignedLessThanOrEqual, top_needed, buf_end)
}

/// The in-frame leaf tail: call `entry(frame_ptr, stack_ptr, ctx)` and land the
/// result through [`emit_leaf_result_tail`]. Ports the per-step
/// `emit_leaf_call_tail`.
/// The env lane's machine-code fast path: the `body_context`/`lexical_env` swap
/// `leaf_call_env` performs, emitted around a direct call to the leaf's entry.
/// The machine code can only do this itself for an ALIASED frame (the frame IS
/// the argument region, so there is nothing to fill); every other shape branches
/// to `slow`, the helper path. The two interpreter stack lengths are restored
/// shrink-only, matching the helper's truncates, and the swap is undone before
/// the pending check so a throwing leaf leaves the caller's environment in
/// place. The mirror of the per-step `emit_env_leaf_fast`.
///
/// `env` is the LIVE callee's [[Environment]] (`cells::callee_environment`), not
/// the record's: a per-iteration closure is a fresh box each call, so the
/// environment the record captured belongs to an earlier closure of the same
/// body site.
#[allow(clippy::too_many_arguments)]
fn emit_env_leaf_fast(
    builder: &mut FunctionBuilder,
    abi: &Abi,
    cache: ClifValue,
    entry: ClifValue,
    env: ClifValue,
    args_ptr: ClifValue,
    argc: ClifValue,
    value: Variable,
    merge: Block,
    slow: Block,
) {
    let vm_ptr = builder.ins().load(
        types::I64,
        MemFlagsData::new(),
        abi.vm,
        Offset32::new(std::mem::offset_of!(JitCallContext, vm) as i32),
    );
    let load = |builder: &mut FunctionBuilder, field: usize, ty: cranelift_codegen::ir::Type| {
        builder.ins().load(
            ty,
            MemFlagsData::new(),
            cache,
            Offset32::new(leaf_inline_offset(field) as i32),
        )
    };
    let frame_size = load(
        builder,
        std::mem::offset_of!(LeafInlineInfo, frame_size),
        types::I32,
    );
    let arity = load(
        builder,
        std::mem::offset_of!(LeafInlineInfo, arity),
        types::I32,
    );
    let stack_usage = load(
        builder,
        std::mem::offset_of!(LeafInlineInfo, stack_usage),
        types::I64,
    );
    let needs_env = load(
        builder,
        std::mem::offset_of!(LeafInlineInfo, needs_env),
        types::I32,
    );
    let has_env = builder.ins().icmp_imm_u(IntCC::NotEqual, env, 0);
    let has_vm = builder.ins().icmp_imm_u(IntCC::NotEqual, vm_ptr, 0);
    let frame_size_64 = builder.ins().uextend(types::I64, frame_size);
    let fs_eq_ar = builder.ins().icmp(IntCC::Equal, frame_size, arity);
    let argc_ge = builder
        .ins()
        .icmp(IntCC::UnsignedLessThanOrEqual, frame_size_64, argc);
    let aliased = builder.ins().band(fs_eq_ar, argc_ge);
    let buf_end = builder.ins().load(
        types::I64,
        MemFlagsData::new(),
        abi.vm,
        Offset32::new(std::mem::offset_of!(JitCallContext, buf_end) as i32),
    );
    let argc_bytes = builder.ins().imul_imm_s(argc, 8);
    let args_top = builder.ins().iadd(args_ptr, argc_bytes);
    let stack_bytes = builder.ins().imul_imm_s(stack_usage, 8);
    let top_needed = builder.ins().iadd(args_top, stack_bytes);
    let fits = builder
        .ins()
        .icmp(IntCC::UnsignedLessThanOrEqual, top_needed, buf_end);
    let ok = builder.ins().band(has_env, has_vm);
    let ok = builder.ins().band(ok, aliased);
    let ok = builder.ins().band(ok, fits);
    let fast = builder.create_block();
    builder.ins().brif(ok, fast, &[], slow, &[]);
    builder.switch_to_block(fast);
    let act = act_ptr(builder, abi.vm);
    let saved_body = load_act(builder, act, ACT_BODY_CONTEXT_OFFSET);
    let saved_lex = load_act(builder, act, ACT_LEXICAL_ENV_OFFSET);
    let saved_stack = builder.ins().load(
        types::I64,
        MemFlagsData::new(),
        vm_ptr,
        Offset32::new(VM_STACK_LEN_OFFSET as i32),
    );
    let saved_index = builder.ins().load(
        types::I64,
        MemFlagsData::new(),
        vm_ptr,
        Offset32::new(VM_ARRAY_INDEX_STACK_LEN_OFFSET as i32),
    );
    let needs_env = builder.ins().icmp_imm_u(IntCC::NotEqual, needs_env, 0);
    let new_lex = builder.ins().select(needs_env, env, saved_lex);
    store_act(builder, act, ACT_BODY_CONTEXT_OFFSET, env);
    store_act(builder, act, ACT_LEXICAL_ENV_OFFSET, new_lex);
    let frame_bytes = builder.ins().imul_imm_s(frame_size_64, 8);
    let stack_ptr = builder.ins().iadd(args_ptr, frame_bytes);
    let inst = builder
        .ins()
        .call_indirect(abi.sig_entry, entry, &[args_ptr, stack_ptr, abi.vm]);
    let result = builder.func.dfg.inst_results(inst)[0];
    store_act(builder, act, ACT_BODY_CONTEXT_OFFSET, saved_body);
    store_act(builder, act, ACT_LEXICAL_ENV_OFFSET, saved_lex);
    restore_stack_len(builder, vm_ptr, VM_STACK_LEN_OFFSET, saved_stack);
    restore_stack_len(
        builder,
        vm_ptr,
        VM_ARRAY_INDEX_STACK_LEN_OFFSET,
        saved_index,
    );
    emit_leaf_result_tail(builder, abi, result, value, merge);
}

/// Truncate one of the interpreter stacks back to `saved` (shrink-only).
fn restore_stack_len(
    builder: &mut FunctionBuilder,
    vm_ptr: ClifValue,
    offset: usize,
    saved: ClifValue,
) {
    let current = builder.ins().load(
        types::I64,
        MemFlagsData::new(),
        vm_ptr,
        Offset32::new(offset as i32),
    );
    let shrink = builder.ins().icmp(IntCC::UnsignedLessThan, saved, current);
    let out = builder.ins().select(shrink, saved, current);
    builder.ins().store(
        MemFlagsData::new(),
        out,
        vm_ptr,
        Offset32::new(offset as i32),
    );
}

fn emit_leaf_call_tail(
    builder: &mut FunctionBuilder,
    abi: &Abi,
    entry: ClifValue,
    frame_ptr: ClifValue,
    stack_ptr: ClifValue,
    value: Variable,
    merge: Block,
) {
    let inst = builder
        .ins()
        .call_indirect(abi.sig_entry, entry, &[frame_ptr, stack_ptr, abi.vm]);
    let result = builder.func.dfg.inst_results(inst)[0];
    emit_leaf_result_tail(builder, abi, result, value, merge);
}

/// Land a leaf call's result: check the pending byte (a throwing leaf slow path
/// bails the whole body), then bind the result to `value` and jump to `merge`.
/// The opt IR has no sp to restore, so this is the per-step result tail minus
/// the push.
fn emit_leaf_result_tail(
    builder: &mut FunctionBuilder,
    abi: &Abi,
    result: ClifValue,
    value: Variable,
    merge: Block,
) {
    let pending = builder
        .ins()
        .load(types::I8, MemFlagsData::new(), abi.vm, Offset32::new(0));
    let ok = builder.ins().icmp_imm_u(IntCC::Equal, pending, 0);
    let cont = builder.create_block();
    let err = builder.create_block();
    builder.ins().brif(ok, cont, &[], err, &[]);
    builder.switch_to_block(err);
    emit_error_exit(builder, abi);
    builder.switch_to_block(cont);
    builder.def_var(value, result);
    builder.ins().jump(merge, &[]);
}

/// The opt-tier call (`.notes/archive/perf/optimizing-tier-impl.md` §6 G): reproduce the
/// per-step leaf-call lane — the record-reuse gate, the probe/restamp miss
/// split, the in-frame/aliased/fill/env lanes and the certified lane — with
/// `call_slow` as the universal fallback, so a lifted call-heavy body inlines
/// a certified leaf callee exactly like the per-step path instead of always
/// paying `call_slow`. The opt IR has no push stack, so the arguments are the
/// caller's working-region base (`args_ptr`) and the leaf frame carves above
/// it; the call yields its result as an SSA value (the pending-byte check then
/// the value — no sp restore).
#[allow(clippy::too_many_arguments)]
fn emit_leaf_call(
    builder: &mut FunctionBuilder,
    helpers: &JitHelpers,
    abi: &Abi,
    callee: ClifValue,
    this: ClifValue,
    args_ptr: ClifValue,
    argc: ClifValue,
    // S7: the call's step index, named to `certified_call` so it can record the
    // site's monomorphism; `u64::MAX` for a fallback the inliner cannot splice
    // (an intrinsic whose identity check missed).
    step: u64,
) -> Result<ClifValue, Unsupported> {
    let value = builder.declare_var(types::I64);
    let slow = builder.create_block();
    // C1: the certified-callee lane a leaf miss is first offered. A direct-eval
    // call would skip it, but the opt lift never produces one (direct eval
    // takes the vector form), so it is always present.
    let cert = builder.create_block();
    let merge = builder.create_block();
    let probe_block = builder.create_block();
    // The env lane is also entered from the stale-epoch route below (a
    // per-iteration closure's loop keeps an env open), so it is declared here.
    let env_lane = builder.create_block();

    // G21: a call whose callee IS the running closure skips the probe
    // machinery and takes `call_slow`'s compiled self-call path. The identity
    // is the full 64 NaN-box bits; `current_function` is 0 outside a function
    // body, which no real callee equals.
    let leaf = builder.create_block();
    let cf = builder.ins().load(
        types::I64,
        MemFlagsData::new(),
        abi.vm,
        Offset32::new(std::mem::offset_of!(JitCallContext, current_function) as i32),
    );
    let is_self = builder.ins().icmp(IntCC::Equal, callee, cf);
    let non_null = builder.ins().icmp_imm_u(IntCC::NotEqual, cf, 0);
    let gate = builder.ins().band(is_self, non_null);
    builder.ins().brif(gate, slow, &[], leaf, &[]);
    builder.switch_to_block(leaf);

    let site = crate::cells::callee_body_site(builder, callee);
    let slot = emit_leaf_record_slot(builder, site);
    let slot_bytes = builder
        .ins()
        .imul_imm_s(slot, std::mem::size_of::<LeafCallRecord>() as i64);
    let records_base = builder.ins().load(
        types::I64,
        MemFlagsData::new(),
        abi.vm,
        Offset32::new(std::mem::offset_of!(JitCallContext, leaf_records) as i32),
    );
    let cache = builder.ins().iadd(records_base, slot_bytes);
    // The record-reuse gate: the code generation, the leaf-eligibility epoch,
    // and the live callee's exact NaN-box identity all match the record.
    let code_gen = builder.ins().load(
        types::I32,
        MemFlagsData::new(),
        abi.vm,
        Offset32::new(std::mem::offset_of!(JitCallContext, leaf_gen) as i32),
    );
    let cached_gen = builder.ins().load(
        types::I32,
        MemFlagsData::new(),
        cache,
        Offset32::new(std::mem::offset_of!(LeafCallRecord, code_gen) as i32),
    );
    let gen_ok = builder.ins().icmp(IntCC::Equal, code_gen, cached_gen);
    let epoch = builder.ins().load(
        types::I32,
        MemFlagsData::new(),
        abi.vm,
        Offset32::new(std::mem::offset_of!(JitCallContext, leaf_epoch) as i32),
    );
    let cached_epoch = builder.ins().load(
        types::I32,
        MemFlagsData::new(),
        cache,
        Offset32::new(std::mem::offset_of!(LeafCallRecord, epoch) as i32),
    );
    let epoch_ok = builder.ins().icmp(IntCC::Equal, epoch, cached_epoch);
    let cached_site = builder.ins().load(
        types::I64,
        MemFlagsData::new(),
        cache,
        Offset32::new(std::mem::offset_of!(LeafCallRecord, body_site) as i32),
    );
    let site_ok = builder.ins().icmp(IntCC::Equal, site, cached_site);
    let stable = builder.ins().band(site_ok, gen_ok);
    let hit = builder.ins().band(stable, epoch_ok);
    let cached_entry = builder.ins().load(
        types::I64,
        MemFlagsData::new(),
        cache,
        Offset32::new(leaf_inline_offset(std::mem::offset_of!(LeafInlineInfo, entry)) as i32),
    );
    let hit_block = builder.create_block();
    let stable_check = builder.create_block();
    let stale_block = builder.create_block();
    builder.ins().brif(hit, hit_block, &[], stable_check, &[]);
    // A miss is either a different site/callee (probe) or a stale epoch. If the
    // eligibility state is still at rest, the cached verdict is still valid:
    // re-stamp the epoch and reuse it rather than re-probing every iteration.
    builder.switch_to_block(stable_check);
    builder
        .ins()
        .brif(stable, stale_block, &[], probe_block, &[]);
    builder.switch_to_block(stale_block);
    let state_ok = emit_leaf_state_at_rest(builder, abi, true);
    let restamp = builder.create_block();
    // Not at rest. The in-frame and env lanes need the probe's at-rest
    // assumptions, but the CERTIFIED lane re-validates per call and needs only
    // the Vm stacks clear: a pending error from its nested run is attributed
    // through the caller's try/boundary stacks, which is why this route is
    // gated on `cert_ready` rather than on the env depth alone. A capturing
    // per-iteration closure lands exactly here — its loop keeps a per-iteration
    // environment open, so `state_at_rest` can never hold, while `cert_ready`
    // can.
    let cert_route = builder.create_block();
    builder.ins().brif(state_ok, restamp, &[], cert_route, &[]);
    builder.switch_to_block(cert_route);
    let cert_ready = emit_leaf_cert_ready(builder, abi);
    // The env lane does not need the at-rest environment: it swaps
    // `body_context`/`lexical_env` itself and restores them around the direct
    // call, so a per-iteration closure (a fresh box at this site, whose live
    // environment the lane loads from the callee) takes machine code here
    // instead of the certified helper. Every other shape, and every state with
    // a Vm stack live, keeps the certified route.
    let retry = builder.create_block();
    builder.ins().brif(cert_ready, retry, &[], probe_block, &[]);
    builder.switch_to_block(retry);
    let retry_env = builder.ins().load(
        types::I32,
        MemFlagsData::new(),
        cache,
        Offset32::new(leaf_inline_offset(std::mem::offset_of!(LeafInlineInfo, uses_env)) as i32),
    );
    let retry_env = builder.ins().icmp_imm_u(IntCC::NotEqual, retry_env, 0);
    let retry_entry = builder.ins().icmp_imm_u(IntCC::NotEqual, cached_entry, 0);
    let retry_ok = builder.ins().band(retry_env, retry_entry);
    builder.ins().brif(retry_ok, env_lane, &[], cert, &[]);
    builder.seal_block(cert_route);
    builder.seal_block(retry);
    builder.switch_to_block(restamp);
    builder.ins().store(
        MemFlagsData::new(),
        epoch,
        cache,
        Offset32::new(std::mem::offset_of!(LeafCallRecord, epoch) as i32),
    );
    builder.ins().jump(hit_block, &[]);

    // A cache hit. The record is keyed by the callee's BODY SITE, not its
    // identity: a per-iteration closure is a fresh box each iteration, and
    // everything the lanes read (entry, frame shape, `uses_env`/`needs_env`)
    // is body-static. The one per-closure value, the environment, is loaded
    // from the live callee. So a body-only hit takes the same lanes as an
    // identity hit.
    builder.switch_to_block(hit_block);
    let lane = builder.create_block();
    builder.ins().jump(lane, &[]);
    builder.seal_block(hit_block);
    builder.switch_to_block(lane);
    // A cached zero entry is a stable rejection on BOTH lanes: an env leaf the
    // probe declined (a frame wider than the record's TDZ mask, or a body that
    // builds its own capture context) records `uses_env` with entry 0, so the
    // split below must never call it directly.
    let entry_zero = builder.ins().icmp_imm_u(IntCC::Equal, cached_entry, 0);
    let live = builder.create_block();
    builder.ins().brif(entry_zero, cert, &[], live, &[]);
    builder.switch_to_block(live);
    let uses_env = builder.ins().load(
        types::I32,
        MemFlagsData::new(),
        cache,
        Offset32::new(leaf_inline_offset(std::mem::offset_of!(LeafInlineInfo, uses_env)) as i32),
    );
    let env_ok = builder.ins().icmp_imm_u(IntCC::NotEqual, uses_env, 0);
    let fast = builder.create_block();
    builder.ins().brif(env_ok, env_lane, &[], fast, &[]);

    // The in-frame hit: an ALIASED frame (the leaf's frame IS the argument
    // region) is called directly behind the room check; any other frame is
    // rebuilt above the arguments by `leaf_call_fill`.
    builder.switch_to_block(fast);
    let frame_size = builder.ins().load(
        types::I32,
        MemFlagsData::new(),
        cache,
        Offset32::new(leaf_inline_offset(std::mem::offset_of!(LeafInlineInfo, frame_size)) as i32),
    );
    let arity = builder.ins().load(
        types::I32,
        MemFlagsData::new(),
        cache,
        Offset32::new(leaf_inline_offset(std::mem::offset_of!(LeafInlineInfo, arity)) as i32),
    );
    let stack_usage = builder.ins().load(
        types::I64,
        MemFlagsData::new(),
        cache,
        Offset32::new(leaf_inline_offset(std::mem::offset_of!(LeafInlineInfo, stack_usage)) as i32),
    );
    let fs_eq_ar = builder.ins().icmp(IntCC::Equal, frame_size, arity);
    let frame_size_64 = builder.ins().uextend(types::I64, frame_size);
    let argc_ge_fs = builder
        .ins()
        .icmp(IntCC::UnsignedLessThanOrEqual, frame_size_64, argc);
    let aliased = builder.ins().band(fs_eq_ar, argc_ge_fs);
    let room = builder.create_block();
    let not_aliased = builder.create_block();
    builder.ins().brif(aliased, room, &[], not_aliased, &[]);
    builder.switch_to_block(room);
    let fits = emit_leaf_room_check(builder, abi, args_ptr, argc, stack_usage);
    let inline = builder.create_block();
    builder.ins().brif(fits, inline, &[], cert, &[]);
    builder.switch_to_block(inline);
    let frame_bytes = builder.ins().imul_imm_s(frame_size_64, 8);
    let stack_ptr = builder.ins().iadd(args_ptr, frame_bytes);
    emit_leaf_call_tail(
        builder,
        abi,
        cached_entry,
        args_ptr,
        stack_ptr,
        value,
        merge,
    );

    // The non-aliased hit: rebuild the frame from the recorded descriptor
    // (`leaf_call_fill`, no `leaf_lookup`), then call the cached entry above it.
    builder.switch_to_block(not_aliased);
    let fill_ok = builder.ins().load(
        types::I32,
        MemFlagsData::new(),
        cache,
        Offset32::new(leaf_inline_offset(std::mem::offset_of!(LeafInlineInfo, fill_ok)) as i32),
    );
    let fill_ok = builder.ins().icmp_imm_u(IntCC::NotEqual, fill_ok, 0);
    let fill = builder.create_block();
    builder.ins().brif(fill_ok, fill, &[], probe_block, &[]);
    builder.switch_to_block(fill);
    let filled = call_helper(
        builder,
        helpers,
        abi,
        abi.sig_call_slow,
        Helper::LeafCallFill,
        &[callee, this, args_ptr, argc, slot],
    )?;
    let fill_hit = builder.ins().icmp_imm_u(IntCC::NotEqual, filled, 0);
    let inline_filled = builder.create_block();
    builder.ins().brif(fill_hit, inline_filled, &[], cert, &[]);
    builder.switch_to_block(inline_filled);
    let argc_bytes = builder.ins().imul_imm_s(argc, 8);
    let frame_base = builder.ins().iadd(args_ptr, argc_bytes);
    let frame_bytes = builder.ins().imul_imm_s(frame_size_64, 8);
    let stack_ptr = builder.ins().iadd(frame_base, frame_bytes);
    emit_leaf_call_tail(builder, abi, filled, frame_base, stack_ptr, value, merge);

    // The env lane: the machine-code swap around a direct call for an aliased
    // frame (see `emit_env_leaf_fast`), else the helper, which rebuilds the
    // frame and performs the whole call in one round trip.
    builder.switch_to_block(env_lane);
    let env_slow = builder.create_block();
    let env = crate::cells::callee_environment(builder, callee);
    emit_env_leaf_fast(
        builder,
        abi,
        cache,
        cached_entry,
        env,
        args_ptr,
        argc,
        value,
        merge,
        env_slow,
    );
    builder.switch_to_block(env_slow);
    let result = call_helper(
        builder,
        helpers,
        abi,
        abi.sig_call_slow,
        Helper::LeafCallEnv,
        &[callee, this, args_ptr, argc, slot],
    )?;
    // The helper returns `u64::MAX` (no `Value` encoding) to fall back.
    let env_failed = builder.ins().icmp_imm_u(IntCC::Equal, result, -1);
    let env_done = builder.create_block();
    builder.ins().brif(env_failed, cert, &[], env_done, &[]);
    builder.switch_to_block(env_done);
    emit_leaf_result_tail(builder, abi, result, value, merge);

    // The probe: the full validation, lookups and frame fill; it records the
    // cache identity so repeat visits skip it.
    builder.switch_to_block(probe_block);
    let probe = call_helper(
        builder,
        helpers,
        abi,
        abi.sig_call_slow,
        Helper::LeafCallProbe,
        &[callee, this, args_ptr, argc, slot],
    )?;
    let probe_hit = builder.ins().icmp_imm_u(IntCC::NotEqual, probe, 0);
    let inline2 = builder.create_block();
    builder.ins().brif(probe_hit, inline2, &[], cert, &[]);
    builder.switch_to_block(inline2);
    let info = builder.ins().iadd_imm_s(
        cache,
        std::mem::offset_of!(LeafCallRecord, leaf_inline) as i64,
    );
    let frame_size = builder.ins().load(
        types::I32,
        MemFlagsData::new(),
        info,
        Offset32::new(std::mem::offset_of!(LeafInlineInfo, frame_size) as i32),
    );
    let arity = builder.ins().load(
        types::I32,
        MemFlagsData::new(),
        info,
        Offset32::new(std::mem::offset_of!(LeafInlineInfo, arity) as i32),
    );
    let fs_eq_ar = builder.ins().icmp(IntCC::Equal, frame_size, arity);
    let frame_size_64 = builder.ins().uextend(types::I64, frame_size);
    let argc_ge_fs = builder
        .ins()
        .icmp(IntCC::UnsignedLessThanOrEqual, frame_size_64, argc);
    let aliased = builder.ins().band(fs_eq_ar, argc_ge_fs);
    // The probe filled the frame at the argument region (aliased) or just above
    // it (non-aliased, at `args_top`).
    let argc_bytes = builder.ins().imul_imm_s(argc, 8);
    let args_top = builder.ins().iadd(args_ptr, argc_bytes);
    let frame_ptr = builder.ins().select(aliased, args_ptr, args_top);
    let frame_bytes = builder.ins().imul_imm_s(frame_size_64, 8);
    let stack_ptr = builder.ins().iadd(frame_ptr, frame_bytes);
    emit_leaf_call_tail(builder, abi, probe, frame_ptr, stack_ptr, value, merge);

    // C1: the certified-callee lane. It runs only when the record carries a
    // certified verdict (a nonzero entry); the helper re-validates the record
    // identity and returns `u64::MAX` to fall back.
    builder.switch_to_block(cert);
    let cert_entry = builder.ins().load(
        types::I64,
        MemFlagsData::new(),
        cache,
        Offset32::new(certified_offset(std::mem::offset_of!(CertifiedInlineInfo, entry)) as i32),
    );
    let has_cert = builder.ins().icmp_imm_u(IntCC::NotEqual, cert_entry, 0);
    let cert_run = builder.create_block();
    builder.ins().brif(has_cert, cert_run, &[], slow, &[]);
    builder.switch_to_block(cert_run);
    // S7: name the call step for `certified_call`. Only while the inliner is
    // armed; a fallback with no spliceable site writes the sentinel.
    if runtime::feedback::inliner_wanted() {
        let imm = builder.ins().iconst(types::I64, step as i64);
        builder.ins().store(
            MemFlagsData::new(),
            imm,
            abi.vm,
            Offset32::new(runtime::jit::CTX_SPEC_STEP_OFFSET as i32),
        );
    }
    let result = call_helper(
        builder,
        helpers,
        abi,
        abi.sig_call_slow,
        Helper::CertifiedCall,
        &[callee, this, args_ptr, argc, slot],
    )?;
    let fallback = builder.ins().icmp_imm_u(IntCC::Equal, result, -1);
    let cert_done = builder.create_block();
    builder.ins().brif(fallback, slow, &[], cert_done, &[]);
    builder.switch_to_block(cert_done);
    emit_leaf_result_tail(builder, abi, result, value, merge);

    // The slow path: the interpreter's call machinery (unchanged).
    builder.switch_to_block(slow);
    let dir_imm = builder.ins().iconst(types::I64, 0);
    let res = call_helper(
        builder,
        helpers,
        abi,
        abi.sig_call_slow,
        Helper::CallSlow,
        &[callee, this, argc, args_ptr, dir_imm],
    )?;
    builder.def_var(value, res);
    builder.ins().jump(merge, &[]);

    builder.seal_block(merge);
    builder.switch_to_block(merge);
    Ok(builder.use_var(value))
}

/// Convert a CLIF value to the canonical i64 `Value` word a frame or working
/// slot stores: an `Int` (i32) widens to its Number bits, and a raw `Float`
/// (f64) is bitcast and tag-canonicalized. Anything else is already a word.
fn value_word(builder: &mut FunctionBuilder, value: ClifValue) -> ClifValue {
    match builder.func.dfg.value_type(value) {
        types::I32 => int_to_bits(builder, value),
        types::F64 => {
            let bits = builder
                .ins()
                .bitcast(types::I64, MemFlagsData::new(), value);
            canon_double(builder, bits)
        }
        _ => value,
    }
}

/// Where a failed speculation guard resumes the interpreter.
#[derive(Clone, Copy)]
enum GuardResume {
    /// A `Step` body: resume at `step`, optionally continuing a fused
    /// register program at `reg_op + 1` and restoring the loop `counter`.
    Step {
        step: i32,
        reg_op: Option<u32>,
        counter: Option<u32>,
    },
    /// A body lifted from the fixed-width core stream: resume the core
    /// interpreter at core instruction `ip` (`DISPATCH_DEOPT`).
    Core { ip: u32 },
    /// A deliberate transfer to the core interpreter at `ip` (no speculation
    /// failed): returns `DISPATCH_RESUME` and keeps the compiled entry.
    CoreInterp { ip: u32 },
}

/// Emit the shared tail of a speculation guard: branch on `ok`; on failure
/// mirror the live operand stack (`live`, bottom to top) into the working
/// region, point the context and `Activation::ip` at the resume point, and
/// return `DISPATCH_DEOPT`; on success continue in a fresh block. The caller
/// returns its own result from the continuation block.
///
/// The `Activation::ip` write is skipped when the ctx's `vm` pointer is null,
/// matching `emit_completion_store` — the scaffold's bare-ctx test harness runs
/// a guard's deopt with a null `vm`.
#[allow(clippy::too_many_arguments)]
fn emit_guard(
    builder: &mut FunctionBuilder,
    abi: &Abi,
    ok: ClifValue,
    resume: GuardResume,
    live: &[ValueId],
    flushes: &[(u32, ValueId)],
    values: &[Option<ClifValue>],
) -> Result<(), Unsupported> {
    let deopt = builder.create_block();
    let cont = builder.create_block();
    builder.ins().brif(ok, cont, &[], deopt, &[]);
    builder.switch_to_block(deopt);
    // Materialize the promoted frame slots the interpreter will read once it
    // resumes. This is the only place these stores run: a successful guard
    // continues in `cont` without touching the frame or canonicalizing a raw
    // float.
    #[cfg(test)]
    OPT_DEOPT_STORES.with(|count| count.set(count.get() + flushes.len()));
    for &(slot, id) in flushes {
        let value = value_of(values, id)?;
        let word = value_word(builder, value);
        builder.ins().store(
            MemFlagsData::new(),
            word,
            abi.frame,
            Offset32::new((slot as i32) * 8),
        );
    }
    for (i, v) in live.iter().enumerate() {
        let value = value_of(values, *v)?;
        // The mirror is a `Value`-word (`u64`) slot the interpreter resumes
        // from, so an i32 `Int` widens and a raw f64 is canonicalized here —
        // the unbox pass leaves the guard's live tail raw for this cold path.
        let value = value_word(builder, value);
        builder.ins().store(
            MemFlagsData::new(),
            value,
            abi.work,
            Offset32::new((i * 8) as i32),
        );
    }
    let top = builder.ins().iadd_imm_u(abi.work, (live.len() * 8) as i64);
    builder.ins().store(
        MemFlagsData::new(),
        top,
        abi.vm,
        Offset32::new(std::mem::offset_of!(JitCallContext, suspend_sp) as i32),
    );
    let vm = builder.ins().load(
        types::I64,
        MemFlagsData::new(),
        abi.vm,
        Offset32::new(std::mem::offset_of!(JitCallContext, vm) as i32),
    );
    let has_vm = builder.ins().icmp_imm_u(IntCC::NotEqual, vm, 0);
    let store = builder.create_block();
    let ret = builder.create_block();
    builder.ins().brif(has_vm, store, &[], ret, &[]);
    builder.switch_to_block(store);
    let act = act_ptr(builder, abi.vm);
    let (ip, reg_op, counter, sentinel_kind) = match resume {
        GuardResume::Step {
            step,
            reg_op,
            counter,
        } => (step as i64, reg_op, counter, false),
        GuardResume::Core { ip } => (ip as i64, None, None, false),
        GuardResume::CoreInterp { ip } => (ip as i64, None, None, true),
    };
    let ip = builder.ins().iconst(types::I64, ip);
    store_act(builder, act, ACT_IP_OFFSET, ip);
    // A guard inside a fused register body also names the op to resume the
    // body's program at (`op + 1`, 0 = none). `run_jit_body` transfers it to
    // `Vm::reg_resume`; the interpreter's `RunRegBody` handler then pops the
    // mirrored accumulator and continues from that op.
    if let Some(op) = reg_op {
        let resume = builder.ins().iconst(types::I64, (op as i64) + 1);
        builder.ins().store(
            MemFlagsData::new(),
            resume,
            abi.vm,
            Offset32::new(std::mem::offset_of!(JitCallContext, reg_resume) as i32),
        );
    }
    // A counter loop keeps its induction variable in a register, so the field
    // the interpreter's `fast_loop_inc`/`fast_loop_test` read was never written
    // during the run. The value is live at the guard (mem2reg flushed its frame
    // slot, and the slot is the counter when promotion is off), so copy it into
    // the field — a counter is a Number, whose `Value` bits are its f64.
    if let Some(slot) = counter {
        let count = builder.ins().load(
            types::I64,
            MemFlagsData::new(),
            abi.frame,
            Offset32::new((slot as i32) * 8),
        );
        store_act(builder, act, ACT_LOOP_COUNTER_OFFSET, count);
    }
    builder.ins().jump(ret, &[]);
    builder.seal_block(store);
    builder.switch_to_block(ret);
    let sentinel_bits = if sentinel_kind {
        DISPATCH_RESUME
    } else {
        DISPATCH_DEOPT
    };
    let sentinel = builder.ins().iconst(types::I64, sentinel_bits as i64);
    builder.ins().return_(&[sentinel]);
    builder.seal_block(ret);
    builder.seal_block(deopt);
    builder.switch_to_block(cont);
    builder.seal_block(cont);
    Ok(())
}

/// Write the interpreter's completion register (`Vm::completion` plus
/// `completion_is_empty`) from lowered code, mirroring the per-step lowerer's
/// `emit_completion_store`. The `Vm` pointer is loaded from the ctx here (not
/// hoisted) so the entry block stays pristine — the I2a lowerer re-switches to
/// it, and Cranelift requires a re-switched block to be untouched. The write is
/// skipped when the ctx's `vm` pointer is null — the scaffold's bare-ctx test
/// harness (which never dereferences it) calls the compiled code with a null
/// `vm`.
/// Normalize the statement-completion register (`Op::CompletionNormalize`):
/// an empty register becomes `undefined` marked non-empty; a non-empty one is
/// left alone. Skipped when the context's `vm` is null (bare test harnesses).
fn emit_completion_normalize(builder: &mut FunctionBuilder, ctx: ClifValue) {
    let vm = builder.ins().load(
        types::I64,
        MemFlagsData::new(),
        ctx,
        Offset32::new(std::mem::offset_of!(JitCallContext, vm) as i32),
    );
    let has_vm = builder.ins().icmp_imm_u(IntCC::NotEqual, vm, 0);
    let norm = builder.create_block();
    let skip = builder.create_block();
    builder.ins().brif(has_vm, norm, &[], skip, &[]);
    builder.seal_block(norm);
    builder.switch_to_block(norm);
    let act = act_ptr(builder, ctx);
    let empty = builder.ins().load(
        types::I8,
        MemFlagsData::new(),
        act,
        Offset32::new(ACT_COMPLETION_IS_EMPTY_OFFSET as i32),
    );
    let is_empty = builder.ins().icmp_imm_u(IntCC::NotEqual, empty, 0);
    let set = builder.create_block();
    let done = builder.create_block();
    builder.ins().brif(is_empty, set, &[], done, &[]);
    builder.seal_block(set);
    builder.switch_to_block(set);
    let undefined = builder
        .ins()
        .iconst(types::I64, JsValue::Undefined.bits() as i64);
    store_act(builder, act, ACT_COMPLETION_OFFSET, undefined);
    let zero = builder.ins().iconst(types::I8, 0);
    store_act(builder, act, ACT_COMPLETION_IS_EMPTY_OFFSET, zero);
    builder.ins().jump(done, &[]);
    builder.seal_block(done);
    builder.switch_to_block(done);
    builder.ins().jump(skip, &[]);
    builder.seal_block(skip);
    builder.switch_to_block(skip);
}

fn emit_completion_store(
    builder: &mut FunctionBuilder,
    ctx: ClifValue,
    value: ClifValue,
    is_empty: bool,
) {
    let vm = builder.ins().load(
        types::I64,
        MemFlagsData::new(),
        ctx,
        Offset32::new(std::mem::offset_of!(JitCallContext, vm) as i32),
    );
    let has_vm = builder.ins().icmp_imm_u(IntCC::NotEqual, vm, 0);
    let store = builder.create_block();
    let skip = builder.create_block();
    builder.ins().brif(has_vm, store, &[], skip, &[]);
    builder.switch_to_block(store);
    let act = act_ptr(builder, ctx);
    store_act(builder, act, ACT_COMPLETION_OFFSET, value);
    let empty = builder.ins().iconst(types::I8, is_empty as i64);
    store_act(builder, act, ACT_COMPLETION_IS_EMPTY_OFFSET, empty);
    builder.ins().jump(skip, &[]);
    builder.seal_block(store);
    builder.switch_to_block(skip);
    builder.seal_block(skip);
}

/// Inline strict equality for every shape a tag check can decide. Two equal
/// bit patterns are equal unless they are a Number NaN; a Number pair compares
/// as f64 (so `+0 === -0` and `NaN !== NaN` follow the spec); every other
/// unequal-bit pair is unequal, because only Strings, Symbols and BigInts
/// compare by content and those fall to the helper. `lhs`/`rhs` are tagged
/// Value bits.
fn emit_strict_eq(
    builder: &mut FunctionBuilder,
    helpers: &JitHelpers,
    abi: &Abi,
    lhs: ClifValue,
    rhs: ClifValue,
) -> Result<ClifValue, Unsupported> {
    let value = builder.declare_var(types::I64);
    let fast = builder.create_block();
    let slow = builder.create_block();
    let merge = builder.create_block();
    let same = builder.ins().icmp(IntCC::Equal, lhs, rhs);
    let lf = value_as_f64(builder, lhs);
    let rf = value_as_f64(builder, rhs);
    // A tagged value's bits also decode as a NaN, so the NaN test is gated on
    // the double tag: `undefined === undefined` must not read as unequal.
    let l_dbl_bits = builder.ins().band_imm_u(lhs, crux::TAG_MASK as i64);
    let r_dbl_bits = builder.ins().band_imm_u(rhs, crux::TAG_MASK as i64);
    let l_dbl = builder
        .ins()
        .icmp_imm_u(IntCC::NotEqual, l_dbl_bits, crux::TAG_PREFIX as i64);
    let r_dbl = builder
        .ins()
        .icmp_imm_u(IntCC::NotEqual, r_dbl_bits, crux::TAG_PREFIX as i64);
    let l_nan = builder.ins().fcmp(FloatCC::Unordered, lf, lf);
    let l_nan = builder.ins().band(l_nan, l_dbl);
    // Comparison results are i8 0/1, so a negation is `bxor 1` (`bnot`
    // would answer 0xFE, which `select` still reads as true).
    let one = builder.ins().iconst(types::I8, 1);
    let not_nan = builder.ins().bxor(l_nan, one);
    let same_non_nan = builder.ins().band(same, not_nan);
    // Two Numbers compare by value: a smi and a double can hold the same number
    // with different bits (`2 === 2.0`), and `+0 === -0`. A NaN (only ever a
    // double) is never equal to anything, which the fcmp already answers.
    let l_num = is_number(builder, lhs);
    let r_num = is_number(builder, rhs);
    let both_num = builder.ins().band(l_num, r_num);
    let num_eq = builder.ins().fcmp(FloatCC::Equal, lf, rf);
    let numeric = builder.ins().band(both_num, num_eq);
    let eq = builder.ins().bor(same_non_nan, numeric);
    // Strings and BigInts compare by content even when their boxes differ.
    let l_non_dbl = builder.ins().bxor(l_dbl, one);
    let r_non_dbl = builder.ins().bxor(r_dbl, one);
    let l_tag = builder.ins().ushr_imm_u(lhs, 44);
    let l_tag = builder.ins().band_imm_u(l_tag, 0xF);
    let r_tag = builder.ins().ushr_imm_u(rhs, 44);
    let r_tag = builder.ins().band_imm_u(r_tag, 0xF);
    let l_is_str = builder
        .ins()
        .icmp_imm_u(IntCC::Equal, l_tag, crux::TAG_STRING as i64);
    let l_str = builder.ins().band(l_non_dbl, l_is_str);
    let r_is_str = builder
        .ins()
        .icmp_imm_u(IntCC::Equal, r_tag, crux::TAG_STRING as i64);
    let r_str = builder.ins().band(r_non_dbl, r_is_str);
    let l_is_big = builder
        .ins()
        .icmp_imm_u(IntCC::Equal, l_tag, crux::TAG_BIGINT as i64);
    let l_big = builder.ins().band(l_non_dbl, l_is_big);
    let r_is_big = builder
        .ins()
        .icmp_imm_u(IntCC::Equal, r_tag, crux::TAG_BIGINT as i64);
    let r_big = builder.ins().band(r_non_dbl, r_is_big);
    let both_str = builder.ins().band(l_str, r_str);
    let both_big = builder.ins().band(l_big, r_big);
    // A Symbol's identity is its `id`, and `Symbol.for` returns a fresh box
    // (carrying the registry id) per call, so equal boxes is not the test.
    let l_is_sym = builder
        .ins()
        .icmp_imm_u(IntCC::Equal, l_tag, crux::TAG_SYMBOL as i64);
    let l_sym = builder.ins().band(l_non_dbl, l_is_sym);
    let r_is_sym = builder
        .ins()
        .icmp_imm_u(IntCC::Equal, r_tag, crux::TAG_SYMBOL as i64);
    let r_sym = builder.ins().band(r_non_dbl, r_is_sym);
    let both_sym = builder.ins().band(l_sym, r_sym);
    let both_big = builder.ins().bor(both_big, both_sym);
    let needs_helper = builder.ins().bor(both_str, both_big);
    builder.ins().brif(needs_helper, slow, &[], fast, &[]);
    builder.seal_block(fast);
    builder.switch_to_block(fast);
    let answer = canonical_bool(builder, eq);
    builder.def_var(value, answer);
    builder.ins().jump(merge, &[]);
    builder.seal_block(slow);
    builder.switch_to_block(slow);
    let disc = binary_op(Op::StrictEq).expect("strict eq discriminant");
    let disc = builder.ins().iconst(types::I64, disc as i64);
    let answer = call_helper(
        builder,
        helpers,
        abi,
        abi.sig_binary,
        Helper::BinarySlow,
        &[disc, lhs, rhs],
    )?;
    builder.def_var(value, answer);
    builder.ins().jump(merge, &[]);
    builder.seal_block(merge);
    builder.switch_to_block(merge);
    Ok(builder.use_var(value))
}

/// The bare f64 form of an arithmetic or ordering op whose operands are proven
/// Numbers (the `narrow` pass): a canonical Number's bits bit-cast to its f64,
/// so no tag check and no fallback are needed. A comparison yields a Boolean;
/// arithmetic yields raw f64 bits in an f64 register when the unbox pass typed
/// the result `Float`.
fn emit_bare_numeric(
    builder: &mut FunctionBuilder,
    op: Op,
    lhs: ClifValue,
    lhs_ty: Type,
    rhs: ClifValue,
    rhs_ty: Type,
    canonicalize: bool,
) -> ClifValue {
    let l = as_f64(builder, lhs, lhs_ty);
    let r = as_f64(builder, rhs, rhs_ty);
    match op {
        Op::Eq => {
            // Two i32s compare exactly in their own registers: no `-0` (only
            // `0`), no NaN, so the f64 round trip would buy nothing.
            let c = if lhs_ty == Type::Int && rhs_ty == Type::Int && crate::opt::int_cmp_enabled() {
                builder.ins().icmp(IntCC::Equal, lhs, rhs)
            } else {
                builder.ins().fcmp(FloatCC::Equal, l, r)
            };
            let t = builder
                .ins()
                .iconst(types::I64, JsValue::Boolean(true).bits() as i64);
            let f = builder
                .ins()
                .iconst(types::I64, JsValue::Boolean(false).bits() as i64);
            builder.ins().select(c, t, f)
        }
        Op::Lt | Op::Le | Op::Gt | Op::Ge => {
            let cc = match op {
                Op::Lt => FloatCC::LessThan,
                Op::Le => FloatCC::LessThanOrEqual,
                Op::Gt => FloatCC::GreaterThan,
                _ => FloatCC::GreaterThanOrEqual,
            };
            // A signed i32 comparison is the spec's ordering on two int32s (no
            // NaN, no `-0`), so the loop test of an integer counter needs no
            // conversion of either side.
            let c = if lhs_ty == Type::Int && rhs_ty == Type::Int && crate::opt::int_cmp_enabled() {
                let icc = match cc {
                    FloatCC::LessThan => IntCC::SignedLessThan,
                    FloatCC::LessThanOrEqual => IntCC::SignedLessThanOrEqual,
                    FloatCC::GreaterThan => IntCC::SignedGreaterThan,
                    _ => IntCC::SignedGreaterThanOrEqual,
                };
                builder.ins().icmp(icc, lhs, rhs)
            } else {
                builder.ins().fcmp(cc, l, r)
            };
            let t = builder
                .ins()
                .iconst(types::I64, JsValue::Boolean(true).bits() as i64);
            let f = builder
                .ins()
                .iconst(types::I64, JsValue::Boolean(false).bits() as i64);
            builder.ins().select(c, t, f)
        }
        _ => {
            let res = match op {
                Op::Add => builder.ins().fadd(l, r),
                Op::Sub => builder.ins().fsub(l, r),
                Op::Mul => builder.ins().fmul(l, r),
                _ => builder.ins().fdiv(l, r),
            };
            if !canonicalize {
                return res;
            }
            let bits = builder.ins().bitcast(types::I64, MemFlagsData::new(), res);
            canon_double(builder, bits)
        }
    }
}

/// The inline numeric fast path for `+`/`-`/`*`/`/` and the ordering
/// comparisons: when both operands are Numbers (the NaN-boxed double tag),
/// compute in f64 registers with no helper call and no interpreter round-trip;
/// otherwise fall through to `BinarySlow`. Mirrors the per-step lowerer's
/// `emit_binary_known` float path (a Number's bits bit-cast to its f64 and the
/// result canonicalized against the tag region), so an optimizing body's hot
/// arithmetic costs what a per-step body's does.
fn call_numeric_binary(
    builder: &mut FunctionBuilder,
    helpers: &JitHelpers,
    abi: &Abi,
    op: Op,
    disc: i64,
    vals: (ClifValue, ClifValue, (bool, bool)),
) -> Result<ClifValue, Unsupported> {
    let (lhs, rhs, (lhs_known, rhs_known)) = vals;
    let lhs_num = value_as_f64(builder, lhs);
    let rhs_num = value_as_f64(builder, rhs);
    let fast = match op {
        Op::Eq => {
            let c = builder.ins().fcmp(FloatCC::Equal, lhs_num, rhs_num);
            let t = builder
                .ins()
                .iconst(types::I64, JsValue::Boolean(true).bits() as i64);
            let f = builder
                .ins()
                .iconst(types::I64, JsValue::Boolean(false).bits() as i64);
            builder.ins().select(c, t, f)
        }
        Op::Lt | Op::Le | Op::Gt | Op::Ge => {
            let cc = match op {
                Op::Lt => FloatCC::LessThan,
                Op::Le => FloatCC::LessThanOrEqual,
                Op::Gt => FloatCC::GreaterThan,
                _ => FloatCC::GreaterThanOrEqual,
            };
            let c = builder.ins().fcmp(cc, lhs_num, rhs_num);
            let t = builder
                .ins()
                .iconst(types::I64, JsValue::Boolean(true).bits() as i64);
            let f = builder
                .ins()
                .iconst(types::I64, JsValue::Boolean(false).bits() as i64);
            builder.ins().select(c, t, f)
        }
        _ => {
            let res = match op {
                Op::Add => builder.ins().fadd(lhs_num, rhs_num),
                Op::Sub => builder.ins().fsub(lhs_num, rhs_num),
                Op::Mul => builder.ins().fmul(lhs_num, rhs_num),
                _ => builder.ins().fdiv(lhs_num, rhs_num),
            };
            let bits = builder.ins().bitcast(types::I64, MemFlagsData::new(), res);
            canon_double(builder, bits)
        }
    };
    let lhs_dbl = if lhs_known {
        builder.ins().iconst(types::I8, 1)
    } else {
        is_number(builder, lhs)
    };
    let rhs_dbl = if rhs_known {
        builder.ins().iconst(types::I8, 1)
    } else {
        is_number(builder, rhs)
    };
    let both = builder.ins().band(lhs_dbl, rhs_dbl);
    let result = builder.declare_var(types::I64);
    builder.def_var(result, fast);
    let merge = builder.create_block();
    let slow = builder.create_block();
    builder.ins().brif(both, merge, &[], slow, &[]);
    builder.switch_to_block(slow);
    // String concatenation is the common `s += piece` shape: when both
    // operands are strings, the narrow concat helper is the same path the
    // per-step emitter takes (no ToPrimitive dispatch in `binary_slow`).
    if op == Op::Add {
        let l_str = is_string(builder, lhs);
        let r_str = is_string(builder, rhs);
        let both_str = builder.ins().band(l_str, r_str);
        let concat = builder.create_block();
        let str_slow = builder.create_block();
        builder.ins().brif(both_str, concat, &[], str_slow, &[]);
        builder.switch_to_block(concat);
        let concat_res = call_helper(
            builder,
            helpers,
            abi,
            abi.sig_unary,
            Helper::ConcatStrings,
            &[lhs, rhs],
        )?;
        builder.def_var(result, concat_res);
        builder.ins().jump(merge, &[]);
        builder.seal_block(concat);
        builder.seal_block(str_slow);
        builder.switch_to_block(str_slow);
    }
    // Abstract equality against `null`/`undefined` is decided by the tag
    // alone (a nullish operand equals only another nullish operand; no
    // coercion runs), so `x == null` never pays the helper.
    if op == Op::Eq {
        let undef = JsValue::Undefined.bits() as i64;
        let null = JsValue::Null.bits() as i64;
        let l_undef = builder.ins().icmp_imm_u(IntCC::Equal, lhs, undef);
        let l_null = builder.ins().icmp_imm_u(IntCC::Equal, lhs, null);
        let l_nil = builder.ins().bor(l_undef, l_null);
        let r_undef = builder.ins().icmp_imm_u(IntCC::Equal, rhs, undef);
        let r_null = builder.ins().icmp_imm_u(IntCC::Equal, rhs, null);
        let r_nil = builder.ins().bor(r_undef, r_null);
        let either = builder.ins().bor(l_nil, r_nil);
        let nil_blk = builder.create_block();
        let cmp_slow = builder.create_block();
        builder.ins().brif(either, nil_blk, &[], cmp_slow, &[]);
        builder.switch_to_block(nil_blk);
        let both_nil = builder.ins().band(l_nil, r_nil);
        let answer = canonical_bool(builder, both_nil);
        builder.def_var(result, answer);
        builder.ins().jump(merge, &[]);
        builder.seal_block(nil_blk);
        builder.seal_block(cmp_slow);
        builder.switch_to_block(cmp_slow);
    }
    let op_imm = builder.ins().iconst(types::I64, disc);
    let slow_res = call_helper(
        builder,
        helpers,
        abi,
        abi.sig_binary,
        Helper::BinarySlow,
        &[op_imm, lhs, rhs],
    )?;
    builder.def_var(result, slow_res);
    builder.ins().jump(merge, &[]);
    builder.seal_block(slow);
    builder.switch_to_block(merge);
    builder.seal_block(merge);
    Ok(builder.use_var(result))
}

/// `ToBoolean(bits)` as a 0/1 falsiness flag, inline for every value whose
/// truthiness is a tag or a numeric test: a double is falsy at `0`, `-0` and
/// NaN, `false`/`null`/`undefined` are falsy, `true` and the `object`,
/// `function` and `symbol` tags are truthy. A string (an empty one is falsy)
/// or a BigInt (`0n` is falsy) takes `Helper::ToBooleanSlow` through a
/// diamond, so the answer stays exact.
///
/// The per-step tier has had this since its first cut (`emit_truthiness`);
/// the optimizing tier never got the port, so every `if (x)` whose condition
/// the typer did not prove `Bool` called the helper — including a value that
/// IS one, like a builtin call returning a boolean (`if (set.has(k))`).
fn emit_falsy(
    builder: &mut FunctionBuilder,
    helpers: &JitHelpers,
    abi: &Abi,
    bits: ClifValue,
) -> Result<ClifValue, Unsupported> {
    fn wide(builder: &mut FunctionBuilder, v: ClifValue) -> ClifValue {
        builder.ins().uextend(types::I64, v)
    }
    fn is(builder: &mut FunctionBuilder, bits: ClifValue, other: u64) -> ClifValue {
        builder.ins().icmp_imm_u(IntCC::Equal, bits, other as i64)
    }
    let number = is_number(builder, bits);
    let num = value_as_f64(builder, bits);
    let zero = builder.ins().f64const(0.0);
    let is_zero = builder.ins().fcmp(FloatCC::Equal, num, zero);
    let is_nan = builder.ins().fcmp(FloatCC::Unordered, num, num);
    let num_falsy = builder.ins().bor(is_zero, is_nan);
    let falsy_num = wide(builder, num_falsy);
    let f = is(builder, bits, JsValue::Boolean(false).bits());
    let n = is(builder, bits, JsValue::Null.bits());
    let u = is(builder, bits, JsValue::Undefined.bits());
    let t = is(builder, bits, JsValue::Boolean(true).bits());
    let f_or_n = builder.ins().bor(f, n);
    let tag_falsy = builder.ins().bor(f_or_n, u);
    let falsy_tag = wide(builder, tag_falsy);
    let truthy_tag = wide(builder, t);
    let number_wide = wide(builder, number);
    let known = builder.ins().bor(falsy_tag, truthy_tag);
    let not_number = is(builder, number_wide, 0);
    let not_known = is(builder, known, 0);
    let needs_slow = builder.ins().band(not_number, not_known);

    let result = builder.declare_var(types::I64);
    let falsy = builder.ins().select(number, falsy_num, falsy_tag);
    builder.def_var(result, falsy);
    let slow = builder.create_block();
    let merge = builder.create_block();
    builder.ins().brif(needs_slow, slow, &[], merge, &[]);
    builder.switch_to_block(slow);
    builder.seal_block(slow);
    let truthy = call_helper(
        builder,
        helpers,
        abi,
        abi.sig_bool,
        Helper::ToBooleanSlow,
        &[bits],
    )?;
    let slow_flag = is(builder, truthy, 0);
    let slow_falsy = wide(builder, slow_flag);
    builder.def_var(result, slow_falsy);
    builder.ins().jump(merge, &[]);
    builder.switch_to_block(merge);
    builder.seal_block(merge);
    Ok(builder.use_var(result))
}

/// `bits & TAG_MASK != TAG_PREFIX` — the Number (double) tag check.
fn is_double(builder: &mut FunctionBuilder, bits: ClifValue) -> ClifValue {
    let masked = builder.ins().band_imm_u(bits, crux::TAG_MASK as i64);
    builder
        .ins()
        .icmp_imm_u(IntCC::NotEqual, masked, crux::TAG_PREFIX as i64)
}

/// The Number check: every Number is a double (see `crux::Value::Number`),
/// and testing for the inert inline smi would add a dead select per decode.
fn is_number(builder: &mut FunctionBuilder, bits: ClifValue) -> ClifValue {
    is_double(builder, bits)
}

/// Decode a Number-typed `bits` to its f64 value. The caller must have proven
/// `is_number`.
fn value_as_f64(builder: &mut FunctionBuilder, bits: ClifValue) -> ClifValue {
    builder.ins().bitcast(types::F64, MemFlagsData::new(), bits)
}

/// `bits` is a heap-tagged value with exactly `tag` — the shared tag test the
/// core hoist guard's BigInt/Symbol exclusion and the value classifiers use.
fn has_value_tag(builder: &mut FunctionBuilder, bits: ClifValue, tag: i64) -> ClifValue {
    let is_heap = builder.ins().band_imm_u(bits, crux::TAG_MASK as i64);
    let is_heap = builder
        .ins()
        .icmp_imm_u(IntCC::Equal, is_heap, crux::TAG_PREFIX as i64);
    let value_tag = builder.ins().ushr_imm_u(bits, 44);
    let value_tag = builder.ins().band_imm_u(value_tag, 0xF);
    let tag_ok = builder.ins().icmp_imm_u(IntCC::Equal, value_tag, tag);
    builder.ins().band(is_heap, tag_ok)
}

/// The core hoist guard's value classification (the machine twin of
/// `exec::member_guard_holds`/`global_guard_holds`'s filters): low two bits
/// 0 = not an object/function, 1 = Number, 2 = exact int32, 3 = not an
/// object/function and not a BigInt/Symbol; bit 2 additionally rejects the
/// `UNINITIALIZED_BITS` probe sentinel.
fn hoist_value_check(builder: &mut FunctionBuilder, value: ClifValue, mode: i32) -> ClifValue {
    let reject_uninit = mode & 4 != 0;
    let ok = match mode & 3 {
        1 => is_number(builder, value),
        2 => {
            let num_ok = is_number(builder, value);
            let num = value_as_f64(builder, value);
            let int = builder.ins().fcvt_to_sint_sat(types::I32, num);
            let back = builder.ins().fcvt_from_sint(types::F64, int);
            let exact = builder.ins().fcmp(FloatCC::Equal, back, num);
            builder.ins().band(num_ok, exact)
        }
        3 => {
            let danger = is_object_or_function(builder, value);
            let big = has_value_tag(builder, value, crux::TAG_BIGINT as i64);
            let sym = has_value_tag(builder, value, crux::TAG_SYMBOL as i64);
            let bad = builder.ins().bor(danger, big);
            let bad = builder.ins().bor(bad, sym);
            builder.ins().icmp_imm_u(IntCC::Equal, bad, 0)
        }
        _ => {
            let danger = is_object_or_function(builder, value);
            builder.ins().icmp_imm_u(IntCC::Equal, danger, 0)
        }
    };
    if reject_uninit {
        let uninit =
            builder
                .ins()
                .icmp_imm_u(IntCC::Equal, value, crux::value::UNINITIALIZED_BITS as i64);
        let not_uninit = builder.ins().icmp_imm_u(IntCC::Equal, uninit, 0);
        builder.ins().band(ok, not_uninit)
    } else {
        ok
    }
}

/// Canonicalize a computed double's bits: a NaN whose top bits collide with the
/// tag region would read as a tag, so replace it with the canonical NaN (the
/// same normalization `Value::Number` does).
fn canon_double(builder: &mut FunctionBuilder, bits: ClifValue) -> ClifValue {
    let masked = builder.ins().band_imm_u(bits, crux::TAG_MASK as i64);
    let collides = builder
        .ins()
        .icmp_imm_u(IntCC::Equal, masked, crux::TAG_PREFIX as i64);
    let canon = builder
        .ins()
        .iconst(types::I64, JsValue::Number(f64::NAN).bits() as i64);
    builder.ins().select(collides, canon, bits)
}

/// The inline integer fast path for the bitwise/shift ops. An operand the typer
/// proves an int32 is already an i32 register (`int_operand`); a `Number` operand
/// truncates behind its `|x| < 2^63` guard. With `want_int` the signed result
/// stays i32 (a chain of `| 0`/`& mask` never round-trips through f64); `>>>`'s
/// `ToUint32` (`want_int` false) converts back to a value word. Mirrors the
/// per-step lowerer's `emit_int_binary` + `trunc_i32` (outside `|x| < 2^63` the
/// saturating conversion's low bits differ from the spec's wrap-around, so the
/// range guard is required).
#[allow(clippy::too_many_arguments)]
fn call_int_binary(
    builder: &mut FunctionBuilder,
    helpers: &JitHelpers,
    abi: &Abi,
    op: Op,
    disc: i64,
    lhs: ClifValue,
    rhs: ClifValue,
    lhs_known: bool,
    rhs_known: bool,
    lhs_int: bool,
    rhs_int: bool,
    want_int: bool,
) -> Result<ClifValue, Unsupported> {
    let (l, l_range) = int_operand(builder, lhs, lhs_int);
    let (r, r_range) = int_operand(builder, rhs, rhs_int);
    // `ishl`/`sshr`/`ushr` mask the amount to the operand size, which is the
    // spec's own shift-count reduction.
    let (res, unsigned) = match op {
        Op::BitAnd => (builder.ins().band(l, r), false),
        Op::BitXor => (builder.ins().bxor(l, r), false),
        Op::BitOr => (builder.ins().bor(l, r), false),
        Op::Shl => (builder.ins().ishl(l, r), false),
        Op::Shr => (builder.ins().sshr(l, r), false),
        _ => (builder.ins().ushr(l, r), true),
    };
    let fast = if want_int {
        // A signed int32 result stays in i32 — no f64 round trip.
        res
    } else {
        // `>>>` answers a `ToUint32`; the others a signed i32.
        let res_f = if unsigned {
            let wide = builder.ins().uextend(types::I64, res);
            crate::index_gate::number_from_index(builder, wide)
        } else {
            let wide = builder.ins().sextend(types::I64, res);
            builder.ins().fcvt_from_sint(types::F64, wide)
        };
        // No `canon_double`: an integer `f64`'s bits never land in the NaN-boxed
        // tag region, so the canonicalization would be a no-op three
        // instructions.
        builder
            .ins()
            .bitcast(types::I64, MemFlagsData::new(), res_f)
    };
    // Both operands proven int32 (and no `>>>`): the fast path is exact with no
    // tag check, no range guard and no slow block — the register lane's shape.
    if lhs_int && rhs_int {
        return Ok(fast);
    }
    // An operand proven a Number needs no tag check (mirrors
    // `call_numeric_binary`); the range check stays, an arbitrary Number can
    // still saturate the f64->i64 conversion — except for an operand proven an
    // int32, whose guard `int_operand` already dropped.
    let in_range = builder.ins().band(l_range, r_range);
    let lhs_dbl = if lhs_known {
        builder.ins().iconst(types::I8, 1)
    } else {
        is_number(builder, lhs)
    };
    let rhs_dbl = if rhs_known {
        builder.ins().iconst(types::I8, 1)
    } else {
        is_number(builder, rhs)
    };
    let known = builder.ins().band(lhs_dbl, rhs_dbl);
    let both = builder.ins().band(known, in_range);
    // The slow helper takes `Value` words, so an int operand converts back.
    let lhs_bits = if lhs_int {
        int_to_bits(builder, lhs)
    } else {
        lhs
    };
    let rhs_bits = if rhs_int {
        int_to_bits(builder, rhs)
    } else {
        rhs
    };
    let result = builder.declare_var(if want_int { types::I32 } else { types::I64 });
    builder.def_var(result, fast);
    let merge = builder.create_block();
    let slow = builder.create_block();
    builder.ins().brif(both, merge, &[], slow, &[]);
    builder.switch_to_block(slow);
    let op_imm = builder.ins().iconst(types::I64, disc);
    let slow_res = call_helper(
        builder,
        helpers,
        abi,
        abi.sig_binary,
        Helper::BinarySlow,
        &[op_imm, lhs_bits, rhs_bits],
    )?;
    let slow_res = if want_int {
        bits_to_int(builder, slow_res)
    } else {
        slow_res
    };
    builder.def_var(result, slow_res);
    builder.ins().jump(merge, &[]);
    builder.seal_block(slow);
    builder.switch_to_block(merge);
    builder.seal_block(merge);
    Ok(builder.use_var(result))
}

/// The i32 operand for a bit op: an `Int` operand is already an i32 register
/// (its range guard is the constant `1`); a `Number` operand bitcasts to f64 and
/// truncates behind its `|x| < 2^63` guard.
fn int_operand(
    builder: &mut FunctionBuilder,
    v: ClifValue,
    is_int: bool,
) -> (ClifValue, ClifValue) {
    if is_int {
        let one = builder.ins().iconst(types::I8, 1);
        (v, one)
    } else {
        let num = value_as_f64(builder, v);
        let (wide, range) = trunc_i32(builder, num, false);
        (builder.ins().ireduce(types::I32, wide), range)
    }
}

/// The inline integer fast path for `%`: when both operands are Numbers,
/// integral, inside the i32 range and the divisor is nonzero — where the spec's
/// `fmod` equals the integer remainder — compute `srem`; otherwise fall through
/// to `BinarySlow`. Mirrors the per-step lowerer's `emit_mod_int` (Cranelift has
/// no `frem`, and `fmod` is a libm call while `srem` is an instruction).
fn call_mod_int(
    builder: &mut FunctionBuilder,
    helpers: &JitHelpers,
    abi: &Abi,
    disc: i64,
    lhs: ClifValue,
    rhs: ClifValue,
    operands_known: bool,
) -> Result<ClifValue, Unsupported> {
    let lhs_num = value_as_f64(builder, lhs);
    let rhs_num = value_as_f64(builder, rhs);
    let (l_wide, _) = trunc_i32(builder, lhs_num, false);
    let (r_wide, _) = trunc_i32(builder, rhs_num, false);
    let l_back = builder.ins().fcvt_from_sint(types::F64, l_wide);
    let r_back = builder.ins().fcvt_from_sint(types::F64, r_wide);
    // The truncation is only exact for integral values, so a fractional operand
    // takes the slow path.
    let l_int = builder.ins().fcmp(FloatCC::Equal, l_back, lhs_num);
    let r_int = builder.ins().fcmp(FloatCC::Equal, r_back, rhs_num);
    // `srem` on the i32 reduction is `a % b` only for |x| <= 2^31-1; a larger
    // integer would take the low 32 bits of the *rounded* value.
    let bound = builder.ins().f64const(2147483647.0);
    let l_abs = builder.ins().fabs(lhs_num);
    let r_abs = builder.ins().fabs(rhs_num);
    let l_in_i32 = builder.ins().fcmp(FloatCC::LessThanOrEqual, l_abs, bound);
    let r_in_i32 = builder.ins().fcmp(FloatCC::LessThanOrEqual, r_abs, bound);
    let l = builder.ins().ireduce(types::I32, l_wide);
    let r = builder.ins().ireduce(types::I32, r_wide);
    let r_nonzero = builder.ins().icmp_imm_u(IntCC::NotEqual, r, 0);
    let lhs_dbl = if operands_known {
        builder.ins().iconst(types::I8, 1)
    } else {
        is_number(builder, lhs)
    };
    let rhs_dbl = if operands_known {
        builder.ins().iconst(types::I8, 1)
    } else {
        is_number(builder, rhs)
    };
    let mut guard = builder.ins().band(lhs_dbl, rhs_dbl);
    guard = builder.ins().band(guard, l_int);
    guard = builder.ins().band(guard, r_int);
    guard = builder.ins().band(guard, l_in_i32);
    guard = builder.ins().band(guard, r_in_i32);
    guard = builder.ins().band(guard, r_nonzero);
    let result = builder.declare_var(types::I64);
    let merge = builder.create_block();
    let fast = builder.create_block();
    let slow = builder.create_block();
    builder.ins().brif(guard, fast, &[], slow, &[]);
    // The remainder runs only on the fast path: `srem` by zero traps, so the
    // nonzero guard has to gate the instruction itself.
    builder.switch_to_block(fast);
    let rem = builder.ins().srem(l, r);
    let wide = builder.ins().sextend(types::I64, rem);
    let rem_f = builder.ins().fcvt_from_sint(types::F64, wide);
    // `fmod` takes the dividend's sign; `srem` matches except for a zero result
    // (which it makes +0), so copy the dividend's sign onto it.
    let rem_f = builder.ins().fcopysign(rem_f, lhs_num);
    let bits = builder
        .ins()
        .bitcast(types::I64, MemFlagsData::new(), rem_f);
    let fast_res = canon_double(builder, bits);
    builder.def_var(result, fast_res);
    builder.ins().jump(merge, &[]);
    builder.switch_to_block(slow);
    let op_imm = builder.ins().iconst(types::I64, disc);
    let slow_res = call_helper(
        builder,
        helpers,
        abi,
        abi.sig_binary,
        Helper::BinarySlow,
        &[op_imm, lhs, rhs],
    )?;
    builder.def_var(result, slow_res);
    builder.ins().jump(merge, &[]);
    builder.seal_block(fast);
    builder.seal_block(slow);
    builder.seal_block(merge);
    builder.switch_to_block(merge);
    Ok(builder.use_var(result))
}

/// Truncate an f64 toward zero to i64 and report whether it is inside the
/// conversion's range (`|x| < 2^63`).
fn trunc_i32(
    builder: &mut FunctionBuilder,
    num: ClifValue,
    known_int: bool,
) -> (ClifValue, ClifValue) {
    let int = builder.ins().fcvt_to_sint_sat(types::I64, num);
    if known_int {
        // An int32 is always inside `|x| < 2^63`, so the guard is the constant
        // `1` and the `fabs`/`fcmp` are skipped.
        let one = builder.ins().iconst(types::I8, 1);
        return (int, one);
    }
    let magnitude = builder.ins().fabs(num);
    let bound = builder.ins().f64const(9223372036854775808.0);
    let in_range = builder.ins().fcmp(FloatCC::LessThan, magnitude, bound);
    (int, in_range)
}

fn bump_leaf_epoch(builder: &mut FunctionBuilder, vm: ClifValue) {
    let offset = Offset32::new(std::mem::offset_of!(JitCallContext, leaf_epoch) as i32);
    let epoch = builder
        .ins()
        .load(types::I32, MemFlagsData::new(), vm, offset);
    let bumped = builder.ins().iadd_imm_u(epoch, 1);
    builder.ins().store(MemFlagsData::new(), bumped, vm, offset);
}

fn value_of(values: &[Option<ClifValue>], id: ValueId) -> Result<ClifValue, Unsupported> {
    values
        .get(id as usize)
        .copied()
        .flatten()
        .ok_or(Unsupported::Step("opt:use-before-def"))
}

fn binary_op(op: Op) -> Option<BinaryOp> {
    Some(match op {
        Op::Pow => BinaryOp::Exp,
        Op::Mul => BinaryOp::Mul,
        Op::Div => BinaryOp::Div,
        Op::Mod => BinaryOp::Rem,
        Op::Add => BinaryOp::Add,
        Op::Sub => BinaryOp::Sub,
        Op::Shl => BinaryOp::LeftShift,
        Op::Shr => BinaryOp::RightShift,
        Op::UShr => BinaryOp::UnsignedRightShift,
        Op::Lt => BinaryOp::LessThan,
        Op::Gt => BinaryOp::GreaterThan,
        Op::Le => BinaryOp::LessEqual,
        Op::Ge => BinaryOp::GreaterEqual,
        Op::Eq => BinaryOp::Equal,
        Op::StrictEq => BinaryOp::StrictEqual,
        Op::BitAnd => BinaryOp::BitAnd,
        Op::BitXor => BinaryOp::BitXor,
        Op::BitOr => BinaryOp::BitOr,
        _ => return None,
    })
}

fn unary_op(op: Op) -> Option<UnaryOp> {
    Some(match op {
        Op::ToNumber => UnaryOp::Plus,
        Op::Neg => UnaryOp::Minus,
        Op::BitNot => UnaryOp::BitNot,
        Op::Not => UnaryOp::Not,
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::JitEngine;
    use crate::opt::builder::Builder;
    use crate::opt::ir::{Effects, Function, Imm, Op, Term, Type};
    use syntax::ast::UpdateOp;

    fn update_body(input_ty: Type, input_imm: Imm, inc: UpdateOp, result_ty: Type) -> Function {
        let mut func = Function::new();
        let entry = func.entry();
        {
            let mut b = Builder::new(&mut func);
            let v = b.emit(entry, Op::Const, &[], input_ty, Effects::pure(), input_imm);
            let update = b.emit(
                entry,
                Op::UpdateValue,
                &[v],
                result_ty,
                if result_ty == Type::Number {
                    Effects::pure()
                } else {
                    Op::UpdateValue.default_effects()
                },
                Imm::Int(inc as i32),
            );
            b.term(entry, Term::Return(Some(update)));
        }
        func
    }

    fn run_ir(func: &Function) -> u64 {
        let engine = JitEngine::with_opt(true).expect("native isa");
        let helpers = JitHelpers::none();
        let compiled = engine
            .compile_ir(func, &helpers, 2)
            .expect("the typed update lowers without helpers");
        let mut frame = vec![0u64; 1];
        let mut stack = vec![0u64; 65];
        // SAFETY: the buffers outlive the call, and the body has no helper or
        // loop probe, so it never dereferences `vm`.
        unsafe { compiled.call(frame.as_mut_ptr(), stack.as_mut_ptr(), std::ptr::null_mut()) }
    }

    #[test]
    fn typed_update_value_lowers_inline_as_a_canonical_number() {
        let inc = update_body(
            Type::Number,
            Imm::Float(3.0),
            UpdateOp::Increment,
            Type::Number,
        );
        assert_eq!(run_ir(&inc), JsValue::Number(4.0).bits());
        let dec = update_body(
            Type::Number,
            Imm::Float(0.0),
            UpdateOp::Decrement,
            Type::Number,
        );
        assert_eq!(run_ir(&dec), JsValue::Number(-1.0).bits());
    }

    #[test]
    fn typed_update_value_converts_an_int_operand() {
        // `narrow` types the update Number when its operand is any numeric; the
        // operand may still ride in an i32 register (`Type::Int`).
        let inc = update_body(Type::Int, Imm::Int(3), UpdateOp::Increment, Type::Number);
        assert_eq!(run_ir(&inc), JsValue::Number(4.0).bits());
        let dec = update_body(Type::Int, Imm::Int(3), UpdateOp::Decrement, Type::Number);
        assert_eq!(run_ir(&dec), JsValue::Number(2.0).bits());
    }

    #[test]
    fn untyped_update_value_still_takes_the_slow_helper() {
        let func = update_body(
            Type::Unknown,
            Imm::Float(3.0),
            UpdateOp::Increment,
            Type::Unknown,
        );
        let engine = JitEngine::with_opt(true).expect("native isa");
        assert!(
            engine.compile_ir(&func, &JitHelpers::none(), 2).is_none(),
            "the untyped update still needs `UpdateValueSlow`"
        );
    }

    fn bare_ctx() -> runtime::jit::JitCallContext {
        runtime::jit::JitCallContext {
            pending: false,
            error: None,
            agent: std::ptr::null_mut(),
            vm: std::ptr::null_mut(),
            activation: std::ptr::null_mut(),
            global_object: std::ptr::null_mut(),
            global_bits: 0,
            global_value_cells: std::ptr::null_mut(),
            member_value_cells: std::ptr::null_mut(),
            computed_read_cells: std::ptr::null_mut(),
            member_map_cells: std::ptr::null_mut(),
            member_chain_cells: std::ptr::null_mut(),
            member_chain_map_cells: std::ptr::null_mut(),
            globals_unshadowed: false,
            buf_end: std::ptr::null_mut(),
            leaf_epoch: 0,
            leaf_records: std::ptr::null_mut(),
            member_read_records: std::ptr::null_mut(),
            member_store_records: std::ptr::null_mut(),
            leaf_gen: 0,
            body: std::ptr::null(),
            carrier: std::ptr::null(),
            tail: false,
            current_function: 0,
            self_entry: 0,
            self_stack_usage: 0,
            self_inline_ok: false,
            apply_builtin_bits: 0,
            call_builtin_bits: 0,
            intrinsic_bits: runtime::jit::zero_intrinsic_bits_ptr(),
            string_prototype_bits: 0,
            dispatch_value: 0,
            suspension: None,
            suspend_sp: 0,
            resume_kind: 0,
            resume_ip: 0,
            reg_resume: 0,
            resume_sp: 0,
            resume_value: 0,
            gc_ticks: runtime::jit::JIT_GC_PROBE_INTERVAL,
            alloc_count: crux::heap::alloc_counter_ptr(),
            spec_step: u64::MAX,
            realm_intrinsic_bits: std::ptr::null(),
            realm_apply_bits: 0,
            realm_call_bits: 0,
            realm_string_bits: 0,
            lane_stats_on: false,
            body_stats_on: false,
        }
    }

    #[test]
    fn guard_deopt_mirror_canonicalizes_a_raw_float_live_operand() {
        // A raw f64 live operand is left uncanonicalized by `unbox`; the
        // guard's cold deopt mirror must write the canonical `Value` word.
        // TAG_PREFIX is a NaN bit pattern in the tag region, so the raw Add
        // result collides and must be rewritten to the canonical NaN.
        use runtime::jit::DISPATCH_DEOPT;

        let mut func = Function::new();
        let entry = func.entry();
        {
            let mut b = Builder::new(&mut func);
            let lhs = b.emit(
                entry,
                Op::Const,
                &[],
                Type::Number,
                Effects::pure(),
                Imm::U64(crux::TAG_PREFIX),
            );
            let rhs = b.emit(
                entry,
                Op::Const,
                &[],
                Type::Number,
                Effects::pure(),
                Imm::U64(crux::TAG_PREFIX),
            );
            let raw = b.emit(
                entry,
                Op::Add,
                &[lhs, rhs],
                Type::Float,
                Effects::pure(),
                Imm::None,
            );
            let fail = b.emit(
                entry,
                Op::Const,
                &[],
                Type::Unknown,
                Effects::pure(),
                Imm::Bool(true),
            );
            b.emit(
                entry,
                Op::GuardType,
                &[fail, raw],
                Type::Number,
                Effects::pure(),
                Imm::Int(0),
            );
            b.term(entry, Term::Return(None));
        }
        let engine = JitEngine::with_opt(true).expect("native isa");
        let compiled = engine
            .compile_ir(&func, &JitHelpers::none(), 2)
            .expect("the guard body lowers");
        let mut frame = vec![0u64; 4];
        let mut stack = vec![0u64; 65];
        let mut ctx = bare_ctx();
        // SAFETY: the buffers and ctx outlive the call; `ctx.vm` is null so the
        // guard skips the `vm.ip` write.
        let result = unsafe {
            compiled.call(
                frame.as_mut_ptr(),
                stack.as_mut_ptr(),
                (&mut ctx as *mut runtime::jit::JitCallContext).cast(),
            )
        };
        assert!(!ctx.pending);
        assert_eq!(result, DISPATCH_DEOPT);
        assert_eq!(
            stack[0],
            JsValue::Number(f64::NAN).bits(),
            "the live mirror holds the canonical Number word"
        );
    }
}
