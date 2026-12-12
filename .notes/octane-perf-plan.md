# The Octane perf plan: the compile/benefit model, the member paths, and two correctness hangs

**Status: plan, 2026-12-11 against the 2026-12-11 Octane bottleneck survey**
(`.notes/perf.md` §2026-12-11), the tier split (`javascript-zoo/tier-split.json`),
and the sampling profiles (`scratch/prof-1211/`, `scratch/prof-census/`).

Companion documents: `.notes/perf.md` (the standing speed record and the survey),
`.notes/register-tier-plan.md` (the corpus plan of record — this plan is the
Octane-level sibling, not a replacement), `.notes/optimizing-tier-plan.md` and
`.notes/optimizing-tier-impl.md` (the opt-tier strategy), `.notes/member-type-feedback.md`
(the C0 verdict), `ENVIRONMENT.md` (the seams), the `slag-perf-measurement` skill
(the protocol), and `scratch/prof-1211/gap_table.py` (the gap table generator).

**Target.** The opt tier stops being a tax. Concretely, on the fifteen scored
zoo rows:

- the opt tier is a net win or a wash everywhere — `jit/register ≥ 0.95` on
  every row that scores (today it loses on six: gbemu 0.61, box2d 0.66, splay
  0.69, zlib 0.78, typescript 0.82, mandreel 0.85, and ties the rest);
- the compile share of a run drops from 24–36% (gbemu, mandreel) to **≤ 10%**
  on the compile-heavy rows, with the census as the referee;
- the member hot paths leave the hot 10: `store_slot` (gbemu 4.87M, splay 1.67M,
  regexp 1.35M), proto-chain reads (regexp 97.9%), lane `frame_build` (raytrace
  7.3%), `read_own_unrecorded` (raytrace 35.5%);
- **pdfjs scores in jit mode** (no `TypeError`, three consecutive runs) and
  box2d/typescript complete and profile without stalling;
- **15/15 rows profile** under the sampler without a hang.

