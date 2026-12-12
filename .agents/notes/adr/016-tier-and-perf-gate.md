# ADR 016 — A body compiles only past a work/consult gate and within a step cap, its tier is chosen by shape, and a perf change is judged per row against a referee

- Date: 2026-12-12
- Status: Accepted — the work/consult gate, the size cap, and the by-shape tier router are landed and
  default-on; the per-row acceptance rule is the standing gate. Lifetime-aware admission is **not** landed:
  the two-window rule was measured and refused, and cost-aware admission is a plan.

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

**When to compile (the tier gate).** `lookup_info` (`crates/runtime/src/jit.rs`) defers a body unless one of
these holds: work `≥ JIT_WORK_THRESHOLD` (16 384 executed-work units — a consult adds the body's
straight-line step count, each interpreted loop back edge adds one, `work_threshold_for`); consults `≥
JIT_COMPILE_THRESHOLD` (256); it is a looping script body (`is_script && has_loop`), exempt and tiering up
regardless; or it is a first-consult loop body at or under `EAGER_MAX_STEPS` (512) within the
`EAGER_COMPILE_BUDGET_MS` (100 ms) warm-up budget. A body over `JIT_MAX_COMPILE_STEPS` (128 debug / 4096
release) is never compiled, except a self-tail-call body whose iterations are unbounded within one call.

**Which tier (the shape router).** `JitEngine::compile_counted` (`crates/jit/src/compiler.rs`) runs the
optimizing lift only when `self.opt` (`SLAG_OPT`, **on by default** — `JitEngine::new` uses `unwrap_or(true)`)
**and** `!prefers_register_tier(body)`. `prefer_register_tier` sends a body to the per-step register tier when
it has at most one loop (`body_loop_count <= 1`) or is larger than `OPT_MAX_STEPS` (320). A nested-loop body
under the cap keeps the optimizing tier; `force_opt` pins a body there once a warm call site proved spliceable.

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
  eliminating them (§1.1). The size-scaled `JIT_WORK_PER_STEP` term was measured and rejected (zlib −8–13%,
  ~+3% on typescript; its doc). Both are reverted, not landed.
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
