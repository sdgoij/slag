# Slag → V8-class performance: execution plan

This is a hand-off plan. It assumes the reader has **not** seen the session
that produced it. Read `.notes/octane-dashboard.md`, `.notes/call-lane-diagnosis.md`,
`.notes/context-read-inline-walk.md`, and the `slag-perf-measurement`,
`slag-jit`, `slag-property-writes`, `slag-dense-arrays`, `slag-object-layout`
skills before starting. Everything below was measured on this machine
(Windows, 64 GB, node v24.12); re-measure before trusting any number.

---

## 0. Mission and non-negotiables

Goal: raise Slag's Octane/`calls`/`arrays` throughput toward V8's. The measured
gap is **~80x on the Octane geomean** (Slag 816 vs node ~66 000). This is not a
bug hunt; it is building the optimizing-compiler features V8 has and Slag does
not. Plan for multi-session work; land it in small, measured, gated slices.

Hard rules (from `.rules` and the skills), in priority order:

1. **Correctness first.** A lift/pass/emit bug is a *refusal* (fall back to the
   interpreter or per-step tier), never a wrong program. Run
   `cargo test --workspace` and `cargo clippy --workspace --all-targets -- -D warnings`
   before every commit. A change that produces a different corpus result in any
   tier is a bug, not a speedup.
2. **Every perf claim is a same-session measurement**, min-of-N, with the control
   row beside the variant (`slag-perf-measurement`). Same binary + a seam when
   the delta is < ~5%; interleaved A/B when cross-binary.
3. **Never sweep test262 with a timeout > 15 s.**
4. Docs (`.notes/`, the skill section, `ENVIRONMENT.md` seam row) ship in the
   same commit as the code.

---

## 1. The measured state (do not re-derive)

### Dashboard (same session, min-of-3)

| row | slag | node | node/slag | jit / jitless |
|---|---|---|---|---|
| richards | 676 | 54 718 | 81x | 2.84 |
| deltablue | 632 | 147 212 | 233x | 2.29 |
| crypto | 2167 | 60 795 | 28x | 6.56 |
| splay | 3346 | 68 096 | 20x | **1.02** |
| raytrace | 395 | 111 590 | 282x | **1.17** |
| earley-boyer | 555 | 112 130 | 202x | **1.27** |
| regexp | 41 | 14 078 | 343x | **1.28** |
| navier-stokes | 7095 | 62 648 | 8.8x | **66.0** |
| geomean | 816 | ~66 000 | ~81x | |

`jit/jitless` = `slag.exe <row>` vs `slag.exe --jitless <row>` (how much the JIT
buys). A row near 1.0 is **JIT-dead**: compiled, runs, but no faster than the
interpreter. The four dead rows (splay, raytrace, earley, regexp) are the worst
node ratios.

### What is NOT the problem (already measured — do not chase)

- **Deopt storms / refusals / "compiled but never executed."** `SLAG_JIT_STATS=1`
  on every row: `deopted=0-1`, `refused=0`, `refused=0`, 23-105 bodies compiled.
  The JIT compiles and runs cleanly. This theory is **disproven**.
- **Helper-call count.** A helper call is ~1.5 ns. Forcing raytrace onto the opt
  tier removed ~18M helper calls/run (`AssignMemberName` 7.5M->29, `ArgsPush`
  6.1M->2k via fused `ConstructArgs`) and the score did **not** move
  (362/394/396 vs 372/392/397). Eliminating helper calls is net-neutral; the
  cost is the *work inside* each op.
- **GC.** `--gc-trace` on raytrace: 323 minors at ~1.5 ms each looks alarming,
  but total pause is ~480 ms against ~7.7 s wall = **~6%**. Not the cost.
- **Capture-context reads.** `load_context` is ~1.5 ns; already inlined into a
  direct env walk (commit `d8e52e5b`, seam `SLAG_CTX_WALK`).
- **The array index loop.** `arrays/index_loop` is only **3.5x** node
  (9.5 vs 2.7 ms). The loop locals `i`/`s` are **already SSA** (block params in
  the opt IR); the per-iteration cost is 2 `FrameStore` (deopt safety at the
  element `GuardType`) + 2 `Canon` + the guard. Not the priority row.

### Where the time actually goes (the four real gaps)

