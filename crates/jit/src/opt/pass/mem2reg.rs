//! Promote a body's storable frame slots to SSA (`.notes/archive/perf/optimizing-tier-impl.md`
//! I5c-2c-iii-b).
//!
//! A callee lifted for a trial splice still reads and writes its own frame slots
//! (`Op::FrameLoad`/`Op::FrameStore`), which have no home in the caller's frame.
//! This pass promotes them: each store becomes a definition, each load a use of
//! the reaching definition, and a merge of two defs materializes a block
//! parameter (the IR's phi, its value passed on the incoming edges). After the
//! pass a callee with locals (`function f(x) { var t = x * 2; return t + 1; }`)
//! has no slot access left, so `pass/inline.rs` can splice it.
//!
//! Two guards keep it sound. A slot with a `TdzCheck` (a `let`/`const`) stays a
//! frame slot — the lexical check has no promotion. And a load that can observe
//! the binding's initial `undefined` is promoted only when the slot's frame word
//! provably starts as `undefined` (see [`run_for_callee`]); otherwise the slot
//! stays a frame slot, which makes the callee unspliceable — never a wrong
//! program.
//!
//! Only frame slots are touched, and a captured binding lives in the capture
//! context rather than the frame (`ScopeInfo::context_names`), so promotion
//! cannot divorce a slot from a closure that captured it.

use std::collections::{HashMap, HashSet};

use crate::opt::ir::{BlockId, Effects, Function, Heap, Imm, Inst, Op, Term, Type, ValueId};

/// Promote every storable frame slot in `func`. Returns whether the IR changed.
pub fn run(func: &mut Function) -> bool {
    promote(func, None, None)
}

/// Promote a *callee's* slots, seeding a slot whose frame word starts as
/// `undefined` (anything but a parameter or the receiver) so a load that runs
/// before any store promotes too (`var t; if (c) t = 1; return t;`). The splice
/// re-lowers the region with no frame at all, so the seeded `const undefined`
/// is exactly the value the callee's frame would have held; `pass/inline.rs`
/// binds the parameter and receiver slots to the call's operands instead.
/// `SLAG_INLINE_SEED=0` keeps the store-reached rule (the pre-seeding behaviour,
/// the same-binary seam for pricing this).
pub fn run_for_callee(func: &mut Function, arity: usize, this_slot: Option<usize>) -> bool {
    if seed_disabled() {
        return promote(func, None, None);
    }
    promote(func, None, Some((arity, this_slot)))
}

fn seed_disabled() -> bool {
    static OFF: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *OFF.get_or_init(|| std::env::var("SLAG_INLINE_SEED").is_ok_and(|v| v == "0"))
}

/// Promote only the slots `allow` names (`.notes/archive/perf/opt-per-op-overhead.md` §8).
/// The top-level pipeline uses it to promote a sealed body's slots, restricted
/// to those that never hold a heap value: a frame slot is a GC root, so
/// promoting a heap value into an untraced register would unroot it.
pub fn run_restricted(func: &mut Function, allow: &HashSet<u32>) -> bool {
    promote(func, Some(allow), None)
}

/// Like [`run_restricted`], but an unassigned read of a permitted slot sees
/// its frame entry value `undefined` (the core lift's frame model: local `var`
/// slots start `undefined`, and a hoist guard may read one before the body's
/// first store). Parameters, `this` and `arguments` are the caller's values
/// and must be excluded from `allow` by the caller.
pub fn run_restricted_seeded(func: &mut Function, allow: &HashSet<u32>) -> bool {
    promote(func, Some(allow), Some((0, None)))
}

fn promote(
    func: &mut Function,
    allow: Option<&HashSet<u32>>,
    // `(arity, this_slot)` when the body is a splice callee: the slots at or
    // beyond `arity` (and not the receiver) start their life as `undefined`.
    seed: Option<(usize, Option<usize>)>,
) -> bool {
    let n = func.block_count();
    if n == 0 {
        return false;
    }
    let preds = predecessors(func, n);
    let idom = immediate_dominators(&preds, n);
    let children = dom_children(&idom, n);
    let df = dominance_frontiers(&preds, &idom, n);

    let (candidates, tdz) = slots_with_stores(func);
    let mut changed = false;
    for slot in candidates {
        if tdz.contains(&slot) {
            continue;
        }
        if let Some(allow) = allow
            && !allow.contains(&slot)
        {
            continue;
        }
        // A parameter or receiver slot is filled by the caller before the
        // body runs, so an unassigned read observes the argument, not
        // `undefined` — only those slots keep the store-reached rule.
        let seeded = seed.is_some_and(|(arity, this_slot)| {
            slot as usize >= arity && Some(slot as usize) != this_slot
        });
        if promote_slot(func, slot, &preds, &df, &children, seeded) {
            changed = true;
        }
    }
    changed
}

/// The value a seeded slot holds before its first store: a `Const(undefined)` at
/// the top of the entry block, which dominates every load the rename rewrites.
fn entry_undefined(func: &mut Function) -> ValueId {
    let value = func.push_value(Type::Undefined);
    let entry = func.entry();
    func.block_mut(entry).insts.insert(
        0,
        Inst {
            op: Op::Const,
            args: Vec::new(),
            result: Some(value),
            ty: Type::Undefined,
            effects: Effects::pure(),
            imm: Imm::U64(crux::Value::Undefined.bits()),
            core_ip: u32::MAX,
        },
    );
    value
}

/// Every slot with a `FrameStore`, sorted, and the set of slots a `TdzCheck`
/// reads (a lexical slot, never promoted).
fn slots_with_stores(func: &Function) -> (Vec<u32>, HashSet<u32>) {
    let mut stores = Vec::new();
    let mut tdz = HashSet::new();
    for b in 0..func.block_count() as u32 {
        for inst in &func.block(b).insts {
            match inst.op {
                Op::FrameStore => {
                    if let Imm::Slot(slot) = inst.imm {
                        stores.push(slot);
                    }
                }
                Op::TdzCheck => {
                    if let Imm::Slot(slot) = inst.imm {
                        tdz.insert(slot);
                    }
                }
                _ => {}
            }
        }
    }
    stores.sort_unstable();
    stores.dedup();
    (stores, tdz)
}

/// Promote one slot, or return `false` (leaving the IR untouched) when it is not
/// promotable.
fn promote_slot(
    func: &mut Function,
    slot: u32,
    preds: &[Vec<BlockId>],
    df: &[Vec<BlockId>],
    children: &[Vec<BlockId>],
    // The slot's frame word starts as `undefined`, so an unassigned read has a
    // value to materialize: an entry `Const(undefined)` seeds the rename and
    // reaches every merge edge that no store reaches.
    seeded: bool,
) -> bool {
    let reach_in = if seeded {
        vec![true; func.block_count()]
    } else {
        store_reach(func, slot, preds)
    };
    if !seeded && !loads_are_store_reached(func, slot, &reach_in) {
        return false;
    }
    let entry = func.entry();
    let mut defs: Vec<BlockId> = Vec::new();
    for b in 0..func.block_count() as u32 {
        if block_stores(func, b, slot) {
            defs.push(b);
        }
    }
    if defs.is_empty() {
        return false;
    }

    // Iterated dominance frontier: a phi belongs at a merge of two defs. Only
    // store-reached merges qualify (a merge with an unassigned path would need
    // the `undefined` initial value), and the entry block cannot carry one
    // (`verify` forbids entry parameters) — a slot whose entry load needs the
    // loop-carried value is refused above, so dropping the entry phi is safe.
    let mut phi: HashMap<BlockId, usize> = HashMap::new();
    let mut queued: HashSet<BlockId> = defs.iter().copied().collect();
    let mut work = defs.clone();
    while let Some(x) = work.pop() {
        for &y in &df[x as usize] {
            if y == entry || !reach_in[y as usize] || phi.contains_key(&y) {
                continue;
            }
            let index = func.block(y).params.len();
            let v = func.push_value(Type::Unknown);
            func.block_mut(y).params.push(v);
            phi.insert(y, index);
            if queued.insert(y) {
                work.push(y);
            }
        }
    }

    // Every predecessor edge into a phi block gains one argument slot; the
    // placeholder is overwritten during the rename, but a value id with no
    // definition would fail `verify` rather than pass through silently.
    for (&m, &index) in &phi {
        debug_assert_eq!(func.block(m).params.len(), index + 1);
        let placeholder = func.push_value(Type::Unknown);
        for &p in &preds[m as usize] {
            append_edge_arg(func, p, m, placeholder);
        }
    }

    let mut state = Rename::default();
    if seeded {
        state.stack.push(entry_undefined(func));
    }
    rename(func, entry, slot, &phi, children, &mut state);
    retype_phis(func, &phi, preds);
    let removed = apply(func, slot, &state.repl);
    insert_flushes(func, slot, &state.flushes, &removed);
    true
}