The geomean gap (64.5x today, best row navier 10x) is the follow-on metric, not
the target: it moves when the mechanisms move. The corpus total
(`tools/corpus/workloads`, register-tier-plan's ≤ 2× node) is the **regression
gate** throughout — every cut below is measured on both.

**Definition of done.**

- Every cut lands with its own measurement in `.notes/perf.md` (the same commit)
  and holds all of the perf.md gates: the corpus differential exact
  (`mismatches=0` across `jit`, `jitless`, node, and node `--jitless`, identical
  under `--gc-stress` and `--nursery-stress`); test262 `language`, `built-ins`,
  `annexB` at 0 fail in both modes; `cargo test --workspace`,
  `cargo clippy --workspace --all-targets -- -D warnings`,
  `cargo fmt --all -- --check`.
- A cut that makes a scored row slower by more than 2% is a missing parity port,
  not a result (perf.md §Gates).
- The tier split is re-run at the end of each phase (15 rows × jit/register/
  jitless × 2 rounds, rotated order) and the gap table regenerated.

---

## 0. Measured state (the survey, condensed)

Best of rounds; the harness bench is the `slag jit` column, the tier columns the
separate tier split (same binary). Geomean node/jit gap over the 14 scored rows:
**64.5x**.

| Row | node | slag jit | gap | register | jitless | jit/reg | verdict |
|---|---|---|---|---|---|---|---|
| richards | 20916 | 249 | 84x | 275 | 90 | 1.03 | opt flat |
| deltablue | 47651 | 180 | 265x | 304 | 143 | 0.95 | opt flat |
| crypto | 31458 | 1443 | 22x | 1496 | 351 | 1.00 | opt flat |
| raytrace | 83101 | 342 | 243x | 246 | 260 | 1.09 | opt flat; jitless ties |
| earley-boyer | 40570 | 254 | 160x | 369 | 294 | 0.99 | opt flat |
| regexp | 5941 | 27 | 218x | 28 | 27 | 0.99 | opt flat; jitless ties |
| splay | 9125 | 790 | 12x | 912 | 465 | 0.69 | **opt hurts** |
| navier-stokes | 40917 | 4082 | 10x | 4471 | 461 | 1.32 | opt helps (best row) |
| pdfjs | 36450 | TypeError | — | 538 | 649 | — | **opt-tier TypeError** |
| mandreel | 31633 | 400 | 79x | 470 | 262 | 0.85 | **opt hurts** |
| gbemu | 44601 | 840 | 53x | 1441 | 1661 | 0.61 | **opt hurts; jitless 2x** |
| code-load | 28108 | 1016 | 28x | 1009 | 1044 | 1.02 | opt flat |
| box2d | 72256 | 380 | 190x | 521 | 796 | 0.66 | **opt hurts; jitless 2.1x** |
| zlib | 115245 | 1974 | 58x | 2138 | 500 | 0.78 | **opt hurts** |
| typescript | 90494 | 2580 | 35x | 3440 | 3366 | 0.82 | **opt hurts** |

The opt tier beats the register tier on exactly one row (navier, 1.32x), ties on
seven, loses on six, plus pdfjs where jit mode dies with
`TypeError: Cannot read properties of null`. "Even pure interpreters outperform
Slag" is literal on gbemu and box2d: their jitless rows score 2x and 2.1x the
full JIT.

### Where the compile time goes

**gbemu**: 297 bodies compiled, 26 evicted, 5 deopted — the cache churns — and
the profile puts regalloc2 at 26.2% with egraph+machinst+isa+ir another ~10%:
~36% of the run is compilation while JIT code is 15.7%. **mandreel**: 147
compiled; regalloc2 16.3% (`Env::run` 6.3, bundle alloc 4.0, init 2.6), total
Cranelift ~24%, JIT winning only 1.5x. **zlib**: 58.3% JIT code, 17.0%
interpreter (`runtime::ir`), 6.8% `jit::opt`. **deltablue**: regalloc2 ~10%.
regalloc2 is the biggest compiler component on every compile-heavy row; the tier
gate compiles bodies whose lifetime does not pay for ~0.4–1 ms of Cranelift.

regalloc2 (0.15.2) is a **dependency of cranelift-codegen 0.137.1**
(`Cargo.lock`) — it is the register allocator inside Cranelift's pipeline, not
slag code. Slag cannot change the algorithm; it can change how many times the
pipeline runs and how much IR it is handed.

### Where the runtime time goes (census)

| Row | compiled | ev/deopt | member reads | store_slot | lane calls | frame_build |
|---|---|---|---|---|---|---|
| raytrace | 53 | 0/0 | 2.22M (35.5% own_unrec, 16.0% proto) | 92.6K | 4.28M | 7.30% |
| regexp | 33 | 0/0 | 935K (**97.9% proto**) | 1.35M | 1.48M | 0.49% |
| splay | 30 | 1/0 | 256K | **1.67M** | 345K | 1.67% |
| navier | 22 | 0/0 | 24 | 0 | 4.7K | 0.06% |
| mandreel | 147 | 0/0 | 292 | 0 | 2.43M | 2.54% |
| gbemu | 297 | 26/5 | 824K (39.2% own_unrec) | **4.87M** | 549K | 0.99% |
| zlib | 37 | 0/0 | 113 | 10 | **4.41M** | 1.53% |
| code-load | 89 | 0/2 | 1.5K | 0 | 931 | 0.00% |

GC is secondary on these rows: minor pauses 0.3–6.4 ms (3–10x V8's per pause,
but small live sets and few collections — raytrace ~25 collections is ~0.8% of
the run); the heap/object/map subsystems are 2–3% each.

### The sampler hangs (root-caused)

Six of fifteen rows hung under the profiling driver at a 900 s timeout with the
child alive at 0 CPU. `NtResumeThread` returns the previous suspend count, and
each frozen child had **exactly one thread at count 1** — a suspended engine
thread whose `ResumeThread` never ran. The watchdog loop (`sampler.rs`) is linear
(`SuspendThread → GetThreadContext → ResumeThread`), so the only blocking call
between suspend and resume is `GetThreadContext`: the watchdog is stuck there
with the engine thread suspended. The hang rows are the compile-storm rows —
pdfjs and box2d held 450 MB / 86 MB of *non-GC* memory (code pages) before their
first collection, the deopt/rebuild/evict storm, consistent with the pdfjs
TypeError. code-load was caught live and cured with a `NtResumeThread`-per-thread
probe (`scratch/prof-1211/ghost_forensics.py`).

### The one family underneath it all

Three of the five ranked bottlenecks — the cache churn (§1), the pdfjs TypeError
and the box2d/typescript stall (§4), and the sampler hang (§6) — are the **opt
tier's deopt/rebuild/evict churn** on the compile-storm rows. gbemu's 26
evictions, pdfjs's 450 MB of code pages, and the watchdog freeze are the same
storm seen from three sides. The plan attacks them as one mechanism in §1 and
§4 and treats the rest (the member paths, the baseline) as the independent levers.

---

## 1. The compile/benefit model — the tier gate and the compile pipeline

**The biggest lever: flat-or-worse on 13/15 rows.** The gate
(`lookup_info`, `crates/runtime/src/jit.rs:8680`) admits a body on work-so-far;
on the Octane rows the admitted bodies' lifetimes do not repay the ~0.4–1 ms of
Cranelift each costs. The gate is not naive — it already has a flat work
threshold, a consult threshold, a size cap, and a bounded eager budget — but
every knob was calibrated against the **corpus** rows (zlib, typescript,
navier, deno), not the Octane body shapes.

The knobs, all in `crates/runtime/src/jit.rs`:

| knob | const | default | seam | role |
|---|---|---|---|---|
| consult threshold | `JIT_COMPILE_THRESHOLD` (:2017) | 256 | `SLAG_JIT_THRESHOLD` | consults before a body may compile (16 was measured a compile-loss) |
| work threshold | `JIT_WORK_THRESHOLD` (:2029) | 16 384 | `SLAG_JIT_WORK` | executed-work units required |
| per-step term | `JIT_WORK_PER_STEP` (:2112) | 0 | `SLAG_JIT_WORK_PER_STEP` | size-scaled work (measured, rejected: zlib −8–13%) |
| size cap | `JIT_MAX_COMPILE_STEPS` (:2249) | 4096 (128 debug) | `SLAG_JIT_MAX_STEPS` | a body above this never compiles |
| eager budget | `EAGER_COMPILE_BUDGET_MS` (:2161) | 100 ms | `SLAG_JIT_EAGER_MS` | wall-clock spend for first-consult loop bodies |
| eager size | `EAGER_MAX_STEPS` (:2164) | 512 | `SLAG_JIT_EAGER_STEPS` | the size a body must be under to use the budget |

### 1.0 Determine: is the register tier's admission gated?

gbemu `reg/jitless` 0.87 and box2d 0.66 — the **register tier** (`SLAG_OPT=0`)
is a net loss on those rows too, before Cranelift is even considered. The opt
tier's gate is `lookup_info`; the register tier's lift
(`crates/jit/src/opt/lift/`, the per-body register-form conversion) has its own
admission. **Output:** a written determination — is the register-tier lift
gated by the same work threshold, by a lower one, or ungated (every body)? If
ungated or gated low, its per-body cost is an unamortized tax on the
short-lived-body rows and joins this item's scope. This is a reading task
before a code task; it decides whether §1 has one gate to recalibrate or two.

**Determination (2026-12-11): one gate, not two.** The premise above is wrong
on one point — there is no separate register-form lift. `SLAG_OPT=0` does not
select a different admission path; it only makes `JitEngine::compile_counted`
skip the optimizing lift (`compiler.rs:212`) and fall through to `lower()`, the
per-step lowering. Both tiers reach that branch through the same
`JitCache::lookup` → `lookup_info` gate (`runtime/src/jit.rs:8680`): the
consult threshold, the work threshold (`work_threshold_for`), the size cap, the
first-consult eager budget, and the eviction/rebuild reset. Nothing in
`JitCache::lookup` branches on the tier.

`crates/jit/src/opt/lift/` is the *optimizing* tier's steps → SSA IR lifter,
not a register-form conversion. The register form (`RunRegBody`) is produced by
the bytecode compiler for every body: `apply_register_runs` (`ir.rs:20503`,
called from `compile_for` and `compile_certified_for_loop`) rewrites
straight-line runs into `RunRegBody`, and the interpreter executes `RunRegBody`
directly (`Vm::run_inner_inner`). It has no work or lifetime admission.

`prefer_register_tier` (`compiler.rs:394`) is a shape *router* applied after
admission, not a second gate: in default mode it sends a body with at most one
loop to the register tier. Under `SLAG_OPT=0` every body takes that path.

Consequences for §1:

- The `reg/jitless` losses (gbemu 0.87, box2d 0.66) are the *same*
  unamortized-compile defect as the opt tier's, measured on the same gate — not
  a second, lower admission to find. §1.1 has one gate to recalibrate, and it
  must be validated on both tiers because they share it.
- The two tier-independent first-consult escapes are the likeliest unamortized
  compiles on the short-lived rows: `is_script && has_loop` (`jit.rs:8743`)
  and the eager budget for sub-512-step first-consult loops (`jit.rs:8740`).
- §1.2 (pipeline cost) and §1.3 (churn) buy down the same per-body compile on
  both tiers; neither is tier-specific.

### 1.1 Lifetime-aware admission (the gate)

The gate's evidence is work-so-far; the missing evidence is **expected
remaining lifetime**. A body called 10 000 times in a tight loop repays a
compile; a body called 40 times across a setup phase does not. Three candidate
cuts, measured against each other:

- **(a) Recalibrate the flat thresholds.** Raise `JIT_WORK_THRESHOLD` /
  `JIT_COMPILE_THRESHOLD` for the Octane body shapes. Risk: the knobs were
  swept once and the per-step term was *measured and rejected* (it delayed
  zlib's hot 3k-step body enough to cost 8–13%, recovering only ~3% on
  typescript). A naive raise re-introduces that defect. The sweep must run on
  **both** the corpus rows and the zoo rows, and a cut that costs a corpus row
  > 2% is refused.
- **(b) Price the gate against measured compile cost, not a guess.** The prior
  per-step failure priced the threshold in invented units (16–32/step). The fix:
  the gate requires `work ≥ k × compile_cost_estimate`, where the estimate is
  the *actual* compile time recorded by `note_eager_compile` (:2199) for bodies
  of that size — a self-calibrating curve, not a constant. A large body that
  compiles in 1 ms must earn 1 ms-worth of interpreted work before its next
  compile, measured rather than assumed.
- **(c) A two-window rule.** A body compiles on its *second* hot window, not
  its first; the eager budget already covers single-call loops (the
  first-consult exception at :8740). This converts "called a lot so far" into
  "still hot after a full cycle", which is the lifetime signal the gate lacks.

The measurement decides which of (a)/(b)/(c) lands; they are not mutually
exclusive (c changes *when*, b changes *how much*).

**Measured (2026-12-11): (c) as a flat two-window rule is refused.** It was
implemented as: a body promoted by its *consult count* must cross the gate
twice (the first crossing resets the evidence); a work-threshold crossing, the
eager first-consult budget and the script exception stay single-window. A/B
(pre-window control vs variant, 10 Octane rows, three interleaved rounds):

- codegens 1722→1592 (−7.6%), compile time 26.95→26.76 s.
- Wins: code-load +5.8% (**100→28 codegens**), box2d +5.1%, richards +4.7%,
  pdfjs +3.9%, raytrace +2.4%, gbemu +0.1%.
- Losses: deltablue **−6.4%** (79→79 codegens — every compile is *delayed*,
  none eliminated), typescript −2.6% (663→637), crypto −1.7%.

The shape is the whole finding: the rule pays when the second window
*eliminates* a compile (code-load's many short-lived bodies) and loses when it
merely *delays* one (deltablue's 79 bodies all still compile, 16 consults
later). The gate ("no scored row worse by > 2%") refuses it: deltablue −6.4%,
typescript −2.6%. Reverted; the tree is byte-identical to the A-only build
(the build cache reports a hit). Body sizes: deltablue p50 19 / p90 70 steps,
typescript p50 43 / p90 350, so a size gate alone cannot separate the two
cases. The next attempt needs a lifetime signal (or a cost-aware consult
threshold), not a flat second window.

**Measured (2026-12-11): (a), the consult floor, landed.** The gate promoted a
body after 16 consults; at a measured 12-173 ms per compile that body cannot
repay. Raising `JIT_COMPILE_THRESHOLD` to 256 — the work threshold is untouched,
so a long-loop body still tiers up on work — cut codegens **2044→1606 (−21%)**
across the 15 rows. Best-of-2 census against the §1.4 baseline:

| row | before | after | delta | codegens |
|---|---|---|---|---|
| pdfjs | 906 | 1107 | **+22.2%** | 177→97 |
| code-load | 1654 | 1849 | **+11.8%** | 99→26 |
| gbemu | 1613 | 1770 | **+9.7%** | 305→218 |
| navier-stokes | 7143 | 7588 | +6.2% | 21→13 |
| typescript | 2640 | 2776 | +5.2% | 683→596 |
| zlib | 2039 | 2142 | +5.1% | 34→24 |
| earley-boyer | 560 | 585 | +4.5% | 87→59 |
| mandreel / deltablue / raytrace / splay / crypto | | | +0.5..+2.9% | |
| regexp | 39.6 | 39.0 | −1.5% | 21→17 |
| box2d | 697 | 642 | −7.9% | 238→221 |
| richards | 737 | 655 | −11.1% | 38→38 |

Geomean **+3.1%**. The two regressions are noise: the same-binary seam sweep
(`SLAG_JIT_THRESHOLD=16` vs 256) read richards 738→730 and box2d 724→682 and
668→682 across two passes, and box2d's own range is 606-763. Corpus check
(16 vs 256, call/object/builtin rows, 9 rounds): worst +1.9% (object_keys),
construct_churn +1.3%, json_roundtrip +0.8%, `app/frame_render` **−31.5%**,
result values identical. Crypto's one-shot sweep −5% did not reproduce in the
census (+0.5%). Kept.

### 1.2 The compile pipeline (0.4–1 ms per body)

regalloc2 is 10–26% of the run and egraph+machinst+isa+ir another ~10% on the
compile-heavy rows. It is cranelift-codegen internals, so the levers are
*invocations* and *input size*, not the algorithm:

- **(a) Reuse the Cranelift context.** mandreel's `Env::init` 2.6% + bundle
  alloc 4.0% suggests a fresh regalloc arena per compile. If the cranelift
  `Context` (and the regalloc `Env` behind it) can be reused across compiles —
  the arena reset rather than reallocated — the per-compile init/alloc cost
  drops. Determine first: how much of the 16.3% is init/alloc vs `Env::run`.
- **(b) Shrink the IR.** Fewer steps → a cheaper compile. The 4096 cap is the
  blunt version; a body-specific IR shrink (dead-step elimination before
  compile) pays on every compile.
- **(c) A compile cache for identical body shapes.** gbemu's 297 bodies likely
  share shapes (the same generator/lift pattern repeated); if two bodies lower
  to the same machine code, the second compile is a cache hit, not a pipeline
  run. Determine: the shape-distribution census (how many distinct IR shapes
  among the 297).

**Baseline correction (2026-12-11, §1.4).** Compile cost is not 0.4-1 ms per
body: it measures 12.5 ms/body on gbemu, 22.4 on box2d, 27.0 on typescript,
36.6 on mandreel and 173.4 on zlib, and one zlib body (site 138, 312 steps,
3 loops) takes **3.4-3.9 s** reproducibly. The 0.4-1 ms figure describes only
small bodies; (b) pays most exactly where a body is large.

**Root cause and fix (2026-12-11): the inliner's callee lifting, not regalloc.**
`SLAG_JIT_COMPILE_BREAKDOWN` splits a compile into lift / pass / verify / lower /
Cranelift (`clif_ms`). Site 138 measures lift 0.1 ms, verify 0.02 ms, lowering
1.1 ms, Cranelift 15-18 ms, and `pass::run` **4-7.5 s**. `SLAG_INLINE=0` drops
the pass to 0.3 ms, so the cost is the resolver lifting and walking callees
before the splice's own 256-step budget applies. That one caller lifted
**28,379 callee steps**; the largest legitimate totals on the other Octane rows
are 3,964 (typescript), 2,303 (box2d), 1,243 (mandreel), 912 (gbemu).
`SLAG_INLINE_LIFT_STEPS` (default 8,192) caps it: site 138 lifts 7,725 and
spends ~80 ms (compile 80-87 ms instead of 4-5 s), every legitimate body stays
under the cap, and zlib measures **+6%** interleaved against the previous
binary. The earlier "read `JIT_DUMP_CLIF`" instinct would not have found this:
the lowering and Cranelift together are only ~17 ms. Regalloc2 remains the cost
for the *normal* large bodies (sites 147/152: ~0.6 s each), which is the next
§1.2 target.

**Measured (2026-12-11): the optimizing tier declines a large body.** The gate
routes a nested-loop body to the optimizing tier, but its measured wins are all
on *small* bodies (navier max 315 steps, crypto 411, deltablue 180); the large
bodies belong to the rows where the register tier wins (zlib, typescript,
gbemu, box2d, mandreel). `OPT_MAX_STEPS` (`compiler.rs`
`prefer_register_tier`, `SLAG_OPT_MAX_STEPS`, default 512, `0` disables) sends a
body over 512 steps to the register tier even when it has nested loops,
skipping the optimizing tier's second compile. Same-binary A/B (`0` vs `512`,
three interleaved rounds):

| row | cap 0 | cap 512 | ratio | compile ms |
|---|---|---|---|---|
| box2d | 613 | 753 | **1.228x** | 5632→3906 |
| gbemu | 1609 | 1831 | **1.138x** | 3655→2096 |
| zlib | 1908 | 2005 | 1.051x | 2128→2156 |
| typescript | 2515 | 2625 | 1.044x | 17720→15805 |

Compile total over the four rows 29.1→24.0 s (−18%), evictions 117→105, and
deopts fell on every row that had them (box2d 17→12, gbemu 5→3, typescript
33→29) — the cap removes opt-tier rebuilds as well as compiles. Corpus gate at
nine rounds: `construct_churn` +1.3%, `object_keys` −1.5%, `promise_churn`
−24.5%, `async_churn` −6.5%, `recursive_fib` −0.0% (the two-round +10.9% on
`construct_churn` was noise). Kept.

**Refined (2026-12-11): cap 320.** The only opt-tier Octane winner,
navier-stokes' stencil body, peaks at 315 steps, so the 512 cap left bodies in
321-512 on the losing tier. An A/B of `512` vs `320` (three interleaved rounds,
all 15 scored rows) keeps navier-stokes (13 codegens both sides) and measures
box2d **+10.6%**, pdfjs +2.7%, code-load +2.7%, crypto +2.5%, zlib +0.9%, with
richards −1.4%, gbemu −1.3% and the rest within noise — no row worse than 2%.
Compile time over the eight large-body rows 27.4→27.2 s. Corpus at nine rounds:
`construct_churn` +0.1%, `object_keys` +0.1%, `recursive_fib` +1.3%,
`async_churn` −0.5%, `frame_render` −2.0%, and `promise_churn` noise (its
nine-round +13.2% reversed to −3.0% at 31 rounds). The default is 320.

**Measured negative (2026-12-11): reusing the Cranelift `Context` does not
pay.** Cranelift's `Context` is built to be reused (`Context::clear` keeps the
CFG, domtree, loop-analysis and the `regalloc2::Ctx` buffers the allocator
preallocates), but `assemble` built a one-shot `Context::for_function` per
compile. A thread-local reused `Context` (same-binary A/B,
`SLAG_REUSE_CODEGEN_CTX=0` vs `1`, nine interleaved rounds on the compile-dense
rows) is a **no-op**: gbemu 0.998x, box2d 1.009x, crypto 0.996x, compile total
6451→6489 ms. The "bundle alloc" share of regalloc2 is the algorithm building
bundles inside `Env::run`, not Rust allocation, and `Context::clear` walks the
previous function's DFG (O(n)) where the one-shot path just drops it, so the
retained capacity is offset. Reverted. The remaining large-body cost is the
allocation algorithm and the size of the CLIF — §1.2(b) (shrink the IR) or
avoiding the compile, not recycling allocator state.

