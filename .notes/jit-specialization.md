# JIT redesign: from "interpreter minus dispatch" to feedback-directed specialization

Written 2026-12-06 after the zoo Octane run. This is a design record, not a
landed change. It exists because the measured ceiling of the current JIT is
~1.1-2.6x over the interpreter, while node is 9-400x ahead, and the obvious
knobs (tier-up, deopt, cold-compile policy) have now been measured to be noise.

## The measurements that frame it

Same session, Windows host, node 24.12, Octane's own throughput score:

| row | slag jit | slag jitless | jit/jitless | node | node/slag-jit |
|---|---:|---:|---:|---:|---:|
| Richards | 698 | 270 | 2.6x | 60 935 | 87x |
| DeltaBlue | 555 | 323 | 1.7x | 153 579 | 277x |
| Crypto | 743 | 362 | 2.1x | 61 130 | 82x |
| RayTrace | 430 | 377 | 1.14x | 117 510 | 273x |
| EarleyBoyer | 516 | 419 | 1.23x | 112 941 | 219x |
| RegExp | ~43 | ~43 | ~1.0x | 15 365 | 357x |
| Splay | 3 360 | 3 605 | **0.93x** | 68 029 | 20x |
| NavierStokes | 7 493 | 137 | 55x | 64 341 | 8.6x |

Splay is the clear indictment: the compiled code is **slower than the
interpreter**. RayTrace and EarleyBoyer are barely faster. The JIT only pays on
the flat-numeric row.

`SLAG_SAMPLE` profiles (release codegen + line tables), share of wall time:

| row | JIT native | JIT helpers | interpreter | Cranelift | object | string/hash | heap |
|---|---:|---:|---:|---:|---:|---:|---:|
| DeltaBlue | 34.9% | 24.3% | 7.1% | ~10% | 3.8% | 2% | ~2% |
| RayTrace | 27.9% | 3.9% | 14.0% | ~7% | 15.1% | 3.9% | 7.7% |
| EarleyBoyer | 13.4% | 8.1% | 14.6% | ~6% | 9.0% | ~20% | 7.7% |

Generated code is only 13-35% of the run. The rest is Rust: helpers, object
property machinery, string interning/hashing, allocation, and the interpreter
running bodies that never tiered up.

Richards helper census (`--corpus` over the 200x row, 964 ms, ~250k calls per
`runRichards`):

| helper | calls / run | per call of one body |
|---|---:|---:|
| `CertifiedCall` | 280k | every call |
| `SetMemberSlot` | 86k | every member store |
| `GetMemberName` | 78k | most member reads |
| `CallSlow` | 3.3k | — |

So the compiled code is, for most dynamic operations, a **call into Rust**. That
is the whole 2x: it removes bytecode dispatch, but performs the same generic,
boxed, helper-mediated work.

## Premises, checked

| premise | verdict |
|---|---|
| "JIT is only ~2x the interpreter" | **True**, and on Splay it is 0.93x. |
| "much time is wasted in helpers" | **True.** 24.3% of DeltaBlue is `runtime::jit`; every call and most member ops cross the FFI boundary. |
| "much time is wasted in deopt" | **False on these rows.** Deopts per whole Octane run: richards 0, deltablue 6, raytrace 2, earley 7, crypto 11, splay 2. It is real only on `app/frame_render` (the state-machine row), not the reason for the 2x. |
| "code is compiled and never executed" | **Real but small here.** Tier-up threshold 16 → 256 is neutral on every row; eager-compile changes are ~2% (already recorded). It is a large-program problem: typescript compiles ~624 bodies at ~22 ms each and spends 50-62% of its time in Cranelift. |
| "half-finished optimizations" | **True.** `SLAG_FEEDBACK` and `SLAG_INLINE` are off by default; forced inlining is ~18% slower because the splice duplicates the `emit_leaf_call` expansion; the optimizing tier is slower than the register tier on 6 of 8 rows; the store IC declines exactly the old-receiver/heap-value shape richards uses. |

The honest summary: **tier-up, deopt and tier-shape tuning are not the levers.
The lever is that the optimizer has no type/map feedback, so it cannot
specialize a single dynamic operation.**

## Root cause

The existing tiers lower the interpreter's generic `Step` semantics. An
`Op::MemberLoad` probes a value cell and, on a miss, calls `get_member_name`; a
`Store` calls `SetMemberSlot`; a `Call` goes through `CertifiedCall`. The value
representation is NaN-boxed, so arithmetic re-checks tags; the object model is
map-based but the access still goes through a generic helper; the callee's frame
is built in Rust on every call.

A specializing JIT is different in kind, not degree:

- **Feedback** recorded while the baseline runs: per call site, the receiver's
  map; per property site, the map id and field offset; per add, the operand
  representations; per call, the callee identity.
- **Inline caches** emitted from that feedback: `if (map == K) load field@off
  else stub`, `if (callee == f) call entry else stub`. The hit path is a compare
  and a load, not an FFI call.