/// Attach the slot's promoted value to every guard as a deopt-only store,
/// because a guard that fails resumes the interpreter and the interpreter
/// reads the frame (`.notes/archive/perf/opt-per-op-overhead.md` §8, Cut B).
/// The lowering emits the store only in the guard's cold deopt branch, so a
/// normal successful execution pays neither the store nor its raw-float
/// canonicalization. Without this a promoted slot is invisible to the resumed
/// code.
///
/// `flushes` holds `(block, instruction index, value)` positions as they were
/// before `apply` dropped the slot's loads and stores, so `removed` (the
/// indices `apply` deleted, per block) shifts each one back into place.
fn insert_flushes(
    func: &mut Function,
    slot: u32,
    flushes: &[(BlockId, usize, ValueId)],
    removed: &HashMap<BlockId, Vec<usize>>,
) {
    if flushes.is_empty() {
        return;
    }
    let mut by_block: HashMap<BlockId, Vec<(usize, ValueId)>> = HashMap::new();
    for &(b, at, value) in flushes {
        by_block.entry(b).or_default().push((at, value));
    }
    for (b, mut list) in by_block {
        list.sort_unstable_by_key(|&(at, _)| at);
        let gone = removed.get(&b).map_or(&[][..], |v| v.as_slice());
        for (offset, (at, value)) in list.into_iter().enumerate() {
            let shifted = at - gone.iter().filter(|&&r| r < at).count();
            let position = (shifted + offset).min(func.block(b).insts.len());
            func.block_mut(b).insts.insert(
                position,
                Inst {
                    op: Op::DeoptStore,
                    args: vec![value],
                    result: None,
                    ty: Type::Never,
                    effects: Effects::write(Heap::Slots),
                    imm: Imm::Slot(slot),
                    core_ip: u32::MAX,
                },
            );
        }
    }
}

/// Re-type each promoted phi as the join of its incoming values' types.
///
/// The placeholder is created before the rename fills the edges, when the
/// incoming types are not yet known, so it starts `Unknown`. `narrow` ran before
/// promotion and never sees the new parameter, so without this the lowering
/// cannot recognize a loop-carried value (an `Int` accumulator) as `Int` — the
/// representation work depends on it.
fn retype_phis(func: &mut Function, phi: &HashMap<BlockId, usize>, preds: &[Vec<BlockId>]) {
    let mut retype: Vec<(ValueId, Type)> = Vec::new();
    for (&m, &index) in phi {
        let mut ty = Type::Never;
        for &p in &preds[m as usize] {
            if let Some(v) = edge_arg(func, p, m, index) {
                ty = ty.join(func.value_type(v));
            }
        }
        if ty != Type::Never {
            retype.push((func.block(m).params[index], ty));
        }
    }
    for (v, ty) in retype {
        func.set_value_type(v, ty);
    }
}

/// The argument a `from -> to` edge passes for the target's parameter `index`.
fn edge_arg(func: &Function, from: BlockId, to: BlockId, index: usize) -> Option<ValueId> {
    match &func.block(from).term {
        Some(Term::Jump { target, args }) if *target == to => args.get(index).copied(),
        Some(Term::Branch {
            then_block,
            then_args,
            else_block,
            else_args,
            ..
        }) => {
            if *then_block == to {
                then_args.get(index).copied()
            } else if *else_block == to {
                else_args.get(index).copied()
            } else {
                None
            }
        }
        _ => None,
    }
}

/// The mutable state the dominator-tree walk carries: the reaching-definition
/// stack, the load rewrite map, and the guard flush positions.
#[derive(Default)]
struct Rename {
    stack: Vec<ValueId>,
    repl: HashMap<ValueId, ValueId>,
    flushes: Vec<(BlockId, usize, ValueId)>,
}

/// The dominator-tree walk that rewrites the slot's loads to their reaching
/// definitions and fills the phi edge arguments.
fn rename(
    func: &mut Function,
    b: BlockId,
    slot: u32,
    phi: &HashMap<BlockId, usize>,
    children: &[Vec<BlockId>],
    state: &mut Rename,
) {
    let mut pushed = 0;
    if let Some(&index) = phi.get(&b) {
        state.stack.push(func.block(b).params[index]);
        pushed += 1;
    }
    let len = func.block(b).insts.len();
    for i in 0..len {
        let inst = &func.block(b).insts[i];
        // A guard may deopt to the interpreter, which reads this slot's frame
        // word: record the value to materialize there. A guard before the
        // slot's first store on this path leaves the initial `undefined`,
        // which is exactly what the frame already holds.
        if matches!(
            inst.op,
            Op::Check | Op::GuardType | Op::GuardCallee | Op::CoreSuspend
        ) && let Some(&current) = state.stack.last()
        {
            state.flushes.push((b, i, current));
        }
        if inst.op == Op::FrameStore && inst.imm == Imm::Slot(slot) {
            let operand = resolve(&state.repl, inst.args[0]);
            state.stack.push(operand);
            pushed += 1;
        } else if inst.op == Op::FrameLoad && inst.imm == Imm::Slot(slot) {
            let result = inst.result.expect("a store-reached load has a result");
            let reaching = *state
                .stack
                .last()
                .expect("a store-reached load has a reaching definition");
            state.repl.insert(result, reaching);
        }
    }
    let reach = state.stack.last().copied();
    match func.block_mut(b).term.as_mut() {
        Some(Term::Jump { target, args }) => {
            if let (Some(&index), Some(r)) = (phi.get(target), reach) {
                args[index] = r;
            }
        }
        Some(Term::Branch {
            then_block,
            then_args,
            else_block,
            else_args,
            ..
        }) => {
            if let (Some(&index), Some(r)) = (phi.get(then_block), reach) {
                then_args[index] = r;
            }
            if let (Some(&index), Some(r)) = (phi.get(else_block), reach) {
                else_args[index] = r;
            }
        }
        _ => {}
    }
    for &c in &children[b as usize] {
        rename(func, c, slot, phi, children, state);
    }
    for _ in 0..pushed {
        state.stack.pop();
    }
}

/// Redirect every use of a rewritten load and drop the slot's loads and stores.
/// Returns the dropped instruction indices per block, so a flush recorded
/// against the pre-drop layout can be placed back at the right spot.
fn apply(
    func: &mut Function,
    slot: u32,
    repl: &HashMap<ValueId, ValueId>,
) -> HashMap<BlockId, Vec<usize>> {
    let mut removed: HashMap<BlockId, Vec<usize>> = HashMap::new();
    for b in 0..func.block_count() as u32 {
        for (i, inst) in func.block(b).insts.iter().enumerate() {
            if matches!(inst.op, Op::FrameLoad | Op::FrameStore) && inst.imm == Imm::Slot(slot) {
                removed.entry(b).or_default().push(i);
            }
        }
        for inst in &mut func.block_mut(b).insts {
            for a in &mut inst.args {
                *a = resolve(repl, *a);
            }
        }
        match func.block_mut(b).term.as_mut() {
            Some(Term::Jump { args, .. }) => {
                for a in args.iter_mut() {
                    *a = resolve(repl, *a);
                }
            }
            Some(Term::Branch {
                cond,
                then_args,
                else_args,
                ..
            }) => {
                *cond = resolve(repl, *cond);
                for a in then_args.iter_mut().chain(else_args) {
                    *a = resolve(repl, *a);
                }
            }
            Some(Term::Return(Some(v)) | Term::Throw { value: v, .. }) => *v = resolve(repl, *v),
            _ => {}
        }
        func.block_mut(b).insts.retain(|inst| {
            !(matches!(inst.op, Op::FrameLoad | Op::FrameStore) && inst.imm == Imm::Slot(slot))
        });
    }
    removed
}