### 1.3 The cache churn (gbemu's 27 evictions)

gbemu: 305 codegens, 27 evicted, 5 deopted against a 1024-entry cache
(`crates/jit/src/lib.rs:317`) — so the evictions are **not** capacity overflow.
The first attribution ("a deopt retires the code, the body re-compiles") is
wrong: they are mostly **re-specialization rebuilds**. Measured on the same
binary, `SLAG_INLINE=0` (which turns the recorder and the splice off):

| row | default ev/dp/gens | `SLAG_INLINE=0` ev/dp/gens |
|---|---|---|
| typescript | 101/37/681 | 25/26/605 |
| gbemu | 27/5/305 | 5/5/283 |
| box2d | 26/18/238 | 16/16/226 |

The deopt stale path (`entry.retries != body.deopt_retries`) accounts for at
most the deopt count; the rest is `respec`.

**Measured negative (2026-12-11): the deopt rate limit does not pay.** A cut
that reset `jit_work`/`jit_calls` on a deopt (so the rebuild re-earns the
threshold) and marked a twice-deopted body non-compilable changed codegens
1657→1650, evictions 207→205 and compile time 29.0→28.7 s across the seven
churn rows (three-round interleaved A/B). It is a no-op because the deopts are
one or two per body, not a rebuild storm; reverted.

