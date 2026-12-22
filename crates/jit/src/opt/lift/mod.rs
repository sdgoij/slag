//! The lift: the interpreter's `Step` stream into the SSA IR.
//!
//! Increments I1 (straight line) and I2 (control flow): `Jump`,
//! `JumpIfFalse`/`JumpIfTrue`, joins and loops, the dominant reads
//! (`GetMemberName`, `LoadGlobal`), and the `let`/`const` TDZ checks. A step
//! outside the subset or a body that is not certified returns [`Unsupported`]
//! and keeps the current per-step lowering, so nothing about the engine's
//! behavior changes unless a later increment wires the IR in.
//!
//! The lift is exact by construction: an accepted step means exactly what the
//! interpreter's handler for that step means. It refuses rather than
//! approximates.
//!
//! - **TDZ slots.** A `let`/`const` slot (`scope.tdz_store`) carries an
//!   `is_uninitialized` check the interpreter runs before a load or store (a
//!   read or assignment before initialization is a `ReferenceError`). The IR
//!   models it as an explicit `Op::TdzCheck` emitted before the `FrameLoad`/
//!   `FrameStore`; `InitLocal` (the initializing store) needs none, and a body
//!   whose scope has no lexical slot — parameters and `var`s only — emits no
//!   check at all.
//!
//! Frame slots stay in memory (the IR's `FrameLoad`/`FrameStore` read and write
//! `Heap::Slots`); only the operand stack is SSA, so a join takes its stack as
//! block parameters. Those parameters are sized by a stack-depth fixpoint, not
//! by a predecessor's already-emitted stack, which is what lets a loop header's
//! parameters be known before the header is emitted.

use std::sync::atomic::{AtomicU8, Ordering};

mod core;

#[cfg(test)]
pub(crate) use core::CORE_PROBE_IP;
pub use core::lift_core;
pub(crate) use core::lift_core_with_stack;

use crate::opt::builder::Builder;
use crate::opt::ir::{BlockId, Effects, Function, Heap, Imm, Op, Term, Type, ValueId};
use syntax::ast::{AssignOp, BinaryOp, UnaryOp, UpdateOp};

use runtime::ir::{
    CompiledBody, FastLoopVar, IntRhs, LeafOp, NumRhs, RegOperand, RelLimit, Step,
    is_compound_assign,
};

/// Why a body could not be lifted.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Unsupported {
    /// The body is not certified (`CompiledBody::scope` is `None`): it has no
    /// frame slots to lift against.
    Uncertified,
    /// A step outside the subset, named for the `opt bail` census. Owned
    /// rather than `&'static str` because the fallback names the step's own
    /// variant (see `step_name`), which is not a static string.
    Step(String),
    /// The body reached its end without a `Return`, so the entry block has no
    /// terminator.
    NoReturn,
    /// The operand stack underflowed — a step sequence the interpreter would
    /// not produce.
    Stack,
    /// A malformed body (a jump outside the body, mismatched stack depths at a
    /// join).
    Malformed(&'static str),
    /// The lift produced a graph [`verify`](super::verify::verify) rejects.
    /// This is a lift bug; the caller keeps the current path either way.
    Invalid,
}

impl Unsupported {
    /// A `Step` refusal. Anything convertible to a `String` is accepted, so a
    /// call site can pass a literal or a name derived from the step itself.
    fn step(name: impl Into<String>) -> Self {
        Self::Step(name.into())
    }
}

/// A diagnostic guard depth (tests only). When non-zero, [`lift`] emits a
/// constant-false `Op::Check` at the first step whose incoming operand stack has
/// this depth, so the body deopts there and the interpreter resumes. It
/// exercises the tier's resume fidelity (`.notes/archive/perf/tier-resume-fidelity.md`);
/// zero (the default) is off and a normal run never sets it. It is ignored for a
/// leaf-eligible body: the leaf lane has no `DISPATCH_DEOPT` handling.
pub(crate) static OPT_PROBE_DEPTH: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

/// Whether the typer guards a member read's result in place (the T2 in-loop
/// placement, `.notes/archive/perf/tier-typer.md`). On by default like `SLAG_OPT`;
/// `SLAG_TYPER=0` disables it. `1`/`2` force it on/off (tests).
pub(crate) static OPT_TYPER: AtomicU8 = AtomicU8::new(0);

fn typer_reads_enabled() -> bool {
    match OPT_TYPER.load(Ordering::Relaxed) {
        1 => true,
        2 => false,
        _ => std::env::var("SLAG_TYPER")
            .map(|v| v != "0")
            .unwrap_or(true),
    }
}

/// Lift a certified body into the SSA IR (straight line and control flow,
/// including loops).
pub fn lift(body: &CompiledBody) -> Result<Function, Unsupported> {
    // A leaf body is a call-site inline candidate, and the typer's read guard
    // marks a body `deopts` — which every machine-code inline lane refuses (the
    // caller has no deopt path), so the guard here costs the whole call site
    // more than the tag-free arithmetic it buys (measured: `construct_churn`'
    // `s += new Item(i).sum()` is 1.5x slower in the opt tier with the guard,
    // the leaf lane falling to `call_slow`). Only a non-leaf body, which no
    // caller inlines, takes the guard.
    //
    // A body that has already deopted drops the guard: the speculation was
    // wrong on this body, and a deopt resumes at the guard's step, which has no
    // way back into compiled code — the rest of the run falls to the VM lane
    // (~5x on a 1M-iteration loop; `scratch/row/h7`). Rebuilding without the
    // guard keeps every step compiled and cannot violate `narrow`: `narrow`
    // runs inside this same lift, so it never sees an annotation that is not
    // there.
    lift_impl(
        body,
        typer_reads_enabled() && !body.leaf && body.deopt_retries.get() == 0,
    )
}