/// Follow load replacements to a canonical value (no chains survive the rename,
/// but the walk is defensive against a cycle).
fn resolve(repl: &HashMap<ValueId, ValueId>, v: ValueId) -> ValueId {
    let mut cur = v;
    let mut guard = 0;
    while let Some(&next) = repl.get(&cur) {
        if next == cur || guard > repl.len() {
            break;
        }
        cur = next;
        guard += 1;
    }
    cur
}

/// Whether `slot` has a store in `b`.
fn block_stores(func: &Function, b: BlockId, slot: u32) -> bool {
    func.block(b)
        .insts
        .iter()
        .any(|i| i.op == Op::FrameStore && i.imm == Imm::Slot(slot))
}

/// The "assigned on every path" dataflow: `reach_in[b]` is true when every path
/// from the entry to `b` passed a store of `slot`.
///
/// This is a must-assignment analysis, so the solution is the greatest
/// fixpoint: initialize optimistically (true) and refine downward. A least
/// fixpoint started from false gets stuck on a cycle that has no store of its
/// own — a nested loop's header and latch require each other to be true, so
/// they never rise from false even though the path into the cycle is
/// store-reached, refusing the outer loop's counter and accumulator.
fn store_reach(func: &Function, slot: u32, preds: &[Vec<BlockId>]) -> Vec<bool> {
    let n = func.block_count();
    let entry = func.entry() as usize;
    let reachable = reachable_from_entry(func, n);
    let mut reach_in = vec![true; n];
    let mut reach_out = vec![true; n];
    reach_in[entry] = false;
    reach_out[entry] = block_stores(func, entry as BlockId, slot);
    // An unreachable block is on no path from the entry; keep its `reach_in`
    // false so a load it holds refuses promotion (the dominator-tree rename
    // never visits it), while its own store can still reach downstream blocks
    // conservatively as it did before.
    for b in 0..n {
        if !reachable[b] {
            reach_in[b] = false;
            reach_out[b] = block_stores(func, b as BlockId, slot);
        }
    }
    loop {
        let mut changed = false;
        for b in 0..n {
            if !reachable[b] {
                continue;
            }
            let rin = if b == entry {
                false
            } else {
                preds[b].iter().all(|&p| reach_out[p as usize])
            };
            let rout = rin || block_stores(func, b as BlockId, slot);
            if rin != reach_in[b] || rout != reach_out[b] {
                reach_in[b] = rin;
                reach_out[b] = rout;
                changed = true;
            }
        }
        if !changed {
            return reach_in;
        }
    }
}

/// Blocks reachable from the entry by walking terminators.
fn reachable_from_entry(func: &Function, n: usize) -> Vec<bool> {
    let entry = func.entry();
    let mut reachable = vec![false; n];
    if (entry as usize) >= n {
        return reachable;
    }
    let mut stack = vec![entry];
    reachable[entry as usize] = true;
    while let Some(b) = stack.pop() {
        if let Some(term) = func.block(b).term.as_ref() {
            for to in term_successors(term) {
                if (to as usize) < n && !reachable[to as usize] {
                    reachable[to as usize] = true;
                    stack.push(to);
                }
            }
        }
    }
    reachable
}

/// Whether every load of `slot` is store-reached, and each store/load has the
/// shape the rename assumes (one operand, a result).
fn loads_are_store_reached(func: &Function, slot: u32, reach_in: &[bool]) -> bool {
    for b in 0..func.block_count() as u32 {
        let mut assigned = reach_in[b as usize];
        for inst in &func.block(b).insts {
            if inst.op == Op::FrameStore && inst.imm == Imm::Slot(slot) {
                if inst.args.len() != 1 {
                    return false;
                }
                assigned = true;
            } else if inst.op == Op::FrameLoad
                && inst.imm == Imm::Slot(slot)
                && (inst.result.is_none() || !assigned)
            {
                return false;
            }
        }
    }
    true
}

fn predecessors(func: &Function, n: usize) -> Vec<Vec<BlockId>> {
    let mut preds = vec![Vec::new(); n];
    for b in 0..n as u32 {
        if let Some(term) = func.block(b).term.as_ref() {
            for to in term_successors(term) {
                if (to as usize) < n {
                    preds[to as usize].push(b);
                }
            }
        }
    }
    preds
}

fn term_successors(term: &Term) -> Vec<BlockId> {
    match term {
        Term::Jump { target, .. } => vec![*target],
        Term::Branch {
            then_block,
            else_block,
            ..
        } => vec![*then_block, *else_block],
        Term::Return(_) | Term::Throw { .. } | Term::Unreachable => Vec::new(),
    }
}