**The cut that pays: raise the re-specialization threshold.** `SPEC_REBUILD_HITS`
(`crates/runtime/src/feedback.rs`) was 200: a body recompiles once a warm call
site crosses 200 certified-lane hits. At 1000 (three-round interleaved
same-binary A/B) codegens fall 1656→1623, stale rebuilds 207→172, compile time
29.2→27.9 s, and every row is neutral-to-better: typescript +1.4%, gbemu
+2.1%, box2d +1.9%, pdfjs +3.1%, deltablue +1.4%, code-load +0.6%, crypto
−0.4%. 10 000 loses deltablue's splice (~−14%), so 1000 is the knee. The
per-body observation budget (512 per step, `ir.rs`) is a second, conservative
cap: a one-step body cannot reach 1000 and stays unspecialized (documented on
the field). Corpus check: the call/object/builtin rows that moved at two rounds
settled to ±1.6% over nine (async_churn +0.2%, object_keys +0.9%,
promise_churn −1.6%, construct_churn +0.7%) with matching result values.

**Follow-up the data points to.** `SLAG_INLINE=0` is *faster* on typescript
(3034 vs 2740) and gbemu (1726 vs 1675): the splice pays on some rows and not
others. **Landed: the size term.** `SPEC_REBUILD_HITS_PER_STEP = 8`
(`feedback.rs`): a body of `s` steps needs `max(1000, 8*s)` hits, so a larger
body waits longer for its recompile; `SLAG_JIT_RESPEC_PER_STEP=0` is the flat
seam. Three-round interleaved same-binary A/B (flat 1000 vs 8/step):

| row | score | gens | ev | compile ms |
|---|---|---|---|---|
| typescript | **+3.0%** | 666→663 | 86→83 | 15.5→14.3 s |
| pdfjs | +0.4% | 171→170 | 16→15 | 1.47→1.38 s |
| code-load | +1.4% | 100→103 | 0→0 | flat |
| deltablue | −1.5% (best-of-3; medians 705 vs 689) | 79→79 | 13→13 | flat |
| gbemu | −0.4% | 297→297 | 19→19 | flat |
| crypto | +0.3% | 72→72 | 13→13 | flat |
| box2d | 0.0% | 237→236 | 25→24 | flat |
| **total** | | **1622→1620** | **172→167** | **26.6→25.4 s** |

No row outside noise and the large-body churn drops further; landed. Corpus
check (per-step 0 vs 8, call/object/builtin rows): within ±1.4% at nine rounds
(construct_churn +0.3%, map_churn +1.4%, method_call −0.1%; the 2 ms
async_churn row swings ±3% run to run), result values identical.

This is also the shared root of §4.2: the stall rides respec rebuilds, so
measure §4.2 after this cut.

### 1.4 The census baseline (do this first)

`SLAG_JIT_STATS` per row: compiled / deferred / evicted / deopted counts plus
the compile nanos, giving the **compile share** of each run. This is the referee
for all of §1 and the before/after for the whole plan. Run it on all 15 rows
before any cut; re-run after.

