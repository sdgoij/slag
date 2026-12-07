//! Fuse `MemberCellLoad` + `MemberGuard` into one `Op::MemberRead`.
//!
//! `emit_named_read` lowers a named read to a speculative value-cell load
//! (`MemberCellLoad`) immediately followed by its validity guard
//! (`MemberGuard`). The pair probes the value cell twice: the load computes the
//! cell address and reads the value, then the guard recomputes the address,
//! validates id/name/generation, and re-checks that the live value still equals
//! the speculative one. Nothing can run between them (the load is `read`-only
//! and the guard's only operand is that load), so the re-check cannot fail and
//! the two probes are one.
//!
//! This pass rewrites `load = MemberCellLoad(o, atom); g = MemberGuard(o, load,
//! atom)` — with `load` used only by `g` — into `g = MemberRead(o, atom)`, which
//! validates then loads in a single probe. It runs after the passes that
//! pattern-match the pair (`scalar`, `guard`, `narrow`) and before `dce`, which
//! drops the now-dead load. A pair whose load is used elsewhere, or whose
//! operands disagree, is left alone: it still lowers correctly, just with the
//! double probe.

use std::collections::{HashMap, HashSet};

use crate::opt::ir::{Function, Imm, Op, Term, ValueId};

pub fn run(func: &mut Function) -> bool {
    let n = func.value_count() as usize;
    let mut uses = vec![0u32; n];
    for b in 0..func.block_count() as u32 {
        let block = func.block(b);
        for inst in &block.insts {
            for &a in &inst.args {
                uses[a as usize] += 1;
            }
        }
        match &block.term {
            Some(Term::Return(Some(v))) | Some(Term::Throw { value: v, .. }) => {
                uses[*v as usize] += 1;
            }
            Some(Term::Jump { args, .. }) => {
                for &v in args {
                    uses[v as usize] += 1;
                }
            }
            Some(Term::Branch {
                cond,
                then_args,
                else_args,
                ..
            }) => {
                uses[*cond as usize] += 1;
                for &v in then_args.iter().chain(else_args) {
                    uses[v as usize] += 1;
                }
            }
            _ => {}
        }
    }
    let mut changed = false;
    for b in 0..func.block_count() as u32 {
        // Every `MemberCellLoad` in this block, keyed by its result.
        let defs: HashMap<ValueId, (crux::AtomId, ValueId)> = {
            let block = func.block(b);
            block
                .insts
                .iter()
                .filter_map(|inst| match (inst.op, inst.result, &inst.imm) {
                    (Op::MemberCellLoad, Some(r), Imm::Atom(atom)) if inst.args.len() == 1 => {
                        Some((r, (*atom, inst.args[0])))
                    }
                    _ => None,
                })
                .collect()
        };
        if defs.is_empty() {
            continue;
        }
        let mut to_remove: HashSet<ValueId> = HashSet::new();
        let block = func.block_mut(b);
        for inst in &mut block.insts {
            if inst.op != Op::MemberGuard || inst.args.len() != 2 {
                continue;
            }
            let load = inst.args[1];
            let Some(&(atom, object)) = defs.get(&load) else {
                continue;
            };
            let Imm::Atom(guard_atom) = inst.imm else {
                continue;
            };
            if guard_atom != atom || inst.args[0] != object || uses[load as usize] != 1 {
                continue;
            }
            inst.op = Op::MemberRead;
            inst.args.truncate(1);
            inst.effects = Op::MemberRead.default_effects();
            to_remove.insert(load);
            changed = true;
        }
        if !to_remove.is_empty() {
            block
                .insts
                .retain(|inst| !inst.result.is_some_and(|r| to_remove.contains(&r)));
        }
    }
    changed
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::opt::builder::Builder;
    use crate::opt::ir::{Effects, Type};

    #[test]
    fn fuses_an_adjacent_load_and_guard() {
        let mut func = Function::new();
        let entry = func.entry();
        let (object, guard) = {
            let mut b = Builder::new(&mut func);
            let object = b.emit(
                entry,
                Op::Const,
                &[],
                Type::Object,
                Effects::pure(),
                Imm::U64(1),
            );
            let load = b.emit(
                entry,
                Op::MemberCellLoad,
                &[object],
                Type::Unknown,
                Effects::read(crate::opt::ir::Heap::Slots),
                Imm::Atom(7),
            );
            let guard = b.emit(
                entry,
                Op::MemberGuard,
                &[object, load],
                Type::Unknown,
                Effects::call(),
                Imm::Atom(7),
            );
            (object, guard)
        };
        assert!(run(&mut func));
        let ops: Vec<Op> = func.block(entry).insts.iter().map(|inst| inst.op).collect();
        assert!(ops.contains(&Op::MemberRead), "{ops:?}");
        assert!(!ops.contains(&Op::MemberCellLoad), "load fused: {ops:?}");
        assert!(!ops.contains(&Op::MemberGuard), "guard fused: {ops:?}");
        let read = func
            .block(entry)
            .insts
            .iter()
            .find(|inst| inst.op == Op::MemberRead)
            .expect("a MemberRead");
        assert_eq!(read.args, vec![object]);
        assert_eq!(read.result, Some(guard), "the guard's result carries over");
    }
}