1. **Property reads return untyped boxed values** → `v.x` is `Type::Unknown` →
   `v.x * v.x` lowers to the full guarded NaN-box sequence instead of one
   `mulsd`. This is the 200-280x object rows (raytrace/deltablue/earley).
2. **No inlining** → each `new Vector(...)`/method call is a real call +
   constructor run + (in the per-step tier) an argument vector.
3. **Per-iteration deopt spills + element guards** → the 3.5x on array loops.
4. **Slow object model** → a map lookup (`map.find(key)`) per property op unless
   the L1a/L1c warm-store/read cell covers it; the per-step tier does not use
   the warm cell the opt tier does (`AssignMemberName` 7.5M vs 29).

---

## 2. Architecture map (where to touch)

Two compiled tiers, both must agree at a call boundary:

- **Per-step tier** — `crates/jit/src/compiler.rs` (`Lowerer::emit_step`,
  `emit_leaf_op`), one helper/call per `Step`/`LeafOp`. Emits `%jit_body`.
  Loop bodies with `prefer_register_tier` (see `compiler.rs::prefer_register_tier`)
  land here.
- **Optimizing tier** — `crates/jit/src/opt_lower.rs` (`lower_inst`) lowers an
  SSA IR (`crates/jit/src/opt/ir.rs`, `enum Op`, `enum Type`, `struct Block`
  with `params` = phis) lifted by `crates/jit/src/opt/lift/mod.rs`
  (`lift_impl`, `emit_step`). Passes run in `crates/jit/src/opt/pass/mod.rs`
  (`fold`, `dce`, `cse`, `licm`, `renarrow`, `unbox`, `inline`, `fuse_member_read`).
  Emits `%jit_opt_body`.

Key IR ops: `MemberLoad`, `MemberStore`, `MemberCellLoad`, `MemberGuard`,
`MemberRead` (fused validated read), `ElementLoad`, `GuardType`, `FrameLoad`,
`FrameStore`, `Canon`, `Const`, `Add/Sub/Mul/Div`, `Op::ContextLoad`.
`enum Type { Int, Float, Number, Bool, String, Object, Unknown, Never }`
(with `Type::join` a lattice). `Effects`/`Heap` model aliasing for the passes.

Object model (`crates/crux/src/object.rs`): `JsObject` with `map: Cell<Option<Handle<Map>>>`,
`in_fields: [Cell<Value>; INLINE_FIELDS=8]`, vector-free state. `map_set`/`map_field`
do `map.find(key)` then index `in_fields`. Warm cells: `member_value_cells`,
`member_write_cells` (see `AgentRoots`, `.notes` and the `slag-property-writes`
skill — the L1a store cell and L1c value cell and their generation/id rules).

Interpreter/lift shared ops: `crates/runtime/src/ir.rs` (`object_fast_create`,
`array_fast_create`, `SlotRun`, `Vm`), `crates/runtime/src/jit.rs` (helper impls
+ the `VM_*`/`ENV_*` offset consts the JIT bakes).

---

## 3. Measurement + debug harness (use exactly this)

Build: `cargo run -q -p xtask -- build -p cli` (content-addressed cache; a
sub-second hit is valid — check `slag-binary-freshness`). Binary:
`target/release/slag.exe`.

- Dashboard: `python scratch/baseline_octane.py --rounds N [--env K=V] [row...]`.
- Node scores: `cd javascript-zoo/bench && node -e "globalThis.print=(...a)=>console.log(...a); require('./<row>.js')"`.
- Corpus: `./target/release/slag.exe --corpus tools/corpus/workloads/<family>` (prints `bench\t<mode>\t<file>\t<ms>\t<result>`).
  Node: `node tools/corpus/run_node.js tools/corpus/workloads/<family>`.
- Interleaved same-binary A/B: `python scratch/timework.py <exe> <workload.js> "SEAM=1,SEAM=0" <N>`
  (write your own if the seam is a CLI flag). For a row < 5 ms prefer a seam.
- Env diagnostics: `SLAG_JIT_STATS=1` (compiled/refused/evicted/deopted),
  `JIT_HELPER_STATS=1` (helper census; **sort by COUNT = field 3**, not index),
  `JIT_DUMP_IR=1` (opt IR + per-iteration conversion census), `JIT_DUMP_CLIF=1`
  (CLIF + disasm), `JIT_DUMP_STEPS=1` (lift-refusal blockers), `SLAG_TRACE=inline`
  (inliner decisions), `SLAG_INLINE_CENSUS=1` (refusal census), `--gc-trace`,
  `SLAG_OPT=0` (force per-step), `SLAG_TIER_GATE=0` (force opt).