/// [`lift`] with the typer's read guard forced on or off (tests).
fn lift_impl(body: &CompiledBody, guard_reads: bool) -> Result<Function, Unsupported> {
    let scope = body.scope.as_ref().ok_or(Unsupported::Uncertified)?;
    let tdz: &[bool] = &scope.tdz_store;
    let steps = &body.steps;
    let n = steps.len();
    if n == 0 {
        return Err(Unsupported::NoReturn);
    }
    // A `return` executed with an open for-of boundary must close the iterator
    // first, and a throwing `return()` replaces the return (spec 14.7.5.6 step
    // 7 / 7.4.6) — the interpreter routes that through `return_control`. The
    // lift lowers a `Return` to a bare machine-code return with no close, so it
    // refuses any `Return` that can run inside a for-of (any return but the
    // body's final step, where no loop can still be open) rather than
    // miscompile it. The bytecode's dead steps after such a `return` used to
    // trip the `unreachable block` bail and hide this; the corrected boundary
    // rule below exposes it.
    let has_for_of = steps.iter().any(|s| {
        matches!(
            s,
            Step::ForOfBegin { .. } | Step::ForOfNext { .. } | Step::ForOfNextBindLocal { .. }
        )
    });
    // The typer's read guard needs a deopt lane. Non-leaf bodies resume via
    // `run_jit_body`; leaf bodies resume via `run_jit_leaf` (L1). The machine-
    // code inline lanes cannot resume, so a guard-bearing body is marked
    // `deopts` and refused there (`leaf_call_probe`, `certified_verdict`, the
    // shared-construct lane, the self-call path), falling back to a
    // runtime-driven lane.
    let probe_depth = if body.leaf {
        None
    } else {
        match OPT_PROBE_DEPTH.load(std::sync::atomic::Ordering::Relaxed) {
            0 => None,
            d => Some(d),
        }
    };
    let mut probed = false;

    // Reachability over steps, so a dead tail the bytecode compiler left after a
    // `return` (a trailing completion step, or a conditional inside that tail)
    // cannot mint a block no edge enters. A block must be reachable: the depth
    // fixpoint requires an entry depth and the IR verifier rejects an unreachable
    // block. Reachability follows the jumps, so it is computed first.
    let mut reachable = vec![false; n];
    reachable[0] = true;
    loop {
        let mut changed = false;
        for i in 0..n {
            if !reachable[i] {
                continue;
            }
            let step = &steps[i];
            // A for-of/for-in fetch branches only to its `back`/`done` targets —
            // it never falls through.
            if let Some((back, done)) = for_fetch_targets(step) {
                if back >= n || done >= n {
                    return Err(Unsupported::Malformed("jump out of range"));
                }
                for t in [back, done] {
                    if !reachable[t] {
                        reachable[t] = true;
                        changed = true;
                    }
                }
                continue;
            }
            if let Some(t) = jump_target(step) {
                if t >= n {
                    return Err(Unsupported::Malformed("jump out of range"));
                }
                if !reachable[t] {
                    reachable[t] = true;
                    changed = true;
                }
            }
            // `Return`/`Throw`/`Jump`/`Break`/`Continue` do not fall through.
            let no_fall = matches!(
                step,
                Step::Return
                    | Step::Throw { .. }
                    | Step::Jump(_)
                    | Step::Break { .. }
                    | Step::Continue { .. }
            );
            if !no_fall && i + 1 < n && !reachable[i + 1] {
                reachable[i + 1] = true;
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }

    // A block starts at 0, at every jump target (forward or a back edge), and
    // after every reachable conditional (whose fall-through it is).
    let mut starts = vec![false; n + 1];
    starts[0] = true;
    for i in 0..n {
        if !reachable[i] {
            continue;
        }
        let step = &steps[i];
        if let Some((back, done)) = for_fetch_targets(step) {
            starts[back] = true;
            starts[done] = true;
            continue;
        }
        if let Some(t) = jump_target(step) {
            starts[t] = true;
        }
        // A block boundary is minted after a conditional (`JumpIfFalse`/
        // `JumpIfTrue`, and the fused loop/hoist tests, whose `block_successors`
        // shape is `[target, end]`). An unconditional `Jump`/`Break`/`Continue`
        // reaches only its target and a `Return`/`Throw` reaches nothing, so a
        // boundary there would mint a block no edge enters.
        if is_terminator(step)
            && !matches!(
                step,
                Step::Jump(_)
                    | Step::Return
                    | Step::Throw { .. }
                    | Step::Break { .. }
                    | Step::Continue { .. }
            )
        {
            starts[i + 1] = true;
        }
    }
    let block_starts: Vec<usize> = (0..n).filter(|&i| starts[i]).collect();
    let nb = block_starts.len();
    let mut block_of = vec![usize::MAX; n];
    for (bi, &s) in block_starts.iter().enumerate() {
        block_of[s] = bi;
    }
    let ends: Vec<usize> = (0..nb)
        .map(|bi| block_starts.get(bi + 1).copied().unwrap_or(n))
        .collect();
    // The block's terminator is its FIRST terminator step. For most blocks that
    // is `end - 1`; for a for-of/for-in fetch whose dead fall-through (the
    // `ForOfClose` block a `break`-less loop never reaches) is not a block
    // start, the fetch sits before that dead tail.
    let terms: Vec<Option<usize>> = (0..nb)
        .map(|bi| terminator_index(steps, block_starts[bi], ends[bi]))
        .collect();

    // Successors, then each block's entry stack depth. The depth is a fixpoint:
    // a loop header's depth is fed by a back edge from a block not yet visited.
    let mut succs: Vec<Vec<usize>> = Vec::with_capacity(nb);
    for bi in 0..nb {
        let mut row = Vec::new();
        for succ in block_successors(steps, terms[bi], ends[bi], n)? {
            let sb = block_of[succ];
            if sb == usize::MAX {
                return Err(Unsupported::Malformed("jump to a non-block start"));
            }
            row.push(sb);
        }
        succs.push(row);
    }
    let depths = stack_depths(steps, &block_starts, &ends, &terms, &succs)?;

    let mut func = Function::new();
    // `narrow` may infer a slot's type from the body's stores, which is only
    // sound for a slot the body also initializes. Params, `this` and
    // `arguments` arrive from the caller, so a loop body that only stores a
    // Number must not retype their entry value (a string `s += s` compiled as
    // an f64 add).
    for slot in 0..scope.arity {
        func.push_extern_slot(slot as u32);
    }
    if let Some(slot) = scope.this_slot {
        func.push_extern_slot(slot as u32);
    }
    if let Some(slot) = scope.arguments_slot {
        func.push_extern_slot(slot as u32);
    }
    for _ in 1..nb {
        func.push_block();
    }
    let mut builder = Builder::new(&mut func);
    // Every join takes its stack as parameters, sized by the fixpoint. Uniform
    // (a single predecessor passes its stack too), which is what lets a loop
    // header's parameters be known before the header is emitted.
    for (bi, &depth) in depths.iter().enumerate().skip(1) {
        for _ in 0..depth {
            builder.param(bi as BlockId, Type::Unknown);
        }
    }
    let mut term_rec: Vec<Option<TermRec>> = (0..nb).map(|_| None).collect();
    // The fused canonical loop's counter slot, tracked across blocks: a
    // `FastLoopBind` proves the counter's binding is a frame slot (the acc-path
    // gate), and every in-loop counter access is redirected to the Acc steps,
    // so the lift models the counter as that slot (see `emit_step`).
    let mut counter: Option<usize> = None;
    for bi in 0..nb {
        let mut stack: Vec<ValueId> = builder.func().block(bi as BlockId).params.clone();
        let body_end = terms[bi].unwrap_or(ends[bi]);
        // A plain `new` argument run: `ArgsBase; <arg eval>; ArgsPush*; Construct`
        // fuses into one `Op::ConstructArgs` (the arguments ride the working
        // region, not the VM's argument vector). Any other shape flushes the
        // pending boundary and pushes so the interpreter-compatible vector
        // form is emitted instead. The run never crosses a block.
        let mut pending_construct_args: Option<Vec<ValueId>> = None;
        for (off, step) in steps[block_starts[bi]..body_end].iter().enumerate() {
            // The diagnostic probe resumes the INTERPRETER at this step, which
            // needs the argument boundary and pushes a pending fusion swallowed
            // — flush first so a deopt leaves the VM exactly as the steps do.
            if pending_construct_args.is_some()
                && !probed
                && probe_depth == Some(stack.len())
                && let Some(values) = pending_construct_args.take()
            {
                emit_args_ops(&mut builder, bi as BlockId, values);
            }
            if !probed && probe_depth == Some(stack.len()) {
                emit_opt_probe(&mut builder, bi as BlockId, &stack, block_starts[bi] + off);
                probed = true;
            }
            match step {
                Step::ArgsBase if pending_construct_args.is_none() => {
                    pending_construct_args = Some(Vec::new());
                }
                // A nested or spread argument run, or any step that consumes
                // the interpreter's argument boundary/vector, needs the vector
                // form: flush what the fusion swallowed and emit the step.
                Step::ArgsBase
                | Step::ArgsSpread
                | Step::Call { .. }
                | Step::TailCall { .. }
                | Step::TailCallSelfVector
                | Step::SuperCall
                | Step::TaggedTemplate(_)
                | Step::TailTaggedTemplate(_)
                    if pending_construct_args.is_some() =>
                {
                    if let Some(values) = pending_construct_args.take() {
                        emit_args_ops(&mut builder, bi as BlockId, values);
                    }
                    emit_step(
                        &mut builder,
                        bi as BlockId,
                        &mut stack,
                        tdz,
                        block_starts[bi] + off,
                        guard_reads,
                        &body.consts,
                        step,
                        counter,
                    )
                    .inspect_err(|e| report_refusal(step, e))?;
                }
                Step::ArgsPush if pending_construct_args.is_some() => {
                    let value = stack.pop().ok_or(Unsupported::Stack)?;
                    pending_construct_args
                        .as_mut()
                        .expect("the guard checked it")
                        .push(value);
                }
                Step::Construct { .. } if pending_construct_args.is_some() => {
                    let callee = stack.pop().ok_or(Unsupported::Stack)?;
                    let values = pending_construct_args.take().expect("the guard checked it");
                    let mut args = Vec::with_capacity(values.len() + 1);
                    args.push(callee);
                    args.extend(values);
                    let result = builder.emit(
                        bi as BlockId,
                        Op::ConstructArgs,
                        &args,
                        Type::Unknown,
                        Op::ConstructArgs.default_effects(),
                        Imm::None,
                    );
                    stack.push(result);
                }
                _ => {
                    // A step inside a pending construct argument run must not
                    // speculate: the fusion swallowed the run's `ArgsBase`, so a
                    // deopt from here resumes the INTERPRETER at this step with
                    // no argument boundary on the VM, and the run's later
                    // `Construct` then throws "Construct without an argument
                    // boundary". The read guard is pure speculation, so it is
                    // dropped for the run's steps instead of the whole fusion.
                    // (The probe and the vector-form steps flush first, which is
                    // why they keep their guards.)
                    emit_step(
                        &mut builder,
                        bi as BlockId,
                        &mut stack,
                        tdz,
                        block_starts[bi] + off,
                        guard_reads && pending_construct_args.is_none(),
                        &body.consts,
                        step,
                        counter,
                    )
                    .inspect_err(|e| report_refusal(step, e))?;
                }
            }
            match step {
                Step::FastLoopBind {
                    var: FastLoopVar::Slot(slot),
                    ..
                } => counter = Some(*slot),
                Step::FastLoopStore { .. } => counter = None,
                _ => {}
            }
        }
        if let Some(values) = pending_construct_args.take() {
            emit_args_ops(&mut builder, bi as BlockId, values);
        }
        term_rec[bi] = Some(match terms[bi] {
            Some(ti) => match &steps[ti] {
                Step::Return => {
                    if has_for_of && ti + 1 != n {
                        return Err(Unsupported::step("Return"));
                    }
                    TermRec::Ret(stack.pop().ok_or(Unsupported::Stack)?)
                }
                Step::Jump(_) => TermRec::Jump(stack),
                // A `break`/`continue` routes through pending finallys before
                // the jump, but a body with a try/finally has `EnterTry`, which
                // the lift refuses outright — so in a liftable body the transfer
                // is an unconditional jump to the explicit target.
                Step::Break { .. } | Step::Continue { .. } => TermRec::Jump(stack),
                // An uncaught `throw`: the runtime machinery has no in-body
                // handler to dispatch to and always escapes. The ip is the step
                // after the throw, which the escaping path uses to close any open
                // for-of loop up to the throw site.
                Step::Throw { .. } => {
                    TermRec::Throw(stack.pop().ok_or(Unsupported::Stack)?, ti + 1)
                }
                Step::JumpIfFalse(_) | Step::JumpIfTrue(_) => {
                    TermRec::Branch(stack.pop().ok_or(Unsupported::Stack)?, stack)
                }
                // The keep variants branch on the top value without popping
                // it: both successors carry the condition.
                Step::JumpIfFalseKeep(_) | Step::JumpIfTrueKeep(_) => {
                    TermRec::Branch(*stack.last().ok_or(Unsupported::Stack)?, stack)
                }
                other if is_fused_test(other) => TermRec::FusedTest { counter, stack },
                other if is_for_fetch(other) => TermRec::Fetch { stack },
                other => return Err(Unsupported::step(step_name(other))),
            },
            None => {
                if ends[bi] >= n {
                    TermRec::FallOff
                } else {
                    TermRec::Jump(stack)
                }
            }
        });
    }

    for bi in 0..nb {
        let end = ends[bi];
        let rec = term_rec[bi].as_ref().ok_or(Unsupported::Invalid)?;
        match rec {
            TermRec::Ret(v) => builder.term(bi as BlockId, Term::Return(Some(*v))),
            TermRec::Throw(v, ip) => builder.term(
                bi as BlockId,
                Term::Throw {
                    value: *v,
                    ip: *ip as u64,
                },
            ),
            TermRec::FallOff => {
                let undefined = builder.emit(
                    bi as BlockId,
                    Op::Const,
                    &[],
                    Type::Undefined,
                    Effects::pure(),
                    Imm::U64(crux::Value::Undefined.bits()),
                );
                builder.term(bi as BlockId, Term::Return(Some(undefined)));
            }
            TermRec::Jump(stack) => {
                let target = match terms[bi] {
                    Some(ti) => jump_target(&steps[ti]).ok_or(Unsupported::Invalid)?,
                    None => end,
                };
                let sb = block_of[target] as BlockId;
                let args = edge_args(builder.func(), sb, stack);
                builder.term(bi as BlockId, Term::Jump { target: sb, args });
            }
            TermRec::Branch(cond, stack) => {
                let ti = terms[bi].ok_or(Unsupported::Invalid)?;
                let (target, truthy) = match &steps[ti] {
                    Step::JumpIfTrue(t) | Step::JumpIfTrueKeep(t) => (*t, true),
                    Step::JumpIfFalse(t) | Step::JumpIfFalseKeep(t) => (*t, false),
                    _ => return Err(Unsupported::Invalid),
                };
                let sb = block_of[target] as BlockId;
                let fb = block_of[end] as BlockId;
                let (then_block, else_block) = if truthy { (sb, fb) } else { (fb, sb) };
                let then_args = edge_args(builder.func(), then_block, stack);
                let else_args = edge_args(builder.func(), else_block, stack);
                builder.term(
                    bi as BlockId,
                    Term::Branch {
                        cond: *cond,
                        then_block,
                        then_args,
                        else_block,
                        else_args,
                    },
                );
            }
            TermRec::FusedTest { counter, stack } => {
                let ti = terms[bi].ok_or(Unsupported::Invalid)?;
                // A `FastLoopHead`'s fall-through is its `after` label, so the
                // block end must be exactly that (the compiler places it there).
                if let Step::FastLoopHead { after, .. } = &steps[ti]
                    && *after != end
                {
                    return Err(Unsupported::Malformed(
                        "FastLoopHead after is not the fall-through",
                    ));
                }
                let (cond, jump_when_true) =
                    emit_fused_test(&mut builder, bi as BlockId, &steps[ti], tdz, *counter)
                        .inspect_err(|e| report_refusal(&steps[ti], e))?;
                let target = jump_target(&steps[ti]).ok_or(Unsupported::Invalid)?;
                let sb = block_of[target] as BlockId;
                let fb = block_of[end] as BlockId;
                let (then_block, else_block) = if jump_when_true { (sb, fb) } else { (fb, sb) };
                let then_args = edge_args(builder.func(), then_block, stack);
                let else_args = edge_args(builder.func(), else_block, stack);
                builder.term(
                    bi as BlockId,
                    Term::Branch {
                        cond,
                        then_block,
                        then_args,
                        else_block,
                        else_args,
                    },
                );
            }
            TermRec::Fetch { stack } => {
                let ti = terms[bi].ok_or(Unsupported::Invalid)?;
                // `back` is the element edge, `done` the exhaustion edge — NOT
                // the fall-through, which for the prologue fetch equals `back`.
                let (back, done) = for_fetch_targets(&steps[ti]).ok_or(Unsupported::Invalid)?;
                let sb = block_of[back] as BlockId;
                let fb = block_of[done] as BlockId;
                let (cond, then_stack): (ValueId, Vec<ValueId>) = match &steps[ti] {
                    Step::ForOfNextBindLocal { slot, cursor, .. } => {
                        let code = builder.emit(
                            bi as BlockId,
                            Op::ForOfNextBindLocal,
                            &[],
                            Type::Bool,
                            Op::ForOfNextBindLocal.default_effects(),
                            Imm::ForOfBind {
                                slot: *slot as u32,
                                cursor: (cursor.0 as u32, cursor.1 as u32),
                            },
                        );
                        (code, stack.clone())
                    }
                    Step::ForInNext { .. } => {
                        // The fetch yields the key, or `undefined` when done (a
                        // for-in key is always a string); the terminator tests
                        // `key != undefined` and passes the key to the bind block.
                        let value = builder.emit(
                            bi as BlockId,
                            Op::ForInNext,
                            &[],
                            Type::Unknown,
                            Op::ForInNext.default_effects(),
                            Imm::None,
                        );
                        let undef = builder.emit(
                            bi as BlockId,
                            Op::Const,
                            &[],
                            Type::Undefined,
                            Effects::pure(),
                            Imm::U64(crux::Value::Undefined.bits()),
                        );
                        let is_undef = builder.emit(
                            bi as BlockId,
                            Op::StrictEq,
                            &[value, undef],
                            Type::Bool,
                            Effects::pure(),
                            Imm::None,
                        );
                        let cond = builder.emit(
                            bi as BlockId,
                            Op::Not,
                            &[is_undef],
                            Type::Bool,
                            Effects::pure(),
                            Imm::None,
                        );
                        let mut back_stack = stack.clone();
                        back_stack.push(value);
                        (cond, back_stack)
                    }
                    other => return Err(Unsupported::step(step_name(other))),
                };
                let then_args = edge_args(builder.func(), sb, &then_stack);
                let else_args = edge_args(builder.func(), fb, stack);
                builder.term(
                    bi as BlockId,
                    Term::Branch {
                        cond,
                        then_block: sb,
                        then_args,
                        else_block: fb,
                        else_args,
                    },
                );
            }
        }
    }

    if crate::opt::verify::verify(&func).is_err() {
        return Err(Unsupported::Invalid);
    }
    Ok(func)
}

/// Every block's entry stack depth, as a fixpoint (a loop header's depth is
/// fed by a back edge, so one forward pass is not enough). Every edge into a
/// block must agree; a block with no predecessors is unreachable.
fn stack_depths(
    steps: &[Step],
    starts: &[usize],
    ends: &[usize],
    terms: &[Option<usize>],
    succs: &[Vec<usize>],
) -> Result<Vec<usize>, Unsupported> {
    let nb = ends.len();
    let mut depth: Vec<Option<i32>> = vec![None; nb];
    depth[0] = Some(0);
    loop {
        let mut changed = false;
        for bi in 0..nb {
            let Some(entry) = depth[bi] else {
                continue;
            };
            let mut out = entry;
            for step in &steps[starts[bi]..terms[bi].unwrap_or(ends[bi])] {
                out += stack_delta(step)?;
            }
            // A conditional pops its condition on the way out.
            let edge = match terms[bi] {
                Some(ti) if matches!(steps[ti], Step::JumpIfFalse(_) | Step::JumpIfTrue(_)) => {
                    out - 1
                }
                _ => out,
            };
            if edge < 0 {
                return Err(Unsupported::Malformed("stack underflow"));
            }
            // A for-of/for-in fetch pushes the element/key onto its `back` edge
            // only; `block_successors` places `back` first, the `done`
            // fall-through second.
            let fetch_push = matches!(
                terms[bi].map(|ti| &steps[ti]),
                Some(Step::ForOfNext { .. } | Step::ForInNext { .. })
            );
            for (k, &s) in succs[bi].iter().enumerate() {
                let d = if fetch_push && k == 0 { edge + 1 } else { edge };
                match depth[s] {
                    None => {
                        depth[s] = Some(d);
                        changed = true;
                    }
                    Some(known) if known != d => {
                        return Err(Unsupported::Malformed("stack depth mismatch at a join"));
                    }
                    _ => {}
                }
            }
        }
        if !changed {
            break;
        }
    }
    depth
        .into_iter()
        .map(|d| {
            d.map(|d| d as usize)
                .ok_or(Unsupported::Malformed("unreachable block"))
        })
        .collect()
}

/// The binary [`Op`] a compound member assign applies (`o.x += v` is
/// `old + v` then a store). `None` for the logical short-circuit forms
/// (`&&=`, `||=`, `??=`, which may skip the write) and for plain `=`.
fn assign_op_binop(op: AssignOp) -> Option<Op> {
    Some(match op {
        AssignOp::Assign | AssignOp::AndAssign | AssignOp::OrAssign | AssignOp::NullishAssign => {
            return None;
        }
        AssignOp::AddAssign => Op::Add,
        AssignOp::SubAssign => Op::Sub,
        AssignOp::MulAssign => Op::Mul,
        AssignOp::DivAssign => Op::Div,
        AssignOp::RemAssign => Op::Mod,
        AssignOp::ExpAssign => Op::Pow,
        AssignOp::LeftShiftAssign => Op::Shl,
        AssignOp::RightShiftAssign => Op::Shr,
        AssignOp::UnsignedRightShiftAssign => Op::UShr,
        AssignOp::BitAndAssign => Op::BitAnd,
        AssignOp::BitXorAssign => Op::BitXor,
        AssignOp::BitOrAssign => Op::BitOr,
    })
}

/// The operand-stack effect of a step the lift accepts (it must mirror
/// `emit_step`); a step outside the subset is refused here too, so the bail
/// names the step rather than a spurious depth mismatch.
fn stack_delta(step: &Step) -> Result<i32, Unsupported> {
    Ok(match step {
        Step::Push(_)
        | Step::PushConst(_)
        | Step::Dup
        | Step::LoadLocal { .. }
        | Step::LoadGlobal { .. }
        | Step::LoadIdent { .. }
        | Step::LoadContextSlot { .. }
        | Step::UpdateLocal { .. }
        | Step::PushStr(_)
        | Step::CreateFunction { .. } => 1,
        Step::Pop
        | Step::StoreLocal { .. }
        | Step::InitLocal { .. }
        | Step::FusedStoreLocal { .. }
        | Step::TaggedTemplate(_)
        | Step::Binary(_)
        | Step::GetMemberComputed
        | Step::SetCompletion
        | Step::StoreContextSlot { .. }
        | Step::InitContextSlot { .. } => -1,
        // `BinaryImm` pops its left operand and pushes the result, a member
        // read pops the receiver and pushes the value, and a substitution's
        // `ToString` fence replaces the top (it is a pop *and* a push — the
        // deltas here are the block-depth model, so charging it −1 drifts every
        // later join and underflows the first conditional after a template);
        // the rest are net-neutral.
        Step::BinaryImm { .. }
        | Step::GetMemberName { .. }
        | Step::Unary(_)
        | Step::TemplateSub
        | Step::ResetCompletion
        | Step::NormalizeCompletion
        | Step::ListBegin
        | Step::ListEnd
        | Step::SaveCompletion { .. }
        | Step::RestoreCompletion { .. }
        | Step::FunctionDeclInit { .. } => 0,
        // The value-discarding update (`i++` in a `for` head): a read-update-store
        // that pushes nothing.
        Step::Inc { .. } | Step::Dec { .. } => 0,
        // The `for (let ... in/of ...)` per-iteration environment family: the
        // enter/copy steps and the block exit are net-neutral, a slot read
        // pushes and a write pops, and `typeof` replaces the top.
        Step::EnterPerIteration { .. }
        | Step::PerIteration { .. }
        | Step::LeaveBlock
        | Step::TypeofTop => 0,
        Step::LoadPerIteration { .. } => 1,
        Step::StorePerIteration { .. } => -1,
        // `Dup2` duplicates the top two values (`[a, b]` -> `[a, b, a, b]`).
        Step::Dup2 => 2,
        // `GetMemberComputedKeep` pops the duplicated `(object, key)` plus the
        // original key and pushes the prepared key and the read value (net -1),
        // leaving the original object below for the write.
        Step::GetMemberComputedKeep => -1,
        // `UpdateMemberComputed` pops `(object, key, old)` and pushes the
        // update's result (the new value for prefix, the old for postfix): -2.
        Step::UpdateMemberComputed { .. } => -2,
        // The pause/step protocol's debug point (§14.4): a no-op on every
        // compiled tier for the same reason as `emit_step`'s arm. Refusing it
        // here does not just add a branch, it demotes the whole body from the
        // optimizing tier to the baseline one, which measured as +12.7% on
        // `opcost`+`control` and up to 13x on the smallest rows, so this arm is
        // load-bearing.
        Step::DebugCheck { .. } => 0,
        // A member-name assignment pops `value` (and, for the compound form, the
        // old value) plus the object, and pushes the stored value (the
        // expression result).
        Step::AssignMemberName { op, .. } => {
            if is_compound_assign(op) {
                -2
            } else {
                -1
            }
        }
        // A computed member assignment pops `value` (and, for the compound form,
        // the old value) plus the key and object, and pushes the stored value.
        Step::AssignMemberComputed { op } => {
            if is_compound_assign(op) {
                -3
            } else {
                -2
            }
        }
        // A named member update pops the object and the cached old value and
        // pushes the update's result.
        Step::UpdateMemberName { .. } => -1,
        // A `CallFast` pops `this` + callee + `argc` args and pushes the result.
        Step::CallFast {
            argc,
            direct_eval: false,
            ..
        } => -(*argc as i32) - 1,
        // A `ConstructFast` pops the callee + `argc` args and pushes the
        // constructed value (net `-argc`).
        Step::ConstructFast { argc, .. } => -(*argc as i32),
        // The slot/global call forms pop only the `argc` args (`this` is
        // `undefined` and the callee reads the frame/global).
        Step::CallFastSlot { argc, .. }
        | Step::CallFastGlobal { argc, .. }
        | Step::CallFastIdent { argc, .. } => 1 - (*argc as i32),
        // A `CallIntrinsic` has the same shape as `CallFast`.
        Step::CallIntrinsic { argc, .. } => -(*argc as i32) - 1,
        // The fused canonical loop machinery (the lift-widening slice): the
        // `FastLoop*`/`Builder*` steps are no-ops in the counter-is-the-slot
        // model, `RunRegBody` uses the accumulator and truncates its transient
        // stack use (net 0), and the Acc steps move the counter on/off the
        // operand stack. `FastLoopHead` is a terminator (see `jump_target`).
        Step::BuilderBind { .. }
        | Step::BuilderStore { .. }
        | Step::FastLoopBind { .. }
        | Step::FastLoopStore { .. }
        | Step::IncAcc
        | Step::DecAcc
        | Step::RunRegBody { .. } => 0,
        Step::PushAcc => 1,
        Step::PopAcc => -1,
        // The whole-literal fused creates (I6-0a) pop their N values and push
        // the created array/object.
        Step::ArrayFast { count } => -(*count as i32) + 1,
        Step::ObjectFast { names } => -(names.len() as i32) + 1,
        // The template join pops its N substitution values and pushes the
        // assembled string.
        Step::TemplateJoin { quasis } => -(quasis.len() as i32) + 2,
        // The non-fused literal steps (I6-0b): the create steps push the
        // container, an element/init pops it and its value and pushes it back
        // (net -1), and `ArrayEnd` is net-neutral.
        Step::ArrayBegin | Step::ObjectBegin => 1,
        Step::ArrayElement | Step::ObjectInitName { .. } => -1,
        Step::ArrayEnd => 0,
        // The vector-call argument steps (I-vector): `ArgsBase`/`Construct` are
        // net-neutral, `ArgsPush`/`ArgsSpread` pop the value into the VM's
        // argument vector.
        Step::ArgsBase | Step::Construct { .. } => 0,
        Step::ArgsPush | Step::ArgsSpread => -1,
        // The certified for-of/for-in steps: the heads pop the receiver, the
        // local bind pops the element, and the close is net-neutral. The
        // fetches are terminators (`jump_target`); their body delta is 0 and
        // their element edge's +1 is handled in `stack_depths`.
        Step::ForOfBegin { .. } | Step::ForInBegin { .. } | Step::ForOfBindLocal { .. } => -1,
        Step::ForOfClose
        | Step::ForOfNext { .. }
        | Step::ForInNext { .. }
        | Step::ForOfNextBindLocal { .. } => 0,
        other => return Err(Unsupported::step(step_name(other))),
    })
}

/// The edge payload a block leaves on each successor.
enum TermRec {
    Ret(ValueId),
    /// A body that falls off the end (a constructor, a function with no
    /// explicit `return`, a script): the entry answers `undefined`.
    FallOff,
    Jump(Vec<ValueId>),
    Branch(ValueId, Vec<ValueId>),
    /// An uncaught throw: the thrown value plus the interpreter ip the escaping
    /// machinery scans for open for-of loops. A liftable body has no try/finally
    /// (a body with `EnterTry` is refused), so there is no in-body handler.
    Throw(ValueId, usize),
    /// A fused test: the condition is emitted from the step at terminator time
    /// (it reads its operands itself), and the stack is passed to both edges.
    /// `counter` is captured here, in the first pass, because the fused-loop
    /// terminators (`FastLoopHead`) are emitted in the second pass — by which
    /// time the linear counter tracker has already walked the loop-exit block
    /// and seen its `FastLoopStore` clear the slot.
    FusedTest {
        counter: Option<usize>,
        stack: Vec<ValueId>,
    },
    /// A for-of/for-in fetch: the terminator reads the step and emits the fetch
    /// op at terminator time, branching on its code (element → `back`, done →
    /// the fall-through). `stack` is the entry stack, passed to the `done` edge;
    /// the for-in key is appended for the `back` edge.
    Fetch {
        stack: Vec<ValueId>,
    },
}

/// The arguments a predecessor passes into `target`: its stack, or nothing
/// when the target has a single predecessor and therefore no parameters.
pub(super) fn edge_args(func: &Function, target: BlockId, stack: &[ValueId]) -> Vec<ValueId> {
    if func.block(target).params.is_empty() {
        Vec::new()
    } else {
        stack.to_vec()
    }
}

/// The index of the first terminating step of a block spanning `[start, end)`,
/// or `None` for a fall-through block. Usually the last step; a for-of/for-in
/// fetch's dead tail (the unreached `ForOfClose`) sits after it.
fn terminator_index(steps: &[Step], start: usize, end: usize) -> Option<usize> {
    (start..end).find(|&i| is_terminator(&steps[i]))
}

/// The blocks a block whose terminator is `term` (if any) and whose end is
/// `end` can reach.
fn block_successors(
    steps: &[Step],
    term: Option<usize>,
    end: usize,
    n: usize,
) -> Result<Vec<usize>, Unsupported> {
    let Some(last) = term else {
        // The final block of a body with no explicit `return` falls off the
        // end; every other unterminated block continues to the next.
        return if end >= n {
            Ok(Vec::new())
        } else {
            Ok(vec![end])
        };
    };
    // A for-of/for-in fetch has two explicit forward/backward targets — `back`
    // (the element edge) and `done` — and `back` is often the fall-through
    // itself (the prologue fetch), so the generic `[jump_target, end]` shape
    // would collapse the two edges onto one block.
    if let Some((back, done)) = for_fetch_targets(&steps[last]) {
        if back >= n || done >= n {
            return Err(Unsupported::Malformed("jump out of range"));
        }
        return Ok(vec![back, done]);
    }
    if let Some(target) = jump_target(&steps[last]) {
        // An unconditional jump has one successor; every conditional (the
        // `JumpIf*` pair and the fused loop test) also falls through. A
        // `break`/`continue` transfers unconditionally like `Jump` (see the
        // `TermRec` arm: no try/finally can be pending here).
        return if matches!(
            steps[last],
            Step::Jump(_) | Step::Break { .. } | Step::Continue { .. }
        ) {
            Ok(vec![target])
        } else if end >= n {
            Err(Unsupported::Malformed("conditional with no fall-through"))
        } else {
            Ok(vec![target, end])
        };
    }
    match &steps[last] {
        Step::Return => Ok(Vec::new()),
        Step::Throw { .. } => Ok(Vec::new()),
        _ => Err(Unsupported::Invalid),
    }
}

fn is_terminator(step: &Step) -> bool {
    jump_target(step).is_some() || matches!(step, Step::Return | Step::Throw { .. })
}

/// Whether `step` is one of the fused loop/strict-equality tests (a conditional
/// jump that reads its operands itself rather than popping a stack condition),
/// or one of the LICM hoist guards. A hoist guard is a pure compiler perf-guard:
/// on a hit the guarded copy runs with a hoisted value, on a miss the general
/// copy runs — both compute the same result, so the lift models it as an
/// always-miss branch (see `emit_fused_test`) and lifts only the general copy.
fn is_fused_test(step: &Step) -> bool {
    matches!(
        step,
        Step::JumpIfLtImm { .. }
            | Step::JumpIfLeImm { .. }
            | Step::JumpIfGtImm { .. }
            | Step::JumpIfGeImm { .. }
            | Step::JumpIfEqImm { .. }
            | Step::JumpIfNeqImm { .. }
            | Step::JumpIfRelLimit { .. }
            | Step::JumpIfLtGlobalImm { .. }
            | Step::JumpIfLeGlobalImm { .. }
            | Step::JumpIfGtGlobalImm { .. }
            | Step::JumpIfGeGlobalImm { .. }
            | Step::FastLoopHead { .. }
            | Step::HoistMemberGuard { .. }
            | Step::HoistGlobalGuard { .. }
    )
}

/// Whether `step` is a for-of/for-in fetch (a conditional terminator whose
/// element rides a dedicated edge, not the operand stack). `ForOfNext`
/// (the non-fused stack form) is named here so its refusal is explicit.
fn is_for_fetch(step: &Step) -> bool {
    for_fetch_targets(step).is_some()
}

/// The `(back, done)` targets of a for-of/for-in fetch, or `None` for any
/// other step. `back` is where a successful fetch continues (the body start),
/// `done` where exhaustion lands.
fn for_fetch_targets(step: &Step) -> Option<(usize, usize)> {
    match step {
        Step::ForOfNext { done, back }
        | Step::ForInNext { done, back }
        | Step::ForOfNextBindLocal { done, back, .. } => Some((*back, *done)),
        _ => None,
    }
}

fn jump_target(step: &Step) -> Option<usize> {
    match step {
        Step::Jump(t)
        | Step::JumpIfFalse(t)
        | Step::JumpIfTrue(t)
        | Step::JumpIfFalseKeep(t)
        | Step::JumpIfTrueKeep(t)
        // A `break`/`continue` is a direct transfer; with no try/finally in the
        // body (a body with one is refused via `EnterTry`) there is nothing to
        // route, so it is a jump to its target.
        | Step::Break { target: t }
        | Step::Continue { target: t } => Some(*t),
        Step::JumpIfLtImm { target, .. }
        | Step::JumpIfLeImm { target, .. }
        | Step::JumpIfGtImm { target, .. }
        | Step::JumpIfGeImm { target, .. }
        | Step::JumpIfEqImm { target, .. }
        | Step::JumpIfNeqImm { target, .. }
        | Step::JumpIfRelLimit { target, .. }
        | Step::JumpIfLtGlobalImm { target, .. }
        | Step::JumpIfLeGlobalImm { target, .. }
        | Step::JumpIfGtGlobalImm { target, .. }
        | Step::JumpIfGeGlobalImm { target, .. } => Some(*target),
        // The fused loop head jumps back to `body_start` when the test passes
        // (its fall-through is `after`).
        Step::FastLoopHead { body_start, .. } => Some(*body_start),
        // A hoist guard's miss target (the general loop); the lift always takes
        // the miss (see `emit_fused_test`).
        Step::HoistMemberGuard { target, .. } | Step::HoistGlobalGuard { target, .. } => {
            Some(*target)
        }
        // A for-of/for-in fetch jumps back to the body start when an element is
        // available (its fall-through is the `done` label); the lift models it
        // as a conditional terminator (`TermRec::Fetch`).
        Step::ForOfNext { back, .. }
        | Step::ForOfNextBindLocal { back, .. }
        | Step::ForInNext { back, .. } => Some(*back),
        _ => None,
    }
}

/// Lift one `Step` into IR instructions.
/// Emit the diagnostic guard: an `Op::Check` carrying the live operand stack
/// (bottom to top) and the step to resume at. The condition is constant
/// **false** — the guard exits when its condition is falsy, so this forces the
/// deopt — and a constant condition keeps both arms of the guard structurally
/// reachable, so the graph still verifies.
fn emit_opt_probe(builder: &mut Builder<'_>, block: BlockId, stack: &[ValueId], index: usize) {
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
        Imm::Int(index as i32),
    );
}

/// The typer's in-loop type guard on a just-produced read value
/// (`.notes/archive/perf/tier-typer.md` T2): assert the value is a Number so the arithmetic
/// that consumes it lowers tag-free. The resume step is `index + 1` — the *next*
/// step, since the read has already run once and the interpreter must not re-run
/// it (a getter would fire twice); the mirrored stack is the post-read stack,
/// which is that step's entry stack `[.., value]`.
fn guard_read_value(
    builder: &mut Builder,
    block: BlockId,
    stack: &[ValueId],
    value: ValueId,
    index: usize,
) -> ValueId {
    let mut args = Vec::with_capacity(stack.len() + 2);
    args.push(value);
    args.extend(stack.iter().copied());
    args.push(value);
    builder.emit(
        block,
        Op::GuardType,
        &args,
        Type::Number,
        Effects::pure(),
        Imm::Int(index as i32 + 1),
    )
}

/// Re-emit a flushed construct argument run in the interpreter's vector form:
/// one `ArgsBase` boundary followed by one `ArgsPush` per already-evaluated
/// argument (the values are consumed by the ops, not the operand stack).
fn emit_args_ops(builder: &mut Builder, block: BlockId, values: Vec<ValueId>) {
    builder.emit_void(
        block,
        Op::ArgsBase,
        &[],
        Op::ArgsBase.default_effects(),
        Imm::None,
    );
    for value in values {
        builder.emit_void(
            block,
            Op::ArgsPush,
            &[value],
            Op::ArgsPush.default_effects(),
            Imm::None,
        );
    }
}

/// Name the step a lift refused when `JIT_DUMP_STEPS` is set. `Unsupported::
/// Step` carries only a `&'static str`, and several variants share the
/// `step_name` fallback, so the census cannot tell them apart.
fn report_refusal(step: &Step, error: &Unsupported) {
    if std::env::var("JIT_DUMP_STEPS").is_ok() {
        eprintln!("opt-refuse: {step:?} -> {error:?}");
    }
}

#[allow(clippy::too_many_arguments)]
fn emit_step(
    builder: &mut Builder,
    block: BlockId,
    stack: &mut Vec<ValueId>,
    tdz: &[bool],
    index: usize,
    guard_reads: bool,
    consts: &[crux::Value],
    step: &Step,
    counter: Option<usize>,
) -> Result<(), Unsupported> {
    let is_tdz = |slot: usize| tdz.get(slot).copied().unwrap_or(false);
    match step {
        Step::Push(value) => {
            let (imm, ty) = constant(value)?;
            let v = builder.emit(block, Op::Const, &[], ty, Effects::pure(), imm);
            stack.push(v);
        }
        // A pooled literal: embed the pool value's bits directly (the body
        // traces the pool, so the box stays alive for the code's lifetime).
        Step::PushConst(pool) => {
            let value = consts
                .get(*pool as usize)
                .ok_or(Unsupported::step("PushConst pool index"))?;
            let (imm, ty) = constant(value)?;
            let v = builder.emit(block, Op::Const, &[], ty, Effects::pure(), imm);
            stack.push(v);
        }
        Step::Pop => {
            stack.pop().ok_or(Unsupported::Stack)?;
        }
        Step::Dup => {
            let top = *stack.last().ok_or(Unsupported::Stack)?;
            stack.push(top);
        }
        // Duplicate the top two values (`a[k] += v`: the `(object, key)` pair is
        // read through one copy and written through the other).
        Step::Dup2 => {
            let n = stack.len();
            if n < 2 {
                return Err(Unsupported::Stack);
            }
            let a = stack[n - 2];
            let b = stack[n - 1];
            stack.push(a);
            stack.push(b);
        }
        // A read of a name that resolves through the environment chain (a
        // global read from a function body, `BindingLoc::Env`): an opaque effect
        // like `LoadGlobal`, lowered through the same `load_ident` helper the
        // per-step path uses on its slow path. It also makes the body **non-leaf**
        // (`steps_are_leaf` excludes `LoadIdent`), so it runs through
        // `run_jit_body` — the entry where a guard can resume.
        Step::LoadIdent { name } => {
            let v = builder.emit(
                block,
                Op::IdentLoad,
                &[],
                Type::Unknown,
                Effects::call(),
                Imm::Atom(*name),
            );
            stack.push(v);
        }
        Step::LoadLocal { slot } => {
            // A lexical slot carries a TDZ check the interpreter runs before
            // the read; mirror it (`let`/`const` slots only — params and
            // `var`s are never the uninitialized marker).
            if is_tdz(*slot) {
                emit_tdz_check(builder, block, *slot);
            }
            let v = builder.emit(
                block,
                Op::FrameLoad,
                &[],
                Type::Unknown,
                Effects::read(Heap::Slots),
                Imm::Slot(*slot as u32),
            );
            stack.push(v);
        }
        // A member read (`o.x`): an inline member-value cell probe — a
        // speculative cell load plus its validity guard — replacing the
        // `get_member_name` helper call. The guard falls back to the helper, so
        // a getter, a proxy trap, a throwing receiver or a plain miss is served
        // exactly as before; the per-step path reaches the same shape with its
        // own cell probe, so the tier stops paying a helper call per read.
        Step::GetMemberName { name } => {
            let object = stack.pop().ok_or(Unsupported::Stack)?;
            let v = emit_named_read(builder, block, object, *name);
            let value = if guard_reads {
                guard_read_value(builder, block, stack, v, index)
            } else {
                v
            };
            stack.push(value);
        }
        // A computed member read (`o[k]`): the same opaque effect as the name
        // form; the key is a runtime value on the stack.
        Step::GetMemberComputed => {
            let key = stack.pop().ok_or(Unsupported::Stack)?;
            let object = stack.pop().ok_or(Unsupported::Stack)?;
            let v = builder.emit(
                block,
                Op::ElementLoad,
                &[object, key],
                Type::Unknown,
                Effects::call(),
                Imm::None,
            );
            let value = if guard_reads {
                guard_read_value(builder, block, stack, v, index)
            } else {
                v
            };
            stack.push(value);
        }
        // The read half of a computed compound assignment (`a[k] += v`, stack
        // `[object, key, object, key]`). The pair was duplicated: read through
        // the top copy, and leave the PREPARED key in place of the original
        // key (below) so the write shares a single `ToPropertyKey`. A nullish
        // receiver throws before the conversion (inside `ElementKey`), and only
        // an Object/Function key is converted, so a primitive index keeps the
        // inline element path.
        Step::GetMemberComputedKeep => {
            let key = stack.pop().ok_or(Unsupported::Stack)?;
            let object = stack.pop().ok_or(Unsupported::Stack)?;
            // The original key is the write copy: `ElementKey` replaces it.
            stack.pop().ok_or(Unsupported::Stack)?;
            let prepared = builder.emit(
                block,
                Op::ElementKey,
                &[object, key],
                Type::Unknown,
                Op::ElementKey.default_effects(),
                Imm::None,
            );
            let v = builder.emit(
                block,
                Op::ElementLoad,
                &[object, prepared],
                Type::Unknown,
                Effects::call(),
                Imm::None,
            );
            stack.push(prepared);
            stack.push(v);
        }
        // A plain member-name assignment (`o.x = v`, stack `[object, value]`)
        // and a compound one (`o.x += v`, stack `[object, old, value]`): the
        // validated `Op::MemberStore` after the matching binary op for the
        // compound form. The logical short-circuit forms (`&&=`, `||=`, `??=`)
        // stay refused (they may skip the write).
        Step::AssignMemberName { name, op } => {
            let value = stack.pop().ok_or(Unsupported::Stack)?;
            if *op == AssignOp::Assign {
                let object = stack.pop().ok_or(Unsupported::Stack)?;
                builder.emit_void(
                    block,
                    Op::MemberStore,
                    &[object, value],
                    Op::MemberStore.default_effects(),
                    Imm::Atom(*name),
                );
                // The stored value is the expression result (the per-step arm
                // pushes it).
                stack.push(value);
            } else {
                // A compound member assign (`o.x += v`, stack `[object, old,
                // value]`): `old <op> value` through the matching binary op,
                // then the validated store. The logical short-circuit forms
                // (`&&=`, `||=`, `??=`) may skip the write and keep no binary
                // op, so they stay refused.
                let bin = assign_op_binop(*op).ok_or(Unsupported::step(step_name(step)))?;
                let old = stack.pop().ok_or(Unsupported::Stack)?;
                let object = stack.pop().ok_or(Unsupported::Stack)?;
                let new = builder.emit(
                    block,
                    bin,
                    &[old, value],
                    Type::Unknown,
                    bin.default_effects(),
                    Imm::None,
                );
                builder.emit_void(
                    block,
                    Op::MemberStore,
                    &[object, new],
                    Op::MemberStore.default_effects(),
                    Imm::Atom(*name),
                );
                stack.push(new);
            }
        }
        // A named member update (`o.x++` / `o.x--`, stack `[object, old]`): a
        // dedicated op, because the result is the new value for the prefix
        // form and the old numeric value for the postfix form and both need
        // `ToNumeric(old)` exactly once. The lowering inlines a Number and
        // falls to the runtime helper otherwise (mirrors the per-step arm).
        Step::UpdateMemberName { name, op, prefix } => {
            let old = stack.pop().ok_or(Unsupported::Stack)?;
            let object = stack.pop().ok_or(Unsupported::Stack)?;
            let value = builder.emit(
                block,
                Op::MemberUpdate,
                &[object, old],
                Type::Unknown,
                Op::MemberUpdate.default_effects(),
                Imm::MemberUpdate {
                    name: *name,
                    op: *op as i32,
                    prefix: *prefix,
                },
            );
            stack.push(value);
        }
        // A computed assignment, stack `[object, key, value]` (plain) or
        // `[object, key, old, value]` (compound, where `GetMemberComputedKeep`
        // read `old` through the duplicated pair). The plain form is the inline
        // element store; the compound form computes `old <op> value` through the
        // matching binary op first, exactly as the named compound form does.
        Step::AssignMemberComputed { op } => {
            let value = stack.pop().ok_or(Unsupported::Stack)?;
            if *op == AssignOp::Assign {
                let key = stack.pop().ok_or(Unsupported::Stack)?;
                let object = stack.pop().ok_or(Unsupported::Stack)?;
                builder.emit_void(
                    block,
                    Op::ElementStore,
                    &[object, key, value],
                    Op::ElementStore.default_effects(),
                    Imm::None,
                );
                stack.push(value);
            } else {
                let bin = assign_op_binop(*op).ok_or(Unsupported::step(step_name(step)))?;
                let old = stack.pop().ok_or(Unsupported::Stack)?;
                let key = stack.pop().ok_or(Unsupported::Stack)?;
                let object = stack.pop().ok_or(Unsupported::Stack)?;
                let new = builder.emit(
                    block,
                    bin,
                    &[old, value],
                    Type::Unknown,
                    bin.default_effects(),
                    Imm::None,
                );
                builder.emit_void(
                    block,
                    Op::ElementStore,
                    &[object, key, new],
                    Op::ElementStore.default_effects(),
                    Imm::None,
                );
                stack.push(new);
            }
        }
        // A computed member update (`a[k]++` / `a[k]--`, stack `[object, key,
        // old]`; `key` was already prepared for the write by
        // `GetMemberComputedKeep`). A Number old updates inline (`old_numeric ==
        // old`): `old ± 1` through the tag-free float op, then the inline
        // element store, and the result is the new value (prefix) or old
        // (postfix). Any other old (a BigInt, or a string/object needing
        // `ToNumeric`) resumes the interpreter at THIS step, which re-runs the
        // update from the mirrored stack — the read and `ToPropertyKey` already
        // ran once, so neither repeats.
        Step::UpdateMemberComputed { op, prefix } => {
            let n = stack.len();
            if n < 3 {
                return Err(Unsupported::Stack);
            }
            let old = stack[n - 1];
            let one = builder.emit(
                block,
                Op::Const,
                &[],
                Type::Number,
                Effects::pure(),
                Imm::Float(1.0),
            );
            // Guard `old` is a Number; on failure the deopt mirrors the whole
            // operand stack (`args[1..]`, which still holds object, key, old)
            // and resumes this step.
            let mut args = Vec::with_capacity(n + 1);
            args.push(old);
            args.extend(stack.iter().copied());
            let guarded = builder.emit(
                block,
                Op::GuardType,
                &args,
                Type::Number,
                Effects::pure(),
                Imm::Int(index as i32),
            );
            let binop = if *op == UpdateOp::Increment {
                Op::Add
            } else {
                Op::Sub
            };
            let new = builder.emit(
                block,
                binop,
                &[guarded, one],
                Type::Number,
                binop.default_effects(),
                Imm::None,
            );
            stack.pop();
            let key = stack.pop().ok_or(Unsupported::Stack)?;
            let object = stack.pop().ok_or(Unsupported::Stack)?;
            builder.emit_void(
                block,
                Op::ElementStore,
                &[object, key, new],
                Op::ElementStore.default_effects(),
                Imm::None,
            );
            stack.push(if *prefix { new } else { guarded });
        }
        // A global read through the global object (`LoadGlobal`); the same
        // opaque effect until proven data.
        Step::LoadGlobal { name } => {
            let v = builder.emit(
                block,
                Op::GlobalLoad,
                &[],
                Type::Unknown,
                Effects::call(),
                Imm::Atom(*name),
            );
            stack.push(v);
        }
        // A captured-variable read/write (`LoadContextSlot`/
        // `StoreContextSlot`/`InitContextSlot`): the shared env-walk helpers,
        // exactly the per-step path's slow path.
        Step::LoadContextSlot { depth, index: slot } => {
            let v = builder.emit(
                block,
                Op::ContextLoad,
                &[],
                Type::Unknown,
                Op::ContextLoad.default_effects(),
                Imm::Context {
                    depth: *depth as u32,
                    index: *slot as u32,
                },
            );
            let value = if guard_reads {
                guard_read_value(builder, block, stack, v, index)
            } else {
                v
            };
            stack.push(value);
        }
        // The `for (let ... in/of ...)` per-iteration environment: the first
        // iteration pushes fresh bindings, later ones copy the previous env,
        // and the loop's exit pops it (`LeaveBlock`). The helpers carry the
        // whole semantics, so the lift only has to keep the stack honest.
        Step::EnterPerIteration { .. } => {
            builder.emit_void(
                block,
                Op::PerIterEnter,
                &[],
                Op::PerIterEnter.default_effects(),
                Imm::Int(index as i32),
            );
        }
        Step::PerIteration { .. } => {
            builder.emit_void(
                block,
                Op::PerIterNext,
                &[],
                Op::PerIterNext.default_effects(),
                Imm::Int(index as i32),
            );
        }
        Step::LoadPerIteration { depth, index: slot } => {
            let v = builder.emit(
                block,
                Op::PerIterLoad,
                &[],
                Type::Unknown,
                Op::PerIterLoad.default_effects(),
                Imm::Context {
                    depth: *depth as u32,
                    index: *slot as u32,
                },
            );
            stack.push(v);
        }
        Step::StorePerIteration { depth, index: slot } => {
            let value = stack.pop().ok_or(Unsupported::Stack)?;
            builder.emit_void(
                block,
                Op::PerIterStore,
                &[value],
                Op::PerIterStore.default_effects(),
                Imm::Context {
                    depth: *depth as u32,
                    index: *slot as u32,
                },
            );
        }
        Step::LeaveBlock => {
            builder.emit_void(
                block,
                Op::LeaveBlock,
                &[],
                Op::LeaveBlock.default_effects(),
                Imm::None,
            );
        }
        Step::TypeofTop => {
            let value = stack.pop().ok_or(Unsupported::Stack)?;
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
        Step::StoreContextSlot { depth, index } => {
            let value = stack.pop().ok_or(Unsupported::Stack)?;
            builder.emit_void(
                block,
                Op::ContextStore,
                &[value],
                Op::ContextStore.default_effects(),
                Imm::Context {
                    depth: *depth as u32,
                    index: *index as u32,
                },
            );
        }
        Step::InitContextSlot { index } => {
            let value = stack.pop().ok_or(Unsupported::Stack)?;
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
        }
        // `x++`/`x--` on a frame slot: read, update (`Op::UpdateValue` keeps
        // the inline Number path and the BigInt-aware helper fallback), store,
        // and push the result the operator's form asks for. The captured-slot
        // form (`UpdateContextSlot`) stays with the per-step path: lifting it
        // exposed a miscompile in `sweep all`
        // (`built-ins/Iterator/zip/basic-longest.js`) that only appears with
        // the typer's read guard on.
        Step::UpdateLocal { slot, op, prefix } => {
            let (old, new) = emit_slot_update(builder, block, *slot, *op, is_tdz(*slot));
            stack.push(if *prefix { new } else { old });
        }
        // `i++`/`i--` in a value-discarding position (the `for` update): the same
        // read-update-store with no result pushed. These are the loop-head steps
        // of every `for (let i = 0; ...; i++)` body, so a lift that refuses them
        // leaves those bodies on the per-step tier — in the Goats scene, 26 of
        // its 38 opt-tier refusals were this step.
        Step::Inc { slot } => {
            emit_slot_update(builder, block, *slot, UpdateOp::Increment, is_tdz(*slot));
        }
        Step::Dec { slot } => {
            emit_slot_update(builder, block, *slot, UpdateOp::Decrement, is_tdz(*slot));
        }
        // Closure creation (`CreateFunction`): the helper reads the step's
        // payload by index and instantiates against the current environment.
        Step::CreateFunction { .. } => {
            let v = builder.emit(
                block,
                Op::NewClosure,
                &[],
                Type::Unknown,
                Op::NewClosure.default_effects(),
                Imm::Int(index as i32),
            );
            stack.push(v);
        }
        // A hoisted function declaration's store: no value.
        Step::FunctionDeclInit { .. } => {
            builder.emit_void(
                block,
                Op::FunctionDecl,
                &[],
                Op::FunctionDecl.default_effects(),
                Imm::Int(index as i32),
            );
        }
        // Template literals: `PushStr` pushes a quasi, `TemplateSub` runs a
        // substitution's `ToString` fence in evaluation order, and
        // `TemplateJoin` assembles the whole literal in ONE helper call (its
        // `quasis` payload stays in the running body, read back by step
        // index).
        Step::PushStr(_) => {
            let v = builder.emit(
                block,
                Op::StringPush,
                &[],
                Type::Unknown,
                Op::StringPush.default_effects(),
                Imm::Int(index as i32),
            );
            stack.push(v);
        }
        Step::TemplateSub => {
            let value = stack.pop().ok_or(Unsupported::Stack)?;
            let v = builder.emit(
                block,
                Op::StringSub,
                &[value],
                Type::Unknown,
                Op::StringSub.default_effects(),
                Imm::None,
            );
            stack.push(v);
        }
        Step::TemplateJoin { quasis } => {
            let n = quasis.len().saturating_sub(1);
            if stack.len() < n {
                return Err(Unsupported::Stack);
            }
            let values = stack.split_off(stack.len() - n);
            let v = builder.emit(
                block,
                Op::StringTemplate,
                &values,
                Type::Unknown,
                Op::StringTemplate.default_effects(),
                Imm::Int(index as i32),
            );
            stack.push(v);
        }
        // A tagged template: the tag and its `this` sit on the stack; the
        // helper consumes the substitution vector built by the preceding
        // `ArgsBase`/`ArgsPush` steps and runs the tag.
        Step::TaggedTemplate(_) => {
            let tag = stack.pop().ok_or(Unsupported::Stack)?;
            let this = stack.pop().ok_or(Unsupported::Stack)?;
            let v = builder.emit(
                block,
                Op::TaggedTemplate,
                &[this, tag],
                Type::Unknown,
                Op::TaggedTemplate.default_effects(),
                Imm::Int(index as i32),
            );
            stack.push(v);
        }
        Step::StoreLocal { slot } => {
            let value = stack.pop().ok_or(Unsupported::Stack)?;
            // A lexical store checks the *current* binding for the
            // uninitialized marker first (assignment before initialization is
            // a ReferenceError).
            if is_tdz(*slot) {
                emit_tdz_check(builder, block, *slot);
            }
            builder.emit_void(
                block,
                Op::FrameStore,
                &[value],
                Effects::write(Heap::Slots),
                Imm::Slot(*slot as u32),
            );
        }
        // `let x = v` initializes the binding: no TDZ check.
        Step::InitLocal { slot } => {
            let value = stack.pop().ok_or(Unsupported::Stack)?;
            builder.emit_void(
                block,
                Op::FrameStore,
                &[value],
                Effects::write(Heap::Slots),
                Imm::Slot(*slot as u32),
            );
        }
        Step::FusedStoreLocal { slot } => {
            // A statement-position assignment: check (when lexical), store,
            // then set the completion register to the stored value (spec
            // 6.2.2.4).
            let value = stack.pop().ok_or(Unsupported::Stack)?;
            if is_tdz(*slot) {
                emit_tdz_check(builder, block, *slot);
            }
            builder.emit_void(
                block,
                Op::FrameStore,
                &[value],
                Effects::write(Heap::Slots),
                Imm::Slot(*slot as u32),
            );
            builder.emit_void(
                block,
                Op::CompletionStore,
                &[value],
                Op::CompletionStore.default_effects(),
                Imm::None,
            );
        }
        Step::SetCompletion => {
            let value = stack.pop().ok_or(Unsupported::Stack)?;
            builder.emit_void(
                block,
                Op::CompletionStore,
                &[value],
                Op::CompletionStore.default_effects(),
                Imm::None,
            );
        }
        Step::ResetCompletion => {
            builder.emit_void(
                block,
                Op::CompletionReset,
                &[],
                Op::CompletionReset.default_effects(),
                Imm::None,
            );
        }
        // The compiled model treats the normalize and save/restore as no-ops
        // (the completion register is unobservable within a certified body).
        Step::NormalizeCompletion
        | Step::ListBegin
        | Step::ListEnd
        | Step::SaveCompletion { .. }
        | Step::RestoreCompletion { .. }
        | Step::DebugCheck { .. } => {}
        Step::Binary(op) => {
            let right = stack.pop().ok_or(Unsupported::Stack)?;
            let left = stack.pop().ok_or(Unsupported::Stack)?;
            emit_binary(builder, block, stack, *op, left, right)?;
        }
        Step::BinaryImm { op, imm } => {
            let left = stack.pop().ok_or(Unsupported::Stack)?;
            let right = builder.emit(
                block,
                Op::Const,
                &[],
                Type::Number,
                Effects::pure(),
                Imm::Float(*imm),
            );
            emit_binary(builder, block, stack, *op, left, right)?;
        }
        Step::Unary(op) => {
            let operand = stack.pop().ok_or(Unsupported::Stack)?;
            let op = unary_op(*op)?;
            let v = builder.emit(
                block,
                op,
                &[operand],
                unary_type(op),
                op.default_effects(),
                Imm::None,
            );
            stack.push(v);
        }
        // A `CallFast` (`[this, callee, a1..aN]` on the stack): the tier's first
        // call. Lifted to an opaque `Op::Call`, whose identity lowering runs it
        // through the general `call_slow` helper (I5c-0). A direct-eval call is
        // refused — the compiler never emits one (direct eval takes the vector
        // form).
        Step::CallFast {
            argc,
            direct_eval: false,
            ..
        } => {
            let argc = *argc as usize;
            if stack.len() < argc + 2 {
                return Err(Unsupported::Stack);
            }
            let args = stack.split_off(stack.len() - (argc + 2));
            let result = builder.emit(
                block,
                Op::Call,
                &args,
                Type::Unknown,
                Effects::call(),
                // The step index, so the inline pass (I5c-2c) can find this
                // site's feedback record and the guard can resume here.
                Imm::Int(index as i32),
            );
            stack.push(result);
        }
        // A `CallFastSlot` (`[a1..aN]`, the callee read from the frame slot and
        // `this` `undefined`) and a `CallFastGlobal` (`[a1..aN]`, the callee
        // through the global cell): the same opaque `Op::Call` as `CallFast`.
        Step::CallFastSlot { slot, argc, .. } => {
            let argc = *argc as usize;
            if stack.len() < argc {
                return Err(Unsupported::Stack);
            }
            let args = stack.split_off(stack.len() - argc);
            let callee = emit_frame_load(builder, block, *slot);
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
                Imm::Int(index as i32),
            );
            stack.push(result);
        }
        Step::CallFastGlobal {
            name,
            argc,
            direct_eval: false,
            ..
        } => {
            let argc = *argc as usize;
            if stack.len() < argc {
                return Err(Unsupported::Stack);
            }
            let args = stack.split_off(stack.len() - argc);
            let callee = builder.emit(
                block,
                Op::GlobalLoad,
                &[],
                Type::Unknown,
                Effects::call(),
                Imm::Atom(*name),
            );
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
                Imm::Int(index as i32),
            );
            stack.push(result);
        }
        Step::CallFastIdent { name, argc, .. } => {
            let argc = *argc as usize;
            if stack.len() < argc {
                return Err(Unsupported::Stack);
            }
            let args = stack.split_off(stack.len() - argc);
            let callee = builder.emit(
                block,
                Op::IdentLoad,
                &[],
                Type::Unknown,
                Effects::call(),
                Imm::Atom(*name),
            );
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
                Imm::Int(index as i32),
            );
            stack.push(result);
        }
        // A `CallIntrinsic` (`[this, callee, a1..aN]` on the stack): a Stage-B
        // intrinsic call. Lifted to `Op::Intrinsic` (the `Intrinsic`
        // discriminant as `Imm::Int`); the lowering reproduces the per-step fast
        // path — a `%`-identity gate plus an inline `Math` op or a narrow helper
        // — and falls back to the general call, so a lifted body keeps the
        // per-step inlining (I4a).
        Step::CallIntrinsic { kind, argc, .. } => {
            let argc = *argc as usize;
            if stack.len() < argc + 2 {
                return Err(Unsupported::Stack);
            }
            let args = stack.split_off(stack.len() - (argc + 2));
            let result = builder.emit(
                block,
                Op::Intrinsic,
                &args,
                Type::Unknown,
                Op::Intrinsic.default_effects(),
                Imm::Int(*kind as i32),
            );
            stack.push(result);
        }
        // The fused canonical loop machinery (the lift-widening slice). The
        // counter is modelled as its binding frame slot: the acc-path gate proves
        // the init a Number and every in-loop counter access is redirected to the
        // Acc steps, so `FastLoopBind`/`FastLoopStore` (which only move the
        // counter between the slot and the dedicated `Vm` field) are no-ops, and
        // the Acc steps read/write the slot. The `BuilderBind`/`BuilderStore`
        // `None` placeholders are inert; the `Some` string-builder variants and
        // the Route-B `num` slot need their own slice and refuse.
        Step::BuilderBind { slot: None } | Step::BuilderStore { slot: None } => {}
        // `num: Some(slot)` is the Route-B marker: the frame slot `slot` is the
        // loop-carried accumulator, kept in `Vm::loop_num` at run time and synced
        // by these two steps. The lift keeps it in the frame slot instead (the
        // `BinStoreNum` leaf below models that RMW), so both forms are no-ops.
        Step::FastLoopBind { .. } | Step::FastLoopStore { .. } => {}
        Step::PushAcc => {
            let slot = counter.ok_or(Unsupported::step("PushAcc"))?;
            let v = emit_frame_load(builder, block, slot);
            stack.push(v);
        }
        Step::PopAcc => {
            let slot = counter.ok_or(Unsupported::step("PopAcc"))?;
            let value = stack.pop().ok_or(Unsupported::Stack)?;
            emit_frame_store(builder, block, slot, value);
        }
        Step::IncAcc | Step::DecAcc => {
            let slot = counter.ok_or(Unsupported::step("IncAcc"))?;
            let cur = emit_frame_load(builder, block, slot);
            let one = emit_number(builder, block, 1.0);
            let op = if matches!(step, Step::IncAcc) {
                Op::Add
            } else {
                Op::Sub
            };
            let next = builder.emit(
                block,
                op,
                &[cur, one],
                Type::Unknown,
                op.default_effects(),
                Imm::None,
            );
            emit_frame_store(builder, block, slot, next);
        }
        Step::RunRegBody { ops } => {
            emit_reg_body(builder, block, ops, counter, index, stack, guard_reads)?;
        }
        // The whole-literal fused creates (I6-0a): the N value expressions are
        // already on the operand stack (in source order), so the lift pops them
        // into `Op::NewArray`/`Op::NewObject`. The lowering runs the same fused
        // helper the per-step path uses (`array_fast`/`object_fast`), so the
        // semantics are unchanged.
        Step::ArrayFast { count } => {
            let n = *count as usize;
            if stack.len() < n {
                return Err(Unsupported::Stack);
            }
            let values = stack.split_off(stack.len() - n);
            let result = builder.emit(
                block,
                Op::NewArray,
                &values,
                Type::Object,
                Op::NewArray.default_effects(),
                // The step index (the lowering passes it to the helper).
                Imm::Int(index as i32),
            );
            stack.push(result);
        }
        Step::ObjectFast { names } => {
            let n = names.len();
            if stack.len() < n {
                return Err(Unsupported::Stack);
            }
            let values = stack.split_off(stack.len() - n);
            let result = builder.emit(
                block,
                Op::NewObject,
                &values,
                Type::Object,
                Op::NewObject.default_effects(),
                Imm::Int(index as i32),
            );
            stack.push(result);
        }
        // The non-fused literal steps (I6-0b): each mirrors the per-step helper
        // with the container threaded as an SSA value (the VM's index stack
        // tracks the element index between steps, exactly as the per-step path).
        Step::ArrayBegin => {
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
        Step::ArrayElement => {
            let value = stack.pop().ok_or(Unsupported::Stack)?;
            let array = stack.pop().ok_or(Unsupported::Stack)?;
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
        Step::ArrayEnd => {
            let array = stack.pop().ok_or(Unsupported::Stack)?;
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
        Step::ObjectBegin => {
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
        Step::ObjectInitName {
            name,
            set_name,
            shorthand,
        } => {
            let value = stack.pop().ok_or(Unsupported::Stack)?;
            let object = stack.pop().ok_or(Unsupported::Stack)?;
            let name_c = emit_const(builder, block, Imm::U64(*name as u64), Type::Unknown);
            let set_c = emit_const(
                builder,
                block,
                Imm::U64(u64::from(*set_name)),
                Type::Unknown,
            );
            let short_c = emit_const(
                builder,
                block,
                Imm::U64(u64::from(*shorthand)),
                Type::Unknown,
            );
            let v = builder.emit(
                block,
                Op::ObjectInitName,
                &[object, value, name_c, set_c, short_c],
                Type::Object,
                Op::ObjectInitName.default_effects(),
                Imm::None,
            );
            stack.push(v);
        }
        // The vector-call argument steps (I-vector): the vector lives in the VM,
        // so these are effect-only (no result) except `Construct`, which pops
        // the callee and pushes the constructed value.
        Step::ArgsBase => {
            builder.emit_void(
                block,
                Op::ArgsBase,
                &[],
                Op::ArgsBase.default_effects(),
                Imm::None,
            );
        }
        Step::ArgsPush => {
            let value = stack.pop().ok_or(Unsupported::Stack)?;
            builder.emit_void(
                block,
                Op::ArgsPush,
                &[value],
                Op::ArgsPush.default_effects(),
                Imm::None,
            );
        }
        Step::ArgsSpread => {
            let iterable = stack.pop().ok_or(Unsupported::Stack)?;
            builder.emit_void(
                block,
                Op::ArgsSpread,
                &[iterable],
                Op::ArgsSpread.default_effects(),
                Imm::None,
            );
        }
        Step::Construct { .. } => {
            let callee = stack.pop().ok_or(Unsupported::Stack)?;
            let result = builder.emit(
                block,
                Op::Construct,
                &[callee],
                Type::Unknown,
                Op::Construct.default_effects(),
                Imm::None,
            );
            stack.push(result);
        }
        Step::ConstructFast { argc, .. } => {
            let argc = *argc as usize;
            if stack.len() < argc + 1 {
                return Err(Unsupported::Stack);
            }
            let args = stack.split_off(stack.len() - (argc + 1));
            let result = builder.emit(
                block,
                Op::ConstructArgs,
                &args,
                Type::Unknown,
                Op::ConstructArgs.default_effects(),
                Imm::None,
            );
            stack.push(result);
        }
        // The certified for-of/for-in head/bind/close steps (the fetch steps are
        // terminators — `TermRec::Fetch`). All are opaque helper ops: the
        // fetch step's element flow never rides the SSA operand stack.
        Step::ForOfBegin { .. } => {
            let rhs = stack.pop().ok_or(Unsupported::Stack)?;
            builder.emit_void(
                block,
                Op::ForOfBegin,
                &[rhs],
                Op::ForOfBegin.default_effects(),
                Imm::Int(index as i32),
            );
        }
        Step::ForInBegin { .. } => {
            let rhs = stack.pop().ok_or(Unsupported::Stack)?;
            builder.emit_void(
                block,
                Op::ForInBegin,
                &[rhs],
                Op::ForInBegin.default_effects(),
                Imm::Int(index as i32),
            );
        }
        Step::ForOfBindLocal { slot } => {
            let value = stack.pop().ok_or(Unsupported::Stack)?;
            builder.emit_void(
                block,
                Op::ForOfBindLocal,
                &[value],
                Op::ForOfBindLocal.default_effects(),
                Imm::Int(*slot as i32),
            );
        }
        Step::ForOfClose => {
            builder.emit_void(
                block,
                Op::ForOfClose,
                &[],
                Op::ForOfClose.default_effects(),
                Imm::None,
            );
        }
        other => return Err(Unsupported::step(step_name(other))),
    }
    Ok(())
}

/// A TDZ guard on `slot`: throw a `ReferenceError` when the slot still holds
/// the uninitialized marker. Mirrors the per-step lowerer's `emit_tdz_check`.
pub(super) fn emit_tdz_check(builder: &mut Builder, block: BlockId, slot: usize) {
    builder.emit_void(
        block,
        Op::TdzCheck,
        &[],
        Effects::read(Heap::Slots),
        Imm::Slot(slot as u32),
    );
}

/// A frame-slot load / store and a numeric constant, the building blocks of the
/// fused-loop and register-body lowering.
pub(super) fn emit_frame_load(builder: &mut Builder, block: BlockId, slot: usize) -> ValueId {
    emit_frame_load_typed(builder, block, slot, Type::Unknown)
}

/// A frame load whose value the caller has proven has type `ty` (a hoist
/// guard's checked slot, or a planned register-body slot). The lowering reads
/// the frame word directly in the `Value` representation for `Number` and
/// converts it exactly for `Int`.
pub(super) fn emit_frame_load_typed(
    builder: &mut Builder,
    block: BlockId,
    slot: usize,
    ty: Type,
) -> ValueId {
    builder.emit(
        block,
        Op::FrameLoad,
        &[],
        ty,
        Effects::read(Heap::Slots),
        Imm::Slot(slot as u32),
    )
}

pub(super) fn emit_frame_store(builder: &mut Builder, block: BlockId, slot: usize, value: ValueId) {
    builder.emit_void(
        block,
        Op::FrameStore,
        &[value],
        Effects::write(Heap::Slots),
        Imm::Slot(slot as u32),
    );
}

/// The read-update-store shared by `UpdateLocal` and the discarded `Inc`/`Dec`
/// forms: TDZ guard, frame load, `Op::UpdateValue` (the interpreter's BigInt and
/// string-aware `update_value`), frame store. Returns `(old, new)` so the caller
/// pushes whichever form the operator's prefix bit asks for — or neither, for the
/// `for` head's value-discarding update.
fn emit_slot_update(
    builder: &mut Builder,
    block: BlockId,
    slot: usize,
    op: UpdateOp,
    tdz: bool,
) -> (ValueId, ValueId) {
    if tdz {
        emit_tdz_check(builder, block, slot);
    }
    let old = emit_frame_load(builder, block, slot);
    let new = builder.emit(
        block,
        Op::UpdateValue,
        &[old],
        Type::Unknown,
        Op::UpdateValue.default_effects(),
        Imm::Int(op as i32),
    );
    emit_frame_store(builder, block, slot, new);
    (old, new)
}

fn emit_number(builder: &mut Builder, block: BlockId, v: f64) -> ValueId {
    builder.emit(
        block,
        Op::Const,
        &[],
        Type::Number,
        Effects::pure(),
        Imm::Float(v),
    )
}

/// An int32 constant (`Type::Int`), the i32 representation's constant form.
fn emit_int(builder: &mut Builder, block: BlockId, v: i32) -> ValueId {
    builder.emit(
        block,
        Op::Const,
        &[],
        Type::Int,
        Effects::pure(),
        Imm::Int(v),
    )
}

fn emit_const(builder: &mut Builder, block: BlockId, imm: Imm, ty: Type) -> ValueId {
    builder.emit(block, Op::Const, &[], ty, Effects::pure(), imm)
}

/// Lower a `RunRegBody` (`[LeafOp]`) into IR ops. The register executor's
/// accumulator is scratch, seeded `undefined` (mirrors `seed_acc_undefined`);
/// its final value is discarded and its transient operand-stack use is
/// truncated, so the run has no net stack effect. `counter` is the enclosing
/// fused loop's counter slot, which `LoadCounter` reads. Each `LeafOp` is
/// lowered to the *generic* IR op — the register path's Number-provenance
/// inline is an optimization, and the generic op computes the same
/// `apply_binary`/`apply_unary`, so the result is exact.
fn emit_reg_body(
    builder: &mut Builder,
    block: BlockId,
    ops: &[LeafOp],
    counter: Option<usize>,
    index: usize,
    stack: &[ValueId],
    guard_reads: bool,
) -> Result<(), Unsupported> {
    let mut acc = builder.emit(
        block,
        Op::Const,
        &[],
        Type::Undefined,
        Effects::pure(),
        Imm::U64(crux::Value::Undefined.bits()),
    );
    // A body with more live values than the single accumulator can hold spills
    // the accumulator (`PushAcc`) and pops it back into a binary (`BinAccPop`);
    // the pairs balance inside the body.
    let mut spill: Vec<ValueId> = Vec::new();
    // A `BinStoreNum` body keeps its loop-carried Number slot in the `Vm`
    // scratch `loop_num`, which a deopt does not restore (the compiled code
    // carries that slot in the frame instead). Such a body keeps the exact,
    // unguarded lowering rather than resume with a stale scratch.
    let uses_num_slot = ops
        .iter()
        .any(|op| matches!(op, LeafOp::BinStoreNum { .. }));
    for (pos, op) in ops.iter().enumerate() {
        let produced = emit_leaf_op(
            builder,
            block,
            op,
            acc,
            counter,
            &mut spill,
            Some(index),
            None,
        )?;
        let replaced_read = matches!(op, LeafOp::GetMemberComputedLocal { .. });
        // Only where the spill stack is empty. A resume re-enters the step with
        // the mirrored stack and captures `stack_len` AFTER popping the
        // accumulator, so a live spill would survive the run's closing truncate
        // and leak onto the operand stack. (Reads that do run with a live spill
        // keep the exact, unguarded lowering.)
        acc = if guard_reads && replaced_read && spill.is_empty() && !uses_num_slot {
            emit_reg_read_guard(builder, block, stack, produced, index, pos, counter)
        } else {
            produced
        };
    }
    Ok(())
}

/// The typer's read guard for a read *inside* a fused register body: the same
/// `Number` assertion the step lifter emits after `GetMemberName`/
/// `GetMemberComputed`, but resuming the interpreter at the `RunRegBody` step
/// and, inside it, at the op after this read (see `Imm::RegResume`).
///
/// The mirrored operand stack is the step's entry stack plus the read's value —
/// which the interpreter's resume pops back into the accumulator, leaving the
/// entry stack exactly as the step found it. The caller emits this only with an
/// empty spill stack, so the resume cannot leak a spilled accumulator past the
/// run.
fn emit_reg_read_guard(
    builder: &mut Builder,
    block: BlockId,
    stack: &[ValueId],
    value: ValueId,
    step: usize,
    pos: usize,
    counter: Option<usize>,
) -> ValueId {
    let mut args = Vec::with_capacity(stack.len() + 2);
    args.push(value);
    args.extend(stack.iter().copied());
    args.push(value);
    builder.emit(
        block,
        Op::GuardType,
        &args,
        Type::Number,
        Effects::pure(),
        Imm::RegResume {
            step: step as u32,
            op: (pos + 1) as u32,
            counter: counter.map_or(u32::MAX, |slot| slot as u32),
        },
    )
}

/// A named member read (`o.name`) as the inline member-value cell probe: a
/// speculative cell load plus its validity guard, which falls back to the
/// `get_member_name` helper on any mismatch (a getter, a proxy trap, a throwing
/// receiver, or a plain miss).
fn emit_named_read(
    builder: &mut Builder,
    block: BlockId,
    object: ValueId,
    name: crux::AtomId,
) -> ValueId {
    let cell = builder.emit(
        block,
        Op::MemberCellLoad,
        &[object],
        Type::Unknown,
        Effects::read(Heap::Slots).union(Effects::read(Heap::Members)),
        Imm::Atom(name),
    );
    builder.emit(
        block,
        Op::MemberGuard,
        &[object, cell],
        Type::Unknown,
        Effects::call(),
        Imm::Atom(name),
    )
}

/// Resolve a register operand (a leaf op's direct operand) to an SSA value: a
/// frame slot, a constant, or the accumulator-loop counter. `Acc`/`Spilled`/
/// `PostInc` and the context/per-iteration forms refuse (their own slice).
fn emit_reg_operand(
    builder: &mut Builder,
    block: BlockId,
    operand: &RegOperand,
    counter: Option<usize>,
) -> Result<ValueId, Unsupported> {
    Ok(match operand {
        RegOperand::Reg { slot, tdz } => {
            if *tdz {
                emit_tdz_check(builder, block, *slot);
            }
            emit_frame_load(builder, block, *slot)
        }
        RegOperand::Const(value) => {
            let (imm, ty) = constant(value)?;
            builder.emit(block, Op::Const, &[], ty, Effects::pure(), imm)
        }
        RegOperand::Counter => {
            let slot = counter.ok_or(Unsupported::step("RunRegBody"))?;
            emit_frame_load(builder, block, slot)
        }
        _ => return Err(Unsupported::step("RunRegBody")),
    })
}

#[allow(clippy::too_many_arguments)]
fn emit_leaf_op(
    builder: &mut Builder,
    block: BlockId,
    op: &LeafOp,
    acc: ValueId,
    counter: Option<usize>,
    spill: &mut Vec<ValueId>,
    // The `Step` call-site index for `Op::Call`'s `Imm::Int` (the inline/
    // certified-site feedback). `None` for a core-lifted body, whose calls
    // carry no Step index and must use `Imm::None`.
    call_step: Option<usize>,
    // Guard-proven slot types (the core lift's hoist-guard facts). `None` on
    // the Step path, whose lift does not model the hoist guards.
    slot_types: Option<&std::collections::HashMap<usize, Type>>,
) -> Result<ValueId, Unsupported> {
    let call_imm = match call_step {
        Some(step) => Imm::Int(step as i32),
        None => Imm::None,
    };
    let slot_type = |slot: usize| -> Type {
        slot_types
            .and_then(|types| types.get(&slot).copied())
            .unwrap_or(Type::Unknown)
    };
    let load_typed = |b: &mut Builder, slot: usize, t: bool, ty: Type| -> ValueId {
        if t {
            emit_tdz_check(b, block, slot);
        }
        emit_frame_load_typed(b, block, slot, ty)
    };
    let load = |b: &mut Builder, slot: usize, t: bool| -> ValueId {
        load_typed(b, slot, t, slot_type(slot))
    };
    let bin = |b: &mut Builder, o: Op, l: ValueId, r: ValueId| -> ValueId {
        b.emit(
            block,
            o,
            &[l, r],
            binary_type(o),
            o.default_effects(),
            Imm::None,
        )
    };
    // A binary op whose operands the source plan proved `Number` (or `Int`);
    // the result carries that type so the lowering emits the bare machine
    // operation instead of re-checking tags per iteration.
    let bin_typed = |b: &mut Builder, o: Op, l: ValueId, r: ValueId, ty: Type| -> ValueId {
        b.emit(block, o, &[l, r], ty, o.default_effects(), Imm::None)
    };
    Ok(match op {
        LeafOp::LoadReg { slot, tdz: t } => load(builder, *slot, *t),
        LeafOp::LoadCounter => {
            let slot = counter.ok_or(Unsupported::step("RunRegBody"))?;
            emit_frame_load_typed(builder, block, slot, slot_type(slot))
        }
        LeafOp::LoadConst(value) => {
            let (imm, ty) = constant(value)?;
            builder.emit(block, Op::Const, &[], ty, Effects::pure(), imm)
        }
        LeafOp::BinReg { op, slot, tdz: t } => {
            let right = load(builder, *slot, *t);
            bin(builder, binary_op(*op)?, acc, right)
        }
        LeafOp::BinLeftReg { op, slot } => {
            let left = emit_frame_load_typed(builder, block, *slot, slot_type(*slot));
            bin(builder, binary_op(*op)?, left, acc)
        }
        LeafOp::BinImm { op, imm } => {
            let right = emit_number(builder, block, *imm);
            bin(builder, binary_op(*op)?, acc, right)
        }
        LeafOp::BinImmLocal {
            op,
            slot,
            tdz: t,
            imm,
        } => {
            let left = load(builder, *slot, *t);
            let right = emit_number(builder, block, *imm);
            bin(builder, binary_op(*op)?, left, right)
        }
        LeafOp::BinConst { op, value } => {
            let (imm, ty) = constant(value)?;
            let right = builder.emit(block, Op::Const, &[], ty, Effects::pure(), imm);
            bin(builder, binary_op(*op)?, acc, right)
        }
        LeafOp::StoreReg { slot, tdz: t } => {
            if *t {
                emit_tdz_check(builder, block, *slot);
            }
            emit_frame_store(builder, block, *slot, acc);
            acc
        }
        LeafOp::BinStoreReg { op, slot } => {
            let cur = emit_frame_load_typed(builder, block, *slot, slot_type(*slot));
            let next = bin(builder, binary_op(*op)?, cur, acc);
            emit_frame_store(builder, block, *slot, next);
            next
        }
        // Route B: `loop_num = loop_num op <rhs>; acc = Number(loop_num)`. The
        // lift keeps the loop-carried slot in the frame (see the `FastLoopBind`
        // no-op), so this is the same frame RMW as `BinStoreReg` with the rhs
        // computed from the counter or a literal. `plan_loop_num` proved every
        // operand a Number, so the generic `bin` op is the f64 arithmetic the
        // interpreter's `num_arith` runs.
        LeafOp::BinStoreNum { op, slot, rhs } => {
            let counter = || counter.ok_or(Unsupported::step("RunRegBody"));
            // `plan_loop_num` proved the carried slot, the recipe operands and
            // the counter are Numbers, so the whole RMW lowers to bare f64 math.
            let cur = emit_frame_load_typed(builder, block, *slot, Type::Number);
            let num_load =
                |b: &mut Builder, s: usize| emit_frame_load_typed(b, block, s, Type::Number);
            let right = match rhs {
                NumRhs::Acc => acc,
                NumRhs::Imm(imm) => emit_number(builder, block, *imm),
                NumRhs::Counter => num_load(builder, counter()?),
                NumRhs::CounterImm { op: inner, imm } => {
                    let c = num_load(builder, counter()?);
                    let i = emit_number(builder, block, *imm);
                    bin_typed(builder, binary_op(*inner)?, c, i, Type::Number)
                }
                NumRhs::CounterImm2 {
                    op1,
                    imm1,
                    op2,
                    imm2,
                } => {
                    let c = num_load(builder, counter()?);
                    let i1 = emit_number(builder, block, *imm1);
                    let mid = bin_typed(builder, binary_op(*op1)?, c, i1, Type::Number);
                    let i2 = emit_number(builder, block, *imm2);
                    bin_typed(builder, binary_op(*op2)?, mid, i2, Type::Number)
                }
                NumRhs::Slot(other) => num_load(builder, *other),
            };
            let next = bin_typed(builder, binary_op(*op)?, cur, right, Type::Number);
            emit_frame_store(builder, block, *slot, next);
            next
        }
        // Route B (int32): `loop_num = (i32(loop_num) op rhs) & mask; acc =
        // Number(loop_num)`. The lift keeps the loop-carried slot in the frame
        // (the `FastLoopBind` no-op), so this is a frame RMW in int32: `ToInt32`
        // is `| 0`, the wrapping op is the f64 op then `| 0`, and `& mask` is
        // the source's trailing truncation.
        LeafOp::BinStoreInt {
            op,
            slot,
            rhs,
            mask,
        } => {
            let counter = || counter.ok_or(Unsupported::step("RunRegBody"));
            // The carried slot is proven int32 by the plan, so its word gets an
            // exact conversion (no range guard).
            let cur = emit_frame_load_typed(builder, block, *slot, Type::Int);
            let to_i32 = |b: &mut Builder, v: ValueId| -> ValueId {
                if b.func().value_type(v) == Type::Int {
                    return v;
                }
                let zero = emit_int(b, block, 0);
                b.emit(
                    block,
                    Op::BitOr,
                    &[v, zero],
                    Type::Int,
                    Op::BitOr.default_effects(),
                    Imm::None,
                )
            };
            // The unproven `CounterChecked` keeps the exact f64 op then `ToInt32`
            // (the counter may be outside int32); every other rhs is a proven i32.
            let wrapped = match rhs {
                IntRhs::CounterChecked => {
                    let right = emit_frame_load_typed(builder, block, counter()?, Type::Number);
                    let f64_op = match op {
                        BinaryOp::Add => Op::Add,
                        BinaryOp::Sub => Op::Sub,
                        BinaryOp::Mul => Op::Mul,
                        _ => return Err(Unsupported::step("RunRegBody")),
                    };
                    let combined = bin_typed(builder, f64_op, cur, right, Type::Number);
                    to_i32(builder, combined)
                }
                _ => {
                    let left = cur;
                    let right = match rhs {
                        IntRhs::Imm(i) => emit_int(builder, block, *i),
                        IntRhs::Counter => {
                            emit_frame_load_typed(builder, block, counter()?, Type::Int)
                        }
                        IntRhs::CounterBit { op: bit, imm } => {
                            let c = emit_frame_load_typed(builder, block, counter()?, Type::Int);
                            let i = emit_int(builder, block, *imm);
                            bin(builder, binary_op(*bit)?, c, i)
                        }
                        IntRhs::Acc => to_i32(builder, acc),
                        IntRhs::CounterChecked => unreachable!(),
                    };
                    // A proven-int32 rhs runs as a wrapping i32 op — exactly
                    // `ToInt32` of the f64 sum — so the chain stays i32 with no
                    // `| 0` and no f64 round trip.
                    let int = match op {
                        BinaryOp::Add => Op::IntAdd,
                        BinaryOp::Sub => Op::IntSub,
                        BinaryOp::Mul => Op::IntMul,
                        _ => return Err(Unsupported::step("RunRegBody")),
                    };
                    bin(builder, int, left, right)
                }
            };
            // A mask of `-1` is the identity (`x & -1`), so skip the op.
            let next = if *mask == -1 {
                wrapped
            } else {
                let m = emit_int(builder, block, *mask);
                bin(builder, Op::BitAnd, wrapped, m)
            };
            emit_frame_store(builder, block, *slot, next);
            next
        }
        // acc = frame[slot].name (the fused `LoadLocal` + `GetMemberName`): the
        // same inline member-value cell probe as the `Step::GetMemberName` arm.
        LeafOp::GetMemberNameLocal {
            object_slot,
            tdz: t,
            name,
        } => {
            let object = load(builder, *object_slot, *t);
            emit_named_read(builder, block, object, *name)
        }
        // acc = frame[slot][key] (the fused `LoadLocal` + `GetMemberComputed`):
        // the same inline element read (dense/typed arm, then the computed-read
        // cell) as the `Step::GetMemberComputed` arm.
        LeafOp::GetMemberComputedLocal {
            object_slot,
            tdz: t,
            key,
        } => {
            let object = load(builder, *object_slot, *t);
            // An `Acc` key is the live accumulator (`a[k & MASK]`): the
            // object load did not touch it, and `ElementLoad` consumes the
            // SSA value before any later write.
            let key = match key {
                RegOperand::Acc => acc,
                key => emit_reg_operand(builder, block, key, counter)?,
            };
            builder.emit(
                block,
                Op::ElementLoad,
                &[object, key],
                Type::Unknown,
                Effects::call(),
                Imm::None,
            )
        }
        // The register-body member stores (`o.name = v`): the object is the
        // accumulator (`StoreMemberName`) or a frame slot (`StoreMemberNameLocal`),
        // the value a register/const operand or the accumulator. Effect-only;
        // the accumulator is unchanged (the per-step register executor discards
        // the assigned value).
        LeafOp::StoreMemberName { name, value } => {
            let value = emit_reg_operand(builder, block, value, counter)?;
            builder.emit_void(
                block,
                Op::MemberStore,
                &[acc, value],
                Op::MemberStore.default_effects(),
                Imm::Atom(*name),
            );
            acc
        }
        LeafOp::StoreMemberNameLocal { object_slot, name } => {
            let object = emit_frame_load(builder, block, *object_slot);
            builder.emit_void(
                block,
                Op::MemberStore,
                &[object, acc],
                Op::MemberStore.default_effects(),
                Imm::Atom(*name),
            );
            acc
        }
        // The named member read-modify-write (`o.x op= v`): the read, the
        // combine, and the store the three register ops performed, as the
        // same three IR ops over one captured receiver. The accumulator keeps
        // the combined value, like the register ops it replaces.
        LeafOp::CompoundMemberNameLocal {
            object_slot,
            name,
            op,
            rhs,
        } => {
            let object = emit_frame_load(builder, block, *object_slot);
            let old = emit_named_read(builder, block, object, *name);
            let right = emit_reg_operand(builder, block, rhs, counter)?;
            let next = bin(builder, binary_op(*op)?, old, right);
            builder.emit_void(
                block,
                Op::MemberStore,
                &[object, next],
                Op::MemberStore.default_effects(),
                Imm::Atom(*name),
            );
            next
        }
        // acc = acc[key] (the register `GetMemberComputed`): the object is the
        // live accumulator, the key a direct operand. The same inline element
        // read as the local form, with the receiver already in `acc`.
        LeafOp::GetMemberComputed { key } => {
            let key = emit_reg_operand(builder, block, key, counter)?;
            builder.emit(
                block,
                Op::ElementLoad,
                &[acc, key],
                Type::Unknown,
                Effects::call(),
                Imm::None,
            )
        }
        // The computed register-body store (`acc[key] = value`): the object is
        // the accumulator, key and value direct operands. Effect-only; the
        // accumulator is unchanged.
        LeafOp::StoreMemberComputed { key, value } => {
            let key = emit_reg_operand(builder, block, key, counter)?;
            let value = emit_reg_operand(builder, block, value, counter)?;
            builder.emit_void(
                block,
                Op::ElementStore,
                &[acc, key, value],
                Op::ElementStore.default_effects(),
                Imm::None,
            );
            acc
        }
        // The computed register-body store (`o[k] = v`): the object is a frame
        // slot, the key and value direct operands. Effect-only; the accumulator
        // is unchanged.
        LeafOp::StoreMemberComputedSlot {
            object_slot,
            key,
            value,
        } => {
            let object = emit_frame_load(builder, block, *object_slot);
            let key = emit_reg_operand(builder, block, key, counter)?;
            let value = emit_reg_operand(builder, block, value, counter)?;
            builder.emit_void(
                block,
                Op::ElementStore,
                &[object, key, value],
                Op::ElementStore.default_effects(),
                Imm::None,
            );
            acc
        }
        // The same store with the value in the accumulator (`o[k] = v` where
        // the value expression reused the accumulator): the key is a
        // re-readable operand (the scratch slot the lowering spills it to).
        LeafOp::StoreMemberComputedLocal { object_slot, key } => {
            let object = emit_frame_load(builder, block, *object_slot);
            let key = emit_reg_operand(builder, block, key, counter)?;
            builder.emit_void(
                block,
                Op::ElementStore,
                &[object, key, acc],
                Op::ElementStore.default_effects(),
                Imm::None,
            );
            acc
        }
        // The operand-stack spill: `PushAcc` saves the accumulator, `BinAccPop`
        // pops it back into a binary with the current accumulator.
        LeafOp::PushAcc => {
            spill.push(acc);
            acc
        }
        // The register lane's argument materialization: the slot lands on the
        // register body's model stack (`spill`), where a following call op
        // consumes it in source order.
        LeafOp::PushReg { slot, tdz: t } => {
            let value = load(builder, *slot, *t);
            spill.push(value);
            acc
        }
        // The call ops: the lift's calls are `Op::Call`/`Op::Intrinsic` over
        // `[this, callee, args..]`, so the materialized region is exactly the
        // operand list. The result becomes the accumulator (the ops' contract).
        LeafOp::CallFastSlot {
            callee_slot, argc, ..
        } => {
            let argc = *argc as usize;
            if spill.len() < argc {
                return Err(Unsupported::Stack);
            }
            let args = spill.split_off(spill.len() - argc);
            let callee = emit_frame_load(builder, block, *callee_slot);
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
            builder.emit(
                block,
                Op::Call,
                &call_args,
                Type::Unknown,
                Effects::call(),
                call_imm.clone(),
            )
        }
        LeafOp::CallFast { argc, .. } => {
            let argc = *argc as usize;
            if spill.len() < argc + 2 {
                return Err(Unsupported::Stack);
            }
            let call_args = spill.split_off(spill.len() - (argc + 2));
            builder.emit(
                block,
                Op::Call,
                &call_args,
                Type::Unknown,
                Effects::call(),
                call_imm.clone(),
            )
        }
        LeafOp::CallFastIdent { name, argc, .. } => {
            let argc = *argc as usize;
            if spill.len() < argc {
                return Err(Unsupported::Stack);
            }
            let args = spill.split_off(spill.len() - argc);
            let callee = builder.emit(
                block,
                Op::IdentLoad,
                &[],
                Type::Unknown,
                Effects::call(),
                Imm::Atom(*name),
            );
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
            builder.emit(
                block,
                Op::Call,
                &call_args,
                Type::Unknown,
                Effects::call(),
                call_imm.clone(),
            )
        }
        // acc = acc.name — the same inline member-value cell probe the
        // `Step::GetMemberName` and `LeafOp::GetMemberNameLocal` arms use. This
        // is the shape a `x.length`/`o.field` read takes inside a fused loop
        // body, so refusing it kept every such body on the per-step tier.
        LeafOp::GetMemberName { name } => emit_named_read(builder, block, acc, *name),
        LeafOp::BinAccPop { op } => {
            let left = spill.pop().ok_or(Unsupported::Stack)?;
            bin(builder, binary_op(*op)?, left, acc)
        }
        // The remaining leaf ops (the member/frame-vector stores, the `UpdateAcc`
        // BigInt case, the Route-B int form, and the context/per-iteration reads)
        // need their own slice; refuse so the body keeps the per-step path.
        // Name the refusing op: a family this coarse cannot be sized.
        _ => return Err(Unsupported::step(leaf_op_name(op))),
    })
}

/// Emit the comparison of a fused test step and return the condition value plus
/// whether the step jumps to its target when that condition is *true* (only
/// `JumpIfNeqImm` does; every other fused test jumps when it is false). Mirrors
/// `jump_if_rel_imm`/`jump_if_rel_limit`/`jump_if_rel_global` and
/// `jump_if_strict_eq_imm`.
fn emit_fused_test(
    builder: &mut Builder,
    block: BlockId,
    step: &Step,
    tdz: &[bool],
    counter: Option<usize>,
) -> Result<(ValueId, bool), Unsupported> {
    let slot_load = |b: &mut Builder, slot: usize| -> ValueId {
        if tdz.get(slot).copied().unwrap_or(false) {
            emit_tdz_check(b, block, slot);
        }
        b.emit(
            block,
            Op::FrameLoad,
            &[],
            Type::Unknown,
            Effects::read(Heap::Slots),
            Imm::Slot(slot as u32),
        )
    };
    let num = |b: &mut Builder, v: f64| -> ValueId {
        b.emit(
            block,
            Op::Const,
            &[],
            Type::Number,
            Effects::pure(),
            Imm::Float(v),
        )
    };
    let global = |b: &mut Builder, name: crux::AtomId| -> ValueId {
        b.emit(
            block,
            Op::GlobalLoad,
            &[],
            Type::Unknown,
            Effects::call(),
            Imm::Atom(name),
        )
    };
    let cmp = |b: &mut Builder, op: Op, l: ValueId, r: ValueId| -> ValueId {
        b.emit(
            block,
            op,
            &[l, r],
            Type::Bool,
            op.default_effects(),
            Imm::None,
        )
    };
    Ok(match step {
        Step::JumpIfLtImm { slot, imm, .. } => {
            let l = slot_load(builder, *slot);
            let r = num(builder, *imm);
            (cmp(builder, Op::Lt, l, r), false)
        }
        Step::JumpIfLeImm { slot, imm, .. } => {
            let l = slot_load(builder, *slot);
            let r = num(builder, *imm);
            (cmp(builder, Op::Le, l, r), false)
        }
        Step::JumpIfGtImm { slot, imm, .. } => {
            let l = slot_load(builder, *slot);
            let r = num(builder, *imm);
            (cmp(builder, Op::Gt, l, r), false)
        }
        Step::JumpIfGeImm { slot, imm, .. } => {
            let l = slot_load(builder, *slot);
            let r = num(builder, *imm);
            (cmp(builder, Op::Ge, l, r), false)
        }
        Step::JumpIfEqImm { slot, imm, .. } => {
            let l = slot_load(builder, *slot);
            let r = num(builder, *imm);
            (cmp(builder, Op::StrictEq, l, r), false)
        }
        Step::JumpIfNeqImm { slot, imm, .. } => {
            let l = slot_load(builder, *slot);
            let r = num(builder, *imm);
            (cmp(builder, Op::StrictEq, l, r), true)
        }
        Step::JumpIfRelLimit {
            op, slot, limit, ..
        } => {
            let l = slot_load(builder, *slot);
            let r = match limit {
                RelLimit::Imm(i) => num(builder, *i),
                RelLimit::Slot(s) => slot_load(builder, *s),
                RelLimit::Global(name) => global(builder, *name),
            };
            (cmp(builder, binary_op(*op)?, l, r), false)
        }
        Step::JumpIfLtGlobalImm { name, imm, .. } => {
            let l = global(builder, *name);
            let r = num(builder, *imm);
            (cmp(builder, Op::Lt, l, r), false)
        }
        Step::JumpIfLeGlobalImm { name, imm, .. } => {
            let l = global(builder, *name);
            let r = num(builder, *imm);
            (cmp(builder, Op::Le, l, r), false)
        }
        Step::JumpIfGtGlobalImm { name, imm, .. } => {
            let l = global(builder, *name);
            let r = num(builder, *imm);
            (cmp(builder, Op::Gt, l, r), false)
        }
        Step::JumpIfGeGlobalImm { name, imm, .. } => {
            let l = global(builder, *name);
            let r = num(builder, *imm);
            (cmp(builder, Op::Ge, l, r), false)
        }
        // The fused loop head: increment the counter, re-test, and jump back to
        // the body when the test passes. The acc-path (`FastLoopVar::Counter`)
        // counter is Number-proven, so plain arithmetic is exact; a frame-slot
        // (`Slot`) counter may be a non-Number (`fast_loop_inc`'s general path),
        // so its update is the generic `++`/`--` (`Op::UpdateValue`). A global
        // counter needs the identifier update machinery — refused.
        Step::FastLoopHead {
            var,
            op,
            limit,
            inc,
            ..
        } => {
            let slot = match var {
                FastLoopVar::Counter => counter.ok_or(Unsupported::step("FastLoopHead"))?,
                FastLoopVar::Slot(slot) => *slot,
                FastLoopVar::Global(_) => return Err(Unsupported::step("FastLoopHead")),
            };
            let cur = slot_load(builder, slot);
            let next = if matches!(var, FastLoopVar::Counter) {
                let one = num(builder, 1.0);
                let step_op = match inc {
                    UpdateOp::Increment => Op::Add,
                    UpdateOp::Decrement => Op::Sub,
                };
                builder.emit(
                    block,
                    step_op,
                    &[cur, one],
                    Type::Unknown,
                    step_op.default_effects(),
                    Imm::None,
                )
            } else {
                builder.emit(
                    block,
                    Op::UpdateValue,
                    &[cur],
                    Type::Unknown,
                    Op::UpdateValue.default_effects(),
                    Imm::Int(*inc as i32),
                )
            };
            builder.emit_void(
                block,
                Op::FrameStore,
                &[next],
                Effects::write(Heap::Slots),
                Imm::Slot(slot as u32),
            );
            let limit_v = match limit {
                RelLimit::Imm(i) => num(builder, *i),
                RelLimit::Slot(s) => slot_load(builder, *s),
                RelLimit::Global(name) => global(builder, *name),
            };
            (cmp(builder, binary_op(*op)?, next, limit_v), true)
        }
        // A LICM hoist guard: the compiler's pre-loop probe that hoists the
        // loop's invariant member/global reads into hidden slots. On a hit the
        // GUARDED copy (the fall-through) runs with the reads done once; on a
        // miss the general copy.
        //
        // The probe is modelled and lifting it is still refused, on measurement.
        // `Op::HoistGuard` (through the shared `Vm::hoist_*_guard` methods) plus
        // slot-precise promotion (the probe's operand slots are flushed before
        // it, so the accumulator stays an SSA candidate) leave five of the six
        // rows this unblocks 1.36–3.62× *slower* than the per-step tier
        // (`own_read` 3.62, `object_read` 1.43, `nested_read` 1.36,
        // `declarative_read` 1.36, `proto_read` 1.08; `obj_prop` at parity only
        // because its int path now refuses).
        //
        // The reason is the body's shape, not the probe: a guarded body carries
        // two copies of the loop writing the same slots, and `narrow`'s slot
        // prover is whole-body and flow-insensitive, so the general copy's
        // imprecise store is evidence against the guarded copy. The compiler
        // proved the guarded copy numeric (`BinStoreNum`), and the lift throws
        // that proof away (`binary_type(Op::Add)` is `Unknown`), so the proof
        // has to be re-derived and cannot be. Closing this needs region-scoped
        // facts (the guard's own payload, applied to the blocks its hit edge
        // dominates) — then the probe model above can come back unchanged.
        Step::HoistMemberGuard { .. } | Step::HoistGlobalGuard { .. } => {
            return Err(Unsupported::step(step_name(step)));
        }
        other => return Err(Unsupported::step(step_name(other))),
    })
}

fn emit_binary(
    builder: &mut Builder,
    block: BlockId,
    stack: &mut Vec<ValueId>,
    op: BinaryOp,
    left: ValueId,
    right: ValueId,
) -> Result<(), Unsupported> {
    // The negated comparisons have no IR op of their own: `x != y` is
    // `!(x == y)` (and the strict forms likewise), and `Op::Not` on the
    // comparison's canonical `Bool` is a pure bit flip, so the pair is two
    // instructions and no helper.
    let (op, negate) = match op {
        BinaryOp::NotEqual => (Op::Eq, true),
        BinaryOp::StrictNotEqual => (Op::StrictEq, true),
        other => (binary_op(other)?, false),
    };
    let v = builder.emit(
        block,
        op,
        &[left, right],
        binary_type(op),
        op.default_effects(),
        Imm::None,
    );
    let v = if negate {
        builder.emit(
            block,
            Op::Not,
            &[v],
            Type::Bool,
            Op::Not.default_effects(),
            Imm::None,
        )
    } else {
        v
    };
    stack.push(v);
    Ok(())
}

pub(super) fn constant(value: &crux::Value) -> Result<(Imm, Type), Unsupported> {
    if let Some(n) = value.as_number() {
        return Ok((Imm::Float(n), Type::Number));
    }
    if let Some(b) = value.as_boolean() {
        return Ok((Imm::Bool(b), Type::Bool));
    }
    if value.is_undefined() {
        return Ok((Imm::U64(crux::Value::Undefined.bits()), Type::Undefined));
    }
    if value.is_null() {
        return Ok((Imm::U64(crux::Value::Null.bits()), Type::Null));
    }
    // A heap constant (a string literal) embeds its NaN-boxed pointer bits
    // directly — sound for the same reason the per-step `const_value` does it:
    // the box never moves, and the `Push` step the body holds keeps it alive
    // for the compiled code's lifetime.
    if value.is_string() {
        return Ok((Imm::U64(value.bits()), Type::String));
    }
    Err(Unsupported::step("Push"))
}

pub(super) fn binary_op(op: BinaryOp) -> Result<Op, Unsupported> {
    Ok(match op {
        BinaryOp::Exp => Op::Pow,
        BinaryOp::Mul => Op::Mul,
        BinaryOp::Div => Op::Div,
        BinaryOp::Rem => Op::Mod,
        BinaryOp::Add => Op::Add,
        BinaryOp::Sub => Op::Sub,
        BinaryOp::LeftShift => Op::Shl,
        BinaryOp::RightShift => Op::Shr,
        BinaryOp::UnsignedRightShift => Op::UShr,
        BinaryOp::LessThan => Op::Lt,
        BinaryOp::GreaterThan => Op::Gt,
        BinaryOp::LessEqual => Op::Le,
        BinaryOp::GreaterEqual => Op::Ge,
        BinaryOp::Equal => Op::Eq,
        BinaryOp::StrictEqual => Op::StrictEq,
        BinaryOp::BitAnd => Op::BitAnd,
        BinaryOp::BitXor => Op::BitXor,
        BinaryOp::BitOr => Op::BitOr,
        // The negated forms are lowered by `emit_binary`, which has room for
        // the trailing `Not`; a *leaf* op that reaches here still refuses.
        BinaryOp::In | BinaryOp::Instanceof | BinaryOp::NotEqual | BinaryOp::StrictNotEqual => {
            return Err(Unsupported::step("Binary"));
        }
    })
}

pub(super) fn unary_op(op: UnaryOp) -> Result<Op, Unsupported> {
    Ok(match op {
        UnaryOp::Plus => Op::ToNumber,
        UnaryOp::Minus => Op::Neg,
        UnaryOp::BitNot => Op::BitNot,
        UnaryOp::Not => Op::Not,
        UnaryOp::Delete | UnaryOp::Void | UnaryOp::Typeof => {
            return Err(Unsupported::step("Unary"));
        }
    })
}

pub(super) fn binary_type(op: Op) -> Type {
    match op {
        Op::Eq | Op::StrictEq | Op::In | Op::Instanceof | Op::Lt | Op::Le | Op::Gt | Op::Ge => {
            Type::Bool
        }
        Op::BitAnd | Op::BitOr | Op::BitXor | Op::Shl | Op::Shr => Type::Int,
        Op::IntAdd | Op::IntSub | Op::IntMul => Type::Int,
        // `>>>` answers a `ToUint32` (`0..2^32-1`), which is a Number but not a
        // signed int32 — typing it `Int` would make the i32 representation
        // convert it with the wrong signedness.
        Op::UShr => Type::Number,
        _ => Type::Unknown,
    }
}

pub(super) fn unary_type(op: Op) -> Type {
    match op {
        Op::Not => Type::Bool,
        Op::BitNot => Type::Int,
        _ => Type::Number,
    }
}

fn step_name(step: &Step) -> String {
    let known: &'static str = match step {
        Step::Jump(_)
        | Step::JumpIfFalse(_)
        | Step::JumpIfTrue(_)
        | Step::JumpIfFalseKeep(_)
        | Step::JumpIfTrueKeep(_) => "control",
        Step::Return => "Return",
        // The allocation and string literal families name themselves, so the
        // `opt bail` diagnostic says which step blocked a body (I6) rather than
        // the generic "step".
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
        Step::RegExpLiteral { .. } => "RegExpLiteral",
        Step::PushStr(_) | Step::PushConst(_) | Step::TemplateSub | Step::TemplateJoin { .. } => {
            "String"
        }
        // I4a: name the intrinsic call (the `Math.*`/array/collection sweep),
        // so the coverage probe can count bodies gated on it.
        Step::CallIntrinsic { .. } => "CallIntrinsic",
        // The LICM hoist guards are refused *by design* (an always-miss opt
        // body is a measured pessimization — see `emit_fused_test`), so the
        // bail names the reason rather than falling into the anonymous `step`
        // bucket: these bodies are outside the tier until the probe is
        // modelled.
        Step::HoistMemberGuard { .. } | Step::HoistGlobalGuard { .. } => "HoistGuard",
        // The try/catch, switch, generator and context-update families: each
        // needs machinery this lift does not model, and each has appeared as a
        // first blocker in the corpus, so name it for the coverage probe.
        Step::LeaveBlock | Step::Exit { .. } | Step::EnterTry { .. } | Step::CatchBind { .. } => {
            "Try"
        }
        Step::SwitchDisc | Step::SwitchTest { .. } => "Switch",
        Step::Break { .. } => "Break",
        Step::Continue { .. } => "Continue",
        Step::Yield { .. } => "Generator",
        Step::UpdateContextSlot { .. } => "UpdateContextSlot",
        // The fused canonical `for` loop family (the lift's remaining I2 part);
        // named so the probe can tell a body blocked solely on it + the
        // intrinsic apart from one with other blockers.
        Step::FastLoopHead { .. }
        | Step::FastLoopBind { .. }
        | Step::FastLoopStore { .. }
        | Step::BuilderBind { .. }
        | Step::BuilderStore { .. }
        | Step::RunRegBody { .. }
        | Step::PushAcc
        | Step::PopAcc
        | Step::IncAcc
        | Step::DecAcc => "FusedLoop",
        // No catch-all name: a step this list has not grouped names itself from
        // its own variant, so the `opt bail` census can still attribute it. The
        // earlier `_ => "step"` collapsed every unlisted family into one bucket
        // that the coverage probe could not act on.
        _ => "",
    };
    if known.is_empty() {
        variant_name(&format!("{step:?}")).to_string()
    } else {
        known.to_string()
    }
}

/// The debug name of a value's variant (up to its first payload character),
/// e.g. `ArrayFast` from `ArrayFast { count: 3 }`.
fn variant_name(debug: &str) -> &str {
    debug.split(['(', '{', ' ']).next().unwrap_or(debug)
}

/// The name of a refused leaf op, for [`Unsupported::Step`]. The register-body
/// family used to refuse as one opaque `"RunRegBody"`, which says nothing
/// about which op is missing and is exactly the bucket `JIT_DUMP_STEPS` cannot
/// size.
fn leaf_op_name(op: &LeafOp) -> &'static str {
    match op {
        LeafOp::LoadReg { .. } => "leaf:LoadReg",
        LeafOp::LoadContext { .. } => "leaf:LoadContext",
        LeafOp::LoadPerIter { .. } => "leaf:LoadPerIter",
        LeafOp::LoadCounter => "leaf:LoadCounter",
        LeafOp::LoadConst(..) => "leaf:LoadConst",
        LeafOp::BinReg { .. } => "leaf:BinReg",
        LeafOp::BuilderAppend { .. } => "leaf:BuilderAppend",
        LeafOp::BuilderLength { .. } => "leaf:BuilderLength",
        LeafOp::BinContext { .. } => "leaf:BinContext",
        LeafOp::BinPerIter { .. } => "leaf:BinPerIter",
        LeafOp::BinImm { .. } => "leaf:BinImm",
        LeafOp::BinConst { .. } => "leaf:BinConst",
        LeafOp::BinImmLocal { .. } => "leaf:BinImmLocal",
        LeafOp::BinCtxReg { .. } => "leaf:BinCtxReg",
        LeafOp::StoreReg { .. } => "leaf:StoreReg",
        LeafOp::StoreMemberName { .. } => "leaf:StoreMemberName",
        LeafOp::StoreMemberNameLocal { .. } => "leaf:StoreMemberNameLocal",
        LeafOp::CompoundMemberNameLocal { .. } => "leaf:CompoundMemberNameLocal",
        LeafOp::StoreMemberComputed { .. } => "leaf:StoreMemberComputed",
        LeafOp::StoreMemberComputedSlot { .. } => "leaf:StoreMemberComputedSlot",
        LeafOp::StoreMemberComputedLocal { .. } => "leaf:StoreMemberComputedLocal",
        LeafOp::CompoundMemberComputedLocal { .. } => "leaf:CompoundMemberComputedLocal",
        LeafOp::UpdateMemberComputedLocal { .. } => "leaf:UpdateMemberComputedLocal",
        LeafOp::UpdateReg { .. } => "leaf:UpdateReg",
        LeafOp::GetMemberName { .. } => "leaf:GetMemberName",
        LeafOp::GetMemberComputed { .. } => "leaf:GetMemberComputed",
        LeafOp::GetMemberNameLocal { .. } => "leaf:GetMemberNameLocal",
        LeafOp::GetMemberComputedLocal { .. } => "leaf:GetMemberComputedLocal",
        LeafOp::PushAcc => "leaf:PushAcc",
        LeafOp::PushReg { .. } => "leaf:PushReg",
        LeafOp::CallFastSlot { .. } => "leaf:CallFastSlot",
        LeafOp::CallFast { .. } => "leaf:CallFast",
        LeafOp::CallFastIdent { .. } => "leaf:CallFastIdent",
        LeafOp::BinAccPop { .. } => "leaf:BinAccPop",
        LeafOp::UpdateAcc { .. } => "leaf:UpdateAcc",
        LeafOp::BinLeftReg { .. } => "leaf:BinLeftReg",
        LeafOp::BinStoreReg { .. } => "leaf:BinStoreReg",
        LeafOp::BinStoreNum { .. } => "leaf:BinStoreNum",
        LeafOp::BinStoreInt { .. } => "leaf:BinStoreInt",
        LeafOp::BinRemConst { .. } => "leaf:BinRemConst",
        LeafOp::ReturnAcc => "leaf:ReturnAcc",
        LeafOp::Jump(_) => "leaf:Jump",
        LeafOp::JumpIfFalsy(_) => "leaf:JumpIfFalsy",
    }
}

/// The distinct step *variants* that actually block the lift in `body`, sorted —
/// a probe aid for `JIT_DUMP_STEPS`. `stack_delta` mirrors `emit_step`'s support
/// and errors on every step outside the subset, so a removed terminator leaves
/// exactly the blocking variants (listed once even when the body has several).
/// Variant names, not `step_name`'s coarse families, so the specific blocker is
/// visible (e.g. `ArgsBase` rather than `step`).
pub(crate) fn blocking_step_names(body: &CompiledBody) -> Vec<String> {
    let mut names: Vec<String> = body
        .steps
        .iter()
        .filter(|step| {
            let terminator_ok = matches!(
                step,
                Step::Return
                    | Step::Jump(_)
                    | Step::JumpIfFalse(_)
                    | Step::JumpIfTrue(_)
                    | Step::JumpIfFalseKeep(_)
                    | Step::JumpIfTrueKeep(_)
            ) || is_fused_test(step);
            !terminator_ok && stack_delta(step).is_err()
        })
        .map(|step| {
            let debug = format!("{step:?}");
            variant_name(&debug).to_string()
        })
        .collect();
    names.sort_unstable();
    names.dedup();
    names
}

/// A probe aid (`JIT_DUMP_STEPS`): the distinct *step-variant* names in `body`,
/// including every `LeafOp` inside a `RunRegBody` (prefixed `leaf:`).
/// `step_name`/`blocking_step_names` are too coarse for the fused-loop
/// reshaping — they collapse the whole `FastLoop*`/`Builder*`/`RunRegBody`
/// family into `FusedLoop`, and say nothing about which leaf ops the register
/// body uses.
pub(crate) fn shape_census(body: &CompiledBody) -> String {
    let mut names: Vec<String> = Vec::new();
    for step in &body.steps {
        let debug = format!("{step:?}");
        names.push(variant_name(&debug).to_string());
        if let Step::RunRegBody { ops } = step {
            for op in ops.iter() {
                let leaf = format!("{op:?}");
                names.push(format!("leaf:{}", variant_name(&leaf)));
            }
        }
    }
    names.sort();
    names.dedup();
    names.join(",")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::opt::ir::{Imm, Op, Term, Type};
    use crux::Value;
    use runtime::ir::{CompiledBody, ScopeInfo};

    /// A certified-style scope for the hand-built test bodies: `frame_size`
    /// slots, all `var`-like (no TDZ), nothing captured.
    fn scope(frame_size: usize) -> ScopeInfo {
        ScopeInfo {
            frame_size,
            arity: 0,
            slots: Default::default(),
            tdz_store: vec![false; frame_size],
            shadow_slots: Default::default(),
            shadowed_catch_params: Default::default(),
            context_names: Vec::new(),
            context_tdz: Vec::new(),
            context_const: Vec::new(),
            context_param: Vec::new(),
            context_slots: Default::default(),
            context_names_shared: std::cell::Cell::new(None),
            arguments_slot: None,
            arguments_formals: None,
            this_slot: None,
            captured_this: None,
            captured_arguments: None,
            captured_new_target: None,
            args_alias: false,
            captured_catch_params: Default::default(),
            annex_b: Vec::new(),
            statement_fns: Vec::new(),
        }
    }

    fn body(steps: Vec<Step>, frame_size: usize) -> CompiledBody {
        let max_stack = runtime::ir::max_stack_usage(&steps);
        CompiledBody {
            steps,
            consts: Vec::new(),
            body_site: 0,
            handlers: Vec::new(),
            strict: false,
            script: std::cell::Cell::new(None),
            deopt_retries: std::cell::Cell::new(0),
            scope: Some(scope(frame_size)),
            env_constant: true,
            leaf: false,
            leaf_needs_env: false,
            leaf_uses_env: false,
            leaf_ops: None,
            reg_ops: None,
            script_globals: None,
            jit_info: std::cell::Cell::new(0),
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
            max_stack,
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
            core_body: Default::default(),
        }
    }

    fn ops(func: &Function, block: BlockId) -> Vec<Op> {
        func.block(block).insts.iter().map(|i| i.op).collect()
    }

    /// A member read inside a `new (...)` argument run must not take the
    /// typer's read guard: the fusion swallows the run's `ArgsBase`, so a guard
    /// here deopts the INTERPRETER into the middle of the run, where the run's
    /// `Construct` finds no argument boundary and throws "Construct without an
    /// argument boundary". Octane's `earley-boyer` hit exactly that.
    #[test]
    fn a_construct_argument_run_is_lifted_without_a_read_guard() {
        let member = crux::intern(&[u16::from(b'x')]);
        // new C(o.x, 1): the callee, then the run, which fuses into one op.
        let b = body(
            vec![
                Step::LoadLocal { slot: 0 },
                Step::ArgsBase,
                Step::LoadLocal { slot: 1 },
                Step::GetMemberName { name: member },
                Step::ArgsPush,
                Step::Push(Value::Number(1.0)),
                Step::ArgsPush,
                Step::Construct {
                    span: crux::Span::empty(0),
                },
                Step::Return,
            ],
            2,
        );
        let func = lift_impl(&b, true).expect("lifts");
        let ops = ops(&func, func.entry());
        assert!(ops.contains(&Op::ConstructArgs), "the run fuses: {ops:?}");
        assert!(
            !ops.contains(&Op::GuardType),
            "no guard inside the fused run: {ops:?}"
        );
    }

    /// A `ConstructFast` step (`[callee, a1..aN]` on the operand stack) lifts
    /// to `Op::ConstructArgs` with the callee first, matching the old
    /// `ArgsBase`/`ArgsPush`/`Construct` fusion's operand order and no read
    /// guard inside the region.
    #[test]
    fn a_construct_fast_step_lifts_to_construct_args() {
        let member = crux::intern(&[u16::from(b'x')]);
        let b = body(
            vec![
                Step::LoadLocal { slot: 0 },
                Step::LoadLocal { slot: 1 },
                Step::GetMemberName { name: member },
                Step::Push(Value::Number(1.0)),
                Step::ConstructFast {
                    argc: 2,
                    span: crux::Span::empty(0),
                },
                Step::Return,
            ],
            2,
        );
        let func = lift_impl(&b, true).expect("lifts");
        let entry = func.entry();
        let ops = ops(&func, entry);
        assert!(ops.contains(&Op::ConstructArgs), "the step lifts: {ops:?}");
        let inst = func
            .block(entry)
            .insts
            .iter()
            .find(|inst| inst.op == Op::ConstructArgs)
            .expect("a ConstructArgs instruction");
        assert_eq!(inst.args.len(), 3, "callee + two arguments");
        assert!(
            ops.contains(&Op::GuardType),
            "the member read is still guarded: {ops:?}"
        );
    }

    #[test]
    fn lifts_a_straight_line_arithmetic_body() {
        // return (1 + 2) - f[0];
        let b = body(
            vec![
                Step::Push(Value::Number(1.0)),
                Step::Push(Value::Number(2.0)),
                Step::Binary(BinaryOp::Add),
                Step::LoadLocal { slot: 0 },
                Step::Binary(BinaryOp::Sub),
                Step::Return,
            ],
            1,
        );
        let func = lift(&b).expect("lifts");
        assert_eq!(func.block_count(), 1);
        let entry = func.entry();
        assert_eq!(
            ops(&func, entry),
            vec![Op::Const, Op::Const, Op::Add, Op::FrameLoad, Op::Sub]
        );
        let add = func.block(entry).insts[2].result.unwrap();
        let load = func.block(entry).insts[3].result.unwrap();
        assert_eq!(func.block(entry).insts[4].args, vec![add, load]);
        assert!(matches!(
            func.block(entry).term,
            Some(Term::Return(Some(_)))
        ));
    }

    #[test]
    fn lifts_a_ternary_branch() {
        // return f[0] ? 1 : 2;
        //  0 LoadLocal 0
        //  1 JumpIfFalse 4
        //  2 Push 1
        //  3 Jump 5
        //  4 Push 2
        //  5 Return
        let b = body(
            vec![
                Step::LoadLocal { slot: 0 },
                Step::JumpIfFalse(4),
                Step::Push(Value::Number(1.0)),
                Step::Jump(5),
                Step::Push(Value::Number(2.0)),
                Step::Return,
            ],
            1,
        );
        let func = lift(&b).expect("lifts");
        // Blocks: [0,2) branch, [2,4) then, [4,5) else, [5,6) join.
        assert_eq!(func.block_count(), 4);
        assert!(matches!(func.block(0).term, Some(Term::Branch { .. })));
        // The join block takes the two branch values as its parameter.
        assert_eq!(func.block(3).params.len(), 1);
        assert!(matches!(func.block(3).term, Some(Term::Return(Some(_)))));
        assert!(ops(&func, 2).contains(&Op::Const));
        assert!(ops(&func, 1).contains(&Op::Const));
    }

    #[test]
    fn lifts_a_keep_branch() {
        // return f[0] && 1;
        //  0 LoadLocal 0
        //  1 JumpIfFalseKeep 4
        //  2 Pop
        //  3 Push 1
        //  4 Return
        let b = body(
            vec![
                Step::LoadLocal { slot: 0 },
                Step::JumpIfFalseKeep(4),
                Step::Pop,
                Step::Push(Value::Number(1.0)),
                Step::Return,
            ],
            1,
        );
        let func = lift(&b).expect("lifts");
        // Blocks: [0,1) branch, [1,4) then, [4,5) join.
        assert_eq!(func.block_count(), 3);
        assert!(matches!(func.block(0).term, Some(Term::Branch { .. })));
        // Both edges carry the kept condition, so the join has one param.
        assert_eq!(func.block(2).params.len(), 1);
        assert!(matches!(func.block(2).term, Some(Term::Return(Some(_)))));
    }

    #[test]
    fn lifts_push_pop_dup_and_binary_imm() {
        // A dead push/pop pair and a dup-ed multiply, then `f[1] + 4`.
        let b = body(
            vec![
                Step::Push(Value::Number(7.0)),
                Step::Pop,
                Step::Push(Value::Number(3.0)),
                Step::Dup,
                Step::Binary(BinaryOp::Mul),
                Step::LoadLocal { slot: 1 },
                Step::BinaryImm {
                    op: BinaryOp::Add,
                    imm: 4.0,
                },
                Step::Return,
            ],
            2,
        );
        let func = lift(&b).expect("lifts");
        let entry = func.entry();
        assert_eq!(func.block(entry).insts[4].imm, Imm::Float(4.0));
    }

    #[test]
    fn a_template_substitution_is_net_neutral() {
        // `TemplateSub` pops the substitution and pushes its `ToString` fence's
        // result: net 0. Charging it −1 (as this model did) drifts the block
        // depth by one per substitution, so the first conditional after a
        // template underflows and the body is refused as malformed — which is
        // what kept the template fixture's 40-step body out of the tier.
        assert_eq!(stack_delta(&Step::TemplateSub).expect("modelled"), 0);
    }

    #[test]
    fn lifts_the_per_iteration_environment() {
        // `for (let x in obj) { ... }`: the first iteration's fresh bindings,
        // a later iteration's copies, a read and a write of the binding, the
        // block exit, and a `typeof`. Before these arms the whole body bailed,
        // which is what kept the corpus's largest fixture out of the tier.
        let b = body(
            vec![
                Step::EnterPerIteration {
                    names: vec![crux::JsString::from_utf8("x")],
                },
                Step::PerIteration {
                    names: vec![crux::JsString::from_utf8("x")],
                },
                Step::LoadPerIteration { depth: 0, index: 0 },
                Step::StorePerIteration { depth: 0, index: 0 },
                Step::LoadPerIteration { depth: 0, index: 0 },
                Step::TypeofTop,
                Step::LeaveBlock,
                Step::Return,
            ],
            1,
        );
        let func = lift(&b).expect("the per-iteration environment lifts");
        let entry = func.entry();
        let ops: Vec<Op> = func.block(entry).insts.iter().map(|i| i.op).collect();
        assert_eq!(
            ops,
            vec![
                Op::PerIterEnter,
                Op::PerIterNext,
                Op::PerIterLoad,
                Op::PerIterStore,
                Op::PerIterLoad,
                Op::TypeofTop,
                Op::LeaveBlock,
            ]
        );
        // The store consumes the read's value; `typeof` replaces the second
        // read's, so the body's operand stack ends balanced and the `return`
        // sees exactly one value.
        assert_eq!(func.block(entry).insts.last().map(|i| i.result), Some(None));
    }

    #[test]
    fn lifts_a_negated_comparison() {
        // `f[0] !== 0`: the base comparison plus a pure `Not`. The negated forms
        // have no IR op of their own, and this is what unblocked the 30-step
        // `is()` body every assert in the corpus calls.
        let b = body(
            vec![
                Step::LoadLocal { slot: 0 },
                Step::BinaryImm {
                    op: BinaryOp::StrictNotEqual,
                    imm: 0.0,
                },
                Step::Return,
            ],
            1,
        );
        let func = lift(&b).expect("a negated comparison lifts");
        let entry = func.entry();
        let insts = &func.block(entry).insts;
        assert!(insts.iter().any(|i| i.op == Op::StrictEq));
        assert!(insts.iter().any(|i| i.op == Op::Not));
        assert_eq!(insts.last().map(|i| i.ty), Some(Type::Bool));
    }

    #[test]
    fn lifts_a_template_literal() {
        // `$ {f[0]}x`: the head quasi, the substitution, its `ToString` fence,
        // then ONE fused join for the whole literal.
        let b = body(
            vec![
                Step::PushStr(crux::JsString::from_utf8("")),
                Step::LoadLocal { slot: 0 },
                Step::TemplateSub,
                Step::TemplateJoin {
                    quasis: vec![
                        crux::JsString::from_utf8(""),
                        crux::JsString::from_utf8("x"),
                    ]
                    .into_boxed_slice(),
                },
                Step::Return,
            ],
            1,
        );
        let func = lift(&b).expect("lifts");
        let entry = func.entry();
        assert_eq!(
            ops(&func, entry),
            vec![
                Op::StringPush,
                Op::FrameLoad,
                Op::StringSub,
                Op::StringTemplate
            ]
        );
        // The quasi payloads stay in the body: the join's step index rides
        // the imm.
        assert_eq!(func.block(entry).insts[0].imm, Imm::Int(0));
        assert_eq!(func.block(entry).insts[3].imm, Imm::Int(3));
        // The join takes the substitution values in source order.
        let value = func.block(entry).insts[2].result.unwrap();
        assert_eq!(func.block(entry).insts[3].args, vec![value]);
    }

    #[test]
    fn lifts_update_local() {
        // `f[0]++` (postfix) followed by a prefix `--f[0]`.
        let b = body(
            vec![
                Step::UpdateLocal {
                    slot: 0,
                    op: UpdateOp::Increment,
                    prefix: false,
                },
                Step::UpdateLocal {
                    slot: 0,
                    op: UpdateOp::Decrement,
                    prefix: true,
                },
                Step::Return,
            ],
            1,
        );
        let func = lift(&b).expect("lifts");
        let entry = func.entry();
        assert_eq!(
            ops(&func, entry),
            vec![
                Op::FrameLoad,
                Op::UpdateValue,
                Op::FrameStore,
                Op::FrameLoad,
                Op::UpdateValue,
                Op::FrameStore
            ]
        );
        // Both operators push their result, so the postfix read and the prefix
        // store each keep a live value.
        assert!(func.block(entry).insts[1].result.is_some());
        assert!(func.block(entry).insts[4].result.is_some());
    }

    #[test]
    fn lifts_the_discarded_loop_update() {
        // `for (let i = 0; ...; i++)`: the head's update is a value-discarding
        // read-update-store. It must lift to the same three ops as
        // `UpdateLocal` and push nothing — a lift that refuses it leaves every
        // `for` body on the per-step tier.
        let b = body(
            vec![
                Step::Push(Value::Number(0.0)),
                Step::Inc { slot: 0 },
                Step::Dec { slot: 0 },
                Step::Return,
            ],
            1,
        );
        let func = lift(&b).expect("lifts");
        let entry = func.entry();
        assert_eq!(
            ops(&func, entry),
            vec![
                Op::Const,
                Op::FrameLoad,
                Op::UpdateValue,
                Op::FrameStore,
                Op::FrameLoad,
                Op::UpdateValue,
                Op::FrameStore
            ]
        );
        // The stores are effect-only: neither update leaves a value behind.
        assert!(func.block(entry).insts[3].result.is_none());
        assert!(func.block(entry).insts[6].result.is_none());
    }

    #[test]
    fn refuses_update_context_slot() {
        let b = body(
            vec![
                Step::UpdateContextSlot {
                    depth: 0,
                    index: 1,
                    op: UpdateOp::Increment,
                    prefix: false,
                },
                Step::Return,
            ],
            1,
        );
        assert!(
            lift(&b).is_err(),
            "the captured-slot update stays on the per-step path"
        );
    }

    #[test]
    fn lifts_a_compound_computed_assign() {
        // `a[k] += v`: object, key, `Dup2`, `GetMemberComputedKeep`, value,
        // `AssignMemberComputed{AddAssign}`. The lift prepares the shared write
        // key once (`ElementKey`), reads through it (`ElementLoad`), applies the
        // compound binary op, and stores (`ElementStore`).
        let b = body(
            vec![
                Step::Push(Value::Number(0.0)),
                Step::Push(Value::Number(1.0)),
                Step::Dup2,
                Step::GetMemberComputedKeep,
                Step::Push(Value::Number(2.0)),
                Step::AssignMemberComputed {
                    op: AssignOp::AddAssign,
                },
                Step::Return,
            ],
            4,
        );
        let func = lift(&b).expect("a compound computed assign lifts");
        let all: Vec<Op> = (0..func.block_count() as u32)
            .flat_map(|k| ops(&func, k))
            .collect();
        assert!(all.contains(&Op::ElementKey), "prepared key: {all:?}");
        assert!(all.contains(&Op::ElementLoad), "read half: {all:?}");
        assert!(all.contains(&Op::Add), "compound binary op: {all:?}");
        assert!(all.contains(&Op::ElementStore), "write half: {all:?}");
    }

    #[test]
    fn lifts_a_computed_update() {
        // `a[i]++`: object, key, `Dup2`, `GetMemberComputedKeep`,
        // `UpdateMemberComputed`. The lift prepares the key once, reads through
        // it, guards the old value `Number` (else resume the interpreter at the
        // update step), and inlines `old ± 1` + the element store.
        let b = body(
            vec![
                Step::Push(Value::Number(0.0)),
                Step::Push(Value::Number(1.0)),
                Step::Dup2,
                Step::GetMemberComputedKeep,
                Step::UpdateMemberComputed {
                    op: UpdateOp::Increment,
                    prefix: false,
                },
                Step::Return,
            ],
            4,
        );
        let func = lift(&b).expect("a computed update lifts");
        let all: Vec<Op> = (0..func.block_count() as u32)
            .flat_map(|k| ops(&func, k))
            .collect();
        assert!(all.contains(&Op::ElementKey), "{all:?}");
        assert!(all.contains(&Op::ElementLoad), "{all:?}");
        assert!(all.contains(&Op::GuardType), "number guard: {all:?}");
        assert!(all.contains(&Op::Add), "increment: {all:?}");
        assert!(all.contains(&Op::ElementStore), "{all:?}");
    }

    #[test]
    fn names_the_hoist_guard_refusal() {
        // The LICM hoist guards are refused by design (an always-miss opt body
        // is a measured pessimization — `emit_fused_test`), so a body blocked
        // on one must report `Step("HoistGuard")` rather than falling into the
        // anonymous bucket the coverage probe cannot attribute.
        let member = Step::HoistMemberGuard {
            reads: Vec::new(),
            prim_slots: Vec::new(),
            numbers: false,
            int_slots: Vec::new(),
            target: 0,
        };
        let global = Step::HoistGlobalGuard {
            reads: Vec::new(),
            env: false,
            target: 0,
        };
        assert_eq!(step_name(&member), "HoistGuard");
        assert_eq!(step_name(&global), "HoistGuard");
        // The step-level refusals name their family too, so `opt bail` and the
        // precise `opt-blockers` list agree in kind.
        assert_eq!(step_name(&Step::SwitchDisc), "Switch");
        assert_eq!(step_name(&Step::LeaveBlock), "Try");
    }

    #[test]
    fn an_unlisted_step_names_its_own_variant() {
        // The fallback used to be the literal "step", which bucketed every
        // unlisted family together and made the `opt bail` census useless.
        assert_eq!(step_name(&Step::ArgsBase), "ArgsBase");
        assert_eq!(step_name(&Step::ArgsSpread), "ArgsSpread");
    }

    #[test]
    fn lifts_stores_and_unary() {
        // var x = f[0]; x = -x; return x;
        let b = body(
            vec![
                Step::LoadLocal { slot: 0 },
                Step::InitLocal { slot: 1 },
                Step::LoadLocal { slot: 1 },
                Step::Unary(UnaryOp::Minus),
                Step::StoreLocal { slot: 1 },
                Step::LoadLocal { slot: 1 },
                Step::Return,
            ],
            2,
        );
        let func = lift(&b).expect("lifts");
        let entry = func.entry();
        assert_eq!(
            ops(&func, entry),
            vec![
                Op::FrameLoad,
                Op::FrameStore,
                Op::FrameLoad,
                Op::Neg,
                Op::FrameStore,
                Op::FrameLoad,
            ]
        );
        assert_eq!(func.block(entry).insts[1].imm, Imm::Slot(1));
    }

    #[test]
    fn an_uncertified_body_is_unsupported() {
        let mut b = body(vec![Step::Push(Value::Number(1.0)), Step::Return], 0);
        b.scope = None;
        assert_eq!(lift(&b).unwrap_err(), Unsupported::Uncertified);
    }

    #[test]
    fn a_lexical_slot_gets_a_tdz_check() {
        // A `let` slot is TDZ-checked on load and store; `InitLocal`
        // (the initializing store) is not.
        let mut b = body(
            vec![
                Step::Push(Value::Number(1.0)),
                Step::InitLocal { slot: 0 },
                Step::LoadLocal { slot: 0 },
                Step::Return,
            ],
            1,
        );
        b.scope = Some(ScopeInfo {
            tdz_store: vec![true],
            ..scope(1)
        });
        let func = lift(&b).expect("lifts now");
        let insts = &func.block(func.entry()).insts;
        // Push, the InitLocal store (no check), then a TdzCheck before the load.
        assert_eq!(insts[0].op, Op::Const);
        assert_eq!(insts[1].op, Op::FrameStore);
        assert_eq!(insts[2].op, Op::TdzCheck);
        assert_eq!(insts[3].op, Op::FrameLoad);
    }

    #[test]
    fn lifts_a_loop() {
        // var s = 0; while (s < 3) { s = s + 1; } return s;
        //  0 Push 0        5 LoadLocal 1
        //  1 InitLocal 1   6 BinaryImm + 1
        //  2 LoadLocal 1   7 StoreLocal 1
        //  3 BinaryImm < 3 8 Jump 2      (back edge)
        //  4 JumpIfFalse 9 9 LoadLocal 1
        //                 10 Return
        let b = body(
            vec![
                Step::Push(Value::Number(0.0)),
                Step::InitLocal { slot: 1 },
                Step::LoadLocal { slot: 1 },
                Step::BinaryImm {
                    op: BinaryOp::LessThan,
                    imm: 3.0,
                },
                Step::JumpIfFalse(9),
                Step::LoadLocal { slot: 1 },
                Step::BinaryImm {
                    op: BinaryOp::Add,
                    imm: 1.0,
                },
                Step::StoreLocal { slot: 1 },
                Step::Jump(2),
                Step::LoadLocal { slot: 1 },
                Step::Return,
            ],
            2,
        );
        let func = lift(&b).expect("lifts");
        // Blocks: [0,2) entry, [2,5) header, [5,9) body, [9,11) exit.
        assert_eq!(func.block_count(), 4);
        // The loop body (block 2) jumps back to the header (block 1).
        assert!(matches!(
            func.block(2).term,
            Some(Term::Jump { target: 1, .. })
        ));
    }

    #[test]
    fn lifts_a_fused_relational_test() {
        // var i = 0; var s = 0; while (i < 10) { s = s + i; i = i + 1; } return s;
        // The loop test is the fused `JumpIfLtImm` step.
        let b = body(
            vec![
                Step::Push(Value::Number(0.0)),
                Step::InitLocal { slot: 0 },
                Step::Push(Value::Number(0.0)),
                Step::InitLocal { slot: 1 },
                Step::JumpIfLtImm {
                    slot: 0,
                    imm: 10.0,
                    target: 13,
                },
                Step::LoadLocal { slot: 1 },
                Step::LoadLocal { slot: 0 },
                Step::Binary(BinaryOp::Add),
                Step::StoreLocal { slot: 1 },
                Step::LoadLocal { slot: 0 },
                Step::BinaryImm {
                    op: BinaryOp::Add,
                    imm: 1.0,
                },
                Step::StoreLocal { slot: 0 },
                Step::Jump(4),
                Step::LoadLocal { slot: 1 },
                Step::Return,
            ],
            2,
        );
        let func = lift(&b).expect("lifts");
        // Some block ends in a `Branch` whose condition is the `i < 10` compare.
        let has_test = (0..func.block_count() as u32).any(|bi| {
            let block = func.block(bi);
            matches!(block.term, Some(Term::Branch { .. }))
                && block.insts.iter().any(|i| i.op == Op::Lt)
        });
        assert!(has_test, "the fused test lifted to a comparison + branch");
    }

    #[test]
    fn lifts_member_and_global_reads() {
        let member = crux::intern(&[u16::from(b'x')]);
        let global = crux::intern(&[u16::from(b'g')]);
        // LoadLocal 0; GetMemberName {x}; LoadGlobal {g}; Return
        let b = body(
            vec![
                Step::LoadLocal { slot: 0 },
                Step::GetMemberName { name: member },
                Step::LoadGlobal { name: global },
                Step::Return,
            ],
            1,
        );
        let func = lift_impl(&b, false).expect("lifts");
        let insts = &func.block(func.entry()).insts;
        // A member read is a speculative cell load plus its validity guard.
        assert_eq!(insts[1].op, Op::MemberCellLoad);
        assert_eq!(insts[1].imm, Imm::Atom(member));
        assert_eq!(insts[2].op, Op::MemberGuard);
        assert_eq!(insts[2].imm, Imm::Atom(member));
        assert_eq!(insts[3].op, Op::GlobalLoad);
        assert_eq!(insts[3].imm, Imm::Atom(global));
    }

    #[test]
    fn the_typer_guards_a_member_read_when_enabled() {
        let member = crux::intern(&[u16::from(b'x')]);
        // LoadLocal 0; GetMemberName {x}; Return
        let b = body(
            vec![
                Step::LoadLocal { slot: 0 },
                Step::GetMemberName { name: member },
                Step::Return,
            ],
            1,
        );
        // Off (and for a leaf body, whose lane cannot resume a deopt): the read
        // is the cell load + its validity guard, untyped.
        let off = lift_impl(&b, false).expect("lifts");
        let off_insts = &off.block(off.entry()).insts;
        assert_eq!(off_insts[1].op, Op::MemberCellLoad);
        assert_eq!(off_insts[2].op, Op::MemberGuard);
        assert!(!off_insts.iter().any(|i| i.op == Op::GuardType));

        // On: a `GuardType` types the read result `Number` so the arithmetic
        // that consumes it lowers tag-free, resuming at the step AFTER the read
        // (the read has already run once, so the interpreter must not re-run it).
        let on = lift_impl(&b, true).expect("lifts");
        let on_insts = &on.block(on.entry()).insts;
        let guard = on_insts
            .iter()
            .find(|i| i.op == Op::GuardType)
            .expect("the typer guards the read");
        assert_eq!(guard.ty, Type::Number);
        assert_eq!(guard.imm, Imm::Int(2));
    }

    #[test]
    fn lifts_a_computed_read() {
        // LoadLocal 0; Push 1; GetMemberComputed; Return
        let b = body(
            vec![
                Step::LoadLocal { slot: 0 },
                Step::Push(crux::Value::Number(1.0)),
                Step::GetMemberComputed,
                Step::Return,
            ],
            1,
        );
        let func = lift_impl(&b, false).expect("lifts");
        let insts = &func.block(func.entry()).insts;
        assert_eq!(insts[0].op, Op::FrameLoad);
        assert_eq!(insts[1].op, Op::Const);
        assert_eq!(insts[2].op, Op::ElementLoad);
        assert_eq!(insts[2].args.len(), 2);
    }

    #[test]
    fn a_throw_lifts_to_an_uncaught_throw_terminator() {
        // A body with a try/finally is refused via `EnterTry`, so a throw it sees
        // has no in-body handler: it lowers to `Term::Throw`, carrying the step
        // after the throw as the ip the escaping machinery uses to close any
        // open for-of loop.
        let b = body(
            vec![
                Step::Push(Value::Number(1.0)),
                Step::Throw {
                    span: crux::Span::empty(0),
                },
            ],
            0,
        );
        let func = lift(&b).expect("a throw lifts");
        match &func.block(func.entry()).term {
            Some(crate::opt::ir::Term::Throw { ip, .. }) => assert_eq!(*ip, 2),
            other => panic!("expected a Throw terminator, got {other:?}"),
        }
    }

    #[test]
    fn undefined_null_and_string_constants_lift_but_an_object_does_not() {
        // The F10 widening: `undefined`/`null` are constant-folded (a call's
        // `this` is `Push(undefined)`), so a call body can enter the tier, and a
        // string literal embeds its (non-moving, body-held) box bits.
        let b = body(vec![Step::Push(Value::Undefined), Step::Return], 0);
        let func = lift(&b).expect("undefined lifts");
        assert_eq!(func.block(func.entry()).insts[0].ty, Type::Undefined);
        let b = body(vec![Step::Push(Value::Null), Step::Return], 0);
        let func = lift(&b).expect("null lifts");
        assert_eq!(func.block(func.entry()).insts[0].ty, Type::Null);
        let b = body(
            vec![
                Step::Push(Value::String(crux::Handle::new(crux::JsString::from_utf8(
                    "x",
                )))),
                Step::Return,
            ],
            0,
        );
        let func = lift(&b).expect("a string lifts");
        assert_eq!(func.block(func.entry()).insts[0].ty, Type::String);
        // An object constant still refuses (a `Push` should never carry one).
        let b = body(
            vec![
                Step::Push(Value::Object(crux::JsObject::ordinary_object_create(None))),
                Step::Return,
            ],
            0,
        );
        assert_eq!(lift(&b).unwrap_err(), Unsupported::step("Push"));
    }

    #[test]
    fn a_body_without_a_return_falls_off_the_end_as_undefined() {
        // Constructors, functions with no explicit return, and scripts end
        // without a `Step::Return`; the entry answers `undefined`, exactly the
        // interpreter's fall-off completion.
        let b = body(vec![Step::Push(Value::Number(1.0)), Step::Pop], 0);
        let func = lift(&b).expect("a fall-off-end body lifts");
        let block = func.block(0);
        let Some(Term::Return(Some(v))) = &block.term else {
            panic!("the entry returns: {:?}", block.term);
        };
        let inst = block
            .insts
            .iter()
            .find(|inst| inst.result == Some(*v))
            .expect("the returned value is defined");
        assert!(matches!(inst.op, Op::Const));
        assert!(matches!(
            inst.imm,
            Imm::U64(bits) if bits == crux::Value::Undefined.bits()
        ));
    }

    #[test]
    fn constant_folds_nothing_but_types_the_result() {
        let b = body(
            vec![
                Step::Push(Value::Number(1.0)),
                Step::Push(Value::Number(2.0)),
                Step::Binary(BinaryOp::StrictEqual),
                Step::Push(Value::Number(3.0)),
                Step::Binary(BinaryOp::BitOr),
                Step::Return,
            ],
            0,
        );
        let func = lift(&b).expect("lifts");
        let entry = func.entry();
        assert_eq!(func.block(entry).insts[2].ty, Type::Bool);
        assert_eq!(func.block(entry).insts[4].ty, Type::Int);
    }

    #[test]
    fn the_typer_guards_a_context_slot_read_when_enabled() {
        // Push 7; LoadContextSlot 0; Return — the read is at index 1, so the
        // guard resumes at index 2 with the post-read stack [7, value].
        let b = body(
            vec![
                Step::Push(Value::Number(7.0)),
                Step::LoadContextSlot { depth: 0, index: 0 },
                Step::Return,
            ],
            0,
        );
        let off = lift_impl(&b, false).expect("lifts");
        let off_insts = &off.block(off.entry()).insts;
        assert!(off_insts.iter().any(|i| i.op == Op::ContextLoad));
        assert!(!off_insts.iter().any(|i| i.op == Op::GuardType));

        let on = lift_impl(&b, true).expect("lifts");
        let on_insts = &on.block(on.entry()).insts;
        let context = on_insts
            .iter()
            .find(|i| i.op == Op::ContextLoad)
            .expect("the context load");
        let guard = on_insts
            .iter()
            .find(|i| i.op == Op::GuardType)
            .expect("the typer guards the context read");
        assert_eq!(guard.ty, Type::Number);
        assert_eq!(guard.imm, Imm::Int(2), "resume at the step AFTER the read");
        let value = context.result.expect("the context load's result");
        let pushed = on_insts
            .iter()
            .find(|i| i.op == Op::Const)
            .and_then(|i| i.result)
            .expect("the pushed constant");
        assert_eq!(guard.args[0], value);
        assert_eq!(guard.args.len(), 3);
        assert_eq!(
            guard.args[1..],
            [pushed, value],
            "mirrors the post-read operand stack"
        );
        match &on.block(on.entry()).term {
            Some(Term::Return(Some(v))) => assert_eq!(*v, guard.result.expect("guard result")),
            other => panic!("unexpected terminator {other:?}"),
        }
    }

    #[test]
    fn a_guarded_context_read_feeds_narrowed_arithmetic() {
        // LoadContextSlot 0; Push 1; Binary(Add); Return.
        let b = body(
            vec![
                Step::LoadContextSlot { depth: 0, index: 0 },
                Step::Push(Value::Number(1.0)),
                Step::Binary(BinaryOp::Add),
                Step::Return,
            ],
            0,
        );
        let mut unguarded = lift_impl(&b, false).expect("lifts");
        crate::opt::pass::narrow::run(&mut unguarded);
        let add = unguarded
            .block(unguarded.entry())
            .insts
            .iter()
            .find(|i| i.op == Op::Add)
            .expect("the add");
        assert_ne!(
            add.ty,
            Type::Number,
            "an unguarded context read leaves the arithmetic unproven"
        );

        let mut guarded = lift_impl(&b, true).expect("lifts");
        assert!(
            guarded
                .block(guarded.entry())
                .insts
                .iter()
                .any(|i| i.op == Op::GuardType),
            "the read is guarded"
        );
        crate::opt::pass::narrow::run(&mut guarded);
        let add = guarded
            .block(guarded.entry())
            .insts
            .iter()
            .find(|i| i.op == Op::Add)
            .expect("the add");
        assert_eq!(
            add.ty,
            Type::Number,
            "the guarded read proves the arithmetic numeric"
        );
        assert!(
            add.effects.is_pure(),
            "the proven arithmetic widens to pure"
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
            intrinsic_bits: std::ptr::null(),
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
    fn a_guarded_context_read_lowers_to_dispatch_deopt_on_a_boolean() {
        extern "C" fn number_context(_vm: *mut std::ffi::c_void, _depth: u64, _index: u64) -> u64 {
            Value::Number(41.0).bits()
        }
        extern "C" fn bool_context(_vm: *mut std::ffi::c_void, _depth: u64, _index: u64) -> u64 {
            Value::Boolean(true).bits()
        }

        // Depth 1 (a context-chain walk) compiles to the `load_context` helper,
        // so the test can feed the guarded read a Number or a Boolean.
        let b = body(
            vec![
                Step::LoadContextSlot { depth: 1, index: 0 },
                Step::Push(Value::Number(1.0)),
                Step::Binary(BinaryOp::Add),
                Step::Return,
            ],
            0,
        );
        let mut ir = lift_impl(&b, true).expect("lifts");
        crate::opt::pass::narrow::run(&mut ir);
        assert_eq!(crate::opt::verify::verify(&ir), Ok(()));
        let engine = crate::JitEngine::with_opt(true).expect("native isa");
        let mut helpers = crate::JitHelpers::none();
        helpers.load_context = Some(number_context);
        let compiled = engine
            .compile_ir(&ir, &helpers, 4)
            .expect("the guarded arithmetic lowers");
        let mut frame = vec![0u64; 1];
        let mut stack = vec![0u64; 65];
        let mut ctx = bare_ctx();
        let result = unsafe {
            compiled.call(
                frame.as_mut_ptr(),
                stack.as_mut_ptr(),
                (&mut ctx as *mut runtime::jit::JitCallContext) as *mut std::ffi::c_void,
            )
        };
        assert_eq!(result, Value::Number(42.0).bits());
        assert!(!ctx.pending);

        helpers.load_context = Some(bool_context);
        let compiled = engine
            .compile_ir(&ir, &helpers, 4)
            .expect("the guarded arithmetic still lowers");
        let mut frame = vec![0u64; 1];
        let mut stack = vec![0u64; 65];
        let mut ctx = bare_ctx();
        let result = unsafe {
            compiled.call(
                frame.as_mut_ptr(),
                stack.as_mut_ptr(),
                (&mut ctx as *mut runtime::jit::JitCallContext) as *mut std::ffi::c_void,
            )
        };
        assert_eq!(result, runtime::jit::DISPATCH_DEOPT);
        assert_eq!(
            stack[0],
            Value::Boolean(true).bits(),
            "the cold deopt branch mirrors the post-read stack"
        );
        assert_eq!(
            ctx.suspend_sp,
            stack.as_ptr() as u64 + 8,
            "the resume stack has the single post-read value"
        );
    }

    #[test]
    fn a_guarded_context_read_deopt_matches_the_interpreter() {
        extern "C" fn noop_drop(_cache: *mut std::ffi::c_void) {}
        // `make(true)` returns a closure whose captured read is guarded; the
        // call makes the body non-leaf (so the typer guards it), and the
        // Boolean captured value makes the guard fail. The deopt resumes the
        // interpreter at the step after the read with the mirrored stack.
        let source = "function make(x) { \
                        return function (y) { return x + y(); }; \
                      } \
                      function one() { return 1; } \
                      var f = make(true); \
                      var t = 0; \
                      for (var i = 0; i < 1000; i++) { t += f(one); } \
                      t;";
        let interp = {
            let mut agent = runtime::Agent::new();
            agent.initialize_host_defined_realm().expect("realm");
            agent.run_script(source).expect("interp runs")
        };
        let mut agent = runtime::Agent::new();
        agent.initialize_host_defined_realm().expect("realm");
        let mut cache = crate::JitCache::new_with_opt(crate::runtime_helpers()).expect("isa");
        agent.jit_hook = Some(runtime::jit::JitHook {
            cache: (&mut cache as *mut crate::JitCache) as *mut std::ffi::c_void,
            lookup: crate::jit_cache_lookup,
            drop_cache: noop_drop,
            helpers: &runtime::jit::JIT_SLOW_PATHS,
        });
        let value = agent.run_script(source).expect("jit runs");
        let compiled = cache.compiled_count();
        let opt = cache.opt_compiled_count();
        let deopts = agent.jit_deopts();
        agent.jit_hook = None;
        assert_eq!(
            value, interp,
            "the guarded context read must match the interpreter"
        );
        assert_eq!(value.as_number(), Some(2000.0));
        assert!(compiled >= 1, "{compiled} bodies compiled");
        assert!(opt >= 1, "{opt} bodies lowered through the opt tier");
        assert!(deopts >= 1, "the context-read guard must fire ({deopts})");
    }
}
