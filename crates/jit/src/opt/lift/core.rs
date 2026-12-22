//! The M4-A/M4-B lift from the fixed-width core instruction stream into the SSA IR.
//!
//! The core ISA is de-fused compared with the `Step` stream, so a core
//! instruction's operands are already final: pool indices address
//! [`CoreBody::consts`], side-table indices address [`runtime::ir::SideTables`],
//! and jump displacements are resolved by [`Inst::jump_target`]. This lift
//! covers the whole-body straight-line/loop subset only:
//!
//! * constants and operand-stack ops, frame and context slots, numeric
//!   unary/binary/compare/update ops, branches and fused comparison tests,
//!   `Switch`, `Completion` set/reset/normalize, `Return`/`ReturnUndefined`,
//!   `Nop`, scalar globals (`LoadGlobal`/`StoreGlobal` a=0), environment
//!   identifier reads and stores, named/computed member reads and stores,
//!   member updates, static-argument calls/constructs/intrinsics/apply-call/
//!   tail calls, object/array literals (including spread and computed keys),
//!   closures/arrows/function declarations and block scopes, whole-pattern
//!   binding initialization, `for-in`/`for-of` heads and binds, `Break`/
//!   `Continue`, `RegExp` literals, `typeof`/`this`/`new.target`, and the
//!   fused loop head/register-body leaf shapes;
//! * every other op (vector/spread calls, `super`, handlers, suspension,
//!   primitive destructuring steps, classes, private names, reference
//!   machinery, `using` heads, ...) refuses the body so it stays on
//!   `run_core`.
//!
//! Guard sites carry a core-instruction resume point
//! (`Imm::CoreResume { ip, depth }`) rather than a `Step` index: the deopt block mirrors the live operand stack
//! (`GuardType`'s `args[1..]`, bottom to top) into the working region and
//! points `Activation::ip` at the core instruction to resume, where the core
//! interpreter continues (`run_core_jit_body` never routes a core deopt into
//! the `Step` interpreter). Promoted frame slots are flushed by the
//! `DeoptStore` instructions `mem2reg` places before each guard. The M4-A
//! subset's speculative guard is the Number read guard on a context-slot read
//! (`LoadContext`), mirroring the `Step` lift's `guard_read_value`: it resumes at
//! the next core instruction with the post-read stack so the read is not re-run.
//! `compile_core` verifies every guard carries a `CoreResume` before lowering.

use std::collections::HashMap;

use runtime::ir::isa::{
    CALL_APPLY, CALL_CALL, CALL_DIRECT_EVAL, Inst, NONE, NONE_A, NONE_B, Op as CoreOp,
};
use runtime::ir::{
    ClosureSite, CompiledBody, CompoundRhs, CoreBody, DeclSite, FastLoopVar, GlobalGuard,
    INTRINSICS, LeafOp, MemberGuard, RelLimit, ScopeInfo,
};
use syntax::ast::{BinaryOp, UnaryOp, UpdateOp, VarDeclKind};

use super::{
    Unsupported, binary_op, binary_type, constant, edge_args, emit_frame_load,
    emit_frame_load_typed, emit_frame_store, emit_tdz_check, unary_op, unary_type,
};
use crate::opt::builder::Builder;
use crate::opt::ir::{BlockId, Effects, Function, Imm, Op, Term, Type, ValueId};

/// `Op::ForOfNext`'s `a` when the element stays on the operand stack.
const NO_FOR_OF_BIND: u8 = 0xFF;

/// Test-only diagnostic seam (like the `Step` lift's `OPT_PROBE_DEPTH`): when
/// non-`u32::MAX`, the lift emits a constant-false `Op::Check` before the core
/// instruction at this index, so a test can force a deopt at a chosen core
/// instruction and verify resume fidelity. Production never sets it.
#[cfg(test)]
pub(crate) static CORE_PROBE_IP: std::sync::atomic::AtomicU32 =
    std::sync::atomic::AtomicU32::new(u32::MAX);

/// Lift a core body into the SSA IR, returning the function and its maximum
/// operand-stack depth (in slots) for the compiled working area. The public
/// [`lift_core`] wrapper drops the stack size.
pub(crate) fn lift_core_with_stack(
    core: &CoreBody,
    body: &CompiledBody,
) -> Result<(Function, usize), Unsupported> {
    let scope = body.scope.as_ref();
    let code = &core.code;
    let n = code.len();
    if n == 0 {
        // An empty core stream (an empty function body) completes with
        // `undefined`, exactly like the core interpreter's past-the-end arm.
        let mut func = Function::new();
        let entry = func.entry();
        {
            let mut builder = Builder::new(&mut func);
            builder.term(entry, Term::Return(None));
        }
        return Ok((func, 0));
    }
    // Speculative read guards mirror the Step tier's typer gates: enabled by
    // default and dropped after a deopt (the speculation was wrong for this
    // body, and a guard-free rebuild keeps the remaining iterations compiled).
    // Leaf bodies are exempt exactly as the Step lift exempts them: a guard
    // marks the entry `deopts`, which makes the leaf/certified inline lanes
    // refuse it, and a leaf callee that always sees Numbers would then stay on
    // the call_slow funnel instead of being inlined into its compiled caller.
    let guard_reads = super::typer_reads_enabled() && core.deopt_retries() == 0 && !body.leaf;

    // Reachability and per-instruction validation. Only reachable instructions
    // need to be in the supported subset: a dead tail after an unconditional
    // transfer cannot run, so its op set is irrelevant.
    let mut reachable = vec![false; n];
    let mut infos: Vec<Option<InstrInfo>> = vec![None; n];
    let mut work = vec![0usize];
    reachable[0] = true;
    while let Some(at) = work.pop() {
        let info = analyze_inst(code[at], core, at, n, scope)?;
        let mut push = |succ: usize| {
            if succ == n {
                return;
            }
            if !reachable[succ] {
                reachable[succ] = true;
                work.push(succ);
            }
        };
        match info.flow {
            Flow::Next => push(at + 1),
            Flow::Jump(target) => push(target),
            Flow::Branch {
                target,
                fallthrough,
            } => {
                push(target);
                push(fallthrough);
            }
            Flow::Fetch { back, done, .. } => {
                push(back);
                push(done);
            }
            Flow::Stop => {}
        }
        infos[at] = Some(info);
    }
    // A return/tail-call from inside a for-in/for-of loop would skip the
    // loop's iterator close / enumeration cleanup (the core interpreter's
    // control transfer performs it on the completion). Refuse the body so it
    // stays on the core interpreter; the loop's normal exit and break-free
    // paths are unaffected.
    let mut iteration_spans: Vec<(usize, usize)> = Vec::new();
    for at in 0..n {
        if !reachable[at] {
            continue;
        }
        let inst = code[at];
        if matches!(inst.op(), CoreOp::ForInBegin | CoreOp::ForOfBegin) {
            let top = inst.b() as usize;
            let end = inst.imm() as usize;
            if top <= n && end <= n && top < end {
                iteration_spans.push((top, end));
            }
        }
    }
    if !iteration_spans.is_empty() {
        for at in 0..n {
            if !reachable[at] {
                continue;
            }
            let Some(info) = infos[at].as_ref() else {
                continue;
            };
            if matches!(
                code[at].op(),
                CoreOp::Return
                    | CoreOp::ReturnUndefined
                    | CoreOp::TailCall
                    | CoreOp::TailCallGlobal
                    | CoreOp::TailCallSlot
                    | CoreOp::TailCallSelfCheck
            ) && matches!(info.flow, Flow::Stop)
                && iteration_spans
                    .iter()
                    .any(|&(top, end)| at >= top && at < end)
            {
                return Err(core_refusal("return-in-iteration"));
            }
            if matches!(code[at].op(), CoreOp::Break | CoreOp::Continue)
                && let Flow::Jump(target) = info.flow
                && iteration_spans
                    .iter()
                    .any(|&(top, end)| at >= top && at < end && !(top <= target && target < end))
            {
                return Err(core_refusal("break-in-iteration"));
            }
        }
    }

    // Block starts: the entry, every branch/jump target (including the
    // synthetic end block `n`), and every conditional's fall-through.
    let mut starts = vec![false; n + 1];
    starts[0] = true;
    for at in 0..n {
        if !reachable[at] {
            continue;
        }
        let info = infos[at].as_ref().ok_or(Unsupported::Invalid)?;
        match info.flow {
            Flow::Next => {}
            Flow::Jump(target) | Flow::Branch { target, .. } => {
                starts[target] = true;
            }
            Flow::Fetch { back, done, .. } => {
                starts[back] = true;
                starts[done] = true;
            }
            Flow::Stop => {}
        }
        if let Flow::Branch { fallthrough, .. } = info.flow {
            starts[fallthrough] = true;
        }
    }
    let block_starts: Vec<usize> = (0..=n).filter(|&at| starts[at]).collect();
    let nb = block_starts.len();
    let mut block_of = vec![usize::MAX; n + 1];
    for (bi, &start) in block_starts.iter().enumerate() {
        block_of[start] = bi;
    }
    let ends: Vec<usize> = (0..nb)
        .map(|bi| block_starts.get(bi + 1).copied().unwrap_or(n))
        .collect();
    let terms: Vec<Option<usize>> = (0..nb)
        .map(|bi| {
            let start = block_starts[bi];
            let end = ends[bi];
            (start..end).find(|&at| {
                infos
                    .get(at)
                    .and_then(|info| info.as_ref())
                    .is_some_and(|info| !matches!(info.flow, Flow::Next))
            })
        })
        .collect();

    let mut succs: Vec<Vec<usize>> = Vec::with_capacity(nb);
    for bi in 0..nb {
        let mut row = Vec::new();
        if let Some(ti) = terms[bi] {
            let info = infos[ti].as_ref().ok_or(Unsupported::Invalid)?;
            match info.flow {
                Flow::Jump(target) => row.push(block_of[target]),
                Flow::Branch {
                    target,
                    fallthrough,
                } => {
                    row.push(block_of[target]);
                    row.push(block_of[fallthrough]);
                }
                Flow::Fetch { back, done, .. } => {
                    row.push(block_of[back]);
                    row.push(block_of[done]);
                }
                Flow::Stop => {}
                Flow::Next => return Err(Unsupported::Invalid),
            }
        } else if ends[bi] < n {
            row.push(block_of[ends[bi]]);
        }
        if row.contains(&usize::MAX) {
            return Err(Unsupported::Malformed("jump to a non-block start"));
        }
        succs.push(row);
    }

    let (depths, block_bases, max_stack) =
        stack_depths(&infos, &block_starts, &ends, &terms, &succs, n)?;
    let counter_slots = counter_slots(core, &infos, n)?;
    let slot_type_facts = slot_type_facts(core, &infos, &block_starts, &ends, &terms, &block_of, n);

    let mut func = Function::new();
    if let Some(scope) = scope {
        for slot in 0..scope.arity {
            func.push_extern_slot(slot as u32);
        }
        if let Some(slot) = scope.this_slot {
            func.push_extern_slot(slot as u32);
        }
        if let Some(slot) = scope.arguments_slot {
            func.push_extern_slot(slot as u32);
        }
    }
    for _ in 1..nb {
        func.push_block();
    }
    let mut builder = Builder::new(&mut func);
    for (bi, &depth) in depths.iter().enumerate().skip(1) {
        for _ in 0..depth {
            builder.param(bi as BlockId, Type::Unknown);
        }
    }

    for bi in 0..nb {
        let block = bi as BlockId;
        let mut stack: Vec<ValueId> = builder.func().block(block).params.clone();
        let start = block_starts[bi];
        let end = ends[bi];
        let term_idx = terms[bi];
        let emit_end = term_idx.unwrap_or(end);
        let mut arg_base = block_bases[bi];
        let mut at = start;
        while at < emit_end {
            builder.set_core_ip((at + 1) as u32);
            #[cfg(test)]
            emit_core_probe(&mut builder, block, at, &stack);
            if let Some((ir_op, imm, consumed)) = fused_context_update(code, at, emit_end) {
                builder.set_core_ip((at + consumed) as u32);
                let result = builder.emit(
                    block,
                    ir_op,
                    &[],
                    Type::Unknown,
                    ir_op.default_effects(),
                    imm,
                );
                stack.push(result);
                at += consumed;
                continue;
            }
            emit_core_inst(
                &mut builder,
                block,
                code[at],
                core,
                scope,
                at,
                guard_reads,
                counter_slots[at],
                &slot_type_facts[bi],
                &mut arg_base,
                &mut stack,
            )?;
            at += 1;
        }
        match term_idx {
            Some(ti) => {
                builder.set_core_ip((ti + 1) as u32);
                #[cfg(test)]
                emit_core_probe(&mut builder, block, ti, &stack);
                emit_core_term(
                    &mut builder,
                    block,
                    code[ti],
                    core,
                    scope,
                    &block_of,
                    counter_slots[ti],
                    &slot_type_facts[bi],
                    &mut arg_base,
                    &mut stack,
                    ti,
                )?
            }
            None => {
                if end >= n {
                    builder.term(block, Term::Return(None));
                } else {
                    let target = block_of[end] as BlockId;
                    let args = edge_args(builder.func(), target, &stack);
                    builder.term(block, Term::Jump { target, args });
                }
            }
        }
    }

    if crate::opt::verify::verify(&func).is_err() {
        return Err(Unsupported::Invalid);
    }
    Ok((func, max_stack))
}

/// Lift a core body into the SSA IR.
pub fn lift_core(core: &CoreBody, body: &CompiledBody) -> Result<Function, Unsupported> {
    lift_core_with_stack(core, body).map(|(func, _)| func)
}

fn core_refusal(what: &str) -> Unsupported {
    Unsupported::Step(format!("core:{what}"))
}

fn bail(op: CoreOp) -> Unsupported {
    Unsupported::Step(format!("core:{op:?}"))
}

/// Recognize the de-fused `UpdateContextSlot`/`UpdatePerIteration` triple
/// (`LoadContext` + `UpdateValue` + `StoreContext`, or the per-iteration pair)
/// when it sits contiguously inside one basic block, and collapse it to the
/// shared update helper — the fused shape the `Step` per-step compiler emits.
/// Returns the IR op, its `Imm::ContextUpdate` payload and the consumed core
/// instruction count.
fn fused_context_update(code: &[Inst], at: usize, emit_end: usize) -> Option<(Op, Imm, usize)> {
    if at + 3 > emit_end {
        return None;
    }
    let load = code[at];
    let upd = code[at + 1];
    let store = code[at + 2];
    let (ir_op, store_op) = match load.op() {
        CoreOp::LoadContext => (Op::ContextUpdate, CoreOp::StoreContext),
        CoreOp::LoadPerIteration => (Op::PerIterUpdate, CoreOp::StorePerIteration),
        _ => return None,
    };
    if upd.op() != CoreOp::UpdateValue || upd.a() & !3 != 0 {
        return None;
    }
    if store.op() != store_op || store.a() != load.a() || store.b() != load.b() {
        return None;
    }
    #[cfg(test)]
    {
        let probe = CORE_PROBE_IP.load(std::sync::atomic::Ordering::Relaxed);
        if probe != u32::MAX && (probe as usize) >= at && (probe as usize) < at + 3 {
            return None;
        }
    }
    let op = if upd.a() & 1 == 0 {
        UpdateOp::Increment
    } else {
        UpdateOp::Decrement
    };
    let prefix = upd.a() & 2 != 0;
    Some((
        ir_op,
        Imm::ContextUpdate {
            depth: u32::from(load.a()),
            index: u32::from(load.b()),
            op: op as i32,
            prefix,
        },
        3,
    ))
}

#[derive(Clone, Copy)]
enum Flow {
    Next,
    Jump(usize),
    Branch {
        target: usize,
        fallthrough: usize,
    },
    /// A `for-in`/`for-of` fetch: branches to `back` on a yielded element
    /// (pushing it on the operand stack when `push` is set) and to `done` on
    /// exhaustion.
    Fetch {
        back: usize,
        done: usize,
        push: bool,
    },
    Stop,
}

/// How an instruction affects the pending core argument-vector build
/// (`ArgsSpread a=0` base at an absolute operand-stack depth, plain pushes
/// above it, and the vector call/template/construct that consumes it).
#[derive(Clone, Copy, PartialEq, Eq)]
enum ArgOp {
    None,
    /// `ArgsSpread a=0`: record the current stack depth as the arg base.
    Begin,
    /// `ArgsSpread a=1`: pop the iterable and flush/truncate the SSA stack back
    /// to the base (the elements live in `Vm::args`).
    Spread,
    /// A vector call/template/construct: flush pending plain args, pop its
    /// fixed operands below the base, and leave the stack at `base + offset`.
    Vector {
        new_from_base: i32,
    },
}

#[derive(Clone, Copy)]
struct InstrInfo {
    delta: i32,
    arg: ArgOp,
    flow: Flow,
}

fn slot_of(inst: Inst, scope: Option<&ScopeInfo>) -> Result<usize, Unsupported> {
    slot_at(inst.b() as usize, scope)
}