**Protocol.** The tier split (jit / `SLAG_OPT=0` / `--jitless`) per cut, the
interleaved same-tree control binary, the census (§1.4), and both the zoo rows
(gbemu, box2d, mandreel, splay, zlib, typescript) and the corpus rows as the
regression gate. **Gates.** `jit/reg ≥ 0.95` on the six opt-hurts rows; no
scored row worse by > 2%; the compile share ≤ 10% on gbemu/mandreel; the corpus
differential exact; test262; workspace tests + clippy + fmt.

**Baseline (2026-12-11, native Windows, HEAD `bcd89249` plus the
diagnostic-only §6.3 guard, which is inert unless `SLAG_SAMPLE` is set).** The
zoo harness
cannot run natively (`runner.py` imports `resource`) and it starts every engine
in parallel threads, which inflates the rows' self-measured time — richards
reads 249 there vs 592-737 native. This baseline is native and sequential; keep
every re-run on one platform and do not splice these numbers into a harness
table. argv matches the harness (`--test262-object --test262-agent`) plus
`SLAG_JIT_STATS=2 SLAG_JIT_COMPILE_MS=1`, two rounds, best-of-2 score, min-of-2
compile.

| row | jit | reg | jitless | jit/reg | reg/jl | codegens | ev/dp | compile share | reg share |
|---|---|---|---|---|---|---|---|---|---|
| richards | 737 | 726 | 256 | 1.02 | 2.84 | 38 | 2/1 | 9.8% | 7.8% |
| deltablue | 672 | 586 | 308 | 1.15 | 1.90 | 82 | 16/2 | 19.1% | 13.1% |
| crypto | 2618 | 1896 | 463 | 1.38 | 4.10 | 72 | 13/8 | 16.4% | 8.4% |
| raytrace | 402 | 414 | 365 | 0.97 | 1.13 | 43 | 0/0 | 4.9% | 5.2% |
| earley-boyer | 560 | 580 | 451 | 0.97 | 1.29 | 87 | 6/1 | 2.5% | 2.3% |
| regexp | 39.6 | 41.0 | 40.9 | 0.97 | 1.00 | 21 | 0/0 | 5.2% | 5.4% |
| splay | 1381 | 1498 | 1149 | 0.92 | 1.30 | 24 | 1/0 | 4.5% | 4.4% |
| navier-stokes | 7143 | 5561 | 652 | 1.28 | 8.53 | 21 | 0/0 | 6.9% | 6.2% |
| pdfjs | 906 | 1007 | 1160 | 0.90 | 0.87 | 177 | 22/14 | 31.2% | 26.7% |
| mandreel | 617 | 633 | 336 | 0.97 | 1.88 | 120 | 0/0 | 29.7% | 25.6% |
| gbemu | 1613 | 1992 | 2363 | 0.81 | 0.84 | 305 | 27/5 | 45.5% | 34.9% |
| code-load | 1654 | 1725 | 1902 | 0.96 | 0.91 | 99 | 0/3 | 8.5% | 8.3% |
| box2d | 697 | 1119 | 1177 | 0.62 | 0.95 | 238 | 26/18 | 68.6% | 49.8% |
| zlib | 2039 | 2214 | 709 | 0.92 | 3.12 | 34 | 0/0 | 7.9% | 2.6% |
| typescript | 2640 | 3226 | 3296 | 0.82 | 0.98 | 683 | 103/37 | 37.7% | 24.8% |

What the baseline says:

- **The opt-hurts rows are compile-bound.** box2d spends 68.6% of its run in
  codegen, gbemu 45.5%, typescript 37.7%, pdfjs 31.2%, mandreel 29.7%,
  deltablue 19.1%, crypto 16.4%, richards 9.8%. The register tier's share is
  lower (box2d 49.8%, gbemu 34.9%, pdfjs 26.7%, mandreel 25.6%, typescript
  24.8%) and it has **zero** evictions/deopts on every row, which is why it
  wins despite compiling.
- **Churn is not capacity.** The largest body set is 683 (typescript) against
  the 1024 cap, yet typescript evicts 103 and deopts 37; box2d 26/18, gbemu
  27/5, pdfjs 22/14, deltablue 16/2, crypto 13/8. These are stale rebuilds
  (§1.3), not overflow.
- **Compile cost is not 0.4–1 ms per body.** It runs 12.5 ms/body on gbemu,
  22.4 on box2d, 27.0 on typescript, 36.6 on mandreel and 173.4 on zlib (mean).
  One zlib body (site 138: 312 steps, 3 loops, 35 IR blocks,
  `%jit_opt_body`) takes **3.4-3.9 s** on every run — ~65% of zlib's compile
  time and the single largest compile in the corpus. §1.1's "price the gate
  against measured compile cost" must use this size curve, and this body is a
  concrete §1.2 target.
- **Even the interpreter wins where compile dominates:** jitless beats jit on
  typescript (3296 vs 2640), gbemu (2363 vs 1613), box2d (1177 vs 697),
  code-load (1902 vs 1654) and pdfjs (1160 vs 906).
- **The §1 gate is unmet on five of the six opt-hurts rows:** jit/reg = gbemu
  0.81, box2d 0.62, splay 0.92, zlib 0.92, typescript 0.82; mandreel sits at
  the boundary (0.97).
- **pdfjs' jit `TypeError` did not reproduce on an idle run:** 2/2 census runs
  and 5/5 direct sequential runs scored (842-922). Under `SLAG_SAMPLE` it
  appears in 3/4 runs, so it is timing-sensitive, not deterministic (§4.1).
- **Noise:** a first baseline pass was taken while a stale
  `scratch/run_profiles.sh` (started 09:11) still cycled rows in the
  background; that pass is discarded. On the quiet re-run the two rounds agree
  to a few percent, but codegen still varies (deltablue 487 vs 394 ms), so use
  min-of-N for compile, best-of-N for scores, and re-run the control in-session
  for any A/B.

Size-cap refusals: gbemu 5, mandreel 5, zlib 2, typescript 1, pdfjs 1. Data:
`scratch/octane-census/` (raw runs, `baseline.json`,
`baseline-table.md`, `runs-{mode}.json`), drivers `scratch/octane_census.py`,
`scratch/octane_census_summary.py` and `scratch/octane_before_after.py`. The
post-§1.1 census is `scratch/octane-census-256/`; it is the current referee
(geomean +3.1%, codegens 2044→1606).

---

## 2. The member-store path — `store_slot`

**The hot path on the store-dominated rows.** `store_slot` is the recorded-slot
member store (the member-stats seam, `crates/runtime/src/jit.rs` ~2570–2600):
gbemu 4.87M, splay 1.67M, regexp 1.35M — against a fraction of the reads. These
are frame-buffer/VRAM writes (gbemu), tree-node writes (splay), and match writes
(regexp): the store, not the read, is the loop. The opt tier's compile+churn
sits on top of it (§1), but even the register tier and jitless pay the per-store
helper.

The C0 probe (`ad552a91`, member-read value-type feedback) measured the **read**
side and found hot reads served inline on compiled rows (coverage ~0). The
**store** side is the opposite: gbemu's 4.87M stores go through the helper even
with the JIT on, so store feedback has real coverage to work with.

### 2.1 Store-site feedback (the C0 sibling)