- Existing seams (default on, `=0` disables): `SLAG_CTX_WALK`, `SLAG_STRING_LENGTH`,
  `SLAG_BUILDER_LENGTH`, `SLAG_PAYLOAD_PACING`, `SLAG_CHAIN_PROBE`, `SLAG_INLINE`,
  `SLAG_INLINE_LEAF`, `SLAG_INLINE_BUDGET`, `SLAG_INLINE_SITE`. Add your own to
  `ENVIRONMENT.md` + a `OnceLock`-cached read (`std::env::var` at a hot point is
  an instrument artefact — see `slag-perf-measurement`).

A change's landing gate (all must hold): `cargo test --workspace` green; corpus
result-identical across out/jit/jitless/register on all 83 rows; clippy clean;
the target row measured with a same-session control; and for anything touching
calls/objects, the Octane row named below also measured in the same session.

---

## 4. Ordered work plan

Slices are ordered by impact. Each is independently shippable and gated. Do not
start a slice before reading its "before you code" subsection; several require
first confirming an invariant or an open question (§6).

### S1 — Typed member reads → unboxed arithmetic  (targets raytrace/deltablue/earley, the 200-280x rows)

**Mechanism.** A named read (`Op::MemberRead` / `MemberCellLoad` + `MemberGuard`)
returns `Type::Unknown`, so a consuming `Op::Mul`/`Op::Add` emits the guarded
NaN-box sequence. If the read is speculated to be a `Number` (with a guard that
deoptimises when it is not), the result type becomes `Type::Number` and
`pass/unbox` lowers the arithmetic to raw `f64` (`mulsd`/`addsd`) with boxing
only at the boundary (`Canon`).

**Before you code — confirm the invalidation invariant.** The speculation must be
sound: a `MemberRead` typed `Number` is only valid if either (a) the value cell
carries a type/tag the `MemberGuard` validates, or (b) the no-bump value-cell
write refreshes the value but *always* bumps the generation on a type change
(number→string), so the guard's `(id, name, generation)` check catches it. Read
`crates/crux/src/object.rs` (`MemberValueCell`), `crates/runtime/src/ir.rs`
(member cell write path), and the `slag-property-writes` skill. **If a type change
can occur without a generation bump, this speculation is unsound — do not land
it; instead add the generation bump on type change first (its own slice).**

**Design.**
- In `opt/lift` or `opt/pass` (a new `pass/speculate_member_read.rs`), when a
  `MemberLoad`/`MemberRead` result feeds an arithmetic op and the warm value cell
  observed a `Number`, insert `Op::GuardType(read, Number)` and set the read's
  result type to `Type::Number`. Keep the existing `MemberGuard` (cell validity).
  On guard failure the body deopts (existing machinery); never trap.
- The `unbox` pass already converts `Number`-typed operands to raw `f64`; verify
  it emits `Canon` only where the value re-enters a `Value` word.
- Mirror any per-step-tier change (the per-step tier has no types, so this slice
  is opt-tier only; leave the per-step tier on the generic path).

**Correctness.** Guard, not trap. Speculation only when a warm cell has seen a
number (no blind speculation on cold/polymorphic reads). Add a test: a property
reassigned number→string mid-loop deopts and yields the right result in all
tiers.

**Measure / gate.** `raytrace`, `deltablue`, `earley-boyer` (expect a large drop
in `jit` time; `jit/jitless` should rise above ~2). **Gate on `richards`** and a
`deltablue` row alongside — the speculation must not regress the call/object mix.
Report the control with the variant.

### S2 — Element guard hoisting + dead-store elimination (targets array loops, navier/for-of/index_loop, the 3.5-4.3x rows)

**Mechanism.** In the opt IR a loop body emits a per-iteration element
`GuardType` (the element is a number / the array kind is dense) plus `FrameLoad`/
`FrameStore` of loop locals for deopt safety at that guard (**confirmed** in the
`index_loop` IR dump: `per iteration: frame_store 4, canon 2, int->value 8`).
If the array operand is loop-invariant (not stored anywhere in the loop) and its
element-kind check is monomorphic, hoist the kind guard out of the loop (once,
before the loop). With the guard gone, `pass/dce` + a new dead-store rule can
drop the now-dead per-iteration `FrameStore`s whose slot is not read before the
next store on any path.

