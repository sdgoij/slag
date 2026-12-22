//! Trial inlining over the SSA IR (`.notes/archive/perf/optimizing-tier-impl.md` I5c-2c).
//!
//! At a monomorphic call site, replace the call with the callee's IR — the same
//! exact `lift`, cloned into the caller. This cut handles only a call that is its
//! block's **last instruction** (so the call's result is used only by the
//! terminator or by blocks it dominates, and no block split is needed) and a
//! callee whose slots are all **inputs** (params and `this`, bound to the call's
//! operands) — a callee that writes a `var` still needs mem2reg (I5c-2c-iii-b)
//! and recursion is I5c-2c-iv.
//!
//! The site map and the resolver are injected, so the pass is agent-free and
//! testable. The pipeline re-verifies after the pass and bails to the per-step
//! path on a violation, so a splice bug is a refusal, never a wrong program.

use std::rc::Rc;

use crate::opt::ir::{BlockId, Effects, Function, Imm, Inst, Op, Term, Type, ValueId};

/// A monomorphic call site's inline target: the callee's function id (the
/// resolver's key), its box (the `Op::CalleeEq` constant), and the observed call
/// count at the site — the weight the refusal census reports.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InlineSite {
    pub callee_id: u64,
    pub callee_box: u64,
    pub hits: u32,
}

/// A resolved callee: its lifted IR (its `var` slots promoted by
/// `pass/mem2reg.rs`) and the input frame layout (`ScopeInfo`) the splice binds.
#[derive(Clone)]
pub struct Callee {
    pub ir: Rc<Function>,
    /// The parameter count; params occupy slots `0..arity` in source order.
    pub arity: usize,
    /// The frame slot holding the call's receiver, if the body reads `this`.
    pub this_slot: Option<usize>,
    /// Whether every identifier the body reads resolves at the *global*
    /// environment from its own `[[Environment]]` (a compile-time walk of the
    /// callee's chain). True is what lets the splice re-lower the callee's
    /// `IdentLoad`s as env-independent global reads.
    pub globals_unshadowed: bool,
    /// The callee's own monomorphic call sites, indexed by its step index, so the
    /// splice can recurse into the callee's calls (I5c-2c-iv).
    pub sites: Rc<Vec<Option<InlineSite>>>,
    /// The callee body's step count, the inline budget's unit.
    pub steps: usize,
}

/// The monomorphic call sites of `body`, indexed by step. Two sources, because a
/// body can reach this point without ever having run interpreted:
///
/// - the interpreter's probe store (`SLAG_FEEDBACK`/the armed inliner), for a
///   body that tiered up on the work gate;
/// - the certified lane's per-step record (`CompiledBody::spec`), for a body
///   compiled at its first consult — it never ran interpreted, so only the lane
///   has seen its call sites. This is the source the re-specializing rebuild
///   reads.
///
/// Reads plain counters and a `Value` — no agent — so it is called from
/// `JitEngine::compile` before the resolver exists.
#[must_use]
pub fn sites_from_feedback(body: &runtime::ir::CompiledBody) -> Vec<Option<InlineSite>> {
    let mut sites = vec![None; body.steps.len()];
    let mut calls = 0usize;
    let mut with_callee = 0usize;
    if let Ok(feedback) = body.feedback.try_borrow()
        && let Some(store) = feedback.as_ref()
    {
        for (ip, site) in sites.iter_mut().enumerate() {
            let Some(runtime::feedback::SiteRecord::Call(call)) = store.site(ip) else {
                continue;
            };
            calls += 1;
            if call.first_callee_id() == 0 {
                continue;
            }
            with_callee += 1;
            if call.state() == runtime::feedback::IcState::Specialized {
                *site = Some(InlineSite {
                    callee_id: call.first_callee_id(),
                    callee_box: call.first_callee_box(),
                    hits: call.hits().min(u64::from(u32::MAX)) as u32,
                });
            }
        }
    }
    // The lane's record fills only the steps the interpreter never saw.
    if let Ok(spec) = body.spec.try_borrow()
        && let Some(cells) = spec.as_ref()
    {
        for (ip, cell) in cells.iter().enumerate() {
            if sites[ip].is_some()
                || cell.state != runtime::feedback::SpecState::Monomorphic
                || cell.callee.bits() == 0
            {
                continue;
            }
            let Some(function) = cell.callee.as_function() else {
                continue;
            };
            let id = function.id();
            if id == 0 {
                continue;
            }
            sites[ip] = Some(InlineSite {
                callee_id: id,
                callee_box: cell.callee.bits(),
                hits: cell.hits,
            });
        }
    }
    runtime::diag!(
        Inline,
        "site {}: {} steps, {calls} call records, {with_callee} with a callee id",
        body.body_site,
        body.steps.len()
    );
    sites
}

/// The default total step budget for one top-level splice (its recursive
/// expansion): a bound on code growth and on self-recursion. `SLAG_INLINE_BUDGET`
/// overrides it.
const DEFAULT_INLINE_BUDGET: usize = 256;

/// The total callee steps one caller's resolver may lift while looking for
/// spliceable sites. The splice budget above bounds the *spliced* code, but the
/// resolver lifts (and walks) a callee before the splice budget is consulted;
/// an Emscripten-shaped caller with hundreds of large callees spent seconds
/// there (zlib's 312-step site 138: 28,379 lifted steps, 4-5 s of `pass::run`;
/// this bound stops at 7,725 and ~80 ms). The largest legitimate total measured
/// across the Octane rows is 3,964 (typescript), so 8,192 leaves headroom.
/// `SLAG_INLINE_LIFT_STEPS` overrides it; 0 disables the bound.
const DEFAULT_INLINE_LIFT_STEPS: usize = 8192;

