# ADR 008 — Specialize a compiled body on observed feedback and retire it on contradiction, never run a deopt ladder

- Date: 2026-12-12
- Status: Accepted — the retire/recompile mechanism is landed and default-on; the
  feedback-consuming optimizer is still staged behind seams (see Decision)

## Context

Production JS engines optimize via speculate → guard → deopt, and deopt is expensive
because their optimized frame differs from baseline: V8's translation opcodes, SM's
`Recover_*` snapshots, and JSC's exit materialization all *reconstruct* eliminated
state (`optimizing-tier-plan.md` §2). Slag's compiled body addresses the same
`vm.stack`, so the compiled frame *is* the interpreter frame. The `Step` stream is
shared by both tiers, and an invalidation substrate already exists in the
member/global/leaf cells and their generation words, so a body can be compiled under
premises the engine already validates and retired when one dies (§2, §3.1, §5); the
constraint is to never let the frames diverge. The *feedback-directed* half is still
partial: the retire/recompile mechanism is landed and default-on, but the member-read
store is a count probe and the call-splice is off by default.

## Decision

A compiled body's premises are checked at run time; a failed premise exits to the
interpreter and invalidates the compiled entry, which is then rebuilt. There is no
deopt ladder and no frame reconstruction.

**Tier gate (when and which).** `lookup_info` (`crates/runtime/src/jit.rs`) defers
compilation until a body earns it: `JIT_WORK_THRESHOLD` (16 384 executed-work
units) or `JIT_COMPILE_THRESHOLD` (256 consults), a looping script body excepted; a
body over `JIT_MAX_COMPILE_STEPS` (128 debug / 4096 release) is never compiled. The
tier is chosen in `JitEngine::compile_counted` (`crates/jit/src/compiler.rs`): the
optimizing tier when `self.opt` is set (`SLAG_OPT`, **on by default**) and
`!prefer_register_tier(body)`. `prefer_register_tier` routes a body with at most one
loop, or larger than `OPT_MAX_STEPS` (320), to the per-step register tier; a
nested-loop body keeps the optimizing tier, and `force_opt` pins a body there when a
warm call site proves spliceable.

**Compile entry.** `JitCache::lookup` (`crates/jit/src/lib.rs`) →
`JitEngine::compile_counted` → `opt::lift::lift(body)` → `opt::pass::run` →
`opt_lower::compile`. A body the lift refuses, or the lowerer declines, falls
through to the per-step emitter — a refusal, never a wrong program.

**Feedback and shape inputs.** The per-site `runtime::feedback` store
(`crates/runtime/src/feedback.rs`) is keyed `(body, step)` with the `ICState` valve
(`MAX_OPTIMIZED_STUBS` 6, `max_failures = 5 + 40 * stubs`); its member-read arm is a
count probe only, while its call arm feeds the trial-inline splice via
`sites_from_feedback` (`opt/pass/inline.rs`). The certified lane's call observations
(`CompiledBody::offer_spec_call`) set `respec`/`respec_step` for one rebuild once they
cross `SPEC_REBUILD_HITS` (1000, plus 8 per step). Shape/identity premises are the
member-value and chain cells (`MemberValueCell`, `MemberChainCell`,
`JsObject::generation`) and the typer's `Op::GuardType` — facts the engine maintains.

**Invalidation/retire rule.** A guard that fails returns `DISPATCH_DEOPT`;
`run_jit_body` mirrors the live operands into `vm.stack`, sets `vm.ip`, and returns
`Interp`, so the interpreter re-executes the step — a *resume*, not a
reconstruction — then bumps `CompiledBody::deopt_retries` and clears `jit_info`. On
the next `JitCache::lookup`, `entry.retries != body.deopt_retries.get()` (or
`entry.respec != body.respec.get()` when `respec_worth` accepts the warm site)
removes the entry, pushes the old `Rc<Compiled>` onto `JitCache::retired`, and
recompiles; retired code is freed only at a later consult with `in_flight == false`.
A body whose code can deopt is never inlined by a compiled caller
(`JitCompiledInfo::deopts`), so the exit always has an interpreter frame to land in.

## Consequences

Positive:

- No snapshot, translation encoder, or side table: the compiled frame is the
  interpreter frame, and the invalidation substrate already existed. A one-shot or
  short body stays interpreted (`JIT_WORK_THRESHOLD`), so thousands of small bodies
  do not pay a Cranelift compile each.
- Retirement is bounded: the splice arms one rebuild (`respec != 0` freezes), and
  `respec_worth` refuses a rebuild whose warm site the splice cannot take.
- The interpreter is the oracle; the opt-tier equivalence tests check each lowered
  body against pure interpretation.

Negative:

- Retire-and-recompile can thrash a hot polymorphic site, the plan's central risk;
  the `ICState` budget and the stage-O count probe exist because of it (§7).
- The two halves are asymmetric: the retire/rebuild path is landed, but the
  member-read records are a probe and the splice is off by default (`SLAG_INLINE=0`).
- A body reached only from compiled code rebuilds while a frame is in flight; the
  `retired: Vec<Rc<Compiled>>` liveness valve makes that safe. The by-shape gate is
  a measurement fork: `OPT_MAX_STEPS` = 320 is an accepted corpus result. Note vs
  code: the release cap is now 4096 (`JIT_MAX_COMPILE_STEPS`), not the skill's 1024.

## Alternatives considered

| Alternative | Why not |
|-------------|---------|
| A deopt ladder with frame reconstruction | It exists because the optimized frame diverges; Slag's does not, so the snapshot machinery is unearned (`optimizing-tier-plan.md` §2, §3.5) |
| Patch the deopted body in place | Patching is a deopt ladder; whole-body recompile is affordable in the one-body-at-a-time model |
| Keep the per-step register tier for every body | The opt tier wins on nested-loop stencils; the shape gate keeps the register tier where it wins |
| Whole-program passes / engine-global type inference | SM deleted type inference and recompiles less; the plan adds no whole-program pass (`optimizing-tier-plan.md` §3.7) |

## References

- `../../../.notes/archive/perf/optimizing-tier-plan.md` — §2 specialize-then-retire,
  §3.1–§3.5, §5, §6 stage O, §7 traps; `../../../.notes/jit-specialization.md` —
  S3-C (splice), S3-D (re-specialization), S8; `../../../.notes/register-tier-plan.md`
  — the per-step tier the gate chooses between.
- `../../../.agents/skills/slag-jit/SKILL.md` and `reference/opt-tier.md` — §22 the
  speculation guard, §37 the read guard, §40 work-based tier-up, §41 rooting.
- Code: `crates/runtime/src/jit.rs` (`lookup_info`, the `DISPATCH_DEOPT` resume in
  `run_jit_body`, `JIT_WORK_THRESHOLD`, `JIT_MAX_COMPILE_STEPS`); `crates/jit/src/`
  (`JitCache::lookup`, `retired`, `compile_counted`, `prefer_register_tier`,
  `OPT_MAX_STEPS`, `force_opt`); `crates/runtime/src/{feedback,ir}.rs` (`Feedback`,
  `SiteRecord`, `ICState`, `SPEC_REBUILD_HITS`, `offer_spec_call`, `deopt_retries`,
  `respec`).
