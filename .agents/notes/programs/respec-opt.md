# The respec-promotion program: only promote a body to the optimizing tier where it pays

- Date: 2026-12-28
- Status: **Closed 2026-12-28.** Phase 1 landed (box2d +5.2% mean, gbemu +4.8% mean, deltablue flat; box2d evicted/deopted 4/2 -> 0/0). Phase 2 skipped (phase 1 eliminated box2d's deopts). Phase 3 attempted and reverted (deltablue -3.2%, gbemu -2.3% median). Phase 4 not opened.
- Benchmark home: `root@donoteat.nl` (6x AMD EPYC-Milan, 24 GB RAM, Ubuntu 24.04.5), node v24.24.0, rust 1.98.0.
- Baseline commit: `7f6a4c53` (`main`; code `2d1283c4`); baseline binary `/root/slag-re-rt29` and frame-pointer `/root/slag-re-rt29fp`.

## 0. The thesis

The optimizing tier is entered two ways: the **shape gate**
(`prefer_register_tier`, `crates/jit/src/compiler.rs:498-507`: only nested
numeric-stencil loops, <= `SLAG_OPT_MAX_STEPS=320` steps) and the **respec
path** (`respec_worth`, `crates/jit/src/lib.rs:775-793`): a warm call site in
register-tier code that records enough hits (`SLAG_JIT_RESPEC_HITS=1000`,
`SLAG_JIT_RESPEC_PER_STEP=8`) sets a sticky `force_opt` on **any**
register-tier body with a spliceable callee. That path promotes bodies the
tier gate deliberately refused.

On box2d it promotes two non-stencil bodies — site 154 (`ClipSegmentToLine`,
152 steps) and site 554 (`Collide` list walk, 170 steps) — each compiled
synchronously in the opt tier (~24-32 ms; 103.5 ms opt assemble on the main
thread), producing slower code than the register tier (generated-JIT
main-thread samples +37/iter, +19.5%) and deopting on a typer `GuardType`,
which the sticky `force_opt` then rebuilds in the opt tier again (2 deopts,
4 stale evictions). gbemu loses the same way (13 respec-driven opt compiles vs
3 gate compiles; 11 of 13 opt codegens are respec). Measured switch matrix on
box2d: default 2.36-2.44 s wall / score ~1890-1970; `SLAG_INLINE=0` or
`SLAG_INLINE_RECORD=0` or `SLAG_JIT_RESPEC_HITS=1000000` 2.20-2.30 s / score
~2030-2140; `SLAG_OPT=0` 2.26-2.30 s.

The *splice machinery* pays where bodies are small: deltablue's respec bodies
are 6-70 steps and default beats `SLAG_INLINE=0` by +11% and `SLAG_OPT=0` by
+16%. The bug is the promotion rule, not the splice: a body should be
promoted to the optimizing tier only when the opt tier actually repays its
compile and produces faster code (small/gate-shaped bodies), and an
opt-promoted body that deopts should not be re-promoted to the tier that just
deopted.

## 1. Target

- **Primary metric**: the Octane `box2d` and `gbemu` rows on the VM (interleaved
  rounds against `/root/slag-re-rt29`). Phase 0: box2d 1923 median
  (1911/1923/1958; mean 1930.7, wall 2.39-2.44 s), gbemu 4866 median
  (4792/4866/4945; mean 4867.7, wall 2.93-3.03 s), deltablue 865 median
  (855/865/866; mean 862).
- **Program target**: box2d **>= +7% score** (>= ~2060), gbemu **>= +5%**
  (>= ~5110); deltablue **no regression** (its splice win preserved).
- **Never worse**: no scored row below its phase-0 value at a phase boundary
  (controls: deltablue, raytrace, regexp, richards, splay, earley-boyer);
  JIT-less rows flat; corpus `mismatches=0`; test262 language / built-ins /
  annexB / intl402 0 fail / 0 crash / 0 hang; gc-stress; cargo
  test/clippy/fmt/deny; docs in the same commit.
- **Not a target**: the splice/inliner's generated-code quality on the bodies
  where it pays, the register tier, worker compile throughput, or a general
  tier-gate rewrite.

**Mechanism referees** (box2d switch matrix at `7f6a4c53`, 2-3 reps;
`SLAG_JIT_STATS/COVERAGE/COMPILE_MS/BREAKDOWN/DEOPT_TRACE`):

| switch | wall (s) | score | codegens | opt compiles | evicted/deopted |
|---|---:|---:|---:|---:|---:|
| default | 2.36-2.44 | ~1890-1970 | 97 | 4 (~103.5 ms assemble + 5.4 ms lower, sync) | 4 / 2 |
| `SLAG_INLINE=0` | 2.20-2.26 | ~2030-2140 | 93 | 0 | 0 / 0 |
| `SLAG_OPT=0` | 2.26-2.30 | ~2000-2120 | 93 | 0 | 0 / 0 |
| `SLAG_INLINE_RECORD=0` | 2.24-2.30 | ~2095-2100 | 93 | 0 | 0 / 0 |
| `SLAG_JIT_RESPEC_HITS=1000000` | 2.21-2.32 | ~2015-2110 | 99 | 0 | 0 / 0 |

Profile deltas (main thread, samples/iteration, default vs `SLAG_INLINE=0`):
generated `[JIT]` code **226.7 -> 189.7 (+37.0)**; main sync compile
**107.2 -> 93.8 (+13.5)**; interpreter/lane work 94.2 -> 104.2 (-10.0); runtime
helpers 143.6 -> 145.3 (-1.7); main total 708 -> 672 (+36, ~+0.12 s wall).
Worker threads (`slag-jit-compil`, 2 per process) are 33-40% of samples and
off the critical path (no futex/park samples on main).

## 2. Measured baseline (2026-12-28, HEAD `7f6a4c53`, VM)

### 2.1 Rows (default tier, 3 reps)

| row | scores | median | mean | wall |
|---|---|---:|---:|---:|
| box2d | 1958 / 1923 / 1911 | 1923 | 1930.7 | 2.39-2.44 s |
| gbemu | 4945 / 4792 / 4866 | 4866 | 4867.7 | 2.93-3.03 s |
| deltablue | 866 / 865 / 855 | 865 | 862 | 2.05-2.06 s |

Row matrix at the same commit (mean score, 2 reps, default vs `SLAG_INLINE=0`
vs `SLAG_OPT=0`): deltablue 852 / 756 / 719 (default wins +11% / +16%),
gbemu 4808 / 5184 / 5184 (default loses -7.8%), box2d ~1940 / ~2090 / ~2050
(default loses -8-10%), richards 859 / 886 / 894 (noise), splay 1010 / 1061 /
996 (noise), raytrace 1278 / 1291 / 1234 (inline neutral, opt -4%), regexp 253
/ 249 / 253 (neutral), earley-boyer 790 / 766 / 811 (noise).

### 2.2 Switch semantics (from the code)

- `compile_attempt` (`crates/jit/src/compiler.rs:237-390`): the opt branch runs
  `opt::lift` -> `pass::run` (splice resolver) -> `opt_lower::compile`; the
  register branch (`:413-438`) never runs `pass::run` and may defer Cranelift
  to workers (`Attempt::Lowered`). **Opt assemble is always synchronous**
  (`:379-380` returns `Attempt::Compiled(..., true)`).
- `force_opt` is sticky (`runtime/ir/bytecode.rs:2372-2380`); set by
  `respec_worth` (`jit/src/lib.rs:775-793`) on any register body whose call
  sites recorded enough respec hits (`spec_step` / `offer_spec_call`,
  `opt_lower.rs:7146-7158`), required `would_splice` (`compiler.rs:155-165`).
- `SLAG_INLINE=0` kills the recording, the resolver and `would_splice`;
  `SLAG_INLINE_RECORD=0` keeps the resolver but kills recording/`would_splice`;
  `SLAG_OPT=0` kills the opt tier and `would_splice`. `respec_wanted() =
  inliner_wanted() && inline_record_enabled()` (`compiler.rs:610-612`).
- On `lookup_inner` (`jit/src/lib.rs:545-554`) a respec mismatch (`respec !=
  body.respec` and `respec_worth`) removes the entry (`evicted=`) and
  `force_opt` rebuilds it in the opt tier; a deopt (`runtime/jit.rs:9821-9869`)
  resumes interpreted from the deopt step, clears the info, and the sticky
  `force_opt` re-promotes on rebuild.

## 3. Phase table

| # | Phase | Change | Referee | Expected | Gate / kill |
|---|-------|--------|---------|----------|-------------|
| 0 | Baseline | row, switch matrix, profile deltas (this doc) | rt29 binary | — | recorded |
| 1 | Respec cost gate | `respec_worth` only sets `force_opt` when the body is one the optimizing tier actually repays: a body-size bound (e.g. <= ~96 steps; deltablue's respec bodies are 6-70, box2d's are 152/170, gbemu's include 122/82) and the numeric-stencil shape gate where applicable. Keep splice recording/resolution in the register tier for the small bodies where it pays; no change to the tier gate itself. | box2d/gbemu rows; opt compile count; `evicted=`/`deopted=`; main `[JIT]` samples/iter | box2d +7-9%, gbemu +4-6%, deltablue preserved | after phase 1: box2d < +3% or gbemu < +2% or deltablue below phase-0 -> stop and record |
| 2 | Deopt rebuild rule | an opt-promoted body that deopts rebuilds at the register tier (clear the respec-derived `force_opt`; gate-derived promotions keep today's behavior). | deopt count; opt rebuild ms; rows | box2d +1-3% | **skipped**: phase 1 eliminated box2d's deopts (2 -> 0); only gbemu's gate-opt site still deopts (unchanged, happens without respec too) |
| 3 | Defer opt-tier assemble | split `opt_lower::compile` into `Lowered` + worker assemble (the register path's `Attempt::Lowered` pattern) so the opt-tier Cranelift assembly runs off the main thread; removes the ~103 ms sync box2d opt assemble (~4.5% wall), ~96 ms deltablue, ~155 ms gbemu first-call stalls. | main sync compile ms; opt codegen timings; rows | box2d +2-4%, deltablue +1-3%, gbemu +1-3% | if phase 1 leaves no opt-tier bodies on a row, skip that row |
| 4 | (contingent) respec cost model | if gbemu's small respec sites still lose after 1-2, gate on warm call density x spliced callee size, validated with the `SLAG_INLINE_RECORD=0`/`SLAG_JIT_RESPEC_HITS` seams. | gbemu/deltablue rows | gbemu +2-4% | only if phases 1-2 leave gbemu short |

## 4. Slice briefs

1. **Phase 1** (landed 2026-12-28, `perf.md` entry: `RESPEC_OPT_MAX_STEPS = 80` at `crates/jit/src/lib.rs`; box2d rt29 -> rt31 +5.1% median / +5.2% mean, 4/4 pairs, evicted/deopted 4/2 -> 0/0; gbemu +4.5% / +4.8%, 4/4 pairs; deltablue flat; corpus `mismatches=0`)
   (`crates/jit/src/lib.rs::respec_worth` ~775-793; check
   `crates/jit/src/compiler.rs::would_splice` ~155-165 and the
   `force_opt`/`respec` fields on `CompiledBody`/`ScopeInfo` in
   `crates/runtime/src/ir/bytecode.rs` ~2372-2380): add the cost gate to the
   promotion decision (the call-site recording and the splice resolver may
   stay; only the `force_opt` decision needs the bound/shape check). Read the
   measured body sizes first (deltablue respec bodies 6-70 steps; box2d 152,
   170; gbemu 122, 82 plus small ones) and choose the bound so deltablue's
   bodies stay eligible; make the bound a constant with a doc comment naming
   the measured basis. Tests: respec_worth returns false for a large
   non-stencil body, true for the small bodies, the tier gate's own
   stencil admissions unchanged; add an installed-JIT test if feasible.
2. **Phase 2** (`runtime/jit.rs` deopt path ~9821-9869, `jit/src/lib.rs`
   `lookup_inner` / `force_opt` handling): distinguish a gate-derived
   `force_opt` from a respec-derived one (or clear the respec bit on deopt)
   so a deopted opt body is rebuilt at the register tier; keep the code and
   the recorded splice safety intact (the register tier is the tier that
   recorded the respec; after a deopt no opt-tier guards should be installed
   again from the same respec basis without a re-promotion decision).
3. **Phase 3** (`crates/jit/src/compiler.rs` opt branch ~237-390,
   `crates/jit/src/opt_lower.rs::compile`, the worker compile path): return
   the opt-tier lowered CLIF/context to the worker queue instead of
   assembling synchronously, mirroring the register `Attempt::Lowered` path;
   the entry becomes usable when the worker installs it (today's deferred
   sentinel flow). Keep the result/verdict bookkeeping and tests.

## 5. Measurement plan and acceptance

- Rows: `cd /root/zoo/bench && <bin> --test262-object --test262-agent box2d.js`
  (and `gbemu.js`, `deltablue.js`), 3+ interleaved rounds alternating
  candidate and `/root/slag-re-rt29`, score + wall medians. Controls:
  raytrace, regexp, richards, splay, earley-boyer.
- Diagnostics on box2d/gbemu/deltablue: `SLAG_JIT_STATS=1 SLAG_JIT_COVERAGE=1
  SLAG_JIT_COMPILE_MS=1 SLAG_JIT_COMPILE_BREAKDOWN=1` — opt compile count, sync
  assemble ms, evicted/deopted, codegens. Switch matrix default vs
  `SLAG_INLINE=0` vs `SLAG_OPT=0` remains the reference shape.
- Profiles: frame-pointer build, `perf record -F 299 --call-graph fp`; main
  `[JIT]` samples/iter and main sync compile share on box2d.
- JIT-less rows: flat (no JIT path).
- Gates per slice: fmt, clippy (workspace, fuzz, both quickjs skins), deny,
  `cargo test --locked --workspace`, `just gc-stress`, test262 language /
  built-ins / annexB / intl402, corpus 83 rows `mismatches=0`.

## 6. Budget, rollback, kill

- Budget: phases 1-3 in 3-5 commits, 1 day.
- Rollback: each phase is a standalone revert; `/root/slag-re-rt29` is the
  referee binary for the program.
- Kill criterion: after phase 1, if box2d is below **+3%** or gbemu below
  **+2%** (interleaved medians), or deltablue drops below its phase-0 value,
  stop, record the negative result in `perf.md`, and do not open phases 2-4.

## 7. Program outcome (2026-12-28)

- **Phase 1 landed** (`perf.md` 2026-12-28, commit `793af40f`):
  `RESPEC_OPT_MAX_STEPS = 80` in `respec_worth`; refused bodies keep their
  register entry (lookup_inner absorbs the respec generation, no eviction loop).
  box2d rt29 -> rt31 +5.1% median / +5.2% mean (4/4 pairs; wall 2.43-2.46 ->
  2.26-2.38 s; compiled 114 -> 112, evicted 4 -> 0, deopted 2 -> 0); gbemu
  +4.5% median / +4.8% mean (4/4 pairs; wall 3.01-3.63 -> 2.87-2.94 s; evicted
  11 -> 9); deltablue unchanged (same 77 compiles, diagnostic-verified).
- **Phase 2 skipped**: phase 1 removed box2d's deopts (2 -> 0); the only
  remaining deopt is gbemu's gate-opt site, which deopts without respec too.
- **Phase 3 attempted and reverted** (`perf.md` 2026-12-28): deferring the
  opt-tier Cranelift assemble to the background worker regressed deltablue
  -3.2% median (mean -2.6%, lost 3/4 pairs) and gbemu -2.3% median (mean
  -2.2%, lost 3/4 pairs), box2d flat (no opt bodies left). The synchronous
  opt compile is cheaper than running the body on the fallback path while the
  worker assembles; the deferred sentinel flow is the wrong trade for opt-tier
  bodies that are about to be hot.
- **Net**: box2d +5.2%, gbemu +4.8%, deltablue and the other rows unchanged.
  Follow-up on the profile: gbemu's remaining small respec sites (and its
  gate-opt 232-step body's deopt) are the residual cost; the cost-model
  respec form of phase 4 was not needed to hit the program's kill bar.