**Design.**
- Extend `pass/licm.rs` or add `pass/hoist_element_guard.rs`: for an
  `ElementLoad` inside a loop whose array SSA value is defined outside the loop
  and not aliased by any `ElementStore`/call in the loop, lift the element-kind
  guard to the preheader. The bounds/index check stays per-iteration.
- Add dead-store elimination for `FrameStore` (extend `pass/dce.rs`): a
  `FrameStore(slot)` is dead if no `FrameLoad(slot)` and no deopt-able op and no
  `Effect` that observes `Heap::Slots` follows it on any path before the next
  `FrameStore(slot)`. **Only valid once the deopt-able guard it protected is
  hoisted** — a deopt reads the slots, so a store before a live guard is live.
- Verify with `JIT_DUMP_IR` that the per-iteration `frame_store`/`int->value`
  counts fall.

**Correctness.** Hoist only on a provably loop-invariant, non-aliased array. A
deopt inside the loop must still see current slots — if any deopt-able op
remains, keep the stores before it. Add captured/typed-array alias tests.

**Measure / gate.** `arrays/index_loop`, `arrays/for_of_dense`, `navier-stokes`.
Expect `index_loop` 3.5x → toward 2x, navier gains. Gate on the whole `arrays`
family result-identical and the test suite.

### S3 — Inlining: static callee resolution + specialization  (targets richards/deltablue, and direct_leaf)

**Mechanism (already diagnosed — `.notes/call-lane-diagnosis.md`).** The inliner
(`opt/pass/inline.rs`, `sites_from_feedback`) is feedback-driven and sees **0
call records** for a statically-known local call because `bench` compiles eagerly
before the interpreter's call-site probe records one (`SLAG_TRACE=inline`:
"0 call records, 0 with a callee id"). The fix is **static callee resolution**, not
a flag: a direct call to a hoisted function declaration whose binding is never
reassigned has a compile-time callee.