pub(crate) fn inline_lift_steps() -> usize {
    static VALUE: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *VALUE.get_or_init(|| {
        std::env::var("SLAG_INLINE_LIFT_STEPS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(DEFAULT_INLINE_LIFT_STEPS)
    })
}

fn inline_budget() -> usize {
    std::env::var("SLAG_INLINE_BUDGET")
        .ok()
        .and_then(|v| v.parse().ok())
        .filter(|&n| n > 0)
        .unwrap_or(DEFAULT_INLINE_BUDGET)
}

thread_local! {
    /// Why the last `try_inline` returned false, for `JIT_DUMP_INLINE`. A
    /// refusal is otherwise a bare boolean, and "the site is not monomorphic"
    /// and "the callee has no home for a slot" are different problems.
    static REFUSAL: std::cell::RefCell<&'static str> =
        const { std::cell::RefCell::new("no candidate call") };
    /// The refusal census (`SLAG_INLINE_CENSUS`): one `(step, verdict)` per
    /// *top-level* call site the pass considered, so a row can be priced by how
    /// much call traffic sits in sites the splice refuses and why.
    static CENSUS: std::cell::RefCell<Vec<(i32, &'static str)>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// Whether the refusal census runs (`SLAG_INLINE_CENSUS`). Cached: the pass is
/// per compile, not hot, but a per-site env read here would be silly.
fn census_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("SLAG_INLINE_CENSUS").is_ok_and(|v| v != "0"))
}

/// Whether a callee with no call of its own may be spliced (`SLAG_INLINE_LEAF`,
/// off by default). That shape is what the leaf lane inlines with its own fused
/// sequence, and one such splice measured richards 38% slower.
pub(crate) fn inline_leaf() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("SLAG_INLINE_LEAF").is_ok_and(|v| v != "0"))
}

thread_local! {
    /// Why the *resolver* declined the last callee, for the refusal census. The
    /// resolver owns the call-free (leaf-shape) rule, so a bare `None` there
    /// would otherwise be indistinguishable from "no compiled body".
    static RESOLVER_NOTE: std::cell::RefCell<&'static str> =
        const { std::cell::RefCell::new("refused:callee") };
}

/// Record why the resolver declined a callee (the census reads it).
pub(crate) fn note_resolver_refusal(reason: &'static str) {
    RESOLVER_NOTE.with(|slot| *slot.borrow_mut() = reason);
}

fn note_verdict(step: i32, verdict: &'static str) {
    if census_on() {
        CENSUS.with(|c| c.borrow_mut().push((step, verdict)));
    }
}

fn refuse(reason: &'static str) -> bool {
    REFUSAL.with(|slot| *slot.borrow_mut() = reason);
    false
}

fn last_refusal() -> &'static str {
    REFUSAL.with(|slot| *slot.borrow())
}

/// Inline every spliceable monomorphic call site, recursing into a callee's own
/// sites under a step budget. `sites` is indexed by step (the `Op::Call`'s
/// `Imm::Int`); `resolve` yields the callee. Returns whether the IR changed.
pub fn run(
    func: &mut Function,
    sites: &[Option<InlineSite>],
    resolve: &mut dyn FnMut(u64) -> Option<Callee>,
) -> bool {
    let dump = runtime::diag::enabled(runtime::diag::Channel::Inline);
    if dump {
        let known = sites.iter().filter(|site| site.is_some()).count();
        runtime::diag!(
            Inline,
            "{} call sites, {known} monomorphic, {} blocks",
            sites.len(),
            func.block_count()
        );
    }
    let mut changed = false;
    if census_on() {
        CENSUS.with(|c| c.borrow_mut().clear());
    }
    let blocks = func.block_count() as u32;
    for b in 0..blocks {
        // The budget is per top-level site; the recursion shares it, so a
        // self-recursive callee stops expanding and leaves a real call.
        let mut budget = inline_budget();
        REFUSAL.with(|slot| *slot.borrow_mut() = "no candidate call");
        RESOLVER_NOTE.with(|slot| *slot.borrow_mut() = "refused:callee");
        let spliced = try_inline(func, b, sites, resolve, &mut budget, true);
        if spliced {
            changed = true;
        }
        if dump {
            let calls = func
                .block(b)
                .insts
                .iter()
                .filter(|inst| inst.op == Op::Call)
                .count();
            let why = if spliced { "-" } else { last_refusal() };
            runtime::diag!(
                Inline,
                "b{b} spliced={spliced} budget_left={budget} calls_left={calls} why={why}"
            );
        }
    }
    if census_on() {
        report_census(sites);
    }
    changed
}

/// Print one `icensus` line per monomorphic top-level site: caller body site and
/// step count, the site's step, callee, weight (the calls the site served) and
/// the verdict. stdout, like the other census counters (`helper`, `call`),
/// because the tools parse it there.
fn report_census(sites: &[Option<InlineSite>]) {
    let verdicts = CENSUS.with(|c| std::mem::take(&mut *c.borrow_mut()));
    let site_id = crate::compiler::CURRENT_BODY_SITE.load(std::sync::atomic::Ordering::Relaxed);
    for (step, verdict) in verdicts {
        let Some(site) = sites.get(step as usize).and_then(|site| *site) else {
            continue;
        };
        println!(
            "icensus\t{site_id}\t{}\t{step}\t{}\t{}\t{verdict}",
            sites.len(),
            site.callee_id,
            site.hits
        );
    }
}

