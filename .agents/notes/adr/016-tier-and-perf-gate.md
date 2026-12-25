# ADR 016 — A body compiles only past a work/consult gate and within a step cap, its tier is chosen by shape, and a perf change is judged per row against a referee

- Date: 2026-12-12
- Status: Accepted — the work gate, the size cap, and the by-shape tier router are landed and
  default-on; the per-row acceptance rule is the standing gate. Lifetime-aware admission landed
  2026-12-17 as a size-scaled work gate (executed-step accounting, no consult floor).

## Context

A Slag compile costs real time (the `JIT_COMPILE_THRESHOLD` doc records 12-173 ms per body, replacing an
earlier ~0.4 ms estimate), so compiling every loop body taxes short-lived bodies: `typescript` spent ~62% of
its run in codegen under the old first-consult policy (`JIT_WORK_THRESHOLD` doc). The engine needs a *when*:
a body must earn its compile. Two forces also make a raw wall-clock comparison meaningless — rows drift
~15-20% between runs of the same binary, and a whole-corpus total swings ±20% through one row (`head-let`,
±90 ms of 2400 ms) (skill, intro and "Do not judge on the corpus total"). That forces a *what counts as a
regression*: a protocol that does not read host load or native layout as an engine change.

The Octane survey (`.notes/octane-perf-plan.md` §0) is the case in point: the optimizing tier is flat-or-worse
on 13/15 scored rows (gbemu 0.61, box2d 0.66, splay 0.69, zlib 0.78, typescript 0.82, mandreel 0.85; pdfjs
dies with a `TypeError`), and the note's determination (§1.0) is that this is *one* gate admitting bodies
whose lifetime does not repay the compile — not a second, lower admission. The plan's header is "status:
plan", but its §7 records what landed.

## Decision

