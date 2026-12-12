# The superinstruction pass: scoped, measured, refused

**Status: scoped and refused on measurement, 2026-12-12**, against HEAD
`179a36a7`.

The question: fragmenting loop bodies (`opcost/proto_method_call`'s ~10
dispatches per iteration against the canonical loop's 2) look like the
superinstruction pass's reason to exist. This document names the exact gate
that fragments them, prices the pass on both tiers with a same-binary A/B, and
records why the answer is no — plus the one lever the probe did find.

Sources: `scratch/frag_a10.js` / `frag_b10.js` / `frag3.py` (the three-arm
probe), `scratch/blocker_census.py` (the lowering-blocker census),
`crates/runtime/src/ir.rs` (`lower_step` 27517, `Step::CallIntrinsic` 10560,
`do_call_intrinsic` 14031, `LeafOp` 1617), `crates/jit/src/compiler.rs`
(`emit_leaf_op` 12121, the compiled `CallIntrinsic` arm 8809).

---

## 0. What was being scoped

Two designs answer to "superinstruction pass":

- **(a) a peephole pass over the compiled `Step` stream** that replaces an
  adjacent step sequence with one fused step (the classic bytecode-dispatch
  answer). It would need a new `Step` variant, a handler, a JIT arm, a
  `test262`-safe semantic identity, and — because the optimizer lifts the
  stream — a lift arm and a deopt mapping.
- **(b) extending the register lane's op set** so the segmenter
  (`lower_leaf_ops_segmented`, 28418) can put more of a body's steps into one
  `RunRegBody`. The ops already exist for the common straight-line shapes, so
  this is the design with a plausible mechanism and no new dispatch semantics.

(a) is dominated by (b) at the interpreter and is strictly more work: a
`RunRegBody` is already the fused-step representation, and its ops are what
the JIT compiles. The census and the A/B below scope (b).

## 1. The existing fusion state (measured)

The canonical loop is already fully fused. `--print-bytecode` on the corpus
rows shows `arrays/index_loop`, `objects/warm_store`, `control/nested_loops`
and `calls/method_call` as `FastLoopHead` + one `RunRegBody` — **2 dispatches
per iteration**. There is no dispatch redundancy left in a body of
straight-line statements.

The corpus census (`scratch/blocker_census.py`, one run per workload with a
temporary trace on `lower_step`'s refusal) over all 83 workloads:

- **29 emit no lowering stop at all** (every body they compiled lowered);
  **54 emit at least one**.
- The non-control blockers, by frequency: `CallIntrinsic` (by far the most
  common), `CallApply`, `CallFastIdent` (segmented runs only — it is
  `whole_body`-gated), `Construct`/`ArgsBase`, `ObjectFast`/`ObjectBegin`/
  `ObjectSpread`, `CreateFunction`, `ForOf*`, `LoadIdent`.

`Step::CallIntrinsic` is the interesting one: it is emitted by *name* only
(`try_compile_intrinsic`, 25439 — a member call whose property name is one of
`get`/`set`/`has`/`at`/`push`/`slice`/`indexOf`/`abs`/… compiles to it, with
the runtime identity check as the soundness gate). `lower_step` has no arm for
it, so the whole statement containing the call falls out of the run:
`proto_method_call`'s body is ~10 steps per iteration, one of which is the call
that could not join the run.

## 2. The measurement

`scratch/frag_a10.js` and `frag_b10.js` are the same 10M-iteration loop, the
same user function, the same prototype receiver; the only difference is the
callee's name (`get`, an intrinsic name → `CallIntrinsic`; `m` → `CallFast`).
Arm B is therefore exactly what arm A looks like after (b): one `RunRegBody`
around a call op with the same work.

To separate the step-path cost from the intrinsic identity check, a temporary
seam (`SLAG_INTRINSIC_CHECK=0`, reverted) short-circuits `do_call_intrinsic`
before it touches the realm. Three arms, 11 rotated rounds, min of rounds, both
tiers:

| arm | jitless | vs A | jit | vs A |
|---|---|---|---|---|
| A — fragmented `CallIntrinsic`, check on | 705.2 ms | — | 170.7 ms | — |
| A′ — fragmented, check off | 645.7 ms | **−5.95 ns/call** | 171.0 ms | +0.03 ns/call |
| B — one `RunRegBody` + `CallFast` | 662.4 ms | **−4.28 ns/iter** | 168.3 ms | −0.24 ns/iter (−1.4%) |

Control: the seam on `frag_b10.js` (no `CallIntrinsic` in the body) moves the
time by −0.56 ns/iter, i.e. nothing, so the 5.95 ns is the check and only the
check.

The model this gives:

- **interpreted:** `A = STEP + CHECK + work`, `A′ = STEP + work`,
  `B = REG + work`. So `STEP − REG = A′ − B = −1.7 ns/iter`: the **fragmented
  step path is slightly FASTER than the register run** on this shape. The
  entire 4.3 ns/iter gap between A and B is the identity check, which a
  `LeafOp::CallIntrinsic` would still run.
- **compiled:** the check is free (the JIT compares against the realm's
  pre-filled `intrinsic_bits` word, compiler.rs 8839 — no realm access, no
  `Value` clone), and the register run is 0.24 ns/iter (1.4%) ahead of the
  compiled step path.

## 3. Verdict

**Refuse the pass.** An op that keeps the semantics (check included) lands at
`B + CHECK`:

- jitless: **≈721.9 ms, i.e. 2.4% WORSE than the 705.2 ms it would replace** —
  on the very row the pass exists for;
- jit: ≈1.4% better, inside the project's ±2% "no row worse" gate's noise.

So (b) loses on the interpreter tier, where it would actually be used, and
ties on the compiled tier. It fails its own gate. Do not add
`LeafOp::CallIntrinsic` (nor `CallApply`/`ObjectFast` on the same reasoning:
each is a call/allocation-shaped step whose register form keeps the same work
and adds the same spill plumbing).

This is consistent with the recorded Cut 35 slices 19/20 negative (fusing one
more dispatch out of an already-fused loop measured zero) and with the
`runtime::ir` census: the interpreter's 15.9–21% share on the mixed rows is
step *handler* work (member reads, root scopes, lane frame builds), not
dispatch. Every interpreter win since Cut 35 came from removing real work
(the raw-f64 loop counter, caller-slot argument aliasing, the numeric
root-scope skips), never from reshuffling dispatch.

## 4. The lever the probe did find

The interpreter pays **5.95 ns per call** through any intrinsic-named property
— including the common case where the callee is a user function and the check
*misses* (`obj.get(...)` on an ordinary class). The compiled tier pays ~0
because it compares the callee's raw bits against the realm's
`intrinsic_bits` array (realm.rs 533), filled once per realm.

The interpreter's `do_call_intrinsic` instead goes through
`Agent::current_realm()` (agent.rs 4183 — a `Handle<Realm>` clone and drop),
then `Intrinsics::intrinsic` (realm.rs 516 — a `RefCell` borrow plus an
`Option<Value>`), then the identity compares. A level-bisect of the seam (0 =
skip the whole body, 1 = after the stack loads, 2 = after `callee.bits()`,
3 = after the word lookup) puts the entire cost in the **word lookup**: the
stack loads and the compare are free, and forcing the function inline did not
move it. That is the 5.95 ns.

### 4.1 The replacement cut — built, measured, refused

Resolve the check against the same `intrinsic_bits` array the JIT uses, with a
one-entry cache validated by the ambient realm signifier
(`crux::object::current_realm`, which the execution-context stack mirrors on
every push/pop). Two cache homes were built and measured — an `Agent` field and
a thread-local in `ir.rs` — with identical results:

| measurement | before | after |
|---|---|---|
| check cost, within-binary seam (10M calls) | 5.95 ns/call | **2.97 ns/call** |
| amplified probe, 25M calls, jitless | — | **−5.2% (−2.93 ns/call)** |
| amplified probe, jit mode | — | −0.07% (flat, as expected: the compiled lane never calls it) |
| full corpus, 5 rounds, jitless total | — | **+1.49%** |

So the mechanism works exactly as scoped — and it is still refused, because of
the release-layout consequence. The +1.49% is not the check: it comes from
rows that execute **byte-identical step streams** (the step census matches
exactly — `control/nested_loops` is 8,008,013 steps per call in both binaries)
and never reach `do_call_intrinsic`. The same rows run *faster* in the new
binary when amplified standalone (`declarative_read` −10% at 20M iterations,
`nested_read` −7%), and `nested_loops` flips to −9.5% in a `--features
step-stats` build. Their two-binary numbers are placement, not mechanism:
+nested_loops +17% (scaling with the iteration count), hoisted_local +20%,
declarative_read +15%, object_alloc +17% in the release layout of that build.

The project's gate is the measured row cost, so the cut is refused and
reverted (the tree is byte-identical to `179a36a7`). The measurement stands for
a future attempt: if the interpreter's release layout is ever stabilised (an
alignment pass, `-align-all-functions`), the 3 ns/call is there to take — and
the amplified probe (25M intrinsic-name calls) is the check's price.

A `LeafOp`-style op would have to keep the check, so it would land at
`B + 2.97 ns` — still above the fragmented step path; that part of §3 is
unaffected.

## 5. What this means for future scoping

- **A two-binary A/B cannot price a change smaller than the release layout.**
  For this cut the sign of the corpus result flipped between builds of the
  same source (release vs `--features step-stats`), on rows whose executed
  step streams are identical. Price small cuts with the within-binary seam;
  treat the two-binary corpus delta as a gate only after the row's own
  amplified standalone measurement agrees with it.

- **A dispatch-removal proposal must come with a row where the dispatch is
  measurably more than noise.** The marginal cost of one extra step on a hot
  loop is small enough that the register lane can be *slower* than the step
  path on a call-shaped body (the spill/`PushReg` traffic is the same as the
  value-stack traffic it replaces).
- **Call steps cannot be fused into a run without a re-entrant op**, and an op
  keeps the call's own work. So a body that calls on every iteration has no
  fusion headroom left; the win, if any, is inside the callee or the call
  machinery.
- The remaining interpreter headroom is handler work — the member-cell lookups,
  the lane frame build, the per-step root scopes already attacked in
  `octane-perf-plan.md` §5.1.