/// Splice the call at the end of block `b` if it has a spliceable site, then
/// recurse into the callee's own sites. `root` is the outermost call's operands
/// and step (`None` at the top level): every guard in the expanding region is
/// rewritten to it, so a deopt resumes the outer call as a call and discards the
/// region rather than resuming at a spliced-in step.
fn try_inline(
    func: &mut Function,
    b: BlockId,
    sites: &[Option<InlineSite>],
    resolve: &mut dyn FnMut(u64) -> Option<Callee>,
    budget: &mut usize,
    // Whether this is the caller's own block (not a recursion into the callee's
    // sites). Only the top level is reported by the refusal census.
    top: bool,
) -> bool {
    // The splice is not restricted to a call that ends its block: a call whose
    // result feeds a later operation (`s += f(x)`) is the common shape, and the
    // remaining instructions move to the continuation below. The last call with
    // a refused site is tried first, so a block with several calls splices the
    // one nearest its terminator and leaves the rest alone.
    let (at, args, result, ty, step, site) = {
        let insts = &func.block(b).insts;
        let mut found = None;
        let mut why = "no call in block";
        for (at, inst) in insts.iter().enumerate().rev() {
            if inst.op != Op::Call {
                continue;
            }
            why = "call without a step imm";
            let Imm::Int(step) = inst.imm else {
                continue;
            };
            why = "call site not monomorphic";
            let Some(&Some(site)) = sites.get(step as usize) else {
                continue;
            };
            // A statement-position call has no result: the continuation takes no
            // parameter and there is nothing to rewrite, which is the shape every
            // assert-style body and every callback statement has.
            found = Some((at, inst.args.clone(), inst.result, inst.ty, step, site));
            break;
        }
        let Some(found) = found else {
            return refuse(why);
        };
        found
    };
    let Some(callee) = resolve(site.callee_id) else {
        if top {
            let note = RESOLVER_NOTE.with(|slot| *slot.borrow());
            note_verdict(step, note);
        }
        return refuse("callee unresolved");
    };
    // Every input slot must have a call operand to bind to, the callee must be
    // spliceable, and it must fit the remaining budget.
    // A call may pass fewer arguments than the callee declares: a missing
    // parameter is `undefined` (spec 10.2.1.3), and `assert.sameValue(f(a), b)`
    // against a three-parameter callee is the common shape. The splice binds
    // every input slot, so the absent ones bind to a `const undefined`; the
    // fallback call keeps the original operand list, which a callee that reads
    // `arguments.length` can tell apart.
    if args.len() < 2 {
        if top {
            note_verdict(step, "refused:arity");
        }
        return refuse("arity");
    }
    if let Err(blocker) = spliceable(&callee) {
        if top {
            note_verdict(step, blocker);
        }
        return refuse("not spliceable");
    }
    if callee.steps > *budget {
        if top {
            note_verdict(step, "refused:budget");
        }
        return refuse("budget");
    }
    *budget -= callee.steps;
    if top {
        note_verdict(step, "spliced");
    }

    // The call's result is now produced by the continuation, which every
    // successor of `b` passes through (its only edge is `b -> callee -> cont`).
    // The instructions after the call move to the continuation: they read values
    // defined in `b` before the call, so `b` still dominates them.
    let tail = {
        let insts = &mut func.block_mut(b).insts;
        let tail = insts.split_off(at + 1);
        insts.pop();
        tail
    };
    let old_term = func.block_mut(b).term.take();
    let cont = func.push_block();
    let param = result.map(|_| func.push_value(ty));
    if let Some(param) = param {
        func.block_mut(cont).params.push(param);
    }
    func.block_mut(cont).insts = tail;
    func.block_mut(cont).term = old_term;

    // Clone the callee's blocks with fresh ids, binding its input slots to the
    // call's receiver (`args[0]`) and arguments (`args[2 + slot]`).
    let block_map: Vec<BlockId> = (0..callee.ir.block_count())
        .map(|_| func.push_block())
        .collect();
    let mut value_map: Vec<Option<ValueId>> = vec![None; callee.ir.value_count() as usize];
    let missing = (args.len() < 2 + callee.arity).then(|| {
        let v = func.push_value(Type::Undefined);
        func.block_mut(b).insts.push(Inst {
            op: Op::Const,
            args: Vec::new(),
            result: Some(v),
            ty: Type::Undefined,
            effects: Effects::pure(),
            imm: Imm::U64(crux::Value::Undefined.bits()),
            core_ip: u32::MAX,
        });
        v
    });
    for k in 0..callee.ir.block_count() as u32 {
        let src = callee.ir.block(k);
        let dst = block_map[k as usize];
        for &p in &src.params {
            let nv = func.push_value(callee.ir.value_type(p));
            func.block_mut(dst).params.push(nv);
            value_map[p as usize] = Some(nv);
        }
    }
    for k in 0..callee.ir.block_count() as u32 {
        let src = callee.ir.block(k);
        let dst = block_map[k as usize];
        let mut insts = Vec::with_capacity(src.insts.len());
        for inst in &src.insts {
            // An input-slot load is the bound operand, not a frame read.
            if inst.op == Op::FrameLoad {
                let Imm::Slot(slot) = inst.imm else {
                    return false;
                };
                let bound = if Some(slot as usize) == callee.this_slot {
                    args[0]
                } else {
                    match args.get(2 + slot as usize) {
                        Some(&value) => value,
                        None => missing.unwrap_or(args[0]),
                    }
                };
                value_map[inst.result.expect("a load has a result") as usize] = Some(bound);
                continue;
            }
            let result = inst.result.map(|r| {
                let nv = func.push_value(inst.ty);
                value_map[r as usize] = Some(nv);
                nv
            });
            let args = inst
                .args
                .iter()
                .map(|&a| value_map[a as usize].expect("callee value cloned before use"))
                .collect();
            // An `IdentLoad` in the callee resolves against the CALLEE's env
            // chain, which the region does not carry. `spliceable` admitted it
            // only after proving every one of the callee's ident names resolves
            // at the global environment (`Callee::globals_unshadowed`), so the
            // env-independent global read is the exact lowering here.
            let op = if inst.op == Op::IdentLoad {
                Op::GlobalLoad
            } else {
                inst.op
            };
            insts.push(Inst {
                op,
                args,
                result,
                ty: inst.ty,
                effects: inst.effects,
                imm: inst.imm.clone(),
                core_ip: inst.core_ip,
            });
        }
        func.block_mut(dst).insts = insts;
        let map = |v: ValueId| value_map[v as usize].expect("callee value cloned");
        let term = match src.term.as_ref().expect("spliceable has a terminator") {
            Term::Return(Some(v)) => Term::Jump {
                target: cont,
                args: if result.is_some() {
                    vec![map(*v)]
                } else {
                    Vec::new()
                },
            },
            Term::Return(None) if result.is_none() => Term::Jump {
                target: cont,
                args: Vec::new(),
            },
            Term::Jump { target, args } => Term::Jump {
                target: block_map[*target as usize],
                args: args.iter().map(|&a| map(a)).collect(),
            },
            Term::Branch {
                cond,
                then_block,
                then_args,
                else_block,
                else_args,
            } => Term::Branch {
                cond: map(*cond),
                then_block: block_map[*then_block as usize],
                then_args: then_args.iter().map(|&a| map(a)).collect(),
                else_block: block_map[*else_block as usize],
                else_args: else_args.iter().map(|&a| map(a)).collect(),
            },
            // `spliceable` refused every other terminator.
            _ => return false,
        };
        func.block_mut(dst).term = Some(term);
    }

    // Enter the callee when the callee is the one the site was compiled for, and
    // take the ordinary call otherwise. A deopt is *not* sound here: it would
    // resume the interpreter at this call step, whose operand stack also holds
    // every value the enclosing expression evaluated before the call (`fib(n-1)`
    // in `fib(n-1) + fib(n-2)`), and the splice has no way to mirror that state.
    // A fallback call keeps the region deopt-free as well, so the spliced body
    // stays eligible for the certified-callee lane.
    let expected = func.push_value(Type::Object);
    func.block_mut(b).insts.push(Inst {
        op: Op::Const,
        args: Vec::new(),
        result: Some(expected),
        ty: Type::Object,
        effects: Effects::pure(),
        imm: Imm::U64(site.callee_box),
        core_ip: u32::MAX,
    });
    let ok = func.push_value(Type::Bool);
    func.block_mut(b).insts.push(Inst {
        op: Op::CalleeEq,
        args: vec![args[1], expected],
        result: Some(ok),
        ty: Type::Bool,
        effects: Effects::pure(),
        imm: Imm::None,
        core_ip: u32::MAX,
    });
    let fallback = func.push_block();
    let called = result.map(|_| func.push_value(ty));
    func.block_mut(fallback).insts.push(Inst {
        op: Op::Call,
        args: args.clone(),
        result: called,
        ty,
        effects: Effects::call(),
        imm: Imm::Int(step),
        core_ip: u32::MAX,
    });
    func.block_mut(fallback).term = Some(Term::Jump {
        target: cont,
        args: called.into_iter().collect(),
    });
    func.block_mut(b).term = Some(Term::Branch {
        cond: ok,
        then_block: block_map[0],
        then_args: Vec::new(),
        else_block: fallback,
        else_args: Vec::new(),
    });

    if let (Some(result), Some(param)) = (result, param) {
        replace_uses(func, result, param);
    }

    // I5c-2c-iv: recurse into the callee's own calls, under the shared budget.
    for &dst in &block_map {
        try_inline(func, dst, callee.sites.as_slice(), resolve, budget, false);
    }
    true
}

