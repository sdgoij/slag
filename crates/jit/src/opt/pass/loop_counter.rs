//! Prove a bounded loop counter's range so its increment can be a wrapping i32
//! op and the counter ride in an i32 register.
//!
//! `narrow` types an increment `i + 1` a `Number` (a sum of Numbers may exceed
//! `2^31`), so `i & MASK` on a `for (i = 0; i < N; i++)` counter keeps the f64
//! range guard the per-step lane drops — its plan proved the counter in range.
//! A counter whose entry is an int32 constant and whose back edge is `i ± c`
//! bounded by an int32 constant is int32 for every iteration, so `i ± c` is
//! exactly `IntAdd`/`IntSub` and the guard is redundant.
//!
//! Runs after `mem2reg` (the counter is then a block parameter, not a slot) and
//! before `normalize_param_types`, which re-types the parameter from the
//! (now `Int`) increment.
//!
//! The register-body lane may already have emitted the wrapping increment
//! (`IntAdd`/`IntSub`) for a counter its int plan proved, while the counter's
//! entry constant is still a `Number` — the join of the two then types the
//! loop parameter `Number`, and `opt_lower` refuses the whole body
//! (`opt:int-operand`: an `Int` op over a word register). Proving that same
//! counter here re-types its entry constant as well, so the parameter joins to
//! `Int` and the body lowers as the register plan intended.

use std::collections::HashMap;

use syntax::ast::UpdateOp;

use crate::opt::ir::{BlockId, Effects, Function, Imm, Inst, Op, Term, Type, ValueId};

/// A proven increment: where its `Add`/`Sub` (or `UpdateValue`) lives, and the
/// wrapping op to rewrite it to.
struct Increment {
    add: (BlockId, usize),
    op: Op,
    /// The existing constant operand, when the increment was `Add`/`Sub`; an
    /// `UpdateValue` has no constant operand and gets a synthesized `1`.
    kv: Option<ValueId>,
    konst: Option<(BlockId, usize)>,
    delta: i32,
    /// Where the entry constants into the header are defined.
    inits: Vec<(BlockId, usize)>,
}