- **Inlining** of small callees, with unboxed arguments.
- **OSR** and a **cost model**: compile a body when expected future work exceeds
  the compile, not at a fixed consult count; drop code that stops paying.

The engine has the raw materials (maps, inline fields, `member_map_cells`,
`LeafCallRecord`, the typer, an SSA IR). What it lacks is the feedback that
selects them and an IC hit path that stays in machine code.

## Target design

1. **One baseline tier, one optimizing tier.** Keep the per-step/register tier as
   the baseline (it is the complete, portable one, and it is currently faster on
   the shapes the SSA tier loses). Retire the separate SSA tier as a *second
   generic lowering*; the optimizing tier is the feedback-directed one.
2. **A feedback store keyed by `(body_site, step_index)`** recording:
   - receiver map id + generation,
   - property slot/writability,
   - callee function id / builtin handler,
   - operand representation (smi/f64/heap tag),
   - element kind for arrays/typed arrays.
   One byte of "monomorphic / polymorphic / megamorphic" per site is the gate.
3. **IC lowering** in the optimizing tier for the five hot ops: named load,
   named store, computed load/store, call, and the arithmetic that consumes
   their results. On a guard miss, jump to a stub that calls the existing helper
   *and* updates feedback (the helper stays, it just stops being the hit path).
4. **GC-visible barrier for store ICs.** The store's inline field write currently
   declines an old receiver storing a heap value because the barrier may be
   needed. Expose a per-run `mark_active` byte to the JIT; when no incremental
   major is running, the generational barrier is only old-receiver→young-value,
   so an old→old store can write inline. On an active major, fall back to the
   barrier helper.
