//! Loop unrolling for the "self-loop" shape.
//!
//! The optimizing tier emits its GC/termination probe at every loop header
//! (`opt_lower::emit_gc_probe`), so a loop whose header is its own latch — the
//! shape the lift and `loop_counter` produce for a `for`/`while` with the test
//! at the bottom — runs that probe on every iteration. On a pure loop the probe
//! is comparable in size to the body, so the loop runs at roughly twice the
//! instruction count it needs.
//!
//! Duplicating the body halves the probe's frequency without changing
//! semantics: both copies hold the same instructions and the same exit test, so
//! the two copies merely interleave two iterations. The duplicate is appended
//! after the original, which means its own back edge (to the original) is the
//! only back edge left — the duplicate is not a header, so it carries no probe.

use std::collections::{HashMap, HashSet};

use crate::opt::ir::{BlockId, Function, Term, ValueId};

/// The largest block that may be duplicated. A bigger body makes the probe a
/// small fraction of the loop, so the copy would buy little and cost code size.
const MAX_BODY_INSTS: usize = 32;

/// The largest unroll factor. The probe is amortized once per iteration, so the
/// gain per extra copy shrinks while the body's code size grows linearly.
const MAX_FACTOR: usize = 4;

/// Whether the pass runs (`SLAG_UNROLL=1` disables it — the same-binary seam for
/// measuring its marginal effect).
fn enabled() -> bool {
    std::env::var("SLAG_UNROLL")
        .map(|value| value != "1")
        .unwrap_or(true)
}

/// Duplicate every unrollable self-loop body once. Returns whether the IR
/// changed.
pub fn run(func: &mut Function) -> bool {
    if !enabled() {
        return false;
    }
    let factor = unroll_factor();
    if factor < 2 {
        return false;
    }
    let blocks = func.block_count() as BlockId;
    let mut targets = Vec::new();
    for b in 0..blocks {
        if b != func.entry()
            && is_self_loop(func, b)
            && func.block(b).insts.len() <= MAX_BODY_INSTS
            && exit_is_self_contained(func, b)
        {
            targets.push(b);
        }
    }
    for b in &targets {
        duplicate(func, *b, factor);
    }
    !targets.is_empty()
}

/// How many interleaved copies of a loop body to emit (the loop runs the body
/// `factor` times per safepoint). `SLAG_UNROLL_N` overrides it, clamped to
/// `1..=MAX_FACTOR`; a factor of 1 disables the pass.
fn unroll_factor() -> usize {
    static FACTOR: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *FACTOR.get_or_init(|| {
        std::env::var("SLAG_UNROLL_N")
            .ok()
            .and_then(|v| v.trim().parse::<usize>().ok())
            .unwrap_or(2)
            .clamp(1, MAX_FACTOR)
    })
}

/// Whether the loop block's *exit* subgraph only reads values through its own
/// block parameters.
///
/// The lift often lets the exit block read a value from the header by
/// dominance instead of threading it through an edge argument (`b2(): return v8`
/// where `v8` is defined in `b1`). That is sound only while `b` is the exit's
/// sole reaching definition; after the body is duplicated, the copy reaches the
/// same exit with its own values while the exit still names the original's — a
/// silently stale read (`verify` accepts it, because the original still
/// dominates). So a block whose exit subgraph names any of its values is not
/// unrolled; threading those values through the exit edge as parameters is the
/// general fix, and it is not needed by the loops this pass targets.
fn exit_is_self_contained(func: &Function, b: BlockId) -> bool {
    let mut defined: HashSet<ValueId> = func.block(b).params.iter().copied().collect();
    for inst in &func.block(b).insts {
        if let Some(r) = inst.result {
            defined.insert(r);
        }
    }
    let Some(Term::Branch { else_block, .. }) = &func.block(b).term else {
        return false;
    };
    let mut seen = HashSet::new();
    let mut work = vec![*else_block];
    while let Some(x) = work.pop() {
        if x == b || !seen.insert(x) {
            continue;
        }
        let block = func.block(x);
        if block
            .insts
            .iter()
            .any(|inst| inst.args.iter().any(|a| defined.contains(a)))
        {
            return false;
        }
        match &block.term {
            Some(Term::Branch {
                cond,
                then_block,
                then_args,
                else_block,
                else_args,
            }) => {
                if defined.contains(cond)
                    || then_args
                        .iter()
                        .chain(else_args)
                        .any(|a| defined.contains(a))
                {
                    return false;
                }
                work.push(*then_block);
                work.push(*else_block);
            }
            Some(Term::Jump { target, args }) => {
                if args.iter().any(|a| defined.contains(a)) {
                    return false;
                }
                work.push(*target);
            }
            Some(Term::Return(v)) => {
                if v.is_some_and(|v| defined.contains(&v)) {
                    return false;
                }
            }
            Some(Term::Throw { value, .. }) if defined.contains(value) => return false,
            _ => {}
        }
    }
    true
}