/// Run the pass over `func`. Returns whether the IR changed.
pub fn run(func: &mut Function) -> bool {
    let n = func.block_count() as u32;
    let mut def: HashMap<ValueId, (BlockId, usize)> = HashMap::new();
    let mut uses: HashMap<ValueId, u32> = HashMap::new();
    for b in 0..n {
        for (i, inst) in func.block(b).insts.iter().enumerate() {
            if let Some(r) = inst.result {
                def.insert(r, (b, i));
            }
            for &a in &inst.args {
                *uses.entry(a).or_insert(0) += 1;
            }
        }
        match &func.block(b).term {
            Some(Term::Return(Some(v))) => *uses.entry(*v).or_insert(0) += 1,
            Some(Term::Jump { args, .. }) => {
                for &a in args {
                    *uses.entry(a).or_insert(0) += 1;
                }
            }
            Some(Term::Branch {
                cond,
                then_args,
                else_args,
                ..
            }) => {
                *uses.entry(*cond).or_insert(0) += 1;
                for &a in then_args {
                    *uses.entry(a).or_insert(0) += 1;
                }
                for &a in else_args {
                    *uses.entry(a).or_insert(0) += 1;
                }
            }
            _ => {}
        }
    }

    let mut found: Vec<Increment> = Vec::new();
    for h in 0..n {
        let params = func.block(h).params.clone();
        for (pi, &p) in params.iter().enumerate() {
            if let Some(inc) = prove(func, h, pi, p, &def) {
                found.push(inc);
            }
        }
    }
    if found.is_empty() {
        return false;
    }
    // A delta constant is often shared by several proven increments (the
    // CSE'd `1` of `i++` and `n += 1`). Re-typing it in place is safe when
    // every use is one of those increments, because they all become
    // `IntAdd`/`IntSub`; when another use exists it may expect a Number, so
    // the increment gets a private clone and the original keeps its type.
    let mut shared: HashMap<ValueId, u32> = HashMap::new();
    for inc in &found {
        if let Some(kv) = inc.kv {
            *shared.entry(kv).or_insert(0) += 1;
        }
    }
    let mut inserts: Vec<(BlockId, usize, ValueId, i32)> = Vec::new();
    for inc in found {
        let (ab, ai) = inc.add;
        let delta_value = match (inc.kv, inc.konst) {
            (Some(kv), Some((kb, ki))) => {
                let total = uses.get(&kv).copied().unwrap_or(0);
                if total == shared[&kv] {
                    let kinst = &mut func.block_mut(kb).insts[ki];
                    kinst.imm = Imm::Int(inc.delta);
                    kinst.ty = Type::Int;
                    if let Some(r) = kinst.result {
                        func.set_value_type(r, Type::Int);
                    }
                    kv
                } else {
                    let private = func.push_value(Type::Int);
                    inserts.push((ab, ai, private, inc.delta));
                    private
                }
            }
            // `UpdateValue` has no constant operand: synthesize the `±1` delta.
            _ => {
                let private = func.push_value(Type::Int);
                inserts.push((ab, ai, private, inc.delta));
                private
            }
        };
        let inst = &mut func.block_mut(ab).insts[ai];
        inst.op = inc.op;
        inst.imm = Imm::None;
        inst.ty = Type::Int;
        // `UpdateValue` arrives with a single operand (`p`); `IntAdd`/`IntSub`
        // take `[p, delta]`.
        inst.args.truncate(1);
        inst.args.push(delta_value);
        if let Some(r) = inst.result {
            func.set_value_type(r, Type::Int);
        }
        // The counter is int32 on every iteration (prove checked init, limit
        // and delta), so the entry constants are int32 too. Re-typing them is
        // what makes `normalize_param_types` join the header parameter to
        // `Int` rather than `Number`: without it the increment is an i32 op
        // over a word-typed parameter and `opt_lower` refuses the body.
        for (ib, ii) in inc.inits {
            let iinst = &mut func.block_mut(ib).insts[ii];
            if iinst.op != Op::Const {
                continue;
            }
            iinst.ty = Type::Int;
            if let Imm::Float(f) = iinst.imm {
                iinst.imm = Imm::Int(f as i32);
            }
            if let Some(r) = iinst.result {
                func.set_value_type(r, Type::Int);
            }
        }
    }
    // A clone must precede its increment or it fails dominance. Insert
    // highest index first so an insertion cannot shift a position still to be
    // inserted at.
    inserts.sort_unstable_by(|a, b| b.0.cmp(&a.0).then(b.1.cmp(&a.1)));
    for (b, i, value, delta) in inserts {
        func.block_mut(b).insts.insert(
            i,
            Inst {
                op: Op::Const,
                args: Vec::new(),
                result: Some(value),
                ty: Type::Int,
                effects: Effects::pure(),
                imm: Imm::Int(delta),
                core_ip: u32::MAX,
            },
        );
    }
    true
}

/// The integral value of a constant instruction, when it is in `i32` range.
fn const_int(inst: &Inst) -> Option<i32> {
    match &inst.imm {
        Imm::Int(i) => Some(*i),
        Imm::Float(f)
            if f.fract() == 0.0
                && f.abs() < 2_147_483_648.0
                && f.to_bits() != (-0.0f64).to_bits() =>
        {
            Some(*f as i32)
        }
        _ => None,
    }
}