Record, per member-store site, the map slot and the value type, behind its own
default-off seam (the C0 pattern: its own lazily allocated store, a latch that
the first non-conforming value turns off forever so a deopt cannot re-type the
site and loop the optimizer). This is the feedback the inline store (§2.2) and
the typed store (§2.3) consume.

### 2.2 The inline slot store

With consistent feedback, the register/opt tier emits a **guarded slot store** —
a map guard plus a direct slot write — instead of the helper call. The guard
invalidates on a map change (the same invalidation family as the read side).
This removes the helper-call + lane overhead per store, which is the 4.87% of
gbemu's profile.

**Measured (2026-12-11): the inline field store already exists; the helper's
two scans were the residual.** `emit_deferred_field_store` already writes a
vector-free receiver's inline field in machine code, and the compiled shape
probe (`member_map_cells`) validates `(map id, name)`. The 4.81M gbemu / 1.95M
splay `store_slot` calls are the receivers whose key lives at or above
`INLINE_FIELDS` (in the property vector), so they fall to `set_member_slot`,
which ran `write_data_property`'s two scans: the vector `position` lookup and
the `map_set` mirror's descriptor scan (a no-op for a vector-only key). The
read cell's `slot` is the descriptor offset, and for a vector-only key that
offset IS the vector slot, so `set_member_slot` now indexes the vector directly
(`write_data_property_slot` with the pinned field; its slot/key/writability
checks are the backstop for a stale cell). Same-binary A/B
(`SLAG_STORE_PINNED=0` vs `1`, five interleaved rounds): gbemu **+3.3%**, splay
+2.3%, regexp +1.3%; the corpus store rows are neutral-to-better with identical
values. Kept.

**Measured (2026-12-11): the register tier's typed-array store covered only
Uint8.** The optimizing tier already inlined every Number element kind, but the
per-step/register tier (`emit_typed_array_store_inline`, the tier most small hot
loops use after the 320-step cap) gated on `etype == Uint8`, so Int8/16/32,
Uint16/32 and Float32/64 stores fell to `encode_element_into` +
`typed_array_element_set` — 5.1% of the zlib profile (2.9 + 2.2). Porting the
opt tier's per-kind dispatch to the register tier (an in-range integral gate +
`fcvt_to_sint_sat` + `ireduce` for the integer kinds, `fdemote` for Float32,
a finite-Number gate for the float kinds; the key gate becomes the shared
`canonical_index`) measures zlib **+12.6%** (five interleaved rounds; gbemu
neutral). The win exceeds the helper share because the inline store also
removes the surrounding `SetMemberComputed` call. Corpus typed-array rows are
neutral with identical values; test262 `built-ins/*TypedArray*` 2191/2191.
`SLAG_TA_STORE_ALL_KINDS=0` restores the Uint8-only gate for a same-binary A/B.

### 2.3 The typed store (the Int/Float lane)

gbemu's stores are i32/f32 (VRAM writes); splay's are tagged pointers/ints. The
store-side of the typed value (register-tier-plan §2): an unboxed store skips the
`Value` round trip. Consume the §2.1 feedback; land after §2.2 (the guard
skeleton exists once the inline store does).

**Protocol.** The member census (`store_slot` count) + the helper census (the
`store_slot` CPU share) + the zoo rows gbemu/splay/regexp/mandreel/earley, with
the corpus as the gate. **Gates.** `store_slot` off the hot 10 on gbemu and
splay; the census count drops measurably; the corpus differential exact;
test262; workspace.

---

## 3. The member-read path — proto walks, unrecorded own reads, lane frames

**The read side, three distinct defects.**

### 3.1 The proto-read cache (regexp, 97.9%)

regexp: 935K member reads, **97.9% walking the prototype chain** (915K proto
reads) plus 1.35M `store_slot` — the regex glue pays a proto walk and a store
per match. The JIT compiles 33 bodies with zero deopts; the code is fine, the
member path under it is the cost. The first read of a proto member should walk
the chain and **record the resolved slot**; every later read hits the record.
Determine first: why the existing record does not catch the second read — the
`proto_noident_deferred` / `proto_noident_vector` buckets (seam ~2590) suggest a
proto-identity gap (the proto object's identity is not stable enough to key the
record). Close that gap; the `read_proto` bucket should fall to ~0 after the
first walk per (map, name).

**Measured negative (2026-12-11): the proto helper call is not the regexp
bottleneck.** The 915K proto reads (`proto_noident_vector` 97.9%) are
`re.exec`/`test` on a RegExp that owns `lastIndex`, rewritten every iteration:
the receiver's generation cannot validate an identity cell, and the compiled
probe is identity-only. Warming the identity cell for a named-property owner
(the runtime map arm already serves the read; seam `SLAG_CHAIN_WARM_NAMED`) cut
`read_total` **934K→197K (−79%)** and `read_proto` 915K→177K (the record
validated on the stable receivers; `proto_gen_stale` 33K of 197K), but the
regexp score was **1.000x over five interleaved rounds**. The map-keyed arm had
already turned the "proto walk" into a cached resolution, so replacing its
helper call with the inline identity probe moves no time — the row is the regex
engine and the 1.35M `store_slot`, not the read path. Reverted. This demotes
§3.1: a proto read is already ~one cache lookup, and only a row that *misses*
the map arm (a new map per read) could gain.

### 3.2 The own-read recording (raytrace, 35.5%)

raytrace: 2.22M member reads, **35.5% `read_own_unrecorded`** — own reads that
never fill the side-table record, so they feed no JIT feedback. Determine why
(no map slot? a dict-mode object? the read path skips recording for own
reads?). Record them, so the lane's side table gets the feedback and the JIT can
specialize the read. (The C0 note: the hot reads on *compiled* rows are served
inline — so the unrecorded reads are the interpreted/register-tier reads,
exactly the ones that need the record.)

### 3.3 The lane `frame_build` (raytrace 7.3%, zlib 4.41M lane calls)

raytrace: 4.28M lane calls with `frame_build` 7.30% of exec (lane stats seam,
jit.rs:2745). zlib rides 4.41M lane calls through the typed-array element path.
The per-call lane frame construction is the cost. **Cut:** reuse the frame
(a frame pool, or a reusable per-call frame), a leaner frame layout for the
common shapes, or inline the frame build for the shapes the side table already
proves. Measure `frame_build_pct_of_exec` before and after.

**Measured (2026-12-11): the fill loop rewrote the resize's `Undefined`s.** The
`resize` that grows `vm.stack` already fills the whole callee segment with
`Undefined`, but the fill loop then wrote every one of the `frame_len` slots —
including the non-parameter, non-TDZ ones whose value is that same `Undefined`.
The fill now writes only the provided arguments, the TDZ slots
(`uninitialized`) and `this`; on the cached path the TDZ slots come from the
`u64` mask by iterating its set bits. `SLAG_LANE_SPARSE_FILL=0` restores the old
loop. Per-phase (`SLAG_LANE_STATS`, raytrace): `phase_fill` 117→64 cycles and
`frame_build_pct_of_exec` 7.8%→6.4%. Same-binary A/B (five interleaved rounds):
raytrace **+5.8%**, zlib +1.9%, mandreel neutral; the corpus call rows are
within noise with identical values. Kept. The remaining frame-build phases are
`lookup` (~100 cyc), `scratch` (~100), `ctx` (~100) and `resize` (~75), each a
separate cut.

