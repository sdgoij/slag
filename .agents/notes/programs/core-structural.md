# The core-structural program: fix the fallback, not the fast path

- Date: 2026-12-13
- Status: Proposed
- Benchmark home: `root@donoteat.nl` (6× AMD EPYC, 24 GB RAM, Ubuntu 24.04.5), at commit `3249e7ed`, rust 1.98.0.
- Supersedes: the micro-cut framing of the archived `.notes/octane-perf-plan.md` §1–§5. It does not supersede that plan's landed results (the 256-consult floor, the respec threshold, the sampler guard); those stay.

## 0. The thesis

The engine is not slow because a pass is missing. It is slow because every fast mechanism is a special case over a naive core, and the special cases decline: 29 of 83 corpus workloads lower every body they compile; the other 54 stop on a call-, control-, or literal-shaped step and run the string-keyed, allocation-per-evaluation, linear-scan interpreter. The 64.5x Octane geomean is the **fallback** being 10-100x off, not the fast path being 20% short.

This program changes the core and deletes the special cases. It is a set of structural changes measured at phase boundaries, not a list of micro-cuts.

## 1. Target

- **Primary**: the Octane geomean `node/slag` over the 14 scored rows, **64.5x → ≤ 20x** (a ≥3.2x engine improvement on the scored metric).
- **Mechanism referee**: the generic (uncertified) body's per-op cost **≤ 2x** the certified body's on the 54 fragmented corpus rows. This is the number the plan actually believes; the geomean is the probe.
- **Never worse**: no scored row or corpus row below its phase-0 value; corpus differential `mismatches=0` across jit / register / jitless / node; test262 0 fail / 0 crash / 0 hang; `jit/reg ≥ 0.95` on every scored row.
- **Not a target**: one row's headline, a micro-benchmark, or the corpus total (it swings ±20% through a single row).

## 2. Out of scope (the micro-cuts this program replaces)