/// Prove the parameter `p` (index `pi` of block `h`) is a bounded counter and
/// return its increment, if it is.
fn prove(
    func: &Function,
    h: BlockId,
    pi: usize,
    p: ValueId,
    def: &HashMap<ValueId, (BlockId, usize)>,
) -> Option<Increment> {
    let mut init: Option<i32> = None;
    let mut inits: Vec<(BlockId, usize)> = Vec::new();
    let mut inc: Option<Increment> = None;
    let mut bound: Option<(i32, bool)> = None;
    for body in 0..func.block_count() as u32 {
        let Some(term) = func.block(body).term.as_ref() else {
            continue;
        };
        let (args, guard) = match term {
            Term::Jump { target, args } if *target == h => (args, None),
            Term::Branch {
                cond,
                then_block,
                then_args,
                else_block,
                else_args,
            } => {
                if *then_block == h {
                    (then_args, Some((*cond, false)))
                } else if *else_block == h {
                    (else_args, Some((*cond, true)))
                } else {
                    continue;
                }
            }
            _ => continue,
        };
        let &a = args.get(pi)?;
        // Every edge into `h` must be the initial constant or a bounded `i ± c`;
        // any other incoming value could be outside the proven range.
        let &(db, di) = def.get(&a)?;
        let d = &func.block(db).insts[di];
        if d.op == Op::Const
            && let Some(c) = const_int(d)
        {
            if init.replace(c).is_some() {
                return None;
            }
            inits.push((db, di));
            continue;
        }
        // `Add`/`Sub` are the f64 forms the lift emits; `IntAdd`/`IntSub` are
        // what the register-body lane already emits for a counter its int plan
        // proved, with the entry constant still a `Number`. `UpdateValue` is the
        // generic `p++`/`p--` (ToNumeric(p) ± 1) emitted for a slot counter; a
        // proven bounded `p` is a Number so it is `p ± 1`. Proving any shape
        // makes the counter int32.
        let (op, kv, konst, delta) = match d.op {
            Op::Add | Op::Sub | Op::IntAdd | Op::IntSub => {
                if d.args.first() != Some(&p) {
                    return None;
                }
                let wrapping = match d.op {
                    Op::Add | Op::IntAdd => Op::IntAdd,
                    _ => Op::IntSub,
                };
                let &cv = d.args.get(1)?;
                let &(kb, ki) = def.get(&cv)?;
                let delta = const_int(&func.block(kb).insts[ki])?;
                (wrapping, Some(cv), Some((kb, ki)), delta)
            }
            Op::UpdateValue => {
                if d.args.len() != 1 || d.args[0] != p {
                    return None;
                }
                let Imm::Int(imm) = d.imm else {
                    return None;
                };
                let delta = if imm == UpdateOp::Increment as i32 {
                    1
                } else if imm == UpdateOp::Decrement as i32 {
                    -1
                } else {
                    return None;
                };
                let wrapping = if delta > 0 { Op::IntAdd } else { Op::IntSub };
                (wrapping, None, None, delta)
            }
            _ => return None,
        };
        // The bound comes from the guard on *this* edge (an unconditional
        // back-edge has none, so it cannot be bounded).
        let (cond, negate) = guard?;
        let (limit, increasing) = bound_of(func, cond, a, negate, def)?;
        if inc.is_some() {
            return None;
        }
        inc = Some(Increment {
            add: (db, di),
            op,
            kv,
            konst,
            delta,
            inits: std::mem::take(&mut inits),
        });
        bound = Some((limit, increasing));
    }
    let init = init?;
    let inc = inc?;
    let (limit, increasing) = bound?;
    if inc.delta == 0 {
        return None;
    }
    // Increasing `i` is bounded above (`Lt/Le(v, N)`), decreasing below.
    if (inc.delta > 0) != increasing {
        return None;
    }
    // Every reachable value — `p` and the increment (which also flows to the
    // exit block on the last iteration) — must be an int32.
    let span = i64::from(inc.delta).abs();
    let lo = i64::from(init).min(i64::from(limit)) - span;
    let hi = i64::from(init).max(i64::from(limit)) + span;
    if lo < i64::from(i32::MIN) || hi > i64::from(i32::MAX) {
        return None;
    }
    Some(inc)
}