fn slot_at(slot: usize, scope: Option<&ScopeInfo>) -> Result<usize, Unsupported> {
    let Some(scope) = scope else {
        return Err(Unsupported::Malformed("core frame slot without a scope"));
    };
    if slot >= scope.frame_size {
        return Err(Unsupported::Malformed("core frame slot out of range"));
    }
    Ok(slot)
}

fn tdz_slot(scope: Option<&ScopeInfo>, slot: usize) -> bool {
    scope.is_some_and(|scope| scope.tdz_store.get(slot).copied().unwrap_or(false))
}

fn core_binary(code: u8) -> Option<BinaryOp> {
    Some(match code {
        0 => BinaryOp::Exp,
        1 => BinaryOp::Mul,
        2 => BinaryOp::Div,
        3 => BinaryOp::Rem,
        4 => BinaryOp::Add,
        5 => BinaryOp::Sub,
        6 => BinaryOp::LeftShift,
        7 => BinaryOp::RightShift,
        8 => BinaryOp::UnsignedRightShift,
        9 => BinaryOp::LessThan,
        10 => BinaryOp::GreaterThan,
        11 => BinaryOp::LessEqual,
        12 => BinaryOp::GreaterEqual,
        13 => BinaryOp::In,
        14 => BinaryOp::Instanceof,
        15 => BinaryOp::Equal,
        16 => BinaryOp::NotEqual,
        17 => BinaryOp::StrictEqual,
        18 => BinaryOp::StrictNotEqual,
        19 => BinaryOp::BitAnd,
        20 => BinaryOp::BitXor,
        21 => BinaryOp::BitOr,
        _ => return None,
    })
}

fn binary_op_for(inst: Inst) -> Result<BinaryOp, Unsupported> {
    core_binary(inst.a()).ok_or(Unsupported::Malformed("core binary op"))
}

fn analyze_inst(
    inst: Inst,
    core: &CoreBody,
    at: usize,
    n: usize,
    scope: Option<&ScopeInfo>,
) -> Result<InstrInfo, Unsupported> {
    let op = inst.op();
    let target = || -> Result<usize, Unsupported> {
        let target = inst.jump_target(at);
        if target > n {
            Err(Unsupported::Malformed("jump out of range"))
        } else {
            Ok(target)
        }
    };
    let branch = |target: usize| -> Result<InstrInfo, Unsupported> {
        if at + 1 > n {
            return Err(Unsupported::Malformed("conditional with no fall-through"));
        }
        Ok(InstrInfo {
            delta: 0,
            flow: Flow::Branch {
                target,
                fallthrough: at + 1,
            },
            arg: ArgOp::None,
        })
    };
    let next = |delta: i32| InstrInfo {
        delta,
        flow: Flow::Next,
        arg: ArgOp::None,
    };
    Ok(match op {
        CoreOp::Const => {
            if inst.imm() as usize >= core.consts.len() {
                return Err(Unsupported::Malformed("core const index out of range"));
            }
            next(1)
        }
        CoreOp::Pop => next(-1),
        CoreOp::Dup => next(1),
        CoreOp::Dup2 => next(2),
        CoreOp::LoadLocal => {
            slot_of(inst, scope)?;
            next(1)
        }
        CoreOp::StoreLocal | CoreOp::InitLocal => {
            slot_of(inst, scope)?;
            next(-1)
        }
        CoreOp::IncLocal => {
            slot_of(inst, scope)?;
            next(0)
        }
        CoreOp::LoadContext => next(1),
        CoreOp::StoreContext | CoreOp::InitContext => next(-1),
        CoreOp::LoadPerIteration => next(1),
        CoreOp::StorePerIteration => next(-1),
        CoreOp::LoadIdent => next(1),
        CoreOp::GetMember => match inst.a() {
            0 => next(0),
            1 => next(-1),
            2 => next(-1),
            _ => return Err(bail(op)),
        },
        CoreOp::SetMember => match inst.a() {
            0 => next(-1),
            1 => next(-2),
            _ => return Err(bail(op)),
        },
        CoreOp::LoadGlobal => {
            if inst.a() != 0 {
                return Err(bail(op));
            }
            next(1)
        }
        CoreOp::StoreGlobal => {
            if inst.a() != 0 {
                return Err(bail(op));
            }
            next(-1)
        }
        CoreOp::Unary => {
            if !(3..=6).contains(&inst.a()) {
                return Err(bail(op));
            }
            next(0)
        }
        CoreOp::Binary => {
            if inst.b() == NONE_B {
                let rhs = core
                    .side
                    .compound_rhs
                    .get(inst.imm() as usize)
                    .ok_or(Unsupported::Malformed("core compound rhs out of range"))?;
                if matches!(rhs, CompoundRhs::Counter) {
                    return Err(bail(op));
                }
            }
            binary_op_for(inst)?;
            if inst.b() == NONE_B {
                next(0)
            } else {
                next(-1)
            }
        }
        CoreOp::BinaryImm => {
            if inst.imm() as usize >= core.consts.len() {
                return Err(Unsupported::Malformed("core const index out of range"));
            }
            binary_op_for(inst)?;
            next(0)
        }
        CoreOp::Compare => {
            binary_op_for(inst)?;
            next(-1)
        }
        CoreOp::IncDec => {
            if inst.a() & !3 != 0 {
                return Err(bail(op));
            }
            slot_of(inst, scope)?;
            next(1)
        }
        CoreOp::UpdateValue => {
            if inst.a() & !3 != 0 {
                return Err(bail(op));
            }
            next(1)
        }
        CoreOp::Break | CoreOp::Continue => {
            let target = inst.imm() as usize;
            if target > n {
                return Err(Unsupported::Malformed("break target out of range"));
            }
            InstrInfo {
                delta: 0,
                flow: if !core.handlers.is_empty() && in_handler_region(core, at) {
                    Flow::Stop
                } else {
                    Flow::Jump(target)
                },
                arg: ArgOp::None,
            }
        }
        CoreOp::Destructure if matches!(inst.a(), 14 | 15) => {
            if inst.imm() as usize >= core.side.patterns.len() {
                return Err(Unsupported::Malformed("core pattern out of range"));
            }
            next(0)
        }
        CoreOp::NewRegExp => {
            if inst.imm() as usize >= core.side.regexps.len() {
                return Err(Unsupported::Malformed("core regexp site out of range"));
            }
            next(1)
        }
        CoreOp::Jump => InstrInfo {
            delta: 0,
            flow: Flow::Jump(target()?),
            arg: ArgOp::None,
        },
        CoreOp::JumpIfTrue => {
            let mut info = branch(target()?)?;
            info.delta = -1;
            info
        }
        CoreOp::JumpIfFalse if inst.a() == 0 => {
            let mut info = branch(target()?)?;
            info.delta = -1;
            info
        }
        // A `HoistMemberGuard`/`HoistGlobalGuard`: a pure compiler perf-guard
        // with two equivalent copies downstream. Model the guard as a real
        // branch so the compiled body takes the hoisted fast copy on a hit and
        // the general copy on a miss, exactly like the core interpreter.
        CoreOp::JumpIfFalse if matches!(inst.a(), 1 | 2) => {
            if inst.a() == 1 {
                let guard = core
                    .side
                    .member_guards
                    .get(inst.b() as usize)
                    .ok_or(Unsupported::Malformed("core member guard out of range"))?;
                for &(recv_slot, _, hoist_slot, _) in &guard.reads {
                    slot_at(recv_slot, scope)?;
                    slot_at(hoist_slot, scope)?;
                }
                for &slot in &guard.prim_slots {
                    slot_at(slot, scope)?;
                }
                for &slot in &guard.int_slots {
                    slot_at(slot, scope)?;
                }
            } else {
                let guard = core
                    .side
                    .global_guards
                    .get(inst.b() as usize)
                    .ok_or(Unsupported::Malformed("core global guard out of range"))?;
                for &(_, hoist_slot) in &guard.reads {
                    slot_at(hoist_slot, scope)?;
                }
            }
            branch(target()?)?
        }
        CoreOp::JumpIfFalse => return Err(bail(op)),
        CoreOp::JumpIfTrueKeep | CoreOp::JumpIfFalseKeep => branch(target()?)?,
        CoreOp::JumpIfCompare => {
            binary_op_for(inst)?;
            if core.side.rel_limits.get(inst.b() as usize).is_none() {
                return Err(Unsupported::Malformed("core relational limit out of range"));
            }
            let mut info = branch(target()?)?;
            info.delta = -1;
            info
        }
        CoreOp::JumpIfCompareImm => {
            binary_op_for(inst)?;
            if inst.b() as usize >= core.consts.len() {
                return Err(Unsupported::Malformed("core const index out of range"));
            }
            let mut info = branch(target()?)?;
            info.delta = -1;
            info
        }
        CoreOp::Switch => match inst.a() {
            0 => next(-1),
            1 => {
                let target = inst.imm() as usize;
                if target > n {
                    return Err(Unsupported::Malformed("switch target out of range"));
                }
                let mut info = branch(target)?;
                info.delta = -1;
                info
            }
            _ => return Err(bail(op)),
        },
        CoreOp::Completion if inst.a() <= 6 => {
            if matches!(inst.a(), 3 | 4) && inst.imm() as usize >= core.handlers.len() {
                return Err(Unsupported::Malformed(
                    "core Completion handler out of range",
                ));
            }
            next(if inst.a() == 0 { -1 } else { 0 })
        }
        CoreOp::Completion => return Err(bail(op)),
        CoreOp::FastLoopBind | CoreOp::FastLoopStore => {
            let var = *core
                .side
                .loop_vars
                .get(inst.imm() as usize)
                .ok_or(Unsupported::Malformed("core loop var out of range"))?;
            if !matches!(var, FastLoopVar::Slot(_)) {
                return Err(bail(op));
            }
            next(0)
        }
        CoreOp::FastLoopHead => {
            let head = core
                .side
                .loop_heads
                .get(inst.imm() as usize)
                .ok_or(Unsupported::Malformed("core loop head out of range"))?;
            if head.body_start > n || head.after > n {
                return Err(Unsupported::Malformed("core loop head target out of range"));
            }
            if !matches!(
                head.op,
                BinaryOp::LessThan
                    | BinaryOp::LessEqual
                    | BinaryOp::GreaterThan
                    | BinaryOp::GreaterEqual
            ) {
                return Err(bail(op));
            }
            InstrInfo {
                delta: 0,
                flow: Flow::Branch {
                    target: head.body_start,
                    fallthrough: head.after,
                },
                arg: ArgOp::None,
            }
        }
        CoreOp::PushAcc => next(1),
        CoreOp::PopAcc => next(-1),
        CoreOp::IncAcc | CoreOp::DecAcc => next(0),
        CoreOp::RunRegBody => {
            if core.side.reg_bodies.get(inst.imm() as usize).is_none() {
                return Err(Unsupported::Malformed("core register body out of range"));
            }
            next(0)
        }
        CoreOp::Call => {
            let argc = inst.a();
            if argc == NONE_A {
                if inst.b() != NONE_B || matches!(inst.imm(), CALL_APPLY | CALL_CALL) {
                    return Err(bail(op));
                }
                return Ok(InstrInfo {
                    delta: 0,
                    arg: ArgOp::Vector { new_from_base: -1 },
                    flow: Flow::Next,
                });
            }
            let argc = i32::from(argc);
            match inst.imm() {
                CALL_APPLY | CALL_CALL => {
                    // `[f, apply/call, thisArg, args..]`.
                    next(-(argc + 1))
                }
                _ => {
                    if inst.b() == NONE_B {
                        // `[this, callee, args..]`.
                        next(-(argc + 1))
                    } else {
                        slot_of(inst, scope)?;
                        // `[args..]`, callee from the frame slot.
                        next(1 - argc)
                    }
                }
            }
        }
        CoreOp::CallGlobal => {
            if inst.a() == NONE_A {
                return Err(bail(op));
            }
            let argc = u32::from(inst.a());
            if inst.b() != NONE_B {
                let slots = core.side.arg_slot_lists.get(inst.b() as usize).ok_or(
                    Unsupported::Malformed("core argument slot list out of range"),
                )?;
                if slots.len() != argc as usize {
                    return Err(Unsupported::Malformed("core argument slot list length"));
                }
                // Arguments come from the frame slots, not the stack.
                next(1)
            } else {
                next(1 - argc as i32)
            }
        }
        CoreOp::CallSlot => {
            if inst.a() == NONE_A {
                return Err(bail(op));
            }
            let argc = u32::from(inst.a());
            slot_of(inst, scope)?;
            if inst.imm() != NONE {
                let slots = core.side.arg_slot_lists.get(inst.imm() as usize).ok_or(
                    Unsupported::Malformed("core argument slot list out of range"),
                )?;
                if slots.len() != argc as usize {
                    return Err(Unsupported::Malformed("core argument slot list length"));
                }
                next(1)
            } else {
                next(1 - argc as i32)
            }
        }
        CoreOp::CallIdent => {
            if inst.a() == NONE_A {
                return Err(bail(op));
            }
            next(1 - i32::from(inst.a()))
        }
        CoreOp::CallIntrinsic => {
            if INTRINSICS.get(inst.a() as usize).is_none() {
                return Err(Unsupported::Malformed("core intrinsic out of range"));
            }
            next(-(i32::from(inst.b()) + 1))
        }
        CoreOp::Construct => {
            if inst.a() == NONE_A {
                return Ok(InstrInfo {
                    delta: 0,
                    arg: ArgOp::Vector { new_from_base: 0 },
                    flow: Flow::Next,
                });
            }
            // `[callee, args..]` -> result.
            next(-i32::from(inst.a()))
        }
        CoreOp::TailCall => {
            if inst.a() == NONE_A {
                if !matches!(inst.imm(), NONE | CALL_DIRECT_EVAL) {
                    return Err(bail(op));
                }
                return Ok(InstrInfo {
                    delta: 0,
                    arg: ArgOp::Vector { new_from_base: -2 },
                    flow: Flow::Stop,
                });
            }
            if !matches!(inst.imm(), NONE | CALL_DIRECT_EVAL) {
                return Err(bail(op));
            }
            InstrInfo {
                delta: -(i32::from(inst.a()) + 1),
                flow: Flow::Stop,
                arg: ArgOp::None,
            }
        }
        CoreOp::TaggedTemplate => {
            if core
                .side
                .template_literals
                .get(inst.imm() as usize)
                .is_none()
            {
                return Err(Unsupported::Malformed("core template literal out of range"));
            }
            InstrInfo {
                delta: 0,
                arg: ArgOp::Vector { new_from_base: -1 },
                flow: Flow::Next,
            }
        }
        CoreOp::ArgsSpread => match inst.a() {
            0 => InstrInfo {
                delta: 0,
                arg: ArgOp::Begin,
                flow: Flow::Next,
            },
            1 => InstrInfo {
                delta: 0,
                arg: ArgOp::Spread,
                flow: Flow::Next,
            },
            _ => return Err(bail(op)),
        },
        CoreOp::TemplateSub => next(0),
        CoreOp::TemplateJoin => {
            let quasis = core
                .side
                .templates
                .get(inst.imm() as usize)
                .ok_or(Unsupported::Malformed("core template out of range"))?;
            let subs = i32::try_from(quasis.len().saturating_sub(1))
                .map_err(|_| Unsupported::Malformed("core template too large"))?;
            next(1 - subs)
        }
        CoreOp::EnterTry => {
            if inst.imm() as usize >= core.handlers.len() {
                return Err(Unsupported::Malformed("core EnterTry handler out of range"));
            }
            next(0)
        }
        CoreOp::ExitTry => {
            let after = target()?;
            let (handler_index, target, _leaves) = exit_try_target(core, at, after)?;
            let handler = &core.handlers[handler_index];
            if handler.finally.is_some() && Some(target) == handler.finally {
                // Leaving a try with a finally runs the finally body, which is
                // not part of the lifted CFG: transfer to the core interpreter
                // at the `ExitTry` instruction.
                return Ok(InstrInfo {
                    delta: 0,
                    arg: ArgOp::None,
                    flow: Flow::Stop,
                });
            }
            if target > n {
                return Err(Unsupported::Malformed("core ExitTry target out of range"));
            }
            InstrInfo {
                delta: 0,
                arg: ArgOp::None,
                flow: Flow::Jump(target),
            }
        }
        CoreOp::FinallyEnd => {
            let target = finally_end_target(core, at)?;
            if target > n {
                return Err(Unsupported::Malformed(
                    "core FinallyEnd target out of range",
                ));
            }
            InstrInfo {
                delta: 0,
                arg: ArgOp::None,
                flow: Flow::Jump(target),
            }
        }
        CoreOp::Throw => InstrInfo {
            delta: -1,
            arg: ArgOp::None,
            flow: Flow::Stop,
        },
        CoreOp::ThrowReferenceError => InstrInfo {
            delta: 0,
            arg: ArgOp::None,
            flow: Flow::Stop,
        },
        CoreOp::Yield => {
            if inst.a() > 1 {
                return Err(bail(op));
            }
            InstrInfo {
                delta: -1,
                arg: ArgOp::None,
                flow: Flow::Stop,
            }
        }
        CoreOp::Await => InstrInfo {
            delta: -1,
            arg: ArgOp::None,
            flow: Flow::Stop,
        },
        CoreOp::TailCallGlobal => InstrInfo {
            delta: 1 - i32::from(inst.a()),
            flow: Flow::Stop,
            arg: ArgOp::None,
        },
        CoreOp::TailCallSlot => {
            slot_of(inst, scope)?;
            InstrInfo {
                delta: 1 - i32::from(inst.a()),
                flow: Flow::Stop,
                arg: ArgOp::None,
            }
        }
        CoreOp::TailCallSelfCheck => {
            if inst.a() == NONE_A {
                return Err(bail(op));
            }
            InstrInfo {
                delta: -(i32::from(inst.a()) + 1),
                flow: Flow::Stop,
                arg: ArgOp::None,
            }
        }
        CoreOp::Return => InstrInfo {
            delta: -1,
            flow: Flow::Stop,
            arg: ArgOp::None,
        },
        CoreOp::ReturnUndefined => InstrInfo {
            delta: 0,
            flow: Flow::Stop,
            arg: ArgOp::None,
        },
        CoreOp::Nop => next(0),
        CoreOp::Typeof if inst.a() == 0 => next(0),
        CoreOp::Typeof if inst.a() == 1 => next(1),
        // ---- object / array literals ----
        CoreOp::NewObject => match inst.a() {
            0 => next(1),
            1 => {
                let names = core.side.name_slices.get(inst.imm() as usize).ok_or(
                    Unsupported::Malformed("core object name slice out of range"),
                )?;
                let count = i32::try_from(names.len())
                    .map_err(|_| Unsupported::Malformed("core object literal too large"))?;
                next(1 - count)
            }
            _ => return Err(bail(op)),
        },
        CoreOp::ObjectKey => {
            let attrs = inst.a();
            if attrs & 1 != 0 {
                next(-2)
            } else if inst.b() == NONE_B {
                return Err(bail(op));
            } else {
                next(-1)
            }
        }
        CoreOp::ObjectSpread => next(-1),
        CoreOp::ObjectKeyToPropertyKey => next(0),
        CoreOp::NewArray => match inst.a() {
            0 => next(1),
            1 => {
                let count = inst.imm();
                let delta = i32::try_from(count)
                    .map_err(|_| Unsupported::Malformed("core array literal too large"))?;
                next(1 - delta)
            }
            _ => return Err(bail(op)),
        },
        CoreOp::ArrayElement | CoreOp::ArraySpread => next(-1),
        CoreOp::ArrayHole | CoreOp::ArrayEnd => next(0),
        // ---- closures ----
        CoreOp::CreateClosure | CoreOp::CreateArrow => {
            let site = core
                .side
                .closures
                .get(inst.imm() as usize)
                .ok_or(Unsupported::Malformed("core closure site out of range"))?;
            match site {
                ClosureSite::Declaration {
                    frame_slot,
                    context_slot,
                    ..
                } => {
                    if let Some(slot) = frame_slot {
                        slot_at(*slot, scope)?;
                    }
                    if frame_slot.is_none() && context_slot.is_none() {
                        return Err(Unsupported::Malformed(
                            "core declaration closure without a slot",
                        ));
                    }
                    next(0)
                }
                ClosureSite::Function { .. } | ClosureSite::Arrow { .. } => next(1),
                ClosureSite::MethodName { .. } | ClosureSite::AccessorName { .. } => next(0),
                ClosureSite::MethodComputed { .. } | ClosureSite::AccessorComputed { .. } => {
                    next(-1)
                }
            }
        }
        // ---- declarations / per-iteration environments ----
        CoreOp::EnterBlock => {
            let site = core
                .side
                .declarations
                .get(inst.imm() as usize)
                .ok_or(Unsupported::Malformed("core declaration site out of range"))?;
            match site {
                // A `for (using ...)` head registers disposable resources in
                // the loop environment; the JIT's `LeaveBlock` helper would
                // drop them without running their disposers (and async
                // disposal can suspend), so keep such bodies on the core
                // interpreter.
                DeclSite::Loop {
                    kind: VarDeclKind::Using | VarDeclKind::AwaitUsing,
                    ..
                } => {
                    return Err(core_refusal("using"));
                }
                DeclSite::Block(_) | DeclSite::Function(_) | DeclSite::Loop { .. } => next(0),
                DeclSite::Catch { .. }
                | DeclSite::ClassBegin { .. }
                | DeclSite::ClassFinish { .. } => return Err(bail(op)),
            }
        }
        CoreOp::LeaveBlock => next(0),
        CoreOp::PerIteration => {
            if inst.a() > 2 {
                return Err(bail(op));
            }
            if core.side.name_lists.get(inst.imm() as usize).is_none() {
                return Err(Unsupported::Malformed("core name list out of range"));
            }
            next(0)
        }
        // ---- iteration protocols ----
        CoreOp::ForInBegin | CoreOp::ForOfBegin => {
            let top = inst.b() as usize;
            let end = inst.imm() as usize;
            if top > n || end > n {
                return Err(Unsupported::Malformed("core loop boundary out of range"));
            }
            if inst.op() == CoreOp::ForOfBegin
                && inst.a() != 0
                && core
                    .side
                    .for_of_cursors
                    .get(inst.a() as usize - 1)
                    .is_none()
            {
                return Err(Unsupported::Malformed("core for-of cursor out of range"));
            }
            next(-1)
        }
        CoreOp::ForInNext => {
            let done = inst.b() as usize;
            let back = inst.imm() as usize;
            if done > n || back > n {
                return Err(Unsupported::Malformed("core for-in target out of range"));
            }
            InstrInfo {
                delta: 0,
                flow: Flow::Fetch {
                    back,
                    done,
                    push: true,
                },
                arg: ArgOp::None,
            }
        }
        CoreOp::ForOfNext => {
            let done = inst.b() as usize;
            let back = inst.imm() as usize;
            if done > n || back > n {
                return Err(Unsupported::Malformed("core for-of target out of range"));
            }
            let (push, delta) = if inst.a() == NO_FOR_OF_BIND {
                (true, 0)
            } else {
                slot_at(inst.a() as usize, scope)?;
                (false, 0)
            };
            InstrInfo {
                delta,
                flow: Flow::Fetch { back, done, push },
                arg: ArgOp::None,
            }
        }
        CoreOp::ForInBind | CoreOp::ForOfBind => match inst.a() {
            0 => {
                slot_of(inst, scope)?;
                next(-1)
            }
            1 => next(-1),
            2 => {
                if core.side.for_bindings.get(inst.imm() as usize).is_none() {
                    return Err(Unsupported::Malformed("core for binding out of range"));
                }
                next(-1)
            }
            _ => return Err(bail(op)),
        },
        CoreOp::ForInRestore | CoreOp::ForOfRestore | CoreOp::ForOfClose => next(0),
        // ---- reference machinery / identifiers / misc ----
        CoreOp::ResolveVarIdent | CoreOp::ResolveIdentStore => next(0),
        CoreOp::StoreIdent => match inst.a() {
            0 | 1 => next(0),
            2 => next(-1),
            _ => return Err(bail(op)),
        },
        CoreOp::PutVarReference => next(0),
        CoreOp::PutVarReferenceOp => {
            if inst.a() > 15 {
                return Err(bail(op));
            }
            next(-1)
        }
        CoreOp::UpdateVarReference => {
            if inst.a() & !3 != 0 {
                return Err(bail(op));
            }
            next(0)
        }
        CoreOp::PopVarReference => next(0),
        CoreOp::GetVarReference => next(1),
        CoreOp::This | CoreOp::NewTarget | CoreOp::SuperBase => next(1),
        CoreOp::SetFunctionName => next(0),
        CoreOp::UpdateMember => {
            if inst.a() & !7 != 0 {
                return Err(bail(op));
            }
            if inst.a() & 4 != 0 {
                next(-2)
            } else {
                next(-1)
            }
        }
        CoreOp::BuilderBind | CoreOp::BuilderStore => {
            slot_of(inst, scope)?;
            next(0)
        }
        _ => return Err(bail(op)),
    })
}