**When to compile (the tier gate).** `lookup_info` (`crates/runtime/src/jit.rs`) defers a body unless
its interpreted work reaches `work_threshold_for(steps)` — `max(JIT_WORK_THRESHOLD` (16 384),
`steps * JIT_WORK_PER_STEP` (8 192))`. A consult adds the body's straight-line step count and each
interpreted loop back edge adds the body's step count too, so work counts executed steps rather than
calls or iterations; there is no separate consult-count threshold. A looping script body
(`is_script && has_loop`) is exempt and tiers up regardless; a first-consult loop body at or under
`EAGER_MAX_STEPS` (512) may also compile within the `EAGER_COMPILE_BUDGET_MS` (100 ms) warm-up budget.
A body over `JIT_MAX_COMPILE_STEPS` (128 debug / 4096 release) is never compiled, except a
self-tail-call body whose iterations are unbounded within one call.

**Which tier (the shape router).** `JitEngine::compile_counted` (`crates/jit/src/compiler.rs`) runs the
optimizing lift only when `self.opt` (`SLAG_OPT`, **on by default** — `JitEngine::new` uses `unwrap_or(true)`)
**and** `!prefers_register_tier(body)`. `prefer_register_tier` sends a body to the per-step register tier unless
its steps pass the nested numeric-stencil predicate (`LoopShape.max_depth >= 2` with an innermost loop dense
in arithmetic/element/local ops and free of calls/constructs/closures/literal allocations) and it is at most
`OPT_MAX_STEPS` (320) (updated 2026-12-18; the old `body_loop_count <= 1` double-counted a fused
`FastLoopHead`+`RunRegBody` and did not measure nesting). `force_opt` still pins a register-tier body into the
optimizing tier once a warm call site proves spliceable (deltablue's splice).

**Provisional (2026-12-19):** the nested numeric-stencil predicate was fitted to the observed rows
(navier-stokes keeps opt, box2d/gbemu/deltablue go to the register tier). It is a temporary admission
correction, not a general cost model; it is superseded pending the Phase 4 Cranelift audit and the
work/cost-based gate in `.agents/notes/programs/core-runtime.md` (2026-12-19 direction revision).

**Background compilation (2026-12-25).** The per-step tier's lifting to CLIF stays on the main thread
(it reads the body and is a small fraction of a compile); Cranelift's `ctx.compile` (98-99% of a
compile) runs on a worker thread for a body that can be reconsulted (`lookup_info`'s `defer` flag is
cleared for eager and script-loop compiles) once the body is at least `SLAG_JIT_ASYNC_MIN` (64) steps.
Until the worker answers, the cache returns `JIT_LOOKUP_DEFERRED`: the runtime interprets the body and
reconsults on the next call, so the body has no `jit_info` pointer yet. The optimizing tier and
`JIT_DUMP_CLIF` runs stay synchronous. The worker sees only the CLIF function and the shared
`TargetIsa` — no interner, no GC heap, no body — and `ExecutableCode::new` still runs on the main
thread. Measured on the VM (same binary, `SLAG_JIT_ASYNC=0` vs default, 15-row sweep): typescript wall -14.2%
/ score +16.9%, box2d -18.4% / +47.5%, pdfjs -9.3% / +17.3%, mandreel -8.6% / +46.5%, gbemu
-5.0% / +60.0%; a final-binary confirmation measured box2d -38.4%, gbemu -28.1%, typescript -15.5%,
pdfjs -9.0%, mandreel -6.4%. Corpus 83 rows `mismatches=0`. The seams are `SLAG_JIT_ASYNC`,
`SLAG_JIT_ASYNC_MIN` and `SLAG_JIT_WORKERS`.

**What counts as a regression (the acceptance rule).** A change is accepted only when, **per corpus row** and
not on the total: the control is re-measured in the same session, interleaved `A B A B`, min-of-each, never
against a remembered number (skill, §Protocol); a row under ~5 ms is judged through a **same-binary seam** — an
env switch A/B'd on one executable (`seam_ab.py`), never cross-binary (skill, "The same-binary seam"); the
**arm order rotates** (`measure.py` reverses the column order on odd rounds, `seam_ab.py` alternates on/off, so
host-load drift cannot read as a side); the **corpus differential stays exact** — every row's result value
agrees across slag-jit / slag-register / slag-jitless / node-jit, `mismatches=0` (`bench.js`, `measure.py`;
`structural-programs` §3); and no scored row is worse than 2% (`octane-perf-plan.md` "Definition of done"; a
cut that costs a corpus row > 2% is refused however much it wins a zoo row, §1.1a, §7). The procedure lives in
the `slag-perf-measurement` skill; this ADR fixes the decision, not the recipe.

## Consequences

Positive:

- A short-lived body stays interpreted, so thousands of small functions do not each pay a Cranelift compile
  (the `JIT_WORK_THRESHOLD` doc's typescript case).
- The consult floor 16→256 cut codegens ~21% across 15 Octane rows and measured geomean +3.1% (pdfjs +22%,
  code-load +12%, gbemu +10%), corpus within ±2% except `app/frame_render` −31.5% (`octane-perf-plan.md`
  §1.1a). Kept.
- The shape router keeps the register tier where the opt tier loses (single-loop) and the opt tier where it
  wins (navier-stokes nested stencil, 1.32x), so the gate is not one global tier.
- A ±20% total swing or a 15-20% row drift is not read as a regression, and the exact differential means a
  speed change cannot silently change a result.

Negative / open:

- A body admitted on work but still short-lived pays an unamortized compile; the *lifetime* signal (§1.1 b/c)
  is not built.
- **Measured negative results:** the flat two-window rule was implemented and refused — codegens −7.6%, but
  code-load +5.8% against deltablue −6.4% and typescript −2.6%, because it *delays* compiles rather than
  eliminating them (§1.1). The earlier `JIT_WORK_PER_STEP` rejection (16-32 steps) predates the
executed-step accounting below; the revised gate is landed.
- The work threshold is still documented at ~0.4 ms per compile while the consult-floor doc records 12-173 ms.
  Note vs code: the constant is stale and the 256 consult floor is the compensating control — follow the code.
- Cross-binary A/B cannot price anything below release layout (~5 ms), so a change without a switchable seam
  is unmeasurable below that floor.
- The opt tier remains flat-or-worse on most Octane rows; the shape router routes around part of it but does
  not fix it (pdfjs `TypeError`, the box2d/typescript stall are the churn family, tracked separately).

## Alternatives considered

| Alternative | Why not |
|-------------|---------|
| Compile every loop body on first consult | Programs of short-lived functions pay a Cranelift each; typescript ~62% in codegen (`JIT_WORK_THRESHOLD` doc) |
| A size-scaled work threshold (`JIT_WORK_PER_STEP`) | Measured and rejected: delayed zlib's 3k-step body, −8–13%; only ~3% on typescript (its doc) |
| A flat second-hot-window rule | Measured and refused: deltablue −6.4%, typescript −2.6%; it delays compiles instead of eliminating them (§1.1) |
| One global tier (all optimizing or all register) | The opt tier wins only on the nested-loop stencil (navier 1.32x) and loses on single-loop/large bodies; the router keeps both |
| Judge on the corpus total | `head-let` alone swings ±20%, swamping a session's gains; quote the row table (skill) |
| Compare to a remembered handoff number | Rows drift 15-20% between runs of the same binary; a stale reference produced a false "−19%" (skill) |

## Amendment 2026-12-17 — lifetime-aware size-scaled work gate

The earlier flat gate priced every compile alike and let one long loop round count the same as running
the whole body. Released compile costs measured on the Octane storm rows are ~0.1-0.16 ms per Step,
so a 1 000-step body costs 100-200 ms to compile while a 10-step body costs ~1 ms. The gate now
counts executed steps consistently (`note_loop_work` adds the body's step count per back edge) and
requires `steps * 8 192` executed-work units in addition to the 16 384 floor; the 256-consult trigger
is removed because it bypassed the cost model. `SLAG_JIT_WORK_PER_STEP` remains the same-binary seam.

VM same-binary baseline versus new (compile-ms diagnostic sums over a run): box2d cms 2 986 -> 2 007 ms
(compiled 214 -> 107), gbemu 2 028 -> 1 336 ms (212 -> 115), pdfjs 950 -> 667 ms (107 -> 66),
typescript 13 218 -> 9 107 ms (719 -> 460), regexp 2 349 -> 405 ms (28 -> 13). Octane scores rose on
box2d (828 -> 1 204), gbemu (1 955 -> 2 218), pdfjs (1 042 -> 1 099), mandreel (2 340 -> 3 474) and
typescript (2 642 -> 2 687); richards, splay, navier-stokes and deltablue stayed within noise in
interleaved repeats. Corpus differential 83/83, `mismatches=0`.

The eager warm-up budget remains (100 ms / 512 steps) because a one-shot loop body has no second
consult; a deopt invalidation now resets `jit_work`/`jit_calls` so a rebuild must re-earn the work
threshold as an interpreted body (typescript compile 9 141→8 365 ms, evicted 43→37; box2d
2 162→1 990 ms, evicted 8→7; pdfjs 705→645 ms, evicted 3→2; deltablue 375→339 ms). The same reset
on the re-specialization path was rejected: it made `splay` abort in `object_fast`. The residual
compile share is the next phase-4 slice.

## References

- `../../../.notes/octane-perf-plan.md` — §0 survey, §1.0 the one-gate determination, §1.1 the gate (a landed,
  c refused), §7 status and the corpus-as-gate rule.
- `../../../.agents/skills/slag-perf-measurement/SKILL.md` — §Protocol, "The same-binary seam", "Build
  provenance and native layout", "Do not judge on the corpus total", "The tier split".
- `../../../.agents/skills/structural-programs/SKILL.md` — §3 gates (exact differential, 2% row gate), §4
  same-binary seam.
- `crates/runtime/src/jit.rs` — `lookup_info`, `JIT_WORK_THRESHOLD`, `JIT_COMPILE_THRESHOLD`,
  `JIT_MAX_COMPILE_STEPS`, `EAGER_MAX_STEPS`, `EAGER_COMPILE_BUDGET_MS`, `work_threshold_for`.
- `crates/jit/src/compiler.rs` — `compile_counted`, `prefers_register_tier`, `prefer_register_tier`,
  `OPT_MAX_STEPS`, `force_opt`, `tier_gate_enabled`.
- `tools/corpus/measure.py` (interleaved, reversed rounds, differential), `tools/corpus/seam_ab.py`
  (same-binary seam), `tools/corpus/bench.js` (mismatch count), `tools/corpus/README.md`.