/// The `(limit, increasing)` a comparison `c` imposes on the value `x`, when
/// `c` is `Lt/Le(x, N)` (increasing) or its negated/normal form (decreasing).
/// `N` must be an integral constant; `negate` flips the comparison because the
/// edge reaches the header on the branch's *false* side.
fn bound_of(
    func: &Function,
    c: ValueId,
    x: ValueId,
    negate: bool,
    def: &HashMap<ValueId, (BlockId, usize)>,
) -> Option<(i32, bool)> {
    let &(cb, ci) = def.get(&c)?;
    let inst = &func.block(cb).insts[ci];
    if inst.args.len() != 2 {
        return None;
    }
    // `NOT (a < b)` is `a >= b`, and so on.
    let op = if negate {
        match inst.op {
            Op::Lt => Op::Ge,
            Op::Le => Op::Gt,
            Op::Gt => Op::Le,
            Op::Ge => Op::Lt,
            _ => return None,
        }
    } else {
        inst.op
    };
    let (limit_v, increasing) = match op {
        Op::Lt | Op::Le if inst.args[0] == x => (inst.args[1], true),
        Op::Gt | Op::Ge if inst.args[1] == x => (inst.args[0], true),
        Op::Gt | Op::Ge if inst.args[0] == x => (inst.args[1], false),
        Op::Lt | Op::Le if inst.args[1] == x => (inst.args[0], false),
        _ => return None,
    };
    let &(lb, li) = def.get(&limit_v)?;
    let limit = const_int(&func.block(lb).insts[li])?;
    Some((limit, increasing))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::opt::builder::Builder;
    use crate::opt::ir::Effects;
    use crate::opt::verify::verify;

    /// `entry: jump header(0); header(p): inc = p + 1; if (inc < limit)
    /// header(inc) else exit(p)` — a bounded, increasing counter.
    fn counter_body(limit: f64) -> (Function, BlockId) {
        let mut func = Function::new();
        let e = func.entry();
        let header;
        {
            let mut b = Builder::new(&mut func);
            let zero = b.emit(e, Op::Const, &[], Type::Int, Effects::pure(), Imm::Int(0));
            header = b.block();
            let exit = b.block();
            b.term(
                e,
                Term::Jump {
                    target: header,
                    args: vec![zero],
                },
            );
            let p = b.param(header, Type::Number);
            let one = b.emit(
                header,
                Op::Const,
                &[],
                Type::Number,
                Effects::pure(),
                Imm::Float(1.0),
            );
            let inc = b.emit(
                header,
                Op::Add,
                &[p, one],
                Type::Number,
                Effects::pure(),
                Imm::None,
            );
            let lim = b.emit(
                header,
                Op::Const,
                &[],
                Type::Number,
                Effects::pure(),
                Imm::Float(limit),
            );
            let cond = b.emit(
                header,
                Op::Lt,
                &[inc, lim],
                Type::Bool,
                Effects::pure(),
                Imm::None,
            );
            b.term(
                header,
                Term::Branch {
                    cond,
                    then_block: header,
                    then_args: vec![inc],
                    else_block: exit,
                    else_args: vec![],
                },
            );
            b.term(exit, Term::Return(None));
        }
        (func, header)
    }

    /// The shape the register-body lane emits for a canonical `for` loop: the
    /// counter's entry constant is a `Number` (shared with the accumulator's
    /// `s = 0`), while the increment is already the wrapping `IntAdd`. Joining
    /// those used to type the header parameter `Number`, and `opt_lower` then
    /// refused the whole body with `opt:int-operand`.
    fn register_loop_body(limit: f64) -> (Function, BlockId) {
        let mut func = Function::new();
        let e = func.entry();
        let header;
        {
            let mut b = Builder::new(&mut func);
            let zero = b.emit(
                e,
                Op::Const,
                &[],
                Type::Number,
                Effects::pure(),
                Imm::Float(0.0),
            );
            header = b.block();
            let exit = b.block();
            b.term(
                e,
                Term::Jump {
                    target: header,
                    args: vec![zero],
                },
            );
            let p = b.param(header, Type::Number);
            let one = b.emit(
                header,
                Op::Const,
                &[],
                Type::Int,
                Effects::pure(),
                Imm::Int(1),
            );
            let inc = b.emit(
                header,
                Op::IntAdd,
                &[p, one],
                Type::Int,
                Effects::pure(),
                Imm::None,
            );
            let lim = b.emit(
                header,
                Op::Const,
                &[],
                Type::Number,
                Effects::pure(),
                Imm::Float(limit),
            );
            let cond = b.emit(
                header,
                Op::Lt,
                &[inc, lim],
                Type::Bool,
                Effects::pure(),
                Imm::None,
            );
            b.term(
                header,
                Term::Branch {
                    cond,
                    then_block: header,
                    then_args: vec![inc],
                    else_block: exit,
                    else_args: vec![],
                },
            );
            b.term(exit, Term::Return(None));
        }
        (func, header)
    }

    #[test]
    fn retypes_the_entry_of_an_already_wrapping_counter() {
        let (mut func, header) = register_loop_body(100.0);
        assert!(run(&mut func));
        // The pass proves the counter int32, so the entry belongs to the same
        // representation the increment produces — then the header parameter
        // joins to `Int` and the body lowers instead of bailing.
        crate::opt::pass::run(&mut func, None, &[], &mut |_: u64| None);
        assert_eq!(func.value_type(func.block(header).params[0]), Type::Int);
        assert_eq!(verify(&func), Ok(()));
    }

    #[test]
    fn a_shared_delta_constant_is_cloned_for_the_proven_counter() {
        // `i++` and `n += 1` CSE the literal `1` into one constant. The
        // counter must still narrow: its `IntAdd` gets a private int constant
        // while the accumulator's use keeps the original.
        let mut func = Function::new();
        let e = func.entry();
        let header;
        let one;
        {
            let mut b = Builder::new(&mut func);
            let zero = b.emit(e, Op::Const, &[], Type::Int, Effects::pure(), Imm::Int(0));
            header = b.block();
            let exit = b.block();
            b.term(
                e,
                Term::Jump {
                    target: header,
                    args: vec![zero, zero],
                },
            );
            let n = b.param(header, Type::Number);
            let i = b.param(header, Type::Number);
            one = b.emit(
                header,
                Op::Const,
                &[],
                Type::Number,
                Effects::pure(),
                Imm::Float(1.0),
            );
            let inc_n = b.emit(
                header,
                Op::Add,
                &[n, one],
                Type::Number,
                Effects::pure(),
                Imm::None,
            );
            let inc_i = b.emit(
                header,
                Op::Add,
                &[i, one],
                Type::Number,
                Effects::pure(),
                Imm::None,
            );
            let lim = b.emit(
                header,
                Op::Const,
                &[],
                Type::Number,
                Effects::pure(),
                Imm::Float(100.0),
            );
            let cond = b.emit(
                header,
                Op::Lt,
                &[inc_i, lim],
                Type::Bool,
                Effects::pure(),
                Imm::None,
            );
            b.term(
                header,
                Term::Branch {
                    cond,
                    then_block: header,
                    then_args: vec![inc_n, inc_i],
                    else_block: exit,
                    else_args: vec![],
                },
            );
            b.term(exit, Term::Return(None));
        }
        assert!(run(&mut func));
        assert_eq!(verify(&func), Ok(()));
        let int_add = func
            .block(header)
            .insts
            .iter()
            .find(|inst| inst.op == Op::IntAdd)
            .expect("the bound counter narrowed");
        let delta = int_add.args[1];
        assert_ne!(delta, one, "the shared constant was cloned");
        let clone = func
            .block(header)
            .insts
            .iter()
            .find(|inst| inst.result == Some(delta))
            .expect("the private delta constant");
        assert_eq!(clone.imm, Imm::Int(1));
        assert_eq!(clone.ty, Type::Int);
    }

    #[test]
    fn proves_a_bounded_counter() {
        let (mut func, header) = counter_body(100.0);
        assert!(run(&mut func));
        assert_eq!(verify(&func), Ok(()));
        let inc = func
            .block(header)
            .insts
            .iter()
            .find(|i| i.op == Op::IntAdd)
            .expect("the increment became a wrapping i32 op");
        let konst = func
            .block(header)
            .insts
            .iter()
            .find(|i| i.result == Some(inc.args[1]))
            .expect("the increment's constant");
        assert_eq!(konst.imm, Imm::Int(1));
        assert_eq!(konst.ty, Type::Int);
    }

    #[test]
    fn refuses_a_counter_beyond_int32() {
        // A limit above `2^31` cannot bound the counter into an int32.
        let (mut func, _) = counter_body(3.0e9);
        assert!(!run(&mut func));
    }

    #[test]
    fn rewrites_an_update_value_counter() {
        // A `for`-style loop whose counter step is the generic `p++`
        // (`Op::UpdateValue`): `p` is bounded, so the increment becomes the
        // wrapping `IntAdd(p, 1)` and the entry becomes an `Int`.
        let mut func = Function::new();
        let e = func.entry();
        let header;
        let init;
        {
            let mut b = Builder::new(&mut func);
            init = b.emit(
                e,
                Op::Const,
                &[],
                Type::Number,
                Effects::pure(),
                Imm::Float(0.0),
            );
            header = b.block();
            let exit = b.block();
            b.term(
                e,
                Term::Jump {
                    target: header,
                    args: vec![init],
                },
            );
            let p = b.param(header, Type::Number);
            let inc = b.emit(
                header,
                Op::UpdateValue,
                &[p],
                Type::Number,
                Effects::pure(),
                Imm::Int(UpdateOp::Increment as i32),
            );
            let lim = b.emit(
                header,
                Op::Const,
                &[],
                Type::Number,
                Effects::pure(),
                Imm::Float(100.0),
            );
            let cond = b.emit(
                header,
                Op::Lt,
                &[inc, lim],
                Type::Bool,
                Effects::pure(),
                Imm::None,
            );
            b.term(
                header,
                Term::Branch {
                    cond,
                    then_block: header,
                    then_args: vec![inc],
                    else_block: exit,
                    else_args: vec![],
                },
            );
            b.term(exit, Term::Return(None));
        }
        assert!(run(&mut func));
        assert_eq!(verify(&func), Ok(()));
        assert!(
            func.block(header)
                .insts
                .iter()
                .all(|i| i.op != Op::UpdateValue),
            "the UpdateValue increment was rewritten"
        );
        let p = func.block(header).params[0];
        let inc = func
            .block(header)
            .insts
            .iter()
            .find(|i| i.op == Op::IntAdd)
            .expect("the increment became a wrapping i32 op");
        assert_eq!(inc.ty, Type::Int);
        assert_eq!(inc.args.len(), 2);
        assert_eq!(inc.args[0], p);
        let one = func
            .block(header)
            .insts
            .iter()
            .find(|i| i.result == Some(inc.args[1]))
            .expect("the synthesized delta constant");
        assert_eq!(one.op, Op::Const);
        assert_eq!(one.imm, Imm::Int(1));
        assert_eq!(one.ty, Type::Int);
        let init_inst = func
            .block(e)
            .insts
            .iter()
            .find(|i| i.result == Some(init))
            .expect("the entry constant");
        assert_eq!(init_inst.imm, Imm::Int(0));
        assert_eq!(init_inst.ty, Type::Int);
        assert_eq!(func.value_type(init), Type::Int);
        crate::opt::pass::normalize_param_types(&mut func);
        assert_eq!(func.value_type(p), Type::Int);
    }
}