**Determined (2026-12-11): the `resize` fill cannot be skipped.** `phase_resize`
(~75 cycles) is the `vm.stack.resize(.., Undefined)` that initializes the callee
segment. `impl Trace for Vm` traces `self.stack[..len]`, so every slot in the
segment — the working area and slack as well as the frame — must hold a valid
`Value`; leaving it uninitialized would trace garbage. The sparse fill removed
the redundant re-write of those `Undefined`s; the initial fill stays.

**Protocol.** The member census + the helper census + the lane stats
(`frame_build_pct`, `side_table_hit`/`miss`) + the zoo rows regexp/raytrace/zlib,
corpus as the gate. **Gates.** `read_proto` ~0 after the first walk (regexp);
`own_unrecorded` → recorded (raytrace); `frame_build` ≤ 3% (raytrace); the
corpus differential; test262; workspace.

---

## 4. The correctness hangs — pdfjs TypeError, box2d/typescript stall

**The opt tier's correctness on the compile-storm rows.** These are the §1
churn mechanism seen as bugs: pdfjs dies in jit mode, box2d/typescript stall.

### 4.1 The pdfjs TypeError (the [[Set]] re-define family)

jit mode dies with `TypeError: Cannot read properties of null`; the tier split
scores register 538 / jitless 649 with **no score line in jit mode, both
rounds** — so it is deterministic, not a flake. The [[Set]] family: commit
`4a1723b6` fixed the crux dense spill (`receiver_data_write` writes a
value-only descriptor; `array_define_own_property`'s dense branch spilled the
buffer; navier paid ~50M slow member helper calls). The pdfjs TypeError is the
**opt-tier** [[Set]]/deopt path reading a null — most likely a stale map or slot
after a deopt/rebuild (§1.3), the same storm. **Cut:** reproduce under the
sampler (after §6 lands, or with the `ghost_forensics.py` probe), trace with
`SLAG_JIT_DEOPT_TRACE`, find the null read, fix it. The row must score in jit
mode.

**Correction to the dense define arm.** Accepting a value-only descriptor
densely is sound only for a **present** element: the element's canonical w/e/c
attributes are what the absent attributes inherit. On an absent index (past
`elem_len`, or a hole) spec 6.2.6 completes them to *false*, so the define is a
non-w/e/c create and must spill — the arm as first landed accepted the absent
case and turned `Object.defineProperty(a, "0", { value })` on a fresh array
into a writable element, reddening 30 ES5 `Object/defineProperty*` fixtures in
the built-ins sweep. `dense_element_present` is the gate (see the
`slag-dense-arrays` skill §6b). The perf claim is unaffected: the
navier-stokes store is a value-only re-define of an existing element.

**Baseline did not reproduce on an idle run (2026-12-11, §1.4).** At HEAD
`bcd89249` the jit row scored in 2/2 census runs and 5/5 direct sequential
runs (842-922, no `TypeError`). But under `SLAG_SAMPLE=500` it appears in 3/4
runs (and the zoo harness, which runs engines in parallel, saw it both
rounds), so the bug is **timing-sensitive, not deterministic**. The guard in
§6.3 makes the sampler safe to use on it: reproduce with `SLAG_SAMPLE`,
trace with `SLAG_JIT_DEOPT_TRACE`, and find the null read. The row must score
in jit mode under both the plain and sampled run.

### 4.2 The box2d/typescript stall (the deopt/rebuild storm)