fn step_state(
    info: &InstrInfo,
    depth: &mut i32,
    base: &mut Option<i32>,
) -> Result<(), Unsupported> {
    match info.arg {
        ArgOp::None => *depth += info.delta,
        ArgOp::Begin => {
            if base.is_some() {
                return Err(Unsupported::Malformed("nested argument base"));
            }
            *base = Some(*depth);
            *depth += info.delta;
        }
        ArgOp::Spread => {
            let b = base.ok_or(Unsupported::Malformed("argument spread without a base"))?;
            *depth = b;
        }
        ArgOp::Vector { new_from_base } => {
            let b = base.take().ok_or(Unsupported::Malformed(
                "vector call without an argument base",
            ))?;
            *depth = b + new_from_base;
        }
    }
    if *depth < 0 {
        return Err(Unsupported::Malformed("core stack underflow"));
    }
    if let Some(b) = *base
        && *depth < b
    {
        return Err(Unsupported::Malformed("core argument base underflow"));
    }
    Ok(())
}

type StackDepths = (Vec<usize>, Vec<Option<usize>>, usize);

fn stack_depths(
    infos: &[Option<InstrInfo>],
    block_starts: &[usize],
    ends: &[usize],
    terms: &[Option<usize>],
    succs: &[Vec<usize>],
    n: usize,
) -> Result<StackDepths, Unsupported> {
    let nb = block_starts.len();
    let mut states: Vec<Option<(i32, Option<i32>)>> = vec![None; nb];
    states[0] = Some((0, None));
    loop {
        let mut changed = false;
        for bi in 0..nb {
            let Some((entry, entry_base)) = states[bi] else {
                continue;
            };
            let start = block_starts[bi];
            let end = ends[bi];
            let end_excl = terms[bi].map(|ti| ti + 1).unwrap_or(end);
            if end_excl > n {
                return Err(Unsupported::Malformed(
                    "block extends past the core program",
                ));
            }
            let mut depth = entry;
            let mut base = entry_base;
            for at in start..end_excl {
                let info =
                    infos
                        .get(at)
                        .and_then(|info| info.as_ref())
                        .ok_or(Unsupported::Malformed(
                            "unreachable core instruction in a block",
                        ))?;
                step_state(info, &mut depth, &mut base)?;
            }
            let fetch_push = terms[bi].is_some_and(|ti| {
                infos
                    .get(ti)
                    .and_then(|info| info.as_ref())
                    .is_some_and(|info| matches!(info.flow, Flow::Fetch { push: true, .. }))
            });
            for (k, &succ) in succs[bi].iter().enumerate() {
                let d = if fetch_push && k == 0 {
                    depth + 1
                } else {
                    depth
                };
                let state = (d, base);
                match states[succ] {
                    Some(existing) if existing != state => {
                        return Err(Unsupported::Malformed(
                            "core stack depth mismatch at a join",
                        ));
                    }
                    Some(_) => {}
                    None => {
                        states[succ] = Some(state);
                        changed = true;
                    }
                }
            }
        }
        if !changed {
            break;
        }
    }
    let mut out = Vec::with_capacity(nb);
    let mut bases = Vec::with_capacity(nb);
    let mut max_stack = 0usize;
    for bi in 0..nb {
        let (entry, entry_base) =
            states[bi].ok_or(Unsupported::Malformed("unreachable core block"))?;
        out.push(entry as usize);
        bases.push(entry_base.map(|b| b as usize));
        max_stack = max_stack.max(entry.max(0) as usize);
        let start = block_starts[bi];
        let end = ends[bi];
        let end_excl = terms[bi].map(|ti| ti + 1).unwrap_or(end);
        let mut depth = entry;
        let mut base = entry_base;
        for at in start..end_excl {
            let info =
                infos
                    .get(at)
                    .and_then(|info| info.as_ref())
                    .ok_or(Unsupported::Malformed(
                        "unreachable core instruction in a block",
                    ))?;
            step_state(info, &mut depth, &mut base)?;
            max_stack = max_stack.max(depth.max(0) as usize);
        }
    }
    Ok((out, bases, max_stack))
}

/// Whether core instruction `at` lies inside any handler region (try body,
/// catch body, or finally body), so an abrupt control transfer there must run
/// the VM's handler/control machinery rather than a direct compiled jump.
fn in_handler_region(core: &CoreBody, at: usize) -> bool {
    core.handlers.iter().any(|handler| {
        let end = if handler.finally.is_some() {
            handler.finally_end
        } else {
            handler.catch.map(|c| c.end).unwrap_or(handler.try_end) + 1
        };
        at >= handler.start && at < end
    })
}

/// The handler index and static target of a core `ExitTry` at `at` whose normal
/// target is `after`: the owning handler's finally when it has one, else
/// `after`.
fn exit_try_target(
    core: &CoreBody,
    at: usize,
    after: usize,
) -> Result<(usize, usize, bool), Unsupported> {
    let Some((index, handler)) = core
        .handlers
        .iter()
        .enumerate()
        .find(|(_, h)| h.try_end == at || h.catch.is_some_and(|c| c.end == at))
    else {
        return Err(Unsupported::Malformed("core ExitTry without a handler"));
    };
    let covered_end = handler.catch.map(|c| c.end).unwrap_or(handler.try_end);
    let leaves = !(handler.start <= after && after < covered_end);
    let target = if leaves {
        handler.finally.unwrap_or(after)
    } else {
        after
    };
    Ok((index, target, leaves))
}

/// The static target of a core `FinallyEnd` at `at`: the handler's
/// `finally_end` (the instruction after the `FinallyEnd`).
fn finally_end_target(core: &CoreBody, at: usize) -> Result<usize, Unsupported> {
    core.handlers
        .iter()
        .find(|h| h.finally.is_some() && h.finally_end == at + 1)
        .map(|h| h.finally_end)
        .ok_or(Unsupported::Malformed("core FinallyEnd without a handler"))
}

/// Propagate the active accumulator-loop counter frame slot through the CFG.
/// `FastLoopBind` binds the loop counter to a certified frame slot; until the
/// matching `FastLoopStore` every `PushAcc`/`PopAcc`/`IncAcc`/`DecAcc`, a
/// `FastLoopHead` with the `Counter` variable, and a `RunRegBody`'s
/// `LoadCounter`/`Counter` operands refer to that slot in the lifted model.
/// The state must agree at every join, and counter-dependent ops outside a
/// bound loop refuse the body.
fn counter_slots(
    core: &CoreBody,
    infos: &[Option<InstrInfo>],
    n: usize,
) -> Result<Vec<Option<usize>>, Unsupported> {
    let mut states: Vec<Option<Option<usize>>> = vec![None; n];
    let mut out: Vec<Option<usize>> = vec![None; n];
    if n == 0 {
        return Ok(out);
    }
    states[0] = Some(None);
    let mut work = vec![0usize];
    while let Some(at) = work.pop() {
        let input = states[at].ok_or(Unsupported::Malformed("core counter state missing"))?;
        out[at] = input;
        let inst = core.code[at];
        let op = inst.op();
        let after = match op {
            CoreOp::FastLoopBind => {
                let var = *core
                    .side
                    .loop_vars
                    .get(inst.imm() as usize)
                    .ok_or(Unsupported::Malformed("core loop var out of range"))?;
                match var {
                    FastLoopVar::Slot(slot) => Some(slot),
                    _ => return Err(bail(op)),
                }
            }
            CoreOp::FastLoopStore => {
                let var = *core
                    .side
                    .loop_vars
                    .get(inst.imm() as usize)
                    .ok_or(Unsupported::Malformed("core loop var out of range"))?;
                let FastLoopVar::Slot(slot) = var else {
                    return Err(bail(op));
                };
                if input != Some(slot) {
                    return Err(Unsupported::Malformed("core loop counter mismatch"));
                }
                None
            }
            CoreOp::FastLoopHead => {
                let head = core
                    .side
                    .loop_heads
                    .get(inst.imm() as usize)
                    .ok_or(Unsupported::Malformed("core loop head out of range"))?;
                if matches!(head.var, FastLoopVar::Counter) && input.is_none() {
                    return Err(Unsupported::Malformed("core loop counter missing"));
                }
                input
            }
            CoreOp::PushAcc | CoreOp::PopAcc | CoreOp::IncAcc | CoreOp::DecAcc => {
                if input.is_none() {
                    return Err(Unsupported::Malformed("core loop counter missing"));
                }
                input
            }
            _ => input,
        };
        let info = infos[at].ok_or(Unsupported::Malformed("unreachable core instruction"))?;
        let mut push = |succ: usize| -> Result<(), Unsupported> {
            if succ >= n {
                return Ok(());
            }
            match states[succ] {
                Some(existing) if existing != after => Err(Unsupported::Malformed(
                    "core counter slot mismatch at a join",
                )),
                Some(_) => Ok(()),
                None => {
                    states[succ] = Some(after);
                    work.push(succ);
                    Ok(())
                }
            }
        };
        match info.flow {
            Flow::Next => push(at + 1)?,
            Flow::Jump(target) => push(target)?,
            Flow::Branch {
                target,
                fallthrough,
            } => {
                push(target)?;
                push(fallthrough)?;
            }
            Flow::Fetch { back, done, .. } => {
                push(back)?;
                push(done)?;
            }
            Flow::Stop => {}
        }
    }
    for (at, info) in infos.iter().enumerate() {
        if info.is_some() && states[at].is_none() {
            return Err(Unsupported::Malformed("unreachable core counter state"));
        }
    }
    Ok(out)
}