**Before you code.** The existing call-free splice measured richards' `run` loop
**38% slower** (the leaf lane's fused sequence beat the splice). Any new splice
must beat that. The landing gate is `direct_leaf` **and** an Octane `richards`
row in the same session — the micro-corpus does not contain the regressing shape.

**Design.**
- Certify: at `compile_counted`, for a `Step::Call` whose callee is an identifier
  bound to a function declaration, prove the binding is never assigned/`delete`d
  in the scope (the scope/certifier already knows mutability — find where
  `ScopeInfo` records it). If unassigned, resolve the callee `Function` id
  statically and feed it to `spliceable`/`try_inline` without needing feedback.
- Specialize: when splicing, type the callee's parameters from the call's
  argument types (`Op::Const`/known SSA types) so the spliced body's arithmetic
  is unboxed (compounds with S1).
- Keep the leaf lane for everything not statically resolvable.

**Measure / gate.** `calls/direct_leaf` (currently 11x), `calls/closure_capture`,
`richards`. Must beat the −38% richards regression the old splice caused.

### S4 — Allocation fast path  (targets raytrace/splay/earley construction)

**Mechanism.** `object_fast_create`/`array_fast_create`/`construct_args`
(`crates/runtime/src/ir.rs`, `crates/runtime/src/jit.rs`) do per-op work:
`current_realm()` + intrinsics prototype lookup + `JsObject` alloc + map +
`composite_child(names)` hash + a `RootScope` register per literal. `new Vector`
also runs the constructor body (per-step tier: property writes via helper).

**Design (measure before choosing).** First quantify: with S1 landed, is
construction still the residual? If so, targets in order of safety:
1. Cache the object prototype per realm (avoid the per-literal intrinsics lookup).
2. Reuse the `composite_child` shape across calls at a fixed site (per-site shape
   inline cache with a base-map guard) so the key-list hash is skipped.
3. Reduce rooting cost: a single `RootScope` for a run of literals in a body
   (careful — the `slag-gc-rooting` skill; a local buffer/vec is invisible
   without a scope).
4. Inline young-gen bump allocation only if the arena exposes a safe bump path
   (read `crates/crux/src/heap.rs` first; do not hand-roll rooting).

**Correctness.** Any rooting change is GC-critical — run `--gc-stress` and the
`slag-gc-rooting` audit. `object_fast_create`'s comment documents a real bug
(a literal swept mid-create). Do not remove a root scope without proving the
box cannot be collected across the intervening allocation.

**Measure / gate.** raytrace/splay `--gc-trace` (alloc count, pause) + score;
gate on the whole object family + test suite.

### S5 — Close the per-step/opt tier asymmetry (or retire the per-step tier for hot bodies)

**Mechanism.** `AssignMemberName` is 7.5M (per-step) vs 29 (opt) on raytrace: the
opt tier uses an inlined shape-checked store / warm cell; the per-step tier calls
the helper. `prefer_register_tier` sends much hot code to the per-step tier.

**Before you code — open question (§6):** why is the opt tier *not faster* than
per-step on raytrace despite this (the tier A/B was neutral)? Answer that first;
if the opt tier's extra guards/Canon cancel the win, fix those (ties into S1/S2).
If the opt tier is genuinely better, widen where it runs (route more bodies to
it) — but only after the S1/S2 wins make it pay.

**Design.** Either (a) port the warm-store/read cell to the per-step tier's
member ops, or (b) narrow `prefer_register_tier` so loop bodies that lift go to
opt. Decide by measurement, not by assumption.

---

## 5. Suggested sequencing / milestones

- **Milestone A (S1):** raytrace/deltablue/earley `jit` time drops, `jit/jitless`
  rises. This is the single biggest lever; do it first and gate on richards.
- **Milestone B (S2):** array loops `frame_store` per-iteration → ~0; index_loop,
  for_of, navier improve.
- **Milestone C (S3):** direct_leaf / richards with a splice that beats −38%.
- **Milestone D (S4/S5):** construction + tier asymmetry, guided by what A-C
  leave on the table.
- Re-run the full dashboard after each milestone; record it in
  `.notes/octane-dashboard.md` (same session, both engines).

---

## 6. Open questions the agent must answer before coding

1. **Value-cell invalidation (blocks S1).** Does a number→string property write
   bump the generation the `MemberGuard` validates? Confirm in
   `crates/crux/src/object.rs` + `crates/runtime/src/ir.rs`; if not, that bump
   is a prerequisite slice.
2. **Why is the opt tier not faster than per-step on raytrace** despite inlining
   member writes and fusing construct (`SLAG_TIER_GATE=0` was neutral)? Dump both
   tiers' CLIF for the raytrace inner loop and diff the hot block. This decides
   S5.
3. **How much of raytrace is construction vs property access?** Time `new Vector`
   alone (a micro-probe with opaque operands, not folded) before S4.
4. **Does the opt tier even engage for the hot Octane functions**, or does
   `prefer_register_tier` send them to per-step? `JIT_DUMP_CLIF` prints
   `%jit_opt_body` vs `%jit_body` per body — map which rows are which.

---

## 7. Traps already falsified here — do not repeat

- "The context-read helper is the closure cost" — it is ~1.5 ns.
- "Eliminating helper calls helps" — removing 18M/run was net-neutral.
- "GC is the raytrace cost" — ~6% of wall.
- "Deopt/refusal storms / compiled-never-executed" — 0 deopts, 0 refusals.
- "`arrays/index_loop` is a frame-slot problem" — it is already SSA; its cost is
  deopt spills + the element guard (S2).
- "The inliner just needs a flag" — it needs static callee resolution; the
  feedback path sees 0 records for an eagerly-compiled body.
- **A helper's call count is not its cost.** Price one call on the real row
  before cutting a helper.
- **Sort the helper census by count (field 3), not by index** — sorting by index
  and taking the tail shows the highest indices, not the biggest bills.

---

## 8. Files touched by the recent groundwork (context)

- `d8e52e5b` — inline capture-context read (`emit_context_slot_read` /
  `emit_context_read`, `EnvRecord` `#[repr(C,u8)]`, `DeclarativeEnv::run_len`,
  `crux::heap::gc_payload_offset`, seam `SLAG_CTX_WALK`).
- `.notes/octane-dashboard.md`, `.notes/call-lane-diagnosis.md`,
  `.notes/context-read-inline-walk.md` — the measurements above.
- `scratch/baseline_octane.py`, `scratch/timework.py` — ready-made harnesses.