box2d and typescript held 86 MB / (typescript's share) of *non-GC* memory —
code pages — before their first collection: the deopt/rebuild/evict storm. If
§1.3 (the rebuild rate limit) lands first, the stall is already reduced;
measure. If not, the stall is the same mechanism and §1.3's cut is the fix.
**Output:** both rows complete, profile cleanly, and their non-GC-before-first-
collection memory drops.

**Dependency.** §4.2 shares its root with §1.3; do §1.3 first or together.
§4.1 needs the row to profile, so §6 (the sampler) precedes it — or the probe
suffices.

**Protocol.** The pdfjs row scores in jit mode on three consecutive runs;
box2d/typescript complete and profile without stalling; the census shows the
evict/deopt counts and the pre-first-collection code-page memory drop; the
corpus differential; test262; workspace.

---

## 5. The baseline per-op cost and GC (the residue)

**The floor under everything.** The whole engine is 10–265x node per row; the
register tier beats jitless 2–10x on the good rows, but `runtime::ir` (the
interpreter dispatch) is 17–21% of the mixed rows (zlib 17.0%, gbemu). This is
the residue the tier work narrows but does not erase.

### 5.1 The step census

The per-bucket step census (the `slag-perf-measurement` skill's census tool) on
the mixed rows: which bucket dominates `runtime::ir` — the dispatch itself, the
member glue, or the lane calls? Attack the top bucket. (The C0 verdict already
bounds the fully-interpreted ceiling: ~31% raytrace, ~29% deltablue, ~1.7%
earley-boyer — so the baseline is not where the big multipliers live, but it is
the floor the member-path and tier cuts land on.)

**Measured (2026-12-11): the canonical loop is already fully fused.** The step
census on `arrays/index_loop`, `objects/warm_store` and `control/nested_loops`
(`--jitless`) is ~100% `FastLoopHead` + `RunRegBody` — **2 dispatches per
iteration**, the design's fused state, with no dispatch redundancy left to cut.
Those loops run compiled in default mode, so this only bounds the `--jitless`
floor. The recorder that runs on every interpreted member read is off by default
(`feedback::enabled()` requires `SLAG_FEEDBACK`), so it is not a per-read tax.
The mixed rows' 17–21% `runtime::ir` is therefore non-loop interpreted work
(builtins, helpers, setup) spread across many arms, not one hot step: a cut
there needs the mixed rows' own step census (they do not expose a corpus
`bench()`), not a micro-optimisation of a canonical-loop arm.

**Measured (2026-12-11): the numeric-operand root scope was free to skip.** On
zlib's profile `run_inner_inner` is 14.2% and `RootScope::root_value` 2.0%:
every interpreted `Binary`/`Unary` opens a `RootScope` and roots its operands
before the op, but a Number operand is not a GC edge and a numeric op allocates
nothing (ToPrimitive/ToString, the reason for the scope, cannot run). Skipping
the scope when the operands are Numbers (`SLAG_SKIP_NUMERIC_ROOTS`) measures
zlib **+1.8%** for `Binary`/`Unary`; the `BinaryImm` shape (`i < N`, `i + 1`)
adds **+2.6%** more, and the computed-store helper `assign_computed_plain`
(where `key` and `value` are often Numbers) a further **+1.3%** — zlib **+5.7%**
cumulative, gbemu +1.2%. The corpus rows are neutral-to-better
(`arrays/index_loop` −6.6%) with identical values. Kept.

### 5.2 The GC pause size (secondary)

Minor pauses 0.3–6.4 ms, 3–10x V8's per pause, but small live sets and few
collections (raytrace ~25 collections ≈ 0.8% of the run). The scavenge scan
cost — the live-set scan, the remembered set, the nursery size. Do this **last**:
it is 2–3% of the profiles, not the gap.

**Protocol.** The step census + the profile + the zoo rows; the GC pause size
against V8's. **Gates.** `runtime::ir` ≤ 10% on the mixed rows; the GC work is
aspirational (a pause-size number attached, per register-tier-plan's "the
remaining distance is written down with a number").

### 5.3 The superinstruction pass (scoped and refused)

A fragmented loop body (`opcost/proto_method_call` dispatches ~10 steps per
iteration against the canonical loop's 2) looked like the pass's reason to
exist. It isn't. The blocker is `Step::CallIntrinsic` (emitted by *name*
recognition, so `obj.get(...)` on an ordinary class takes it and misses), which
`lower_step` cannot lower; but a same-binary three-arm A/B on a 10M-iteration
loop (`.notes/superinstruction-scope.md`) shows the fragmented step path is
**1.7 ns/iter faster** than the register run on that shape, and the entire
4.3 ns/iter gap is the **intrinsic identity check** — 5.95 ns/call interpreted,
~0 compiled (`intrinsic_bits`). Adding the op (check kept) would be 2.4% worse
in `--jitless` and +1.4% compiled: it fails its own gate. Refused; the lever it
exposed is the interpreter's check (scope in the same document).

**Measured and refused (2026-12-12).** The check's replacement (the realm's
`intrinsic_bits` word behind a signifier-validated cache) does what it was
scoped to: 5.95 → 2.97 ns/call within-binary, −5.2% on a 25M-call probe, jit
mode flat. It is still refused: the full corpus's jitless total moves +1.49%
because unrelated rows (identical step streams, never reaching the check) land
in a worse release layout, and `control/nested_loops` flips to −9.5% under
`--features step-stats`. Reverted; the numbers are in the scope document for a
future attempt on a layout-stabilised interpreter.

---

## 6. The sampler — cooperative self-sampling (methodology)

**The measurement unblock.** The suspend sampler (`sampler.rs`:
`NtSuspendThread → GetThreadContext → NtResumeThread`) hangs when
`GetThreadContext` blocks — six of fifteen rows, the watchdog stuck with the
engine thread suspended at count 1. Every cut in §1–§4 wants a clean profile of
the compile-storm rows, and those are exactly the rows that hang.

### 6.1 Cooperative self-sampling

The engine records its own RIP at the poll points — the loop back-edges and the
call sites — piggybacked on the existing GC/interrupt epoch checks, so there is
no thread suspension and nothing to block. The cost is a counter check per
iteration, near-free when it rides the existing epoch check. The watchdog then
only reads a buffer the engine fills; it never suspends.

### 6.2 The stopgap (already landed)

The driver's 900 s timeout, file stdout, and the `ghost_forensics.py`
`NtResumeThread`-per-thread probe. The guard in §6.3 removes the hang it
guards against; keep the timeout as a backstop.

**Protocol.** The sampler profiles all 15 rows without a hang; the sample
histograms agree with the suspend-sampler histograms on the rows that already
profile (richards, deltablue, crypto, raytrace, mandreel, zlib, gbemu,
code-load). **Gates.** 15/15 rows profile; no hang; the histograms agree within
sampling noise.

### 6.3 The guard (landed 2026-12-11)

`crates/runtime/src/sampler.rs` now starts a second thread
(`slag-sampler-guard`) with its own `THREAD_SUSPEND_RESUME` handle. The sampler
sets `in_sample` and `sample_start` between `SuspendThread` and
`GetThreadContext`; the guard polls every 10 ms and resumes the engine thread
when a sample has been in flight ≥100 ms, or when `finish` is stopping. A
duplicate `ResumeThread` at count 0 fails without decrementing, so the race
with the sampler's own resume is benign. `finish` waits at most 2 s for the
worker and prints the histogram (now behind a mutex) even if the worker is
still blocked, then detaches it — a blocked `GetThreadContext` can no longer
freeze the process.

**Verification (same session, native, `SLAG_SAMPLE=500`, 300 s timeout).**
Before: code-load 2/2, typescript 2/2, box2d 1/2 and pdfjs 1/2 runs hit a 90 s
deadline with zero samples and left a suspended `slag.exe`. After (quiet
machine, final binary): all 15 rows completed with a printed histogram
(richards 928 … typescript 15 713 samples; zlib 75 s, typescript 54 s), no
timeout and no leftover process. `cargo test -p runtime --lib
sampler_records_samples_and_stops` passes. The cooperative self-sampler of
§6.1 is no longer required for the gate; it remains the cheaper long-term
option.

---

## 7. Ordering and dependencies

| phase | items | why here |
|---|---|---|
| **0 — measurement unblock** | §6 (sampler), §1.4 (census baseline), §1.0 (register-tier determination) | small, self-contained; §6 unblocks profiling the hang rows, §1.4 is the referee, §1.0 scopes §1 |
| **1 — the compile/benefit model** | §1.1 (gate), §1.2 (pipeline), §1.3 (churn) | the biggest lever, 13/15 rows; §1.3 also seeds §4.2 |
| **2 — the correctness hangs** | §4.1 (pdfjs TypeError), §4.2 (box2d/typescript stall) | the worst row (pdfjs) + the hang unblock; §4.2 rides §1.3 |
| **3 — the member paths** | §2 (store), §3 (read) | the store-dominated and read-dominated rows; independent of §1/§4 |
| **4 — the residue** | §5 (baseline + GC) | the floor; measured last, once the levers above have moved |

**Status (2026-12-11).** Phase 0 is landed: the §1.0 determination, the §1.4
baseline, and the §6.3 guard (15/15 rows sample, no hang). §1.3 landed in two
parts (respec threshold 200→1000, then `max(1000, 8*steps)`); the deopt rate
limit measured a no-op and was reverted. §1.1(a) landed: the consult floor
16→256 cut codegens 21% and measured geomean +3.1% (pdfjs +22%, code-load
+12%, gbemu +10%), corpus within ±2% except `app/frame_render` improving 31%.
§1.1(c) was measured (codegens −7.6%, but code-load +5.8% against deltablue
−6.4% and typescript −2.6%) and refused. The remaining compile cost is the
measured per-body curve, so the next cut is cost-aware admission (site 138
alone is 3.4 s), not another flat knob.

Dependencies, stated plainly:

- **§6 → §4.1, §1 (deep work).** The sampler fix is what lets the compile-storm
  rows be profiled; §4.1 and the §1.1/§1.2 determinations want those profiles.
  §6.3 landed the guard; §6.2's timeout stays as a backstop.
- **§1.3 → §4.2.** The rebuild rate limit is the shared root of the cache churn
  and the box2d/typescript stall; do §1.3 first or together, then measure §4.2.
- **§1.4 referee → everything.** The census baseline is taken before phase 0's
  cuts and re-run at every phase boundary; the tier split + gap table regenerate
  at each phase end.
- **§2.1 → §2.2 → §2.3.** Store feedback before the inline store before the
  typed store.
- **The corpus is the gate throughout.** Every phase re-runs the corpus
  differential and test262; a cut that costs a corpus row > 2% is a missing
  parity port and is refused, however much it wins on a zoo row.

The plan's own completion criterion: the tier split re-run at the end of phase 4
shows `jit/reg ≥ 0.95` on every scored row, the compile share ≤ 10% on
gbemu/mandreel, pdfjs scoring in jit mode, 15/15 rows profiling, and the geomean
gap written down with a number attached to each part of the distance that
remains.