/// Propagate the guard-proven slot types through the CFG.
///
/// A member hoist guard's hit edge proves the checked slots hold Numbers
/// (`numbers` prim slots) or exact int32s (`int_slots`). Tracking that as a
/// forward must-analysis keeps the fast copy's frame loads and arithmetic
/// typed after a guard branch, without letting the general copy's imprecise
/// stores poison the whole body (which whole-body `narrow` cannot see past).
fn slot_type_facts(
    core: &CoreBody,
    infos: &[Option<InstrInfo>],
    block_starts: &[usize],
    ends: &[usize],
    terms: &[Option<usize>],
    block_of: &[usize],
    n: usize,
) -> Vec<HashMap<usize, Type>> {
    let nb = block_starts.len();
    let mut states: Vec<Option<HashMap<usize, Type>>> = vec![None; nb];
    states[0] = Some(HashMap::new());
    let mut work = vec![0usize];
    let mut queued = vec![false; nb];
    queued[0] = true;
    while let Some(bi) = work.pop() {
        queued[bi] = false;
        let Some(start_state) = states[bi].clone() else {
            continue;
        };
        let mut cur = start_state;
        let start = block_starts[bi];
        let end = ends[bi];
        let emit_end = terms[bi].unwrap_or(end);
        for &inst in &core.code[start..emit_end] {
            kill_core_slots(core, inst, &mut cur);
        }
        let mut push = |succ: usize, facts: HashMap<usize, Type>| {
            if succ >= nb {
                return;
            }
            let changed = match &mut states[succ] {
                None => {
                    states[succ] = Some(facts);
                    true
                }
                Some(existing) => {
                    let meet: HashMap<usize, Type> = existing
                        .iter()
                        .filter_map(|(&slot, &a)| {
                            let b = *facts.get(&slot)?;
                            let ty = match (a, b) {
                                (Type::Int, Type::Int) => Type::Int,
                                (Type::Int, Type::Number)
                                | (Type::Number, Type::Int)
                                | (Type::Number, Type::Number) => Type::Number,
                                _ => return None,
                            };
                            Some((slot, ty))
                        })
                        .collect();
                    if meet != *existing {
                        *existing = meet;
                        true
                    } else {
                        false
                    }
                }
            };
            if changed && !queued[succ] {
                queued[succ] = true;
                work.push(succ);
            }
        };
        match terms[bi] {
            Some(ti) => {
                let Some(info) = infos[ti].as_ref() else {
                    continue;
                };
                let inst = core.code[ti];
                match info.flow {
                    Flow::Jump(target) => push(block_of[target], cur),
                    Flow::Branch {
                        target,
                        fallthrough,
                    } => {
                        let mut hit = cur.clone();
                        apply_guard_facts(core, inst, &mut hit);
                        // `JumpIfFalse`'s guard jumps to `target` on a miss and
                        // falls through on a hit; a plain conditional adds no facts.
                        let is_guard =
                            inst.op() == CoreOp::JumpIfFalse && matches!(inst.a(), 1 | 2);
                        if is_guard {
                            push(block_of[target], cur);
                            push(block_of[fallthrough], hit);
                        } else {
                            push(block_of[target], cur.clone());
                            push(block_of[fallthrough], cur);
                        }
                    }
                    Flow::Fetch { back, done, .. } => {
                        push(block_of[back], cur.clone());
                        push(block_of[done], cur);
                    }
                    Flow::Stop => {}
                    Flow::Next => {
                        if end < n {
                            push(block_of[end], cur);
                        }
                    }
                }
            }
            None => {
                if end < n {
                    push(block_of[end], cur);
                }
            }
        }
    }
    states
        .into_iter()
        .map(|state| state.unwrap_or_default())
        .collect()
}

/// Strengthen `facts` with the types a member hoist guard proves on its hit
/// edge (`exec::member_guard_holds`).
fn apply_guard_facts(core: &CoreBody, inst: Inst, facts: &mut HashMap<usize, Type>) {
    if inst.op() != CoreOp::JumpIfFalse || inst.a() != 1 {
        return;
    }
    let Some(guard) = core.side.member_guards.get(inst.b() as usize) else {
        return;
    };
    let mut set = |slot: usize, ty: Type| {
        let entry = facts.entry(slot).or_insert(ty);
        if matches!(
            (*entry, ty),
            (Type::Number, Type::Int) | (Type::Int, Type::Number)
        ) {
            *entry = Type::Int;
        }
    };
    if guard.numbers {
        for &slot in &guard.prim_slots {
            set(slot, Type::Number);
        }
    }
    for &slot in &guard.int_slots {
        set(slot, Type::Int);
    }
}

/// Kill the slot-type facts a core instruction invalidates by writing a frame
/// slot (or by running user code that can write locals).
fn kill_core_slots(core: &CoreBody, inst: Inst, facts: &mut HashMap<usize, Type>) {
    if facts.is_empty() {
        return;
    }
    let remove = |facts: &mut HashMap<usize, Type>, slot: usize| {
        facts.remove(&slot);
    };
    match inst.op() {
        CoreOp::StoreLocal | CoreOp::InitLocal | CoreOp::IncLocal | CoreOp::IncDec => {
            remove(facts, inst.b() as usize);
        }
        CoreOp::FastLoopBind | CoreOp::FastLoopStore => {
            if let Some(var) = core.side.loop_vars.get(inst.imm() as usize)
                && let FastLoopVar::Slot(slot) = var
            {
                remove(facts, *slot);
            }
            if inst.op() == CoreOp::FastLoopStore && inst.b() != NONE_B {
                remove(facts, inst.b() as usize);
            }
        }
        CoreOp::FastLoopHead => {
            if let Some(head) = core.side.loop_heads.get(inst.imm() as usize)
                && let FastLoopVar::Slot(slot) = head.var
            {
                remove(facts, slot);
            }
        }
        CoreOp::ForInBind | CoreOp::ForOfBind => match inst.a() {
            0 => remove(facts, inst.b() as usize),
            2 => facts.clear(),
            _ => {}
        },
        CoreOp::Destructure | CoreOp::EnterWith => facts.clear(),
        CoreOp::CreateClosure => {
            if let Some(ClosureSite::Declaration {
                frame_slot: Some(slot),
                ..
            }) = core.side.closures.get(inst.imm() as usize)
            {
                remove(facts, *slot);
            }
        }
        CoreOp::Call | CoreOp::TailCall => {
            if inst.imm() == CALL_DIRECT_EVAL {
                facts.clear();
            }
        }
        CoreOp::RunRegBody => {
            if let Some(ops) = core.side.reg_bodies.get(inst.imm() as usize) {
                for op in ops.iter() {
                    let slot = match op {
                        LeafOp::StoreReg { slot, .. }
                        | LeafOp::BinStoreReg { slot, .. }
                        | LeafOp::BinStoreNum { slot, .. }
                        | LeafOp::BinStoreInt { slot, .. }
                        | LeafOp::UpdateReg { slot, .. } => Some(*slot),
                        _ => None,
                    };
                    if let Some(slot) = slot {
                        remove(facts, slot);
                    }
                }
            }
        }
        _ => {}
    }
}

fn emit_const_value(
    builder: &mut Builder<'_>,
    block: BlockId,
    value: &crux::Value,
) -> Result<ValueId, Unsupported> {
    let (imm, ty) = constant(value)?;
    Ok(builder.emit(block, Op::Const, &[], ty, Effects::pure(), imm))
}

/// Combine two canonical-Boolean conditions into one `Op::And` value.
fn combine_and(
    builder: &mut Builder<'_>,
    block: BlockId,
    acc: Option<ValueId>,
    rhs: ValueId,
) -> ValueId {
    match acc {
        None => rhs,
        Some(lhs) => builder.emit(
            block,
            Op::And,
            &[lhs, rhs],
            Type::Bool,
            Effects::pure(),
            Imm::None,
        ),
    }
}

/// Emit the `HoistMemberGuard` probe (`Step::HoistMemberGuard`): verify the
/// primitive operand slots and probe every invariant member read, storing the
/// speculative values in the hidden hoist slots. On a hit the guarded copy
/// runs; on a miss the branch terminator takes the general copy. Mirrors
/// `exec::member_guard_holds` (and the per-step compiler's lowering).
fn emit_core_member_guard(
    builder: &mut Builder<'_>,
    block: BlockId,
    guard: &MemberGuard,
) -> Result<ValueId, Unsupported> {
    let mut cond: Option<ValueId> = None;
    let prim_mode = if guard.numbers { 1 } else { 0 };
    for &slot in &guard.prim_slots {
        let value = emit_frame_load(builder, block, slot);
        let ok = builder.emit(
            block,
            Op::HoistValueCheck,
            &[value],
            Type::Bool,
            Effects::pure(),
            Imm::Int(prim_mode),
        );
        cond = Some(combine_and(builder, block, cond, ok));
    }
    for &slot in &guard.int_slots {
        let value = emit_frame_load(builder, block, slot);
        let ok = builder.emit(
            block,
            Op::HoistValueCheck,
            &[value],
            Type::Bool,
            Effects::pure(),
            Imm::Int(2),
        );
        cond = Some(combine_and(builder, block, cond, ok));
    }
    for &(recv_slot, name, hoist_slot, strict) in &guard.reads {
        let object = emit_frame_load(builder, block, recv_slot);
        let value = builder.emit(
            block,
            Op::MemberCellProbe,
            &[object],
            Type::Unknown,
            Op::MemberCellProbe.default_effects(),
            Imm::Atom(name),
        );
        // The hoist slot is hidden scratch only the guarded copy reads; a
        // write on the miss path is unobservable.
        emit_frame_store(builder, block, hoist_slot, value);
        // Bit 2 rejects the probe's `UNINITIALIZED_BITS` miss sentinel.
        let mode = if strict { 3 } else { 0 } | 4;
        let ok = builder.emit(
            block,
            Op::HoistValueCheck,
            &[value],
            Type::Bool,
            Effects::pure(),
            Imm::Int(mode),
        );
        cond = Some(combine_and(builder, block, cond, ok));
    }
    Ok(cond.unwrap_or_else(|| {
        builder.emit(
            block,
            Op::Const,
            &[],
            Type::Bool,
            Effects::pure(),
            Imm::Bool(true),
        )
    }))
}

/// Emit the `HoistGlobalGuard` probe (`Step::HoistGlobalGuard`): gate an env
/// read on the body's unshadowed chain and probe each invariant global's data
/// cell, storing hits in the hoist slots. Mirrors `exec::global_guard_holds`.
fn emit_core_global_guard(
    builder: &mut Builder<'_>,
    block: BlockId,
    guard: &GlobalGuard,
) -> ValueId {
    let mut cond: Option<ValueId> = None;
    if guard.env {
        let clean = builder.emit(
            block,
            Op::GlobalsUnshadowed,
            &[],
            Type::Bool,
            Effects::pure(),
            Imm::None,
        );
        cond = Some(clean);
    }
    for &(name, hoist_slot) in &guard.reads {
        let value = builder.emit(
            block,
            Op::GlobalCellProbe,
            &[],
            Type::Unknown,
            Op::GlobalCellProbe.default_effects(),
            Imm::Atom(name),
        );
        emit_frame_store(builder, block, hoist_slot, value);
        let ok = builder.emit(
            block,
            Op::HoistValueCheck,
            &[value],
            Type::Bool,
            Effects::pure(),
            Imm::Int(4),
        );
        cond = Some(combine_and(builder, block, cond, ok));
    }
    cond.unwrap_or_else(|| {
        builder.emit(
            block,
            Op::Const,
            &[],
            Type::Bool,
            Effects::pure(),
            Imm::Bool(true),
        )
    })
}

fn emit_core_binary(
    builder: &mut Builder<'_>,
    block: BlockId,
    op: BinaryOp,
    left: ValueId,
    right: ValueId,
) -> Result<ValueId, Unsupported> {
    let (ir_op, negate) = match op {
        BinaryOp::NotEqual => (Op::Eq, true),
        BinaryOp::StrictNotEqual => (Op::StrictEq, true),
        BinaryOp::In => (Op::In, false),
        BinaryOp::Instanceof => (Op::Instanceof, false),
        other => (binary_op(other)?, false),
    };
    let value = builder.emit(
        block,
        ir_op,
        &[left, right],
        binary_type(ir_op),
        ir_op.default_effects(),
        Imm::None,
    );
    if negate {
        Ok(builder.emit(
            block,
            Op::Not,
            &[value],
            Type::Bool,
            Op::Not.default_effects(),
            Imm::None,
        ))
    } else {
        Ok(value)
    }
}

fn emit_limit_or_rhs(
    builder: &mut Builder<'_>,
    block: BlockId,
    rhs: &RelLimit,
) -> Result<ValueId, Unsupported> {
    Ok(match rhs {
        RelLimit::Imm(number) => builder.emit(
            block,
            Op::Const,
            &[],
            Type::Number,
            Effects::pure(),
            Imm::Float(*number),
        ),
        RelLimit::Slot(slot) => emit_frame_load(builder, block, *slot),
        RelLimit::Global(name) => builder.emit(
            block,
            Op::GlobalLoad,
            &[],
            Type::Unknown,
            Effects::call(),
            Imm::Atom(*name),
        ),
    })
}

fn emit_compound_rhs(
    builder: &mut Builder<'_>,
    block: BlockId,
    rhs: &CompoundRhs,
) -> Result<ValueId, Unsupported> {
    Ok(match rhs {
        CompoundRhs::Imm(number) => builder.emit(
            block,
            Op::Const,
            &[],
            Type::Number,
            Effects::pure(),
            Imm::Float(*number),
        ),
        CompoundRhs::Slot(slot) => emit_frame_load(builder, block, *slot),
        CompoundRhs::Global(name) => builder.emit(
            block,
            Op::GlobalLoad,
            &[],
            Type::Unknown,
            Effects::call(),
            Imm::Atom(*name),
        ),
        CompoundRhs::Counter => return Err(Unsupported::Step("core:CompoundRhsCounter".into())),
    })
}

/// Emit the test-only forced deopt guard at `at`, with the pre-instruction
/// operand stack (`stack`) mirrored so the core interpreter re-executes that
/// instruction from the exact state it would have had.
#[cfg(test)]
fn emit_core_probe(builder: &mut Builder<'_>, block: BlockId, at: usize, stack: &[ValueId]) {
    use std::sync::atomic::Ordering;
    if CORE_PROBE_IP.load(Ordering::Relaxed) != at as u32 {
        return;
    }
    let cond = builder.emit(
        block,
        Op::Const,
        &[],
        Type::Bool,
        Effects::pure(),
        Imm::Bool(false),
    );
    let mut args = Vec::with_capacity(stack.len() + 1);
    args.push(cond);
    args.extend_from_slice(stack);
    builder.emit_void(
        block,
        Op::Check,
        &args,
        Effects::pure(),
        Imm::CoreResume {
            ip: at as u32,
            depth: stack.len() as u32,
        },
    );
}

/// Assert a freshly-read value is a Number so the arithmetic consuming it can
/// lower tag-free. A wrong-type value deopts to the core interpreter at
/// `resume_ip` (the instruction after the read) with the post-read operand
/// stack `[stack..., value]` mirrored; the read already ran once, so it is not
/// repeated. Mirrors the `Step` lift's `guard_read_value`.
fn guard_core_read_value(
    builder: &mut Builder<'_>,
    block: BlockId,
    stack: &[ValueId],
    value: ValueId,
    resume_ip: usize,
) -> ValueId {
    let mut args = Vec::with_capacity(stack.len() + 2);
    args.push(value);
    args.extend_from_slice(stack);
    args.push(value);
    builder.emit(
        block,
        Op::GuardType,
        &args,
        Type::Number,
        Effects::pure(),
        Imm::CoreResume {
            ip: resume_ip as u32,
            depth: (stack.len() + 1) as u32,
        },
    )
}

#[allow(clippy::too_many_arguments)]
fn flush_args(builder: &mut Builder<'_>, block: BlockId, stack: &mut Vec<ValueId>, base: usize) {
    let pending: Vec<ValueId> = stack[base..].to_vec();
    for value in pending {
        builder.emit_void(
            block,
            Op::ArgsPush,
            &[value],
            Op::ArgsPush.default_effects(),
            Imm::None,
        );
    }
    stack.truncate(base);
}

