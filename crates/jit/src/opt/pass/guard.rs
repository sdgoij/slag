//! Prune the typer's read guards that pay nothing.
//!
//! The lift emits `Op::GuardType` on a member/element read's result for every
//! read (`.notes/archive/perf/tier-typer.md` T2). A guard only pays where a *type-sensitive*
//! op consumes the value — the ops whose lowering reads the operand type to pick
//! the cheaper path (`emit_bare_numeric`, or the known-operand tag-check skip).
//! Everywhere else (the read flows to a call argument, a `return`, a member
//! store) the guard is a check with no payoff, and a wrong-type read deopts for
//! nothing — measured as a ~1% corpus-wide cost that offsets the read-loop win.
//!
//! A `FrameStore` keeps its guard: `narrow` reads the *stored value's* type to
//! decide a slot is numeric, so a guarded store is what makes a later arithmetic
//! read of that slot tag-free. An edge argument keeps it too — the value may
//! cross a block boundary and be consumed type-sensitively there.
//!
//! Dropping a guard is pure type erasure: the guard's result *is* its operand's
//! runtime value, so every use forwards to `args[0]`. Sound because the guard
//! only removes a type annotation, and a pruned guard is one no type-sensitive
//! op reads that annotation from.

use crate::opt::ir::{BlockId, Function, Inst, Op, Term, Type, ValueId};

/// Whether an op reads its operand's *type* to choose a cheaper lowering.
///
/// The bitwise/shift ops do not (their lowering is type-blind), nor `Eq`/`!`
/// (which take the slow helper regardless), nor the coercing unaries.
fn type_sensitive(op: Op) -> bool {
    matches!(
        op,
        Op::Add | Op::Sub | Op::Mul | Op::Div | Op::Mod | Op::Lt | Op::Le | Op::Gt | Op::Ge
    )
}

/// Whether `inst` is an `Add` that is certainly a string concatenation because
/// one operand is a value known to be a string.
///
/// Such an `Add` lowers to a concatenation whatever the other operand's type,
/// so a guard on that operand is never read. Keeping one is not free: a member
/// field that is a number on some objects and a string on others (ordinary
/// application data) makes the numeric speculation fail on every string-valued
/// read, and a deopt in a nested body resumes interpreted for the rest of the
/// call with no way to rebuild (see `JitCache::lookup`'s in-flight rule).
fn is_certain_concat(inst: &Inst, is_string: &[bool]) -> bool {
    inst.op == Op::Add
        && inst
            .args
            .iter()
            .any(|&a| is_string.get(a as usize) == Some(&true))
}