/// A block whose continue edge is itself and whose exit edge is elsewhere.
fn is_self_loop(func: &Function, b: BlockId) -> bool {
    match &func.block(b).term {
        Some(Term::Branch {
            then_block,
            else_block,
            ..
        }) => *then_block == b && *else_block != b,
        _ => false,
    }
}

/// Append `factor - 1` copies of `b`'s body and interleave them along the back
/// edge, so the loop runs `factor` bodies per safepoint at the header.
fn duplicate(func: &mut Function, b: BlockId, factor: usize) {
    let mut previous = b;
    for _ in 1..factor {
        let copy = clone_body(func, b);
        // The previous element's continue edge enters the new copy; the copy's
        // own continue edge already re-enters `b`, which closes the cycle.
        redirect_continue(func, previous, copy);
        previous = copy;
    }
}

/// Append a copy of `b`'s body whose continue edge already targets `b`.
fn clone_body(func: &mut Function, b: BlockId) -> BlockId {
    let copy = func.push_block();
    let params = func.block(b).params.clone();
    let mut rename: HashMap<ValueId, ValueId> = HashMap::new();
    for p in &params {
        let ty = func.value_type(*p);
        let fresh = func.push_value(ty);
        rename.insert(*p, fresh);
        func.block_mut(copy).params.push(fresh);
    }
    let insts = func.block(b).insts.clone();
    for mut inst in insts {
        for arg in &mut inst.args {
            if let Some(&fresh) = rename.get(arg) {
                *arg = fresh;
            }
        }
        if let Some(r) = inst.result {
            let fresh = func.push_value(inst.ty);
            rename.insert(r, fresh);
            inst.result = Some(fresh);
        }
        func.block_mut(copy).insts.push(inst);
    }
    let Some(Term::Branch {
        cond,
        then_args,
        else_block,
        else_args,
        ..
    }) = func.block(b).term.clone()
    else {
        unreachable!("`is_self_loop` accepted a block without a branch");
    };
    // The copy's continue edge re-enters the original, with its own values, so
    // the original stays the loop header (and the only block carrying a probe).
    // Where the original's continue edge points is the caller's business: it
    // targets the first copy, and each copy targets the next.
    let remap = |v: ValueId| rename.get(&v).copied().unwrap_or(v);
    let then_args = then_args.iter().map(|v| remap(*v)).collect();
    let else_args = else_args.iter().map(|v| remap(*v)).collect();
    func.block_mut(copy).term = Some(Term::Branch {
        cond: remap(cond),
        then_block: b,
        then_args,
        else_block,
        else_args,
    });
    copy
}

/// Point `block`'s continue edge at `target` instead of wherever it went.
fn redirect_continue(func: &mut Function, block: BlockId, target: BlockId) {
    let Some(Term::Branch {
        cond,
        then_args,
        else_block,
        else_args,
        ..
    }) = func.block(block).term.clone()
    else {
        unreachable!("an unrolled body ends in a branch");
    };
    func.block_mut(block).term = Some(Term::Branch {
        cond,
        then_block: target,
        then_args,
        else_block,
        else_args,
    });
}