#[allow(clippy::too_many_arguments)]
fn emit_core_inst(
    builder: &mut Builder<'_>,
    block: BlockId,
    inst: Inst,
    core: &CoreBody,
    scope: Option<&ScopeInfo>,
    at: usize,
    guard_reads: bool,
    counter: Option<usize>,
    slot_types: &HashMap<usize, Type>,
    arg_base: &mut Option<usize>,
    stack: &mut Vec<ValueId>,
) -> Result<(), Unsupported> {
    let pop = |stack: &mut Vec<ValueId>| stack.pop().ok_or(Unsupported::Stack);
    let tdz_slot = |slot: usize| tdz_slot(scope, slot);
    let slot_type = |slot: usize| slot_types.get(&slot).copied().unwrap_or(Type::Unknown);
    match inst.op() {
        CoreOp::Const => {
            let value = core
                .consts
                .get(inst.imm() as usize)
                .ok_or(Unsupported::Malformed("core const index out of range"))?;
            let v = emit_const_value(builder, block, value)?;
            stack.push(v);
        }
        CoreOp::Pop => {
            pop(stack)?;
        }
        CoreOp::Dup => {
            let top = *stack.last().ok_or(Unsupported::Stack)?;
            stack.push(top);
        }
        CoreOp::Dup2 => {
            if stack.len() < 2 {
                return Err(Unsupported::Stack);
            }
            let a = stack[stack.len() - 2];
            let b = stack[stack.len() - 1];
            stack.push(a);
            stack.push(b);
        }
        CoreOp::LoadLocal => {
            let slot = inst.b() as usize;
            if tdz_slot(slot) {
                emit_tdz_check(builder, block, slot);
            }
            stack.push(emit_frame_load_typed(builder, block, slot, slot_type(slot)));
        }
        CoreOp::StoreLocal => {
            let value = pop(stack)?;
            let slot = inst.b() as usize;
            if tdz_slot(slot) {
                emit_tdz_check(builder, block, slot);
            }
            emit_frame_store(builder, block, slot, value);
        }
        CoreOp::InitLocal => {
            let value = pop(stack)?;
            emit_frame_store(builder, block, inst.b() as usize, value);
        }
        CoreOp::IncLocal => {
            let slot = inst.b() as usize;
            let update = if inst.a() == 0 {
                UpdateOp::Decrement
            } else {
                UpdateOp::Increment
            };
            if tdz_slot(slot) {
                emit_tdz_check(builder, block, slot);
            }
            let old = emit_frame_load_typed(builder, block, slot, slot_type(slot));
            let ty = if matches!(
                builder.func().value_type(old),
                Type::Number | Type::Int | Type::Float
            ) {
                Type::Number
            } else {
                Type::Unknown
            };
            let new = builder.emit(
                block,
                Op::UpdateValue,
                &[old],
                ty,
                Op::UpdateValue.default_effects(),
                Imm::Int(update as i32),
            );
            emit_frame_store(builder, block, slot, new);
        }
        CoreOp::LoadContext => {
            let v = builder.emit(
                block,
                Op::ContextLoad,
                &[],
                Type::Unknown,
                Op::ContextLoad.default_effects(),
                Imm::Context {
                    depth: inst.a() as u32,
                    index: inst.b() as u32,
                },
            );
            let v = if guard_reads {
                guard_core_read_value(builder, block, stack, v, at + 1)
            } else {
                v
            };
            stack.push(v);
        }
        CoreOp::StoreContext => {
            let value = pop(stack)?;
            builder.emit_void(
                block,
                Op::ContextStore,
                &[value],
                Op::ContextStore.default_effects(),
                Imm::Context {
                    depth: inst.a() as u32,
                    index: inst.b() as u32,
                },
            );
        }
        CoreOp::InitContext => {
            let value = pop(stack)?;
            builder.emit_void(
                block,
                Op::ContextInit,
                &[value],
                Op::ContextInit.default_effects(),
                Imm::Context {
                    depth: 0,
                    index: inst.b() as u32,
                },
            );
        }
        CoreOp::LoadPerIteration => {
            let v = builder.emit(
                block,
                Op::PerIterLoad,
                &[],
                Type::Unknown,
                Op::PerIterLoad.default_effects(),
                Imm::Context {
                    depth: inst.a() as u32,
                    index: inst.b() as u32,
                },
            );
            stack.push(v);
        }
        CoreOp::StorePerIteration => {
            let value = pop(stack)?;
            builder.emit_void(
                block,
                Op::PerIterStore,
                &[value],
                Op::PerIterStore.default_effects(),
                Imm::Context {
                    depth: inst.a() as u32,
                    index: inst.b() as u32,
                },
            );
        }
        CoreOp::LoadIdent => {
            let v = builder.emit(
                block,
                Op::IdentLoad,
                &[],
                Type::Unknown,
                Effects::call(),
                Imm::Atom(inst.imm()),
            );
            stack.push(v);
        }
        CoreOp::GetMember => match inst.a() {
            0 => {
                let object = pop(stack)?;
                let v = super::emit_named_read(builder, block, object, inst.imm());
                stack.push(v);
            }
            1 => {
                let key = pop(stack)?;
                let object = pop(stack)?;
                let v = builder.emit(
                    block,
                    Op::ElementLoad,
                    &[object, key],
                    Type::Unknown,
                    Effects::call(),
                    Imm::None,
                );
                stack.push(v);
            }
            2 => {
                let key = pop(stack)?;
                let object = pop(stack)?;
                let _write_copy = pop(stack)?;
                let prepared = builder.emit(
                    block,
                    Op::ElementKey,
                    &[object, key],
                    Type::Unknown,
                    Op::ElementKey.default_effects(),
                    Imm::None,
                );
                let value = builder.emit(
                    block,
                    Op::ElementLoad,
                    &[object, prepared],
                    Type::Unknown,
                    Effects::call(),
                    Imm::None,
                );
                stack.push(prepared);
                stack.push(value);
            }
            _ => return Err(bail(inst.op())),
        },
        CoreOp::SetMember => match inst.a() {
            0 => {
                let value = pop(stack)?;
                let object = pop(stack)?;
                builder.emit_void(
                    block,
                    Op::MemberStore,
                    &[object, value],
                    Op::MemberStore.default_effects(),
                    Imm::Atom(inst.imm()),
                );
                // SetMember leaves the stored value as its result.
                stack.push(value);
            }
            1 => {
                let value = pop(stack)?;
                let key = pop(stack)?;
                let object = pop(stack)?;
                builder.emit_void(
                    block,
                    Op::ElementStore,
                    &[object, key, value],
                    Op::ElementStore.default_effects(),
                    Imm::None,
                );
                stack.push(value);
            }
            _ => return Err(bail(inst.op())),
        },
        CoreOp::LoadGlobal => {
            let v = builder.emit(
                block,
                Op::GlobalLoad,
                &[],
                Type::Unknown,
                Effects::call(),
                Imm::Atom(inst.imm()),
            );
            stack.push(v);
        }
        CoreOp::StoreGlobal => {
            let value = pop(stack)?;
            builder.emit_void(
                block,
                Op::GlobalStore,
                &[value],
                Effects::call(),
                Imm::Atom(inst.imm()),
            );
        }
        CoreOp::Unary => {
            let operand = pop(stack)?;
            let unary = match inst.a() {
                3 => UnaryOp::Plus,
                4 => UnaryOp::Minus,
                5 => UnaryOp::BitNot,
                6 => UnaryOp::Not,
                _ => return Err(bail(inst.op())),
            };
            let ir_op = unary_op(unary)?;
            let value = builder.emit(
                block,
                ir_op,
                &[operand],
                unary_type(ir_op),
                ir_op.default_effects(),
                Imm::None,
            );
            stack.push(value);
        }
        CoreOp::Binary => {
            let op = binary_op_for(inst)?;
            let (left, right) = if inst.b() == NONE_B {
                let left = pop(stack)?;
                let rhs = core
                    .side
                    .compound_rhs
                    .get(inst.imm() as usize)
                    .ok_or(Unsupported::Malformed("core compound rhs out of range"))?;
                let right = emit_compound_rhs(builder, block, rhs)?;
                (left, right)
            } else {
                let right = pop(stack)?;
                let left = pop(stack)?;
                (left, right)
            };
            let value = emit_core_binary(builder, block, op, left, right)?;
            stack.push(value);
        }
        CoreOp::Compare => {
            let right = pop(stack)?;
            let left = pop(stack)?;
            let op = binary_op_for(inst)?;
            let value = emit_core_binary(builder, block, op, left, right)?;
            stack.push(value);
        }
        CoreOp::BinaryImm => {
            let left = pop(stack)?;
            let value = core
                .consts
                .get(inst.imm() as usize)
                .ok_or(Unsupported::Malformed("core const index out of range"))?;
            let right = emit_const_value(builder, block, value)?;
            let op = binary_op_for(inst)?;
            let result = emit_core_binary(builder, block, op, left, right)?;
            stack.push(result);
        }
        CoreOp::Call => {
            if inst.a() == NONE_A {
                let base = arg_base.take().ok_or(Unsupported::Malformed(
                    "vector call without an argument base",
                ))?;
                if stack.len() < base {
                    return Err(Unsupported::Stack);
                }
                flush_args(builder, block, stack, base);
                if stack.len() < 2 || stack.len() != base {
                    return Err(Unsupported::Stack);
                }
                let callee = pop(stack)?;
                let this = pop(stack)?;
                let direct = i32::from(inst.imm() == CALL_DIRECT_EVAL);
                let result = builder.emit(
                    block,
                    Op::CoreCallVector,
                    &[this, callee],
                    Type::Unknown,
                    Op::CoreCallVector.default_effects(),
                    Imm::Int(direct),
                );
                stack.push(result);
                return Ok(());
            }
            let argc = usize::from(inst.a());
            match inst.imm() {
                CALL_APPLY | CALL_CALL => {
                    if stack.len() < argc + 2 {
                        return Err(Unsupported::Stack);
                    }
                    let start = stack.len() - argc;
                    let args: Vec<ValueId> = stack.drain(start..).collect();
                    let resolved = pop(stack)?;
                    let callee = pop(stack)?;
                    let mut call_args = Vec::with_capacity(argc + 2);
                    call_args.push(callee);
                    call_args.push(resolved);
                    call_args.extend(args);
                    let kind = if inst.imm() == CALL_APPLY { 0 } else { 1 };
                    let result = builder.emit(
                        block,
                        Op::CallApply,
                        &call_args,
                        Type::Unknown,
                        Effects::call(),
                        Imm::Int(kind),
                    );
                    stack.push(result);
                }
                CALL_DIRECT_EVAL if inst.b() == NONE_B => {
                    if stack.len() < argc + 2 {
                        return Err(Unsupported::Stack);
                    }
                    let start = stack.len() - argc;
                    let args: Vec<ValueId> = stack.drain(start..).collect();
                    let callee = pop(stack)?;
                    let this = pop(stack)?;
                    let mut call_args = Vec::with_capacity(argc + 2);
                    call_args.push(this);
                    call_args.push(callee);
                    call_args.extend(args);
                    let result = builder.emit(
                        block,
                        Op::CallEval,
                        &call_args,
                        Type::Unknown,
                        Effects::call(),
                        Imm::None,
                    );
                    stack.push(result);
                }
                _ if inst.b() == NONE_B => {
                    if stack.len() < argc + 2 {
                        return Err(Unsupported::Stack);
                    }
                    let start = stack.len() - argc;
                    let args: Vec<ValueId> = stack.drain(start..).collect();
                    let callee = pop(stack)?;
                    let this = pop(stack)?;
                    let mut call_args = Vec::with_capacity(argc + 2);
                    call_args.push(this);
                    call_args.push(callee);
                    call_args.extend(args);
                    let result = builder.emit(
                        block,
                        Op::Call,
                        &call_args,
                        Type::Unknown,
                        Effects::call(),
                        Imm::None,
                    );
                    stack.push(result);
                }
                _ => {
                    if stack.len() < argc {
                        return Err(Unsupported::Stack);
                    }
                    let start = stack.len() - argc;
                    let args: Vec<ValueId> = stack.drain(start..).collect();
                    let callee = emit_frame_load(builder, block, inst.b() as usize);
                    let this = builder.emit(
                        block,
                        Op::Const,
                        &[],
                        Type::Undefined,
                        Effects::pure(),
                        Imm::U64(crux::Value::Undefined.bits()),
                    );
                    let mut call_args = Vec::with_capacity(argc + 2);
                    call_args.push(this);
                    call_args.push(callee);
                    call_args.extend(args);
                    let result = builder.emit(
                        block,
                        Op::Call,
                        &call_args,
                        Type::Unknown,
                        Effects::call(),
                        Imm::None,
                    );
                    stack.push(result);
                }
            }
        }
        CoreOp::CallGlobal => {
            let argc = usize::from(inst.a());
            let args: Vec<ValueId> = if inst.b() != NONE_B {
                let slots = core.side.arg_slot_lists.get(inst.b() as usize).ok_or(
                    Unsupported::Malformed("core argument slot list out of range"),
                )?;
                let mut values = Vec::with_capacity(slots.len());
                for &slot in slots.iter() {
                    if tdz_slot(slot) {
                        emit_tdz_check(builder, block, slot);
                    }
                    values.push(emit_frame_load(builder, block, slot));
                }
                values
            } else {
                if stack.len() < argc {
                    return Err(Unsupported::Stack);
                }
                let start = stack.len() - argc;
                stack.drain(start..).collect()
            };
            let callee = builder.emit(
                block,
                Op::GlobalLoad,
                &[],
                Type::Unknown,
                Effects::call(),
                Imm::Atom(inst.imm()),
            );
            let this = builder.emit(
                block,
                Op::Const,
                &[],
                Type::Undefined,
                Effects::pure(),
                Imm::U64(crux::Value::Undefined.bits()),
            );
            let mut call_args = Vec::with_capacity(args.len() + 2);
            call_args.push(this);
            call_args.push(callee);
            call_args.extend(args);
            let result = builder.emit(
                block,
                Op::Call,
                &call_args,
                Type::Unknown,
                Effects::call(),
                Imm::None,
            );
            stack.push(result);
        }
        CoreOp::CallSlot => {
            let argc = usize::from(inst.a());
            let args: Vec<ValueId> = if inst.imm() != NONE {
                let slots = core.side.arg_slot_lists.get(inst.imm() as usize).ok_or(
                    Unsupported::Malformed("core argument slot list out of range"),
                )?;
                let mut values = Vec::with_capacity(slots.len());
                for &slot in slots.iter() {
                    if tdz_slot(slot) {
                        emit_tdz_check(builder, block, slot);
                    }
                    values.push(emit_frame_load(builder, block, slot));
                }
                values
            } else {
                if stack.len() < argc {
                    return Err(Unsupported::Stack);
                }
                let start = stack.len() - argc;
                stack.drain(start..).collect()
            };
            let callee = emit_frame_load(builder, block, inst.b() as usize);
            let this = builder.emit(
                block,
                Op::Const,
                &[],
                Type::Undefined,
                Effects::pure(),
                Imm::U64(crux::Value::Undefined.bits()),
            );
            let mut call_args = Vec::with_capacity(args.len() + 2);
            call_args.push(this);
            call_args.push(callee);
            call_args.extend(args);
            let result = builder.emit(
                block,
                Op::Call,
                &call_args,
                Type::Unknown,
                Effects::call(),
                Imm::None,
            );
            stack.push(result);
        }
        CoreOp::CallIdent => {
            if inst.a() == NONE_A {
                return Err(bail(inst.op()));
            }
            let argc = usize::from(inst.a());
            if stack.len() < argc {
                return Err(Unsupported::Stack);
            }
            let start = stack.len() - argc;
            let args: Vec<ValueId> = stack.drain(start..).collect();
            let callee = builder.emit(
                block,
                Op::IdentLoad,
                &[],
                Type::Unknown,
                Effects::call(),
                Imm::Atom(inst.imm()),
            );
            let this = builder.emit(
                block,
                Op::Const,
                &[],
                Type::Undefined,
                Effects::pure(),
                Imm::U64(crux::Value::Undefined.bits()),
            );
            let mut call_args = Vec::with_capacity(args.len() + 2);
            call_args.push(this);
            call_args.push(callee);
            call_args.extend(args);
            let result = builder.emit(
                block,
                Op::Call,
                &call_args,
                Type::Unknown,
                Effects::call(),
                Imm::None,
            );
            stack.push(result);
        }
        CoreOp::CallIntrinsic => {
            let kind = INTRINSICS
                .get(inst.a() as usize)
                .copied()
                .ok_or(Unsupported::Malformed("core intrinsic out of range"))?;
            let argc = usize::from(inst.b());
            if stack.len() < argc + 2 {
                return Err(Unsupported::Stack);
            }
            let start = stack.len() - argc;
            let args: Vec<ValueId> = stack.drain(start..).collect();
            let callee = pop(stack)?;
            let this = pop(stack)?;
            let mut call_args = Vec::with_capacity(argc + 2);
            call_args.push(this);
            call_args.push(callee);
            call_args.extend(args);
            let result = builder.emit(
                block,
                Op::Intrinsic,
                &call_args,
                Type::Unknown,
                Op::Intrinsic.default_effects(),
                Imm::Int(kind as i32),
            );
            stack.push(result);
        }
        CoreOp::Construct => {
            if inst.a() == NONE_A {
                let base = arg_base.take().ok_or(Unsupported::Malformed(
                    "vector construct without an argument base",
                ))?;
                if stack.len() < base {
                    return Err(Unsupported::Stack);
                }
                flush_args(builder, block, stack, base);
                if stack.is_empty() {
                    return Err(Unsupported::Stack);
                }
                let callee = pop(stack)?;
                let result = builder.emit(
                    block,
                    Op::CoreConstructVector,
                    &[callee],
                    Type::Unknown,
                    Op::CoreConstructVector.default_effects(),
                    Imm::None,
                );
                stack.push(result);
                return Ok(());
            }
            let argc = usize::from(inst.a());
            if stack.len() < argc + 1 {
                return Err(Unsupported::Stack);
            }
            let start = stack.len() - argc;
            let args: Vec<ValueId> = stack.drain(start..).collect();
            let callee = pop(stack)?;
            let mut call_args = Vec::with_capacity(argc + 1);
            call_args.push(callee);
            call_args.extend(args);
            let result = builder.emit(
                block,
                Op::ConstructArgs,
                &call_args,
                Type::Unknown,
                Op::ConstructArgs.default_effects(),
                Imm::None,
            );
            stack.push(result);
        }
        CoreOp::IncDec => {
            let update = if inst.a() & 1 == 0 {
                UpdateOp::Increment
            } else {
                UpdateOp::Decrement
            };
            let prefix = inst.a() & 2 != 0;
            let slot = inst.b() as usize;
            if tdz_slot(slot) {
                emit_tdz_check(builder, block, slot);
            }
            let old = emit_frame_load(builder, block, slot);
            if prefix {
                let new = builder.emit(
                    block,
                    Op::UpdateValue,
                    &[old],
                    Type::Unknown,
                    Op::UpdateValue.default_effects(),
                    Imm::Int(update as i32),
                );
                emit_frame_store(builder, block, slot, new);
                stack.push(new);
            } else {
                let new = builder.emit(
                    block,
                    Op::UpdateValueWithOld,
                    &[old],
                    Type::Unknown,
                    Op::UpdateValueWithOld.default_effects(),
                    Imm::Int(update as i32),
                );
                emit_frame_store(builder, block, slot, new);
                let old_numeric = builder.emit(
                    block,
                    Op::WorkLoad,
                    &[],
                    Type::Unknown,
                    Op::WorkLoad.default_effects(),
                    Imm::None,
                );
                stack.push(old_numeric);
            }
        }
        CoreOp::UpdateValue => {
            let update = if inst.a() & 1 == 0 {
                UpdateOp::Increment
            } else {
                UpdateOp::Decrement
            };
            let prefix = inst.a() & 2 != 0;
            let old = pop(stack)?;
            let ty = if matches!(
                builder.func().value_type(old),
                Type::Number | Type::Int | Type::Float
            ) {
                Type::Number
            } else {
                Type::Unknown
            };
            if prefix {
                let new = builder.emit(
                    block,
                    Op::UpdateValue,
                    &[old],
                    ty,
                    Op::UpdateValue.default_effects(),
                    Imm::Int(update as i32),
                );
                stack.push(new);
                stack.push(new);
            } else {
                let new = builder.emit(
                    block,
                    Op::UpdateValueWithOld,
                    &[old],
                    Type::Unknown,
                    Op::UpdateValueWithOld.default_effects(),
                    Imm::Int(update as i32),
                );
                let old_numeric = builder.emit(
                    block,
                    Op::WorkLoad,
                    &[],
                    Type::Unknown,
                    Op::WorkLoad.default_effects(),
                    Imm::None,
                );
                stack.push(old_numeric);
                stack.push(new);
            }
        }
        CoreOp::ArgsSpread => match inst.a() {
            0 => {
                builder.emit_void(
                    block,
                    Op::ArgsBase,
                    &[],
                    Op::ArgsBase.default_effects(),
                    Imm::None,
                );
                *arg_base = Some(stack.len());
            }
            1 => {
                let iterable = pop(stack)?;
                let base = arg_base.ok_or(Unsupported::Malformed(
                    "argument spread without an argument base",
                ))?;
                if stack.len() < base {
                    return Err(Unsupported::Stack);
                }
                flush_args(builder, block, stack, base);
                builder.emit_void(
                    block,
                    Op::ArgsSpread,
                    &[iterable],
                    Op::ArgsSpread.default_effects(),
                    Imm::None,
                );
            }
            _ => return Err(bail(inst.op())),
        },
        CoreOp::TemplateSub => {
            let value = pop(stack)?;
            let out = builder.emit(
                block,
                Op::StringSub,
                &[value],
                Type::Unknown,
                Op::StringSub.default_effects(),
                Imm::None,
            );
            stack.push(out);
        }
        CoreOp::TemplateJoin => {
            let quasis = core
                .side
                .templates
                .get(inst.imm() as usize)
                .ok_or(Unsupported::Malformed("core template out of range"))?;
            let subs = quasis.len().saturating_sub(1);
            if stack.len() < subs {
                return Err(Unsupported::Stack);
            }
            let start = stack.len() - subs;
            let values: Vec<ValueId> = stack.drain(start..).collect();
            let out = builder.emit(
                block,
                Op::CoreTemplateJoin,
                &values,
                Type::Unknown,
                Op::CoreTemplateJoin.default_effects(),
                Imm::CoreSite {
                    site: inst.imm(),
                    mode: 0,
                },
            );
            stack.push(out);
        }
        CoreOp::TaggedTemplate => {
            let base = arg_base.take().ok_or(Unsupported::Malformed(
                "tagged template without an argument base",
            ))?;
            if stack.len() < base {
                return Err(Unsupported::Stack);
            }
            flush_args(builder, block, stack, base);
            if stack.len() < 2 {
                return Err(Unsupported::Stack);
            }
            let tag = pop(stack)?;
            let this = pop(stack)?;
            let result = builder.emit(
                block,
                Op::CoreTaggedTemplate,
                &[this, tag],
                Type::Unknown,
                Op::CoreTaggedTemplate.default_effects(),
                Imm::CoreSite {
                    site: inst.imm(),
                    mode: 0,
                },
            );
            stack.push(result);
        }
        CoreOp::EnterTry => {
            builder.emit_void(
                block,
                Op::CoreEnterTry,
                &[],
                Op::CoreEnterTry.default_effects(),
                Imm::Int(inst.imm() as i32),
            );
        }
        CoreOp::Completion => match inst.a() {
            0 => {
                let value = pop(stack)?;
                builder.emit_void(
                    block,
                    Op::CompletionStore,
                    &[value],
                    Op::CompletionStore.default_effects(),
                    Imm::None,
                );
            }
            1 => builder.emit_void(
                block,
                Op::CompletionReset,
                &[],
                Op::CompletionReset.default_effects(),
                Imm::None,
            ),
            // The compiled model treats normalize and the statement-list
            // completion scopes as no-ops, matching the `Step` per-step
            // compiler and the `Step` opt lift: in a compiled body the
            // completion register is unobservable, and at fall-off-end `Empty`
            // and `Normal(undefined)` produce the same top-level value. Emitting
            // the list push/pop here cost a helper call per invocation because a
            // nested certified call swaps `list_stack` out (`save_scratch`).
            2 | 5 | 6 => {}
            3 => builder.emit_void(
                block,
                Op::CompletionSave,
                &[],
                Op::CompletionSave.default_effects(),
                Imm::Int(inst.imm() as i32),
            ),
            4 => builder.emit_void(
                block,
                Op::CompletionRestore,
                &[],
                Op::CompletionRestore.default_effects(),
                Imm::Int(inst.imm() as i32),
            ),
            _ => return Err(bail(inst.op())),
        },
        CoreOp::Switch if inst.a() == 0 => {
            let disc = pop(stack)?;
            builder.emit_void(
                block,
                Op::SwitchDisc,
                &[disc],
                Op::SwitchDisc.default_effects(),
                Imm::None,
            );
        }
        CoreOp::Typeof if inst.a() == 0 => {
            let value = pop(stack)?;
            let v = builder.emit(
                block,
                Op::TypeofTop,
                &[value],
                Type::String,
                Op::TypeofTop.default_effects(),
                Imm::None,
            );
            stack.push(v);
        }
        CoreOp::Typeof if inst.a() == 1 => {
            let v = builder.emit(
                block,
                Op::TypeofIdent,
                &[],
                Type::Unknown,
                Op::TypeofIdent.default_effects(),
                Imm::Atom(inst.imm()),
            );
            stack.push(v);
        }
        // ----- object / array literals -----
        CoreOp::NewObject => match inst.a() {
            0 => {
                let v = builder.emit(
                    block,
                    Op::ObjectBegin,
                    &[],
                    Type::Object,
                    Op::ObjectBegin.default_effects(),
                    Imm::None,
                );
                stack.push(v);
            }
            1 => {
                let names = core.side.name_slices.get(inst.imm() as usize).ok_or(
                    Unsupported::Malformed("core object name slice out of range"),
                )?;
                let count = names.len();
                if stack.len() < count {
                    return Err(Unsupported::Stack);
                }
                let start = stack.len() - count;
                let values: Vec<ValueId> = stack.drain(start..).collect();
                let object = builder.emit(
                    block,
                    Op::CoreObjectFast,
                    &values,
                    Type::Object,
                    Op::CoreObjectFast.default_effects(),
                    Imm::CoreSite {
                        site: inst.imm(),
                        mode: 0,
                    },
                );
                stack.push(object);
            }
            _ => return Err(bail(inst.op())),
        },
        CoreOp::ObjectKey => {
            let attrs = inst.a();
            let computed = attrs & 1 != 0;
            let set_name = attrs & 2 != 0;
            let shorthand = attrs & 4 != 0;
            if computed {
                let value = pop(stack)?;
                let key = pop(stack)?;
                let object = pop(stack)?;
                let object = builder.emit(
                    block,
                    Op::ObjectInitComputed,
                    &[object, key, value],
                    Type::Object,
                    Op::ObjectInitComputed.default_effects(),
                    Imm::Bool(set_name),
                );
                stack.push(object);
            } else if inst.b() == NONE_B {
                return Err(bail(inst.op()));
            } else {
                let value = pop(stack)?;
                let object = pop(stack)?;
                let name_c = builder.emit(
                    block,
                    Op::Const,
                    &[],
                    Type::Unknown,
                    Effects::pure(),
                    Imm::U64(inst.imm() as u64),
                );
                let set_c = builder.emit(
                    block,
                    Op::Const,
                    &[],
                    Type::Unknown,
                    Effects::pure(),
                    Imm::U64(u64::from(set_name)),
                );
                let short_c = builder.emit(
                    block,
                    Op::Const,
                    &[],
                    Type::Unknown,
                    Effects::pure(),
                    Imm::U64(u64::from(shorthand)),
                );
                let object = builder.emit(
                    block,
                    Op::ObjectInitName,
                    &[object, value, name_c, set_c, short_c],
                    Type::Object,
                    Op::ObjectInitName.default_effects(),
                    Imm::None,
                );
                stack.push(object);
            }
        }
        CoreOp::ObjectSpread => {
            let from = pop(stack)?;
            let object = pop(stack)?;
            let object = builder.emit(
                block,
                Op::ObjectSpread,
                &[object, from],
                Type::Object,
                Op::ObjectSpread.default_effects(),
                Imm::None,
            );
            stack.push(object);
        }
        CoreOp::ObjectKeyToPropertyKey => {
            let key = pop(stack)?;
            let v = builder.emit(
                block,
                Op::ObjectKeyToPropertyKey,
                &[key],
                Type::Unknown,
                Op::ObjectKeyToPropertyKey.default_effects(),
                Imm::None,
            );
            stack.push(v);
        }
        CoreOp::NewArray => match inst.a() {
            0 => {
                let v = builder.emit(
                    block,
                    Op::ArrayBegin,
                    &[],
                    Type::Object,
                    Op::ArrayBegin.default_effects(),
                    Imm::None,
                );
                stack.push(v);
            }
            1 => {
                let count = inst.imm() as usize;
                if stack.len() < count {
                    return Err(Unsupported::Stack);
                }
                let start = stack.len() - count;
                let values: Vec<ValueId> = stack.drain(start..).collect();
                let array = builder.emit(
                    block,
                    Op::NewArray,
                    &values,
                    Type::Object,
                    Op::NewArray.default_effects(),
                    Imm::None,
                );
                stack.push(array);
            }
            _ => return Err(bail(inst.op())),
        },
        CoreOp::ArrayElement => {
            let value = pop(stack)?;
            let array = pop(stack)?;
            let v = builder.emit(
                block,
                Op::ArrayElement,
                &[array, value],
                Type::Object,
                Op::ArrayElement.default_effects(),
                Imm::None,
            );
            stack.push(v);
        }
        CoreOp::ArraySpread => {
            let iterable = pop(stack)?;
            let array = pop(stack)?;
            let v = builder.emit(
                block,
                Op::ArraySpread,
                &[array, iterable],
                Type::Object,
                Op::ArraySpread.default_effects(),
                Imm::None,
            );
            stack.push(v);
        }
        CoreOp::ArrayHole => {
            builder.emit_void(
                block,
                Op::ArrayHole,
                &[],
                Op::ArrayHole.default_effects(),
                Imm::None,
            );
        }
        CoreOp::ArrayEnd => {
            let array = pop(stack)?;
            let v = builder.emit(
                block,
                Op::ArrayEnd,
                &[array],
                Type::Object,
                Op::ArrayEnd.default_effects(),
                Imm::None,
            );
            stack.push(v);
        }
        // ----- closures -----
        CoreOp::CreateClosure | CoreOp::CreateArrow => {
            let site = core
                .side
                .closures
                .get(inst.imm() as usize)
                .ok_or(Unsupported::Malformed("core closure site out of range"))?;
            match site {
                ClosureSite::Declaration {
                    frame_slot,
                    context_slot,
                    ..
                } => {
                    let value = builder.emit(
                        block,
                        Op::CoreClosure,
                        &[],
                        Type::Unknown,
                        Op::CoreClosure.default_effects(),
                        Imm::CoreSite {
                            site: inst.imm(),
                            mode: 0,
                        },
                    );
                    if let Some(slot) = frame_slot {
                        emit_frame_store(builder, block, *slot, value);
                    } else if let Some(index) = context_slot {
                        builder.emit_void(
                            block,
                            Op::ContextInit,
                            &[value],
                            Op::ContextInit.default_effects(),
                            Imm::Context {
                                depth: 0,
                                index: *index as u32,
                            },
                        );
                    } else {
                        return Err(Unsupported::Malformed(
                            "core declaration closure without a slot",
                        ));
                    }
                }
                ClosureSite::Function { .. } | ClosureSite::Arrow { .. } => {
                    let value = builder.emit(
                        block,
                        Op::CoreClosure,
                        &[],
                        Type::Unknown,
                        Op::CoreClosure.default_effects(),
                        Imm::CoreSite {
                            site: inst.imm(),
                            mode: 0,
                        },
                    );
                    stack.push(value);
                }
                ClosureSite::MethodName { .. } | ClosureSite::AccessorName { .. } => {
                    let object = pop(stack)?;
                    let value = builder.emit(
                        block,
                        Op::CoreClosure,
                        &[object],
                        Type::Object,
                        Op::CoreClosure.default_effects(),
                        Imm::CoreSite {
                            site: inst.imm(),
                            mode: 0,
                        },
                    );
                    stack.push(value);
                }
                ClosureSite::MethodComputed { .. } | ClosureSite::AccessorComputed { .. } => {
                    let key = pop(stack)?;
                    let object = pop(stack)?;
                    let value = builder.emit(
                        block,
                        Op::CoreClosure,
                        &[object, key],
                        Type::Object,
                        Op::CoreClosure.default_effects(),
                        Imm::CoreSite {
                            site: inst.imm(),
                            mode: 0,
                        },
                    );
                    stack.push(value);
                }
            }
        }
        // ----- declarations / per-iteration environments -----
        CoreOp::EnterBlock => {
            builder.emit_void(
                block,
                Op::CoreEnterBlock,
                &[],
                Op::CoreEnterBlock.default_effects(),
                Imm::CoreSite {
                    site: inst.imm(),
                    mode: 0,
                },
            );
        }
        CoreOp::LeaveBlock => {
            builder.emit_void(
                block,
                Op::LeaveBlock,
                &[],
                Op::LeaveBlock.default_effects(),
                Imm::None,
            );
        }
        CoreOp::PerIteration => {
            builder.emit_void(
                block,
                Op::CorePerIteration,
                &[],
                Op::CorePerIteration.default_effects(),
                Imm::CoreSite {
                    site: inst.imm(),
                    mode: u32::from(inst.a()),
                },
            );
        }
        // ----- iteration protocols -----
        CoreOp::ForInBegin | CoreOp::ForOfBegin => {
            let rhs = pop(stack)?;
            let helper = if inst.op() == CoreOp::ForInBegin {
                Op::CoreForInBegin
            } else {
                Op::CoreForOfBegin
            };
            let cursor = if inst.op() == CoreOp::ForOfBegin && inst.a() != 0 {
                let (array_slot, index_slot) = *core
                    .side
                    .for_of_cursors
                    .get(inst.a() as usize - 1)
                    .ok_or(Unsupported::Malformed("core for-of cursor out of range"))?;
                (array_slot as u32, index_slot as u32)
            } else {
                (u32::MAX, u32::MAX)
            };
            builder.emit_void(
                block,
                helper,
                &[rhs],
                helper.default_effects(),
                Imm::CoreIndices {
                    first: inst.b() as u32,
                    second: inst.imm(),
                    cursor,
                },
            );
        }
        CoreOp::ForInBind | CoreOp::ForOfBind => {
            let value = pop(stack)?;
            match inst.a() {
                0 => {
                    emit_frame_store(builder, block, inst.b() as usize, value);
                }
                1 => {
                    builder.emit_void(
                        block,
                        Op::GlobalStore,
                        &[value],
                        Effects::call(),
                        Imm::Atom(inst.imm()),
                    );
                }
                2 => {
                    builder.emit_void(
                        block,
                        Op::CoreForBinding,
                        &[value],
                        Op::CoreForBinding.default_effects(),
                        Imm::CoreSite {
                            site: inst.imm(),
                            mode: 0,
                        },
                    );
                }
                _ => return Err(bail(inst.op())),
            }
        }
        CoreOp::ForInRestore | CoreOp::ForOfRestore => {
            builder.emit_void(
                block,
                Op::CoreRestorePerIteration,
                &[],
                Op::CoreRestorePerIteration.default_effects(),
                Imm::None,
            );
        }
        CoreOp::ForOfClose => {
            builder.emit_void(
                block,
                Op::ForOfClose,
                &[],
                Op::ForOfClose.default_effects(),
                Imm::None,
            );
        }
        // ----- reference machinery and identifiers -----
        CoreOp::ResolveVarIdent => {
            builder.emit_void(
                block,
                Op::ResolveVarIdent,
                &[],
                Op::ResolveVarIdent.default_effects(),
                Imm::Atom(inst.imm()),
            );
        }
        CoreOp::ResolveIdentStore => {
            builder.emit_void(
                block,
                Op::ResolveIdentStore,
                &[],
                Op::ResolveIdentStore.default_effects(),
                Imm::Atom(inst.imm()),
            );
        }
        CoreOp::StoreIdent => {
            let name = inst.imm();
            match inst.a() {
                1 => {
                    let value = pop(stack)?;
                    let v = builder.emit(
                        block,
                        Op::StoreIdent,
                        &[value],
                        Type::Unknown,
                        Op::StoreIdent.default_effects(),
                        Imm::Atom(name),
                    );
                    stack.push(v);
                }
                0 | 2 => {
                    let value = pop(stack)?;
                    if inst.a() == 2 {
                        let _old = pop(stack)?;
                    }
                    builder.emit_void(
                        block,
                        Op::ResolveVarIdent,
                        &[],
                        Op::ResolveVarIdent.default_effects(),
                        Imm::Atom(name),
                    );
                    let v = builder.emit(
                        block,
                        Op::PutVarReference,
                        &[value],
                        Type::Unknown,
                        Op::PutVarReference.default_effects(),
                        Imm::None,
                    );
                    stack.push(v);
                }
                _ => return Err(bail(inst.op())),
            }
        }
        CoreOp::PutVarReference => {
            let value = pop(stack)?;
            let v = builder.emit(
                block,
                Op::PutVarReference,
                &[value],
                Type::Unknown,
                Op::PutVarReference.default_effects(),
                Imm::None,
            );
            stack.push(v);
        }
        CoreOp::PutVarReferenceOp => {
            if inst.a() > 15 {
                return Err(bail(inst.op()));
            }
            let value = pop(stack)?;
            let old = pop(stack)?;
            let v = builder.emit(
                block,
                Op::PutVarReferenceOp,
                &[old, value],
                Type::Unknown,
                Op::PutVarReferenceOp.default_effects(),
                Imm::Int(inst.a() as i32),
            );
            stack.push(v);
        }
        CoreOp::UpdateVarReference => {
            if inst.a() & !3 != 0 {
                return Err(bail(inst.op()));
            }
            let old = pop(stack)?;
            let v = builder.emit(
                block,
                Op::UpdateVarReference,
                &[old],
                Type::Unknown,
                Op::UpdateVarReference.default_effects(),
                Imm::Int(inst.a() as i32),
            );
            stack.push(v);
        }
        CoreOp::PopVarReference => {
            builder.emit_void(
                block,
                Op::PopVarReference,
                &[],
                Op::PopVarReference.default_effects(),
                Imm::None,
            );
        }
        CoreOp::GetVarReference => {
            let v = builder.emit(
                block,
                Op::GetVarReference,
                &[],
                Type::Unknown,
                Op::GetVarReference.default_effects(),
                Imm::None,
            );
            stack.push(v);
        }
        CoreOp::This => {
            let v = builder.emit(
                block,
                Op::ThisValue,
                &[],
                Type::Unknown,
                Op::ThisValue.default_effects(),
                Imm::None,
            );
            stack.push(v);
        }
        CoreOp::NewTarget => {
            let v = builder.emit(
                block,
                Op::NewTarget,
                &[],
                Type::Unknown,
                Op::NewTarget.default_effects(),
                Imm::None,
            );
            stack.push(v);
        }
        CoreOp::SuperBase => {
            let v = builder.emit(
                block,
                Op::GetSuperBase,
                &[],
                Type::Unknown,
                Op::GetSuperBase.default_effects(),
                Imm::None,
            );
            stack.push(v);
        }
        CoreOp::SetFunctionName => {
            let value = pop(stack)?;
            let v = builder.emit(
                block,
                Op::SetFunctionName,
                &[value],
                Type::Unknown,
                Op::SetFunctionName.default_effects(),
                Imm::Atom(inst.imm()),
            );
            stack.push(v);
        }
        CoreOp::UpdateMember => {
            let a = inst.a();
            if a & !7 != 0 {
                return Err(bail(inst.op()));
            }
            if a & 4 != 0 {
                let old = pop(stack)?;
                let key = pop(stack)?;
                let object = pop(stack)?;
                let v = builder.emit(
                    block,
                    Op::UpdateMemberComputed,
                    &[object, key, old],
                    Type::Unknown,
                    Op::UpdateMemberComputed.default_effects(),
                    Imm::Int(a as i32),
                );
                stack.push(v);
            } else {
                let old = pop(stack)?;
                let object = pop(stack)?;
                let v = builder.emit(
                    block,
                    Op::MemberUpdate,
                    &[object, old],
                    Type::Unknown,
                    Op::MemberUpdate.default_effects(),
                    Imm::MemberUpdate {
                        name: inst.imm(),
                        op: (a & 1) as i32,
                        prefix: a & 2 != 0,
                    },
                );
                stack.push(v);
            }
        }
        CoreOp::BuilderBind | CoreOp::BuilderStore => {
            let slot = slot_of(inst, scope)?;
            let op = if inst.op() == CoreOp::BuilderBind {
                Op::BuilderBind
            } else {
                Op::BuilderStore
            };
            builder.emit_void(block, op, &[], op.default_effects(), Imm::Slot(slot as u32));
        }
        CoreOp::Destructure if matches!(inst.a(), 14 | 15) => {
            let value = pop(stack)?;
            let site = inst.imm();
            if site as usize >= core.side.patterns.len() {
                return Err(Unsupported::Malformed("core pattern out of range"));
            }
            let v = builder.emit(
                block,
                Op::CoreBindPattern,
                &[value],
                Type::Unknown,
                Op::CoreBindPattern.default_effects(),
                Imm::CoreSite {
                    site,
                    mode: u32::from(inst.a() == 15),
                },
            );
            stack.push(v);
        }
        CoreOp::NewRegExp => {
            let site = inst.imm();
            if site as usize >= core.side.regexps.len() {
                return Err(Unsupported::Malformed("core regexp site out of range"));
            }
            let v = builder.emit(
                block,
                Op::CoreRegExpLiteral,
                &[],
                Type::Unknown,
                Op::CoreRegExpLiteral.default_effects(),
                Imm::CoreSite { site, mode: 0 },
            );
            stack.push(v);
        }
        CoreOp::Nop => {}
        CoreOp::PushAcc => {
            let slot = counter.ok_or(Unsupported::Malformed("core loop counter missing"))?;
            let value = emit_frame_load(builder, block, slot);
            stack.push(value);
        }
        CoreOp::PopAcc => {
            let slot = counter.ok_or(Unsupported::Malformed("core loop counter missing"))?;
            let value = pop(stack)?;
            emit_frame_store(builder, block, slot, value);
        }
        CoreOp::IncAcc | CoreOp::DecAcc => {
            let slot = counter.ok_or(Unsupported::Malformed("core loop counter missing"))?;
            let old = emit_frame_load(builder, block, slot);
            let one = builder.emit(
                block,
                Op::Const,
                &[],
                Type::Number,
                Effects::pure(),
                Imm::Float(1.0),
            );
            let op = if inst.op() == CoreOp::IncAcc {
                Op::Add
            } else {
                Op::Sub
            };
            let new = builder.emit(
                block,
                op,
                &[old, one],
                Type::Unknown,
                op.default_effects(),
                Imm::None,
            );
            emit_frame_store(builder, block, slot, new);
        }
        CoreOp::FastLoopBind | CoreOp::FastLoopStore => {
            // The lifted model keeps the acc-loop counter in its binding frame
            // slot (updated through the loop head), so the interpreter's
            // dedicated-field seed/write-back need no IR op.
        }
        CoreOp::RunRegBody => {
            let ops = core
                .side
                .reg_bodies
                .get(inst.imm() as usize)
                .ok_or(Unsupported::Malformed("core register body out of range"))?;
            emit_core_reg_body(builder, block, ops.as_ref(), counter, Some(slot_types))?;
        }
        other => return Err(bail(other)),
    }
    Ok(())
}