/// Whether this cut can splice `callee`: every remaining slot access is a load
/// of an **input** slot (`< arity` or the `this` slot), no guard, and every op
/// is **self-contained** — it means the same thing in the caller's frame. The
/// resolver promotes the callee's `var` slots to SSA first (`pass/mem2reg.rs`,
/// I5c-2c-iii-b), so a `FrameStore`, a `TdzCheck`, or a load of any other slot
/// means promotion could not lift it — refused.
///
/// A guard (`Op::GuardType`/`Op::Check`) is refused too (the design's guard-free
/// callee, I5c-1): its deopt resumes the `imm` step, which for a spliced callee
/// is the *callee's* step, and the read a guard follows may have fired a getter —
/// re-running the outer call to discard the region would fire it twice. An
/// `Op::Call` is allowed: the splice recurses into it (I5c-2c-iv), and a call it
/// declines simply stays a call.
///
/// The op list is an **allowlist**, because the region is re-lowered against the
/// caller's state: an op that reads the running environment, a block scope or
/// the shared `Vm` machinery resolves against the *caller's*, not the callee's.
/// `Op::IdentLoad`/`Op::ContextLoad` were the live bug — a callee reading its
/// closure's `is` resolved the caller's context instead and called `undefined`
/// (the for-in `head-let-fresh-binding-per-iteration` fixture). `NewClosure`
/// would capture the caller's environment; the loop, args-vector and string-
/// builder ops use `Vm` state the callee's own run saves and restores.
pub(crate) fn spliceable(callee: &Callee) -> Result<(), &'static str> {
    let mut returns_a_value = false;
    // Why a slot store survived promotion, for the census: a `TdzCheck` (a
    // lexical slot, never promoted) and an op that writes a slot *implicitly*
    // (so the slot has no `FrameStore` to promote from) are different problems
    // from a plain read-before-store slot.
    let mut has_tdz = false;
    let mut has_implicit_store = false;
    for k in 0..callee.ir.block_count() as u32 {
        for inst in &callee.ir.block(k).insts {
            match inst.op {
                Op::TdzCheck => has_tdz = true,
                Op::FunctionDecl | Op::ForOfBindLocal | Op::ForOfNextBindLocal => {
                    has_implicit_store = true;
                }
                _ => {}
            }
        }
    }
    let frame_store_blocker = if has_tdz {
        "FrameStore+tdz"
    } else if has_implicit_store {
        "FrameStore+implicit"
    } else {
        "FrameStore"
    };
    for k in 0..callee.ir.block_count() as u32 {
        for inst in &callee.ir.block(k).insts {
            match inst.op {
                // An input-slot load is bound to the call's operand.
                Op::FrameLoad => {
                    let Imm::Slot(slot) = inst.imm else {
                        return Err("FrameLoad");
                    };
                    let slot = slot as usize;
                    if slot >= callee.arity && Some(slot) != callee.this_slot {
                        return Err("FrameLoad");
                    }
                }
                Op::FrameStore => return Err(frame_store_blocker),
                // A global read: exact only when every ident the callee reads
                // resolves at the global environment from the CALLEE's chain
                // (the compile-time walk `resolve_callee` reports), because the
                // region is re-lowered against the caller's state. The clone
                // loop then rewrites it to the env-independent global read.
                Op::IdentLoad => {
                    if !callee.globals_unshadowed {
                        return Err("IdentLoad");
                    }
                }
                // A whole-literal object create lowers to `object_fast`, whose
                // step index indexes the CALLER's running body once spliced —
                // the payload read is the callee's step, so it panics (or reads
                // the wrong names). `NewArray` carries the count, not a step.
                Op::NewObject => return Err("NewObject"),
                Op::Const
                | Op::Canon
                // Already the env-independent global read (a spliced callee, or
                // a nested splice's own rewrite).
                | Op::GlobalLoad
                | Op::Add
                | Op::Sub
                | Op::Mul
                | Op::Div
                | Op::Mod
                | Op::Pow
                | Op::IntAdd
                | Op::IntSub
                | Op::IntMul
                | Op::BitAnd
                | Op::BitOr
                | Op::BitXor
                | Op::Shl
                | Op::Shr
                | Op::UShr
                | Op::Neg
                | Op::BitNot
                | Op::Not
                | Op::Eq
                | Op::StrictEq
                | Op::Lt
                | Op::Le
                | Op::Gt
                | Op::Ge
                | Op::ToNumber
                | Op::ToString
                | Op::ToBoolean
                | Op::ToObject
                | Op::TypeofTop
                | Op::MemberLoad
                | Op::MemberStore
                | Op::MemberUpdate
                | Op::MemberCellLoad
                | Op::MemberGuard
                | Op::MemberRead
                | Op::ElementLoad
                | Op::ElementKey
                | Op::ElementStore
                | Op::NewArray
                | Op::ArrayBegin
                | Op::ArrayElement
                | Op::ArrayEnd
                | Op::ObjectBegin
                | Op::ObjectInitName
                | Op::UpdateValue
                | Op::CalleeEq
                | Op::Call
                | Op::Intrinsic
                | Op::CompletionReset
                | Op::CompletionStore => {}
                _ => return Err(op_blocker(inst.op)),
            }
        }
        match callee.ir.block(k).term.as_ref() {
            Some(Term::Return(Some(_))) => returns_a_value = true,
            Some(Term::Jump { .. } | Term::Branch { .. }) => {}
            // `Return(None)` (undefined), a throw, and an unreachable point are
            // not handled by this cut.
            _ => return Err("terminator"),
        }
    }
    if returns_a_value {
        Ok(())
    } else {
        Err("no-return-value")
    }
}