- Store-site feedback, own-read recording, typed member stores (the archived plan's §2.1–§3.2): these are fast-path patches over the core.
- The superinstruction pass (scoped and refused; 0% of the scored jit rows).
- Another flat gate knob: the compile model is re-based, not re-tuned.
- Lowering any gate, or a from-scratch rewrite.

## 3. Phase table

| # | Phase | Referee | Expected | Gate / kill |
|---|-------|---------|----------|-------------|
| 0 | Benchmark home + baseline | the 14 scored rows, the corpus, the tier split | reproduces the survey within a stated band | baseline recorded; VM idle-stable |
| 1 | P2a: atom-keyed property keys | cold member read/store ns; regexp, gbemu, splay | −1–9% on the row (the interner share); the shape/env index is the larger half | <10% on the gbemu store and env rows → stop before P2b |
| 2 | P2b: shape index + resolved env | shape build; the env rows (`globals/*`, `construct_churn`) | −20–40% on the env/shape paths | <10% on the env rows → stop before the shape index |
| 3 | P1: compact bytecode | IR bytes/body; `SLAG_JIT_COMPILE_MS`; the fragmented rows | IR 7–11x smaller; compile −20–40% | `Step` ≤32 B but codegen ms/body not −20% → stop |
| 4 | Compile model, re-based | compile share on gbemu/mandreel; evictions | compile ≤10% on the storm rows | compile share not ≤10%, or evictions not near zero → stop |
| 5 | Object / closure split | allocation volume; gbemu, `construct_churn` | −15–25% on allocation-heavy rows | allocation volume <15% or row <15% → stop |
| 6 | Activation / call model | call-heavy rows; `frame_build`; lane calls | −20–30% on the call paths | any correctness regression, or <20% → stop |
| 7 | Regexp VM (contingent) | matcher time; the regexp row | matcher −50%, row −20% | after P2 the matcher share <20% → skip |

Intermediate commits may regress rows during a phase; they must say which rows and why in the commit message. The "no row below its phase-0 value" rule applies at the **phase boundary**, not per commit.

### 3a. The phase-1 census (2026-12-13) and the revised order

The sampled profiles on the survey rows (`scratch/prof-1211/*.top.txt`) bound
the member-path share. The atom↔string round trip (`intern` + `lookup`) is
~0.8% on mandreel, ~1.1% on code-load, ~1.4% on regexp, ~1.5% on raytrace,
~1.7% on deltablue and ~8.9% on earley-boyer; the member+shape path is ~2–15%.
It is a **single-digit lever on most rows**, not the 20–35% phase 1 guessed.

What dominates instead is the compiler. gbemu spends ~25% of its samples in
regalloc2 alone (the survey's whole-Cranelift figure is 36%); the opt-hurts six
are 20–68% compile. The regexp row is ~41% in the matcher (`predicate_matches`,
`scan_predicate`, `SmallStack::push<Task>`, `match_at`, `Rc::from_iter_exact`),
so P3 is a strong one-row lever, not a general one.

**Revised execution order**: `P1` (compact bytecode, the compiler's input) →
the compile model (phase 4) → `P2a`/`P2b` (the fallback, and the mechanism
referee) → the object/closure split → the activation model. `P3` can run in
parallel with `P1` (it is a contained crate) and is the regexp row's lever;
the profile raises its expected row delta to ~1.5–2x if the matcher halves.

The phase definitions below are unchanged; only the recommended order and the
phase-1 expectation are revised.

## 4. Phase detail

### Phase 0 — benchmark home and baseline

- Stand up the VM (`3249e7ed`, rust 1.98.0), pin one node version for the whole program (the survey used 22.23.1; the VM has v24.24.0), and record it.
- **Landed 2026-12-13**: the in-repo corpus (83 rows, `mismatches=0`; mean slag/node reg 12.34 / jit 7.76 / jitless 2.76) and `--jit-bench` (16/16 `result-ok`). The raw logs are `programs/core-structural-*.txt`; the record is `.agents/notes/perf.md`.
- **Remaining**: the Octane 14 rows (the 12 MB `bench` + 1.6 MB `harness`; the 1.6 GB directory is engines/data and stays off the VM) and the census/Member counts.
- **Gate**: every referee recorded; the VM idle before each run; a cross-engine delta is re-baselined, never compared across a node version.
- **Budget**: 1 day. **Rollback**: none (no engine change).

### Phase 1 — P2a: atom-keyed property keys

- **Mechanism**: `get_member_name`'s cold path converts an atom to a `JsString`, looks the property up, and interns the string back to an atom — up to two process-global `Mutex` locks and 96 bytes of copying for a property the bytecode already keyed by an atom. Make `PropertyKey::Atom(AtomId)` the key end to end; materialize a `JsString` only for enumeration, diagnostics, and `toString`.
- **Cost removed**: the atom↔string round trip and the interner on every cold property read; the global-lock contention it can take.
- **Share**: the sampled profiles put `intern`+`lookup` at ~1–9% of a row (earley-boyer 8.9% is the outlier; gbemu, regexp, raytrace, deltablue, code-load and mandreel are all ≤1.7%); the member+shape path is ~2–15%. The key change is a single-digit row lever; it is the prerequisite for the shape/env index, which is the larger half of P2.
- **Budget**: 1–2 weeks. **Rollback**: keep the string-key path behind the same seam until the phase gate; the interner stays for the parse path.
- **Kill**: if the gbemu member store and the env rows move <10%, stop before P2b.

### Phase 2 — P2b: shape descriptor index + resolved environments

- **Mechanism**: `Map::find` and `field_offset` are linear scans over the descriptor vector, so an n-property object's own read is O(n) and building a shape is O(n²); `DeclarativeEnv` resolves names by content-equality scans (up to 2·d·N comparisons at depth d). Build a per-shape `atom → slot` index once at fork, and a per-env `atom → slot` index; emit `(depth, slot)` for uncertified bodies so the fallback resolves by index, not name.
- **Cost removed**: the O(n) shape walk, the O(n²) shape build, and the env name scans — the ~5x certified-vs-env gap the construct-churn note recorded.
- **Share**: the env rows and every uncertified body's property access; phase 0's census bounds it.
- **Budget**: 2 weeks. **Rollback**: the shape/env index is additive; keep the linear scan as the fallback until the gate.
- **Kill**: if the env rows move <10%, stop before the shape index (the audit's criterion).

### Phase 3 — P1: compact bytecode

- **Mechanism**: `Step` is 184 bytes and 236 variants because closure/literal variants carry inline payloads, and there is no constant pool; `PushStr` boxes a fresh GC value per evaluation. Add a traced per-body constant pool (`PushConst(u32)`), move the rare payloads (site cells, chains, names, regexp sources) to per-body side tables, and shrink `Step` to ≤32 bytes (target 24; 16 is reachable).
- **Cost removed**: the compiler's input (lift → SSA → regalloc) shrinks 7–11x; the per-literal 5.5 ns box; the payload copying in the four-file mirror.
- **Share**: the compile share is 36% of gbemu and ~24% of mandreel; the fragmented interpreter rows pay the step cost directly.
- **Budget**: 3–4 weeks (wide but mechanical). **Rollback**: the old `Step` stays until the phase gate; the pool is traced so semantics do not move.
- **Kill**: if `Step` is ≤32 bytes and codegen ms/body has not fallen ≥20% on the compile-heavy rows, stop.

### Phase 4 — compile/benefit model, re-based on the compact IR

- **Mechanism**: the gate admits a body on work-so-far; on the Octane rows the admitted bodies' lifetimes do not repay the compile (the recorded per-body cost spans ~0.4 ms for a small body to 12–173 ms for a large one), and the cache evicts and rebuilds (gbemu 26 evictions). Re-base admission on the cost *after* P1: a cost-aware rule (compile cost vs the body's remaining work) and a persistent code cache that does not evict a body still in flight or still hot.
- **Also here**: the pdfjs `TypeError` and the box2d/typescript stall are the same deopt/rebuild/evict storm; the storm rows must score in jit mode and stop growing code pages before the first collection.
- **Cost removed**: the compile share on the storm rows and the eviction/recompile loop.
- **Share**: the six opt-hurts rows plus pdfjs; the largest scored lever after P2.
- **Budget**: 2 weeks. **Rollback**: the current thresholds stay as the fallback; the cost model is a seam.
- **Kill**: if the compile share on gbemu/mandreel is not ≤10%, or evictions do not approach zero, stop.

### Phase 5 — object / closure split

- **Mechanism**: `JsObject` is 416 bytes (16 inline fields plus a cache zoo: array/typed-array mirrors, two version counters, a chain epoch, prototype/deferred flags), and `Function` is 584 bytes, so a closure costs ~1 KB. Move the caches to the shape or a side table keyed by object id; keep one authoritative property store; split the immutable function record (code, source, params, shape) from the per-closure cells (environment, name, prototype); target object ~120–160 bytes and a small closure.
- **Cost removed**: allocation volume and GC scan. The 16-byte arena granularity makes field-shrinking alone instruction-neutral; this phase moves whole bytes and whole representations, not one field.
- **Share**: allocation-heavy rows (gbemu, `construct_churn`); the audit says the win is there, not on a tight arithmetic loop.
- **Budget**: 2–3 weeks. **Rollback**: the old layout behind a feature/seam until the gate.
- **Kill**: if allocation volume does not fall ≥15%, or the allocation-heavy rows do not, stop.

### Phase 6 — activation / call model

- **Mechanism**: every non-leaf call takes a 1440-byte `Vm` from a pool, resets it, pushes a 128-byte `ExecutionContext`, and returns it; the five leaf lanes exist to avoid that, each with a page of save/restore traps. Replace it with one activation stack for args/locals/context ids; make the leaf lanes the only path; delete the `Vm`-per-call.
- **Cost removed**: the call-ladder overhead and a large part of the lane trap surface (this phase deletes special cases rather than adding one).
- **Share**: call-heavy rows; raytrace's `frame_build` is 7.3% and it makes 4.28M lane calls.
- **Budget**: 3–4 weeks (highest risk). **Rollback**: the old call path stays until the phase gate; suspension and leaf-lane correctness is the gate.
- **Kill**: any correctness regression, or <20% on the call-heavy rows, stops the phase.

### Phase 7 — regexp VM (contingent)

- **Mechanism**: the matcher copies the whole remaining continuation per choice point (`Rc::from(tasks.as_slice())`) and keeps a hash memo; compile to an instruction program and run a pike VM for the backref-free case, backtracking only for captures/backreferences.
- **Share**: the baseline record says the matcher is ~31% of the regexp row and control machinery ~27%, so a matcher-only change moves the row by at most ~30%. The archived audit's "row ≥2x" kill is unreachable and is re-scoped here.
- **Gate**: after P2, re-measure the matcher share; if it is <20%, skip. Else target matcher −50% and row −20%.
- **Budget**: 1–2 weeks. **Rollback**: the AST matcher stays as the fallback behind a seam.

## 5. Measurement on the VM

- **Machine**: 6× AMD EPYC, 24 GB RAM, Ubuntu 24.04.5, 348 GB disk, single-tenant. No cpufreq governor is exposed (virtualized), so run when the host is idle and record the control row.
- **Toolchain**: rust 1.98.0 (pinned); one node version for the whole program (the survey used 22.23.1; the VM has v24.24.0). If node changes, re-baseline both engines; never compare across a node change.
- **Protocol**: same-binary seam, interleaved `A B A B`, min-of-each; rotate the arm order on odd rounds; a control row the change cannot touch; an amplified standalone row before trusting a small corpus delta; the corpus differential exact; the tier split; `SLAG_JIT_COMPILE_MS`.
- A two-binary A/B cannot price anything below the release layout; use it only as a gate after the seam agrees.
- **Record**: `.agents/notes/perf.md`, dated, with the commit, the node version, and the machine.

## 6. Dependencies and ordering

- P2a → P2b: the atom key type unlocks the shape/env index.
- P1 → Phase 4: the compile model is re-based on the compact IR; tuning it before P1 would tune the wrong cost.
- P2b and P1 are independent; they can run as two workstreams.
- Phase 5 after P2a/P2b: the object split depends on one authoritative property store.
- Phase 6 last: it deletes the call lanes the earlier phases rely on.
- Phase 7 after P2: re-measure the matcher share before committing the budget.

## 7. Budget, rollback, and the unit of work

- **Budget**: phase 0 one day; phases 1–7 roughly 8–12 weeks of directed work, one phase at a time.
- **Rollback**: every phase keeps the old path behind a seam until its gate passes; the fallback stays in the binary for the whole program. A phase that misses its kill criterion is deleted at its rollback commit, not carried.
- **Unit**: one phase per program commit series, with the phase's docs in the same commits. The per-commit 2% row gate is re-scoped to the phase boundary; the corpus differential, test262, clippy, fmt are never waived.

## 8. Risks

- **P1's blast radius** (interpreter + JIT + the four-file mirror) is the largest; the ≤32-byte/20% kill criterion bounds it.
- **Phase 6** can regress correctness in suspension and the leaf lanes; it lands last and gates on the full corpus.
- **The VM's node version** differs from the survey; a cross-engine delta is re-baselined, not compared across versions.
- **The compact IR** changes the compile cost the phase-4 model uses; do not tune the model twice.

## 9. Definition of done

- The geomean gap is re-measured on the VM and recorded with a number, alongside the tier split.
- `jit/reg ≥ 0.95` on every scored row; pdfjs scores in jit mode; the compile share is ≤10% on gbemu/mandreel.
- The corpus differential is exact and test262 is 0 fail/crash/hang at every phase boundary.
- Each phase's rollback path is removed only after its gate passes, and the phase's docs and the perf journal entry land with it.

## 10. Status (2026-12-13)

- **Phase 0**: the VM baseline (in-repo corpus + `--jit-bench`) is recorded in
  `.agents/notes/perf.md`; the 14 Octane rows remain a phase-0 task.
- **Phase 3 (P1), first slice landed** (`acf81ebb`): the constant pool and
  `Step::PushConst`, behind `SLAG_CONST_POOL`. The VM literal probe is ~1.8–2.0x
  on the loop and the corpus is neutral (`mismatches=0`). **Step compaction
  (the payload-index + Step ≤32 B slice) was attempted and rolled back**: `Step`
  184→24 B and step storage 7.66x smaller, all gates green, but the codegen
  kill failed (compile ms/body −2 to +3% on the compile-heavy rows) because
  Cranelift's cost is per step/edge, not per input byte. Phase 3 is closed on
  that kill; do not re-open Step compaction without a new codegen mechanism.
- **Phase 7 (P3): first slice landed opt-in** (`7e92c82c`): the Pike VM wins on
  backtracking/literal-search shapes and loses on simple loops and capture
  repeats, so `SLAG_REGEXP_VM` defaulted off. **Follow-up landed 2026-12-18**:
  a whole-program `ScanPlan` for simple unbounded linear repeats, inline `Caps`
  (four groups inline, boxed fallback), `SmallStack` thread lists, and a
  shape-based default heuristic (`SLAG_REGEXP_VM=0/1` force AST/VM, unset:
  scan-plan shapes and mandatory nested repeats take the VM). `opcost/regexp_test`
  −45.3% jit / −51.2% jitless (15 reps), Octane `regexp` parity (45.65 vs 45.8
  median), crate harness capture/simple-loop shapes 1.6–4.7x.
  See `.agents/notes/regexp-vm.md` and `.agents/notes/perf.md`.
- **Phase 4 (compile/benefit model), first slice landed 2026-12-17**: the tier-up gate now counts
  interpreted steps consistently (a loop back edge adds the body's step count) and scales the work
  threshold by body size (`steps * 8192` plus the 16 384 floor); the 256-consult trigger is removed.
  Compile-ms diagnostic sums on the VM: box2d 2 986→2 007 ms, gbemu 2 028→1 336 ms, pdfjs 950→667 ms,
  typescript 13 218→9 107 ms, regexp 2 349→405 ms; Octane scores rose on box2d/gbemu/pdfjs/mandreel/
  typescript with the other rows within noise. **Second slice, same day**: a deopt invalidation
  now resets `jit_work`/`jit_calls`, so a rebuilt body must re-earn its work threshold as an
  interpreted body; typescript compile 9141→8365 ms and evicted bodies 43→37, box2d 2162→1990 ms
  and evicted 8→7, pdfjs 705→645 ms and evicted 3→2, deltablue 375→339 ms. The same reset on the
  re-specialization path was removed after it made splay abort in `object_fast`. A three-rep
  interleaved VM sweep (15 rows × baseline vs k8192 vs k4096) confirmed keeping `8192`: score
  geomean +6.9% over the 5213fb40 baseline, k4096 +0.4% over k8192 within noise while compiling
  more bodies; mandreel wall time is the one caveat (14.9 s vs baseline 13.8 s at k8192, 14.4 s
  at k4096). Remaining phase-4 work: shrink the residual compile share toward the ≤10% kill
  criterion (gbemu ~26%, box2d ~41%, typescript ~18%, mandreel ~11%).
- **Phase 4 stopped (2026-12-17)**: the residual compile-share kill fired; the landed gate slices
  stay, but no further phase-4 investment. **Phase 1 (P2a) landed 2026-12-17**: cold
  identifier/member fallbacks keep the `AtomId` instead of `lookup` → `from_js_string` →
  `intern`; VM 3-rep A/B on 6 rows was within noise (richards +3.4%, earley +3.8%, regexp
  +1.8%, raytrace +2.8%, gbemu −2.8%, deltablue −2.5%), compile counts unchanged, corpus 83
  rows `mismatches=0`. Host `&JsString` APIs and env binding tables remain string-keyed.
- **Phase 2 (P2b), shape half landed 2026-12-17**: `Map::find`/`field_offset` now use a lazy
  per-map `AtomId → ordinal` index (symbol keys keep the linear fallback; cleared on mutation;
  not cloned on fork). An eager clone-on-fork version regressed VM corpus
  `objects/spread_assign` +12.6%; the lazy form is neutral there and gbemu +3.2% on Octane
  (deltablue/box2d/earley within noise). Descriptor-vector cloning on fork remains O(n²).
- **Phase 2 (P2b), environment half landed 2026-12-17**: lazy thresholded (8) name→slot index on
  `DeclarativeEnv`/`EnvNames` (dynamic index in boxed `EnvExtras`, shared index boxed on the names
  table, invalidated on mutation/snapshot rebuild, small-table scan inlined). Record sizes stayed
  80/32 bytes; the first inline-index version regressed VM spread_assign +9.2%, fixed by boxing and
  inlining (single-row 12-rep neutral; corpus subset 16 rows within noise). Gates: runtime 1238,
  jit 435, corpus 83 rows `mismatches=0`.
- **Phase 2 (P2b) env-slot emission attempted and reverted 2026-12-17**: post-emission rewrite
  of uncertified bodies to `(depth, slot, name)` env-slot steps with exact name fallback passed
  gates (runtime 1247, jit 435, corpus 83 `mismatches=0`) but measured neutral-to-negative on the
  VM Octane rows (deltablue −0.7%, gbemu −0.7%, box2d −2.0%, earley-boyer −1.0%) and neutral on
  the 16-row corpus subset; patch kept at `scratch/envslot.patch`, not carried.
- **Phase 5 (object/closure split), first slice landed 2026-12-17**: lazy `ObjectExt` holds
  `private_elements`/`boxed`/`internal_fields`; `JsObject` 416→368 B payload (class 432→384,
  −11.1%), `Function` 584→536 B (class 608→560, −7.9%); `property_index` stays inline (moving it
  regressed `many_objects_read` +4.2% and `object_alloc` +5.5% via extra 112 B boxes).
  `construct_churn` −2.2% in 12 reps, gates green.
- **Phase 5 `FunctionExt` attempted and reverted 2026-12-17**: boxing
  `home_object`/`resolver` regressed VM `builtins/promise_churn` +28–44% (every resolving
  function uses resolver and paid an extra 64 B box; total 592 vs 560). Patch at
  `scratch/funcext.patch`, not carried.
- **Phase 5 `PropertyKind` compaction attempted and reverted 2026-12-17**: canonical
  `Value::Undefined` accessor sentinel shrank `Property` 40→32 B and `JsObject` 368→352 B
  (class 384→368) with green gates, but VM `objects/many_objects_read` regressed +6.3% in the JIT
  (20 interleaved reps; register flat). Patch at `scratch/propcompact.patch`, not carried.
  Phase 5 boxing/shrinking levers have not paid beyond the landed `ObjectExt` slice.
- **Phase 5 class-320 slice landed 2026-12-17**: diagnosed the `PropertyKind` regression as
  class-368 alignment; combined compact `Property` (32 B), `property_index` into `ObjectExt`
  (96 B), and `INLINE_FIELDS` 7 to reach `JsObject` 304 B payload / **320 B box class**
  (`Function` 472 B). VM: many_objects neutral, spread_assign −7.5–7.9%, construct_churn −1.1%;
  Octane 3-rep deltablue +6.6%, box2d +6.9%, gbemu +2.7%, richards +2.0%. `promise_churn`
  noisy (watch Function class 496). Gates green.
- **Phase 5 Function class alignment landed 2026-12-17**: 16-byte pad moves `Function` from
  class 496 to the 64-aligned **512 B class** (488 B payload, still 48 B below the old 560 B).
  Fixes `promise_churn` (−6–10%) and improves closure/object corpus rows (−0.6 to −5.8%);
  Octane is neutral within noise (five-rep vs `7825343a`: deltablue −4.2%, gbemu −0.4%,
  box2d +2.5%, richards +0.6%).
- **Phase 6 prerequisites landed 2026-12-17**: `SLAG_CALL_CENSUS` counts the call lanes at
  exit; `VmCold` moves 13 cold fields behind `Option<Box<VmCold>>`, `Vm` 1440→1056 B, reset
  drops the cold box. Census: calls corpus pooled `pool_take=48k` vs `jit_leaf=992k`; raytrace
  `pool_take=2.96M` (pooled ladder dominant). VM performance neutral within noise. Gates green.
- **Phase 6 activation slice landed 2026-12-17**: `VmScratch` carries the `args` /
  `args_base_stack` watermarks and `nested_call_eligible` admits vector-call/construct
  steps; a general shared-Vm nested lane (`Vm::run_nested_call`) runs certified and
  env-path/AST ordinary calls on the caller's Vm, and `Vm::run_nested_construct`
  does the same for certified base constructors; `complete_call`, `call_slow`, and
  `step_construct_from_args` route to them. Compiled `EnterTry` now initializes
  `TryFrame::saved_strict`. VM census: raytrace `pool_take` 3.27M→1, gbemu 12k→1,
  raytrace `--jitless` 5.47M→1. A/B: raytrace +5.0–7.1% (11-rep/5-rep), raytrace
  `--jitless` +11.9%; gbemu/box2d/deltablue/navier within ±2%, corpus subset geomean
  −1.0%, closures −0.2%. Gates green. Still on the pooled funnel: top-level/eval,
  host-originated calls without a caller Vm, generators/async, class constructors
  and derived/field constructors, cross-realm, debug-attached, terminating,
  tail-call/`SuperCall`/`Yield`/`Await`, non-certified constructors.
- **Phase 6 slice 2 landed 2026-12-17**: env-path constructors (`run_nested_construct`
  mirrors `ordinary_construct`'s slow branch), bound-chain unwrap in
  `run_nested_call`, and host/builtin callbacks on the innermost active Vm
  (`current_active_vm`, `try_host_nested_call`, `try_host_leaf_entry`; call-origin
  tags keep VM-fallback/bound-forward origins off the host retry). Census: box2d
  `pool_take` 283k→1, typescript 39.6k→1, pdfjs 149k→143k, code-load 329→292.
  Octane neutral (box2d −0.7%, pdfjs +0.1%, typescript +0.3%; controls ±3%),
  corpus subset +0.9% with a `spread_assign` +4–6% layout swing on zero lane
  activity. Gates green. Remaining pooled shapes: `TailCall*` bodies (pdfjs 143k,
  needs reset isolation), derived/fields/private/decorator constructors, class
  field initializers, generators/async, cross-realm, debug-attached, terminating,
  `SuperCall`/`Yield`/`Await`, eval/script/module entries.
- **Phase 6 slice 3 landed 2026-12-17**: nested tail-call frame replacement via a
  per-nested-activation preserve-floor (`Vm::nested_floor`, `reset_for_tail_call`,
  `reset_nested`, `carve_nested_frame`); `nested_call_eligible` admits
  `TailCall*`/`TailTaggedTemplate`, `same_stack_eligible` keeps excluding them;
  JIT tail cleanup/self-vector handle `leaf_frame_base`. `Vm` 1056→1088 B.
  Census: pdfjs `pool_take` 143k→1 (`nested_tail` 255k→0); every Octane row now
  has `pool_take=1` (the eval/script entry). A/B: pdfjs 15-rep −1.0%, box2d
  15-rep −2.0%, others ±4% noise; corpus subset geomean −1.2% (closures −0.7%).
  Gates green. Remaining pooled shapes are the declined families only: derived
  constructors, constructors with instance fields/private methods/decorators,
  class field initializers, generators/async, cross-realm, debug-attached,
  terminating, `SuperCall`/`Yield`/`Await` bodies, and top-level/eval/module.
- **Regression audit 2026-12-18**: head is much faster than the 2026-11-15
  baseline (corpus subset jit geomean −31.5%, jitless −5.1%; working Octane rows
  all faster) and neutral-to-better than pre-program `5213fb40` (corpus +0.4%,
  box2d/pdfjs +23–26%). But `--jitless` `opcost.js` is +15% and corpus jitless
  `own_read` +21.7%, `spread_assign` +10.3%, `warm_store` +6.3%, globals rows
  +4.5–5.5%. Bisect pinned two layout/codegen steps: `10d435c0` (async_generator
  only) and `0c67d209` (`ir.rs` `BuilderLength` + `run_leaf_ops` wrapper);
  alignment flags (`-align-all-functions=5`, `-align-all-blocks=5`) do not fix
  it. Recorded in `.agents/notes/perf.md`; future gates compare against a pinned
  baseline binary, not only the previous commit.
- **Register-loop regression root-caused and fixed 2026-12-18**: the
  `run_leaf_ops` wrapper's `let result = …; if result.is_err(); result` copied the
  48-byte `Result<Completion, JsError>` on every `RunRegBody` visit. Matching on
  the call directly recovered `own_read` jitless 33.2→27.0 ms and `opcost
  --jitless` 91.1→77.8 ms (month 26.6 / 77.2), `spread_assign` −4.6%, `warm_store`
  −3.7%, `proto_read` −2.3%, globals −8.3%, `strings/concat_loop` unchanged. The
  parallel split prototype was slower and reverted; the match is the whole change.
- **Phase 6 slice 4 landed 2026-12-18**: class-field base constructors nested
  (`run_nested_construct_impl` mirrors `ordinary_construct`'s slow branch:
  FunctionEnv + `initialize_instance_elements` before declaration instantiation,
  frame carved on `vm.stack` for certified-scope bodies, full isolation).
  Field-ctor probe `pool_take` 400k→1, jit −6.5% / jitless −8.8%; scored rows
  unchanged (`ctor_fields` was already 0 there; builtin `ctor_non_ecma` and
  derived `SuperCall` remain pooled). `NestedFloor`-behind-`Vm::cold` tested and
  reverted (own_read jitless +5%); `Vm` stays 1088 B. Gates green.
- **Phase 6 slice 5 landed 2026-12-18**: derived constructors nested (both the
  env/AST branch for any body with `super()` — `allow_super = false` keeps
  class constructors off scope certification — and the certified branch for
  derived bodies without super syntax plus default-derived constructors):
  uninitialized `this`/TDZ slot, `FunctionEnv` with `new_target == callee`,
  `current_new_target` set on the env branch, `SuperCall` binding this and
  initializing instance elements, spec return rules, new
  `nested_construct_eligible` + `construct_gate` admitting `SuperCall` while
  plain-call/same-stack gates keep excluding it. `ctor_derived` slot retired.
  Derived probe jit −2.6% min / −5.7% med, jitless −4.1% / −1.9%; default
  derived probe −5.7 to −8.2%; `pool_ctor_slow`/`ctor_derived` 200k→0,
  `nested_construct_ok` 0→200k; scored rows unaffected (`ctor_derived=0`).
  Gates green (runtime 1269).
- **Phase 6 status**: pooled-Vm call and construct lanes are closed for every
  scored row (`pool_take=1` from eval/script entries) and for derived
  constructors (slice 5). Remaining declines are non-ECMAScript/builtin
  constructors (no pooled Vm in `function::construct`), class-field-initializer
  constructors, generators/async, cross-realm, debug-attached, terminating, and
  eval/module entries. **Phase 7 (P3) follow-up landed 2026-12-18** (see above).
- **Compiled-tier helper density studied 2026-12-18**: `JIT_HELPER_STATS=1`
  on the scored rows shows compiled per-step code calls Rust helpers per
  operation: raytrace `AssignMemberName` 8.14M, `ArgsPush` 6.52M, `ArgsBase`
  2.70M, `Construct` 2.70M, `GetMemberName` 3.08M, `CertifiedCall` 2.24M;
  deltablue `GetMemberName` 7.93M, `CertifiedCall` 7.73M, `LeafCallFill` 5.50M.
  **First slice landed**: `Step::ConstructFast` fuses plain-argument `new` in the
  bytecode compiler and lowers to the existing `construct_args` helper in the
  per-step tier / `Op::ConstructArgs` in the opt lift; interpreter
  `do_construct_fast` avoids the vector `split_off` allocation. Helper census
  raytrace total 28.47M→19.24M (−32.4%; ArgsBase/ArgsPush/Construct →0,
  ConstructArgs 2.70M); construct probe jit −4.3% min / −6.5% med, broad
  Octane rows flat/layout-neutral (helper call overhead is ~1.5 ns; see
  `slag-jit/SKILL.md`). Gates green (runtime 1272, jit 444). Remaining helper
  families for later slices: member store (`AssignMemberName`), member read
  (`GetMemberName`), `CertifiedCall`/`LeafCallFill`.
- **Certified-lane frame-build slice 2026-12-18**: cut the per-call frame
  build in `certified_lane_inline` (single callee decode passed as `&Function`,
  const-generic `CONSTRUCT`, inlined cached resolution with precomputed
  id/site/slot, cold-outlined derived resolver, `none_jit_error()` context init,
  capacity-checked explicit stack fill instead of `resize` + per-call `reserve`,
  `lane_stats::begin`, plus a new `phase_restore` measurement at 63 cycles vs
  254 pre-entry on deltablue). Deltablue `pre_cyc` 269.5→253.6 (−5.9%), score
  median 690.5→731.5 (+5.9%, 8 interleaved reps); gates green (jit 448).
- **Scoreboard 2026-12-18**: head (`60c5a38d`) is +12.4% geomean over
  pre-program `5213fb40` on a single-rep Octane sweep (deltablue +7%, raytrace
  +7%, earley +10%, regexp +6%, pdfjs +26%, mandreel +51%, gbemu +26%, box2d
  +40%, typescript +11%; richards/crypto/code-load/zlib flat). Call census:
  every scored row has `pool_take=1`; remaining construct declines are
  non-ECMAScript (builtin) callees handled without a pooled Vm. The certified
  JIT lane frame build (`SLAG_LANE_STATS=1`, pre-entry only) is now the largest
  remaining component on the big-gap rows: **43.5% deltablue** (8.38M calls,
  272 cyc each), **16.1% earley-boyer**, **14.7% raytrace**, 6.0% box2d, 1.6%
  gbemu, 0.6% regexp. **Next**: the C1 certified-lane frame-build rework (see
  `.agents/notes/perf.md` 2026-12-18), plus a fresh jit/reg tier split; keep the
  pinned-baseline gate.
- **Successor program 2026-12-18**: the tier-gate re-check and `perf` profile at
  `b3a7b5c2` are recorded in `.agents/notes/perf.md`; the next structural work
  is `.agents/notes/programs/core-runtime.md` (object model, baseline tier,
  call lanes).