/// Emit one `Op::RunRegBody`'s leaf program as the readable SSA ops of the
/// shared register-body lift, with no Step-indexed guards: a core body's
/// deopt sites must resume at core instruction boundaries, so the core lift
/// keeps this program exact (and guard-free). The accumulator starts undefined
/// and its final value is dead (core ops never observe it); internal spills
/// must balance.
fn emit_core_reg_body(
    builder: &mut Builder<'_>,
    block: BlockId,
    ops: &[LeafOp],
    counter: Option<usize>,
    slot_types: Option<&HashMap<usize, Type>>,
) -> Result<(), Unsupported> {
    let mut acc = builder.emit(
        block,
        Op::Const,
        &[],
        Type::Undefined,
        Effects::pure(),
        Imm::U64(crux::Value::Undefined.bits()),
    );
    let mut spill: Vec<ValueId> = Vec::new();
    for op in ops {
        acc = match op {
            LeafOp::BuilderAppend { slot } => {
                builder.emit_void(
                    block,
                    Op::BuilderAppend,
                    &[acc],
                    Op::BuilderAppend.default_effects(),
                    Imm::Slot(*slot as u32),
                );
                acc
            }
            LeafOp::BuilderLength { slot } => builder.emit(
                block,
                Op::BuilderLength,
                &[],
                Type::Unknown,
                Op::BuilderLength.default_effects(),
                Imm::Slot(*slot as u32),
            ),
            LeafOp::LoadContext { depth, index } => builder.emit(
                block,
                Op::ContextLoad,
                &[],
                Type::Unknown,
                Op::ContextLoad.default_effects(),
                Imm::Context {
                    depth: *depth,
                    index: *index,
                },
            ),
            LeafOp::BinRemConst { divisor } => {
                let divisor = builder.emit(
                    block,
                    Op::Const,
                    &[],
                    Type::Number,
                    Effects::pure(),
                    Imm::Float(f64::from(*divisor)),
                );
                builder.emit(
                    block,
                    Op::Mod,
                    &[acc, divisor],
                    Type::Number,
                    Op::Mod.default_effects(),
                    Imm::None,
                )
            }
            _ => super::emit_leaf_op(
                builder, block, op, acc, counter, &mut spill, None, slot_types,
            )?,
        };
    }
    if !spill.is_empty() {
        return Err(Unsupported::Malformed(
            "core register body left spilled values",
        ));
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn emit_core_interp(builder: &mut Builder<'_>, block: BlockId, at: usize, stack: &[ValueId]) {
    let cond = builder.emit(
        block,
        Op::Const,
        &[],
        Type::Bool,
        Effects::pure(),
        Imm::Bool(false),
    );
    let mut args = Vec::with_capacity(stack.len() + 1);
    args.push(cond);
    args.extend_from_slice(stack);
    builder.emit_void(
        block,
        Op::Check,
        &args,
        Effects::pure(),
        Imm::CoreInterp {
            ip: at as u32,
            depth: stack.len() as u32,
        },
    );
    builder.term(block, Term::Return(None));
}

#[allow(clippy::too_many_arguments)]
fn emit_core_term(
    builder: &mut Builder<'_>,
    block: BlockId,
    inst: Inst,
    core: &CoreBody,
    scope: Option<&ScopeInfo>,
    block_of: &[usize],
    counter: Option<usize>,
    slot_types: &HashMap<usize, Type>,
    arg_base: &mut Option<usize>,
    stack: &mut Vec<ValueId>,
    at: usize,
) -> Result<(), Unsupported> {
    let pop = |stack: &mut Vec<ValueId>| stack.pop().ok_or(Unsupported::Stack);
    let tdz_slot = |slot: usize| tdz_slot(scope, slot);
    let slot_type = |slot: usize| slot_types.get(&slot).copied().unwrap_or(Type::Unknown);
    match inst.op() {
        CoreOp::Jump => {
            let target = block_of[inst.jump_target(at)] as BlockId;
            let args = edge_args(builder.func(), target, stack);
            builder.term(block, Term::Jump { target, args });
        }
        CoreOp::Break | CoreOp::Continue => {
            if !core.handlers.is_empty() && in_handler_region(core, at) {
                emit_core_interp(builder, block, at, stack);
                return Ok(());
            }
            let target = block_of[inst.imm() as usize] as BlockId;
            let args = edge_args(builder.func(), target, stack);
            builder.term(block, Term::Jump { target, args });
        }
        CoreOp::Throw | CoreOp::ThrowReferenceError => {
            emit_core_interp(builder, block, at, stack);
        }
        CoreOp::Yield | CoreOp::Await => {
            let value = pop(stack)?;
            let mut args = Vec::with_capacity(stack.len() + 1);
            args.push(value);
            args.extend_from_slice(stack);
            let mode = if inst.op() == CoreOp::Await {
                2
            } else {
                u32::from(inst.a() & 1)
            };
            let result = builder.emit(
                block,
                Op::CoreSuspend,
                &args,
                Type::Unknown,
                Op::CoreSuspend.default_effects(),
                Imm::CoreSuspend {
                    ip: (at + 1) as u32,
                    mode,
                },
            );
            builder.term(block, Term::Return(Some(result)));
        }
        CoreOp::ExitTry => {
            let after = inst.jump_target(at);
            let (handler_index, target, leaves) = exit_try_target(core, at, after)?;
            let handler = &core.handlers[handler_index];
            if handler.finally.is_some() && Some(target) == handler.finally {
                emit_core_interp(builder, block, at, stack);
                return Ok(());
            }
            if !stack.is_empty() {
                return Err(core_refusal("exit-try-stack"));
            }
            let fast_exit = handler.finally.is_none() && leaves;
            let handler = handler_index;
            let target_block = block_of[target] as BlockId;
            builder.emit_void(
                block,
                Op::CoreExitTry,
                &[],
                Op::CoreExitTry.default_effects(),
                Imm::CoreTry {
                    ip: (at + 1) as u32,
                    after: after as u32,
                    handler: handler as u32,
                    target: target as u32,
                    fast_exit,
                },
            );
            let args = edge_args(builder.func(), target_block, stack);
            builder.term(
                block,
                Term::Jump {
                    target: target_block,
                    args,
                },
            );
        }
        CoreOp::FinallyEnd => {
            if !stack.is_empty() {
                return Err(core_refusal("finally-end-stack"));
            }
            let target = finally_end_target(core, at)?;
            let target_block = block_of[target] as BlockId;
            builder.emit_void(
                block,
                Op::CoreFinallyEnd,
                &[],
                Op::CoreFinallyEnd.default_effects(),
                Imm::CoreTryEnd {
                    ip: (at + 1) as u32,
                    target: target as u32,
                },
            );
            let args = edge_args(builder.func(), target_block, stack);
            builder.term(
                block,
                Term::Jump {
                    target: target_block,
                    args,
                },
            );
        }
        CoreOp::JumpIfFalse if inst.a() != 0 => {
            let cond = if inst.a() == 1 {
                let guard = core
                    .side
                    .member_guards
                    .get(inst.b() as usize)
                    .ok_or(Unsupported::Malformed("core member guard out of range"))?;
                emit_core_member_guard(builder, block, guard)?
            } else {
                let guard = core
                    .side
                    .global_guards
                    .get(inst.b() as usize)
                    .ok_or(Unsupported::Malformed("core global guard out of range"))?;
                emit_core_global_guard(builder, block, guard)
            };
            let target_block = block_of[inst.jump_target(at)] as BlockId;
            let fall_block = block_of[at + 1] as BlockId;
            let then_args = edge_args(builder.func(), fall_block, stack);
            let else_args = edge_args(builder.func(), target_block, stack);
            builder.term(
                block,
                Term::Branch {
                    cond,
                    then_block: fall_block,
                    then_args,
                    else_block: target_block,
                    else_args,
                },
            );
        }
        CoreOp::JumpIfTrue | CoreOp::JumpIfFalse => {
            let cond = pop(stack)?;
            let target_block = block_of[inst.jump_target(at)] as BlockId;
            let fall_block = block_of[at + 1] as BlockId;
            let jump_when_true = inst.op() == CoreOp::JumpIfTrue;
            let (then_block, else_block) = if jump_when_true {
                (target_block, fall_block)
            } else {
                (fall_block, target_block)
            };
            let then_args = edge_args(builder.func(), then_block, stack);
            let else_args = edge_args(builder.func(), else_block, stack);
            builder.term(
                block,
                Term::Branch {
                    cond,
                    then_block,
                    then_args,
                    else_block,
                    else_args,
                },
            );
        }
        CoreOp::JumpIfTrueKeep | CoreOp::JumpIfFalseKeep => {
            let cond = *stack.last().ok_or(Unsupported::Stack)?;
            let target_block = block_of[inst.jump_target(at)] as BlockId;
            let fall_block = block_of[at + 1] as BlockId;
            let jump_when_true = inst.op() == CoreOp::JumpIfTrueKeep;
            let (then_block, else_block) = if jump_when_true {
                (target_block, fall_block)
            } else {
                (fall_block, target_block)
            };
            let then_args = edge_args(builder.func(), then_block, stack);
            let else_args = edge_args(builder.func(), else_block, stack);
            builder.term(
                block,
                Term::Branch {
                    cond,
                    then_block,
                    then_args,
                    else_block,
                    else_args,
                },
            );
        }
        CoreOp::JumpIfCompare => {
            let left = pop(stack)?;
            let limit = core
                .side
                .rel_limits
                .get(inst.b() as usize)
                .ok_or(Unsupported::Malformed("core relational limit out of range"))?;
            let right = emit_limit_or_rhs(builder, block, limit)?;
            let op = binary_op_for(inst)?;
            let cond = emit_core_binary(builder, block, op, left, right)?;
            let target_block = block_of[inst.jump_target(at)] as BlockId;
            let fall_block = block_of[at + 1] as BlockId;
            let then_args = edge_args(builder.func(), target_block, stack);
            let else_args = edge_args(builder.func(), fall_block, stack);
            builder.term(
                block,
                Term::Branch {
                    cond,
                    then_block: target_block,
                    then_args,
                    else_block: fall_block,
                    else_args,
                },
            );
        }
        CoreOp::JumpIfCompareImm => {
            let left = pop(stack)?;
            let value = core
                .consts
                .get(inst.b() as usize)
                .ok_or(Unsupported::Malformed("core const index out of range"))?;
            let right = emit_const_value(builder, block, value)?;
            let op = binary_op_for(inst)?;
            let cond = emit_core_binary(builder, block, op, left, right)?;
            let target_block = block_of[inst.jump_target(at)] as BlockId;
            let fall_block = block_of[at + 1] as BlockId;
            let then_args = edge_args(builder.func(), target_block, stack);
            let else_args = edge_args(builder.func(), fall_block, stack);
            builder.term(
                block,
                Term::Branch {
                    cond,
                    then_block: target_block,
                    then_args,
                    else_block: fall_block,
                    else_args,
                },
            );
        }
        CoreOp::ForInNext => {
            let back = inst.imm() as usize;
            let done = inst.b() as usize;
            let value = builder.emit(
                block,
                Op::ForInNext,
                &[],
                Type::Unknown,
                Op::ForInNext.default_effects(),
                Imm::None,
            );
            let undef = builder.emit(
                block,
                Op::Const,
                &[],
                Type::Undefined,
                Effects::pure(),
                Imm::U64(crux::Value::Undefined.bits()),
            );
            let is_undef = builder.emit(
                block,
                Op::StrictEq,
                &[value, undef],
                Type::Bool,
                Effects::pure(),
                Imm::None,
            );
            let cond = builder.emit(
                block,
                Op::Not,
                &[is_undef],
                Type::Bool,
                Effects::pure(),
                Imm::None,
            );
            let back_block = block_of[back] as BlockId;
            let done_block = block_of[done] as BlockId;
            let mut back_stack = stack.clone();
            back_stack.push(value);
            let then_args = edge_args(builder.func(), back_block, &back_stack);
            let else_args = edge_args(builder.func(), done_block, stack);
            builder.term(
                block,
                Term::Branch {
                    cond,
                    then_block: back_block,
                    then_args,
                    else_block: done_block,
                    else_args,
                },
            );
        }
        CoreOp::ForOfNext => {
            let back = inst.imm() as usize;
            let done = inst.b() as usize;
            let back_block = block_of[back] as BlockId;
            let done_block = block_of[done] as BlockId;
            if inst.a() == NO_FOR_OF_BIND {
                let cond = builder.emit(
                    block,
                    Op::CoreForOfNextStack,
                    &[],
                    Type::Bool,
                    Op::CoreForOfNextStack.default_effects(),
                    Imm::None,
                );
                let value = builder.emit(
                    block,
                    Op::WorkLoad,
                    &[],
                    Type::Unknown,
                    Op::WorkLoad.default_effects(),
                    Imm::None,
                );
                let mut back_stack = stack.clone();
                back_stack.push(value);
                let then_args = edge_args(builder.func(), back_block, &back_stack);
                let else_args = edge_args(builder.func(), done_block, stack);
                builder.term(
                    block,
                    Term::Branch {
                        cond,
                        then_block: back_block,
                        then_args,
                        else_block: done_block,
                        else_args,
                    },
                );
            } else {
                let slot = inst.a() as u32;
                // A body with handlers can transfer to the core interpreter mid-
                // iteration (a throw or helper error caught by its `try`). The
                // fused array cursor keeps the iterator index in frame slots
                // and lags `vm.for_of_stack`; synchronize through the shared
                // `for_of_advance` helper instead so the interpreter resumes
                // the same iteration.
                let can_transfer = !core.handlers.is_empty()
                    || core
                        .code
                        .iter()
                        .any(|inst| matches!(inst.op(), CoreOp::Yield | CoreOp::Await));
                let cursor = if !can_transfer {
                    match core.side.for_of_bind_cursor(at) {
                        Some((array_slot, index_slot)) => (array_slot as u32, index_slot as u32),
                        None => (u32::MAX, u32::MAX),
                    }
                } else {
                    (u32::MAX, u32::MAX)
                };
                let cond = builder.emit(
                    block,
                    Op::ForOfNextBindLocal,
                    &[],
                    Type::Bool,
                    Op::ForOfNextBindLocal.default_effects(),
                    Imm::ForOfBind { slot, cursor },
                );
                let then_args = edge_args(builder.func(), back_block, stack);
                let else_args = edge_args(builder.func(), done_block, stack);
                builder.term(
                    block,
                    Term::Branch {
                        cond,
                        then_block: back_block,
                        then_args,
                        else_block: done_block,
                        else_args,
                    },
                );
            }
        }
        CoreOp::Switch if inst.a() == 1 => {
            let test = pop(stack)?;
            let target = inst.imm() as usize;
            let cond = builder.emit(
                block,
                Op::SwitchTest,
                &[test],
                Type::Bool,
                Op::SwitchTest.default_effects(),
                Imm::Int(target as i32),
            );
            let target_block = block_of[target] as BlockId;
            let fall_block = block_of[at + 1] as BlockId;
            let then_args = edge_args(builder.func(), target_block, stack);
            let else_args = edge_args(builder.func(), fall_block, stack);
            builder.term(
                block,
                Term::Branch {
                    cond,
                    then_block: target_block,
                    then_args,
                    else_block: fall_block,
                    else_args,
                },
            );
        }
        CoreOp::TailCall => {
            if inst.a() == NONE_A {
                let base = arg_base.take().ok_or(Unsupported::Malformed(
                    "vector tail call without an argument base",
                ))?;
                if stack.len() < base {
                    return Err(Unsupported::Stack);
                }
                flush_args(builder, block, stack, base);
                if stack.len() < 2 || stack.len() != base {
                    return Err(Unsupported::Stack);
                }
                let callee = pop(stack)?;
                let this = pop(stack)?;
                let direct = i32::from(inst.imm() == CALL_DIRECT_EVAL);
                let result = builder.emit(
                    block,
                    Op::CoreTailCallVector,
                    &[this, callee],
                    Type::Unknown,
                    Op::CoreTailCallVector.default_effects(),
                    Imm::Int(direct),
                );
                builder.term(block, Term::Return(Some(result)));
                return Ok(());
            }
            let argc = usize::from(inst.a());
            if stack.len() < argc + 2 {
                return Err(Unsupported::Stack);
            }
            let start = stack.len() - argc;
            let args: Vec<ValueId> = stack.drain(start..).collect();
            let callee = pop(stack)?;
            let this = pop(stack)?;
            let mut call_args = Vec::with_capacity(argc + 2);
            call_args.push(this);
            call_args.push(callee);
            call_args.extend(args);
            let direct = i32::from(inst.imm() != NONE);
            let result = builder.emit(
                block,
                Op::TailCall,
                &call_args,
                Type::Unknown,
                Effects::call(),
                Imm::Int(direct),
            );
            builder.term(block, Term::Return(Some(result)));
        }
        CoreOp::TailCallGlobal => {
            let argc = usize::from(inst.a());
            if stack.len() < argc {
                return Err(Unsupported::Stack);
            }
            let start = stack.len() - argc;
            let args: Vec<ValueId> = stack.drain(start..).collect();
            let callee = builder.emit(
                block,
                Op::GlobalLoad,
                &[],
                Type::Unknown,
                Effects::call(),
                Imm::Atom(inst.imm()),
            );
            let this = builder.emit(
                block,
                Op::Const,
                &[],
                Type::Undefined,
                Effects::pure(),
                Imm::U64(crux::Value::Undefined.bits()),
            );
            let mut call_args = Vec::with_capacity(args.len() + 2);
            call_args.push(this);
            call_args.push(callee);
            call_args.extend(args);
            let result = builder.emit(
                block,
                Op::TailCall,
                &call_args,
                Type::Unknown,
                Effects::call(),
                Imm::Int(0),
            );
            builder.term(block, Term::Return(Some(result)));
        }
        CoreOp::TailCallSlot => {
            let argc = usize::from(inst.a());
            if stack.len() < argc {
                return Err(Unsupported::Stack);
            }
            let start = stack.len() - argc;
            let args: Vec<ValueId> = stack.drain(start..).collect();
            let callee = emit_frame_load(builder, block, inst.b() as usize);
            let this = builder.emit(
                block,
                Op::Const,
                &[],
                Type::Undefined,
                Effects::pure(),
                Imm::U64(crux::Value::Undefined.bits()),
            );
            let mut call_args = Vec::with_capacity(args.len() + 2);
            call_args.push(this);
            call_args.push(callee);
            call_args.extend(args);
            let result = builder.emit(
                block,
                Op::TailCall,
                &call_args,
                Type::Unknown,
                Effects::call(),
                Imm::Int(0),
            );
            builder.term(block, Term::Return(Some(result)));
        }
        CoreOp::TailCallSelfCheck => {
            if inst.a() == NONE_A {
                return Err(bail(inst.op()));
            }
            let argc = usize::from(inst.a());
            if stack.len() < argc + 2 {
                return Err(Unsupported::Stack);
            }
            let start = stack.len() - argc;
            let args: Vec<ValueId> = stack.drain(start..).collect();
            let callee = pop(stack)?;
            let this = pop(stack)?;
            let mut call_args = Vec::with_capacity(argc + 2);
            call_args.push(this);
            call_args.push(callee);
            call_args.extend(args);
            let result = builder.emit(
                block,
                Op::TailCall,
                &call_args,
                Type::Unknown,
                Effects::call(),
                Imm::Int(0),
            );
            builder.term(block, Term::Return(Some(result)));
        }
        CoreOp::FastLoopHead => {
            let head = core
                .side
                .loop_heads
                .get(inst.imm() as usize)
                .ok_or(Unsupported::Malformed("core loop head out of range"))?;
            if !matches!(
                head.op,
                BinaryOp::LessThan
                    | BinaryOp::LessEqual
                    | BinaryOp::GreaterThan
                    | BinaryOp::GreaterEqual
            ) {
                return Err(bail(inst.op()));
            }
            let update = if matches!(head.inc, UpdateOp::Increment) {
                UpdateOp::Increment
            } else {
                UpdateOp::Decrement
            };
            // The accumulator-path counter is a raw f64 in the interpreter and
            // is gated to Numbers, so its lifted frame model is Number-typed:
            // the increment and test lower to bare f64 operations.
            let counter_ty = if matches!(head.var, FastLoopVar::Counter) {
                Type::Number
            } else {
                Type::Unknown
            };
            let increment = |builder: &mut Builder<'_>, old: ValueId, ty: Type| {
                builder.emit(
                    block,
                    Op::UpdateValue,
                    &[old],
                    ty,
                    Op::UpdateValue.default_effects(),
                    Imm::Int(update as i32),
                )
            };
            let load_global = |builder: &mut Builder<'_>, name: u32| {
                builder.emit(
                    block,
                    Op::GlobalLoad,
                    &[],
                    Type::Unknown,
                    Effects::call(),
                    Imm::Atom(name),
                )
            };
            // 1. Increment the loop variable.
            match head.var {
                FastLoopVar::Counter => {
                    let slot =
                        counter.ok_or(Unsupported::Malformed("core loop counter missing"))?;
                    let old = emit_frame_load_typed(builder, block, slot, Type::Number);
                    let new = increment(builder, old, Type::Number);
                    emit_frame_store(builder, block, slot, new);
                }
                FastLoopVar::Slot(slot) => {
                    if tdz_slot(slot) {
                        emit_tdz_check(builder, block, slot);
                    }
                    let old = emit_frame_load_typed(builder, block, slot, slot_type(slot));
                    let ty = if matches!(
                        builder.func().value_type(old),
                        Type::Number | Type::Int | Type::Float
                    ) {
                        Type::Number
                    } else {
                        Type::Unknown
                    };
                    let new = increment(builder, old, ty);
                    emit_frame_store(builder, block, slot, new);
                }
                FastLoopVar::Global(name) => {
                    let old = load_global(builder, name);
                    let new = increment(builder, old, Type::Unknown);
                    builder.emit_void(
                        block,
                        Op::GlobalStore,
                        &[new],
                        Effects::call(),
                        Imm::Atom(name),
                    );
                }
            }
            // 2. Compare the loop variable against the limit.
            let left = match head.var {
                FastLoopVar::Counter => {
                    let slot =
                        counter.ok_or(Unsupported::Malformed("core loop counter missing"))?;
                    emit_frame_load_typed(builder, block, slot, counter_ty)
                }
                FastLoopVar::Slot(slot) => {
                    if tdz_slot(slot) {
                        emit_tdz_check(builder, block, slot);
                    }
                    emit_frame_load_typed(builder, block, slot, slot_type(slot))
                }
                FastLoopVar::Global(name) => load_global(builder, name),
            };
            let right = match head.limit {
                RelLimit::Imm(number) => builder.emit(
                    block,
                    Op::Const,
                    &[],
                    Type::Number,
                    Effects::pure(),
                    Imm::Float(number),
                ),
                RelLimit::Slot(slot) => {
                    if tdz_slot(slot) {
                        emit_tdz_check(builder, block, slot);
                    }
                    emit_frame_load_typed(builder, block, slot, slot_type(slot))
                }
                RelLimit::Global(name) => load_global(builder, name),
            };
            let cond = emit_core_binary(builder, block, head.op, left, right)?;
            let body_block = block_of[head.body_start] as BlockId;
            let after_block = block_of[head.after] as BlockId;
            let body_args = edge_args(builder.func(), body_block, stack);
            let after_args = edge_args(builder.func(), after_block, stack);
            builder.term(
                block,
                Term::Branch {
                    cond,
                    then_block: body_block,
                    then_args: body_args,
                    else_block: after_block,
                    else_args: after_args,
                },
            );
        }
        CoreOp::Return => {
            if !core.handlers.is_empty() && in_handler_region(core, at) {
                emit_core_interp(builder, block, at, stack);
                return Ok(());
            }
            let value = pop(stack)?;
            builder.term(block, Term::Return(Some(value)));
        }
        CoreOp::ReturnUndefined => {
            if !core.handlers.is_empty() && in_handler_region(core, at) {
                emit_core_interp(builder, block, at, stack);
                return Ok(());
            }
            builder.term(block, Term::Return(None));
        }
        other => return Err(bail(other)),
    }
    Ok(())
}