/// The immediate dominator of every block, from the dominator sets (the closest
/// strict dominator — the one every other strict dominator dominates).
fn immediate_dominators(preds: &[Vec<BlockId>], n: usize) -> Vec<usize> {
    let entry = 0;
    let mut dom = vec![vec![true; n]; n];
    for (i, slot) in dom[entry].iter_mut().enumerate() {
        *slot = i == entry;
    }
    loop {
        let mut changed = false;
        for b in 0..n {
            if b == entry || preds[b].is_empty() {
                continue;
            }
            let mut next = vec![true; n];
            for (i, slot) in next.iter_mut().enumerate() {
                *slot = preds[b].iter().all(|&p| dom[p as usize][i]);
            }
            next[b] = true;
            if next != dom[b] {
                dom[b] = next;
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }
    let mut idom = vec![usize::MAX; n];
    idom[entry] = entry;
    for b in 0..n {
        if b == entry || preds[b].is_empty() {
            continue;
        }
        let strict: Vec<usize> = (0..n).filter(|&a| a != b && dom[b][a]).collect();
        // The immediate dominator is every other strict dominator's dominator.
        for &d in &strict {
            if strict.iter().all(|&o| o == d || dom[d][o]) {
                idom[b] = d;
                break;
            }
        }
    }
    idom
}

fn dominance_frontiers(preds: &[Vec<BlockId>], idom: &[usize], n: usize) -> Vec<Vec<BlockId>> {
    let mut df = vec![Vec::new(); n];
    for b in 0..n {
        if preds[b].len() < 2 {
            continue;
        }
        let stop = idom[b];
        for &p in &preds[b] {
            let mut runner = p as usize;
            let mut steps = 0;
            while runner != stop && steps <= n {
                df[runner].push(b as BlockId);
                runner = idom[runner];
                steps += 1;
            }
        }
    }
    df
}

fn dom_children(idom: &[usize], n: usize) -> Vec<Vec<BlockId>> {
    let mut children = vec![Vec::new(); n];
    for (b, &d) in idom.iter().enumerate() {
        if d != usize::MAX && d != b {
            children[d].push(b as BlockId);
        }
    }
    children
}

/// Append one argument to every edge `from -> to`.
fn append_edge_arg(func: &mut Function, from: BlockId, to: BlockId, v: ValueId) {
    match func.block_mut(from).term.as_mut() {
        Some(Term::Jump { target, args }) => {
            if *target == to {
                args.push(v);
            }
        }
        Some(Term::Branch {
            then_block,
            then_args,
            else_block,
            else_args,
            ..
        }) => {
            if *then_block == to {
                then_args.push(v);
            }
            if *else_block == to {
                else_args.push(v);
            }
        }
        _ => {}
    }
}

/// Set the `index`th argument on every `from -> to` edge.
fn set_edge_arg(func: &mut Function, from: BlockId, to: BlockId, index: usize, v: ValueId) {
    let set = |args: &mut Vec<ValueId>| {
        if index < args.len() {
            args[index] = v;
        }
    };
    match func.block_mut(from).term.as_mut() {
        Some(Term::Jump { target, args }) => {
            if *target == to {
                set(args);
            }
        }
        Some(Term::Branch {
            then_block,
            then_args,
            else_block,
            else_args,
            ..
        }) => {
            if *then_block == to {
                set(then_args);
            }
            if *else_block == to {
                set(else_args);
            }
        }
        _ => {}
    }
}

fn block_successors(term: Option<&Term>) -> Vec<BlockId> {
    match term {
        Some(Term::Jump { target, .. }) => vec![*target],
        Some(Term::Branch {
            then_block,
            else_block,
            ..
        }) => vec![*then_block, *else_block],
        _ => Vec::new(),
    }
}

fn join_slot_types(a: Type, b: Type) -> Option<Type> {
    if a == b {
        return Some(a);
    }
    match (a, b) {
        (Type::Int, Type::Number) | (Type::Number, Type::Int) | (Type::Number, Type::Number) => {
            Some(Type::Number)
        }
        _ => None,
    }
}

/// Whether the instruction may write a frame slot other than through an
/// explicit `FrameStore` (direct eval can touch the evaluated body's locals).
fn writes_locals_implicitly(inst: &Inst) -> bool {
    match inst.op {
        Op::CallEval => true,
        Op::CoreCallVector | Op::CoreTailCallVector => matches!(inst.imm, Imm::Int(n) if n != 0),
        _ => false,
    }
}

/// Natural loops, keyed by header, each as its full block set (including the
/// header).
fn natural_loops(func: &Function) -> Vec<(BlockId, HashSet<BlockId>)> {
    let n = func.block_count();
    let preds = predecessors(func, n);
    let idom = immediate_dominators(&preds, n);
    let dominates = |a: BlockId, b: BlockId| -> bool {
        let mut cur = b as usize;
        for _ in 0..=n {
            if cur == a as usize {
                return true;
            }
            let d = idom[cur];
            if d == cur || d == usize::MAX {
                return false;
            }
            cur = d;
        }
        false
    };
    let mut by_header: HashMap<BlockId, HashSet<BlockId>> = HashMap::new();
    for s in 0..n as BlockId {
        for t in block_successors(func.block(s).term.as_ref()) {
            if !dominates(t, s) {
                continue;
            }
            let nodes = by_header.entry(t).or_default();
            nodes.insert(t);
            let mut stack = vec![s];
            while let Some(x) = stack.pop() {
                if x == t {
                    continue;
                }
                if !nodes.insert(x) {
                    continue;
                }
                for &p in &preds[x as usize] {
                    if !nodes.contains(&p) {
                        stack.push(p);
                    }
                }
            }
        }
    }
    let mut loops: Vec<(BlockId, HashSet<BlockId>)> = by_header.into_iter().collect();
    loops.sort_by_key(|(_, nodes)| nodes.len());
    loops
}

/// The must-type of `slot`'s frame word on every outside predecessor of the
/// header, computed over the subgraph reachable from entry without entering the
/// loop. `None` when any such path cannot prove a numeric type.
fn loop_entry_type(
    func: &Function,
    slot: u32,
    in_loop: &HashSet<BlockId>,
    preds: &[Vec<BlockId>],
    header: BlockId,
    inside_type: Type,
) -> Option<Type> {
    let n = func.block_count();
    let entry = func.entry();
    if in_loop.contains(&entry) {
        return None;
    }
    // Reachable from entry without entering the loop.
    let mut reachable = vec![false; n];
    let mut stack = vec![entry];
    while let Some(b) = stack.pop() {
        if reachable[b as usize] {
            continue;
        }
        reachable[b as usize] = true;
        for t in block_successors(func.block(b).term.as_ref()) {
            if !in_loop.contains(&t) {
                stack.push(t);
            }
        }
    }
    let transfer = |b: BlockId, mut cur: Option<Type>| -> Option<Type> {
        for inst in &func.block(b).insts {
            if inst.op == Op::FrameStore && inst.imm == Imm::Slot(slot) {
                let ty = func.value_type(inst.args[0]);
                cur = if matches!(ty, Type::Number | Type::Int) {
                    Some(ty)
                } else {
                    None
                };
            } else if inst.op == Op::FrameLoad && inst.imm == Imm::Slot(slot) {
                // A load observes the slot but does not change it.
            } else if writes_locals_implicitly(inst) {
                cur = None;
            }
        }
        cur
    };
    let mut states: Vec<Option<Option<Type>>> = vec![None; n];
    states[entry as usize] = Some(transfer(entry, Some(Type::Undefined)));
    let mut stable = false;
    for _ in 0..(n * 4 + 8) {
        let prev = states.clone();
        for b in 0..n as BlockId {
            if !reachable[b as usize] || b == entry {
                continue;
            }
            let mut acc: Option<Option<Type>> = None;
            for &p in &preds[b as usize] {
                let p_state = if in_loop.contains(&p) {
                    Some(inside_type)
                } else if reachable[p as usize] {
                    prev[p as usize].unwrap_or_default()
                } else {
                    continue;
                };
                acc = Some(match (acc, p_state) {
                    (None, state) => state,
                    (Some(Some(a)), Some(b)) => join_slot_types(a, b),
                    _ => None,
                });
            }
            let in_type = acc.unwrap_or_default();
            states[b as usize] = Some(transfer(b, in_type));
        }
        if states == prev {
            stable = true;
            break;
        }
    }
    if !stable {
        return None;
    }
    let mut entry_type: Option<Type> = None;
    let mut saw_pred = false;
    for &p in &preds[header as usize] {
        if in_loop.contains(&p) {
            continue;
        }
        if !reachable[p as usize] {
            return None;
        }
        let ty = states[p as usize]??;
        if !matches!(ty, Type::Number | Type::Int) {
            return None;
        }
        saw_pred = true;
        entry_type = Some(match entry_type {
            None => ty,
            Some(t) => join_slot_types(t, ty)?,
        });
    }
    if !saw_pred {
        return None;
    }
    entry_type
}

fn frame_store_inst(slot: u32, value: ValueId) -> Inst {
    Inst {
        op: Op::FrameStore,
        args: vec![value],
        result: None,
        ty: Type::Never,
        effects: Effects::write(Heap::Slots),
        imm: Imm::Slot(slot),
        core_ip: u32::MAX,
    }
}

fn frame_load_inst(slot: u32, result: ValueId, ty: Type) -> Inst {
    Inst {
        op: Op::FrameLoad,
        args: Vec::new(),
        result: Some(result),
        ty,
        effects: Effects::read(Heap::Slots),
        imm: Imm::Slot(slot),
        core_ip: u32::MAX,
    }
}

/// Promote numeric loop-carried frame slots to loop-local SSA: a slot whose
/// stores inside a natural loop are all numeric and whose value on every loop
/// entry path is numeric becomes a block parameter of the loop header (with
/// entry loads and exit stores at the loop boundary). This lets a fast guarded
/// loop keep its accumulator in a register even when a sibling cold copy of the
/// loop stores a non-numeric value into the same slot.
pub fn run_loop_slots(func: &mut Function) -> bool {
    if !slots_unobserved_loop(func) {
        return false;
    }
    let mut changed = false;
    for _ in 0..64 {
        if !promote_one_loop_slot(func) {
            return changed;
        }
        changed = true;
    }
    changed
}

fn slots_unobserved_loop(func: &Function) -> bool {
    for b in 0..func.block_count() as u32 {
        for inst in &func.block(b).insts {
            if matches!(
                inst.op,
                Op::FunctionDecl | Op::ForOfBindLocal | Op::ForOfNextBindLocal
            ) {
                return false;
            }
        }
    }
    true
}

fn promote_one_loop_slot(func: &mut Function) -> bool {
    let loops = natural_loops(func);
    if loops.is_empty() {
        return false;
    }
    let n = func.block_count();
    let preds = predecessors(func, n);
    let idom = immediate_dominators(&preds, n);
    let children = dom_children(&idom, n);
    let df = dominance_frontiers(&preds, &idom, n);
    for (header, in_loop) in loops {
        if header == func.entry() {
            continue;
        }
        // A natural loop here must have the header as its only entry.
        let single_entry = in_loop
            .iter()
            .all(|&b| b == header || preds[b as usize].iter().all(|p| in_loop.contains(p)));
        if !single_entry {
            continue;
        }
        let mut slots: Vec<u32> = Vec::new();
        for &b in &in_loop {
            for inst in &func.block(b).insts {
                if inst.op == Op::FrameStore
                    && let Imm::Slot(slot) = inst.imm
                    && !slots.contains(&slot)
                {
                    slots.push(slot);
                }
            }
        }
        slots.sort_unstable();
        for slot in slots {
            if func.is_extern_slot(slot) {
                continue;
            }
            if try_promote_loop_slot(func, slot, header, &in_loop, &preds, &children, &df) {
                return true;
            }
        }
    }
    false
}

#[allow(clippy::too_many_arguments)]
fn try_promote_loop_slot(
    func: &mut Function,
    slot: u32,
    header: BlockId,
    in_loop: &HashSet<BlockId>,
    preds: &[Vec<BlockId>],
    children: &[Vec<BlockId>],
    df: &[Vec<BlockId>],
) -> bool {
    let mut inside_type: Option<Type> = None;
    let mut defs: HashSet<BlockId> = HashSet::new();
    let mut loads = 0usize;
    for &b in in_loop {
        for inst in &func.block(b).insts {
            if inst.op == Op::TdzCheck && inst.imm == Imm::Slot(slot) {
                return false;
            }
            if matches!(
                inst.op,
                Op::CoreEnterTry | Op::CoreExitTry | Op::CoreFinallyEnd | Op::CallEval
            ) {
                return false;
            }
            if matches!(inst.op, Op::CoreCallVector | Op::CoreTailCallVector)
                && matches!(inst.imm, Imm::Int(n) if n != 0)
            {
                return false;
            }
            if inst.op == Op::DeoptStore && inst.imm == Imm::Slot(slot) {
                return false;
            }
            if inst.op == Op::FrameLoad && inst.imm == Imm::Slot(slot) {
                loads += 1;
            }
            if inst.op == Op::FrameStore && inst.imm == Imm::Slot(slot) {
                let ty = func.value_type(inst.args[0]);
                if !matches!(ty, Type::Number | Type::Int) {
                    return false;
                }
                inside_type = Some(match inside_type {
                    None => ty,
                    Some(t) => match join_slot_types(t, ty) {
                        Some(j) => j,
                        None => return false,
                    },
                });
                defs.insert(b);
            }
        }
    }
    let Some(inside_type) = inside_type else {
        return false;
    };
    if loads == 0 {
        return false;
    }
    // Frozen predecessors for the checks/flow; edge blocks are added only after
    // every check passes.
    let preds_snapshot: Vec<Vec<BlockId>> = preds.to_vec();
    let Some(entry_type) =
        loop_entry_type(func, slot, in_loop, &preds_snapshot, header, inside_type)
    else {
        return false;
    };
    let final_type = match join_slot_types(entry_type, inside_type) {
        Some(t) => t,
        None => return false,
    };
    if !matches!(final_type, Type::Number | Type::Int) {
        return false;
    }

    // Phi blocks: the header plus the iterated dominance frontier of the defs
    // inside the loop.
    let mut phi_blocks: HashSet<BlockId> = defs.clone();
    phi_blocks.insert(header);
    let mut phi_work: Vec<BlockId> = defs.into_iter().collect();
    while let Some(x) = phi_work.pop() {
        for &y in &df[x as usize] {
            if in_loop.contains(&y) && phi_blocks.insert(y) {
                phi_work.push(y);
            }
        }
    }
    let mut phi_param: HashMap<BlockId, ValueId> = HashMap::new();
    let mut phi_index: HashMap<BlockId, usize> = HashMap::new();
    for &m in &phi_blocks {
        let idx = func.block(m).params.len();
        let p = func.push_value(final_type);
        func.block_mut(m).params.push(p);
        phi_param.insert(m, p);
        phi_index.insert(m, idx);
    }
    let mut phi_sorted: Vec<BlockId> = phi_blocks.iter().copied().collect();
    phi_sorted.sort_unstable();
    for &m in &phi_sorted {
        for &p in &preds_snapshot[m as usize] {
            let placeholder = func.push_value(Type::Unknown);
            append_edge_arg(func, p, m, placeholder);
        }
    }
    // Seed the header parameter from the frame on every outside entry edge.
    for &p in &preds_snapshot[header as usize] {
        if in_loop.contains(&p) {
            continue;
        }
        let load = func.push_value(final_type);
        func.block_mut(p)
            .insts
            .push(frame_load_inst(slot, load, final_type));
        let idx = phi_index[&header];
        set_edge_arg(func, p, header, idx, load);
    }
    // Rename the slot loads/stores inside the loop to SSA values.
    let mut stack: Vec<ValueId> = Vec::new();
    let mut repl: HashMap<ValueId, ValueId> = HashMap::new();
    rename_loop_block(
        func, header, slot, in_loop, &phi_param, &phi_index, children, &mut stack, &mut repl,
    );
    // Apply the load replacements everywhere and assert no slot access remains
    // inside the loop (the rename visited every loop block dominated by the
    // header).
    for b in 0..func.block_count() as u32 {
        for inst in &mut func.block_mut(b).insts {
            for a in &mut inst.args {
                *a = resolve(&repl, *a);
            }
        }
        match func.block_mut(b).term.as_mut() {
            Some(Term::Jump { args, .. }) => {
                for a in args.iter_mut() {
                    *a = resolve(&repl, *a);
                }
            }
            Some(Term::Branch {
                cond,
                then_args,
                else_args,
                ..
            }) => {
                *cond = resolve(&repl, *cond);
                for a in then_args.iter_mut().chain(else_args) {
                    *a = resolve(&repl, *a);
                }
            }
            Some(Term::Return(Some(v)) | Term::Throw { value: v, .. }) => *v = resolve(&repl, *v),
            _ => {}
        }
    }
    // Normalize each new phi's type from its incoming edge values.
    for &m in &phi_sorted {
        let idx = phi_index[&m];
        let mut ty = Type::Never;
        for p in 0..func.block_count() as u32 {
            if let Some(v) = edge_arg_of(func, p, m, idx) {
                ty = ty.join(func.value_type(v));
            }
        }
        if ty != Type::Never {
            func.set_value_type(func.block(m).params[idx], ty);
        }
    }
    true
}

fn edge_arg_of(func: &Function, from: BlockId, to: BlockId, index: usize) -> Option<ValueId> {
    match func.block(from).term.as_ref()? {
        Term::Jump { target, args } if *target == to => args.get(index).copied(),
        Term::Branch {
            then_block,
            then_args,
            else_block,
            else_args,
            ..
        } => {
            if *then_block == to {
                then_args.get(index).copied()
            } else if *else_block == to {
                else_args.get(index).copied()
            } else {
                None
            }
        }
        _ => None,
    }
}

fn deopt_store_inst(slot: u32, value: ValueId) -> Inst {
    Inst {
        op: Op::DeoptStore,
        args: vec![value],
        result: None,
        ty: Type::Never,
        effects: Effects::write(Heap::Slots),
        imm: Imm::Slot(slot),
        core_ip: u32::MAX,
    }
}

fn make_exit_edge(func: &mut Function, target: BlockId, slot: u32, live: ValueId) -> BlockId {
    let types: Vec<Type> = func
        .block(target)
        .params
        .iter()
        .map(|p| func.value_type(*p))
        .collect();
    let e = func.push_block();
    let mut params = Vec::with_capacity(types.len());
    for ty in types {
        let p = func.push_value(ty);
        func.block_mut(e).params.push(p);
        params.push(p);
    }
    func.block_mut(e).insts.push(frame_store_inst(slot, live));
    func.block_mut(e).term = Some(Term::Jump {
        target,
        args: params,
    });
    e
}

#[allow(clippy::too_many_arguments)]
fn rename_loop_block(
    func: &mut Function,
    b: BlockId,
    slot: u32,
    in_loop: &HashSet<BlockId>,
    phi_param: &HashMap<BlockId, ValueId>,
    phi_index: &HashMap<BlockId, usize>,
    children: &[Vec<BlockId>],
    stack: &mut Vec<ValueId>,
    repl: &mut HashMap<ValueId, ValueId>,
) {
    let saved = stack.len();
    if let Some(&p) = phi_param.get(&b) {
        stack.push(p);
    }
    let old_insts = std::mem::take(&mut func.block_mut(b).insts);
    let mut new_insts = Vec::with_capacity(old_insts.len() + 1);
    for mut inst in old_insts {
        if inst.op == Op::FrameLoad && inst.imm == Imm::Slot(slot) {
            let res = inst.result.expect("a frame load has a result");
            let cur = *stack.last().expect("loop header phi seeds the rename");
            repl.insert(res, cur);
            continue;
        }
        if inst.op == Op::FrameStore && inst.imm == Imm::Slot(slot) {
            let arg = resolve(repl, inst.args[0]);
            stack.push(arg);
            continue;
        }
        if matches!(
            inst.op,
            Op::Check | Op::GuardType | Op::GuardCallee | Op::CoreSuspend
        ) {
            let cur = resolve(
                repl,
                *stack.last().expect("loop header phi seeds the rename"),
            );
            new_insts.push(deopt_store_inst(slot, cur));
        }
        for a in &mut inst.args {
            *a = resolve(repl, *a);
        }
        new_insts.push(inst);
    }
    let live = resolve(
        repl,
        *stack.last().expect("loop header phi seeds the rename"),
    );
    let mut new_term = func.block(b).term.clone().expect("block has a terminator");
    match &mut new_term {
        Term::Jump { target, args } => {
            if in_loop.contains(target) {
                if let Some(&idx) = phi_index.get(target) {
                    args[idx] = live;
                }
            } else {
                new_insts.push(frame_store_inst(slot, live));
            }
        }
        Term::Branch {
            cond,
            then_block,
            then_args,
            else_block,
            else_args,
        } => {
            *cond = resolve(repl, *cond);
            for a in then_args.iter_mut().chain(else_args.iter_mut()) {
                *a = resolve(repl, *a);
            }
            let then_in = in_loop.contains(then_block);
            let else_in = in_loop.contains(else_block);
            if then_in && let Some(&idx) = phi_index.get(then_block) {
                then_args[idx] = live;
            }
            if else_in && let Some(&idx) = phi_index.get(else_block) {
                else_args[idx] = live;
            }
            match (then_in, else_in) {
                (true, true) => {}
                (false, false) => new_insts.push(frame_store_inst(slot, live)),
                (false, true) => {
                    let tb = *then_block;
                    let targs = std::mem::take(then_args);
                    let e = make_exit_edge(func, tb, slot, live);
                    *then_block = e;
                    *then_args = targs;
                }
                (true, false) => {
                    let eb = *else_block;
                    let eargs = std::mem::take(else_args);
                    let e = make_exit_edge(func, eb, slot, live);
                    *else_block = e;
                    *else_args = eargs;
                }
            }
        }
        Term::Return(_) | Term::Throw { .. } | Term::Unreachable => {}
    }
    func.block_mut(b).insts = new_insts;
    func.block_mut(b).term = Some(new_term);
    for &c in &children[b as usize] {
        if in_loop.contains(&c) {
            rename_loop_block(
                func, c, slot, in_loop, phi_param, phi_index, children, stack, repl,
            );
        }
    }
    stack.truncate(saved);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::opt::builder::Builder;
    use crate::opt::ir::{Effects, Heap};
    use crate::opt::verify::verify;

    fn store(b: &mut Builder<'_>, block: BlockId, slot: u32, v: ValueId) {
        b.emit_void(
            block,
            Op::FrameStore,
            &[v],
            Effects::write(Heap::Slots),
            Imm::Slot(slot),
        );
    }

    fn load(b: &mut Builder<'_>, block: BlockId, slot: u32) -> ValueId {
        b.emit(
            block,
            Op::FrameLoad,
            &[],
            Type::Unknown,
            Effects::read(Heap::Slots),
            Imm::Slot(slot),
        )
    }

    fn has_slot_access(func: &Function, slot: u32) -> bool {
        (0..func.block_count() as u32).any(|b| {
            func.block(b)
                .insts
                .iter()
                .any(|i| matches!(i.op, Op::FrameLoad | Op::FrameStore) && i.imm == Imm::Slot(slot))
        })
    }

    #[test]
    fn promotes_a_straight_line_local() {
        // `var t = 7; return t;` — the load reads the stored constant, so the
        // slot access disappears and the return reads the constant directly.
        let mut func = Function::new();
        let e = func.entry();
        let seven;
        {
            let mut b = Builder::new(&mut func);
            seven = b.emit(
                e,
                Op::Const,
                &[],
                Type::Number,
                Effects::pure(),
                Imm::Float(7.0),
            );
            store(&mut b, e, 2, seven);
            let t = load(&mut b, e, 2);
            b.term(e, Term::Return(Some(t)));
        }
        assert!(run(&mut func));
        assert_eq!(verify(&func), Ok(()));
        assert!(!has_slot_access(&func, 2));
        match func.block(e).term.as_ref() {
            Some(Term::Return(Some(v))) => assert_eq!(*v, seven),
            other => panic!("unexpected terminator {other:?}"),
        }
    }

    #[test]
    fn leaves_a_load_that_precedes_any_store() {
        // `var t; return t;` — the load can observe `undefined`, which the IR
        // cannot materialize, so the slot stays a frame slot.
        let mut func = Function::new();
        let e = func.entry();
        {
            let mut b = Builder::new(&mut func);
            let t = load(&mut b, e, 2);
            b.term(e, Term::Return(Some(t)));
        }
        assert!(!run(&mut func));
        assert!(has_slot_access(&func, 2));
    }

    #[test]
    fn promotes_a_branchy_local_with_a_phi() {
        // `var t; if (c) { t = 1; } else { t = 2; } return t;` — the merge
        // carries the joined value through a block parameter.
        let mut func = Function::new();
        let e = func.entry();
        let join;
        {
            let mut b = Builder::new(&mut func);
            let cond = b.emit(
                e,
                Op::Const,
                &[],
                Type::Bool,
                Effects::pure(),
                Imm::Bool(true),
            );
            let then = b.block();
            let els = b.block();
            join = b.block();
            b.term(
                e,
                Term::Branch {
                    cond,
                    then_block: then,
                    then_args: vec![],
                    else_block: els,
                    else_args: vec![],
                },
            );
            let one = b.emit(
                then,
                Op::Const,
                &[],
                Type::Number,
                Effects::pure(),
                Imm::Float(1.0),
            );
            store(&mut b, then, 2, one);
            b.term(
                then,
                Term::Jump {
                    target: join,
                    args: vec![],
                },
            );
            let two = b.emit(
                els,
                Op::Const,
                &[],
                Type::Number,
                Effects::pure(),
                Imm::Float(2.0),
            );
            store(&mut b, els, 2, two);
            b.term(
                els,
                Term::Jump {
                    target: join,
                    args: vec![],
                },
            );
            let t = load(&mut b, join, 2);
            b.term(join, Term::Return(Some(t)));
        }
        assert!(run(&mut func));
        assert_eq!(verify(&func), Ok(()));
        assert!(!has_slot_access(&func, 2));
        let phi = *func.block(join).params.first().expect("a phi at the join");
        match func.block(join).term.as_ref() {
            Some(Term::Return(Some(v))) => assert_eq!(*v, phi, "the join returns the phi"),
            other => panic!("unexpected terminator {other:?}"),
        }
    }

    #[test]
    fn a_callee_slot_read_before_its_store_promotes_with_undefined() {
        // `var t; if (c) t = 1; return t;` — the else path never stores, so the
        // slot's frame word is still the initial `undefined`. A splice callee's
        // frame is built by the caller with that value, so `run_for_callee`
        // seeds the rename instead of refusing the slot.
        let mut func = Function::new();
        let e = func.entry();
        let join;
        {
            let mut b = Builder::new(&mut func);
            let cond = b.emit(
                e,
                Op::Const,
                &[],
                Type::Bool,
                Effects::pure(),
                Imm::Bool(true),
            );
            let then = b.block();
            let els = b.block();
            join = b.block();
            b.term(
                e,
                Term::Branch {
                    cond,
                    then_block: then,
                    then_args: vec![],
                    else_block: els,
                    else_args: vec![],
                },
            );
            let one = b.emit(
                then,
                Op::Const,
                &[],
                Type::Number,
                Effects::pure(),
                Imm::Float(1.0),
            );
            store(&mut b, then, 2, one);
            b.term(
                then,
                Term::Jump {
                    target: join,
                    args: vec![],
                },
            );
            b.term(
                els,
                Term::Jump {
                    target: join,
                    args: vec![],
                },
            );
            let t = load(&mut b, join, 2);
            b.term(join, Term::Return(Some(t)));
        }
        // The pre-seeding behaviour refuses the slot (the store does not reach
        // every load).
        let mut strict = func.clone();
        assert!(!run(&mut strict));
        assert!(has_slot_access(&strict, 2));
        // A callee's slot starts `undefined`, so the promotion is exact.
        assert!(run_for_callee(&mut func, 0, None));
        assert_eq!(verify(&func), Ok(()));
        assert!(!has_slot_access(&func, 2));
        let phi = *func.block(join).params.first().expect("a phi at the join");
        // One incoming edge carries the stored constant, the other the seeded
        // `undefined`.
        let mut undefined_args = 0;
        for p in 0..func.block_count() as u32 {
            if let Some(Term::Jump { target, args }) = func.block(p).term.as_ref()
                && *target == join
            {
                let arg = args[0];
                // The seeded `undefined` is a `Const` in the entry block, which
                // dominates the edge; match it by value id across every block.
                let def = (0..func.block_count() as u32).find_map(|b| {
                    func.block(b)
                        .insts
                        .iter()
                        .find(|i| i.result == Some(arg))
                        .cloned()
                });
                if let Some(def) = def
                    && def.imm == Imm::U64(crux::Value::Undefined.bits())
                {
                    undefined_args += 1;
                }
            }
        }
        assert_eq!(undefined_args, 1, "the unassigned edge carries undefined");
        match func.block(join).term.as_ref() {
            Some(Term::Return(Some(v))) => assert_eq!(*v, phi, "the join returns the phi"),
            other => panic!("unexpected terminator {other:?}"),
        }
    }

    #[test]
    fn promotes_a_loop_carried_local() {
        // `var i = 0; while (i < n) { i = i + 1; } return i;` — the loop header
        // merges the initial value and the incremented one through a phi. The
        // body must read the phi, not the entry value (a dominator-tree bug put
        // the body under the entry instead of the header, which `verify` cannot
        // see).
        let mut func = Function::new();
        let e = func.entry();
        let header;
        let body;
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
            store(&mut b, e, 2, zero);
            header = b.block();
            body = b.block();
            let exit = b.block();
            b.term(
                e,
                Term::Jump {
                    target: header,
                    args: vec![],
                },
            );
            let i = load(&mut b, header, 2);
            let bound = b.emit(
                header,
                Op::Const,
                &[],
                Type::Number,
                Effects::pure(),
                Imm::Float(10.0),
            );
            let cond = b.emit(
                header,
                Op::Lt,
                &[i, bound],
                Type::Bool,
                Effects::call(),
                Imm::None,
            );
            b.term(
                header,
                Term::Branch {
                    cond,
                    then_block: body,
                    then_args: vec![],
                    else_block: exit,
                    else_args: vec![],
                },
            );
            let j = load(&mut b, body, 2);
            let one = b.emit(
                body,
                Op::Const,
                &[],
                Type::Number,
                Effects::pure(),
                Imm::Float(1.0),
            );
            let inc = b.emit(
                body,
                Op::Add,
                &[j, one],
                Type::Number,
                Effects::call(),
                Imm::None,
            );
            store(&mut b, body, 2, inc);
            b.term(
                body,
                Term::Jump {
                    target: header,
                    args: vec![],
                },
            );
            let out = load(&mut b, exit, 2);
            b.term(exit, Term::Return(Some(out)));
        }
        assert!(run(&mut func));
        assert_eq!(verify(&func), Ok(()));
        assert!(!has_slot_access(&func, 2));
        let phi = *func
            .block(header)
            .params
            .first()
            .expect("a phi at the header");
        let add = func
            .block(body)
            .insts
            .iter()
            .find(|i| i.op == Op::Add)
            .expect("the body's increment");
        assert_eq!(
            add.args[0], phi,
            "the body reads the loop phi, not the entry value"
        );
    }

    #[test]
    fn leaves_a_tdz_slot_alone() {
        // A `let`/`const` slot carries a `TdzCheck`; the check has no promotion.
        let mut func = Function::new();
        let e = func.entry();
        {
            let mut b = Builder::new(&mut func);
            let v = b.emit(
                e,
                Op::Const,
                &[],
                Type::Number,
                Effects::pure(),
                Imm::Float(3.0),
            );
            b.emit_void(
                e,
                Op::TdzCheck,
                &[],
                Effects::read(Heap::Slots),
                Imm::Slot(2),
            );
            store(&mut b, e, 2, v);
            let t = load(&mut b, e, 2);
            b.term(e, Term::Return(Some(t)));
        }
        assert!(!run(&mut func));
        assert!(has_slot_access(&func, 2));
    }

    #[test]
    fn promotes_nothing_without_a_store() {
        let mut func = Function::new();
        let e = func.entry();
        {
            let mut b = Builder::new(&mut func);
            let t = load(&mut b, e, 2);
            b.term(e, Term::Return(Some(t)));
        }
        assert!(!run(&mut func));
    }

    #[test]
    fn promotes_outer_counter_and_accumulator_across_a_nested_loop() {
        // `i = 0; acc = 0; while (i < 10) { j = 0; while (j < 10) { j = j + 1; }
        //  acc = acc + 1; i = i + 1; } return acc;`
        // The inner loop stores neither `i` nor `acc`, so a least-fixpoint
        // must-analysis stalls on the inner header/latch cycle and refuses the
        // outer slots; the greatest fixpoint keeps them store-reached.
        let mut func = Function::new();
        let e = func.entry();
        let outer_h;
        let outer_body;
        let inner_h;
        let inner_body;
        let outer_latch;
        let outer_exit;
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
            store(&mut b, e, 2, zero);
            store(&mut b, e, 3, zero);

            outer_h = b.block();
            outer_body = b.block();
            inner_h = b.block();
            inner_body = b.block();
            outer_latch = b.block();
            outer_exit = b.block();
            b.term(
                e,
                Term::Jump {
                    target: outer_h,
                    args: vec![],
                },
            );

            // outer header: while (i < 10)
            let i = load(&mut b, outer_h, 2);
            let ten = b.emit(
                outer_h,
                Op::Const,
                &[],
                Type::Number,
                Effects::pure(),
                Imm::Float(10.0),
            );
            let cond = b.emit(
                outer_h,
                Op::Lt,
                &[i, ten],
                Type::Bool,
                Effects::call(),
                Imm::None,
            );
            b.term(
                outer_h,
                Term::Branch {
                    cond,
                    then_block: outer_body,
                    then_args: vec![],
                    else_block: outer_exit,
                    else_args: vec![],
                },
            );

            // outer body: j = 0; enter the inner loop
            let jzero = b.emit(
                outer_body,
                Op::Const,
                &[],
                Type::Number,
                Effects::pure(),
                Imm::Float(0.0),
            );
            store(&mut b, outer_body, 4, jzero);
            b.term(
                outer_body,
                Term::Jump {
                    target: inner_h,
                    args: vec![],
                },
            );

            // inner header: while (j < 10)
            let j = load(&mut b, inner_h, 4);
            let ten2 = b.emit(
                inner_h,
                Op::Const,
                &[],
                Type::Number,
                Effects::pure(),
                Imm::Float(10.0),
            );
            let cond2 = b.emit(
                inner_h,
                Op::Lt,
                &[j, ten2],
                Type::Bool,
                Effects::call(),
                Imm::None,
            );
            b.term(
                inner_h,
                Term::Branch {
                    cond: cond2,
                    then_block: inner_body,
                    then_args: vec![],
                    else_block: outer_latch,
                    else_args: vec![],
                },
            );

            // inner body: j = j + 1
            let jj = load(&mut b, inner_body, 4);
            let one = b.emit(
                inner_body,
                Op::Const,
                &[],
                Type::Number,
                Effects::pure(),
                Imm::Float(1.0),
            );
            let jnext = b.emit(
                inner_body,
                Op::Add,
                &[jj, one],
                Type::Number,
                Effects::call(),
                Imm::None,
            );
            store(&mut b, inner_body, 4, jnext);
            b.term(
                inner_body,
                Term::Jump {
                    target: inner_h,
                    args: vec![],
                },
            );

            // outer latch: acc = acc + 1; i = i + 1
            let acc = load(&mut b, outer_latch, 3);
            let one2 = b.emit(
                outer_latch,
                Op::Const,
                &[],
                Type::Number,
                Effects::pure(),
                Imm::Float(1.0),
            );
            let acc_next = b.emit(
                outer_latch,
                Op::Add,
                &[acc, one2],
                Type::Number,
                Effects::call(),
                Imm::None,
            );
            store(&mut b, outer_latch, 3, acc_next);
            let ii = load(&mut b, outer_latch, 2);
            let one3 = b.emit(
                outer_latch,
                Op::Const,
                &[],
                Type::Number,
                Effects::pure(),
                Imm::Float(1.0),
            );
            let i_next = b.emit(
                outer_latch,
                Op::Add,
                &[ii, one3],
                Type::Number,
                Effects::call(),
                Imm::None,
            );
            store(&mut b, outer_latch, 2, i_next);
            b.term(
                outer_latch,
                Term::Jump {
                    target: outer_h,
                    args: vec![],
                },
            );

            // outer exit
            let out = load(&mut b, outer_exit, 3);
            b.term(outer_exit, Term::Return(Some(out)));
        }
        assert!(run(&mut func));
        assert_eq!(verify(&func), Ok(()));
        assert!(!has_slot_access(&func, 2), "outer counter promotes");
        assert!(!has_slot_access(&func, 3), "accumulator promotes");
        assert!(!has_slot_access(&func, 4), "inner counter promotes");
        assert_eq!(
            func.block(outer_h).params.len(),
            2,
            "the outer counter and accumulator each get a loop-carried phi"
        );
    }

    #[test]
    fn promotes_a_slot_flushed_only_in_a_guard_deopt_store() {
        // The promoted slot's materialization is attached to the guard as an
        // `Op::DeoptStore`, not a hot-path `FrameStore`, and multiple slots
        // flushed at one guard keep their values and order.
        let mut func = Function::new();
        let e = func.entry();
        let seven;
        let eight;
        {
            let mut b = Builder::new(&mut func);
            seven = b.emit(
                e,
                Op::Const,
                &[],
                Type::Number,
                Effects::pure(),
                Imm::Float(7.0),
            );
            eight = b.emit(
                e,
                Op::Const,
                &[],
                Type::Number,
                Effects::pure(),
                Imm::Float(8.0),
            );
            store(&mut b, e, 2, seven);
            store(&mut b, e, 3, eight);
            let gv = b.emit(
                e,
                Op::Const,
                &[],
                Type::Unknown,
                Effects::pure(),
                Imm::Float(1.0),
            );
            b.emit(
                e,
                Op::GuardType,
                &[gv, gv],
                Type::Number,
                Effects::pure(),
                Imm::Int(0),
            );
            let a = load(&mut b, e, 2);
            let bb = load(&mut b, e, 3);
            let sum = b.emit(
                e,
                Op::Add,
                &[a, bb],
                Type::Number,
                Effects::call(),
                Imm::None,
            );
            b.term(e, Term::Return(Some(sum)));
        }
        assert!(run(&mut func));
        assert_eq!(verify(&func), Ok(()));
        assert!(!has_slot_access(&func, 2));
        assert!(!has_slot_access(&func, 3));
        let insts = &func.block(e).insts;
        let guard = insts
            .iter()
            .position(|i| i.op == Op::GuardType)
            .expect("the guard");
        let flushes: Vec<_> = insts
            .iter()
            .enumerate()
            .filter(|(_, i)| i.op == Op::DeoptStore)
            .collect();
        assert_eq!(flushes.len(), 2, "one deopt store per promoted slot");
        for (at, flush) in flushes {
            assert!(at < guard, "the deopt store sits before its guard");
            match &flush.imm {
                Imm::Slot(2) => assert_eq!(flush.args, vec![seven]),
                Imm::Slot(3) => assert_eq!(flush.args, vec![eight]),
                other => panic!("unexpected flush slot {other:?}"),
            }
        }
    }

    #[test]
    fn a_promoted_loop_slot_adds_no_hot_path_flushes_or_canons() {
        // A numeric loop counter with a guard inside the loop: after the full
        // pipeline the cycle has no `FrameStore` and no hot-path `Canon`, while
        // the guard still carries the deopt-only slot materialization.
        let mut func = Function::new();
        let e = func.entry();
        let header;
        let body;
        let exit;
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
            store(&mut b, e, 2, zero);
            header = b.block();
            body = b.block();
            exit = b.block();
            b.term(
                e,
                Term::Jump {
                    target: header,
                    args: vec![],
                },
            );
            let i = load(&mut b, header, 2);
            let bound = b.emit(
                header,
                Op::Const,
                &[],
                Type::Number,
                Effects::pure(),
                Imm::Float(10.0),
            );
            let cond = b.emit(
                header,
                Op::Lt,
                &[i, bound],
                Type::Bool,
                Effects::call(),
                Imm::None,
            );
            b.term(
                header,
                Term::Branch {
                    cond,
                    then_block: body,
                    then_args: vec![],
                    else_block: exit,
                    else_args: vec![],
                },
            );
            let j = load(&mut b, body, 2);
            let one = b.emit(
                body,
                Op::Const,
                &[],
                Type::Number,
                Effects::pure(),
                Imm::Float(1.0),
            );
            let inc = b.emit(
                body,
                Op::Add,
                &[j, one],
                Type::Number,
                Effects::call(),
                Imm::None,
            );
            store(&mut b, body, 2, inc);
            let gv = b.emit(
                body,
                Op::Const,
                &[],
                Type::Unknown,
                Effects::pure(),
                Imm::Float(1.0),
            );
            let guarded = b.emit(
                body,
                Op::GuardType,
                &[gv, gv],
                Type::Number,
                Effects::pure(),
                Imm::Int(0),
            );
            // A type-sensitive consumer keeps the guard through `guard::run`.
            let _keep = b.emit(
                body,
                Op::Add,
                &[guarded, guarded],
                Type::Number,
                Effects::call(),
                Imm::None,
            );
            b.term(
                body,
                Term::Jump {
                    target: header,
                    args: vec![],
                },
            );
            let out = load(&mut b, exit, 2);
            b.term(exit, Term::Return(Some(out)));
        }
        assert!(crate::opt::pass::run(
            &mut func,
            None,
            &[],
            &mut |_: u64| None
        ));
        assert_eq!(verify(&func), Ok(()));
        assert!(!has_slot_access(&func, 2));
        assert!(
            (0..func.block_count() as u32).any(|b| {
                func.block(b)
                    .insts
                    .iter()
                    .any(|i| i.op == Op::DeoptStore && i.imm == Imm::Slot(2))
            }),
            "the guard still carries the deopt-only flush"
        );
        let census = crate::opt::census::count(&func);
        assert_eq!(census.looped.frame_stores, 0, "no hot-path frame store");
        assert_eq!(census.looped.canon, 0, "no hot-path canon");
        assert_eq!(
            census.looped.uncovered, 0,
            "the raw deopt value is not a hot-path boundary"
        );
    }

    #[test]
    fn leaves_a_conditionally_stored_slot_unpromoted() {
        // `var t; if (c) t = 1; return t;` — the else path reaches the load with
        // no prior store, so the must-assignment analysis must not promote.
        let mut func = Function::new();
        let e = func.entry();
        let join;
        {
            let mut b = Builder::new(&mut func);
            let cond = b.emit(
                e,
                Op::Const,
                &[],
                Type::Bool,
                Effects::pure(),
                Imm::Bool(true),
            );
            let then = b.block();
            let els = b.block();
            join = b.block();
            b.term(
                e,
                Term::Branch {
                    cond,
                    then_block: then,
                    then_args: vec![],
                    else_block: els,
                    else_args: vec![],
                },
            );
            let one = b.emit(
                then,
                Op::Const,
                &[],
                Type::Number,
                Effects::pure(),
                Imm::Float(1.0),
            );
            store(&mut b, then, 2, one);
            b.term(
                then,
                Term::Jump {
                    target: join,
                    args: vec![],
                },
            );
            b.term(
                els,
                Term::Jump {
                    target: join,
                    args: vec![],
                },
            );
            let t = load(&mut b, join, 2);
            b.term(join, Term::Return(Some(t)));
        }
        assert!(!run(&mut func));
        assert!(has_slot_access(&func, 2));
    }
}