/// The census label for the op that refused a splice. Only the ops outside the
/// allowlist can reach it; the label is what `SLAG_INLINE_CENSUS` prices.
fn op_blocker(op: Op) -> &'static str {
    match op {
        Op::IdentLoad => "IdentLoad",
        Op::ContextLoad => "ContextLoad",
        Op::ContextStore => "ContextStore",
        Op::ContextInit => "ContextInit",
        Op::ContextUpdate => "ContextUpdate",
        Op::PerIterUpdate => "PerIterUpdate",
        Op::NewClosure => "NewClosure",
        Op::FunctionDecl => "FunctionDecl",
        Op::PerIterEnter => "PerIterEnter",
        Op::PerIterNext => "PerIterNext",
        Op::PerIterLoad => "PerIterLoad",
        Op::PerIterStore => "PerIterStore",
        Op::LeaveBlock => "LeaveBlock",
        Op::ForOfBegin => "ForOfBegin",
        Op::ForOfNextBindLocal => "ForOfNextBindLocal",
        Op::ForOfClose => "ForOfClose",
        Op::ForInBegin => "ForInBegin",
        Op::ForInNext => "ForInNext",
        Op::ForOfBindLocal => "ForOfBindLocal",
        Op::ArgsBase => "ArgsBase",
        Op::ArgsPush => "ArgsPush",
        Op::ArgsSpread => "ArgsSpread",
        Op::StringPush => "StringPush",
        Op::StringSub => "StringSub",
        Op::StringTemplate => "StringTemplate",
        Op::TaggedTemplate => "TaggedTemplate",
        Op::NewObject => "NewObject",
        Op::Construct => "Construct",
        Op::ConstructArgs => "ConstructArgs",
        Op::FrameStore => "FrameStore",
        Op::TdzCheck => "TdzCheck",
        Op::Check => "Check",
        Op::GuardType => "GuardType",
        Op::GuardCallee => "GuardCallee",
        Op::GlobalLoad => "GlobalLoad",
        Op::GlobalStore => "GlobalStore",
        _ => "op",
    }
}