5. **Call IC + inline frame.** Move `certified_lane_inline`'s frame build into
   emitted CLIF behind the record-identity gate the machine probe already checks
   (`perf-call-member.md`'s C1). The blocker is `ctx.body` ownership; the record
   must own the `Rc<CompiledBody>` or the callee must be rooted, plus a
   generation that box reuse bumps.
6. **Inlining with a real budget.** Fix the splice so it does not duplicate the
   whole call-lane expansion: inline the callee's *hot* path only, leave the
   cold lanes out.
7. **Tier policy by cost model.** Estimate a body's compile cost from its step
   count and its future work from the observed call rate; compile only when
   work/compile > a threshold. Add OSR at loop headers for one-shot loop bodies.
   This is where typescript's 624 compiles and Splay's "compiled slower than
   interpreted" get fixed.

## Staged plan and gates

| stage | work | gate |
|---|---|---|
| S0 | Normalize the instruments: "helpers per 1000 dynamic steps", "native share", "compiled-but-last-called-when". Add the executed-after-compile counter. | Dashboards on the 83-row corpus + 8 Octane rows. |
| S1 | Feedback store for named/computed loads and stores; monomorphic IC hit path in the optimizing tier; helper moves to the miss stub. | `objects/*`, `opcost/prim_prop`, `warm_store` and Octane richards/deltablue; no corpus regression; `--gc-stress`. |
| S2 | GC-visible `mark_active`; inline old→old store. **Measured negative — dropped (see below).** | `objects/warm_store`, richards; `--gc-stress`/`--nursery-stress`/`--gc-verify`. |
| S3 | Call IC + inline frame (C1 ownership change). **S3-A landed (near-neutral; see below); C1 is next.** | `calls/*`, richards, `--gc-stress` on the call rows. |
| S4 | Inlining (hot-path only) + unboxed numeric chains. | `control/nested_loops`, `arrays/index_loop`, typescript. |
| S5 | Cost-model tier-up + OSR; delete the separate SSA generic tier. | typescript/regexp/zlib compile share; Splay jit ≥ jitless by a clear margin. |

Every stage is measured with the same-session, interleaved, min-of-N protocol in
`slag-perf-measurement`; a stage that only moves native layout is not a stage.

## S2 measured negative (2026-12-06)

The inline old→old member store was implemented fully: a live `mark_active`
pointer in the JIT context (so a major started inside a nested helper is seen),
a branchy barrier gate so only an old receiver holding a box pays the value-age
and mark reads, and the same change in both tiers. It does **not** pay.

Same-binary seam (`SLAG_INLINE_OLD_STORE=0` vs unset), interleaved:

| row | gate off | inline | delta |
|---|---:|---:|---:|
| DeltaBlue | 552 | 560 | +1.5% |
| EarleyBoyer | 504 | 512 | +1.5% |
| Richards / RayTrace / Splay / Crypto / NavierStokes | — | — | noise |
| `objects/warm_store` / `many_objects_read` | — | — | ~0 |
| `objects/compound_assign` / `proto_read`, `calls/method_call` / `construct_churn` | — | — | -0.7 to -1.7% |

The first (unconditional) form was -23% on `warm_store` — the two extra loads
must sit behind the branch. The branchy form removed that, but there is no win
left: this is the same verdict `perf-call-member.md` reached from the other
direction — **the member helper is cheap; the call lane is the cost.** So S1/S2
(member ICs) is not the first cut; **S3 (call IC) is.**

**A trap found while implementing it:** `TAG_PREFIX` is not "is a heap box".
`undefined`, `null`, the booleans, the hole sentinel and smis all carry
`TAG_PREFIX` in the high 16 bits; the box tags are `TAG_BIGINT..=TAG_FUNCTION`
(`TAG_PREFIX | (tag << 44)`). A generated load of `(value & PAYLOAD_MASK) << 4`
for "prefix means heap" segfaulted deltablue on the first store of `undefined`
(payload 0). Any JIT code that reads a value's box header must use the box-tag
range — the same test `Value::encoded_box_address` makes — not the prefix.

## S3-A measured near-neutral (2026-12-06)

The first slice of S3: the call record owns the `Rc<CompiledBody>` **and** the
closure's `[[Environment]]` in an agent-side side table keyed by the record
slot, so `certified_lane_inline` skips the per-call `ecma_function(&id)`
resolution. The environment is safe to cache: a closure's `[[Environment]]` is
immutable and the entry is validated by `callee_id` (monotonic, never reused),
which names exactly one closure — unlike the leaf lane's records, keyed by the
shared `body_site`.

Same-binary seam (`SLAG_CACHED_BODY=0` vs unset), min-of-11 interleaved:

| row | off | on | delta |
|---|---:|---:|---:|
| Richards | 679 | 689 | +1.5% |
| DeltaBlue | 533 | 546 | +2.4% |
| Crypto | 740 | 735 | -0.7% |

Corpus call rows that never enter the certified lane (`method_call`,
`closure_capture`, `construct_churn`, `recursive_fib`) are ±1.3% — noise.

**Verdict:** the `ecma_functions` lookup was *not* the ~5% the plan assumed; it
is ~1–2% on the two rows that use this lane. The first form (body only) was
*negative* — it rebuilt the environment per call through `GcAny::cast` (an
indirect `TypeId` call), which cost more than the hashmap get it saved;
caching the environment in the side entry removed that. Keep it because the
record now owns what C1's machine frame build needs and it is not a
regression, but **it is not the redesign's lever**: the helper round-trip and
deopt cost in the compiled dynamic-op paths is where the time goes (S0).

## S3 frame-build measurement (2026-12-06)

The C1 lane timer (`SLAG_LANE_STATS`) times the per-call frame build in
`certified_lane_inline` — everything above the callee's `entry` — and reports
its share of the execution window by phase. It settles the question the
redesign was framed on: the call helper, not deopt or tier-up, is the lever.
Release build, one Octane run per process:

| row | calls | cycles/call | frame build % of run | lookup | this | scratch | resize | fill | ctx |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| Richards | 14.57 M | 332 | **53.4%** | 62 | 33 | 56 | 44 | 35 | 70 |
| DeltaBlue | 10.87 M | 368 | **44.1%** | 63 | 38 | 57 | 44 | 36 | 97 |
| EarleyBoyer | 17.18 M | 363 | 6.9% | 70 | 33 | 58 | 52 | 42 | 76 |
| Crypto | 2.83 M | 568 | 4.3% | 74 | 187 | 61 | 57 | 58 | 99 |

Richards and DeltaBlue are exactly the rows where the JIT is only 1.7–2.6× the
interpreter. **Half of those runs is the Rust frame build**, in six phases of
33–97 cycles each. Crypto's 159 M helpers are elsewhere (BigInt/string): its
certified lane is 4%.

The S3-A side table does not move `lookup` (62.3 with `SLAG_CACHED_BODY=0` vs
62.0 on): the phase is dominated by `callee_environment` and the descriptor
work, not the `ecma_function` get — consistent with S3-A's ~1–2% overall.

**Verdict:** C1 (emit the frame build in CLIF) is justified, and S3-A supplied
its prerequisite — the record now owns the body and the environment. The
per-phase split is the budget C1 has to reclaim. Micro-optimising a phase or
two cannot move a 44–53% share.

## S3-B stage 1: intrinsic words leave the per-call context (2026-12-06)

The `ctx` phase wrote a 17-word `intrinsic_bits` array on every nested call,
but only a body with a `CallIntrinsic` site reads it. The array now lives in
the realm (`Intrinsics::intrinsic_bits_ptr`, filled once and stable because the
realm box does not move) and the context stores one pointer; the compiled
`CallIntrinsic` site loads the pointer, then indexes `kind as usize * 8`. A body
without the site points at a static zeros array (never dereferenced).

`SLAG_LANE_STATS`, same binary, before → after:

| row | pre_cyc | phase_ctx |
|---|---:|---:|
| Richards | 322 → 298 | 65 → 39 |
| DeltaBlue | 368 → 321 | 98 → 48 |

Cross-binary Octane (min-of-5, layout-noisy): DeltaBlue +6%, Richards +2-5%.
Gates: workspace tests, clippy, `--gc-stress --gc-verify` green. (construct_churn
under `--gc-verify` is ~114 s on this host and trips the smoke script's 120 s
timeout on a loaded machine; HEAD and this build time identically, so it is the
budget, not the change.)

This is the first piece of the ctx shrink C1 needs: the per-call context is now
~136 bytes smaller and no longer writes 17 words on the common (no-intrinsic)
path.

## S3-C: the trial inliner — what it measures, and the two bugs it had (2026-12-06)

`pass/inline.rs` (I5c-2c) was inert in every default build: `SLAG_INLINE`
was off, and even with it on the site map was empty because it is recorded by
the *interpreter* and the call-bearing bodies are compiled at their first
consult. Three measurements, same binary, interleaved, min-of-3
(`scratch/ab_decompose.py`, `scratch/ab_inline_site.py`):

- With the site map warm (eager budget off) and the opt tier forced everywhere,
  the splice gave richards +17.5% and deltablue +21.8% over the same
  configuration, and deltablue +23.8% over the default configuration.
- With the tier gate on and the eager budget on, the splice was neutral on the
  micro-corpus and ±1.5% on every Octane row.
- **The eager budget is load-bearing and cannot be deferred for the inliner.**
  `SLAG_JIT_EAGER_MS=0` (or any floor on the eager body size) collapses
  navier-stokes from ~7500 to ~180, because its whole grid loop is one body
  entered once. Every body-size/call-shape rule that frees deltablue's hot
  method also disables navier's eager compile. Specializing a body that was
  compiled before its call sites were hot needs *re-specialization* (rebuild the
  entry once a site's record is warm), not `lookup_info` tuning.

### Bug 1: the splice re-lowered environment-relative ops in the caller

`SLAG_INLINE=1` over the corpus died at row 32 with
`TypeError: undefined is not a function`. The dumped IR showed a spliced
`sameValue` body whose `is(...)` callee came from `Op::ContextLoad ctx0:0`: the
region is re-lowered against the *caller's* context, so the callee's closure
bindings resolved in the caller's environment — `Call(undefined, ...)`. The same
hole covered `Op::IdentLoad` (the compiled probe is gated on
`globals_unshadowed`, a snapshot computed from the *caller's* `ident_names`),
`Op::NewClosure` (would capture the caller's environment), and the block-scope,
for-in/for-of, args-vector and string-builder ops (shared `Vm` state the
callee's own run saves). `spliceable` is now an **allowlist** of ops that mean
the same thing in the caller (constants, arithmetic/conversions, member and
element access, allocation, calls); every other op refuses the splice, and a
newly added op refuses by default.

### Bug 2: a call-free callee splice loses to the leaf lane

Splicing `run`'s `if (this.kind.bool())` into its loop measured richards 38%
slower (`lane calls` 14.98M → 7.05M, so the splice was running). A call-free
callee is the shape the leaf lane already inlines with its own fused sequence,
so re-lowering it as opt IR competes with a tighter path. The resolver now
refuses a call-free callee (`SLAG_INLINE_LEAF=1` re-enables it for
measurement); a callee that itself calls is a body the leaf lane *cannot*
inline, which is where the splice wins.

### State

Sound, and **on by default** since the re-specialization cut below landed.

## S3-D: env threading is NOT the unlock; re-specialization is (2026-12-06)

The natural next step was to thread the callee's `[[Environment]]` into the
spliced region so the env-reading callees (the ones refused in Bug 1) could
splice. That premise is **falsified**: with the sound allowlist and the eager
budget off, deltablue still reads **697/670/695** against **597/569/597** for
the same two settings without the splice — **+17% survives without any
env-reading callee**. richards is neutral either way. So the missing piece is
not the environment; it is the *site map*: a body compiled at its first consult
has none.

That rules out four eager-budget knobs, each measured same-binary, min-of-3:

| knob | deltablue | richards | raytrace | navier-stokes |
|---|---:|---:|---:|---:|
| `SLAG_JIT_EAGER_MS=0` (all deferral) | +17% | ±0 | −3% | **185 vs 7464** |
| eager body-size floor (`MIN_STEPS` 40-200) | +17% | ±0 | ±0 | **~400 vs 7480** |
| eager only for call-free bodies | +17% | −1% | ±0 | **323 vs 7588** |
| eager only when nothing is in flight | +17% | +1% | **−7%** | **185 vs 7464** |

navier-stokes is the constraint every time: its whole grid loop is **one body,
entered once**, and it has call steps, and it is consulted with a frame in
flight — so no rule that defers a call-bearing or in-flight consult can keep it.
(The floor sweep confirms the body is 193-512 steps, so a size rule cannot
separate it from deltablue's either.)

### The cut that landed: re-specialize an eagerly compiled body

Compile at consult 1 as today, and **rebuild once a call site's record is warm**:

1. Record per-step monomorphism from the certified lane, which already has the
   callee identity and only lacks the step index. The channel is the context,
   which is `#[repr(C)]` with exported offsets and is single-threaded per body:
   a `spec_step: u64` field written by one `store` just before the
   `CertifiedCall` in each tier's `cert` block (no helper ABI change), read by
   `certified_call`, which compares the caller body's per-step
   `(callee Value, hits)` cell (`CompiledBody::offer_spec_call`) and freezes on a
   second identity. The cell holds a `Value`, not bits, and is traced — the
   splice's `CalleeEq` constant must stay alive exactly as the interpreter
   record's `first_callee` does.
2. At the threshold, mark the body for rebuild: `body.jit_info.set(0)`,
   `body.respec += 1`, and **bump `Agent::leaf_gen`**. The `leaf_gen` bump is
   what makes this reachable at all: a body entered only from compiled code is
   reached through a `LeafCallRecord`/`CertifiedInlineInfo` whose `entry` is
   validated by `code_gen`, and it never calls `JitCache::lookup`. Invalidating
   the records sends the next call through the probe, and the probe consults the
   cache (`leaf_call_probe` → `lookup_info_for`), where a `respec` mismatch is a
   stale entry that the existing retire-unless-nothing-is-in-flight path already
   rebuilds — the same mechanism the deopt rebuild uses.
3. `JitCache::Entry` gained `respec`; `sites_from_feedback` falls back to the
   spec cells for steps whose interpreter record is empty.

Measured, same binary, min-of-5, `SLAG_INLINE=0` as the control (deltablue
reads +10 to +13 across runs; the other rows are inside their own spread):

| row | slice on | slice off | delta |
|---|---:|---:|---:|
| DeltaBlue | 619 | 561 | **+10.3%** |
| Splay | 3322 | 3275 | +1.4% |
| RayTrace | 451 | 445 | +1.3% |
| Richards | 662 | 676 | −2.1% |
| Crypto | 720 | 732 | −1.6% |
| NavierStokes | 7398 | 7493 | −1.3% |
| EarleyBoyer | 506 | 523 | −3.3% |

Octane geomean +0.6%, i.e. the win is one row and the cost is spread thin over
the others.

The corpus (83 rows, geomean of per-row ratios, results identical) is ±1%,
i.e. noise; the win is concentrated in the call/object rows whose dispatch is
polymorphic across the program but monomorphic per site. The cost is one extra
compile per
re-specialized body (deltablue: `compiled` 72 → 103, `evicted` 6 → 37, one per
body, no storm) plus the probe's warm-up recording. `SLAG_JIT_RESPEC_HITS`
(default 200) bounds how hot a site must be; raising it delays the recompile and
measured no better on any row.

What this does **not** fix: a callee that reads its environment (Bug 1's
allowlist) is still refused, so the +17% the eager-off experiment showed is not
all recovered — 12.8% of it is.

## S3-E: the refusal census — what the next cut should be (2026-12-06)

`SLAG_INLINE_CENSUS=1` (`scratch/inline_census.py`) prices every monomorphic
site the pass considered by the op that blocked it. Over the eight Octane rows,
**110 monomorphic sites**:

| verdict | sites | share |
|---|---:|---:|
| `no-call` (leaf shape, refused by design) | 37 | 33.6% |
| `IdentLoad` (a **global** read) | **28** | **25.5%** |
| `spliced` | 18 | 16.4% |
| `FrameStore` (a slot mem2reg could not promote) | 9 | 8.2% |
| `refused:callee` (no compiled body / builtin) | 9 | 8.2% |
| `GuardType` (the deopt-soundness refusal) | 7 | 6.4% |
| `ContextLoad` (the closure read) | **2** | **1.8%** |

So **environment threading would buy 1.8% of the sites** — it is the wrong next
cut, for the second time. The weight is `IdentLoad`, and an `IdentLoad` is not
environment-relative in the way `ContextLoad` is: it is a global-object read
gated on `ctx.globals_unshadowed`, which is a per-*body* snapshot computed from
the caller's `ident_names`. Unioning the callee's names into the caller's set is
**not** sound (the callee's chain can be deeper, with an intervening record
declaring that name).

The sound version is available at compile time, because the guard's question is
a static walk: `resolve_callee` already reaches the callee's record, whose
`environment` is the exact closure the `CalleeEq` guard pins, so
`Vm::global_reads_are_unshadowed(callee_env, &callee.body.ident_names)` can be
answered once per compile. True → lower the spliced `IdentLoad` as an ungated
global-object read (the compiled `gated: false` path already exists); false →
keep refusing. A fresh closure at the same body site cannot break it: a different
env is a different box, which the guard rejects.

`FrameStore` (9 sites) is a smaller, separate question: a `var`/`let` slot that
`mem2reg` could not promote. `GuardType` (7) is the design's guard-free-callee
rule and is not worth revisiting (its deopt would double a getter).

## S3-F: the `IdentLoad` cut — splice the global-reading callee (2026-12-06)

`Op::IdentLoad` was refused because the spliced region is re-lowered against the
caller's state and the callee's `IdentLoad` resolves against the *callee's* env
chain. The fix is a compile-time proof rather than a runtime mechanism, because
the question is static: `resolve_callee` already reaches the callee's record,
whose `environment` is the exact closure `Op::CalleeEq` pins (a different box is
a different env and fails the guard), so
`Vm::global_reads_are_unshadowed(callee_env, &callee.body.ident_names)` is
answered once per compile and carried on `Callee::globals_unshadowed`.

When true, every ident the callee reads resolves at the global environment, so
the **env-independent** global read is the exact lowering: `spliceable` admits
the op and the clone loop rewrites `Op::IdentLoad` into `Op::GlobalLoad`, whose
helper (`load_global_value` → `global_reference`) resolves the name against the
global object and throws the spec's `ReferenceError` for an absent one. No new
IR op, no new helper, nothing baked into the machine code, no rooting argument.

Measured, same binary, min-of-5, `SLAG_INLINE=0` as control: deltablue +11.1%,
raytrace +3.5%, richards −1.7%, splay −3.2%; corpus geomean +0.3% with all 83
row results identical. So the cut is **perf-neutral on top of S3-D** — the six
sites it unlocks carry little weight — but it removes a whole refusal class and
makes the census honest:

| verdict | before | after |
|---|---:|---:|
| `spliced` | 18 | **24** |
| `IdentLoad` | 28 | **0** |
| `FrameStore` | 9 | 19 |
| `ConstructArgs` | 0 | 11 |
| `GuardType` | 7 | 8 |
| `ContextLoad` | 2 | 2 |

The sites that got past `IdentLoad` did not all splice: they hit the *next*
blocker, which is what the census exists to reveal. The remaining weight is
`FrameStore` (a `var`/`let` slot `mem2reg` could not promote — 19 sites) and
`ConstructArgs` (11), then `GuardType` (8) which is not worth revisiting.

## S3-G: seed an unassigned callee slot with `undefined` (2026-12-06)

`FrameStore` was the next blocker: `mem2reg` refused a slot whose load can run
before any store (`var t; if (c) t = 1; return t;`), because the rename had no
value to materialize on the unassigned path. For a splice *callee* that value is
known: the caller builds the callee's frame with `setup_frame`, which fills every
slot with `Undefined` and then overwrites the parameters and `this` — so any slot
at or beyond `arity`, other than the receiver, starts as `undefined`.

`mem2reg::run_for_callee` therefore seeds the rename with an entry
`Const(undefined)` and treats every block as store-reached; the parameter and
receiver slots keep the strict rule (their unassigned value is an argument, and
the splice binds their loads to the call's operands instead). The top-level
promotion (`run_restricted`) is unchanged. A `TdzCheck` slot is still never
promoted (its initial value is the TDZ marker, not `undefined`).

Census effect: deltablue `spliced` 9 → 11, `FrameStore` 7 → 6; overall
`spliced` 24 → 26 with `FrameStore` re-labelled 19 → 25 (the sites that cleared
`FrameStore` hit `ConstructArgs`/`GuardType`/`ContextLoad` instead, which is why
the class counts move together).

Priced with `SLAG_INLINE_SEED=0` on the same binary: deltablue 665 vs 661,
richards 690 vs 693, raytrace 439 vs 437 — i.e. **neutral**; the two extra sites
carry no measurable weight. Kept because it removes a refusal class, and because
the remaining `FrameStore` sites are a different problem (a parameter slot read
before its store, whose seed is the call's operand, not `undefined`).

## S3-H: pricing the spliced region against the call (2026-12-06)

richards lost 3-4% with the inliner on while deltablue gained 10-14%, so the
question was whether the spliced *region* is worse code than the certified lane
call it replaces. It is not.

**The region is large.** `JIT_DUMP_CLIF` on richards' `run` body (85 steps):
1641 CLIF blocks / 7848 disassembly instructions without the splice, 2045 /
9593 with it. A 16-step callee becomes ~400 blocks / 1750 instructions, because
the optimizing tier expands every member read into a cell probe plus its guard
chain. That is the tier gate's known weakness, not a splice bug.

**The loss was the machinery, not the splice.** `SLAG_INLINE_SITE=1` (the probe,
`spec` recording and re-specialization all active; the splice disabled) measured
*identical* to the default on richards (667 vs 667), while `SLAG_INLINE=0` read
693. So the splice cost nothing; the cost was around it.

**The machinery's cost was wasted recompiles.** richards re-specialized 12 bodies
and produced exactly one splice, at a site with 4 hits — i.e. 12 whole-body
recompiles (its `run` body is 8.9 ms, other bodies 14-17 ms) for no call lane
removed. Compile time cannot separate that from a good rebuild: deltablue's
winning bodies cost 3.5-20.6 ms and still pay. The discriminator is *benefit*:

- the caller must be an optimizing-tier body at all — `prefer_register_tier`
  routes a loop-free call+member body to the register tier, where the inline pass
  never runs (this was 11 of richards' 12 wasted rebuilds);
- the resolver's own `spliceable` must accept the callee that armed the rebuild
  (`JitEngine::would_splice`: one callee lift, no codegen).

`JitCache::respec_worth` applies both before paying for a compile; a body that
fails is accepted as it is, once. With it richards re-specializes 0 bodies
(`evicted` 1 → 0) and **deltablue's win rises to +14-15%** — the wasted rebuilds
were crowding out its useful ones. The remaining per-call bookkeeping was then
bounded too: `offer_spec_call` has a per-body observation budget (512 per step,
spent in the first few thousand calls) and a single-load steady state.

Same-binary, min-of-7, `SLAG_INLINE=0` as the control: deltablue +14.1%, splay
+4.3%, raytrace +2.7%, crypto −1.2%, richards −2.5%, earley −2.9%, regexp −0.7%
(geomean **+1.8%**). Corpus results identical, gc smoke clean, 6172 tests green.

`SLAG_JIT_COMPILE_MS=1` prints each body's compile time (`compile-ms` lines) —
the instrument that showed a recompile of richards' `run` body spending 8.9 ms.

## What to stop doing

- Stop tuning `SLAG_JIT_THRESHOLD`/`SLAG_JIT_WORK`/eager budgets: measured
  neutral-to-2%. (Superseded 2026-12-11: the consult floor was re-priced against
  the measured 12-173 ms compile and raised 16→256, Octane geomean +3.1% /
  codegens −21%; see `.notes/octane-perf-plan.md` §1.1. The work threshold and
  eager budgets remain untuned.)
- Stop adding per-body tier gates. The 2026-12-06 gate is a stopgap that routes
  around the optimizing tier's weakness; the redesign removes the need for it.
- Stop counting helper eliminations as wins. The 2026-11 member-cell work cut
  `GetMemberName` 71% and moved richards nothing, because the helper's *work*
  stayed and the call transition was small. The win is replacing the operation,
  not rerouting it.

## S8 (2026-12-07): the tier gate was protecting the wrong bodies

The 2026-12-06 gate routed a *loop-free* call+member body to the register
tier, on the theory that only guard-heavy loop-free bodies lost to `opt_lower`.
Re-measuring with the same-binary seam `SLAG_OPT=0` (register/per-step tier for
every body) showed the gate was far too narrow: richards, splay, raytrace and
crypto all run **faster with the optimizing tier off** (opt-on minus opt-off:
−5.0%, −5.5%, −5.9%, −1.2%), while deltablue (+7.8%) and navier-stokes (+41%)
need it. The optimizing tier's per-op guard blocks lose to the register body's
fused `RunRegBody` on a *single* loop, and win on a *nested* loop, where LICM
hoists the invariant bounds and the numeric typer unboxes the accumulator.

The gate now uses **loop nesting** instead of the call+member shape: a body with
at most one loop takes the register tier, a nested-loop body keeps the
optimizing tier. To keep the splice, a register-tier body whose *warm* call site
passes `would_splice` sets `CompiledBody::force_opt` and is rebuilt into the
optimizing tier (the existing re-specialization path), so deltablue still gets
its +14% splice and richards/crypto keep the faster register code.

Same-binary, interleaved, min-of-7, `SLAG_TIER_GATE_LOOPS=0` (the pre-redesign
gate) as the control:

| row | new | old | delta |
|---|---:|---:|---:|
| richards | 703 | 659 | +6.7% |
| deltablue | 681 | 614 | +10.9% |
| splay | 3670 | 3533 | +3.9% |
| earley-boyer | 518 | 512 | +1.2% |
| regexp | 40 | 39 | +1.3% |
| crypto | 700 | 698 | +0.3% |
| raytrace | 411 | 410 | +0.2% |
| navier-stokes | 7143 | 7207 | −0.9% (9-round confirm) |

Geomean **+2.7%** over the previous gate, **+2.1%** over lift-everything
(`SLAG_TIER_GATE=0`). Corpus results identical 83/83, `cargo test --workspace`
green, clippy clean.

The same session priced the inliner's *recording*: `SLAG_INLINE_RECORD=0` (splice
kept, `spec_step` store and `offer_spec_call` skipped) recovers richards +2.9%
but costs deltablue −5%. The recording is net-positive because deltablue's warm
sites are what earn its splice; it stays on, as a documented seam.

The remaining work is not another refusal class (the inliner's `ConstructArgs`
and `GuardType` blocks are 2 sites each at this HEAD). It is the optimizing
tier's per-member-read expansion, which the loop-nesting gate now *avoids* for
the shapes that lose to it rather than fixing. crypto and navier-stokes still
route their element reads through `GetMemberComputed`/`SetMemberComputed`
helpers (104M / 32M calls) because their hot bodies bail the lift on
`Dup2`/`GetMemberComputedKeep`; lifting those is the next cut.

## S9 (2026-12-07): lift `a[k] += v` (Dup2 + GetMemberComputedKeep)

crypto and navier-stokes route ~104M / 32M computed element reads through
`GetMemberComputed`/`SetMemberComputed` because their hot bodies bailed the lift
on `Dup2` + `GetMemberComputedKeep` (the compound computed assignment
`a[k] += v`, which the compiler emits as
`object; key; Dup2; GetMemberComputedKeep; <value>; AssignMemberComputed`).

The lift now takes the whole shape. `GetMemberComputedKeep` lowers to a new
`Op::ElementKey` plus `Op::ElementLoad`: `ElementKey` prepares the ONE write-side
key (nullish receiver throws first, spec 13.3.3 step 3; an Object/Function key
runs `ToPropertyKey` once so a user `toString` fires exactly once; a primitive
index stays raw so the read keeps the inline numeric path), and the covering
`ElementLoad`/`ElementStore` share it. `AssignMemberComputed` now accepts the
arithmetic compound ops through the matching binary op, mirroring the named
compound form. `Dup2` is the pure stack duplicate it looks like.

Cross-binary A/B against the S8 binary (interleaved, min-of-7; this is the noisy
comparison the measurement skill warns about, so read it as a mechanism check):
navier-stokes +3.4%, crypto +16.8%. earley-boyer — which has no compound computed
assign — reads +18.6%, which is the cross-binary layout noise floor and bounds
how much of the crypto number to trust. The stage is correct where it counts:
corpus results identical 83/83 opt-lift vs `SLAG_OPT=0`, `cargo test --workspace`
green, clippy clean.

navier-stokes now lifts every body. crypto has one body left bailing on
`UpdateMemberComputed` (`a[k]++`); lifting it needs an `Op::ElementUpdate` whose
slow path returns `ToNumeric(old)` for the postfix result, which is the next cut.

## S10 (2026-12-07): lift `a[k]++` (UpdateMemberComputed) — crypto 2.8x

The last blocker on crypto was one body that bailed the lift on
`UpdateMemberComputed` (`a[k]++` / `a[k]--`). It is the bignum division loop
(`bdiv`: `x_array[++j]++`), and it was hot: crypto's whole score sat on it. With
the body lifted, **crypto goes ~825 -> ~2340 (+184%)** on the same Octane row.
The benchmark validates its own output (RSA decrypt must round-trip to `TEXT`,
else it throws `NotifyError`), so the score is a correct run, not a miscompile
that skips work.

The lift needs no new op or helper. `GetMemberComputedKeep` already read `old`
and prepared the write-side key, so `UpdateMemberComputed` only has to (a)
guard `old` is a `Number` and, on success, compute `old ± 1` through the
tag-free float op and store through the inline element path, or (b) resume the
interpreter at THIS step otherwise (BigInt, or a string/object needing
`ToNumeric`). The deopt mirrors the whole operand stack (`args[1..]` still holds
`object, key, old`), so the interpreter re-runs the update from the already-read
`old` and the already-converted key — neither the read nor `ToPropertyKey`
repeats. A non-number element therefore makes that one call interpret the rest
of the body (a deopt), which is rare and correct; a numeric array never deopts.

Dashboard after S8-S10 (min-of-5): richards 716, deltablue 665, crypto 2345,
splay 3382, raytrace 433, earley 593, regexp 44.7, navier 7678; **geomean
871.5**, up from ~731 at the start of the session (~+19%). Corpus results
identical 83/83 opt-lift vs `SLAG_OPT=0`, `cargo test --workspace` green, clippy
clean.

Every Octane row now lifts every body it runs with the optimizing tier; the
remaining big lever is the optimizing tier's per-member-read expansion
(`MemberCellLoad` + `MemberGuard` probe the value cell twice and emit a large
never-run slow path).

## S11 (2026-12-07): fusing the member read — a clean win, but not the weight

The handoff's "next lever" was the optimizing tier's per-member-read expansion:
`emit_named_read` emits `MemberCellLoad` (a speculative value-cell load) then
`MemberGuard` (which re-computes the cell address, validates id/name/generation,
and re-checks the live value equals the speculative one). Nothing can run
between them, so the load and its re-check are one probe.

`pass/fuse_member_read.rs` now rewrites the adjacent pair (load used only by the
guard, same object and atom) into a single `Op::MemberRead` that validates then
loads, and the guard's slow path (map/chain/field/helper) is unchanged. The pair
is left intact through the passes that match it for scalar replacement and
read-guard pruning, and fused just before `dce` drops the dead load.

Measured (cross-binary, interleaved, min-of-7 vs the S10 binary): deltablue
+0.3%, earley-boyer +0.3%, navier-stokes +0.1%, crypto +0.9%, richards +0.4%,
splay -0.4%, raytrace +0.9%, regexp -1.6% — **geomean ~+0.1%, i.e. neutral**.
Compile time is identical (deltablue 368 ms both). So the double value-cell
probe was NOT a wall-clock bottleneck: the slow arms (map-keyed shape, chain,
field) dominate when the value cell misses, and the value-cell probe's ~6 extra
instructions are hidden by the core. The change is kept because it removes
provably redundant work and the speculative-value concept (a simplification),
but it is not a performance win and the handoff's hypothesis is falsified.

Corpus results identical, `cargo test --workspace` green. The remaining cost in
the opt member read is the *slow* path (value-cell miss -> map/chain/field), not
its duplication.