/// Drop every read guard no type-sensitive op consumes. Returns whether the IR
/// changed.
pub fn run(func: &mut Function) -> bool {
    let n = func.value_count() as usize;
    // Which values are certainly strings at runtime: a `String`-typed value, or
    // the result of an `Add` that is itself a concatenation. Propagated to a
    // fixed point because a concatenation chains — `a + ":" + b`'s second
    // `Add` consumes the first `Add`'s result, which is a string without being
    // `Type::String` in the IR (an `Add`'s result is typed `Unknown`).
    let mut is_string = vec![false; n];
    for b in 0..func.block_count() as u32 {
        for inst in &func.block(b).insts {
            if let (Some(r), Type::String) = (inst.result, inst.ty) {
                is_string[r as usize] = true;
            }
        }
    }
    loop {
        let mut changed = false;
        for b in 0..func.block_count() as u32 {
            for inst in &func.block(b).insts {
                let Some(r) = inst.result else { continue };
                if is_string[r as usize] || !is_certain_concat(inst, &is_string) {
                    continue;
                }
                is_string[r as usize] = true;
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }
    let mut needed = vec![false; n];
    // A value is needed when some use reads its type: a type-sensitive op or a
    // slot store (narrow's numeric-slot proof feeds on it).
    for b in 0..func.block_count() as u32 {
        let block = func.block(b);
        for inst in &block.insts {
            if (type_sensitive(inst.op) && !is_certain_concat(inst, &is_string))
                || inst.op == Op::FrameStore
            {
                for &a in &inst.args {
                    needed[a as usize] = true;
                }
            }
        }
    }
    // Flow "needed" backwards through block parameters: a value passed as an
    // edge argument is needed only when the parameter it binds is needed. A
    // parameter that only feeds a call or a return does not read the guard's
    // type annotation, so the guard feeding it can be dropped too (keeping
    // every edge argument was why a cold-path guard behind a branch-and-join
    // kept a deopt site alive for the whole body).
    let mut changed = true;
    while changed {
        changed = false;
        for b in 0..func.block_count() as u32 {
            let block = func.block(b);
            let Some(term) = block.term.as_ref() else {
                continue;
            };
            let mut propagate = |target: BlockId, args: &[ValueId]| {
                let params = &func.block(target).params;
                for (i, &arg) in args.iter().enumerate() {
                    if let Some(&param) = params.get(i)
                        && needed[param as usize]
                        && !needed[arg as usize]
                    {
                        needed[arg as usize] = true;
                        changed = true;
                    }
                }
            };
            match term {
                Term::Jump { target, args } => propagate(*target, args),
                Term::Branch {
                    then_block,
                    then_args,
                    else_block,
                    else_args,
                    ..
                } => {
                    propagate(*then_block, then_args);
                    propagate(*else_block, else_args);
                }
                _ => {}
            }
        }
    }

    let mut subst: Vec<Option<ValueId>> = vec![None; n];
    let mut changed = false;
    for b in 0..func.block_count() as u32 {
        let insts = func.block(b).insts.clone();
        let mut drop = vec![false; insts.len()];
        let mut block_changed = false;
        for (i, inst) in insts.iter().enumerate() {
            if inst.op != Op::GuardType {
                continue;
            }
            let Some(r) = inst.result else { continue };
            if needed[r as usize] {
                continue;
            }
            let Some(&operand) = inst.args.first() else {
                continue;
            };
            subst[r as usize] = Some(operand);
            changed = true;
            block_changed = true;
            drop[i] = true;
            // A `DeoptStore` immediately before the guard exists only to
            // serve that guard's deopt branch; drop it with the guard.
            let mut j = i;
            while j > 0 && insts[j - 1].op == Op::DeoptStore {
                j -= 1;
                drop[j] = true;
            }
        }
        if block_changed {
            let mut index = 0;
            func.block_mut(b).insts.retain(|_| {
                let keep_it = !drop[index];
                index += 1;
                keep_it
            });
        }
    }
    if !changed {
        return false;
    }

    let resolve = |subst: &[Option<ValueId>], mut v: ValueId| {
        while let Some(next) = subst[v as usize] {
            v = next;
        }
        v
    };
    for b in 0..func.block_count() as u32 {
        let block = func.block_mut(b);
        for inst in &mut block.insts {
            for a in &mut inst.args {
                *a = resolve(&subst, *a);
            }
        }
        if let Some(term) = &mut block.term {
            match term {
                Term::Jump { args, .. } => {
                    for a in args {
                        *a = resolve(&subst, *a);
                    }
                }
                Term::Branch {
                    cond,
                    then_args,
                    else_args,
                    ..
                } => {
                    *cond = resolve(&subst, *cond);
                    for a in then_args.iter_mut().chain(else_args) {
                        *a = resolve(&subst, *a);
                    }
                }
                Term::Return(Some(v)) | Term::Throw { value: v, .. } => *v = resolve(&subst, *v),
                _ => {}
            }
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::opt::builder::Builder;
    use crate::opt::ir::{Effects, Imm, Type};

    /// `guard = GuardType(read); consumer(guard)` with a chosen consumer.
    fn body(consumer: Op, consumer_ty: Type) -> Function {
        let mut func = Function::new();
        let entry = func.entry();
        {
            let mut b = Builder::new(&mut func);
            let obj = b.emit(
                entry,
                Op::FrameLoad,
                &[],
                Type::Object,
                Effects::read(crate::opt::ir::Heap::Slots),
                Imm::Slot(0),
            );
            let read = b.emit(
                entry,
                Op::MemberGuard,
                &[obj, obj],
                Type::Unknown,
                Effects::call(),
                Imm::None,
            );
            let guarded = b.emit(
                entry,
                Op::GuardType,
                &[read, read],
                Type::Number,
                Effects::pure(),
                Imm::Int(1),
            );
            let out = b.emit(
                entry,
                consumer,
                &[guarded],
                consumer_ty,
                Effects::call(),
                Imm::None,
            );
            b.term(entry, Term::Return(Some(out)));
        }
        func
    }

    fn guards(func: &Function) -> usize {
        func.block(func.entry())
            .insts
            .iter()
            .filter(|i| i.op == Op::GuardType)
            .count()
    }

    #[test]
    fn keeps_a_guard_an_arithmetic_op_consumes() {
        let mut func = body(Op::Add, Type::Number);
        assert!(!run(&mut func), "an Add consumes the guard's type");
        assert_eq!(guards(&func), 1);
    }

    #[test]
    fn drops_a_pruned_guards_deopt_stores_and_keeps_a_remaining_guards() {
        let mut func = Function::new();
        let entry = func.entry();
        {
            let mut b = Builder::new(&mut func);
            let a = b.emit(
                entry,
                Op::Const,
                &[],
                Type::Number,
                Effects::pure(),
                Imm::Float(1.0),
            );
            b.emit_void(
                entry,
                Op::DeoptStore,
                &[a],
                Effects::write(crate::opt::ir::Heap::Slots),
                Imm::Slot(2),
            );
            let _dropped = b.emit(
                entry,
                Op::GuardType,
                &[a, a],
                Type::Number,
                Effects::pure(),
                Imm::Int(0),
            );
            let c = b.emit(
                entry,
                Op::Const,
                &[],
                Type::Number,
                Effects::pure(),
                Imm::Float(2.0),
            );
            b.emit_void(
                entry,
                Op::DeoptStore,
                &[c],
                Effects::write(crate::opt::ir::Heap::Slots),
                Imm::Slot(3),
            );
            let kept = b.emit(
                entry,
                Op::GuardType,
                &[c, c],
                Type::Number,
                Effects::pure(),
                Imm::Int(1),
            );
            let sum = b.emit(
                entry,
                Op::Add,
                &[kept, kept],
                Type::Number,
                Effects::call(),
                Imm::None,
            );
            b.term(entry, Term::Return(Some(sum)));
        }
        assert!(run(&mut func));
        assert_eq!(crate::opt::verify::verify(&func), Ok(()));
        assert_eq!(guards(&func), 1, "only the consumed guard remains");
        let stores: Vec<_> = func
            .block(entry)
            .insts
            .iter()
            .filter(|i| i.op == Op::DeoptStore)
            .map(|i| i.imm.clone())
            .collect();
        assert_eq!(
            stores,
            vec![Imm::Slot(3)],
            "the pruned guard's flush is gone"
        );
    }

    #[test]
    fn drops_a_guard_a_call_consumes() {
        // A read passed as a call argument: the guard's type is never read, so
        // it is pure overhead (and would deopt for nothing on a wrong type).
        let mut func = body(Op::Call, Type::Number);
        assert!(run(&mut func));
        assert_eq!(guards(&func), 0);
        // The call now reads the read's value directly.
        let insts = &func.block(func.entry()).insts;
        let call = insts.iter().find(|i| i.op == Op::Call).expect("call");
        assert_eq!(call.args[0], insts[1].result.expect("read result"));
    }

    /// `read = MemberGuard(); guard = GuardType(read); out = Add(guard, rhs)`,
    /// where `rhs` is a string constant when `string_rhs`, else a second read.
    fn body_add(string_rhs: bool) -> Function {
        let mut func = Function::new();
        let entry = func.entry();
        {
            let mut b = Builder::new(&mut func);
            let obj = b.emit(
                entry,
                Op::FrameLoad,
                &[],
                Type::Object,
                Effects::read(crate::opt::ir::Heap::Slots),
                Imm::Slot(0),
            );
            let read = b.emit(
                entry,
                Op::MemberGuard,
                &[obj, obj],
                Type::Unknown,
                Effects::call(),
                Imm::None,
            );
            let guarded = b.emit(
                entry,
                Op::GuardType,
                &[read, read],
                Type::Number,
                Effects::pure(),
                Imm::Int(1),
            );
            let rhs = if string_rhs {
                b.emit(
                    entry,
                    Op::Const,
                    &[],
                    Type::String,
                    Effects::pure(),
                    Imm::None,
                )
            } else {
                b.emit(
                    entry,
                    Op::MemberGuard,
                    &[obj, obj],
                    Type::Unknown,
                    Effects::call(),
                    Imm::None,
                )
            };
            let out = b.emit(
                entry,
                Op::Add,
                &[guarded, rhs],
                Type::Unknown,
                Effects::call(),
                Imm::None,
            );
            b.term(entry, Term::Return(Some(out)));
        }
        func
    }

    #[test]
    fn drops_a_guard_a_string_concat_consumes() {
        // `field + "lit"` is a concatenation whatever the field's type, so the
        // numeric speculation is never read — and it fails on every string
        // value, which is the ordinary heterogeneous-field shape.
        let mut func = body_add(true);
        assert!(run(&mut func));
        assert_eq!(guards(&func), 0);
    }

    #[test]
    fn drops_a_guard_behind_a_concatenation_chain() {
        // `a + ":" + b`: the guard on `b` consumes the first `Add`'s result,
        // which is a string even though the IR types every `Add` `Unknown`.
        let mut func = Function::new();
        let entry = func.entry();
        {
            let mut b = Builder::new(&mut func);
            let obj = b.emit(
                entry,
                Op::FrameLoad,
                &[],
                Type::Object,
                Effects::read(crate::opt::ir::Heap::Slots),
                Imm::Slot(0),
            );
            let left = b.emit(
                entry,
                Op::MemberGuard,
                &[obj, obj],
                Type::Unknown,
                Effects::call(),
                Imm::None,
            );
            let lit = b.emit(
                entry,
                Op::Const,
                &[],
                Type::String,
                Effects::pure(),
                Imm::None,
            );
            let concat = b.emit(
                entry,
                Op::Add,
                &[left, lit],
                Type::Unknown,
                Effects::call(),
                Imm::None,
            );
            let right = b.emit(
                entry,
                Op::MemberGuard,
                &[obj, obj],
                Type::Unknown,
                Effects::call(),
                Imm::None,
            );
            let guarded = b.emit(
                entry,
                Op::GuardType,
                &[right, right],
                Type::Number,
                Effects::pure(),
                Imm::Int(1),
            );
            let out = b.emit(
                entry,
                Op::Add,
                &[concat, guarded],
                Type::Unknown,
                Effects::call(),
                Imm::None,
            );
            b.term(entry, Term::Return(Some(out)));
        }
        assert!(run(&mut func));
        assert_eq!(guards(&func), 0);
    }

    #[test]
    fn keeps_a_guard_an_add_with_an_untyped_operand_consumes() {
        // An `Add` whose other operand is not known to be a string can still
        // lower to tag-free arithmetic, so the guard pays there.
        let mut func = body_add(false);
        assert!(!run(&mut func));
        assert_eq!(guards(&func), 1);
    }

    /// A guard result passed through a diamond through block parameters into
    /// `consumer` at the join block.
    fn body_via_block_params(consumer: Op) -> Function {
        let mut func = Function::new();
        let entry = func.entry();
        let join;
        {
            let mut b = Builder::new(&mut func);
            let obj = b.emit(
                entry,
                Op::FrameLoad,
                &[],
                Type::Object,
                Effects::read(crate::opt::ir::Heap::Slots),
                Imm::Slot(0),
            );
            let read = b.emit(
                entry,
                Op::MemberGuard,
                &[obj, obj],
                Type::Unknown,
                Effects::call(),
                Imm::None,
            );
            let guarded = b.emit(
                entry,
                Op::GuardType,
                &[read, read],
                Type::Number,
                Effects::pure(),
                Imm::Int(1),
            );
            let cond = b.emit(
                entry,
                Op::Const,
                &[],
                Type::Bool,
                Effects::pure(),
                Imm::Bool(true),
            );
            let left = b.block();
            let right = b.block();
            let p_left = b.param(left, Type::Number);
            let p_right = b.param(right, Type::Number);
            join = b.block();
            let joined = b.param(join, Type::Number);
            b.term(
                entry,
                Term::Branch {
                    cond,
                    then_block: left,
                    then_args: vec![guarded],
                    else_block: right,
                    else_args: vec![guarded],
                },
            );
            b.term(
                left,
                Term::Jump {
                    target: join,
                    args: vec![p_left],
                },
            );
            b.term(
                right,
                Term::Jump {
                    target: join,
                    args: vec![p_right],
                },
            );
            let out = b.emit(
                join,
                consumer,
                &[joined, joined],
                Type::Number,
                Effects::call(),
                Imm::None,
            );
            b.term(join, Term::Return(Some(out)));
        }
        func
    }

    #[test]
    fn drops_a_guard_whose_block_param_only_feeds_a_call() {
        let mut func = body_via_block_params(Op::Call);
        assert!(run(&mut func));
        assert_eq!(crate::opt::verify::verify(&func), Ok(()));
        assert_eq!(guards(&func), 0);
    }

    #[test]
    fn keeps_a_guard_whose_block_param_feeds_an_add() {
        let mut func = body_via_block_params(Op::Add);
        assert!(!run(&mut func));
        assert_eq!(guards(&func), 1);
    }
}