/// Redirect every use of `from` to `to` (the call's result to the
/// continuation's parameter).
fn replace_uses(func: &mut Function, from: ValueId, to: ValueId) {
    for b in 0..func.block_count() as u32 {
        for inst in &mut func.block_mut(b).insts {
            for a in &mut inst.args {
                if *a == from {
                    *a = to;
                }
            }
        }
        match &mut func.block_mut(b).term {
            Some(Term::Jump { args, .. }) => {
                for a in args {
                    if *a == from {
                        *a = to;
                    }
                }
            }
            Some(Term::Branch {
                cond,
                then_args,
                else_args,
                ..
            }) => {
                if *cond == from {
                    *cond = to;
                }
                for a in then_args.iter_mut().chain(else_args) {
                    if *a == from {
                        *a = to;
                    }
                }
            }
            Some(Term::Return(Some(v)) | Term::Throw { value: v, .. }) if *v == from => *v = to,
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::opt::builder::Builder;
    use crate::opt::ir::Heap;
    use crate::opt::verify::verify;

    /// A callee returning a constant.
    fn constant_callee() -> Callee {
        let mut f = Function::new();
        let e = f.entry();
        let mut b = Builder::new(&mut f);
        let c = b.emit(
            e,
            Op::Const,
            &[],
            Type::Number,
            Effects::pure(),
            Imm::Float(42.0),
        );
        b.term(e, Term::Return(Some(c)));
        Callee {
            ir: Rc::new(f),
            arity: 0,
            this_slot: None,
            globals_unshadowed: true,
            sites: Rc::new(Vec::new()),
            steps: 1,
        }
    }

    /// `function (x) { return x + 1; }` — one param, read only.
    fn param_callee() -> Callee {
        let mut f = Function::new();
        let e = f.entry();
        let mut b = Builder::new(&mut f);
        let x = b.emit(
            e,
            Op::FrameLoad,
            &[],
            Type::Unknown,
            Effects::read(Heap::Slots),
            Imm::Slot(0),
        );
        let one = b.emit(
            e,
            Op::Const,
            &[],
            Type::Number,
            Effects::pure(),
            Imm::Float(1.0),
        );
        let sum = b.emit(
            e,
            Op::Add,
            &[x, one],
            Type::Number,
            Effects::call(),
            Imm::None,
        );
        b.term(e, Term::Return(Some(sum)));
        Callee {
            ir: Rc::new(f),
            arity: 1,
            this_slot: None,
            globals_unshadowed: true,
            sites: Rc::new(Vec::new()),
            steps: 1,
        }
    }

    /// `call(this, callee, a1); return result` — one argument.
    fn caller_ir() -> Function {
        let mut f = Function::new();
        let e = f.entry();
        let mut b = Builder::new(&mut f);
        let this = b.emit(
            e,
            Op::Const,
            &[],
            Type::Object,
            Effects::pure(),
            Imm::U64(0x1111),
        );
        let callee = b.emit(
            e,
            Op::Const,
            &[],
            Type::Object,
            Effects::pure(),
            Imm::U64(0xabc),
        );
        let a1 = b.emit(
            e,
            Op::Const,
            &[],
            Type::Number,
            Effects::pure(),
            Imm::Float(10.0),
        );
        let r = b.emit(
            e,
            Op::Call,
            &[this, callee, a1],
            Type::Unknown,
            Effects::call(),
            Imm::Int(0),
        );
        b.term(e, Term::Return(Some(r)));
        f
    }

    fn ops(func: &Function) -> Vec<Op> {
        (0..func.block_count() as u32)
            .flat_map(|b| func.block(b).insts.iter().map(|i| i.op).collect::<Vec<_>>())
            .collect()
    }

    /// The number of `Op::Call`s left in the IR: every splice leaves exactly one
    /// (the mismatch fallback), so a fully spliced site still contains a call.
    fn call_count(func: &Function) -> usize {
        ops(func).iter().filter(|o| **o == Op::Call).count()
    }

    fn site() -> Vec<Option<InlineSite>> {
        vec![Some(InlineSite {
            callee_id: 7,
            callee_box: 0xabc,
            hits: 1,
        })]
    }

    #[test]
    fn splices_a_parameter_reading_callee() {
        // The callee's param load becomes the call's argument, so
        // `x + 1` with `x = 10` splices to `11`.
        let mut func = caller_ir();
        let mut resolve = |id: u64| (id == 7).then(param_callee);
        assert!(run(&mut func, &site(), &mut resolve), "the site inlined");
        assert_eq!(call_count(&func), 1, "only the mismatch fallback remains");
        assert!(!ops(&func).contains(&Op::FrameLoad), "the param is bound");
        assert!(ops(&func).contains(&Op::CalleeEq), "the callee is compared");
        assert_eq!(verify(&func), Ok(()), "the spliced IR verifies");
        // The bound value flows: the callee's `Add` now reads the caller's
        // argument (`Const(Float(10.0))`).
        let mut ten = None;
        let mut add_args = None;
        for b in 0..func.block_count() as u32 {
            for inst in &func.block(b).insts {
                if inst.op == Op::Const && inst.imm == Imm::Float(10.0) {
                    ten = inst.result;
                }
                if inst.op == Op::Add {
                    add_args = Some(inst.args.clone());
                }
            }
        }
        assert_eq!(
            add_args.expect("the callee's Add")[0],
            ten.expect("the caller's argument"),
            "the param load became the call's argument"
        );
    }

    #[test]
    fn splices_a_constant_callee() {
        let mut func = caller_ir();
        let mut resolve = |id: u64| (id == 7).then(constant_callee);
        assert!(run(&mut func, &site(), &mut resolve));
        assert_eq!(call_count(&func), 1);
        assert_eq!(verify(&func), Ok(()));
    }

    /// `r = call(this, callee, a1); return r + 1` — the call is not its
    /// block's terminator.
    fn caller_ir_mid_block() -> Function {
        let mut f = Function::new();
        let e = f.entry();
        let mut b = Builder::new(&mut f);
        let this = b.emit(
            e,
            Op::Const,
            &[],
            Type::Object,
            Effects::pure(),
            Imm::U64(0x1111),
        );
        let callee = b.emit(
            e,
            Op::Const,
            &[],
            Type::Object,
            Effects::pure(),
            Imm::U64(0xabc),
        );
        let a1 = b.emit(
            e,
            Op::Const,
            &[],
            Type::Number,
            Effects::pure(),
            Imm::Float(10.0),
        );
        let r = b.emit(
            e,
            Op::Call,
            &[this, callee, a1],
            Type::Unknown,
            Effects::call(),
            Imm::Int(0),
        );
        let one = b.emit(
            e,
            Op::Const,
            &[],
            Type::Number,
            Effects::pure(),
            Imm::Float(1.0),
        );
        let sum = b.emit(
            e,
            Op::Add,
            &[r, one],
            Type::Number,
            Effects::call(),
            Imm::None,
        );
        b.term(e, Term::Return(Some(sum)));
        f
    }

    #[test]
    fn splices_a_call_that_is_not_its_blocks_terminator() {
        // `r = call(...); return r + 1`: the instruction after the call moves
        // to the continuation and its operand becomes the continuation's
        // parameter.
        let mut func = caller_ir_mid_block();
        let mut resolve = |id: u64| (id == 7).then(param_callee);
        assert!(run(&mut func, &site(), &mut resolve), "the site inlined");
        assert_eq!(call_count(&func), 1, "only the mismatch fallback remains");
        assert_eq!(verify(&func), Ok(()), "the spliced IR verifies");
        let cont = (0..func.block_count() as u32)
            .find(|&b| {
                func.block(b)
                    .insts
                    .iter()
                    .any(|i| i.op == Op::Add && i.args.len() == 2)
            })
            .expect("the add moved to a block");
        let add = func
            .block(cont)
            .insts
            .iter()
            .find(|i| i.op == Op::Add && i.args.len() == 2)
            .expect("the add");
        assert_eq!(
            add.args[0],
            func.block(cont).params[0],
            "the call's result is the continuation's parameter"
        );
    }

    #[test]
    fn leaves_a_site_the_resolver_declines() {
        let mut func = caller_ir();
        let mut resolve = |_id: u64| None;
        assert!(!run(&mut func, &site(), &mut resolve));
        assert!(ops(&func).contains(&Op::Call));
    }

    #[test]
    fn leaves_an_unpromoted_var_writing_callee_alone() {
        // This pass sees the resolver's output, after `pass::mem2reg`; a callee
        // whose `var` still lives in the frame (a `FrameStore` or a non-input
        // load) is refused — the slot has no home in the caller's frame.
        let mut f = Function::new();
        let e = f.entry();
        {
            let mut b = Builder::new(&mut f);
            let zero = b.emit(
                e,
                Op::Const,
                &[],
                Type::Number,
                Effects::pure(),
                Imm::Float(0.0),
            );
            b.emit_void(
                e,
                Op::FrameStore,
                &[zero],
                Effects::write(Heap::Slots),
                Imm::Slot(1),
            );
            let t = b.emit(
                e,
                Op::FrameLoad,
                &[],
                Type::Unknown,
                Effects::read(Heap::Slots),
                Imm::Slot(1),
            );
            b.term(e, Term::Return(Some(t)));
        }
        let var_callee = Callee {
            ir: Rc::new(f),
            arity: 0,
            this_slot: None,
            globals_unshadowed: true,
            sites: Rc::new(Vec::new()),
            steps: 1,
        };
        let mut func = caller_ir();
        let mut resolve = |_id: u64| Some(var_callee.clone());
        assert!(!run(&mut func, &site(), &mut resolve));
        assert!(ops(&func).contains(&Op::Call));
    }

    #[test]
    fn splices_a_local_writing_callee_once_promoted() {
        // I5c-2c-iii-b: `pass::mem2reg` promotes the callee's `var` slots to SSA,
        // after which a callee with locals (`var t = 7; return t;`) splices.
        let mut f = Function::new();
        let e = f.entry();
        {
            let mut b = Builder::new(&mut f);
            let seven = b.emit(
                e,
                Op::Const,
                &[],
                Type::Number,
                Effects::pure(),
                Imm::Float(7.0),
            );
            b.emit_void(
                e,
                Op::FrameStore,
                &[seven],
                Effects::write(Heap::Slots),
                Imm::Slot(1),
            );
            let t = b.emit(
                e,
                Op::FrameLoad,
                &[],
                Type::Unknown,
                Effects::read(Heap::Slots),
                Imm::Slot(1),
            );
            b.term(e, Term::Return(Some(t)));
        }
        assert!(crate::opt::pass::mem2reg::run(&mut f), "the var promoted");
        assert!(
            !f.block(e).insts.iter().any(|i| i.op == Op::FrameStore),
            "no frame store survives promotion"
        );
        let callee = Callee {
            ir: Rc::new(f),
            arity: 0,
            this_slot: None,
            globals_unshadowed: true,
            sites: Rc::new(Vec::new()),
            steps: 1,
        };
        let mut func = caller_ir();
        let mut resolve = |_id: u64| Some(callee.clone());
        assert!(run(&mut func, &site(), &mut resolve), "the callee spliced");
        assert_eq!(call_count(&func), 1, "only the mismatch fallback remains");
        assert_eq!(verify(&func), Ok(()), "the spliced IR verifies");
    }

    /// `function (x) { return next(x); }` — one param read, one block-last call.
    fn chain_callee(id: u64, box_bits: u64) -> Callee {
        let mut f = Function::new();
        let e = f.entry();
        let mut b = Builder::new(&mut f);
        let this = b.emit(
            e,
            Op::Const,
            &[],
            Type::Object,
            Effects::pure(),
            Imm::U64(0),
        );
        let callee = b.emit(
            e,
            Op::Const,
            &[],
            Type::Object,
            Effects::pure(),
            Imm::U64(box_bits),
        );
        let arg = b.emit(
            e,
            Op::FrameLoad,
            &[],
            Type::Unknown,
            Effects::read(Heap::Slots),
            Imm::Slot(0),
        );
        let r = b.emit(
            e,
            Op::Call,
            &[this, callee, arg],
            Type::Unknown,
            Effects::call(),
            Imm::Int(0),
        );
        b.term(e, Term::Return(Some(r)));
        Callee {
            ir: Rc::new(f),
            arity: 1,
            this_slot: None,
            globals_unshadowed: true,
            sites: Rc::new(vec![Some(InlineSite {
                callee_id: id,
                callee_box: box_bits,
                hits: 1,
            })]),
            steps: 3,
        }
    }

    #[test]
    fn recurses_into_a_callees_own_call() {
        // The caller calls A (id 7); A's own site 0 calls B (id 8). Both splice,
        // so the region is call-free and guards twice.
        let mut func = caller_ir();
        let mut resolve = |id: u64| match id {
            7 => Some(chain_callee(8, 0xdef)),
            8 => Some(constant_callee()),
            _ => None,
        };
        assert!(run(&mut func, &site(), &mut resolve));
        assert_eq!(
            call_count(&func),
            2,
            "one fallback per spliced level, and nothing else"
        );
        assert_eq!(
            ops(&func).iter().filter(|o| **o == Op::CalleeEq).count(),
            2,
            "one compare per splice level"
        );
        assert_eq!(verify(&func), Ok(()));
    }

    #[test]
    fn a_self_recursive_callee_stops_at_the_budget() {
        // A's own site calls A: the recursion expands until the budget is spent,
        // then leaves the innermost call real. A hang would fail the test.
        let mut func = caller_ir();
        let mut resolve = |id: u64| (id == 7).then(|| chain_callee(7, 0xabc));
        assert!(run(&mut func, &site(), &mut resolve));
        assert_eq!(verify(&func), Ok(()));
        assert!(
            ops(&func).contains(&Op::Call),
            "the budget stopped the self-recursion"
        );
    }

    #[test]
    fn leaves_a_guard_bearing_callee_alone() {
        // A guard's deopt resumes the callee's step; spliced, that step is wrong
        // in the caller, and re-running the outer call could double a getter. So
        // a guard-bearing callee is refused.
        let mut f = Function::new();
        let e = f.entry();
        {
            let mut b = Builder::new(&mut f);
            let v = b.emit(
                e,
                Op::Const,
                &[],
                Type::Number,
                Effects::pure(),
                Imm::Float(1.0),
            );
            b.emit(
                e,
                Op::GuardType,
                &[v, v],
                Type::Number,
                Effects::pure(),
                Imm::Int(0),
            );
            b.term(e, Term::Return(Some(v)));
        }
        let guarded = Callee {
            ir: Rc::new(f),
            arity: 0,
            this_slot: None,
            globals_unshadowed: true,
            sites: Rc::new(Vec::new()),
            steps: 1,
        };
        let mut func = caller_ir();
        let mut resolve = |_id: u64| Some(guarded.clone());
        assert!(!run(&mut func, &site(), &mut resolve));
        assert!(ops(&func).contains(&Op::Call));
    }

    /// A callee that reads its closure environment must not be spliced: the
    /// region is re-lowered against the *caller's* context, so `ContextLoad`
    /// would resolve the caller's binding (the for-in `head-let-fresh-binding-
    /// per-iteration` fixture called `undefined` through exactly this).
    #[test]
    fn leaves_an_environment_reading_callee_alone() {
        for op in [Op::ContextLoad, Op::PerIterLoad, Op::NewClosure] {
            let mut f = Function::new();
            let e = f.entry();
            {
                let mut b = Builder::new(&mut f);
                let imm = match op {
                    Op::ContextLoad => crate::opt::ir::Imm::Context { depth: 0, index: 0 },
                    _ => crate::opt::ir::Imm::Int(0),
                };
                let v = b.emit(e, op, &[], Type::Unknown, Effects::call(), imm);
                b.term(e, Term::Return(Some(v)));
            }
            let callee = Callee {
                ir: Rc::new(f),
                arity: 0,
                this_slot: None,
                globals_unshadowed: true,
                sites: Rc::new(Vec::new()),
                steps: 1,
            };
            let mut func = caller_ir();
            let mut resolve = |_id: u64| Some(callee.clone());
            assert!(
                !run(&mut func, &site(), &mut resolve),
                "{op:?} is environment-relative and must refuse the splice"
            );
            assert!(ops(&func).contains(&Op::Call));
        }
    }

    /// A callee that creates a whole object literal must not be spliced: a
    /// whole-literal object create lowers to `object_fast`, whose step index
    /// indexes the running body once spliced, so the property names payload
    /// read is the callee's step in the caller's body (a panic or wrong names).
    /// `NewArray` carries its count, not a step, so it stays spliceable.
    #[test]
    fn leaves_an_object_literal_callee_alone() {
        let mut f = Function::new();
        let e = f.entry();
        {
            let mut b = Builder::new(&mut f);
            let v = b.emit(
                e,
                Op::Const,
                &[],
                Type::Number,
                Effects::pure(),
                Imm::Float(1.0),
            );
            let obj = b.emit(
                e,
                Op::NewObject,
                &[v],
                Type::Object,
                Op::NewObject.default_effects(),
                Imm::Int(0),
            );
            b.term(e, Term::Return(Some(obj)));
        }
        let callee = Callee {
            ir: Rc::new(f),
            arity: 0,
            this_slot: None,
            globals_unshadowed: true,
            sites: Rc::new(Vec::new()),
            steps: 2,
        };
        assert_eq!(spliceable(&callee), Err("NewObject"));
        let mut func = caller_ir();
        let mut resolve = |_id: u64| Some(callee.clone());
        assert!(
            !run(&mut func, &site(), &mut resolve),
            "the object-literal callee must refuse the splice"
        );
        assert!(ops(&func).contains(&Op::Call));
        assert!(!ops(&func).contains(&Op::NewObject));
    }

    /// A `IdentLoad` callee is spliced only when the resolver's compile-time walk
    /// proved its names resolve at the global environment, and the spliced op is
    /// then the env-independent global read.
    #[test]
    fn a_global_reading_callee_splices_only_when_its_own_chain_is_unshadowed() {
        let callee_with = |unshadowed: bool| {
            let mut f = Function::new();
            let e = f.entry();
            {
                let mut b = Builder::new(&mut f);
                let v = b.emit(
                    e,
                    Op::IdentLoad,
                    &[],
                    Type::Unknown,
                    Effects::call(),
                    crate::opt::ir::Imm::Atom(1),
                );
                b.term(e, Term::Return(Some(v)));
            }
            Callee {
                ir: Rc::new(f),
                arity: 0,
                this_slot: None,
                globals_unshadowed: unshadowed,
                sites: Rc::new(Vec::new()),
                steps: 1,
            }
        };
        let mut func = caller_ir();
        let mut resolve = |_id: u64| Some(callee_with(false));
        assert!(
            !run(&mut func, &site(), &mut resolve),
            "a shadowed chain keeps the refuse"
        );
        let mut func = caller_ir();
        let mut resolve = |_id: u64| Some(callee_with(true));
        assert!(run(&mut func, &site(), &mut resolve), "the site inlined");
        assert!(
            !ops(&func).contains(&Op::IdentLoad),
            "the spliced read is the env-independent global read"
        );
        assert!(ops(&func).contains(&Op::GlobalLoad));
        assert_eq!(verify(&func), Ok(()), "the spliced IR verifies");
    }
}
