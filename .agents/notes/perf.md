# Performance journal

The live record for performance work. The procedure is the `slag-perf-measurement`
skill; this file is the dated evidence and the standing baseline. The plan of
record is `.agents/notes/programs/core-structural.md`.

## The benchmark home

As of 2026-12-13 the measurements run on a dedicated, single-tenant VM:

- host: `root@donoteat.nl` — AMD EPYC-Milan, 6 vCPU, 24 GB RAM, Ubuntu 24.04.5
  (kernel 6.8), 348 GB disk.
- toolchain: rust 1.98.0 (pinned by `rust-toolchain.toml`).
- node: v24.24.0. The 2026-12-11 Octane survey used node 22.23.1; **do not
  compare a cross-engine delta across a node change** — pin the node version for
  the whole program and re-baseline both engines when it moves.
- checkout: commit `3249e7ed`, built with `cargo build --release -p cli`
  (2m23s on the VM; a 19 MB `target/release/slag`).
- no cpufreq governor is exposed (virtualized). Run when the host is idle and
  keep the control row; the interleaved protocol is the guard, not the machine.

## 2026-12-13 — phase-0 baseline (VM)

The baseline the `core-structural` program compares against. Raw logs:
`programs/core-structural-corpus.txt` (83 workloads, five modes) and
`programs/core-structural-jitbench.txt`.

### In-repo corpus (`node tools/corpus/bench.js`)

83 rows, **`mismatches=0`** (all five modes agree). Gaps are slag/node ms; lower
is better.

| family | n | regGap | jitGap | jitlessGap |
|--------|---|--------|--------|------------|
| app | 1 | 1.05 | 0.99 | 1.94 |
| arrays | 6 | 10.54 | 6.85 | 2.85 |
| builtins | 7 | 5.10 | 4.95 | 3.15 |
| calls | 7 | 8.26 | 7.49 | 2.63 |
| control | 5 | 12.67 | 12.83 | 3.36 |
| globals | 4 | 2.88 | 2.68 | 0.61 |
| language | 3 | 6.41 | 5.67 | 5.00 |
| objects | 7 | 29.30 | 5.68 | 2.05 |
| opcost | 38 | 14.13 | 9.41 | 2.74 |
| strings | 5 | 6.10 | 5.22 | 3.36 |
| **overall** | **83** | **12.34** | **7.76** | **2.76** |

The rows that carry the plan's phases (jitGap, and the mechanism):

- `objects/compound_assign` 7.51, `objects/warm_store` 6.37,
  `objects/own_read` 9.95, `opcost/proto_method_call` 3.41,
  `opcost/regexp_test` 21.53 — the member/read/store paths (P2).
- `control/for_in` 7.72, `control/try_catch_loop` 27.37,
  `calls/recursive_fib` 6.93 — the fallback/call paths.
- `globals/declarative_read` 5.54, `globals/nested_read` 0.05 — the env path.
- `language/statements/for-in/head-let-...` 6.04 — the fragmented interpreter row.
- `app/frame_render` 0.99 — the app-shape control row.
- `strings/concat_loop` 1.22 — the rope path.

### `--jit-bench`

16/16 `result-ok`; jit/interp ratios 0.08–0.38. Representative: arithmetic
7.91 → 1.64 ms (0.21), property read 9.65 → 3.04 (0.31), typed-array read
48.90 → 6.50 (0.13), non-leaf call 13.89 → 1.16 (0.08).

### What this baseline is and is not

- It is the **mechanism referee** (the in-repo corpus) and the self-contained
  JIT smoke. It is what every phase is compared against.
- It is not the Octane 64.5x table: that is the survey's node-22.23.1 run. The
  14 Octane rows are still a phase-0 task (the 12 MB `bench` + 1.6 MB `harness`;
  the 1.6 GB directory is engines/data and stays off the VM unless a row needs
  it).

## 2026-12-13 — phase-1 scoping census (profile bound)

Source: `scratch/prof-1211/*.top.txt` (the survey's sampled profiles; shares are
sampled, not exact counts).

| row | interner (`lookup`+`intern`) | member+shape | compile | matcher |
|-----|------------------------------|--------------|---------|---------|
| gbemu | <0.5% (below top) | ~10% | ~25% regalloc2, ~36% Cranelift | — |
| regexp | 1.4% | ~2% | ~1% | ~41% |
| earley-boyer | 8.9% | ~15% | ~9% gate/compiler | — |
| raytrace | 1.5% | ~5% | small | — |
| deltablue | 1.7% | ~6% | ~10% regalloc2 | — |
| code-load | 1.1% | — | — | — |
| mandreel | 0.8% | — | ~24% Cranelift | — |

The atom↔string round trip is a single-digit lever on most rows (~1–9%); the
compile is 25–68% on the opt-hurts rows; the regexp matcher is ~41% of its row.
This is why the plan's execution order was revised in
`programs/core-structural.md` §3a: P1 and the compile model first, P2 for the
fallback, P3 as a parallel one-row lever.

## 2026-12-13 — P1 constant-pool slice (VM)

Landed `perf(runtime): pool template literals per body` (`acf81ebb`): a traced
per-body `Vec<Value>` pool and `Step::PushConst(u32)`; `SLAG_CONST_POOL=0` keeps
the old `PushStr` emission.

- Literal probe (5M `var s = \`abcdefgh\`; total += s.length;` under `--jitless`,
same binary, interleaved, four pairs): pool 0.09/0.09/0.09/0.09 s vs PushStr
0.16/0.17/0.17/0.18 s — **~1.8–2.0x on the loop, ~14–18 ns per evaluated
literal**. (The local probe measured 27–34 ns; both charge the whole
allocation/sweep.)
- Corpus at the new default: 83 rows, `mismatches=0`; mean gaps reg 12.29 /
jit 7.76 / jitless 2.72 against the phase-0 12.34 / 7.76 / 2.76. Every family is
within noise; the pool only touches no-substitution template literals, so a
neutral corpus is expected.
- The remaining P1 slices (index the rare payloads; shrink `Step` to ≤32 B) are
open.

## 2026-12-13 — P3 regexp VM scoping result

Landed `feat(regexp): add an opt-in Pike VM` (`7e92c82c`), default off
(`SLAG_REGEXP_VM=1` opts in). The crate harness (`tests/perf.rs`) shows the VM
wins 1.3–2.4x on backtracking/literal-search shapes and ~71x on `(a+){3,}b`, but
loses 1.8–2.8x on simple long loops and 10–14x on capture repeats (per-thread
capture cloning). The differential tests (hand corpus + 1,200 random patterns)
and the `built-ins/RegExp` sweep (1,899 pass / 0 fail, both seams) agree. P3 is
therefore a backtracking-shape lever, not a blanket regexp win; the next step is
the capture-slot and simple-repeat paths, then a dispatch heuristic.

## 2026-12-13 — P1 Step compaction (attempted, rolled back)

Implemented the full T1 to T6 stack from `.agents/notes/step-compaction.md`
(13 files, +2776/−1601): `Step` 184 to 24 bytes, every moved payload in a
per-body side table, `PushStr(u32)` into `consts`.

- **Size.** `size_of::<Step>() == 24` (guard test). Step storage over gbemu,
  mandreel, typescript, zlib, box2d and pdfjs fell from 40.46 MiB to 5.28 MiB
  (7.66x). The step count compiled was identical on both sides (230,585 vs
  230,660).
- **Correctness.** `cargo test --workspace`, clippy `-D warnings`, fmt, corpus
  83 rows `mismatches=0`, test262 language 23,726 / built-ins 23,821 / annexB
  1,086 / intl402 3,365 at 0 fail, GC stress clean, 16/16 jit-bench.
- **Kill criterion (codegen ms/body −20% on the compile-heavy rows): failed.**
  Min of three interleaved rounds on the VM, old binary versus new: gbemu
  1938→1908 (−1.6%), mandreel 4148→4283 (+3.3%), typescript 13377→13271
  (−0.8%), zlib 1899→1848 (−2.7%), box2d 3023→2964 (−2.0%), pdfjs 969→950
  (−2.0%). Four of the six rows carry 4 to 17% round-to-round noise, so the
  effect is flat rather than a measured regression, but it is nowhere near 20%.
- **Wall time** was flat within 3% except pdfjs, 5.65 to 4.54 s (about −19.6%),
  which is parse and run, not codegen.
- **Why.** Cranelift's cost is per step and per CFG edge, not per input byte. A
  smaller step array saves memory; it does not reduce lift, SSA or regalloc
  work.

## 2026-12-17 — phase 4 slice: lifetime-aware size-scaled work gate

The tier-up gate priced every compile alike and counted one per interpreted loop
back edge regardless of body size. Release compiles measured ~0.1-0.16 ms per
`Step` on the Octane storm rows (a 1 000-step body costs 100-200 ms; a 10-step
body ~1 ms), while interpreted steps cost ~10-40 ns, so the flat
`JIT_WORK_THRESHOLD` and the 256-consult trigger admitted bodies that could not
repay a compile. `note_loop_work` now adds the body's step count per back edge
(work counts executed steps consistently) and `work_threshold_for(steps)` is
`max(16 384, steps * 8 192)`; the consult trigger is removed entirely (the
`SLAG_JIT_THRESHOLD` seam is gone). `SLAG_JIT_WORK_PER_STEP` stays as the
same-binary seam.

VM measurements, `/root/slag-main` baseline vs the slice binary with the
default 8 192 (the `compile-ms` diagnostic sum over one run; Octane score):

| row | compile ms | compiled bodies | score |
|---|---:|---:|---:|
| box2d | 2986 → 2007 | 214 → 107 | 828 → 1204 |
| gbemu | 2028 → 1336 | 212 → 115 | 1955 → 2218 |
| pdfjs | 950 → 667 | 107 → 66 | 1042 → 1099 |
| typescript | 13218 → 9107 | 719 → 460 | 2642 → 2687 |
| mandreel | 4203 → 1686 | 115 → 58 | 2340 → 3474 |
| regexp | 2349 → 405 | 28 → 13 | 43.6 → 45.2 |

richards, splay, navier-stokes and deltablue scores stayed within the interleaved
repeat noise; `SLAG_JIT_WORK_PER_STEP` sweep values 2048-65536 showed the same
direction, with 65536 costing deltablue ~30% (small hot bodies delayed) and 8192
holding it within noise. Corpus differential `node tools/corpus/bench.js`:
83 rows, `mismatches=0`; runtime lib 1231 passed, jit crate 435 passed, clippy
and fmt clean.

The eager first-consult budget (100 ms / 512 steps) is retained for one-shot
loop bodies. Remaining phase-4 work: the deopt/re-specialization rebuild storm
(typescript still recompiles 43 bodies, box2d 9) and the residual compile share
above the 10% kill criterion.

## 2026-12-17 — phase 4 slice: deopt rebuilds re-earn the work threshold

A deoptimized compiled entry cleared `jit_info` but left `jit_work` above the
threshold, so the next consult rebuilt the body immediately — another whole
compile for a body that might have just stopped being hot. The deopt branch in
`run_jit_body` now resets `jit_work` and `jit_calls` as well, so the body runs
interpreted until it re-earns `work_threshold_for(steps)` before rebuilding.

The same reset on the re-specialization offer path was implemented and then
removed: resetting work from inside a running compiled body before a respec
rebuild made `splay` abort in `runtime::jit::object_fast` ("object_fast on a
non-ObjectFast step"); `SLAG_INLINE=0` suppressed the crash, `SLAG_OPT=0` too,
and removing the respec reset restored splay. That path stays as it was.

VM same-binary A/B against the previous slice (`/root/slag-p4-prev` vs the
rebuilt binary, `SLAG_JIT_WORK_PER_STEP=8192`, compile-ms diagnostic sums):
typescript 9141→8365 ms, evicted 43→37, score 2774→2840; box2d 2162→1990 ms,
evicted 8→7, score 933→1069; gbemu 1334→1237 ms, score 2258→2365; pdfjs
705→645 ms, evicted 3→2, score 1014→1090; deltablue 375→339 ms, score
617→639. splay runs clean (2864). Runtime lib 1231 and jit 435 passed.
- **Disposition.** Reverted on the local tree and on the VM. The patch is kept
  at `scratch/t1t6.patch` (sha256 `c7681c83…`), the raw runs at
  `scratch/vm-step-compaction-{old,new}.txt`. A retry needs a lever that cuts
  per-step work (fewer executed steps through superinstructions or fused ops,
  or a cheaper lift), not a smaller step.

## 2026-12-17 — phase 4 slice: three-rep VM confirmation of the work gate

Interleaved sweep on the VM: baseline `/root/slag-main` (5213fb40) versus
`/root/slag-p4-deopt` (`bcea3a5f`, default `SLAG_JIT_WORK_PER_STEP=8192`) and the
same binary with `SLAG_JIT_WORK_PER_STEP=4096`, 15 Octane rows, three rotated
reps per arm (135 runs), medians reported. (One `crypto` k4096 rep died rc=-9
with a 32.8 s wall outlier; the median uses the other two.)

Score geomean: base 1 165.0, k8192 1 245.0 (+6.9% vs base), k4096 1 250.1
(+7.3% vs base, +0.4% vs k8192 — within noise). The per-row medians:

| row | base | k8192 | k4096 | k8192 cms | k4096 cms | k8192 compiled | k4096 compiled |
|---|---:|---:|---:|---:|---:|---:|---:|
| richards | 676 | 699 | 747 | 169 | 156 | 24 | 25 |
| deltablue | 668 | 633 | 672 | 358 | 339 | 68 | 67 |
| crypto | 2188 | 2188 | 2273 | 503 | 529 | 41 | 46 |
| raytrace | 452 | 464 | 477 | 284 | 293 | 32 | 32 |
| earley-boyer | 553 | 552 | 555 | 265 | 260 | 53 | 54 |
| regexp | 43.3 | 45.1 | 45.5 | 415 | 480 | 9 | 10 |
| splay | 2844 | 2838 | 2902 | 131 | 130 | 23 | 23 |
| navier-stokes | 6671 | 6579 | 6504 | 112 | 110 | 11 | 13 |
| pdfjs | 1033 | 1117 | 1043 | 645 | 760 | 55 | 70 |
| mandreel | 2318 | 3561 | 3412 | 1650 | 2228 | 47 | 56 |
| gbemu | 2037 | 2328 | 2252 | 1246 | 1453 | 114 | 144 |
| code-load | 2052 | 2038 | 2024 | 102 | 104 | 16 | 17 |
| box2d | 801 | 1059 | 1049 | 2012 | 2080 | 102 | 111 |
| zlib | 2333 | 2279 | 2319 | 1864 | 1651 | 21 | 21 |
| typescript | 2605 | 2814 | 2779 | 8501 | 9533 | 365 | 416 |

**Decision: keep the 8192 default.** The 4096 variant buys +2–7% on the small
rows (richards, deltablue, crypto, raytrace, splay, zlib) but loses 1–7% on the
storm rows (pdfjs, mandreel, gbemu, box2d, typescript) while compiling more
bodies and spending 1 s more compile on typescript; its geomean edge is +0.4%.

Caveat: `mandreel` wall time is 14.9 s at k8192 versus 13.8 s at base (+8%)
despite the score gain 2318→3561; k4096 is 14.4 s. The other storm rows' wall
time improved (gbemu 5.4→4.8 s, box2d 5.6→4.8 s, pdfjs 5.7→5.3 s, typescript
49.7→46.1 s, regexp 38.2→37.4 s). Compile share is still above the phase-4 kill
criterion: gbemu 1246/4815 ms (~26%), mandreel 1650/14902 ms (~11%), box2d
2012/4863 ms (~41%), typescript 8501/46061 ms (~18%). Phase 4 remains open.

## 2026-12-17 — phase 1 (P2a): atom-keyed identifier/member fallbacks

`PropertyKey::String(AtomId)` was already atom-keyed, and `member_reference`
already skipped re-interning, but the cold fallback paths still round-tripped:
`get_member_name` did `crux::lookup(name)` → `get_property(&JsString)` →
`PropertyKey::from_js_string` → `intern` (global lock), and identifier
resolution did `crux::lookup(name)` → `resolve_binding` → `from_js_string`.
The fallbacks now keep the atom: `get_member_name` uses `get_property_key` with
`PropertyKey::String(name)`; `context` gained `resolve_binding_atom` /
`resolve_binding_from_atom` sharing `identifier_reference` with an optional
atom; the VM, cold, and JIT identifier/super/global paths pass atoms directly
(`pattern_of_target` no longer looks up and re-interns). Host-facing `&JsString`
APIs and env binding tables remain string-keyed.

VM same-commit A/B (`bcea3a5f` vs the P2a binary, 3 rotated reps, 6 affected
rows; score medians): richards 680→703 (+3.4%), earley-boyer 554→575 (+3.8%),
regexp 44.8→45.6 (+1.8%), raytrace 471→484 (+2.8%), gbemu 2346→2281 (−2.8%),
deltablue 684→667 (−2.5%). Compile counts and compile-ms were unchanged; the
deltas are within repeat noise. Gates on `main`: `cargo test -p runtime --lib`
1232 passed, `cargo test -p jit --lib` 434 passed (one pre-existing failure
`installed_jit_certified_callee_inside_caller_control_state_matches_the_interpreter`
confirmed on the clean tree), corpus 83 rows `mismatches=0`, clippy and fmt
clean.

## 2026-12-17 — phase 2 (P2b) slice: lazy per-map descriptor index

`Map::find` and `Map::field_offset` were linear scans over the descriptor
vector, so a cold own-property lookup on an n-property shape was O(n). `Map`
now holds a lazy `OnceCell<HashMap<AtomId, usize, FxHasher>>` built on the first
string-key lookup (first ordinal per atom, preserving duplicate-key order),
cleared whenever a descriptor is added; symbol keys keep the linear fallback.
Forks do not clone the index; each child builds it lazily on its first lookup.
The first eager version cloned the index on every fork and the VM corpus caught
it: `objects/spread_assign.js` 48.9→55.1 ms (+12.6%). The lazy version restores
it (49.2→49.6, +0.7%). The descriptor-vector clone on fork is unchanged, so
shape *build* is still O(n²) copies (audit #3); this slice is the lookup half.

VM 3-rep interleaved A/B against P2a (score medians): gbemu 2373→2448 (+3.2%),
deltablue 668→660 (−1.2%), box2d 1040→1037 (−0.3%), earley-boyer 544→542
(−0.4%). Corpus subset on the VM (16 env/object rows, 5 interleaved reps × 3
runs): construct_churn −2.1 to −2.7%, many_objects_read −5.3/+1.0/−2.3%
(noisy), spread_assign +0.7/+0.7/−1.7%, other rows within ~±3% noise. Gates:
crux 313 passed, runtime 1232 passed, jit 434 passed, corpus 83 rows
`mismatches=0`, clippy and fmt clean.

## 2026-12-17 — phase 2 (P2b) slice: lazy per-environment name index

`DeclarativeEnv` resolved binding names by linear content-equality scans over
`bindings` or the shared `EnvNames` slot table (up to d·N comparisons at depth
d). Both now carry a lazy `FxHasher` name→slot index keyed by `JsString` content,
built only past `NAME_INDEX_THRESHOLD` (8) entries so the small scopes that
dominate calls stay on the original linear scan. The dynamic index lives in the
already lazily boxed `EnvExtras`; the shared table's index is a
`OnceCell<Box<NameIndex>>` shared by every per-iteration copy. Structural
mutations (`materialize_shared`, create/push, delete, and the snapshot
rebuilder) invalidate or maintain the index; TDZ, const/strict errors, and
deletable-binding behavior are unchanged. Small-table lookup helpers are inlined
and the indexed branch is split out (`#[inline(never)]`) so the <8 path matches
the old scan cost.

VM single-row check caught a real regression twice. First, putting the index
inline in `DeclarativeEnv`/`EnvNames` grew them (120/80 → 80/32 bytes restored)
and `objects/spread_assign.js` ran +9.2/+5.7/+8.4%; after boxing it in
`EnvExtras` and `OnceCell<Box<_>>` the row was still +2.3–4.6% in jit/register
(jitless neutral) from helper overhead; inlining the small-table path brought a
12-rep single-row check to neutral (old 53.55 ms vs env 52.28 ms median). Corpus
subset on the VM (16 env/object rows, 5 interleaved reps × 2 runs): all rows
within noise, `spread_assign` −2.1/+2.7%. No Octane sweep was run for this
slice; the Octane env tables are mostly below the index threshold. Gates:
runtime 1238 passed, jit 435 passed, corpus 83 rows `mismatches=0`, clippy and
fmt clean.

## 2026-12-17 — phase 2 (P2b) attempt: static env-slot steps (reverted)

Implemented the remaining P2b compiler slice as a post-emission rewrite of
uncertified bodies: build the initial strict/sloppy function env frame layout
from `function_declaration_instantiation`, track `EnterBlock`/`LeaveBlock`
frames, and rewrite `LoadIdent`/`StoreIdent`/`AssignIdent`/`UpdateIdent`/
`ResolveVarIdent` to `LoadEnvSlot`/`StoreEnvSlot`/`ResolveEnvSlot`/
`UpdateEnvSlot` with `(depth, slot, name)` and name-keyed fallback for shape
mismatch; bodies with `with`, loop/per-iteration environments, catch handlers,
async/generator, or non-simple params kept the name path. Gates were green
(runtime 1247, jit 435, corpus 83 rows `mismatches=0`, clippy/fmt), but the
VM A/B against `734d90c3` on 4 Octane rows was neutral-to-negative: deltablue
672→667 (−0.7%), gbemu 2361→2344 (−0.7%), box2d 1045→1024 (−2.0%),
earley-boyer 583→577 (−1.0%); compiled-body counts unchanged. Corpus subset
16 rows was neutral (`construct_churn` −6.9/+2.5/−0.3%, other rows within
noise). Reverted and not carried; patch kept at `scratch/envslot.patch`.

## 2026-12-17 — phase 5 slice: lazy ObjectExt for cold object state

Moved three cold `JsObject` fields into a lazily allocated GC box `ObjectExt`
(`private_elements` 32 B, `boxed` 16 B, `internal_fields` 8 B; 56 B payload):
`JsObject` payload 416→**368 B** (arena class 432→**384**, −11.1%) and the
embedded object takes `Function` 584→**536 B** (class 608→**560**, −7.9%).
Fresh objects keep `ext == None`, so ordinary allocation never pays the extension
box; reads of cold fields do not allocate, writes/installations use `ext_or_init`
with `RootScope` + write barrier, `ObjectExt` is traced, and `drop_releases_heap`
returns true when an extension exists.

The first version also moved `property_index` (40 B) into the extension. That
regressed `objects/many_objects_read` +4.2% and `opcost/object_alloc` +5.5% in
the JIT (register tier neutral) because every object that builds a property index
now allocated an extra 112 B GC box. Keeping `property_index` inline and moving
only the three cold fields removed both regressions (`many_objects_read` −4.5% in
a 12-rep single-row check, `object_alloc` −0.3%) and gave `construct_churn`
−2.2% in 12 interleaved reps (corpus subset otherwise neutral). Gates: crux 319,
runtime 1238, jit 435, corpus 83 rows `mismatches=0`, clippy/fmt clean.

## 2026-12-17 — phase 5 attempt: FunctionExt (reverted)

Moving `Function`'s `home_object` (16 B) and `resolver` (24 B) into a lazy
`FunctionExt` box lowered `Function` 536→504 B payload (class 560→528), but
every promise-resolving function uses `resolver`, so it paid an extra 64-byte
`FunctionExt` box and allocation: total 592 B vs 560, not smaller. VM corpus
`builtins/promise_churn.js` regressed +43.9% in the 8-rep subset run and
3.51→4.50 ms (+28%) in a 12-rep single-row check; `closure_capture` +4.9% and
`direct_leaf` +3.2% were also not wins. Gates were green (crux 323, runtime
1238, jit 435, corpus 83 `mismatches=0`), but the slice is reverted and not
carried; patch kept at `scratch/funcext.patch`. The object/closure split needs
a different lever than boxing these two fields.

## 2026-12-17 — phase 5 attempt: compact PropertyKind (reverted)

Canonicalized absent accessor halves to `Value::Undefined` instead of
`Option<Value>`: `PropertyKind` 32→24 B, `Property` 40→32 B, entry 56→48 B,
`Props` 160→144 B, `JsObject` 368→352 B payload (class 384→368) and `Function`
536→520 B (class 560→544). Only `object.rs` plus snapshot/accessor consumers
changed; no `Map`/JIT source/format changes. Gates were green (crux 320,
runtime 1238, jit 435, corpus 83 rows `mismatches=0`, clippy/fmt), but the VM
A/B against `7825343a` regressed `objects/many_objects_read` in the JIT:
8.43→8.96 ms median over 20 interleaved single-row reps (+6.3%; the 12-rep
row-set run was +10.1% JIT, register tier +0.4%). Other targets were neutral
(`construct_churn` −0.8%, `own_read` −0.9%, `warm_store` −0.5%, `obj_prop`
+0.6%). Reverted per the kill criterion; patch kept at
`scratch/propcompact.patch`. Phase 5's boxing/shrinking levers have not paid;
see the object-layout skill for the read-density trap.

## 2026-12-17 — phase 5 slice: 64-byte-aligned class-320 object (landed)

Diagnosed the compact-`Property` regression: it was the box class, not the
`Property` representation. The compact build put `JsObject` at 352 B payload /
368 B class (not a multiple of 64) and VM `objects/many_objects_read` (20
interleaved reps, JIT) went 8.34→9.09 ms; padding `Props` or `JsObject` back to
class 384 restored 8.44/8.36 ms. CLIF dumps had identical size/structure and
only offset immediates changed (all >127, same encoding).

Landed the next 64-aligned class 320 B (payload 304 B) by combining three
changes: compact `Property` (40→32 B, `Props` 144 B), `property_index` moved
into the lazy `ObjectExt` (56→96 B payload, class 112), and `INLINE_FIELDS`
8→7 (saves 8 B). Final guards: `JsObject` 304 B (class 320), `Function` 472 B,
`ObjectExt` 96 B, `Props` 144 B, `Property` 32 B, entry 48 B.

VM results vs `7825343a`: `many_objects_read` neutral (20-rep 8.28→8.30 ms),
`spread_assign` −7.5 to −7.9%, `construct_churn` −1.1%, `object_alloc` +0.5%,
`own_read`/`warm_store`/`obj_prop` within noise. Octane 3-rep scores:
deltablue 647→690 (+6.6%), box2d 1008→1078 (+6.9%), gbemu 2298→2359 (+2.7%),
richards 700→714 (+2.0%). `builtins/promise_churn` is noisy across process
contexts (24-rep single-row +10%, 6-rep batch −9%); padding `Function` back to
its old 560 B class restored the single-row number, so watch Function class
496 as a follow-up. Gates: crux 320, runtime 1238, jit 435, corpus 83 rows
`mismatches=0`, clippy/fmt clean.

## 2026-12-17 — phase 5 follow-up: align the Function box to class 512

After the class-320 object slice, `Function` was 472 B payload → class 496
(7.75 × 64, not 64-byte aligned). A 16-byte pad puts it at 488 B payload →
504 B with header → **512 B class (8 × 64)** and still 48 B below the old 560 B
class. VM: `builtins/promise_churn` 24-rep 3.982→3.576 ms (−10%) and subset
−6.0%; `apply_call` −5.8%, `construct_churn` −1.5 to −2.3%, `many_objects_read`
−3.5%, `spread_assign` −0.8 to −3.3%, `warm_store` −1.9%, `own_read` −0.6%,
`method_call` +0.4%. Octane is neutral within the noisy band: 5-rep vs
`7825343a` deltablue −4.2%, gbemu −0.4%, box2d +2.5%, richards +0.6% (8-rep
vs the class-320 base: deltablue −3.1%, gbemu −2.1%, box2d +0.7%, richards
−2.3%). Landed for the corpus wins and the aligned Function class; guard pins
`Function == 488`, `JsObject == 304`.

## 2026-12-17 — phase 6 prerequisites: call census and VmCold

Added `SLAG_CALL_CENSUS` (once-read env seam; relaxed counters for step/reg/JIT
leaf, same-stack push, certified nested, pooled take/return; dumps one
`call-census` line at exit). Census on the calls corpus: `jit_leaf=991814`,
`cert_nested_ok=13372`, `cert_nested_fail=14161`, `pool_take=48171` — the pooled
ladder is a small fraction there. Raytrace: `pool_take=2960692`, `pool_return`
matching, `inline_push_fail=621898`, `cert_nested_fail=758702` — the pooled
ladder is the dominant call path on that row.

Split 13 cold fields out of `Vm` into `Option<Box<VmCold>>` (`pending_saves`,
destructure state, `yield_star_stack`, `class_stack`, `saved_builders`,
`saved_control`, disposal/pause/throw state). `Vm` 1440→**1056 B**; `Vm::reset`
drops the cold box instead of clearing those headers when absent; no JIT offset
field moved. No semantic change; gates runtime 1241, jit 435, crux 320, corpus
83 rows `mismatches=0`, clippy/fmt clean. VM performance was neutral within
noise: raytrace 480→484 (6-rep); deltablue +0.9%, gbemu −1.8% (3-rep); closure
subset mixed (−3.9% promise, +4.6% frame_render, others ±2%).

## 2026-12-17 — phase 6 activation slice: nested calls and constructs on the caller Vm

Ordinary non-leaf calls and certified base-constructor constructs now run as
nested activations on the caller's `Vm` instead of taking/resetting a pooled
`Box<Vm>` (VM: 6 vCPU EPYC, node v24.24.0; baseline `/root/slag-vmcold` = `463d10a4`):

- `VmScratch` carries `args_len`/`args_base_len` watermarks and `restore_scratch`
truncates `Vm::args`/`args_base_stack`; the manual JIT-lane watermark goes away.
`CompiledBody::nested_call_eligible` now admits `Call`, `Construct`,
`TaggedTemplate`, `ArgsBase`, `ArgsPush`, `ArgsSpread` (tail/super-call and
`Yield`/`Await` stay excluded), so the same-stack and interpreter nested lanes
match what the JIT certified lane already isolated.
- New general lane `Vm::run_nested_call` (certified callees reuse the carved-frame
shape with sloppy primitive `this` boxing; scope-less IR/AST bodies mirror
`ordinary_call`'s slow path: function env, `bind_this_value`,
`function_declaration_instantiation`, context push, then `run_compiled_body_on`
/ `evaluate_body`). Full control-state isolation via `save_scratch_full` when
the caller has state, env-field/`call_args`/frame-pointer save+restore, exact
`ordinary_call` error mapping. `complete_call` and `call_slow` route to it
before `call_inner`; `step_construct_from_args` routes to a new
`Vm::run_nested_construct` (certified base constructor mirror of
`ordinary_construct`) before `function::construct`.
- `TryFrame::saved_strict` is now written by the compiled `EnterTry` fast path
(`crates/jit/src/compiler.rs`, `VM_STRICT_OFFSET`): the nested lanes allocate
try-stack buffers more often and LLVM's bool-validity trap turned the unwritten
byte into a spurious `Vec<TryFrame>::remove` panic in gbemu. Regression test
`compiled_enter_try_initializes_saved_strict`.

Census (`SLAG_CALL_CENSUS=1`, confirmed on the final binary):

| Row | base `pool_take` | new `pool_take` | new lane counts |
|---|---:|---:|---|
| raytrace | 3,274,756 | **1** | `cert_nested_ok=668k`, `nested_ok=62k`, `nested_construct_ok=2.66M` |
| gbemu | 12,041 | **1** | `cert_nested_ok=2.30M`, `nested_ok=251k`, `nested_construct_ok=25` |
| raytrace `--jitless` | 5,471,863 | **1** | `inline_push_ok=3.08M`, `nested_construct_ok=2.86M` |

A/B (interleaved, medians): raytrace 5-rep 462→495 (**+7.1%**), extended 11-rep
459→482 (**+5.0%**); raytrace `--jitless` 5-rep 394→441 (**+11.9%**). Others within
the noisy band: gbemu −1.2%, box2d +0.5%, deltablue −1.8%, regexp +2.2%,
richards +2.6%, navier-stokes +1.2%. Corpus subset (16 workloads, 5 reps)
geomean **−1.0%** (no mismatches; `construct_churn` −4.4%, `spread_assign` −2.6%,
`warm_store` +2.2%); closures (8 rows) geomean −0.2% (`apply_call` −4.5%,
`promise_churn` +2.8%). Gates: crux 320, runtime 1247, jit 436, corpus 83 rows
`mismatches=0`, clippy/fmt clean. Shapes deliberately still on the pooled path:
top-level/eval, host/builtin-originated calls with no caller Vm, generators/async,
class constructors/derived/fields, cross-realm, debug-attached, terminating,
tail-call/`SuperCall`/`Yield`/`Await` bodies, non-certified constructors.

## 2026-12-17 — phase 6 slice 2: remaining pooled call/construct shapes

Attribution first (reason counters in `call_census`): box2d's 283k `pool_take`
was 100% host-originated (`pool_call_callback=198k` getters/array callbacks +
`pool_leaf=85k` callback leaves); typescript's 39.6k was all `pool_ctor_slow`
(scope-less env-path constructors); pdfjs's 149k was 143k `pool_call_vm_fallback`
from bodies containing `TailCall*` (plus 5.5k leaf callbacks, 290 host, 15 bound);
code-load 329 is mostly `pool_eval`; gbemu's 15,961 `nested_construct_fail` are
builtin constructors that never take a pooled Vm.

Landed:
- `Vm::run_nested_construct` now mirrors `ordinary_construct`'s slow branch for
  env-path constructors on the caller Vm (function env, `bind_this_value`,
  `function_declaration_instantiation`, context push, scope-less IR run or AST
  walk, disposal, base return rule). Derived/fields/private-methods/decorators
  still decline.
- `Vm::run_nested_call` unwraps nested `FunctionKind::Bound` chains (inner bound
  args prepended, innermost bound `this` wins, target/this/args rooted, combined
  args pushed on the Vm stack) and routes an eligible target through the lane.
- Host/builtin-originated calls: `ir::current_active_vm()` returns the innermost
  `ACTIVE_RUNS` Vm (raw-pointer discipline documented at the function, mirroring
  `JitCallContext::vm`); `call_inner` routes host-origin EcmaScript/bound callees
  through `Vm::try_host_nested_call`, and `try_leaf_call_cached` runs a certified
  leaf callback on the active Vm (`try_host_leaf_entry`) when `can_inline_leaf`
  and stack headroom hold instead of taking a pooled leaf Vm. Call-origin tags
  (`call_census::mark_call_origin`) keep VM-fallback and bound-forward origins off
  the host retry; declined shapes still take the pooled funnel.
- Bound/env-path/active-Vm tests: 4 in `ir/tests.rs`, 1 e2e in `crates/jit/src/lib.rs`.

Census (`SLAG_CALL_CENSUS=1`, final binary `/root/slag-nested2`): box2d
`pool_take` 283,474→**1** (`host_nested_ok=198k`, `host_leaf_active=85k`);
typescript 39,646→**1** (`ctor_env_ir=39,645`); pdfjs 148,871→**143,126**
(tail-call bodies still pooled); code-load 329→292; raytrace/gbemu 1.

A/B vs `/root/slag-nested1` (interleaved, 5-rep targets / 3-rep controls):
box2d −0.7%, pdfjs +0.1%, typescript +0.3%; raytrace −1.2%, gbemu −1.6%,
deltablue +3.2%, regexp −1.1%, richards −0.8%, navier-stokes −1.0% — all within
the noisy band; the eliminated pool traffic was too small a share of wall time
to move these rows. Corpus subset (16 rows, 5 reps) geomean +0.9% (closures
+3.7% at 5 reps, +1.1% at 15 reps); 15-rep rechecks of the flagged rows were
neutral except `spread_assign`, a reproducible +4–6% binary-layout swing with
zero lane activity (`nested_ok=host_nested_ok=0`, `pool_take=1`). Gates: crux 320,
runtime 1251, jit 437, corpus 83 rows `mismatches=0`, clippy/fmt clean.

Gaps: bodies with `TailCall*`/`TailTaggedTemplate` still take a pooled Vm
(pdfjs 143k) — `tail_prepare_ordinary`/`tail_call_self_rebind` call `Vm::reset`,
which clears the shared Vm's value stack and `Vm::cold` (`SavedControl`) and
needs a reset-isolation redesign before nesting. Also still pooled: derived
constructors, constructors with fields/private methods/decorators, class field
initializers, generators/async, cross-realm, debug-attached, terminating,
`SuperCall`/`Yield`/`Await` bodies.

## 2026-12-17 — phase 6 slice 3: tail-call frame replacement inside nested activations

Admitted `TailCall*`/`TailTaggedTemplate` bodies to the nested lanes by keeping
the caller's suspended state below a preserve-floor during an in-place tail
replacement (the last large pool family, pdfjs's 143k):

- `Vm::nested_floor: Option<NestedFloor>` (stack/array-index/var-ref/class/args/
args-base/inline-calls/reg-self-pc lengths, 32 B) is installed by the nested
lanes for bodies with a tail-call step and restored on exit. `reset_for_tail_call`
uses `Vm::reset_nested` when nested: truncates the shared stacks to the floor,
preserves outer `cold.saved_control`/`saved_builders`, and keeps the outer
`Vm::frame` untouched; certified tailed callees re-carve their frame on
`vm.stack` at the floor (`carve_nested_frame`), env-path callees clear the frame
pointers. `Vm::reset` is unchanged outside nested activations.
- `CompiledBody::nested_call_eligible` admits tail steps (keeping `SuperCall`/
`Yield`/`Await` out); `same_stack_eligible` still excludes tail bodies because
its parked frames live on the stacks a replacement resets.
- JIT: `run_jit_body` skips truncating to the old frame top when
`leaf_frame_base` is set after a nested tail replacement, and
`tail_call_self_vector` rebinds against `leaf_frame_base` when active.
- `Vm` grew 1056→1088 B (the size guard was raised); tests cover 100K-deep
nested self/vector/closure tail chains (interpreter and JIT), caller frame/
control/array-literal state preservation, host callbacks, tail tagged templates,
throw/disposal, and wide/narrow frame alternation.

Census (`SLAG_CALL_CENSUS=1`): pdfjs `pool_take` 143,126→**1** (`pool_call_vm_fallback`
143,050→0, `nested_tail` 255,584→0); box2d/typescript/raytrace/gbemu stay at 1.

A/B vs `/root/slag-nested2` (interleaved): pdfjs 5-rep 1279→1230 (−3.8%), 15-rep
median 1256→1243 (−1.0%); box2d 3-rep −3.3%, 15-rep 1059→1038 (−2.0%);
typescript +0.9%, gbemu +1.6%, deltablue −1.6%, raytrace −1.0%, regexp +4.5%.
Corpus subset (5 reps): workloads geomean **−1.21%**, closures −0.73%, props
−0.43%, three −0.34%; `closure_capture` +2.27% at 5 reps and +2.03% at 15 reps
with identical lane counters (zero activity) — layout noise from the 32 B `Vm`
growth. Gates: crux 320, runtime 1257, jit 440 (twice), corpus 83 rows
`mismatches=0`, clippy/fmt clean.

Remaining pooled shapes are now the eval/script/module entries and the declined
families only: derived constructors, constructors with instance fields/private
methods/decorators, class field initializers, generators/async, cross-realm,
debug-attached, terminating, `SuperCall`/`Yield`/`Await` bodies.

## 2026-12-18 — regression audit: month baseline, pre-program baseline, layout sensitivity

Question: did the last 4–6 weeks stack small regressions into a net slowdown?
Bases on the VM: month = `14995ec9` (2026-11-15, `/root/slag-month`), pre-program =
`5213fb40` (2026-12-13, `/root/slag-main`), head = `6d7ff515` (`/root/slag-nested3`).
Interleaved A/B, same machine.

- **Corpus subset (16 rows, jit, 5 reps)**: head vs month geomean `0.685`
  (**−31.5%**); head vs pre-program `1.004` (+0.4%). Jitless vs month geomean
  `0.949` (−5.1%), but with real small regressions: `own_read` **+21.7%**,
  `spread_assign` **+10.3%**, `warm_store` **+6.3%**, `proto_read` +3.6%,
  `globals/*_read` +4.5–5.5% (jit mode shows +2.6–4.4% on those global rows).
- **Octane vs month** (3 reps, ms, lower better): richards −33.9%, deltablue
  −3.4%, regexp −3.7%, splay −37.4%, navier-stokes −91.5%, mandreel −1.0%,
  gbemu −38.7%, code-load −24.9%. The other 7 rows crash on the old binary (bugs
  fixed since). Head vs pre-program: box2d +25.8%, pdfjs +22.6%, raytrace +2.8%,
  deltablue +1.3% (score; ms +0.1%).
- **`opcost.js --jitless`** (10M int add loop): month ~78 ms, pre-program ~93,
  head ~90 (**+15%** vs month). Not one of the design's intended costs.

Bisect (`git bisect` with a 3-run median `own_read` jitless probe, 14995ec9..5213fb40):

- First bad: `10d435c0` "reuse one await-resume handler pair per async generator"
  (touches only `async_generator.rs`). Verified vs parent `847b8959`, 8-rep
  interleaved: `own_read` 26.4→29.4 ms (+11%), `opcost --jitless` 76.6→83.5 ms
  (+9%). Pure binary layout.
- Second segment (10d435c0..5213fb40) first bad: `0c67d209` "use the builder for
  append loops that read .length" (`ir.rs`, adds `LeafOp::BuilderLength` + the
  `run_leaf_ops` error wrapper). Verified vs parent `6c68ac9f`: `own_read`
  26.8→31.5 ms (+18%), `opcost --jitless` 76.2→92.2 ms (+21%). The new op is
  never executed by these workloads; codegen/layout of the giant register-loop
  dispatch, not an algorithmic cost.
- Alignment diagnostic on head: `-C llvm-args=-align-all-functions=5` → `own_read`
  33.3 / `opcost` 96.5 (no fix); `-C llvm-args=-align-all-blocks=5` → 34.2 /
  97.3 (worse). No flag fix; the interpreter/register-loop path is sensitive to
  edits anywhere in the `runtime` crate.

Conclusion: the engine is substantially faster than 4.5 weeks ago and the
pre-program baseline is neutral-to-better on real rows; but the interpreter /
register-loop path carries ±10–20% layout sensitivity and several small
jitless object-path regressions, and recent slices' "within noise" acceptances
added to that. Gate future slices against a pinned baseline binary (not only
the previous commit), and do not accept an unexplained regression without a
mechanism.

### Follow-up experiment: outline the register-loop bits (negative)

Tried three same-session variants on head and measured 8-rep interleaved
`own_read` (jitless), `spread_assign`, `warm_store`, `proto_read`,
`globals/declarative_read`, `strings/concat_loop` (jitless + jit), and
`opcost --jitless` against month/head:

| variant | own_read | spread | warm | proto | decl | concat jl/jit | opcost jl |
|---|---:|---:|---:|---:|---:|---:|---:|
| month | 27.0 | 59.6 | 63.8 | 65.9 | 13.1 | 7.1 / 5.1 | 81 |
| head | 32.9 | 67.0 | 68.2 | 69.7 | 13.7 | 2.7 / 1.1 | 90 |
| A: `builder_unwind` cold + `#[inline(never)]` | 32.0 | 62.7 | 65.7 | 68.4 | 12.5 | 2.6 / 1.1 | 94 |
| B: A + out-of-line `builder_length_slow` | 32.0 | 64.2 | 66.8 | 68.6 | 13.9 | 2.6 / 1.0 | 92 |
| C: dispatcher `run_leaf_ops_inner` `#[inline(never)]` | 34.5 | 62.7 | 75.4 | 70.0 | 13.5 | 2.8 / 1.1 | 98 |

None recovers the interpreter cost; the layout/codegen sensitivity lives in
the ~21 KB register-loop dispatch itself (C shrinks `run_leaf_body` 23.8→3.3 KB
but is slower), not in the two small new helpers. A/B/C reverted; `vm.rs`
unchanged. Continuing to chase this by moving helper boundaries is not paying
— the lever is a structural reduction of the register-dispatch hot path.

### Root cause found: the leaf-run wrapper's `Result` copy (fixed)

`perf stat` on `opcost.js --jitless` showed the bad commit executing +6.1M
instructions at IPC 5.35→4.78 with unchanged branch-miss rate; `perf annotate`
put 59–64% of cycles on the `movupd` copies of the 48-byte
`Result<Completion, JsError>` at the `run_leaf_ops` wrapper. The 0c67d209 shape

```rust
let result = self.run_leaf_ops_inner(…);
if result.is_err() && … { self.builder_store(owner); }
result
```

materializes and re-copies the whole `Result` on every `RunRegBody` visit. The
fix matches on the call directly:

```rust
match self.run_leaf_ops_inner(…) {
    Ok(completion) => Ok(completion),
    Err(error) => { self.builder_unwind(); Err(error) }
}
```

(semantics unchanged: `builder_unwind` is the same owner check + `builder_store`
as the error path, only on `Err`).

Measured on the VM, 8 interleaved reps, medians (ms):

| row | mode | month | head | fixed |
|---|---|---:|---:|---:|
| `objects/own_read` | jitless | 26.63 | 33.17 | **27.01** (−18.5% vs head) |
| `objects/spread_assign` | jitless | 58.37 | 64.19 | **61.26** (−4.6%) |
| `objects/warm_store` | jitless | 63.15 | 67.05 | **64.56** (−3.7%) |
| `objects/proto_read` | jitless | 65.54 | 67.65 | **66.08** (−2.3%) |
| `globals/declarative_read` | jitless | 13.08 | 13.63 | **12.50** (−8.3%) |
| `strings/concat_loop` | jitless | 7.24 | 2.75 | **2.66** |
| `strings/concat_loop` | jit | 5.48 | 1.06 | **1.04** |
| `opcost.js` | jitless | 77.15 | 91.06 | **77.79** (−14.6%) |

Independent 6-rep recheck: `own_read` 32.63→27.24, `opcost --jitless`
94.5→74.6 (month 26.58 / 78.6). Corpus subset jit+jitless and Octane controls
(5-rep / 3-rep interleaved) were flat-to-better vs head; flagged tiny rows were
rechecked at 15 reps and were layout noise. A parallel structural split
(`run_leaf_ops_inner` cold arms out-of-line, `run_leaf_body` 23.8→14.3 KB) did
not recover the targets on its own and was slower on the object rows, so it was
reverted; the `Result`-match fix is the whole change (`crates/runtime/src/ir/vm.rs`).
Gates: crux 320, runtime 1257 (one pre-existing parallel static flake passed on
rerun), jit 440, corpus 83 rows `mismatches=0`, clippy/fmt clean.

## 2026-12-18 — phase 6 slice 4: class-field base constructors nested

Census before: scored rows (box2d/typescript/pdfjs/gbemu) already had
`ctor_fields`/`ctor_private_methods`/`ctor_decorators`/`ctor_derived` at 0 (their
remaining construct declines are builtin `ctor_non_ecma`), but a field-constructor
probe had `pool_take=400,000` (`ctor_fields=400,000`, `pool_ctor_slow=400,000`).

Landed (`crates/runtime/src/ir/vm.rs`, `Vm::run_nested_construct_impl`): base
class constructors with instance fields / private methods / decorator
initializers mirror `ordinary_construct`'s slow branch on the caller's Vm —
`construct_this_object`, `FunctionEnv(new_target = callee)`, context push,
`bind_this_value`, `initialize_instance_elements` before declaration
instantiation and before touching the caller Vm, `function_declaration_instantiation`,
then the body: certified-scope IR with empty `context_names` sets
`body_context`/`lexical_env = environment` and carves the frame on `vm.stack`
(`leaf_frame_base = Some(base)`), scope-less IR/AST keeps the env path; full
scratch/floor/control-state isolation and exact disposal/error/return mapping.
Derived (`SuperCall`) and builtin constructors stay declined. Retired the
now-unused `CTOR_FIELDS`/`CTOR_PRIVATE_METHODS`/`CTOR_DECORATORS` constants
(slots stay in `NAMES`). Four new IR tests: public/private fields + initializer
user-JS call + anonymous field name + return rules + caller try/for-of; throwing
initializer cleanup; tail-call body with fields; GC stress.

Measured on the VM (head `/root/slag-regsplit` = `bd665a6e`; month `14995ec9`):
field-ctor probe 8-rep jit 791.8→740.6 ms (−6.5%), jitless 852.3→777.7 ms (−8.8%);
`pool_take` 400k→1 (`nested_construct_ok=400,000`). Controls: own_read jitless
27.3→26.9, opcost --jitless 78.4→75.4, strings/concat_loop 1.05 / 2.38 ms;
corpus subset 5-rep plus 15-rep rechecks within ±2% except `spread_assign` jit
+3.1% persistent layout-style swing (no lane activity); Octane controls within
±0.6%. `NestedFloor`-behind-`Vm::cold` shrink tested and reverted (own_read
jitless 27.0→29.1 ms at 8 reps); `Vm` stays 1088 B. Gates: crux 320, runtime
1261, jit 440, corpus 83 rows `mismatches=0`, clippy/fmt clean.

## 2026-12-18 — phase 7 (P3) follow-up: scan plan, inline captures, heuristic

The first P3 slice (opt-in, default off) lost 1.8–2.8x on simple long loops and
10–14x on capture repeats because every thread cloned a `Vec<Option<usize>>` and
capture slots allocated per call. Landed in `crates/regexp/src/lib.rs` and
`crates/regexp/src/vm.rs`:

- **Scan plan**: a whole-program `ScanPlan` (prefix epsilon ops, one unbounded
  linear repeat of up to 16 atoms, suffix epsilon ops, `Match`) compiles
  greedy/lazy repeats over char/any/class atoms into a tight per-atom loop with
  atom-boundary capture tracking (`[usize; MAX_SCAN_ATOMS + 1]` bounds), suffix
  backtracking without re-scanning the body, and exact capture save/clear
  semantics. Whole-program shapes only: alternation, nested/bounded repeats,
  lookarounds, a boundary inside the body, or non-owned captures decline to the
  general VM (which can still decline to the AST).
- **Inline captures**: `Caps` keeps up to four capture groups (8 `u32` slots)
  inline with a boxed fallback, `u32::MAX` as the non-participating sentinel,
  and a `MAX_INPUT` guard keeping inputs ≥ `u32::MAX` on the AST engine. Thread
  lists, the closure stack, and `visited` use `SmallStack`/inline arrays.
- **Heuristic**: `SLAG_REGEXP_VM=0` forces the AST engine, `=1` forces the VM,
  and unset uses `auto_prefers_vm`: scan-plan shapes and mandatory nested
  repeats (`min >= 2`) take the VM, other shapes stay on the AST engine.

Measured 2026-12-18 on the VM (`/root/slag-nested4` = `da26b1b5` vs
`/root/slag-regexp1`):

- `opcost/regexp_test` 15 interleaved reps: 26.73 → 14.63 ms jit (−45.3%),
  37.08 → 18.09 ms jitless (−51.2%).
- Octane `regexp` 8 interleaved reps: score median 45.8 → 45.65 (min 45.4
  both), wall 36.25 s → 36.27 s — parity (the sub-agent's forced-VM run scored
  41.0).
- Crate harness (`tests/perf.rs`): `/a+/` ~2.9x, `[a-z]+` ~4.7x (short row),
  `[a-zA-Z_0-9]+` ~1.6x, `/a*$/` ~1.8x, `/(a+)/` ~1.6x, `/(ab)+/` ~1.7x,
  `(a+){3,}b` ~52x; boolean lanes allocate 0, `exec` only the result vector.
- Corpus subset 16 rows 5-rep jit: within ±2.2% (`declarative_read` +2.2%,
  `construct_churn` +1.2%, `spread_assign` −3.9%, `warm_store` −3.2%);
  jitless `construct_churn` +10% in the sub-agent's run (layout swing, no
  regexp activity). Corpus 83 rows `mismatches=0`; regexp tests 52 pass in all
  three seam modes; gates: crux 320, runtime 1261, jit 440, clippy/fmt clean.

  ## 2026-12-18 — phase 6 slice 5: derived constructors (`SuperCall`) nested

  `Vm::run_nested_construct_impl` no longer declines derived constructors
  (`ConstructorKind::Derived`); the `ctor_derived` census slot (35) is retired and
  stays 0. Both branches now handle derived bodies: the certified branch
  (derived bodies without `super` syntax and default-derived constructors) and
  the env/AST branch (every body with `super()`, because `analyze_scope` sets
  `allow_super = false` for class constructors).

  - Derived activation creates no `this` up front, leaves the FunctionEnv's this
    uninitialized (frame `this_slot` = `Value::uninitialized()`, TDZ), builds the
    FunctionEnv with `new_target == callee`, and sets
    `current_new_target = Some(*callee)` on the env branch (`Step::NewTarget`
    reads `current_new_target` when `body_context` is set; previously it read
    None/undefined there).
  - `Step::SuperCall` binds `this` through `get_this_environment`, writes the
    frame this slot if present, and initializes instance elements on the super
    result.
  - Default-derived constructors take the spec 15.7.14 step 23 path in both
    branches (GetSuperConstructor, Construct with the original args and
    new_target, bind this, initialize instance elements).
  - Derived completion rules: object/function wins; undefined/normal/empty
    returns the bound this (ReferenceError when unbound, matching
    `FunctionEnv::get_this_binding`'s message); other primitives TypeError.
  - Gates: new `CompiledBody::nested_construct_eligible` admits `Step::SuperCall`
    (still excludes `Yield`/`Await`) and is cached in a new `construct_gate` cell;
    `nested_call_eligible`/`same_stack_eligible` keep excluding `SuperCall`. No
    JIT or compiled-call gate was loosened.

  Measured on the VM (`/root/slag-regexp1` = `98c77d5f` vs `/root/slag-derived1`):

  - derived probe 14 interleaved reps: jit min 522.05→508.29 ms (−2.6%), med
    572.83→540.33 ms (−5.7%); jitless min 522.04→500.66 ms (−4.1%), med
    549.68→539.48 ms (−1.9%).
  - default-derived probe: jit min 251.21→231.54 ms (−7.8%), med 264.51→242.71 ms
    (−8.2%); jitless min 255.38→240.96 ms (−5.7%), med 274.70→255.69 ms (−6.9%).
  - census (derived probe): `nested_construct_ok` 0→200000, `ctor_derived` and
    `pool_ctor_slow` 200000→0, `pool_take` 400001→200001 (the superclass construct
    still takes a pooled Vm through `pool_ctor_cert`).
  - controls: `opcost.js` jit/jitless within ±0.5% min; corpus16 jit min −1.9%;
    corpus16 jitless 6-rep +4.6% flagged, 15-rep recheck +2.0% min / +0.9% med
    (layout swing, no derived activity). Octane `box2d`/`typescript` census
    `ctor_derived=0` on both binaries, so scored rows are unaffected.
  - tests: 8 new IR tests in `crates/runtime/src/ir/tests.rs` (gate split,
    fields/private methods/initializers, default constructors, this-before-super
    TDZ recovery, return rules, super throw/try/catch, tail body, GC stress).
    Gates: crux 320, runtime 1269, jit 440, corpus 83 rows `mismatches=0`,
    clippy/fmt clean.

  ## 2026-12-18 — scoreboard after phase 6/7 and the lane frame-build share

  Octane single-rep sweep on the VM (`/root/slag-derived1` = `60c5a38d` versus
  `/root/slag-main/target/release/slag` = `5213fb40`; node not re-run this round,
  so the survey's node numbers are from node 22.23.1 while the VM has v24.24.0):

  | row | head | preprog | head/pre |
  |---|---:|---:|---:|
  | richards | 653 | 679 | 0.96 |
  | deltablue | 694 | 647 | 1.07 |
  | crypto | 2245 | 2281 | 0.98 |
  | raytrace | 515 | 480 | 1.07 |
  | earley-boyer | 599 | 544 | 1.10 |
  | regexp | 45.9 | 43.2 | 1.06 |
  | splay | (Splay line; sweep parsed SplayLatency) | | |
  | navier-stokes | 6779 | 6541 | 1.04 |
  | pdfjs | 1248 | 992 | 1.26 |
  | mandreel | 3398 | 2256 | 1.51 |
  | gbemu | 2447 | 1944 | 1.26 |
  | code-load | 2051 | 2060 | 1.00 |
  | box2d | 1136 | 813 | 1.40 |
  | zlib | 2336 | 2356 | 0.99 |
  | typescript | 2918 | 2619 | 1.11 |

  Geomean head/preprog = **+12.4%** (splay excluded because `splay.js` prints both
  `Splay:` and `SplayLatency:` and the sweep captured the wrong line; a direct
  re-run had head/month `Splay` 1488/1643 single rep, within noise). The month
  binary (`14995ec9`) fails or prints no score on crypto, raytrace, earley-boyer,
  pdfjs, box2d and typescript (old engine bugs, e.g. raytrace
  `TypeError: Cannot read properties of null`), so its rows are not comparable;
  where it works head is 1.9-7.6x the month score (richards 653 vs 86, deltablue
  694 vs 229, navier 6779 vs 104, mandreel 3398 vs 1879, zlib 2336 vs 964, gbemu
  2447 vs 1428).

  Call census on the scored rows still shows `pool_take=1` (the eval entry).
  Remaining construct declines are non-ECMAScript callees (`ctor_non_ecma`:
  gbemu 15 960, pdfjs 998, mandreel 11) which go to `function::construct` without
  a pooled Vm, so they are not a call-lane lever. On the corpus subset the
  `pool_call_host` hits are the harness's own top-level host calls (no active Vm),
  not a lane gap.

  `SLAG_LANE_STATS=1` on head shows the certified-lane frame build
  (`certified_lane_inline`, pre-entry only, so it excludes the post-call
  `restore_scratch`) is now the largest single runtime component on the big-gap
  rows:

  | row | lane calls | pre_cyc/call | whole_cyc/call | frame_build % of exec |
  |---|---:|---:|---:|---:|
  | deltablue | 8.38M | 272 | 1018 | **43.5%** |
  | earley-boyer | 15.97M hit + 186k miss | 395 | 95377 | **16.1%** |
  | raytrace | 2.14M hit | 514 | 19887 | **14.7%** |
  | box2d | 1.29M hit | 511 | 6436 | 6.0% |
  | gbemu | 160k hit | 439 | 1019 | 1.6% |
  | regexp | 1.23M hit | 445 | 5510 | 0.6% |

  Phase costs per call (deltablue): lookup 52 cyc, this 43, scratch 30, resize 40,
  fill 28, ctx 57. This motivates the next structural phase: the C1 rework of the
  certified-lane frame build (the `certified_lane_inline` comment's own referee).
  Also note the JIT/register tier split and node comparison have not been
  re-measured after the phase-4..6 changes; the corpus table still shows
  mean jit gap 14.2 vs jitless 3.3, i.e. node's compiled tiers outstrip ours by
  more than its interpreter does.

  ## 2026-12-18 — compiled tier: fused plain-argument construct (`ConstructFast`)

  The helper census of compiled per-step code (`JIT_HELPER_STATS=1`, raytrace)
  showed every plain `new X(a,b,c)` went through the interpreter's vector
  protocol: `ArgsBase` + one `ArgsPush` helper per argument + `Construct` (raytrace:
  ArgsBase 2,701,074, ArgsPush 6,523,483, Construct 2,701,074). The optimizing tier
  already fused plain-arg constructs to `Op::ConstructArgs` (helper
  `construct_args`), but the bytecode compiler emitted the vector form for all
  constructs and the per-step compiler lowered it to `Helper::Construct`.

  - `Step::ConstructFast { argc: u8, span }` (`ir/bytecode.rs`): value-stack layout
    `[callee, arg1..argN]`, plain args only, ≤ `FAST_CALL_MAX_ARGS` (64).
    `compile.rs` `ExprKind::New` emits it for plain args (spread and >64 keep the
    vector `ArgsBase`/`ArgsPush`/`Construct`); the script-global sync flush/reload
    ordering is unchanged.
  - Interpreter: `Vm::do_construct_fast` (cold call family) pops callee + args into
    a `[Value; FAST_CALL_MAX_ARGS]` stack buffer (Cow/Vec fallback above cap),
    avoiding the vector `split_off` allocation, and runs `step_construct_from_args`
    with the same resumable/pause-ticket and pause-site contract as
    `Step::Construct`.
  - Per-step Cranelift compiler lowers `ConstructFast` to `Helper::ConstructArgs`
    with the args in the working region (mirroring `Op::ConstructArgs`);
    step_stats variant 237 (`VARIANT_COUNT = 238`); `has_lane_step_hazard` treats
    it as no shared-Vm hazard (args ride the value stack — same as `CallFast`).
  - Opt lift: `ConstructFast -> Op::ConstructArgs` (`stack_delta = -argc`).
  - `construct_args` helper ABI gained `sp` (the carve base): the per-step layout
    puts args on the value stack, so its result-slot base overlaps the args; the
    helper copies the argument slice to a stack buffer when `sp < args_end`, while
    the opt tier passes end-of-args and reads in place. Without the explicit `sp`
    the shared construct-leaf room check failed on the per-step layout.

  Measured on the VM (`/root/slag-derived1` = `60c5a38d` vs `/root/slag-construct1`):

  - helper census raytrace: ArgsBase 2,701,074→0, ArgsPush 6,523,483→0,
    Construct 2,701,074→0, ConstructArgs 0→2,701,011, total helpers
    28,469,179→19,244,568 (−32.4%). box2d: ArgsBase/ArgsPush/Construct →0,
    ConstructArgs 3,861→70,625, total 16,344,008→16,224,855.
  - construct probe (`/root/construct_probe.js`, 15 interleaved reps): jit min
    303.6→290.4 ms (−4.3%), med 323.3→302.3 ms (−6.5%) (independent 6-rep check
    −3.3% / −5.9%); jitless −0.9% min / +0.1% med.
  - raytrace jit 8 reps: +1.2% min / +1.0% med (layout-level; consistent with the
    "helper count is not the cost" note in `slag-jit/SKILL.md` — the removed
    calls were ~1.5 ns each and the work inside the helper dominates); jitless
    +0.1% / −0.5%. box2d jit +0.1% / −0.8%; jitless +0.1% / +0.5%.
  - corpus `calls/construct_churn` internal ms 48.04→47.86 jit (wall +1.5%),
    110.79→110.19 jitless; `opcost.js` control within ±1.1%; the quiet corpus row
    (3.5 ms, below the cross-binary validity floor) swung −6.9% jitless (layout).
  - Octane spot: raytrace score med 481→493, box2d 1042→1047.5.
  - tests: `plain_constructs_compile_to_construct_fast`,
    `construct_fast_matches_the_interpreter_and_runs_the_new_step`,
    `construct_fast_survives_gc_stress` (runtime) plus four jit/opt-lift tests.
    Gates: crux 320, runtime 1272, jit 444, corpus 83 rows `mismatches=0`,
    clippy/fmt clean, `--features step-stats` builds.

  ## 2026-12-18 — fix: trial-inline splice refused an object-literal callee

  `spliceable` allowed `Op::NewObject`, the whole-literal object create
  (`Step::ObjectFast` lifted). Its lowering (`emit_new_object` -> `Helper::ObjectFast`)
  reads the property-names payload from the running body's step at the op's
  `Imm::Int(step)` index; after the callee's IR is spliced into a caller that
  index names the CALLER's step, so `runtime::jit::object_fast` aborts
  (`object_fast on a non-ObjectFast step`) or reads another step's names. This is
  the same signature as the earlier respec-path splay abort recorded 2026-12-17
  (`perf.md` above); that slice was reverted, this is the root cause.
  `Op::NewArray` carries the element count, not a step index, so it stays
  spliceable.

  Fix (`crates/jit/src/opt/pass/inline.rs`): refuse `Op::NewObject` in
  `spliceable` with census label `NewObject`. Since `would_splice` accepts only
  `spliceable` callees, a warm call site to an object-literal callee no longer
  triggers the opt-tier respec rebuild either.

  Tests: `opt::pass::inline::tests::leaves_an_object_literal_callee_alone` (unit)
  and `tests::opt_tier_spliced_object_literal_callee_matches_the_interpreter`
  (end-to-end: with the allowlist entry restored the test process aborts in
  `runtime::jit::object_fast` at `jit.rs:6369` with
  `object_fast on a non-ObjectFast step`; with the fix it passes). Gates: jit 446
  (444 + 2), runtime 1272, crux 320, corpus 83 rows `mismatches=0`, clippy/fmt
  clean.

  ## 2026-12-18 — certified-lane frame-build slice

  The `SLAG_LANE_STATS` profile put the per-call certified-lane frame build at
  41.9% of deltablue's exec (pre-entry; the restore was unmeasured).
  `phase_restore` is now reported too: **63 cycles** vs 254 pre-entry on
  deltablue.

  Landed in `crates/runtime/src/jit.rs` (+ one ctx literal in `ir/vm.rs`):
  - decode the callee once (`decode_lane_callee`) in `certified_call` /
    `call_slow` / `certified_construct_lane` and pass `&Function` to
    `certified_lane_inline`, now a `const CONSTRUCT: bool` generic; the derived
    resolution is outlined cold (`resolve_derived_lane_callee`);
    `resolve_cached_callee` / `certified_body_for` take the already-computed
    id/site/slot, are inlined, and the second `function.body_site()` call is
    gone; `record_body_matches_site` / `record_slot_from_site` reuse the
    decoded site.
  - `none_jit_error()`: a static fully-initialized `Option<JsError>` read out of
    a `Sync` wrapper replaces `error: None` in every `JitCallContext` literal
    (rustc otherwise materializes a 48-byte undef-payload temporary and copies
    it, a store-forwarding stall on the hot lane).
  - the lane's stack segment is extended with a capacity check + explicit
    `Undefined` writes + `set_len` instead of `Vec::resize` + a per-call
    `reserve(stack_cap - len)` (the caller activation already pins the stack to
    `stack_cap`; debug-asserted).
  - `lane_stats::begin()` reads the on-switch once per call (avoids a second
    atomic load in `note_cached`); `body_stats::on()` hoisted once; `#[inline]`
    hints on the lane helpers.

  Measured on the VM (`/root/slag-lane0b` = HEAD `d87e4ba4` vs
  `/root/slag-lane1b`):
  - `SLAG_LANE_STATS=1` deltablue: `pre_cyc` 269.5→253.6 (−5.9%), `phase_lookup`
    41.7→37.1, `phase_this` 37.1→31.6, `phase_fill` 43.4→29.5, `phase_resize`
    38.3→44.8 (noise), `phase_ctx` 57.1→57.4; `frame_build_pct_of_exec`
    41.89→40.70; `phase_restore` 63.2.
  - deltablue jit, 8 interleaved reps: score max 713→760 (+6.6%), median
    690.5→731.5 (+5.9%) (one old rep scored 595); wall med 2050→2048 ms.
  - 2 new tests: `installed_jit_certified_lane_cached_frame_bindings_match_the_interpreter`
    and `installed_jit_certified_lane_per_iteration_closure_env_matches_the_interpreter`.
    Gates: jit 448, runtime 1272, crux 320, corpus 83 rows `mismatches=0`,
    clippy/fmt clean.

  ## 2026-12-18 — perf profile baseline and tier-gate re-check

  The phases 4-6 tier-gate re-check and a real `perf` profile at `b3a7b5c2`
  (VM, node v24.24.0). Plan of record and full tables:
  `.agents/notes/programs/core-runtime.md`. Raw data: `/root/perf/*.data`,
  flat reports `*.flat.txt`, `/root/perf/*.stat`; profiled binary
  `/root/slag-prof-target/prof/slag` (release codegen + DWARF).

  Tier split (2 rounds, VM, score medians), jit/reg and jit/jitless:
  richards 0.971 / 2.889, deltablue 1.174 / 2.377, raytrace 1.027 / 1.151,
  earley-boyer 0.992 / 1.258, splay 0.985 / 1.075, navier-stokes 1.333 /
  8.850, gbemu 0.980 / 0.940, box2d 0.829 / 0.837, pdfjs 0.969 / 0.939.
  box2d violates `jit/reg >= 0.95`: 5-rep interleaved A/B default 1030 vs
  all-register 1172 (+13.8%), no-opt-nested 1182 (+14.8%), no-respec 1074
  (+4.3%) — the gate's nested-loop `<= 320`-step opt admission loses ~14%.
  Navier's opt win is the 129-192-step nested body (`SLAG_OPT_MAX_STEPS`
  sweep: 128 -> 4801, 192 -> 6162, 320 -> 6546). Gate on beats gate off on
  7 of 8 rows (off/on 0.748 box2d .. 0.989 gbemu; navier 1.058 within
  noise). Gate policy is kept; it is not re-tuned in this program.

  `perf` self-time by dso (jit): deltablue JIT 24.6% / slag 68.7 / libc 4.9
  / kernel 1.7; raytrace 9.1 / 74.3 / 14.7 / 1.9; gbemu 9.0 / 78.3 / 4.9 /
  7.8; box2d 18.6 / 71.9 / 5.8 / 3.6; navier 87.1 / 9.3 / 0.5 / 3.1.
  Engine self-time (jit): compile 37.2% box2d, 22.8% gbemu, 16.0% deltablue;
  deltablue call lanes 24.2% (`certified_lane_inline` 12.26% self); raytrace
  `crux::object`+`crux::map` 28.4% + libc 14.7% + string 5.5%; raytrace
  inclusive `step_construct_from_args` 62.5%, `create_mapped_arguments_object`
  31.3%, `define_property_key` 16.8%, `do_call_apply` 14.6%; gbemu
  `record_call_site` 3.76%, `has_lane_step_hazard` 2.58%,
  `restore_control_state` 1.62%, 3 refused bodies (83/195/321 steps).
  Compile census: box2d 2099 ms in 4.8 s (120 compiled, 7 evicted, 9
  deopted); gbemu 1208 ms in 4.6 s (115, 10, 3); deltablue 347 ms in 2.0 s
  (78, 15, 3). `perf stat` jit vs jitless cycles: raytrace -2.5% (instr
  -13.6%, IPC 2.26/2.54), gbemu -10.8% (instr -31.5%, IPC 3.08/4.01),
  box2d +16.1% (instr -10.9%, IPC 2.24/2.92, branch-misses 1.39%/0.80%),
  navier -51.9%.

  No code changes. Next: the phase-0 VM Octane sweep, then `core-runtime.md`
  phase 1 (mapped arguments + apply).

  ## 2026-12-18 — Phase 1: mapped arguments and the apply fast path

  `core-runtime.md` phase 1 landed (crux, runtime, snapshot, tests):
  - `ArgumentsSlots` gains `mapped: bool`; `parameter_map` is `None` unless at
    least one index maps a formal (the zero-formal wrapper in raytrace keeps no
    parameter-map object and pays no map lookup per property op). Mappedness is
    read with `is_mapped()` in snapshot encode/tests.
  - `mapped_arguments_object_create` / `unmapped_arguments_object_create`
    define index/length/callee through `fresh_arguments_data_define` (fresh
    map/field path) using cached `length`/`callee`/index atoms, skip the
    duplicate `@@iterator` define, and the runtime joins `@@iterator` once
    (`attach_arguments_iterator`). The env-path call setup uses the runtime
    `create_unmapped_arguments_object` and drops its own iterator define.
  - New `JsObject::arguments_fast_list()` reads own data indices/length for
    `parameter_map.is_none()` arguments objects; `create_list_from_array_like`
    and `Vm::do_call_apply` use it (no index-key boxing, no exotic [[Get]]
    per element); `get_key` gets an Arguments no-map fast path.
  - Review-found bug fixed: `delete_key`'s Arguments arm materializes the
    vector-free property state first (fresh mapped arguments ignored
    `delete arguments[i]`/`length`/`callee`; snapshot restore relied on it for
    absent elements). Arguments objects also use a separate
    `canonical_arguments_empty_map` (arguments-kind bit in the EmptyMapCache
    key) so a compiled map-id cell filled from an Ordinary object can never
    hit a mapped Arguments shape with stale `in_fields`.
  - Gates: fmt/clippy clean; crux 326 (was 322), runtime 1276 (was 1273),
    jit 448; corpus 83 rows `mismatches=0`.

  Measured on the VM (`/root/slag-lane1b` = `b3a7b5c2` vs `/root/slag-args2`,
  interleaved):
  - raytrace jit: 497 -> 758 median (+52.5%; min +46.5%; wall 6.55 s -> 4.30 s;
    pre-fix `/root/slag-args1` +58.6%, same range). raytrace `--jitless`:
    464 -> 634.5 median (+36.8%; min +38.7%; wall 6.60 s -> 5.28 s).
  - deltablue -2.7% median / -1.1% min (3 reps, noise); pdfjs +1.6% median /
    -1.1% min; gbemu +0.8% median / +2.7% min.

  Post-fix profile (`perf` raytrace_jit, `/root/perf/raytrace_jit_p1fix.*`):
  dso JIT 13.13% (9.05 baseline), slag 80.54% (74.29), libc 3.67% (14.71),
  kernel 2.53% (1.89). Self: `define_property_key` 0% (5.77),
  `get_own_property_key` 0.25% (4.34), `ordinary_property_lookup` 1.14%
  (2.85), `validate_and_apply` 0% (2.11), `JsString::from_utf8` 0.04%
  (2.90), EmptyMapCache heap-cell 0.61% (1.93), crux object+map 20.59%
  (28.36), object+map+string+libc 28.37% (48.6). Inclusive:
  `create_mapped_arguments_object` 18.63% (31.3), `do_call_apply` 10.47%
  (14.6), `define_property_key` 0% (16.8).

  Referee status: mapped arguments + apply inclusive 29.1% vs 45.9% baseline
  (target <=10% not yet reached). Residual: `Map::find` 4.44%,
  `Map::get_or_create_child` 4.11%, `define_fresh` 2.43%, `index_atom` 2.26%,
  plus mapped-with-formals parameter-map closures; phase 2/3 territory.

  ## 2026-12-18 — Phase 2 slice 1: shape lookups and index atoms

  `core-runtime.md` phase 2 first slice (crux map/string):
  - `Map::find`/`field_offset` linearly scan maps with <= 8 descriptors
    instead of allocating the lazy atom index (most argument/object shapes);
    maps past the limit still build/use the index.
  - The single `last_transition` cell is a 4-entry LRU transition cache keyed
    by `(PropertyKey, MapAttrs)` covering string and symbol keys. Hits move to
    slot 0; insertion evicts slot 3. Cached children and symbol keys keep
    their write barriers and are traced.
  - `index_atom` memo: fixed `[AtomId; 128]` small table for the hot argument
    and array indices (no hashing), plus an FxHashMap fallback memo with the
    65536-entry cap clear. Tests reset the thread-local memo per test.
  - Gates: fmt/clippy clean; crux 335, runtime 1276, jit 448; corpus 83 rows
    `mismatches=0`.

  Measured on VM (`/root/slag-args2` = Phase 1 vs `/root/slag-args3`,
  interleaved):
  - raytrace jit: 6-rep +6.3% median / +2.6% min, 4-rep +2.4% / +3.1% min
    (wall 4.25 -> 4.22 s); raytrace `--jitless` 4-rep +4.1% median (one
    outlier -5.6%).
  - box2d jit: a first 3-rep read of -14.4% median did not reproduce; 7-rep
    interleaved +3.5% median / +4.8% min (base 1097-1347, cand 1150-1353;
    the row's run-to-run spread is ~20%).
  - deltablue control: -1.4% (3-rep) and +1.9% (3-rep), equal walls; gbemu
    +0.0% (3 reps); pdfjs +2.1% median (3 reps, one outlier).

  Profile (`raytrace_jit_p1fix.*` -> `raytrace_jit_p2a.*`, jit):
  `Map::find` 4.44% -> 3.81%, `Map::get_or_create_child` 4.11% -> 2.72%,
  `Map::field_offset` 1.09% -> 0.78%, `index_atom` 2.26% -> 0.89%,
  `ordinary_property_lookup` 1.14% -> 0.90%; crux object+map+string+libc
  28.41% -> 26.11%, object+map 22.16% -> 21.43%. `Intrinsics::get` 2.55% ->
  3.30% is now the next Phase 2 target. Profile was recorded before the LRU
  eviction fix (only affects >4 cached transitions).

  ## 2026-12-18 — Phase 2 slice 2: cached intrinsics and arguments shapes

  `core-runtime.md` phase 2 second slice:
  - `Intrinsics` caches `%ThrowTypeError%` and `%Array.prototype.values%`
    (`throw_type_error`/`array_prototype_values`, barrier + trace, misses not
    cached); `%Object.prototype%` callers use the existing cached getter.
    Arguments creation/attach no longer probe the intrinsic table per call.
  - `mapped/unmapped_arguments_object_create` batch-adopt the arguments shape
    through the arguments canonical empty map's composite cache (indices,
    `length`, mapped `callee`; mappedness encoded by the trailing `callee`
    atom) and write the inline fields/map in one step. Counts above the
    inline field area keep the per-property loop; the unmapped `callee`
    accessor and runtime `@@iterator` attach stay after adoption.
  - Gates: fmt/clippy clean; crux 339, runtime 1278, jit 448; corpus 83 rows
    `mismatches=0`; arguments-filtered crux/runtime tests pass with
    `--test-threads=1`.

  Measured on VM (`/root/slag-args3` -> `/root/slag-args4`, interleaved):
  - raytrace jit: 6-rep +7.4% median / +8.8% min (6/6 pairs higher; wall
    4.27 -> 4.23 s); raytrace `--jitless` 4-rep -0.7% median / +2.9% min
    (mixed pairs).
  - box2d 5-rep -0.5% median / -2.0% min (within the row's noise); gbemu
    3-rep -2.9% median / -2.0% min (all pairs lower, walls near equal;
    compile-heavy row outside this slice); deltablue control +3.0% median /
    -2.5% min; pdfjs +1.8% median.

  Profile (`raytrace_jit_p2a.*` -> `raytrace_jit_p2b.*`, jit):
  `Intrinsics::get` 3.30% -> 0.12%, `create_mapped_arguments_object`
  inclusive 19.56% -> 12.56%, `fresh_arguments_data_define` inclusive 7.82%
  (+1.28% second entry) -> 1.47%, `Map::find` 3.81% -> 1.96%,
  `Map::get_or_create_child` 2.72% -> 1.26%, `define_fresh` 4.41% -> 1.70%,
  `index_atom` 0.89% -> 0.40%; crux object+map+string+libc 26.11% -> 24.87%.
  New `Map::composite_child` self-time 3.53% (hashing the names key per
  arguments creation) is the next Phase 2 target. Phase 2 referees:
  object+map 19.75% (target <=14%), object+map+string+libc 24.87% (target
  <=24%).

  ## 2026-12-18 — fix: root fresh arguments objects across @@iterator attach

  CI "GC stress smoke" failed on `2dc97352` at "Stress the Array built-ins"
  (5 pass / 28 crash of 33; deterministic). Minimal repro
  `function f(a){ return arguments[0]; } f(1);` under `--gc-stress` panicked
  in `string.rs` (out-of-bounds atom id from a recycled getter closure).
  Root cause: `attach_arguments_iterator` defines the `@@iterator` symbol on
  the freshly created arguments object after the crux constructor's internal
  `RootScope` dropped; the symbol map fork allocates, and the per-allocation
  stress collection sweeps the unrooted object, its `ArgumentsSlots`, and
  getter/setter closures. The gap was introduced with the Phase 1 arguments
  move; `2dc97352`'s map/string changes only exposed it by allocating there.

  Fix (`crates/runtime/src/function.rs`): open a `RootScope` and root the
  fresh object across `attach_arguments_iterator` (and the env attach) in
  both `create_mapped_arguments_object` and
  `create_unmapped_arguments_object`. Regression test
  `arguments_iterator_attach_keeps_the_fresh_object_rooted_under_gc_stress`
  covers mapped, strict/unmapped and `arguments.length`; fails without the
  fix, passes with it. CI sweeps re-run: built-ins Array 33/33, language
  array 25/25 (`--gc-stress --gc-verify`); crux 339, runtime 1279, jit 448,
  corpus 83 rows `mismatches=0`, fmt/clippy clean.

  ## 2026-12-18 — Phase 2 slice 3: direct arguments shape cache

  `core-runtime.md` phase 2 third slice (crux map/object):
  - `Map` gains a lazily allocated, direct-indexed arguments shape cache
    keyed by `(mapped, count)` (13 slots: mapped counts 0..=5, unmapped
    0..=6, within `INLINE_FIELDS`). The box is allocated only on the
    arguments canonical empty map, traced in `Map::trace`, and set through
    `write_barrier_handle`; `size_of::<Map>()` 280 -> 288 bytes, same
    304-byte GcBox arena class, `Map::id` offset unchanged.
  - `adopt_arguments_fields` checks the direct slot first (no atom-slice
    hash); on miss it walks the transition tree and stores the slot. The
    generic `composite` cache is literal-only again (arguments shapes do not
    read or write it).
  - Gates: fmt/clippy clean; crux 344, runtime 1279, jit 448; corpus 83 rows
    `mismatches=0`; GC-stress sweeps built-ins Array 33/33, language array
    25/25.

  Measured on VM (`/root/slag-args4b` = clean `dfc7ef54` vs
  `/root/slag-args6`, interleaved):
  - raytrace jit: 6-rep +2.6% median / +3.9% min, then 8-rep -1.2% median /
    -1.8% min with ±13% outlier pairs and near-equal walls (4.20 s vs
    4.19 s) — the wall result is noise; the profile is the evidence.
  - raytrace `--jitless`: a first 4-rep -3.8% did not reproduce; 8-rep +0.5%
    median / +5.2% min, 7/8 pair wins.
  - box2d 5-rep -2.4% median / -4.7% min (bimodal ~1100/~1300 in both
    binaries); deltablue control +3.5% median / -4.2% min, equal walls.

  Profile (`raytrace_jit_p2b.*` -> `raytrace_jit_p2c.*`, jit; recorded before
  the first-miss cleanup, hot path identical): `Map::composite_child` 3.53%
  self -> absent (inlined into the direct slot path); `adopt_arguments_fields`
  inclusive 5.70% -> 3.72%, `create_mapped_arguments_object` inclusive
  12.56% -> 11.16%; crux object+map+string+libc 24.87% -> 23.05% (meets the
  phase-2 <=24% referee), object+map 19.75% -> 18.05%. Remaining phase-2 gap
  is object+map <=14% (`Map::find` 2.41%, `define_fresh` 1.46%,
  `Map::get_or_create_child` 0.82%, `field_offset` 0.73%, plus the member
  lookup paths).

  ## 2026-12-18 — Phase 2 slice 4: compact descriptors and small-map hints

  `core-runtime.md` phase 2 fourth slice (crux map/object):
  - `Map` descriptors are now `Descriptor { key, attrs }` (field offset =
    ordinal; `MapEntry` gone). Small maps (<= 8 descriptors) probe a 32-slot
    direct-mapped string-atom `small_index` hint before the linear fallback;
    collisions, duplicates and symbols fall back to the scan; > 8 keep the
    lazy hash index. `descriptor_index` and `composite` are boxed lazily;
    `#[repr(C)]` layout keeps `size_of::<Map>()` 288 and `MAP_ID_OFFSET` 216
    (304-byte GcBox arena class).
  - `define_fresh` writes the inline field directly; borrowed-key
    `get_or_create_child_ref` / `map_add_property_cell_at_ref` avoid key
    clones; `ordinary_property_lookup` uses `attrs_at`, `has_own_property_atom`
    uses `find_atom`.
  - A prototype-local canonical empty-map cache was tried and removed before
    landing: storing the canonical map on `ObjectExt` strongly retained the
    canonical map and its whole transition tree for the prototype's life,
    defeating the heap-cell cache's weak-prune semantics.
  - Gates: fmt/clippy clean; crux 346, runtime 1279, jit 448; corpus 83 rows
    `mismatches=0`; GC-stress sweeps 33/33 + 25/25.

  Measured on VM with a clean baseline (HEAD `00728e5a`; the earlier
  `args6`/p2c-p2d numbers were confounded by a stale VM source file):
  - 3-way split with a runtime member slice: crux-only raytrace jit 5-rep
    +1.9% median / +2.5% min; jitless 4-rep +0.1% median / -3.3% min;
    deltablue 5-rep +4.5% median / -3.0% min; box2d 8-rep +1.8% median
    (bimodal, 3/8 pair wins; an initial 4-rep -7.1% did not reproduce).
  - Profile (`/root/perf/raytrace_jit_p3base.*` -> `p3cand.*`, crux-only):
    crux object+map 18.24% -> 16.84% (-1.40 pp), object+map+string 18.78% ->
    17.67%, object+map+string+libc 22.30% -> 21.41%. Self: define_fresh 1.58%
    -> 1.28%, get_or_create_child 1.09% -> 0.51% (ref path), ordinary_property_lookup
    1.14% -> 0.68%, ordinary_get_own_property 0.83% -> 0.58%; field_offset
    0.71% standalone self -> inlined. `Map::find`'s two reported entries
    total 2.25% -> 3.65% (attribution of the new hint/fallback path; the
    bucket totals still fell).
  - Reverted runtime member-path slice: deferring `RootScope` past
    `warm_store_put` was a real `--gc-stress` use-after-free (the probe's
    `property_slot` can allocate `ObjectExt`); after fixing the rooting, the
    runtime-only A/B was -4.3% raytrace jit, -2.3% jitless, -3.6% deltablue
    control (walls equal), so it was dropped rather than landed.

  ## 2026-12-18 — Phase 2 slice 5: arguments apply fast path

  `core-runtime.md` phase 2 fifth slice (crux object / vm apply):
  - `arguments_fast_read` validates the canonical fresh layout once and reads
    index values directly (`in_fields` deferred mapped zero-formal path, or
    the canonical materialized vector path for mapped zero-formal/unmapped)
    instead of per-index `ordinary_get_own_property` + `PropertyKey::from_index`.
    `arguments_fast_extend` appends into a target Vec with rollback, and
    `do_call_apply` validates before truncating the stack (fallback errors keep
    the pre-call stack) so the per-call Vec is gone.
  - `adopt_arguments_fields` writes `in_fields` directly (barriers preserved),
    dropping the intermediate value array; the canonical vector fast path
    also accepts mapped zero-formal materialized layouts (counts 5+ / iterator
    materialization) with a `@@iterator` symbol check.
  - Gates: fmt/clippy clean; crux 351, runtime 1284, jit 448; corpus 83 rows
    `mismatches=0`; GC-stress sweeps 33/33 + 25/25.

  Measured on VM (`/root/slag-args8-crux2` = HEAD vs `/root/slag-args10`):
  - raytrace jit 5-rep +0.7% median (3W/2L, walls ~equal); jitless -0.2%;
    deltablue control -0.1%; gbemu 0.0%; box2d +9.4% median (bimodal, wall
    higher — noise). Wall is flat within noise.
  - Profile (`raytrace_jit_p3cand.*` -> `p4a.*`; recorded before the review
    fix on the same hot path): `arguments_fast_list` 1.19% self gone,
    `adopt_fresh_vector_free_fields` 1.12% gone, new
    `arguments_fast_state/length/values_into/extend` 1.01% total;
    `adopt_arguments_fields` inclusive 4.00% -> 2.63%,
    `mapped_arguments_object_create` child inclusive 7.68% -> 6.26%; DSO slag
    80.17% -> 79.57%, libc 3.74% -> 3.16%, kernel 2.58% -> 2.10%, JIT
    13.39% -> 15.01%; crux object+map+string+libc 21.41% -> 20.74%.

  Phase 2 referee status: object+map 16.59% (target <=14% open),
  object+map+string+libc 20.74% (target <=24% met), define/get/validate
  self-time reduced to near-zero (`define_property_key` 5.77% -> 0,
  `get_own_property_key` 4.34% -> ~0, `ordinary_property_lookup` 2.85% ->
  ~0.7, `validate_and_apply` 2.11% -> 0). The phase-2 gate (>=20% reduction
  on referees) is met; next is Phase 4 (design findings recorded in
  `programs/core-runtime.md`).

  ## 2026-12-18 — Phase 4 T1: per-step UpdateMemberComputed

  `core-runtime.md` Phase 4 task T1 (jit compiler/helpers/runtime jit):
  - `Step::UpdateMemberComputed` (`++o[k]`, `o[k]++`, `--o[k]`) had interpreter
    and opt-lift lowering but no per-step `emit_step` arm or `step_name`,
    refusing gbemu's 83/195/321-step bodies (`++this.memory[0xFF05]` etc.).
  - Added the per-step arm: inline Number path (`f64 +- 1` with NaN canon,
    store through `SetMemberComputed`, prefix/postfix result) and a
    `Helper::UpdateMemberComputed` slow path for non-Number old values that
    mirrors `cold.rs`: nullish check first, `update_value`, `to_property_key`,
    `put_value`/strict `member_reference`, rooted across allocations;
    `step_name` entry added. Tests cover prefix/postfix/decrement, string old
    (postfix yields Number), BigInt old with GC stress, object
    `toString`/`valueOf` ordering and single key conversion, nullish receiver.
  - Gates: fmt/clippy clean; crux 351, runtime 1284, jit 450; corpus 83 rows
    `mismatches=0`; GC-stress sweeps 33/33 + 25/25.

  Measured on VM (`/root/slag-args10` = HEAD vs `/root/slag-t1-cand`):
  - `SLAG_JIT_STATS=1` gbemu: base `compiled=115 refused=3 evicted=10
    deopted=3` -> cand `compiled=154 refused=0 evicted=13 deopted=3`.
  - gbemu jit 6-rep: **+29.3% median / +20.5% min, 6/6 pair wins** (wall
    4.68 s -> 4.17 s); box2d 5-rep -1.2% median (bimodal, 1W/4L); raytrace
    4-rep +1.8%; deltablue 3-rep control -4.4%.
  - Profile gbemu jit (`gbemu_jit_t1base.*` -> `t1cand.*`): cycles
    21.28e9 -> 17.26e9; DSO slag 80.05% -> 70.02%, JIT 9.06% -> 17.84%,
    libc 4.44% -> 4.54%; compile share rose in share terms (Cranelift
    20.39% -> 29.77%, regalloc2 11.51% -> 17.03%) because the 3 newly
    accepted bodies compile and the run is shorter — absolute compile still
    an open Phase 4 target.

  ## 2026-12-18 — Phase 4 T2: loop-shape tier gate

  `core-runtime.md` Phase 4 task T2 (runtime compile / jit compiler+lib):
  - `body_loop_count` replaced by `LoopShape` intervals/depth: a `FastLoopHead`
    is one interval (its `RunRegBody`/back-edge target no longer double-counts),
    back edges dedupe by header, containment gives `max_depth`, self-tail-calls
    are `(0, index)` intervals. `body_opt_beneficial` requires `max_depth >= 2`
    and an innermost numeric-stencil span (no calls/constructs/closures/literal
    allocations/import/arguments/suspend/destructure steps; compound arithmetic
    counted; span bounds checked).
  - `prefer_register_tier` uses `opt_tier_recommended` (shape + step cap),
    keeping `SLAG_OPT`/`SLAG_TIER_GATE`/`SLAG_TIER_GATE_LOOPS` seams.
  - Respec gating by the stencil predicate was tried and reverted: on the
    baseline binary, disabling respec measured deltablue -11.5% (3/3) vs box2d
    +5.6% / gbemu +4.0%; respec-forced body sizes overlap across rows, so no
    structural threshold separates them. Splice rebuilds remain allowed for
    register-tier callers; `inliner_wanted` docs now match its default-on code.
  - Gates: fmt/clippy clean; crux 351, runtime 1299, jit 453; corpus 83 rows
    `mismatches=0`; GC-stress sweeps 33/33 + 25/25.

  Measured on VM (`/root/slag-t1-cand` = `f0d2af37` vs `/root/slag-t2b-cand`):
  - box2d jit 6-rep +14.8% median / +7.4% min (6/6); opt bodies 21 -> 2
    (respec only), compile ms 1875-1930 -> 1583; default/reg 1.002.
  - deltablue 5-rep +7.2% median / +30.6% min (5/5; baseline had a low
    outlier); opt 13-14 -> 5; compile ms 310-323 -> 262.
  - navier-stokes 4-rep -0.2% median (2W/2L; opt 6 -> 4, the four real
    stencil bodies retained; default/reg 1.334; compile ms 98.6 -> 100.5).
  - gbemu 5-rep +0.3% median / +3.6% min (2W/3L; opt 20 -> 13, refused=0 from
    T1, compile ms 1449-1481 -> 1438).
  - raytrace 3-rep +9.0% median (3/3; walls slightly higher, 3 reps).
  - Intermediate build with respec gated off (rejected): box2d +15.2% (5/6),
    gbemu +10.0% (5/5), deltablue -8.9% (0/3).

  ## 2026-12-19 — direction revision: baseline emitter parked; audit Cranelift

  Findings:
  - T2's `body_opt_beneficial` numeric-stencil gate is benchmark-shaped (tuned
    to keep navier-stokes' stencil loops in opt and route box2d/gbemu/deltablue
    out); the box2d gain came mainly from removing opt bodies, not improving
    the optimizing tier. Respec gating was already reverted after deltablue
    -11.5% when disabled.
  - The direct x86-64 baseline emitter (T3a) added a third architecture
    (interpreter + per-step Cranelift + opt Cranelift + hand emitter). It was
    parked on `feature/baseline-emitter` (`a567e753` T3a-1 skeleton,
    `4fc9539e` T3a-2 loops/LeafOps WIP; known safepoint-probe flag bug and
    missing call/member step coverage). Review of it surfaced duplicate
    per-step/baseline bugs (postfix `UpdateLocal`, relational-jump TDZ,
    optional-chain `JumpIfNullishKeep` stack drift).
  - Compile time is 98-99% Cranelift `ctx.compile`; runtime is ~70-80% engine/
    helper code with JIT self only ~9-17%. The open question is whether the
    Cranelift usage/generated code is good, not whether to add a separate
    baseline compiler.
  - Main keeps the non-baseline fixes cherry-picked as `403b535d`:
    `UpdateValueSlowWithOld` postfix `UpdateLocal`, relational-jump TDZ
    checks, per-step optional-chain stack contract, and `FastLoopBind`
    non-Number coercion. Gates: jit 457, runtime 1299, crux 351, corpus 83 rows
    `mismatches=0`, GC-stress sweeps 33/33 + 25/25, fmt/clippy clean.

  Revised direction (in `programs/core-runtime.md`): keep main at the two
  Cranelift tiers; audit Cranelift CLIF/machine code and helper-call/memory
  density first (E1/E2), then choose one architecture (fix the single Cranelift
  compiler or replace both tiers with one deliberate compiler) and replace the
  stencil gate with a work/cost-based admission model (E3/E4). No new baseline
  emitter work unless that audit proves a single Cranelift compiler cannot meet
  the constraints, and then it replaces the per-step tier rather than sitting
  beside it.

  ## 2026-12-19 — revised Phase 4 E1/E2 audits and E3 decision

  E1 (Cranelift codegen/CLIF audit, read-only; dumps via `JIT_DUMP_CLIF` +
  `JIT_DUMP_IR` on representative bodies):
  - Per-step tier is a stack machine: one CLIF block per `Step`, memory
    load/store per operand/local, unconditional jump per step (18-64 CLIF
    insts/step, 35-76 machine insts/step; `arith` 20 steps -> 53 blocks/372
    machine insts). Opt removes the working stack only where typing/mem2reg
    succeeds (real navier `lin_solve` opt still 41 FrameLoad + 23 FrameStore +
    11 ContextLoad + 11 UpdateValue in 145 IR ops -> 705 blocks/6466 insts).
  - Cranelift codegen is fine on tight SSA: `i++` int lane loop is ~3
    instructions / 3.1 cycles per iteration (11.3 instr/3.1 cyc opt vs
    30.8/13.8 per-step), while `i=i+1` stays f64 + sat conversion at
    50/28.8 cyc. Micro opt beats per-step on numeric (196 vs 243 ms), member
    (572 vs 1089), membercall (578 vs 741), stencil (436 vs 679) — opt is not
    inherently slow on monomorphic bodies.
  - Concrete opt-pass defects: (1) `mem2reg::insert_flushes` puts an
    unconditional FrameStore/Canon before every guard on the hot path instead
    of in the deopt branch (stencil hot loop 10 FrameStore + 10 Canon/inner
    iter; `SLAG_TYPER=0` census frame_store 14->4, canon 32->13;
    `SLAG_MEM2REG=0` 9.85B -> 9.28B dynamic instrs); (2) `UpdateValue` lifts
    Unknown and is absent from `narrow::is_numeric_inst`, blocking mem2reg of
    every `i++`/slot counter; `ContextLoad` is untyped/call-effect so captured
    closure vars are reloaded each iteration and leaf bodies get zero guards;
    (3) `store_reach` computes a least fixpoint where must-assignment needs a
    greatest fixpoint (outer counters/accumulators stay frame slots);
    (4) per-op expansion drives Cranelift compile time (~2.5-3 us/CLIF inst;
    stencil 3151 insts 5.7 ms, set_bnd 20259 insts 27.6 ms); (5) no
    Cranelift stack maps: opt mirrors live heap values into 15/18/34
    unconditional work-region root slots (roots-off ~3.6% fewer dynamic
    instrs on stencil); (6) all helpers are `movabs; call *%rax` + pending
    check (lower priority).

  E2 (runtime decomposition on main `796a62e7`, clean VM profiles/prof
  binary):
  - DSO self: navier [JIT] 88.5% / engine 9.0%; deltablue 26.2/66.1; box2d
    22.5/68.6; gbemu 20.7/67.2; raytrace 15.3/78.7; pdfjs 4.6/78.1. Compile
    share: box2d 33.4% (1507 ms), gbemu 30.1% (1404 ms), deltablue 15.0%,
    pdfjs 10.6%, raytrace 5.9%, navier 5.0%.
  - Deltablue helper-bound (`runtime::jit` self 19.1%, `certified_lane_inline`
    14.17% self, `certified_call` 18.6% incl, `call_slow` 13.1% incl,
    `get_member_name` 9.7% incl); gbemu `has_own_property_atom` 5.14% self;
    box2d interpreter 4.19% + member helpers ~6% + compile 33%; raytrace
    interpreter ~30%, crux 14.7%, GC 5.8%; pdfjs GC/trace 37.2%
    (`Step::trace` 20.25%, `CompiledBody::trace` 5.04%, `Map::trace` 4.90%).
  - Call-heavy micro: JIT 229.8 ns/op vs interpreter 167.0 (1.38x slower);
    numeric loop JIT 2.68x faster; property loop 3.21x faster.

  E3 decision: keep one Cranelift architecture (do not revive baseline
  emitter); fix the optimizing pipeline first, in order A1 `store_reach`
  greatest-fixpoint, A2 deopt-only guard flushes, A3 `UpdateValue`/
  `ContextLoad` typing + leaf guards + int lane, A4 shrink/hoist per-op
  expansions and stack maps, then E4 work/cost admission model. Parallel
  bounded tracks from E2: call/helper lowering, member/object fast paths, and
  GC trace of immutable `Step`/`CompiledBody`/`Map` (pdfjs 37%).

  ## 2026-12-19 — Phase 4 A1: mem2reg store_reach greatest fixpoint

  - `mem2reg::store_reach` is a must-assignment analysis but was computing a
    least fixpoint (bottom-init AND); switched to the greatest fixpoint
    (optimistic true, entry false, unreachable-from-entry blocks forced false
    via DFS). Outer loop counters/accumulators now promote on nested loops;
    tests cover nested-loop phi promotion and conditional-store refusal.
  - Gates: crux 354, runtime 1301, jit 459, aarch64 check, corpus 83 rows
    `mismatches=0`, GC-stress sweeps 33/33 + 25/25, fmt/clippy clean.
  - Combined VM A/B with the GC-trace slice (`/root/slag-main-audit` ->
    `/root/slag-a1gc-cand`): non-pdfjs rows flat/within noise (navier +0.3%,
    gbemu +0.2%, box2d -2.5% bimodal, deltablue -0.9%, raytrace -0.9%). A1's
    own benefit is expected once A2/A3 remove the guard-flush/typing blockers;
    no isolated speed claim yet.

  ## 2026-12-19 — GC trace: immutable body edge cache, root dedup, map key flags

  - `CompiledBody::trace` caches the immutable heap-edge list of
    steps/consts/reg_ops in a thread-local table keyed by the first vector's
    allocation identity (`Drop` removes the entry; TLS `try_with` falls back to
    direct tracing); mutable edges (scope/feedback/spec) are traced every time.
  - `AgentRoots::trace` walks each shared `Rc<CompiledBody>` once per root walk
    across `compiled_bodies`, `script_bodies`, and `ecma_functions`; standalone
    `EcmaFunction`/`FunctionTable` tracing stays unchanged.
  - `Map` records whether symbols exist in descriptors/transitions/transition
    cache in its padding (`symbol_keys: u8`, `_reserved` 20->19; payload 288
    and `Map::id` offset 216 unchanged), so `Map::trace` skips key scans when no
    symbol keys exist; flags are inherited on forks and set at every symbol
    insertion site.
  - Gates: crux 354, runtime 1301, jit 459, aarch64 check, corpus 83 rows
    `mismatches=0`, GC-stress sweeps 33/33 + 25/25, fmt/clippy clean.
  - VM (`/root/slag-main-audit` -> `/root/slag-a1gc-cand`, combined with A1):
    pdfjs jit 3-rep **+45.4% median / +36.5% min (3/3; wall 4.80 -> 3.41 s)**, 
    `--gc-trace` minor avg 1329 -> 894 us / max 11868 -> 2785 us, major avg
    2968 -> 1330 us / max 12278 -> 2859 us at identical collection counts;
    profile GC/trace self 37.17% -> 10.36%, `Step::trace` 20.25% -> 0.06%,
    `CompiledBody::trace` 5.04% -> 2.81%, `Map::trace` 4.90% -> 0.53%,
    cycles 22.01e9 -> 13.64e9. Other rows flat/within noise (navier +0.3%,
    gbemu +0.2%, box2d -2.5% bimodal, deltablue -0.9%, raytrace -0.9%).

## 2026-12-19 — Phase 4 A2: deopt-only guard flushes

- `mem2reg::insert_flushes` now emits `Op::DeoptStore` (arg value, `Imm::Slot`)
  before a guard instead of a hot-path `FrameStore` + `Canon`. `opt_lower`
  collects pending `DeoptStore`s and writes the frame slots in the guard's
  cold deopt branch (raw `F64`: bitcast + `canon_double`; `I32`:
  `int_to_bits`); a successful guard never touches the frame or canonicalizes.
  `unbox` skips `Canon` for `DeoptStore`, `census` skips it, `live` excludes
  it from `is_safepoint`, `guard::run` drops the flushes of a pruned guard,
  and lowering refuses a leftover unconsumed `DeoptStore`.
- Gates: crux 354, runtime 1301, jit 470, aarch64 check, corpus 83 rows
  `mismatches=0`, GC-stress sweeps 33/33 + 25/25, fmt/clippy clean.
- VM A/B (clean `4e49121a` base built in a separate target dir ->
  `/root/slag-a2-cand`): Octane interleaved scores were mixed/noisy on rows
  that do not use the opt tier (raytrace -9%, gbemu -5%, deltablue -4%, pdfjs
  +6%, navier +1.6%/4-4 pairs); deterministic (`doDeterministic=true`)
  perf-stat instructions showed those rows are bit-for-bit the same work
  (raytrace 1033.2B both, navier -0.0003%, gbemu -0.02%, box2d -0.02%). The
  score swings are layout/timing noise. A deterministic optimized probe with
  member-read guards (`/root/a2probe.js`) measures -1.2% instructions and
  -1.5% cycles. The current stencil opt bodies rarely flush on their hot path,
  so no Octane row win is claimed; A2 removes the blocker for A3.

## 2026-12-19 — Phase 4 A3: UpdateValue typing, p++ int lane, cold guard mirror

- `narrow` proves `Op::UpdateValue` numeric when its operand is numeric (widens
  to `pure()`, result typed `Number`, never `Int`), so `mem2reg` can promote
  slots stored from `x++`/`x--`. `opt_lower` lowers a Number-typed
  `UpdateValue` inline (`f64 ± 1` + canonicalize) with no `is_number` branch
  or helper, converting the operand by register class (`Int` i32, `Float`
  raw f64, else Value word). `loop_counter` accepts a bounded `UpdateValue`
  `p ± 1` counter and rewrites it to `IntAdd`/`IntSub` with an Int constant and
  Int init/param (the `p++` int lane).
- Guard live-stack operands are now canonicalized only in the cold deopt
  branch: `unbox` stops inserting hot-path `Canon` for the trailing live args
  of `Check`/`GuardType`/`GuardCallee` (prefix args stay canonical), and
  `opt_lower::emit_guard` maps them to Value words in the deopt block
  (`F64` bitcast + `canon_double`, `I32` `int_to_bits`).
- Gates: crux 354, runtime 1301, jit 479, aarch64 check, corpus 83 rows
  `mismatches=0`, GC-stress sweeps 33/33 + 25/25, fmt/clippy clean.
- VM A/B (clean A2 `f8f5c583` base -> A3 candidate): navier-stokes score
  +5.0% median, 4/4 pair wins (base [6573, 6446, 6699, 6752], cand [6984,
  6919, 7129, 6954]); deterministic (`doDeterministic`) perf-stat navier
  instructions 156.98B -> 150.12B (-4.4%), cycles 37.13B -> 34.16B (-8.0%).
  Other rows' deterministic instructions: box2d -0.04%, gbemu -0.09%,
  deltablue -0.17%, raytrace +0.0015% (unchanged, 1033.27B vs 1033.28B; A3
  only touches the opt tier).
- Rejected experiment (A3b): guarding `Step::LoadContextSlot` with the typer's
  Number read guard in `lift` promoted 8 more slots on navier (per-iter
  frame_store 22 -> 0, frame_load 15 -> 0) but regressed navier score -11%
  and cycles +12%: guard count 29 -> 73, census canon 2 -> 15 per iter, IPC
  4.31 -> 3.95 despite the cold-canon fix (icache/branch misses flat).
  Reverted; revisit after A4 shrinks guard/deopt cost or with a context-load
  typing/hoisting approach that does not add a guard check per iteration.

## 2026-12-19 — A3b revisited: ContextLoad read guard + canonical loop parameters

- The A3b ContextLoad Number read guard (`lift` wrapping `Step::LoadContextSlot`
  with `guard_read_value` when `guard_reads` is on) was re-tried with a refined
  `unbox` loop-header parameter policy: a loop-header parameter stays raw
  (`Type::Float`) only when every hot instruction use is raw-friendly
  (`accepts_raw`, cold guard/deopt args); a parameter used by a boundary
  (`UpdateValue`, element key, guard prefix, call) stays a canonical
  `Type::Number` word, which arithmetic still accepts as a valid f64 operand.
  Terminator operands do not clear raw (a pure accumulator loop keeps its raw
  parameter and its back edge pays no Canon).
- Gates: crux 354, runtime 1301, jit 484, aarch64 check, corpus 83 rows
  `mismatches=0`, GC-stress sweeps 33/33 + 25/25, fmt/clippy clean.
- VM A/B (A3 `13055768` build `/root/slag-a3a2-cand` -> `/root/slag-a3c-cand`):
  navier-stokes score +2.4% median in 5 interleaved reps (base
  [7018, 7039, 6813, 6845, 7060] med 7018; cand [7250, 6838, 7185, 7250, 6838]
  med 7185; 3/5 pair wins); deterministic perf-stat instructions 150.12B ->
  146.08B (-2.7%), cycles 34.20B -> 33.67B (-1.5%). The promoted stencil now
  has frame_store 22 -> 0 and frame_load 15 -> 0 per inner iteration on site
  43; canon drops 15 -> 13 per iteration vs the raw-parameter variant (which
  had 15). box2d/gbemu/deltablue/raytrace deterministic instructions unchanged
  (within 0.07%).
- Cumulative vs clean A2 (`f8f5c583`): navier-stokes ~+7.5% median score,
  deterministic instructions 156.98B -> 146.08B (-6.9%).
- The earlier blanket ContextLoad-guard rejection (-11% on navier) was caused
  by raw loop-carried parameters paying a Canon at every boundary use; that is
  now fixed in `unbox`.

## 2026-12-24 — cache the JIT-stats env read in `lookup_info` (deferred-call path)

- `runtime::jit::lookup_info` ran `std::env::var("SLAG_JIT_STATS")` on every
  deferral consult (per interpreted call to a not-yet-compiled body) to decide
  whether to log. `perf record` on `71c8138e` put `std::env::getenv` at 1.15%
  of box2d and 1.96% of gbemu, all from `lookup_info`.
- The level is now parsed once into a `OnceLock` (`jit_stats_level` /
  `parse_jit_stats_level`); behaviour with any env value is unchanged.
- Fixed-work deferred-call loop (2M/20M calls, `SLAG_JIT_WORK=1e9
  SLAG_JIT_EAGER_MS=0`, 5 interleaved reps): instructions 4.00B -> 2.84B
  (-29.1%), median wall 1.863s -> 1.330s (-28.6%).
- Octane, 7 interleaved reps on the VM (`/root/slag-71c` -> `/root/slag-envfix`):
  gbemu median score 3383 -> 3656 (+8.1%), box2d 1304 -> 1330 (+2.0%). Host
  noisy (same-binary score spread ~9%); wall medians inconclusive.
- Gates: `cargo fmt --all -- --check`; `cargo clippy --locked --workspace
  --all-targets -- -D warnings`; `cargo test --locked --workspace` (all green).

## 2026-12-24 — warm the identity chain cell for named vector receivers

- `Vm::member_chain_get`'s map-keyed arm warmed the identity chain cell only
  when `named_version == 0`. A vector-backed receiver with named properties
  (the common class-instance shape) kept a permanently cold identity cell: the
  compiled chain probe missed on every read and paid `get_member_name`,
  because the map arm returned before `resolve_chain_cell` could record it.
  The arm now warms identity cells for those receivers too, as
  `resolve_chain_cell` already did. The record carries `generation`, which the
  compiled probe re-validates (`generation == cell.generation ||
  named_version == 0`), so any later own-property change — an own `name`
  included — invalidates it and re-resolves.
- Census (`SLAG_MEMBER_STATS=1`): gbemu `read_proto` 1.136M -> 218k
  (`proto_noident_vector` 952k -> 24k), box2d 1.98M -> 1.04M, typescript
  19.87M -> 7.64M; total member-helper reads down 45% / 12% / 38%.
- Fixed-work microbench (20M prototype-method reads on 64 vector-backed
  instances): instructions 20.12B -> 13.33B (-33.8%), median wall 0.952s ->
  0.688s (-27.8%). Fresh receiver per iteration: +0.3% instructions.
- Octane (interleaved medians): gbemu +10.8% (7 reps), +21.5% (2 reps); box2d
  mixed (-3.4% / +5.0%); typescript mixed (-2.3% / +4.3%). Host noise makes
  fixed-time rows unreliable (same-binary spread up to 20%).
- In-repo corpus (83 rows, 6 runs): `mismatches=0`; total `instructions:u`
  289.64B -> 286.66B and 286.96B -> 285.48B (-1.0% / -0.5%); per-row wall
  geomean +1.73% / +0.01% across two 3-rep sessions.
- Gates: fmt, clippy, `cargo test --workspace`; test262 language 23726,
  built-ins 23821, annexB 1086, intl402 3365 all 0 fail/hang; gc-stress
  33/33 + 25/25.

## 2026-12-24 — compiled member reads for Function receivers

- A Function receiver's own properties live on its object part, but the
  compiled member-read paths only entered the value-cell / shape probes for
  TAG_OBJECT receivers, so reads of function own properties (a namespace
  function's static constants, `fn.length`, `fn.tag`) always paid
  `get_member_name`. `SLAG_MEMBER_STATS` on box2d showed 2.93M of 5.05M helper
  reads (58%) were Function receivers.
- Both the per-step (`compiler.rs::emit_member_cell_probe`) and the optimizing
  (`opt_lower.rs` `Op::MemberGuard` / `Op::MemberRead` and its slow shape
  path) now route a Function receiver into the same value-cell / shape probe
  once `Function::props_pending` is clear; a pending function still falls to
  the helper, which materializes its boilerplate.
- Census after: box2d `non_plain_function` 2.93M -> 405k (-86%), total
  member-helper reads 5.05M -> 2.79M (-45%).
- Fixed-work function static-property loop (20M iterations): instructions
  32.03B -> 13.05B (-59.3%), cycles 5.53B -> 2.43B (-56.0%).
- Octane box2d, 9 interleaved reps: median score 1319 -> 1341 (+1.7%).
- Gates: fmt, clippy, workspace tests; test262 language 23726, built-ins
  23821, annexB 1086, intl402 3365 all 0 fail/hang; gc-stress 33/33 + 25/25;
  corpus 83/83 mismatches=0.

## 2026-12-25 — enlarge the map-keyed member cell tables

- The map-keyed member cells (`member_map_cells` for shape reads and
  `member_chain_map_cells` for the map-keyed chain arm) shared the 256-slot
  `MEMBER_CELLS` capacity with the identity tables. A program's hot
  `(map, name)` working set is a product of shapes and field names, so box2d
  thrash was systematic under every index: `map 779/col2` vs `map 780/position`
  both hashed to slot 216, and after adding a multiplicative atom mix, `map
  740/825` vs `map 1078/1347` both landed in slot 73 and `map 1107/1623` vs
  `map 1102/1478` in slot 112. Each eviction sent a compiled member read to
  `get_member_name` (`SLAG_MEMBER_STATS` own-unrec samples came in evicting
  pairs, `cellmap`/`cellname` showing the other tenant).
- Both map-keyed tables now have their own `MEMBER_MAP_CELLS = 4096` capacity
  (heap-direct boxed, like the write-side shape table): the shape probe and
  chain probes mask by `MEMBER_MAP_CELLS - 1`. The multiplicative atom mix
  stays (`MEMBER_MAP_HASH`, shared by `Vm::member_map_cell_index` and the JIT
  `member_map_cell_slot`): at 4096 slots the plain-xor index still left box2d
  `read_own_unrecorded` at 264k vs 143-158k with the mix.
- Census (`SLAG_MEMBER_STATS=1`, paired box2d runs): `read_own_unrecorded`
  0.81-0.98M -> 0.136-0.158M; total member-helper reads 1.92-2.35M ->
  1.06-1.45M; `read_proto` 0.98M -> 0.75M; `store_slot` 2.18M -> 1.73M.
- Fixed-work benches flat (instructions: `fixed20` +0.001%, `proto_fixed`
  +0.001%, `fn_fixed` +0.002%). Octane (7 interleaved reps, box2d/gbemu/
  typescript): median score +3.5% / +1.0% / +1.1%. In-repo corpus (83 rows,
  3 reps): `mismatches=[]`, wall geomean +0.25% (noise).
- Gates: fmt, clippy, workspace tests; test262 language 23726, built-ins
  23821, annexB 1086, intl402 3365 all 0 fail/hang; gc-stress 33/33 + 25/25.

## 2026-12-25 — enlarge the read-side member value cell table

- After the map-cell fix, the dominant remaining helper-read bucket was
  `read_proto`, and its split showed `proto_ident_other`: the identity chain
  cell matched (receiver id/name/generation, link0 id/generation all valid)
  yet the compiled probe still missed (gbemu 240k / 93.6% of proto misses,
  typescript 4.03M / 41.5%, raytrace 153k / 26.6%, splay 38.7k / 73.5%).
- A diagnostic at helper entry showed the found prototype link's
  `member_value_cells` entry was never empty and almost always held a
  different object's cell (`v_id=false`): the map/identity tail is fine, but
  the chain tail's value read requires the found link's value cell and the
  256-slot direct-mapped `(id ^ name)` table thrashes. Shared prototype cells
  lose collisions to fresh per-instance reads (raytrace: the slot occupant's
  `vc_id` advanced every sample as fresh objects were allocated).
- `member_value_cells` now has its own `MEMBER_VALUE_CELLS = 1024` capacity
  (boxed heap-direct on AgentRoots), and `Vm::member_value_cell_index` / JIT
  `member_value_cell_slot` are the single index source for every fill and
  probe (the 256-slot `member_cells` / `member_proto_cells` slot caches keep
  `Vm::member_cell_index`). The index stays the cheap two-instruction
  `(id ^ name) & (MEMBER_VALUE_CELLS - 1)`: a high-bit multiply mix of id and
  name fixed more thrash but cost +1.2% instructions on the fixed-work
  benches (`fixed20` 9.66B -> 9.76B), and a one-multiply low-bit mix worsened
  raytrace own-unrec (143k -> 499k).
- Considered 4096 slots: it cut gbemu's helper reads further (24.5k vs 45k)
  but the 98KB footprint measured no better on typescript (5.02M vs 6.48M
  helpers; score +6.0% vs +6.5%) and worse on cache-bound box2d/raytrace
  score medians (-5.9% / -7.7% vs +2.7% / -2.1%). Kept 1024.
- Census (`SLAG_MEMBER_STATS=1`): gbemu helper reads 256,646 -> 44,797
  (`proto_ident_other` 240,272 -> 18,475); typescript 9,704,510 -> 6,481,347
  (`proto_ident_other` 4,029,439 -> 1,539,538); raytrace 576,164 -> 204,177
  (`proto_ident_other` 153,301 -> 64,576); regexp 180,306 -> 179,170.
- Fixed-work instructions: `fresh_fixed` -0.17%, `fixed20` +0.21%,
  `proto_fixed` +0.15%, `fn_fixed` +0.15% (~+1 instruction per iteration).
- Octane (interleaved; 5 reps, typescript 3, host noisy): score medians
  box2d +2.7%, gbemu +0.7%, typescript +6.5% (wall -6.1%), raytrace -2.1%
  (within same-binary spread). In-repo corpus (83 rows): `mismatches=[]` in
  both opt and register tiers; total instructions flat (287.8B ->
  286.6-289.4B over 3 reps).
- Gates: fmt, clippy, workspace tests; test262 language 23726, built-ins
  23821, annexB 1086, intl402 3365 all 0 fail/hang; gc-stress 33/33 + 25/25.

## 2026-12-25 — explored and rejected: compiling the map-keyed chain arm for vector receivers

- After the value-cell fix, `proto_noident_vector` was the largest remaining proto-miss bucket (typescript 3.59M, regexp 143k, raytrace 46k, gbemu 24k). A diagnostic showed the receivers: typescript/raytrace/gbemu are Ordinary vector-backed objects whose vector length equals `named_version` and the map's descriptor count (`map_has=false`, `own_has=false`); regexp's are Ordinary vec=1 with an empty map (`mcount=0`, the key is genuinely vector-only) plus 33k generation-stale arrays; a few dense arrays appear in every row.
- The compiled map-keyed arm served only `props_deferred` receivers and dense arrays because a vector receiver could hold a vector-only own `name`. That is reachable: `define_fresh` leaves a key vector-only on a misaligned append, and `sync_map_after_define` transitions a fresh define only for all-true w/e/c attrs (`Object.defineProperty` with restricted attrs stays vector-only); exotic kinds also share canonical maps, so a plain `vector_len == descriptor_count` check would admit Proxy/String/Arguments receivers.
- Prototype: added `JsObject::own_named_described: Cell<bool>` (true for Ordinary only; cleared when `define_fresh` appends a fieldless key or `validate_and_apply` leaves a fresh key undescribed), checked it in the map-gate `own_free` of both chain probes (`compiler.rs`, `opt_lower.rs`), and kept the flag false on every exotic constructor. `JsObject` grew 296 -> 304 B (still arena class 320: 304 + 16 header); `Function::_pad` shrank 24 -> 16 to keep its 488 B layout.
- With the gate alone: typescript helper reads 6.48M -> 4.21M (`proto_noident_vector` 3.59M -> 1.39M; `proto_ident_other` rose to 2.07M as receivers now warmed only the map path), raytrace `proto_noident_vector` 46k -> 14k, regexp and gbemu unchanged. But `proto_fixed` (20M repeated reads over 64 pooled receivers) regressed +6.4% instructions: the inline map arm serves the read without warming the identity chain cell, so every later read pays the longer map path (~42 instructions/read).
- Adding a compiled identity-cell warm (copy the matched `MemberChainCell` from the map cell into the identity slot) restored `proto_fixed` (+0.15%) and gave `fresh_fixed` -3.2% instructions, `fixed20`/`fn_fixed` flat.
- Octane (interleaved): without warm, typescript -0.9% score; with warm, typescript -2.8% score and +2.8% wall (3 reps), box2d -0.3%, gbemu +0.2%, raytrace +4.3%. Corpus total instructions flat (291.2B -> 290.9B median of 3); corpus mismatches=[] in both tiers. The eliminated helper calls were mostly cheap `member_chain_get` map-arm hits, so the inline arm plus warm cost did not pay on real rows. Reverted; the `own_named_described` invariant and warm copy are not landed.

## 2026-12-25 — sorted map descriptor index and open-addressed small-map lookup

- Fresh typescript profile put the property machinery near 13% self (`SmallProps::push` 1.49%, `get_member_name` 1.47%, `Map::find` 1.34%, `ordinary_property_lookup` 0.97%, define/store helpers ~4%). Lookups on shapes past 8 descriptors went through a lazily allocated `HashMap<AtomId, usize>` per map (`Map::descriptor_index`), and the inline 32-slot hint table only recorded the first key per slot for maps up to 8 descriptors.
- `Map::find_atom` now uses open addressing (linear probing) over the 32-slot inline table for maps with up to `SMALL_MAP_HASH_LIMIT` = 16 descriptors (load factor <= 0.5, so a miss terminates at an empty slot; duplicate adds keep the first ordinal reachable first). The lazy large-map index is now a boxed sorted `(atom, u32)` slice searched with binary search, with duplicate keys keeping their lowest ordinal. `Map` keeps its 288-byte payload and `MAP_ID_OFFSET` (216) by boxing the sorted slice behind a thin `Box<DescriptorIndex>` wrapper; new test `sorted_index_keeps_the_first_ordinal_of_a_duplicate`.
- The small-index change alone (`slag-map16`) was flat on the corpus (290.05B -> 290.56B total instructions, median of 3) and one noisy typescript run; the sorted large-map index (`slag-map16s`) is the win.
- In-repo corpus (83 rows, 3 interleaved reps): wall geomean -1.12% (faster), `mismatches=[]` in both opt and register tiers; total instructions flat (289.06B -> 289.87B median, noise).
- Octane typescript (3 interleaved reps): median wall 39.67s -> 38.70s (-2.4%), median score 3286 -> 3365 (+2.4%); all three reps were faster.
- Gates: fmt, clippy, workspace tests; test262 language 23726, built-ins 23821, annexB 1086, intl402 3365 all 0 fail/hang; gc-stress 33/33 + 25/25.

## 2026-12-25 — explored and rejected: raw-copy SmallProps::push

- `SmallProps::push` showed 1.49% self in the typescript profile: at `INLINE_PROPS` it cloned every inline `PropEntry` into the fresh slot box, and the growth path cloned the spilled vector into a new box. Two variants replaced the per-entry `clone` with a `copy_nonoverlapping` of the `PropEntry` prefix (plain data, no drop glue) plus a `PropSlots::set_len`: an `#[inline]` fast path calling a cold `push_spilled` (`slag-pushfast`), and plain `push` with a shared `copy_entries` helper (`slag-pushfast2`).
- Octane typescript (3 interleaved reps, 3-way rotation of `slag-map16s`, `slag-pushfast`, `slag-pushfast2`): median scores 3333 / 3325 / 3342, median walls 39.03 / 39.18 / 38.95 s — all within the same-binary spread. The earlier 3-rep run that showed wall -2.6% for the inline variant did not reproduce; the base's spread covers it.
- In-repo corpus (`--corpus tools/corpus/workloads`, `perf stat -e instructions:u`, 3 interleaved reps): total instructions 289.70G / 290.17G / 290.90G (+0.16% / +0.41%), wall flat (15.9s each). No win.
- Reverted; the `SmallProps::push` self time is not the clone loop.

## 2026-12-25 — background Cranelift compilation for the per-step tier (plan Phase 4b)

- `SLAG_JIT_COMPILE_MS` on the current binary summed 8.7 s over 374 bodies on typescript (~39 s wall), 2.0 s on box2d, 1.6 s on gbemu, 1.7 s on zlib, 1.7 s on mandreel and 0.34 s on deltablue: Cranelift's own pipeline (`ctx.compile`), all on the main thread. A blanket work-threshold raise (`SLAG_JIT_WORK_PER_STEP=65536`) was measured and rejected: typescript -6.1% cycles / wall -5.8% and box2d -18% cycles, but mandreel +37.7% cycles / +35.8% wall (its emscripten bodies must compile early), and corpus total instructions +0.7%.
- Background compilation overlaps the Cranelift pipeline with interpretation instead of delaying it. `JitEngine::compile_attempt` stops after lowering a per-step body to CLIF (`LoweredBody`) when the cache allows deferral; `compiler::compile_lowered` runs `ctx.compile` on a worker (`SLAG_JIT_WORKERS`, default 2 in release) and returns the code bytes and user stack maps; `materialize` builds the `ExecutableCode` on the main thread. `JitCache::lookup_inner` polls a pending compile, returns `JIT_LOOKUP_DEFERRED` while the worker is busy, and installs the entry when it answers. `lookup_info` passes `defer = !eager && !(is_script && has_loop)` and leaves the body interpreted while deferred (`CompiledBody::jit_deferred` keeps the `jit-compile` diagnostic logged once, not every poll). The optimizing tier and `JIT_DUMP_CLIF` runs stay synchronous; debug/test builds default the worker count to 0 (`SLAG_JIT_ASYNC=0` is the same-binary seam).
- Same binary, Octane, interleaved default vs `SLAG_JIT_ASYNC=0` (15-row sweep, 1 rep; typescript 2 reps both orders): typescript wall 39.71/39.22 s -> 33.46/32.75 s (-16.4%), score 3278/3320 -> 3908/3993 (+19.5%); box2d 4.35 -> 3.54 s (-18.4%), score +47.5%; pdfjs 3.31 -> 3.00 s (-9.3%), score +17.3%; mandreel 14.55 -> 13.30 s (-8.6%), score +46.5%; gbemu 3.68 -> 3.50 s (-5.0%), score +60.0%; earley-boyer 14.48 -> 14.10 s (-2.6%); zlib 65.53 -> 64.87 s (-1.0%); richards/deltablue/crypto/raytrace/regexp/splay/navier-stokes/code-load within noise (splay wall +4.4%, score +3.7%). The final-binary confirmation run (typescript 2 reps, the rest 1) was stronger on the thread-sensitive rows: box2d wall -38.4% / score +33.3%, gbemu -28.1% / +18.1%, typescript -15.5% / +18.9%, pdfjs -9.0% / +12.9%, mandreel -6.4% / +35.5% — the spread between runs is worker scheduling on the busy VM.
- In-repo corpus (83 rows, `SLAG_OPT=1`): `mismatches=0`; wall flat (+0.32% geomean; most rows never reach the tier-up threshold).
- New jit tests: `cache_defers_a_body_to_a_worker_and_installs_the_result`, `cache_lookup_without_defer_compiles_synchronously`; `cargo test -p jit` 488 passed.
- Gates: fmt, clippy, `cargo test --locked --workspace`; test262 language 23726, built-ins 23821, annexB 1086, intl402 3365 all 0 fail/hang; gc-stress 33/33 + 25/25.

## 2026-12-25 — mapped arguments bindings directly on the object

- A mapped `arguments` object used to hold its own internal `parameter_map` JsObject plus one getter/setter `Function` closure per aliased formal, and every read/write of an aliased index went through the accessor. `ArgumentsSlots` now carries `bindings: Vec<ArgumentBinding>` (`index: u32`, `name: JsString` in ascending index order; empty when nothing maps) and `env: Option<GcAny>`; the runtime installs `MappedBindingGet`/`MappedBindingSet` hooks once in `function::ensure_ecma_hook` and the exotic [[Get]]/[[Set]] arms call them directly, reading and writing the parameter environment by binding name. No internal map object, no per-formal getter/setter closures, and no `Vec<JsString>` formal allocation on creation (`create_mapped_arguments_object_atoms` takes `&[AtomId]`).
- The bindings are installed into the slots only after the object-level `fresh_arguments_data_define` defines (index/length/callee), so that define's "unmapped key" invariant holds during creation. `delete` on an aliased index detaches the binding (it no longer aliases the formal); defining a non-writable value snapshot or an accessor detaches it too; defining a value writes it through the binding.
- Snapshot `FORMAT_VERSION` bumped 1 -> 2: a mapped `Arguments` record now writes the binding count and per binding `(u32 index, name units)` instead of formal names. Old v1 snapshots fail the version check as intended.
- In-repo corpus (83 rows, `SLAG_OPT=1`, interleaved 2 reps): `mismatches=[]`, total instructions -0.60% (289.06G -> 287.33G), wall geomean -1.75%.
- Octane (`perf stat` instructions/cycles + wall/score, interleaved): typescript inst -3.86%, cycles -8.61%, wall -9.67% (33.01 -> 29.82 s), score +11.06% (3935/3994 -> 4434/4372), consistent both reps; box2d inst -0.16%, cycles -1.96%, wall -1.33%, score +1.89%; mandreel inst -0.12%, cycles -1.45%, wall -1.11%, score -1.43% (noise); raytrace inst +4.37% (noisy counter; reps 47.23/45.56/44.72 vs 43.65/43.65/46.14), wall -1.10%, score -0.10%; pdfjs and earley-boyer flat.
- gbemu is bimodal: the same binary's instructions flip between ~49.5G and ~54.1G (wall 3.05-3.6 s). Follow-up (3 reps each, default / `SLAG_JIT_EAGER_MS=0` / `SLAG_JIT_ASYNC=0`) gave medians default 54.07G vs 54.08G (walls 3.56 vs 3.60), no-eager 50.25 vs 50.25, async-off 47.95 vs 52.77 — pre-existing tier-up/eager/async timing nondeterminism, not attributable to this change.
- A mapped-args sanity script (aliasing both ways, descriptor is data, delete detaches, duplicate formals last-wins, defineProperty non-writable snapshot) passes rc=0.
- Gates: fmt, clippy, `cargo test --locked --workspace`; test262 language 23726, built-ins 23821, annexB 1086, intl402 3365 all 0 fail/hang; gc-stress 33/33 + 25/25.

## 2026-12-25 — Phase 5 baseline: the certified-lane frame build at HEAD

- `core-runtime.md` phase 5 (call lanes) baseline at HEAD `bd10e224` (`/root/slag-mapped`, the mapped-args binary, VM `root@donoteat.nl`). `SLAG_LANE_STATS=1 --test262-object --test262-agent` on each Octane row, one run per process. `frame_build_pct_of_exec` is a same-process TSC ratio over the window from the first certified call, so it is far steadier than wall scores. `pre_cyc` is the sampled mean per-call pre-entry frame build; `phase_restore` is the sampled post-call restore; the combined total is derived as `frame_build_pct_of_exec * (1 + phase_restore / pre_cyc)` (same calls, same timebase). **Correction (see the rejected-experiment entry below): each `lane_stats::lap` adds ~20-25 cycles of `rdtsc` + atomic-RMW overhead that is counted in the next lap's delta, so the six pre-entry laps inflate `pre_cyc` by ~120-130 cycles/call; the real lane shares are roughly half the table's and the table is the raw instrumented reading.**

| row | lane calls | pre_cyc | restore | frame build % | + restore (derived) |
|---|---:|---:|---:|---:|---:|
| richards | 13,796,964 | 237.7 | 59.0 | 62.68 | 78.24 |
| deltablue | 9,933,784 | 250.7 | 75.0 | 47.73 | 62.01 |
| raytrace | 6,150,125 | 364.1 | 92.7 | 21.14 | 26.52 |
| typescript | 31,079,497 | 396.0 | 96.6 | 16.37 | 20.36 |
| gbemu | 3,413,344 | 338.3 | 82.8 | 15.36 | 19.12 |
| earley-boyer | 10,002,896 | 457.7 | 112.1 | 12.36 | 15.39 |
| box2d | 1,996,284 | 397.5 | 93.8 | 8.74 | 10.80 |
| pdfjs | 1,132,817 | 398.4 | 86.1 | 7.58 | 9.22 |
| crypto | 1,597,558 | 387.9 | 101.4 | 4.69 | 5.92 |
| mandreel | 1,596,350 | 423.1 | 122.9 | 2.18 | 2.81 |
| splay | 293,397 | 434.7 | 121.1 | 1.79 | 2.29 |
| zlib | 4,370,101 | 479.7 | 119.8 | 1.25 | 1.56 |
| regexp | 1,217,906 | 476.4 | 112.9 | 0.63 | 0.78 |
| navier-stokes | 3,904 | 0.0 | 0.0 | 0.00 | 0.00 |
| code-load | 423 | 0.0 | 0.0 | 0.00 | 0.00 |

- navier-stokes and code-load count lane attempts but reach no frame build (`note_pre` is only called just before `entry`, so the attempts fall back earlier).
- Deltablue per-phase (cycles/call, same run): lookup 33.5, this 30.1, scratch 33.7, resize 40.8, fill 28.2, ctx 62.0 (pre 250.7; ~22 unaccounted between laps), restore 75.0. Richards: pre 237.7, restore 59.0.
- This is the plan's phase-5 referee (`deltablue call-lane 24.2% -> <=10%` at the 2026-12-18 baseline): the perf self-time undercounts because the frame build's helpers are attributed to their own symbols, while the TSC ratio is the inclusive lane window. Compared with the 2026-12-18 scoreboard (deltablue 43.5%, earley-boyer 16.1%, raytrace 14.7%, box2d 6.0%, gbemu 1.6%, regexp 0.6%) the lane share has not moved; some rows read higher now because the rest of the run got faster (background compile, member/map fast paths) while the per-call lane cost is unchanged.
- Runner-up (same session, `SLAG_MEMBER_STATS=1`): the member store side. box2d `store_slot` 1,958,281 (55.81% of member ops; reads 3,509,129), gbemu 17,759,090 (reads 43,943; `store_unrecorded` 311,324), splay 1,773,541 (reads 172,498). The read-side fast paths landed; the store side is still the hot member helper.

### Slice 2 scope: callee-prologue frame build for the certified lane

The plan's phase 5 wants direct native call sequences with a fixed frame layout. The first slice moves the per-call frame construction out of `certified_lane_inline` and into the callee's own compiled prologue, where the frame descriptor is a compile-time constant of the body:

- The per-step entry gains a small lane prologue in `crates/jit/src/compiler.rs`. When new `JitCallContext` lane fields are set (`lane_args`, `lane_argc`, `lane_this`, `lane_base`), it carves and fills the frame from the body's static `ScopeInfo` (`arity`, `this_slot`, TDZ mask, `frame_size`, `stack_usage + JIT_STACK_SLACK + JIT_INLINE_HEADROOM`), writes the frame slots (params from args or `Undefined`, TDZ `uninitialized`, bound `this`) and the `Undefined` tail, sets `vm.stack.len`, and falls through to the body with the computed `frame_ptr`/`stack_ptr`.
- `certified_lane_inline` keeps the capacity check before `entry` (so a refusal stays a clean fallback), the sloppy-primitive `this` refusal, and the existing lookup/scratch/ctx/restore; it sets the lane fields on the nested ctx before the call. `PH_THIS` (30.1), `PH_RESIZE` (40.8, minus the check) and `PH_FILL` (28.2) move to the prologue. `CertifiedInlineInfo` gains a `lane_prologue` flag (set when the body compiled to the per-step tier with the prologue); opt-tier callees keep the Rust fill. New exports needed: `VM_STACK_PTR_OFFSET`, `VM_STACK_CAP_OFFSET` (the stack-length offset and the slack constants already exist). The entry stays `entry(frame_ptr, stack_ptr, ctx)` (the prologue recomputes both), so leaf/self/funnel callers are unaffected: the lane flag is one load + branch at entry.
- Traps to keep: the `Undefined` fill of the working tail is the GC write barrier for the traced `vm.stack` segment (no high-water watermark; the 2026-12-05 attempt was unsound); the fill must mirror `setup_certified_frame` (TDZ slots `uninitialized`, missing params `Undefined`, `this` slot from `OrdinaryCallBindThis`); `nested_frame`/`call_args` install before `entry` and unwind on error; `save_scratch`/`restore_scratch` stay save-and-reset; the cached verdict identity is `callee_id` + `body_site`.
- Referees: deltablue/richards `SLAG_LANE_STATS` `phase_fill`, `phase_resize`, `phase_this`, `pre_cyc`, `frame_build_pct_of_exec` and wall/score; control rows navier-stokes/box2d/gbemu; corpus `mismatches=0`. Expected ceiling: the moved phases are 99.1 of 325.7 cycles/call on deltablue before any gain from straight-line emission; the stores remain, so the measurement decides how much loop/branch overhead removal is worth.
- Remaining lane phases are follow-up slices: lookup 33.5 (emit record validation / `callee_id` + `body_site` check), ctx 62.0 (nested context size/delta; the ~30 invariant fields are read at fixed offsets by generated code, so a parent-pointer scheme would cost every access), scratch 33.7 + restore 75.0 (what the gate actually needs saved/reset). The callee-prologue shape is the prerequisite for moving those into emitted code too.

## 2026-12-25 — explored and rejected: callee-prologue frame build (and the `lane_stats` instrumentation correction)

- Implemented slice 2 (the callee-prologue frame build) as scoped above: `JitCallContext` lane fields (`lane_args`/`lane_argc`/`lane_this`/`lane_base`), `JitCompiledInfo::lane_prologue` / `CertifiedInlineInfo::lane_prologue`, `VM_STACK_PTR_OFFSET`/`VM_STACK_CAP_OFFSET`, a per-step entry prologue that clears `lane_args` and builds/fills the frame + working tail from the body's static `ScopeInfo`, and `certified_lane_inline` skipping its Rust fill when the flag is set. Six new jit tests (direct prologue fill, `this` overlap, nested re-entry, installed-JIT differentials for TDZ/var/this/sloppy-nullish/nested call); `cargo test --locked --workspace` 56 suites green; `cargo clippy --workspace --all-targets -D warnings` clean; corpus 83 rows five modes `mismatches=0`.
- Result: no win. Deltablue (5 interleaved `perf stat cycles:u` reps, `/root/slag-mapped` vs the prologue build): baseline median 9065M (range 9039-9099M) vs prologue median 9101M (9075-9224M) with the tail-fill loop, and median 9054M (8846-9139M) after unrolling the tail fill for tails <= 64 slots — flat after the unroll, with a small per-lap loop-branch regression before it. Instructions dropped ~2-5% on deltablue (29.8/30.1/29.2B -> 29.5/27.9/27.1B with the loop; the unrolled build was not instruction-counted) but IPC fell (3.22-3.36 -> 2.97-3.26), so cycles did not improve. raytrace cycles were ~1% lower in both paired reps (18.12/18.17B -> 17.95/17.93B); box2d/gbemu/pdfjs were too noisy on the busy VM to read (same-binary spread 17-22B on box2d). Reverted; not landed.
- Why: the Rust fill is already cheap and vectorized (the whole frame build is ~50 cycles/call real), so re-emitting the same stores in CLIF only trades instructions for stalls; the `lane_args` entry branch and the tail loop do not pay. The structural idea (callee-owned frame) is sound but has no measurable headroom here.
- **`lane_stats` instrumentation correction (applies to the baseline above):** each `lane_stats::lap` does an `rdtsc` plus an atomic `fetch_add`, and the next lap's delta includes that cost; with six pre-entry laps that is ~120-130 cycles/call of instrumentation inside `pre_cyc`. The instrumented deltablue `pre_cyc` is ~273 (two mapped runs 267.8/279.0) but the real pre-entry work is ~143 cycles/call, so `frame_build_pct_of_exec` is ~2x the real share. Corrected real shares (of the TSC window): deltablue pre ~25% + restore ~11% = ~36% (not 62%), richards pre ~28% + restore ~16% = ~44% (not 78%); the 2026-12-18 perf self-time referee (deltablue call lanes 24.2%) is the consistent number. Real per-phase costs on deltablue (subtract ~22 per lap from the instrumented numbers): restore ~63 (largest, no lap overhead inside), ctx ~45, lookup ~20-25, resize ~20-22, scratch ~13-17, this ~8-10, fill ~6-8.
- Next: the remaining lane work is the restore (~63), ctx copy (~45), lookup (~25) and scratch (~15) — the frame fill is not the lever. The member-store runner-up (box2d `store_slot` 1.96M, gbemu 17.76M, splay 1.77M) is untouched.

## 2026-12-25 — member-store helper: pinned vector write for every mapped key + shape-cell warm

- The `SLAG_MEMBER_STATS` census gained `store_slot` sub-buckets (`store_slot_deferred`, `store_slot_vector`, `store_slot_pinned`, `store_slot_vector_write`, `store_slot_fallback`, `store_slot_ord_high`, `store_slot_value_heap`, `store_slot_non_object`) so the helper's decline reasons are measured rather than guessed. Census before the change (`c4d8e17c` + census, VM): box2d `store_slot` 2.16M (vector 2.13M, pinned 714k, vector_write 1.45M, ord_high 732k, deferred 29k); gbemu 17.76M (pinned 14.84M, vector_write 2.92M, ord_high 16.37M, deferred 2); splay 1.77M (deferred 1.60M, vector_write 1.77M, ord_high 0); typescript 35.30M (pinned 13.78M, vector_write 21.5M, ord_high 15.52M, deferred 3.16M); `store_slot_fallback` 0 everywhere (every helper store wrote). Profiles (release, `perf record` self-time): gbemu `set_member_slot` 1.97% + `write_data_property_slot` 1.44% + `PropsMut::drop` 0.53% + `Map::find` 1.09% + hashbrown `PropertyKey` 0.49% + `write_data_property` 0.45% (~6% total); box2d store ~1.3%; splay ~1.5%; typescript ~1.6-2.5%.
- `store_pinned_vector_slot` required `cell.slot >= INLINE_FIELDS`, so map-described keys below the boundary took `write_data_property`'s vector scan + `map_set`'s descriptor scan; and the scan fallback never recorded the `(map id, name)` shape cell, so a store-only shape kept missing the pinned probe. Now the pinned path serves every mapped key (the existing `write_data_property_slot` checks are the backstop: a shifted vector fails `stored != key` and falls to the scan; non-writable/non-Ordinary declines as before; `deferred_field_write` handles a deferred receiver; the `pinned_field` branch mirrors `in_fields[slot]` after the map-id re-check), and `set_member_slot` records the shape cell after the scan fallback when the map describes the key (`clean: 0`, `writable: 1`, slot/count/proto — mirroring the interpreter's `warm_store_record`). `Vm::member_map_proto` became `pub(crate)`.
- Census after: box2d `store_slot` 2.16M -> 1.37M (-37%; vector_write 1.45M -> 40k, pinned 714k -> 1.33M); gbemu vector_write 2.92M -> 47 (pinned 18.03M, `store_unrecorded` 311k -> 44k); typescript vector_write 21.5M -> 22k (pinned 38.17M, `store_unrecorded` 2.32M -> 129k); splay unchanged in work (deferred path; pinned label now counts it).
- VM A/B (`/root/slag-storestats` = census only vs `/root/slag-storepin`, interleaved `perf stat -e cycles:u,instructions:u`): gbemu instructions 49.76-49.77B -> 49.12-49.17B (-1.3%), cycles median 16.85B -> 16.60B (noisy, -1.5%); typescript instructions 278.47-278.51B -> 274.99-275.05B (-1.26%), cycles 157.3B -> 154.4B median (noisy); box2d instructions 49.51B -> 49.35B (-0.3%), cycles flat; splay instructions -0.03%, cycles flat; raytrace within the bimodal same-binary spread. gbemu profile after: `Map::find` 1.09% -> 0.08%, hashbrown `PropertyKey` get 0.49% -> 0.06%, `write_data_property` out of the top; `set_member_slot` 2.49%, `write_data_property_slot` 1.71%, `PropsMut::drop` 0.80% (the pinned path now carries every store).
- Five new runtime tests (`pinned_store_serves_map_described_inline_fields`, `pinned_store_declines_a_shifted_vector_to_the_scan_fallback`, `member_store_slot_updates_a_deferred_object_field`, `member_store_slot_warms_the_shape_cell_after_the_scan_fallback`, `member_store_slot_declines_a_non_writable_mapped_key`); the two new-behaviour tests fail when the gate/warm are reverted.
- Gates: fmt, clippy `-D warnings`, `cargo test --locked --workspace` (56 suites); corpus 83 rows five modes `mismatches=0`; test262 language 23726, built-ins 23821, annexB 1086, intl402 3365 all 0 fail/hang; gc-stress 33/33 + 25/25.
- Remaining store cost on gbemu (~5.4% self) is the helper call + `write_data_property_slot` + `PropsMut::drop` (~0.8%), not the scan. Cutting further needs an inline vector store in machine code, which needs a machine-addressable property-vector layout (the vector is a `RefCell<SmallProps>` over a sometimes-inline, non-repr(C) `PropEntry`; compiled >cap reads were measured ~30% slower on that layout).

## 2026-12-25 — certified-lane scratch: in-place save and borrowed restore

- Root cause (prof annotate, release build, deltablue): the lane returned the 120-byte `VmScratch` by value from `Vm::save_scratch` (sret temp at `0x108(%rsp)`) and then merged it into the local (`scratch = if control_free { ... } else { ... }`), copying the whole struct with wide loads over the mixed-width byte/word stores — 65.63% of `certified_lane_inline`'s self samples sat on that one copy store (`mov %rax,0x350(%rsp)`); `Vm::restore_scratch` took the struct by value, so the outgoing-arg copy produced a second store-forwarding stall (93.3% of `restore_scratch`'s samples on the `movups` pair). The same aggregate copy existed at the five interpreter nested-run sites (`save_scratch` + `mark_env_swapped` / `save_scratch_full`).
- Change: `Vm::save_scratch_init(&mut self, out: &mut MaybeUninit<VmScratch>, full: bool, env_swapped: bool)` builds the struct with `MaybeUninit::write` directly into the caller's slot (one storage slot, no sret temp, no phi copy) and folds `save_scratch_full`'s `control_saved` flip into the literal (`control_saved = full || has_control_state()`, one `save_control_state()` call after the resets — identical semantics); `Vm::restore_scratch` takes `&VmScratch`. `mark_env_swapped` is gone (the `env_swapped` parameter sets the field). All nine call sites use an uninitialised `MaybeUninit` local filled in place; `restore_scratch` reads it by reference. Files: `crates/runtime/src/ir/vm.rs`, `crates/runtime/src/jit.rs` (`self_call_inline`, `certified_lane_inline`), `crates/runtime/src/ir/tests.rs` (two tests), doc references in `crates/runtime/src/ir/bytecode.rs`.
- Profile after (release, deltablue): `certified_lane_inline::<false>` 15.70% -> 13.01% self, top instruction 65.63% -> 4.33% (the stall is gone; the lane's remaining time is the frame fill / resize / ctx build), `restore_scratch` 1.93% -> 1.41%, `save_scratch_init` 1.83% vs `save_scratch` 1.12% (the out-of-line init already includes the resets).
- VM scores (printed Octane score, the valid per-iteration referee — see below; interleaved cand/base pairs, order alternated, median):

  | row | base median | cand median | delta | pairs |
  |---|---:|---:|---:|---:|
  | deltablue | 799 | 849 | +6.3% | 7/7 |
  | raytrace | 880 | 938 | +6.6% | 9/9 |
  | earley-boyer | 711 | 730 | +2.7% | 3/5 |
  | gbemu | 3698 | 3745 | +1.3% | 3/5 |
  | richards | 831 | 842 | +1.3% | 3/7 |
  | box2d | 1376 | 1393 | +1.2% | 4/7 |
  | typescript | 3575 | 3556 | -0.5% | 2/4 |

  Base binary `/root/slag-storepin` (`aeb57fbe`), candidate `/root/slag-scratch` (this change), same session, VM `root@donoteat.nl`.
- **Metric trap (applies to the recent `perf stat` A/Bs):** these Octane row files run `BenchmarkSuite.RunSingleBenchmark` with `doDeterministic = undefined`; `Measure` loops `for (var i = 0; elapsed < 1000; i++)`. A run therefore executes a *variable* iteration count (the workload is time-boxed), so `perf stat cycles:u` over a row is just core frequency x ~1 s — it cannot show a speedup (it read ~9.0B cycles for both a +6% candidate and its control), and `instructions:u` is IPC x cycles, not per-iteration work. Use the printed score (reference / mean usec per iteration) or set `BenchmarkSuite.config.doDeterministic = true` (then `deterministicIterations` fixes the count and counters are comparable). The 2026-12-25 "explored and rejected: callee-prologue frame build" result was decided on `cycles:u` (flat by construction) and a falling `IPC` (which is just the instruction drop); its instruction delta (-2-5%) was a real per-iteration reduction, so that rejection is not established and the slice should be re-tested with scores.
- Gates: `cargo fmt --all -- --check`, `cargo clippy --locked --workspace --all-targets -- -D warnings`, `cargo test --locked --workspace` (56 suites; runtime 1315, jit 488), corpus 83 rows five modes `mismatches=0`, test262 language 23726 / annexB 1086 / intl402 3365 / built-ins 23821 all pass 0 fail, gc-stress 33/33 + 25/25.

## 2026-12-25 — re-tested and rejected: callee-prologue frame build (deterministic referee)

- Re-implemented the slice-2 design from its written scope: `JitCallContext::lane_args/lane_argc/lane_this/lane_base`, `VM_STACK_PTR_OFFSET`, a per-step entry prologue that branches on `lane_args` and builds/fills the frame + working tail from the body's static `ScopeInfo` (params, missing params, TDZ, `this` override, `Undefined` tail unrolled to 64 slots, `vm.stack.len`, clears `lane_args`), a `lane_prologue` flag plumbed through `JitCompiledInfo`/`CertifiedInlineInfo`/`LoweredBody`/`RawCompiled`/`CompileJob`/`assemble`, and `certified_lane_inline` skipping the Rust fill/`set_len` when set. Five new jit tests (prologue fill, `this` override + wide tail loop, `lane_args` cleared so re-entry takes the normal path, installed-JIT nested-call differential, opt-tier fallback to the Rust fill); `cargo test -p jit` 493 pass, runtime `jit::` 23, `ir::` 86; fmt/clippy clean. Not committed (reverted).
- Because the time-boxed row scores drift 5-8% on the busy VM, the A/B used deterministic copies of the rows in `/tmp/det` (copies of `/root/zoo/bench/*.js` with `BenchmarkSuite.config.doDeterministic = true` — or the richards `new Benchmark(..., true, true, N, ...)` — and reduced `deterministicIterations`: deltablue 500, raytrace 60, richards 2000, earley-boyer Earley 300 + Boyer 40), so `perf stat -e cycles:u,instructions:u` is valid. Instructions are stable to <0.1% run to run; cycles still vary ~3-5% within one binary.
- Result (`/root/slag-scratch` = `aa562c7f` vs `/root/slag-prologue`, interleaved pairs):
  - deltablue: instructions 130.51B -> 129.51B (-0.77%); cycles median 38.89B -> 38.94B (+0.1%, 3/5 pairs) — flat.
  - richards: instructions 240.49B -> 238.45B (-0.85%); cycles 67.12B -> 70.04B (+4.3%, 3/3 pairs) — worse.
  - earley-boyer: instructions 477.06B -> 476.79B (-0.05%); cycles 175.8B -> 183.4B and 176.2B -> 178.7B — worse.
  - raytrace: instructions 103.668B -> 103.672B (unchanged; its lane callees are mostly opt-tier, which keeps the Rust fill); cycles too noisy to read.
  - Time-boxed score runs were mixed and noisy (deltablue batch 1 5/7 pairs +4.7% median, batch 2 4/9 -0.6%; raytrace 5/7 +3.2%; richards 2/7 -4.5%; earley-boyer 1/7 -1.9%).
- Verdict: revert. The prologue removes ~0.8% of instructions but lowers IPC enough that cycles are flat (deltablue) or worse (richards/earley-boyer): the CLIF fill writes the frame/tail as unvectorised 8-byte stores and adds the lane branch + per-arg selects at every certified entry, while the Rust fill was vectorised (`movups`) and already cheap. The earlier "re-test with scores" note is resolved: the rejection stands, now on a valid deterministic referee.

## 2026-12-25 — Phase 6a/6b: interpreter numeric hot path (canonical index check + update_value fast path)

- Profile at HEAD `f918cd75` (`--jitless`, release, 1s rows): navier-stokes `run_inner_inner` 38.0%, `cold_misc` 8.3%, `update_value` 6.8%, `intern` 6.3%, `get_member_computed` 5.4%, `trunc` 4.5%, `array_element_get` 3.8%, `lookup` 3.6%; gbemu `run_inner_inner` 34.3%, `get_member_name` 7.0%, `cold_misc` 3.2%, `update_value` 2.2%; box2d `run_inner_inner` 39.4%, `get_member_name` 10.3%, `member_cell_get` 5.75%.
- 6a: the canonical array-index guard `number.fract() == 0.0 && (0.0..4294967295.0).contains(&number)` lowers to a libm `trunc` call on baseline x86-64 (`trunc` 4.5% self on navier-stokes jitless). Added `crux::convert::canonical_index(f64) -> Option<u64>` (`(0.0..4294967295.0).contains(&number) && (number as i64 as f64) == number`) and routed `context::to_property_key`, `crux::convert::to_property_key`, `Vm::{get_member_computed, assign_computed_plain, compound_member_computed, update_member_computed}` and `jit::fast_array_element_write` through it; new `canonical_index_values` crux test.
- 6b: `update_value` checks `old.as_number()` first (Number +-1 fast path) before the generic `to_numeric`; the inlined generic match was most of its 6.8% self.
- Deterministic jitless A/B (copies in `/tmp/det` with the per-benchmark deterministic flag set and reduced counts: navier 12 iters, gbemu 4, box2d 10; `perf stat -e cycles:u,instructions:u`, interleaved pairs; base `/root/slag-scratch` = `aa562c7f`, cand `/root/slag-6ab`):
  - navier-stokes: instructions 131.12B -> 119.67B (**-8.7%**); cycles median 28.81B -> 27.35B (-5.1%, 3/3 pairs).
  - gbemu: instructions 76.32B -> 74.06B (**-3.0%**); cycles 18.20B -> 17.58B (-3.4%, 3/3).
  - box2d: instructions 55.71B -> 55.50B (-0.37%); cycles 17.20B -> 17.12B (noise).
- Default (JIT) mode sanity (deterministic copies, 2 pairs): navier instructions 15.898B -> 15.886B, gbemu 42.95B -> 42.74B (-0.5%), box2d 44.16B -> 43.99B (-0.4%); cycles flat/noisy, no regression.
- Gates: fmt, clippy `-D warnings`, `cargo test --locked --workspace` (56 suites; crux 356, runtime 1315), corpus 83 rows five modes `mismatches=0`, test262 language 23726 / annexB 1086 / intl402 3365 / built-ins 23821, gc-stress 33/33 + 25/25.

## 2026-12-25 — Phase 6c: compound computed member keeps primitive keys (no re-box/re-intern)

- Root cause (navier-stokes jitless profile: `intern` 6.3%, `lookup` 3.6%, `cold_misc` 8.3% self): for `o[k] += rhs` / `o[k]++` the compiler emits `Dup2; GetMemberComputedKeep; <rhs>; AssignMemberComputed` (or `UpdateMemberComputed`). `GetMemberComputedKeep` converted the key to a `PropertyKey`, read the old value through the generic `get_property_key`, then re-boxed the converted key for the write as `Value::String(Handle::new(crux::lookup(id)))` — a fresh GC string box per compound op. Its fresh bits missed `computed_read_atom_get`, so `AssignMemberComputed`'s `to_property_key` re-interned the same string on every write.
- Change: for a primitive key (`!Object && !Function`), ToPropertyKey runs no user code and is repeatable, so `GetMemberComputedKeep` keeps the ORIGINAL key Value on the stack (the write copies already there root object/key across the read) and serves the read through `Vm::get_member_computed`'s numeric array/typed-array/string-index and own-cell fast paths; the write step reconverts the primitive key (Number -> `index_atom`, String -> the computed-read cell). An Object/Function key keeps the convert-once + re-box path (its ToPrimitive can run user code). Two new ir tests (`computed_compound_and_update_reconvert_primitive_keys_for_the_write`, `compound_and_update_convert_an_object_key_exactly_once`).
- Deterministic jitless A/B (base `/root/slag-6ab` = `fb093ec1`, cand `/root/slag-6c`, interleaved pairs): navier-stokes instructions 119.67B -> 115.47B (-3.5%), cycles median 27.35B -> 24.00B (**-12.3%**, 3/3 pairs); gbemu -0.1% instructions, cycles flat/slightly better (noisy); box2d instructions identical, cycles noise. Default (JIT) mode: navier/gbemu instructions and cycles within the short-run tier variance (no regression).
- Gates: fmt, clippy `-D warnings`, `cargo test --locked --workspace` (56 suites; runtime ir 88, jit:: 23), corpus 83 rows five modes `mismatches=0` (mean-jlGap 2.73 -> 2.61), test262 language 23726 / annexB 1086 / intl402 3365 / built-ins 23821, gc-stress 33/33 + 25/25.

## 2026-12-25 — Phase 6d: cold step families return a register-sized ColdFlow

- Root cause (release `--jitless` navier-stokes profile, after 6c): `run_inner_inner` calls the cold step families (`cold_misc` etc.) returning `Result<StepControl, JsError>` (~60 bytes, `StepControl::Outcome(VmOutcome)` + `JsError`), so the result came back through an sret buffer and the compiler speculatively copied the 32-byte `VmOutcome` payload out of it before checking the tag — 8.0% of `run_inner_inner`'s self samples on one `movupd` after `call cold_misc` (~3.8% of the run), and `to_property_key`'s `Result<PropertyKey, JsError>` showed the same `movaps` copy in `cold_misc` (7.9% of it).
- Change: the ten cold families return `ColdFlow { Next, Outcome, Error }` (1 byte, register-returned); the rare `Outcome`/`Error` payloads are parked on `Vm::cold_outcome`/`cold_error` and taken by the dispatch loop immediately (no allocation in between, so not traced). Each handler's body moved verbatim to an `#[inline(always)] cold_*_body` method (still `Result<StepControl, JsError>` inside one function) called once by the `#[cold] #[inline(never)]` wrapper, so the big `Result` never crosses a call boundary. First attempt used an immediately-invoked closure; LLVM did not inline it (`cold_misc::{closure}` 10.3% self) and the stall moved inside — the regression (navier +3.8% instructions) is why the body is now an `#[inline(always)]` method (release rlib has no `cold_*_body` symbol). `Vm` grows 1088 -> 1176 bytes (the two Option slots at the tail; the budget test updated).
- Deterministic jitless A/B (base `/root/slag-6c` = `a74aa5fd`, cand `/root/slag-6d2`, interleaved pairs):
  - navier-stokes: instructions 115.47B -> 114.15B (-1.1%), cycles median 24.58B -> 24.38B (-0.8%).
  - gbemu: instructions 73.99B -> 73.70B (-0.4%), cycles median 18.08B -> 17.54B (-3.0%, 3/3 pairs).
  - box2d: instructions flat (55.50 -> 55.53B), cycles noise (-0.7%).
  - raytrace: instructions 138.75B -> 138.57B (-0.13%), cycles noise.
  - Profile: the `movupd` after `call cold_misc` is gone; `cold_misc` 10.33% -> 8.54% self; the dispatch jump table (`add`/`movslq`/`jmp *%rax` ~38% of `run_inner_inner`) is now the dominant remaining interpreter cost.
- Gates: fmt, clippy `-D warnings`, `cargo test --locked --workspace` (56 suites; runtime ir 88, jit:: 23), corpus 83 rows five modes `mismatches=0`, test262 language 23726 / annexB 1086 / intl402 3365 / built-ins 23821, gc-stress 33/33 + 25/25.

## 2026-12-25 — explored and rejected: primitive `to_property_key` fast path (Phase 6e)

- Idea: `cold_misc`'s computed-member update/assign path called `context::to_property_key(&key)?`, whose `Result<PropertyKey, JsError>` is ~48 bytes and came back through an sret buffer; the caller's copy of the 16-byte PropertyKey payload showed as 7.9% of `cold_misc` self on navier jitless. Added `context::primitive_property_key(agent, &Value) -> Option<PropertyKey>` (16 bytes, register-returned: String via the computed-read cell, canonical Number via `index_atom`, non-canonical Number/BigInt via ToString+intern, Symbol/Boolean/nullish; `None` for Object/Function) and routed `to_property_key` plus the 19 computed-key sites in `cold.rs` and 7 in `vm.rs` through it, with `#[inline]` on the helper and a unit test (plus an `Option<PropertyKey>` <= 16 bytes size assertion).
- Result: no measurable win. Deterministic jitless (base `/root/slag-6d2` = `c8ce39f1`, cand `/root/slag-6e`/`/root/slag-6e2`): navier-stokes instructions 114.154B -> 114.202B (+0.04%, flat), cycles within noise (median -0.4% then -2.2% with `#[inline]`, mixed pairs); gbemu instructions flat, cycles -1.9% (2/3) then +1.7% (mixed) — noise. Profile: `primitive_property_key` itself stayed an out-of-line call (0.11% self) and the `movapd` payload copy in `cold_misc` did not disappear (6.2% at another site), so the fast-path call/match cost cancelled the removed sret copy.
- Reverted. The `Result<PropertyKey, JsError>` copy in `cold_misc` is not the place to spend more Phase 6 budget; the remaining interpreter cost is the dispatch jump table (~38% of `run_inner_inner`) and the helper bodies (`get_member_computed` 9.6%, `update_value` 8.4%, `lookup` 3.9% on navier jitless).

## 2026-12-25 — Phase 6f: named-member read serves a warm own value cell before the chain probe

- Root cause (box2d/gbemu jitless profiles: `get_member_name` 10.3%/7.0% self, `member_cell_get` 5.75%/2.0%, `member_cell_get_map` 2.56% on box2d): `get_member_name` tried `member_chain_get` (identity/map-cell probe + own-property absence re-check) before `member_cell_get`'s own-value warm probe, so every own data-property read paid the chain probe's identity/map lookup and `has_own_property_atom` scan before the pure `(id, name, generation)` value-cell compare that serves it. The two `length_atom()` checks also each loaded the `OnceLock`.
- Change: collapsed the duplicate `length_atom()` checks into one block; added an early own-value-cell probe (`member_value_cells` direct-mapped `(id, name, generation)` compare via `cell_object`) before `member_chain_get`, guarded so a dense Array's `length` keeps `member_cell_get`'s slots-cell precedence. On a miss the existing `member_chain_get -> member_cell_get` order is unchanged (and the early probe re-validates exactly as `member_cell_warm_probe` does). New ir test `an_own_value_cell_serves_the_read_before_the_chain_probe` (first own read warms the cell, a store bumping the generation invalidates it, a prototype method still resolves through the chain).
- Deterministic jitless A/B (copies in `/tmp/det`, `perf stat -e cycles:u,instructions:u`, 3 interleaved pairs per row; base `/root/slag-6d2` = `c8ce39f1`, cand `/root/slag-6f`):
  - box2d: instructions 55.52B -> 50.42B (**-9.2%**), cycles median 16.66B -> 15.72B (-5.6%).
  - gbemu: instructions 73.70B -> 68.37B (**-7.2%**), cycles 17.47B -> 17.04B (-2.5%).
  - richards: instructions 864.76B -> 818.25B (-5.4%), cycles 240.9B -> 234.5B (-2.7%).
  - raytrace: instructions 138.57B -> 134.21B (-3.1%), cycles 53.0B -> 51.6B (-2.7%).
  - deltablue: instructions 308.87B -> 300.34B (-2.8%), cycles 84.7B -> 82.8B (-2.3%).
  - earley-boyer: instructions 647.08B -> 643.27B (-0.6%), cycles 244.65B -> 243.77B (-0.4%).
  - navier-stokes: instructions flat (114.153B -> 114.153B; its census has only 24 own reads), cycles noise.
- Default (JIT) mode sanity (2 interleaved pairs): box2d instructions 44.06B -> 43.52B (-1.2%), cycles 19.66B -> 19.53B (noisy); gbemu instructions 42.68B -> 42.24B (-1.0%), cycles 14.42B -> 14.18B (-1.6%); no regression.
- Gates: fmt, clippy `-D warnings`, `cargo test --locked --workspace` (56 suites; runtime ir 89), corpus 83 rows five modes `mismatches=0` (mean-jlGap 2.58, mean-jitGap 11.57), test262 language 23726 / annexB 1086 / intl402 3365 / built-ins 23821, gc-stress 33/33 + 25/25.

## 2026-12-25 — Phase 6g: a dedicated `cold_member` family for the hot computed-member and update steps

- Variant census at HEAD `1f557ac4` (`--features step-stats` on the deterministic jitless rows): navier-stokes is LoadLocal 35.62%, Binary 21.12%, GetMemberComputed 10.80%, UpdateLocal 7.77%, LoadContextSlot 3.58%, JumpIfFalse 3.57%, AssignMemberComputed 3.33%, Jump 2.91%, Inc 2.91%, FusedStoreLocal 2.14%, InitLocal 2.02%, SetCompletion 1.19%, BinaryImm 1.05%; box2d GetMemberName 22.84%, LoadLocal 30.51%, Binary 14.73%; gbemu GetMemberComputed 3.76%, AssignMemberComputed 2.78%, Inc 0.93%; raytrace GetMemberName 17.49%, JumpIfFalseKeep 0.44%, GetMemberComputed 0.24%. The computed-member and update family (`GetMemberComputed`/`Keep`/`AssignMemberComputed`/`UpdateMemberComputed`/`Inc`/`Dec`) is ~17.4% of navier's steps and ~7.5% of gbemu's, all dispatched through the shared `cold_misc` (536-byte stack frame, `add $0x218,%rsp`, plus a 75-way second switch).
- Two rejected attempts, both reverted:
  - Move 14 hot `cold_misc` arms inline into `run_inner_inner`. navier: instructions 114.153B -> 111.036B (-2.7%), cycles 24.83/25.26B -> 23.15/23.40B. But box2d instructions +3.1% (cycles +1.2%), gbemu +0.8%, raytrace +1.9% instructions / +8.7% cycles, deltablue +1.4%, earley-boyer +0.7%, richards +2.3% instructions (cycles -3.0%).
  - Move only the 6 computed-member/update arms inline: navier -3.8% instructions / -8.9% cycles; still box2d +2.2% / +3.1% cycles, gbemu instructions flat / cycles +2.0%, raytrace +1.4% / +3.1%, deltablue +0.9%, earley-boyer +0.8%, richards +1.6% instructions. Growing the main match's body raises its register pressure and spills on every row, outweighing the saved cold calls on the rows that do not execute the moved arms.
- Landed: the 6 variants move into their own `Vm::cold_member` family in `crates/runtime/src/ir/cold.rs` (`#[cold] #[inline(never)]` wrapper + `#[inline(always)] cold_member_body`, same `ColdFlow` contract as `cold_call`/`cold_literal`); `run_inner_inner` gains one call-site pattern arm, not the arm bodies. The hot steps skip the 536-byte `cold_misc` frame and its 75-way dispatch; the main loop's register pressure is unchanged.
- Deterministic jitless A/B (base `/root/slag-6f` = `1f557ac4`, cand `/root/slag-6g3`, 2 interleaved pairs per row):
  - navier-stokes: instructions 114.153B -> 111.468B (-2.35%), cycles 24.97B -> 23.68B (-5.2%).
  - gbemu: instructions 68.362B -> 67.867B (-0.72%), cycles flat.
  - raytrace: instructions 134.208B -> 134.174B (-0.03%), cycles 52.27B -> 50.57B (-3.2%).
  - richards: instructions 817.80B -> 817.59B (-0.03%), cycles 236.82B -> 228.67B (-3.4%).
  - box2d -0.16% instructions / cycles flat, deltablue -0.12% / flat, earley-boyer -0.08% / slightly better. No row regresses.
- Default (JIT) mode sanity (2 pairs): navier instructions 15.886B -> 15.772B (-0.7%), cycles -1.3%; box2d, gbemu, raytrace flat/no regression.
- Gates: fmt, clippy `-D warnings`, `cargo test --locked --workspace` (56 suites; runtime 1318, jit 488, ir 89), corpus 83 rows five modes `mismatches=0`, test262 language 23726 / annexB 1086 / intl402 3365 / built-ins 23821, gc-stress 33/33 + 25/25.
- Next: the dispatch chain (~30% of `run_inner_inner` self: load ip, bounds check, `imul $0xb8` step address, discriminant, table load, indirect jump) and the same family-split measurement for the remaining hot cold clusters.

## 2026-12-25 — in-place arena init for the remaining object and Map creators

- Root cause (raytrace default profile: `mapped_arguments_object_build` 1.85% self + `adopt_arguments_fields` 1.82%; the first has 44.9% of its samples on one `movups` of the `Self { ... }` temporary): `ordinary_object_create`, `ordinary_object_create_with_map`, `array_create` and `Function` creation already use `Handle::new_in_place` (the ~528B `JsObject` stack-temp + memcpy measured ~80ns in the array path), but `mapped_arguments_object_build`, `unmapped_arguments_object_create`, the `with_kind` constructors (External/Host/Promise), `is_htmldda_object_create`, `string_create`, `proxy_object_create`, `integer_indexed_object_create`, `module_namespace_object_create` and `Map::new` (288-byte payload class) still built the struct on the stack and copied it through `Handle::new`.
- Change: shared `init_with_kind`/`create_in_place` helpers write the ordinary layout in place (kind, map, extensible parameterized); every allocating dependency (`canonical_empty_map`/`canonical_arguments_empty_map`, slots handles, string handles) is resolved before the `new_in_place` call, the existing `RootScope` rooting is preserved, and `link_self_handle` still runs after creation. `Map::new` writes all fields with `ptr::write` (the empty containers allocate no GC memory). No allocation sizes, box classes or fields changed.
- Deterministic A/B (base `/root/slag-6g3` = `67852e63`, cand `/root/slag-inplace`, 2 interleaved pairs per row):
  - jitless: raytrace instructions 134.175B -> 133.080B (-0.82%); box2d -0.07%; gbemu -0.01%; deltablue -0.03%; earley-boyer -0.07%; richards flat.
  - default: raytrace instructions 103.760B -> 102.661B (-1.06%); gbemu -0.18%; box2d flat; deltablue -0.07%.
  - Cycle caveat: the candidate binary shows deltablue cycles +2.5-3% in both modes with flat instructions (release-layout swing, not a work change); the Octane deltablue score median is identical over 5 interleaved pairs (765 base vs 765 cand), raytrace 944 vs 939 (within the 5% time-boxed drift). Instructions are the stable referee here.
- Gates: fmt, clippy `-D warnings`, `cargo test --locked --workspace` (56 suites; crux 356, runtime 1318, jit 488), corpus 83 rows five modes `mismatches=0`, test262 language 23726 / annexB 1086 / intl402 3365 / built-ins 23821, gc-stress 33/33 + 25/25.

## 2026-12-25 — VM Octane sweep: gap vs node v24.24.0 at the program baseline and now

- Protocol: `root@donoteat.nl` (6 vCPU EPYC, load 0.88), node v24.24.0 run via stdin (`node - < row.js`, the harness's global-scope mode), slag default tier with `--test262-object --test262-agent`, the 15 Octane rows in `/root/zoo/bench`, 1 time-boxed rep per row (row noise ~5-10%; splay is bimodal, see below). Baseline binary `/root/slag-lane1b` = `b3a7b5c2` (the `core-runtime` program baseline, 2026-12-18); current `/root/slag-inplace` = `53132f65`. Logs on the VM: `/root/octane-node-stdin.log`, `/root/octane-base-lane1b.log`, `/root/octane-cur-slag.log` (a direct-file node run also exists at `/root/octane-cur-node.log`; deltas differ within the node noise, not used below).
- Note: these numbers are NOT comparable to the 2026-12-11 survey's 64.5x — that ran on Windows with node 22.23.1; both the engine and node moved. This sweep is the same-host, same-node baseline (`b3a7b5c2` → `53132f65`).

| row | node | slag base | slag now | speedup | gap base | gap now |
|---|---:|---:|---:|---:|---:|---:|
| richards | 62135 | 794 | 920 | +15.9% | 78.3x | 67.5x |
| deltablue | 149070 | 779 | 784 | +0.6% | 191.4x | 190.1x |
| crypto | 70922 | 2352 | 2402 | +2.1% | 30.2x | 29.5x |
| raytrace | 131792 | 548 | 988 | +80.3% | 240.5x | 133.4x |
| earley-boyer | 127211 | 616 | 776 | +26.0% | 206.5x | 163.9x |
| regexp | 14849 | 42 | 46 | +9.5% | 353.5x | 322.8x |
| splay | 45464 | 1197 | 1026 | (-14.3%, bimodal/noise) | 38.0x | 44.3x |
| navier-stokes | 64638 | 6337 | 7116 | +12.3% | 10.2x | 9.1x |
| pdfjs | 76885 | 1243 | 2333 | +87.7% | 61.9x | 33.0x |
| mandreel | 82148 | 623 | 782 | +25.5% | 131.9x | 105.0x |
| gbemu | 139860 | 2200 | 4743 | +115.6% | 63.6x | 29.5x |
| code-load | 51445 | 1949 | 2239 | +14.9% | 26.4x | 23.0x |
| box2d | 156694 | 896 | 1730 | +93.1% | 174.9x | 90.6x |
| zlib | 133463 | 2171 | 2403 | +10.7% | 61.5x | 55.5x |
| typescript | 93616 | 2811 | 4602 | +63.7% | 33.3x | 20.3x |

- Geomean speedup vs `b3a7b5c2`: **+31.1%**. Geomean node/slag gap: **75.6x → 57.7x** across all 15 rows (60.0x over the 14 rows excluding pdfjs), i.e. ~24% of the gap closed since the program baseline; the `G0 / 2` target is ~37.8x, so another ~1.53x is needed.
- The gains concentrate on the object/compile-heavy rows the program worked on (gbemu +116%, box2d +93%, pdfjs +88%, raytrace +80%, typescript +64%, earley-boyer/mandreel +25%); deltablue, crypto, code-load, zlib, regexp are still ~flat and carry the remaining gap.
- Splay is run-order bimodal: 6 interleaved pairs alternate ~1500 (first run) and ~1000 (second run) regardless of binary (base 1487/1024/1480/998/1514/1038, now 986/1518/1013/1061/1084/1571); the row delta is not resolved by this protocol and needs the harness multi-rep run.

## 2026-12-25 — deltablue: warm the identity chain cell in place (no stack-temporary stall)

- Profile (`/root/slag-prof-cur-bin`, `CARGO_PROFILE_PROF_DEBUG=2`, `perf record -F 499 -g --call-graph dwarf,16384`, deltablue default): 30.3% of samples in generated JIT code, 11.4% `certified_lane_inline` self, 2.7% scratch save/restore, 3.0-3.8% `get_member_name`, 1.6% `JsString::from_utf8`, 1.1% `chain_cell_read`, Cranelift worker compile ~10% (inclusive). The default/tier split is 796 / 654 (`SLAG_OPT=0`) / 355 (`--jitless`); node v24.24.0 149070 (~190x gap). The call graph shows `get_member_name` is entered both from the interpreter leaf lane (`run_leaf_ops_inner` → `run_body_segment`) and from the JIT helper `jit::get_member_name` (compiled code calling the slow path).
- Root cause: 42.5% of `get_member_name`'s self samples sit on one `movupd 0x40(%rsp),%xmm1` in the map-keyed chain-hit warm write (`Vm::member_chain_get` around vm.rs:3455). Building a whole 64-byte `MemberChainCell` temporary for the identity cell made LLVM store `recorded.links` at unaligned stack offsets (0x37/0x47) and reload at aligned 0x30/0x40 — a store-forwarding stall (~1.3% of the run).
- Change: write the identity cell field-by-field from a disjoint borrow of the map cell (`cell.id/name/generation/slot/link_count/links = ...`), copying `links` directly; no 64-byte aggregate temporary. Layout `#[repr(C)]` and field order unchanged (the compiled probe reads fixed offsets).
- Deterministic A/B (base `/root/slag-inplace` = `53132f65`, cand `/root/slag-chainwarm2`, interleaved):
  - deltablue default: instructions 130.99-131.16B -> 130.85B (three candidate reps all 130.849-130.850B, -0.15%); cycles 38.40B -> 38.01B average (-1.0%; pairs -2.0% / -1.3% / +0.3%).
  - jitless other rows: box2d -0.01%, gbemu -0.01%, raytrace flat, earley-boyer flat, richards flat (the 818.48B vs 817.59B richards instruction count appears on both binaries as run nondeterminism).
- Gates: fmt, clippy `-D warnings`, `cargo test --locked --workspace` (56 suites), corpus 83 rows five modes `mismatches=0`, test262 language 23726 / annexB 1086 / intl402 3365 / built-ins 23821, gc-stress 33/33.
- Deltablue's remaining major blocks from the same profile: the certified lane per-call machinery (11.4% + scratch 2.7% + `certified_call`/`leaf_call_fill`/`run_certified_call_nested` ~2.5%, per-call costs ~206 cycles/call measured earlier), JIT code quality (30%), compile workers (~10%), and the remaining member/string helpers.

## 2026-12-25 — deltablue: fast-reject non-numeric keys in the canonical index-string check

- Call graph (dwarf, prof build): dense array `push` → `array_element_write` → `array_element_write_dense` → `store_chain_walk` → `has_index_keyed_own_property` scans the prototype's property keys ("push", "length", "constructor", ...) and calls `canonical_index` on each → `string::lookup` + `canonical_numeric_index_string` → `string_numeric_literal` + `number::to_string` → `JsString::from_utf8` (allocating the decimal text) for every key. Shares in the deltablue default profile: `JsString::from_utf8` 1.6% self, `string::lookup` 0.75%, plus `number::to_string`/`canonical_index`.
- Change (`crates/crux/src/object.rs`): `canonical_numeric_index_string` returns `None` immediately when the first UTF-16 code unit is not `-`, `0`..=`9`, `I` (Infinity) or `N` (NaN) — `ToString` of a Number cannot start with anything else, so no such text can round-trip. Canonical strings (including `-0`, `Infinity`, `NaN`, exponents) still take the existing parse/format round-trip. New crux test `canonical_numeric_index_string_round_trips_and_rejects_names`.
- Deterministic A/B (base `/root/slag-chainwarm2` = `11aa56f1`, cand `/root/slag-canonfast`, interleaved):
  - deltablue default: instructions 130.85-131.04B -> 128.27-128.45B (**-1.97%**); cycles 38.47B -> 37.57B average (-2.3%; pairs -3.1% / -4.2% / +0.3%).
  - deltablue jitless: instructions 300.00B -> 297.46B (-0.84%); cycles flat/noisy.
  - jitless other rows: box2d -0.03%, gbemu -0.01%, raytrace flat, earley-boyer -0.02%. No regressions.
- Gates: fmt, clippy `-D warnings`, `cargo test --locked --workspace` (56 suites; crux 357), corpus 83 rows five modes `mismatches=0`, test262 language 23726 / annexB 1086 / intl402 3365 / built-ins 23821, gc-stress 33/33.

## 2026-12-26 — deltablue: cache the chain-clean index-keyed scan by generation

- Root cause: `has_index_keyed_own_property` (the `store_chain_walk` record gate on a dense push's first store to a fresh chain) rescans every own key of the two prototype links through `canonical_index` on each query. The leading-character reject shrunk the per-key work, but the scan itself runs again on every chain re-walk after a prototype-epoch bump.
- Change (`crates/crux/src/object.rs`, `crates/crux/src/function.rs`): an 8-byte `JsObject.index_keyed_verdict` stamp caches the verdict keyed by `generation` (bit 63 valid, bits 1..=32 the generation, bit 0 the verdict); `has_index_keyed_own_property` checks the stamp and falls back to the split-out `scan_index_keyed_own_property` on a miss. The dense-Array early return stays uncached (its index properties live in the buffer, not props, and appends bump the generation). `JsObject` payload 296 -> 304 B (arena class 320, exact 304 + 16-byte header); `Function._pad` 24 -> 16 keeps the 488-byte payload in the 512 B class. Guard test updated; new crux test `has_index_keyed_own_property_caches_by_generation`.
- Deterministic A/B (base `/root/slag-canonfast` = `7ffea635`, cand `/root/slag-verdictcache`, interleaved):
  - deltablue default: instructions 128.46B -> 125.47B (-2.32%); cycles median 38.11B -> 37.14B (-2.6%; pairs -5.7% / -3.8% / -1.0%).
  - deltablue jitless: instructions 297.42B -> 294.66B (-0.93%); cycles ~-1.3%.
  - jitless other rows: earley-boyer -2.17% instructions, gbemu -0.75%, box2d -0.47%, raytrace flat (+0.01%), richards flat. No regressions.
- Gates: fmt, clippy `-D warnings`, `cargo test --locked --workspace` (56 suites), corpus 83 rows five modes `mismatches=0`, test262 language 23726 / annexB 1086 / intl402 3365 / built-ins 23821, gc-stress 33/33 + 25/25.

## 2026-12-26 — deltablue: skip the record re-hash and duplicate identity check in the lane

- Profile (prof build at `100d607c`, deltablue Octane row, `perf record -F 499`): `certified_lane_inline::<false>` 12.48% self, `get_member_name` 2.83%, `restore_scratch` 2.28%, `certified_call` 1.69%, `chain_cell_read` 1.26%, `save_scratch_init` 1.21%, `ContextStack::push` 1.13%, regalloc/Cranelift ~6% over the compile workers. Annotate of the lane: the `resolve_cached_callee`/`certified_body_for` block (RefCell borrow flag, `leaf_record_slot` hash, Vec index, two identity compares, `Rc::clone` inc + overflow check) is ~9% of total samples, the `Rc` inc/overflow-check branch alone at 5.18%.
- Liveness finding: the side-table `Rc` cannot be borrowed across the run (`gc_safepoint` clears `certified_bodies` on a sweep, `set_debug_attached` clears it, a nested probe can rewrite the slot), so the `Rc::clone` stays as the pin.
- Change (`crates/runtime/src/jit.rs`): `record_certified` returns the resolved record slot with the descriptor, and `certified_call`/`call_slow` pass it into `certified_lane_inline`/`resolve_cached_callee`; the lane no longer recomputes `leaf_record_slot(site)` nor re-checks the descriptor identity the record gate already validated (`store_certified`/`resolve_cached_callee` debug-assert the agreement). `certified_body_for` reads the side entry indexed by that slot (fixed-size table, never resized) and the side entry's `callee_id`/`body_site` check is the one runtime gate. New jit test `cached_callee_resolution_validates_the_side_entry_identity`.
- Deterministic A/B (base `/root/slag-verdictcache` = `100d607c`, cand `/root/slag-calltrim`, interleaved):
  - deltablue default: instructions 125.47B -> 125.04B (-0.35%; all three candidate reps 125.035-125.038B); cycles flat/noisy (median -0.2%; pairs +2.6% / -0.2% / -3.5%).
  - deltablue jitless and jitless box2d, gbemu, raytrace, earley-boyer, richards: flat.
- Gates: fmt, clippy `-D warnings`, `cargo test --locked --workspace`, corpus 83 rows five modes `mismatches=0`, test262 language 23726 / annexB 1086 / intl402 3365 / built-ins 23821, gc-stress 33/33 + 25/25.

## 2026-12-26 — certified lane per-call frame package (fill, nested ctx reuse, narrow scratch): rejected

- Fresh profile at `100d607c` (deltablue Octane row, prof build): `certified_lane_inline::<false>` 12.48% self, with the `Undefined` fill loop (`jit.rs:4009-4012`) 4.54+2.22+2.25%, the stack-built `nested: JitCallContext` literal 4.62% at one store, the `saved` tuple save/restore 3.0+3.1+2.3%, `restore_scratch` 2.28%, `save_scratch_init` 1.21%, `certified_call` 1.69%.
- Candidate built three cuts: (1) a 16-wide unrolled `fill_undefined_slots` plus omitting `JIT_STACK_SLACK + JIT_INLINE_HEADROOM` when the body has no call/construct/carve step; (2) an `Agent::lane_contexts` depth-indexed slot that reuses the nested `JitCallContext` and rewrites only per-call fields; (3) an allowlisted `certified_body_scratch_clean` + `LaneFastScratch` narrow save/restore. Two soundness holes were caught in review and fixed before measuring: the member-store helpers (`set_member_name`/`set_member_computed`/`assign_member_*`) push the assigned value onto `vm.stack`, so those steps must reserve the slack; and the narrow scratch must be call-lane only (`!CONSTRUCT`), because `certified_construct_lane` is reached from the interpreter's `Step::Construct` handler (`vm.rs:11402`) where `loop_num` can be live across steps.
- Deterministic A/B, A-only (base `/root/slag-calltrim` = `72b722b1`, cand `/root/slag-aonly`, interleaved): **regressed every default-tier row** — deltablue instructions 125.037B -> 125.12-125.29B (+0.1-0.2%, cycles +6%), box2d +0.21%, gbemu +1.22%, raytrace +0.27%, earley-boyer +0.10%, richards +0.43%; jitless flat. The 16-wide fill degrades to a scalar tail for small frames, and the heap context slots cost locality; the profile shares did not transfer to the release build. Reverted in full.

## 2026-12-26 — interpreter chain cell: identity-keyed prototype-epoch fast path

- Change (`crates/runtime/src/ir/cells.rs`, `crates/runtime/src/ir/vm.rs`): `MemberChainCell` gains `epoch: u64` (`PROTOTYPE_EPOCH` at which the links were last validated), kept at 64 bytes by making `slot` a `u32` (refuse to record a slot above `u32::MAX`) and ordering `link_count`, `epoch`, `links` so the epoch fills the old padding (compile-time `size_of == 64` assertion); the JIT reads all offsets via `offset_of!`/`size_of`. On an identity-keyed cell hit (`cell.id == object.id()`), the epoch match skips the prototype walk and re-reads the found link's value cell directly. The walk now also stops before fetching the last link's prototype. The map-keyed arm skips the per-read `has_own_property_atom` for a `props_deferred` receiver (own keys are exactly the map descriptors, and the cell is only recorded for a map that does not describe `name`).
- Correctness finding: a map-keyed cell is shared by shape id, and a map does not pin `[[Prototype]]` — two same-shape objects with different prototypes shared an entry, and taking the epoch path there served the first receiver's chain to the second (test262 resizable-buffer fixtures failed: `MyUint8Array.BYTES_PER_ELEMENT` returned `1` instead of the inherited value). The direct-prototype-id check fixed it, but with it the map-arm fast path lost most of its gain (deltablue default -0.10%, box2d +0.16%, raytrace +0.10%, earley-boyer +0.08%); a trimmed variant was worse still (deltablue default -0.06%, box2d +0.65%, gbemu +0.34%, raytrace +0.26%). The map arm now always walks; only the identity path takes the epoch shortcut. New tests: `a_chain_cell_epoch_fast_path_revalidates_and_re_reads_live` and `a_map_keyed_chain_cell_validates_the_receiver_prototype`.
- Deterministic A/B (base `/root/slag-calltrim` = `72b722b1`, cand `/root/slag-bonly`, interleaved): deltablue jitless instructions 294.62B -> 292.78B (-0.63%), richards jitless 818.40B -> 810.34B (-0.98%), raytrace jitless 133.095B -> 132.903B (-0.14%), gbemu -0.03%, box2d and earley-boyer flat; deltablue default flat (-0.03%). No regressions; default tier unaffected.
- Gates: fmt, clippy `-D warnings`, `cargo test --locked --workspace`, test262 language 23726 / annexB 1086 / intl402 3365 / built-ins 23821, gc-stress 33/33 + 25/25, corpus 83 rows five modes `mismatches=0`.

## 2026-12-26 — tier split on the current binary and the node --jitless decomposition

- Protocol: `/root/slag-bonly` (`a9fb4aad`) on `root@donoteat.nl`, the 15 Octane rows in `/root/zoo/bench`, one time-boxed rep per row per config (row noise ~5-10%; splay/mandreel use the primary `Splay:`/`Mandreel:` score, not the `*Latency` figure). Configs: default optimizing JIT, register tier (`SLAG_OPT=0`), interpreter (`--jitless`). `node --jitless -` is node v24.24.0's Ignition interpreter on the same rows; node JIT scores are the 2026-12-25 sweep's (same host, same node).

| row | jit | reg | jitless | jit/reg | jit/jitless | node jit | node jitless | node/jit | node_jitless/jit |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| richards | 885 | 860 | 251 | 1.03 | 3.53 | 62135 | 2679 | 70x | 3.0x |
| deltablue | 802 | 696 | 350 | 1.15 | 2.29 | 149070 | 2836 | 186x | 3.5x |
| crypto | 2356 | 2427 | 667 | 0.97 | 3.53 | 70922 | 2441 | 30x | 1.04x |
| raytrace | 1003 | 1008 | 769 | 1.00 | 1.30 | 131792 | 7128 | 131x | 7.1x |
| earley-boyer | 750 | 684 | 618 | 1.10 | 1.21 | 127211 | 10732 | 170x | 14.3x |
| regexp | 47.2 | 47.4 | 45.4 | 1.00 | 1.04 | 14849 | 4223 | 315x | 89.5x |
| splay | 1092 | 1209 | 925 | 0.90 | 1.18 | 45464 | 11709 | 42x | 10.7x |
| navier-stokes | 7074 | 4908 | 946 | 1.44 | 7.48 | 64638 | 3282 | 9.1x | 0.46x |
| pdfjs | 2334 | 2154 | 1720 | 1.08 | 1.36 | 76885 | 15473 | 33x | 6.6x |
| mandreel | 798 | 784 | 418 | 1.02 | 1.91 | 82148 | 12159 | 103x | 15.2x |
| gbemu | 4676 | 4996 | 2922 | 0.94 | 1.60 | 139860 | 13668 | 30x | 2.9x |
| code-load | 2053 | 2233 | 2297 | 0.92 | 0.89 | 51445 | 52872 | 25x | 25.8x |
| box2d | 1902 | 1836 | 1500 | 1.04 | 1.27 | 156694 | 7553 | 82x | 4.0x |
| zlib | 2385 | 2384 | 819 | 1.00 | 2.91 | 133463 | 3570 | 56x | 1.5x |
| typescript | 4482 | 4715 | 3581 | 0.95 | 1.25 | 93616 | 26344 | 21x | 5.9x |

- Finding 1 — the optimizing pass pipeline is not a lever: default vs `SLAG_OPT=0` is 1.028x geomean and loses on crypto (0.97), splay (0.90), gbemu (0.94), code-load (0.92), typescript (0.95). Best-of-three tiers per row (an oracle no gate can match) is +2.5% geomean. The tier gate / compile economics is settled as worth ~2-3% at most.
- Finding 2 — the JIT as a whole buys 1.81x geomean over our interpreter, and 9 of 15 rows are within 1.04-1.60x (regexp 1.04, splay 1.18, earley-boyer 1.21, typescript 1.25, box2d 1.27, raytrace 1.30, pdfjs 1.36, mandreel 1.91, gbemu 1.60); code-load is 0.89 (the JIT loses to the interpreter); only navier (7.5x), richards/crypto (3.5x), zlib (2.9x), deltablue (2.3x) are meaningfully ahead.
- Finding 3 — the gap decomposes cleanly against node v24.24.0: our default tier is 57.6x behind node's JIT (the same as the 2026-12-25 sweep), and our interpreter is ~104x behind node's JIT. Node's own JIT is 10.4x its interpreter (geomean); ours is 1.81x. And node's interpreter is 5.5x faster than our JIT geomean (10x faster than our interpreter): `57.6 ≈ (10.4 / 1.81) × (node_jitless / our_jitless = 10.0)` = 5.8x weaker JIT optimization ratio × 10x slower interpreter/helper per-op cost.
- Outliers: regexp is tier-flat (jit 47.2 ≈ jitless 45.4) and 89x slower than node's interpreter and 315x slower than node's JIT — a regexp-engine gap on top of the per-op gap; a 10x fix there is +16% geomean. code-load has node JIT ≈ node interpreter (51445 vs 52872), so the row is parser/compiler-bound, and we are 23-26x slower than node's interpreter there; a 5x fix is +8% geomean.
- Implication: neither the tier gate nor another helper-level slice moves the geomean; the two structural targets are the shared per-op interpreter/helper cost (~10x behind Ignition, paid by both tiers) and the JIT optimization ratio (1.8x vs 10.4x), with the regexp engine and the parse/compile path as self-contained outliers.

## 2026-12-26 — interpreter per-op cost: register-sized Results and gated feedback probes

- Fresh jitless profile (`/root/slag-prof-cur-bin` at `a9fb4aad`, prof build, `perf record -F 499 -g`): `run_inner_inner` 20-48% self across the rows; in deltablue jitless the `Step::Return` arm's `?` on `Result<CtlResult, JsError>` copied a 56-byte sret value (14.2% of the function's local samples), the `?` on `get_member_name`'s `Result<Value, JsError>` 5.4%; `ContextStack::push` copied a 128-byte `ExecutionContext` per call (6.3% of the run); and `member_read_map(&object)` (an object-kind decode + map read) was evaluated unconditionally as an argument to `record_member_read` although the Stage-O probe (`SLAG_FEEDBACK`) is off by default.
- Change: `JsError` is a one-pointer handle (`Box<JsErrorInner>`, 8 bytes, `Deref`/`DerefMut` to the payload so field access is unchanged); `Result<Value, JsError>` 56 -> 16 bytes. `CtlResult` is payload-free (`Continue | Done`) and the outcome is parked on `Vm::cold_outcome` (`park_outcome`/`take_parked_outcome`) at the `Done` site, taken immediately; `Result<CtlResult, JsError>` 56 -> 16 bytes. The `Step::GetMemberName` arm computes `member_read_map` and the `as_number` note only when their probes are enabled (flags read once per activation). Size assertions pin `JsError == 8` and `Result<Value, JsError> == 16`.
- Deterministic A/B (base `/root/slag-bonly` = `a9fb4aad`, cand `/root/slag-perop1`, interleaved): jitless instructions deltablue 292.78B -> 272.36B (-6.97%, cycles -12.6%), box2d 50.05B -> 45.45B (-9.18%), richards 812.02B -> 764.55B (-5.85%, cycles -7.2%), gbemu 67.34B -> 63.67B (-5.44%), raytrace 132.90B -> 127.61B (-3.98%), earley-boyer 628.38B -> 616.08B (-1.96%), navier-stokes 111.47B -> 110.44B (-0.92%); deltablue default 125.17B -> 124.31B (-0.69%). No regressions.
- Gates: fmt, clippy `-D warnings`, `cargo test --locked --workspace`, test262 language 23726 / built-ins 23821 / annexB 1086 / intl402 3365, gc-stress 33/33 + 25/25, corpus 83 rows five modes `mismatches=0`.
- Remaining per-op items from the same profile: `ContextStack::push` (128-byte ExecutionContext copy, 6.3% deltablue jitless), the `InlineCallFrame` push (VmScratch 120 B + fields, 4.3%), the dispatch chain (imul 0xb8 + table load + add + indirect jump, ~4.5% of deltablue jitless), and `get_member_name`'s value-cell table misses.

## 2026-12-26 — interpreter per-op cost: in-place per-call context and inline frame

- The same-stack call path built both `ExecutionContext` (128 B) on the Rust stack and moved it into its Vec, and staged the `InlineCallFrame` (~260 B, incl. the 120-byte `VmScratch`) on the stack (with `save_scratch_init` writing the scratch into a separate `MaybeUninit` first) before moving it into `inline_calls`. Annotate on deltablue jitless put 89% of `ContextStack::push`'s local samples on the 128-byte copy into the Vec slot.
- Change: `ContextStack::push_in_place(init)` writes the context straight into the Vec spare slot (`reserve` + `spare_capacity_mut` + `set_len`) and the hot interpreter/`function.rs` push sites use it; `try_push_inline_call_impl` reserves the `inline_calls` slot and writes the frame in place, with `save_scratch_init` writing directly into the slot's `scratch` field (a `&mut MaybeUninit<VmScratch>` view of the uninitialized field, then `ptr::write` for the remaining fields, then `set_len`); `pop_inline_call` reads the frame through a raw pointer, borrows the scratch by reference for `restore_scratch`, moves only the two non-Copy fields (`call_args`, `caller`) with `ptr::read`, and retires the slot with `set_len` without dropping it.
- Deterministic A/B (base `/root/slag-perop1` = `e6b92b65`, cand `/root/slag-perop2`, interleaved) jitless instructions: deltablue 272.36B -> 264.83B (-2.77%, cycles -3.6%), richards 765.42B -> 750.10B (-2.00%, cycles -4.2%), earley-boyer 616.13B -> 611.14B (-0.81%), raytrace 127.61B -> 126.71B (-0.71%), box2d 45.46B -> 45.25B (-0.46%), gbemu 63.68B -> 63.39B (-0.44%), navier-stokes flat; deltablue default flat.
- Gates: fmt, clippy `-D warnings`, `cargo test --locked --workspace`, test262 language 23726 / built-ins 23821 / annexB 1086 / intl402 3365, gc-stress 33/33 + 25/25, corpus 83 rows five modes `mismatches=0`.

## 2026-12-26 — interpreter same-stack call: retain the cold control-state allocation

- Profile (prof build at `1ebeb3d6`, `perf record -F 499`): richards `--jitless` spends 3.68% self in `save_control_state`, 3.87% in `restore_control_state` and 3.88% in libc `malloc`, with 3.38% of the run under `try_push_inline_call_impl -> save_control_state -> Vec<SavedControl>::push -> malloc`. Root cause: every same-stack call from a caller with live control state (in richards, the `list_stack` entry from `ListBegin` in the body's statement list) saves ~20 stacks into a `SavedControl` on `VmCold.saved_control`; when `self.cold` is `None` (the previous restore drops it when empty) that allocates the `Box<VmCold>` and the `saved_control` Vec buffer, and `restore_control_state` frees both again when the restored state leaves it empty — two allocator round-trips plus the Vec push/pop per call.
- Change (`crates/runtime/src/ir/vm.rs`): `restore_control_state` keeps the `Box<VmCold>` even when the restored state is empty when `Vm::cold_retain` is set; `pop_inline_call` sets that flag (only when its frame had `control_saved`) before `restore_scratch`, and `restore_control_state` takes (clears) it. The flag lives on `Vm` (one bool in existing padding; `size_of::<Vm>()` stays 1128), not in `VmScratch`, because an extra scratch field store or a `save_scratch_init` parameter cost one instruction on every compiled-lane call (+0.2-0.3% on richards default, disassembly-confirmed) and the lanes do not repeat full saves. The compiled lanes and nested-run sites leave the flag false so they still drop an emptied box — retaining it there measured +0.28% on richards default from the hot-path cold touches in `save_scratch_init`/`restore_scratch`/`is_control_free`/`clear_control_state`. New test `restore_control_state_retains_the_cold_box_for_reuse`; `size_of::<VmScratch>() == 120` pinned.
- Two earlier attempts in the same area were rejected by measurement: a single-decode `get_member_name` restructure (shared handle plus one admission check) measured +0.3-1.0% instructions on the jitless rows (LLVM already CSEs the decoded kind when the small helpers inline; the rewrite only added code), and an env-only `SavedControl` variant that parked just `env_stack` in `InlineCallFrame` never fired on richards (its calls carry a live `list_stack`), while the extra `Option<EnvStack>` field added ~0.1-0.5% to every frame push.
- Deterministic A/B (base `/root/slag-perop2` = `1ebeb3d6`, cand `/root/slag-memname`, interleaved): richards jitless instructions 749.2-750.1B -> 694.80B (-7.3%), cycles 206-207B -> 183-187B; other jitless rows 264.92B -> 264.90B (deltablue), box2d/gbemu/navier flat, raytrace +0.01%, earley-boyer +0.02%; default tier richards 237.640B on both, deltablue/box2d/gbemu/earley-boyer within their run-to-run spread (flat).
- Gates: fmt, clippy (workspace, fuzz, both quickjs skins), deny; `cargo test --locked --workspace` 56 suites; test262 language 23726 / built-ins 23821 / annexB 1086 / intl402 3365; gc-stress 33/33 + 25/25; corpus 83 rows five modes `mismatches=0`.

## 2026-12-26 — interpreter step update: inline the Number fast path of update_value

- Profile (navier-stokes `--jitless`, prof build at `1ebeb3d6`): `update_value` 7.76% self, reached from `run_inner_inner`'s `Step::UpdateLocal` arm (5.5% of the run) and from `cold_member`'s `Step::Inc`/`Dec`/`UpdateMemberComputed` (1.9%). The annotate showed the out-of-line call's prologue/epilogue (~10% of the function), the sret write of the `Result<(Value, Value), JsError>` pair (`mov %rax,0x8(%rdi)`, 6%), and the Number path's `Value::Number` NaN canonicalisation (~33%) all paid per numeric `++`/`--`; the register-leaf arms (`LeafOp::UpdateReg`/`UpdateAcc`) already had the inline f64 fast path.
- Change (`crates/runtime/src/ir/vm.rs`): `update_value` is now a `#[inline]` wrapper holding the Number fast path (`as_number`, ±1.0, `Value::Number(number + delta)`, returning `(*old, new)`) and delegates the ToNumeric/BigInt body to `#[inline(never)] update_value_slow`; signatures and all callers unchanged. `Step::UpdateLocal` and the `cold_member` Inc/Dec arms now run the number case inline like the leaf ops; non-Number updates pay one extra call.
- Deterministic A/B (base `/root/slag-memname` = `7e8684f1`, cand `/root/slag-upd`, interleaved): navier-stokes jitless instructions 110.440B -> 107.892B (-2.31%), cycles 22-24B -> 20.8-21.0B; gbemu jitless 63.405B -> 62.943B (-0.73%); deltablue jitless -0.15%, box2d -0.09%, richards -0.05%, raytrace -0.03%, earley-boyer -0.02%; default tier deltablue flat, box2d -0.24%, navier-stokes flat (the bimodal 15.77/15.88B pair appears on both binaries). Raytrace jitless cycles ran +2.4% over 4 pairs with instructions -0.03% — the release-layout swing the protocol warns about, not a verdict.
- Gates: fmt, clippy (workspace, fuzz, both quickjs skins), deny; `cargo test --locked --workspace` 56 suites; test262 language 23726 / built-ins 23821 / annexB 1086 / intl402 3365; gc-stress 33/33 + 25/25; corpus 83 rows five modes `mismatches=0`.

## 2026-12-26 — interpreter array element read: drop the dead dense-path value-cell write

- Profile (navier-stokes `--jitless`, release instruction sampling at `8f3cb03b`): `get_member_computed` 11.1%, `array_element_get` 3.9% self, of which the dense branch's tail — `array_element_index(id, index)` + the 32-byte `array_element_value_cells` `set` — was ~2.0% of the run. The cell is only read in `array_element_get`'s non-dense branch; while an array is dense every read takes the buffer path, and `JsObject::spill_dense_array` ends with `bump_generation`, so a cell written while dense fails the `cell.generation == object.generation()` validation after any spill. The dense-path write is dead work.
- Change (`crates/runtime/src/ir/vm.rs`, `crates/runtime/src/ir/cells.rs` doc): remove the value-cell writes from the dense branches of `array_element_get` and `resolve_array_element`; the dense branch returns the buffer slot directly. The non-dense writes, the cell type and its trace stay (the spilled-array path still uses them).
- Rejected companion (`get_member_computed` single-decode restructure): one `match object.kind()` for the numeric array/typed-array/string shortcuts plus an `array_element_get_handle` helper. Measured with both changes: navier-stokes jitless +0.23% (LLVM materialised `canonical_index`'s Option into a register and ran the receiver-kind dispatch before the helper call, ~14 extra instructions per plain-array hit, +2.1B in `get_member_computed` against -2.2B in the helper), while gbemu jitless gained -0.72% (typed-array receivers skip the failed array probe). With only the dead-write removal: navier -1.49%, gbemu -0.10%. The typed-array path's redundant probe is a separate follow-up.
- Deterministic A/B (base `/root/slag-upd` = `8f3cb03b`, cand `/root/slag-elem`, interleaved): navier-stokes jitless instructions 107.892B -> 106.287B (-1.49%), cycles 20.2-21.0B -> 19.7-19.9B; deltablue jitless 264.50B -> 264.35B (-0.10%), box2d 45.208B -> 45.156B (-0.11%), gbemu 629.42B -> 628.82B (-0.10%), earley-boyer -0.05%, richards/raytrace flat; default tier deltablue 124.405B -> 124.222B (its known bimodal modes), box2d/navier flat. Deltablue jitless cycles ran +9% with instructions -0.10% (release-layout swing; instructions are the referee).
- Gates: fmt, clippy (workspace, fuzz, both quickjs skins), deny; `cargo test --locked --workspace` 56 suites; test262 language 23726 / built-ins 23821 / annexB 1086 / intl402 3365; gc-stress 33/33 + 25/25; corpus 83 rows five modes `mismatches=0`.

## 2026-12-26 — RegExp P2: resolve property predicates to ranges at compile time

- Plan: `.agents/notes/regexp-performance.md` P2 (all note claims verified against the tree in `b5368220`). At match time `class_membership`/`class_matches` looked up any property predicate (`\p{...}`, `\P{...}`: General_Category, Script, Script_Extensions, Binary) through `predicate_ranges`, which locks the process-global `PREDICATE_CACHE` mutex and clones the cached `Arc<Vec<(u32,u32)>>` per character.
- Change (`crates/regexp/src/parse.rs`, `crates/regexp/src/engine.rs`): `compile_pattern` runs `resolve_class_predicates` on the parsed `Node` after `coalesce_repeats` and before `search_prefilter`; a class whose predicate is not `Digits`/`Word`/`Space` gets `class.ranges = predicate_ranges(pred).to_vec()` and `predicate = None` (exact: both match-time arms test `ranges_contain` on the same ranges after the same optional canonicalization; `negated`/`fold`/`strings` stay). `validate_pattern` is untouched (no resolution for a discarded literal program). A test-only `predicate_ranges_lookups` counter proves zero cache lookups at match time in both engines (`property_predicates_never_hit_the_cache_at_match_time`).
- Harness (`cargo test -p regexp --release --test perf -- --ignored --nocapture`, auto mode): `unicode /\p{L}+/u on 20k` 729,900 -> 245,000 ns/iter (-66%); `class repeat /[a-zA-Z_0-9]+/ 50k` flat (217.5k -> 219.1k ns/iter); new `word repeat /\w+/ on 1M` row 4.46 ms/iter. `cargo test -p regexp` 53 tests pass (52 + 1) in all three seam modes.
- Gates: fmt, clippy (workspace, fuzz, both quickjs skins), deny; `cargo test --locked --workspace` 56 suites; test262 language 23726 / built-ins 23821 / annexB 1086 / intl402 3365; gc-stress 33/33 + 25/25; corpus 83 rows five modes `mismatches=0`.

## 2026-12-26 — RegExp P3: ASCII fold tables and the non-surrogate fast path

- Plan: `.agents/notes/regexp-performance.md` P3. `canonicalize` called `unicode::simple_case_fold` / `non_unicode_canonicalize` (a match chain then `char::to_lowercase`/`to_uppercase` iterator work) for every character in folded patterns; `crux_code_point_at` was a non-inline call per `/u` character read.
- Change (`crates/regexp/build.rs`, `crates/regexp/src/{engine.rs,lib.rs}`): `build.rs` emits `ASCII_FOLD_UNICODE`/`ASCII_FOLD_LEGACY` `[u32; 128]` from the same `unicode` functions; `canonicalize` is `#[inline]` and indexes the table for `cp < 0x80`; `crux_code_point_at` is `#[inline]` with the non-surrogate branch first. `read_char`/`read_char_at`/`advance_string_index` are not forced inline (marking them `#[inline]` regressed the non-fold rows in measurement). `literal_ascii` in P3 deferred: legacy reads already widen one unit and the surrogate fast path covers `/u` without a per-`Regex` flag. New tests `ascii_fold_tables_match_the_unicode_functions`, `code_point_at_handles_surrogates_and_non_surrogates`; `generated_fold_tables_match_a_runtime_scan` still passes.
- Scratch A/B (P2 `21c2a0ad` vs this commit, interleaved 5-sample min, auto mode): `/a+/i` on 200k 1,516k -> 478k ns/iter (-68%); `/a+/` on 200k 510k -> 473k (-7.5%, layout); `[a-zA-Z_0-9]+` 50k +3.5%, `/\w+/` on 1M +6%, `/\p{L}+/u` +2-3% (layout-scale swings, unchanged paths); `/abcdefghij/i` at end of 100k flat (prefilter-dominated).
- Gates: fmt, clippy (workspace, fuzz, both quickjs skins), deny; `cargo test --locked --workspace` 56 suites; `cargo test -p regexp` 55 tests in all three seam modes; test262 language 23726 / built-ins 23821 / annexB 1086 / intl402 3365; gc-stress 33/33 + 25/25; corpus 83 rows five modes `mismatches=0`.

## 2026-12-26 — RegExp P1: reuse the VM scratch across search positions and calls

- Plan: `.agents/notes/regexp-performance.md` P1. Every anchored attempt in the general VM built a fresh `visited_inline`/`visited_heap`/`generation`, `SmallStack` lists and a materialized `Caps` buffer; a pattern with more than 64 instructions allocated and zeroed a `visited` `Vec` at every failing candidate position.
- Change (`crates/regexp/src/vm.rs`): `VmScratch` (inline 64-entry visited window + heap spill, persistent generation, the three thread lists) in a thread-local `VM_SCRATCH`, allocation-free to create; `run_insts` borrows it, clears the lists at entry, bumps the generation across attempts (zeroing on `u32` wrap) and writes the level back. `Caps` gains a lazy `Zero(n)` arm (materializes `Inline`/`Heap` on the first in-range `set`). `exec_run`/`search_run` dispatch the `program.scan` path directly without the TLS and hoist the scan check out of `search_loop`, which is now the one prefilter/`advance_string_index` loop for all four entry points. Tests `lazy_zero_caps_matches_materialized_semantics`, `scratch_reuse_over_failing_positions_agrees_with_the_ast`, `the_scratch_stress_pattern_is_vm_selected_and_over_the_inline_window`; harness `allocs: P1 >64-inst VM no match` 501 -> 0 allocs/call (new rows `literal /ab/ on 100k a (fail)`, `9-capture fail 1k`).
- Scratch A/B (P3 `59f747a2` vs this, interleaved 5-sample min, forced VM): `caps9_1000` 16.1k -> 12.5k ns/iter (-23%), `wide_1000` 108.6k -> 86.2k (-21%), `ab_on_a_100k` 7.54M -> 7.36M (-2.4%), `capture_10k` flat; auto mode flat within layout noise (those rows are scan-plan or AST).
- Gates: fmt, clippy (workspace, fuzz, both quickjs skins), deny; `cargo test --locked --workspace` 56 suites; `cargo test -p regexp` 58 tests in all three seam modes; test262 language 23726 / built-ins 23821 / annexB 1086 / intl402 3365; gc-stress 33/33 + 25/25; corpus 83 rows five modes `mismatches=0`.

## 2026-12-26 — RegExp P5: boolean lane for the general VM

- Plan: `.agents/notes/regexp-performance.md` P5. `exec_end`/`search_end` (`match_end_at`, `search_end_at`, `RegExp.prototype.test`) ran the capturing VM lane: every `Save`/`Clear` cloned and materialized a `Caps` buffer whose slots were then never read (nine capture groups = eighteen slots, over the inline cap, so a heap box per attempt).
- Change (`crates/regexp/src/vm.rs`): `need_captures: bool` through `exec_run`, `run_insts`, `search_run`, `add_thread`. Boolean lane: initial buffer `Caps::Empty`, `Save`/`Clear` push `(pc + 1, caps)` untouched, `Split`/`Match`/consuming propagation go through `Caps::clone_lane` (`Empty` when false); visited marks and priority order unchanged. Scan-plan path gets `n_captures = 0` on the boolean lane (`EpsOp::Save` always succeeds; end independent of slot values). Test `boolean_lane_agrees_with_the_ast_for_large_capture_sets`; harness rows `allocs: P5 9-capture search_end_at` / `match_end_at` (0.00 allocs/call) and `9-capture boolean 1k`.
- Scratch A/B (P1 vs this, 5-sample min, interleaved, forced VM): `caps9_end_1000` 13.5k -> 9.15k ns/iter (-32%), `caps9_end_1000_hit` 2.03k -> 1.61k (-21%), `caps9_match_end_hit` 1.17k -> 0.78k (-33%); capturing `caps9_1000` flat.
- Gates: fmt, clippy (workspace, fuzz, both quickjs skins), deny; `cargo test --locked --workspace` 56 suites; `cargo test -p regexp` 59 tests in all three seam modes; test262 language 23726 / built-ins 23821 / annexB 1086 / intl402 3365; gc-stress 33/33 + 25/25; corpus 83 rows five modes `mismatches=0`.

## 2026-12-26 — RegExp P4: multi-unit literal prefix prefilter

- Plan: `.agents/notes/regexp-performance.md` P4. The prefilter only skipped positions whose first unit was outside a set, so a pattern like `/abc/` on `"a".repeat(100_000)` entered the matcher at every position (5.5M ns/iter) even though the next two units rule it out.
- Change (`crates/regexp/src/{lib.rs,parse.rs,engine.rs,vm.rs}`): `Regex::prefix: Option<Vec<u16>>` from `engine::search_prefix` — a mandatory leading run of ASCII non-folded literal tokens (>= 2 units, cap 16). `literal_walk` walks `Sequence`/`Capture`/zero-width assertions, takes `min` copies from a `Repeat { min >= 1 }` (pure-literal body; only an exact `min == max` repeat lets the run continue). Both search loops jump with `find_prefix` (first-unit scan + tail compare) between prefix occurrences and stop early when none remains; the prefix-less path is a separate `#[inline]` `search_loop_prefilter`. ASCII-only keeps `/u` surrogate boundaries safe. Tests `search_prefix_extracts_mandatory_ascii_literals`, `find_prefix_scans_from_offset`, `prefix_search_agrees_with_ast_and_vm_around_surrogates`; harness rows for `/abc/` and `/ab+c/` on 100k `a`s.
- Scratch A/B (P5 `5520cc59` vs this, 5-sample min, interleaved, auto): `/abc/` on 100k `a`s 5.48M -> 59.9k ns/iter (-98.9%), `/ab+c/` on 100k `a`s 13.8M -> 59.6k (-99.6%), `/abc/` no match 100k 98.7k -> 29.7k (-70%), `caps9_1000` 10.4k -> 399 (-96%, the captures wrap literal chars so the prefix is the whole pattern); `alt_nomatch_100k`, `wide_1000`, `capture_10k` flat (layout).
- Gates: fmt, clippy (workspace, fuzz, both quickjs skins), deny; `cargo test --locked --workspace` 56 suites; `cargo test -p regexp` 62 tests in all three seam modes; test262 language 23726 / built-ins 23821 / annexB 1086 / intl402 3365; gc-stress 33/33 + 25/25; corpus 83 rows five modes `mismatches=0`.

## 2026-12-26 — RegExp P6: measured VM selection table (alternation under an iterating repeat)

- Plan: `.agents/notes/regexp-performance.md` P6. Re-measured the AST-vs-VM split after P1-P5 (3 interleaved forced-AST/forced-VM process pairs, min of 5 samples each). Most simple shapes still favour the AST (literals 1.5-1.8x, folded literals 1.66x, boundaries 1.40x, dot/any 1.49x, bounded repeats 1.62x short, optional repeats 1.3-1.7x, sequential repeats up to 11-13x on long inputs, nested min-1 repeats 1.12-1.20x, mixed URL shape input-dependent 0.64x to 11.8x), so they stay AST.
- Change (`crates/regexp/src/vm.rs`): new third rule `has_alternation_under_repeat` (a `Repeat` with unbounded or `>= 2` `max` whose body `contains_alternate`) added to `auto_prefers_vm`; `?` repeats and alternation outside a repeat excluded. That is the shape where the AST backtracks exponentially: `(a|aa)+$` 154.6 ms -> 61.6 us on the VM, `(a|b)+` 0.71x short / 0.44x at 50k, `(?:(a)|b)*c` 0.63-0.76x. `compile_program` returning `None` still falls back to AST for backrefs, lookarounds and `\q{...}` classes. Tests `default_heuristic_picks_engine_by_shape` expanded, `alternation_under_repeat_selects_the_general_vm`, `declined_constructs_stay_on_the_ast_engine`; harness row `allocs: P6 /(a|b)+/ boolean` 0.00 (VM/auto) vs 208.00 (forced AST).
- Gates: fmt, clippy (workspace, fuzz, both quickjs skins), deny; `cargo test --locked --workspace` 56 suites; `cargo test -p regexp` 64 tests in all three seam modes; test262 language 23726 / built-ins 23821 / annexB 1086 / intl402 3365; gc-stress 33/33 + 25/25; corpus 83 rows five modes `mismatches=0`.

## 2026-12-26 — RegExp P8: table-backed predicate ranges and one-shot first-char merge

- Plan: `.agents/notes/regexp-performance.md` P8. Compiling a Unicode property predicate enumerated all 1.1M code points with per-code-point string work (`\p{Script=Greek}` paid 17.4 ms once per process), and `first_char_analysis` re-sorted the accumulated ranges on every member/alternative (`ranges_union` per union) — 8.8 us to compile `[a-zA-Z0-9_]+` with `/i`.
- Change (`crates/unicode/src/lib.rs`, `crates/regexp/src/engine.rs`): `unicode::property_ranges(name)` exposes the derived range tables; `scan_predicate` resolves General_Category (38 Table-65 abbreviations → `General_Category_-_<Long_Name>`), Script, Script_Extensions and Binary predicates from the table (with `fold_ranges(S)` for the folded case) and falls back to `scan_predicate_slow` for Digits/Word/Space or a missing name. An exhaustive release check over all 441 table-backed predicates and `0..=0x10FFFF` (plus fold checks in both modes) found 0 mismatches. `ranges_union` replaced by `merge_ranges(Vec)`; `first_char_analysis_into` accumulates into one `Vec` and merges once (folded-class 4096 cap and `None` propagation unchanged). Tests `predicate_table_ranges_match_slow_scan`, `folded_predicate_tables_match_the_slow_scan`, `first_char_analysis_matches_the_reference_sets`; harness rows `compile script greek cold`/`warm 10k`, `compile folded class 10k`.
- Scratch A/B (P6 vs this, 5-sample min, interleaved): cold `\p{Script=Greek}` compile 17.40 ms -> 63.4 us (-99.6%), `[a-zA-Z0-9_]+` `/i` compile 8.83 us -> 3.77 us (-57%), date-regex compile 2.82 us -> 2.54 us (-10%).
- Gates: fmt, clippy (workspace, fuzz, both quickjs skins), deny; `cargo test --locked --workspace` 56 suites; `cargo test -p unicode` 23 tests; `cargo test -p regexp` 67 tests in all three seam modes; test262 language 23726 / built-ins 23821 / annexB 1086 / intl402 3365; gc-stress 33/33 + 25/25; corpus 83 rows five modes `mismatches=0`.

## 2026-12-26 — RegExp P7: pool the AST matcher's choice continuations

- Plan: `.agents/notes/regexp-performance.md` P7. `push_choice` allocated an `Rc<[Task]>` snapshot of the forward path for every choice point, and the lookaround `truncate` / `FastShrink` re-arm allocated or cloned one per level; a failing lookahead-in-repeat sub-match allocated 26,409 times per call.
- Change (`crates/regexp/src/engine.rs`): `Choice.cont` is now a slot id into a per-`Matcher` continuation pool (`cont_inline` 4 slots + `cont_arena`, `cont_free` free list), each slot a reusable `Vec<Task>`; `backtrack` copies out then releases, `truncate_choices`/`clear_choices` release dropped choices (lookaround `AssertDone`, `match_at` reset). `Task::FastShrink` drops its `cont` field; a `FastShrink` resume hands its slot over in `pending_cont_slot` (released on `level <= min` and attempt reset) so shrink re-arms reuse the slot without copying. Test-only slot invariant + reuse counter + step-limit sweep in `choice_continuation_slots_are_pooled_and_released`; harness rows `allocs: P7 /(a+)+b/ fail n=30` (711 -> 166) and `allocs: P7 lookahead-under-repeat` (26,409 -> 101).
- Scratch A/B (HEAD vs this, 5-sample min, interleaved, forced AST): lookahead-under-repeat fail ab20 3.81 ms -> 1.83 ms (-52%), `(a+)+b` n=50 326 us -> 271 us (-17%), `(?:(a)|b)*c` fail n=40 248 us -> 172 us (-31%), `(a|b)+c` 242 us -> 157 us (-35%), `.*foo` 1k fail 25.2 ms -> 23.6 ms (-6%), `a*a*a*a*b` n=20 16.5 us -> 15.5 us (-6%); `cap1_10k_exec` bimodal on this host (base 39-76 us, new steady 38-40 us).
- Gates: fmt, clippy (workspace, fuzz, both quickjs skins), deny; `cargo test --locked --workspace` 56 suites; `cargo test -p regexp` 68 tests in all three seam modes; test262 language 23726 / built-ins 23821 / annexB 1086 / intl402 3365; gc-stress 33/33 + 25/25; corpus 83 rows five modes `mismatches=0`.

## 2026-12-26 — RegExp P9: one shared search loop for the AST and VM engines

- Plan: `.agents/notes/regexp-performance.md` P9. The AST engine and the VM each carried two copies of the leftmost search loop (with and without the P4 prefix jump), differing only in budget handling and the per-position attempt.
- Change (`crates/regexp/src/engine.rs`, `crates/regexp/src/vm.rs`): `engine::search_positions` + `Attempt<R> { Match, Fail, Exhausted }` is the single driver; it dispatches to `search_positions_inner<R, const PREFIXED: bool>` so the no-prefix instantiation keeps the prefilter-only loop shape (a runtime `if let Some(prefix)` regressed prefilter-heavy rows 9-25%). The body keeps the P4 prefix jump, the one-unit prefilter skip with the `/u` AdvanceStringIndex rule, the `Exhausted` early stop and end-of-input break. AST `search_loop` is a thin adapter; both VM loops deleted and `vm::search_run` calls `search_positions`. Test `search_positions_drives_the_shared_search_loop`. Interleaved A/B (P7 vs this, 5 rounds, auto/VM/AST): search rows flat (`/abc/` 100k -0.4%..+0.6%, alternation 100k -0.5%..+0.4%, `\p{L}+/u` -0.6%..+0.3%, `a+` 200k -0.1%..+0.4%, `wordrep_1m` -1.1%..-2.6%); remaining diffs are this host's layout/bimodal noise.
- Gates: fmt, clippy (workspace, fuzz, both quickjs skins), deny; `cargo test --locked --workspace` 56 suites; `cargo test -p regexp` 69 tests in all three seam modes; test262 language 23726 / built-ins 23821 / annexB 1086 / intl402 3365; gc-stress 33/33 + 25/25; corpus 83 rows five modes `mismatches=0`.

## 2026-12-26 — RegExp P8 follow-up: primitive predicate ranges and inline match (Octane `regexp` -33% wall)

- Profile (`perf record -F 299` of `/root/slag-re-p9` on the Octane `regexp` row, 36 s wall): `predicate_matches` 18.3% and `scan_predicate` 12.4% self. `parse::predicate_class`/`escape_class` call `scan_predicate` on every compile, and `Digits`/`Word`/`Space` had no fast path, so `[\w\W]` under `/i` enumerated 1.1M code points per compile (36 ms each); match-time `\d`/`\w`/`\s` classes called the out-of-line `predicate_matches` per character.
- Change (`crates/regexp/src/engine.rs`, `crates/unicode/src/lib.rs`): `predicate_base_ranges` gives exact ranges for `Digits`/`Word`/`Space`; `scan_predicate` returns them (fold = `fold_ranges(base)`, except `Word` + `/iu` = union of `fold_class(cp, true)` over the 63 base code points, the true preimage including U+212A/U+017F); `fold_ranges` short-circuits a full-space set (`[\w\W]/i`); `predicate_matches_primitive` is `#[inline]` and used by `class_membership`/`class_matches`; `is_ascii_word_char`/`is_white_space`/`is_line_terminator` in `unicode` are `#[inline]`. Exhaustive tests `primitive_predicate_ranges_match_the_slow_scan` (12 full-space modes, 0 mismatches) and `word_fold_unicode_includes_the_fold_preimage`; harness rows `word predicate /[\w]+/ bool 20k`, `compile word class fold 10k`, `compile digit class fold 10k`.
- Scratch A/B (HEAD vs this): compile `[\w\W]+` `/i` 36.1 ms -> 2.43 us per compile (-99.99%), `\w` boolean match 20k 84.6 us -> 66.1 us (-22%), `wordrep_1m_bool` -22.6%. **End-to-end Octane `regexp` row on the VM (interleaved, 2 rounds): score 45.7/45.8 pre-regexp-plan (`slag-perop2`), 44.8/44.9 after P1-P9 (`slag-re-p9`), 67.0/67.2 with this fix; wall 36.5 s -> 24.6 s.** Remaining profile: `SmallStack<Task, 8>::push` 17.3%, GC trace 5.1%, `Agent::regexp_state` 4.7%, `JsString::from_utf8` 4.6%, malloc 4.2%.
- Gates: fmt, clippy (workspace, fuzz, both quickjs skins), deny; `cargo test --locked --workspace` 56 suites; `cargo test -p unicode` 23 tests; `cargo test -p regexp` 71 tests in all three seam modes; test262 language 23726 / built-ins 23821 / annexB 1086 / intl402 3365; gc-stress 33/33 + 25/25; corpus 83 rows five modes `mismatches=0`.

## 2026-12-26 — RegExp AST task stack: shrink `Task` and inline `SmallStack` fast paths

- Profile (`perf record -F 299`, Octane `regexp` row at `/root/slag-re-p8b`): `SmallStack<Task, 8>::push` 17.3% self (plus `Choice` push 1.8%, `match_at` 3.3%, `push_choice_at` 2.8%). `Task` was 72 bytes, `SmallStack<Task, 8>` 608 bytes, and the `SmallStack` methods were out of line.
- Change (`crates/regexp/src/small_stack.rs`, `crates/regexp/src/engine.rs`): `#[inline]` on `SmallStack` `new/len/as_slice/push/pop/truncate/clear/extend_from_slice` with `push` split into an inline fast path and `#[inline(never)] push_slow`; repeat task variants now carry `repeat: &'a Node` and read inner/owned/min/max/greedy via `repeat_fields`; `FastShrink` carries `Rc<FastShrinkState>` (atom, consumed Vec, entry_pos, owned, min, base_mark) plus `level`, one allocation per `greedy_simple` invocation (same count as the old `Rc<[usize]>`). Sizes: `Task` 72 -> 32, `Choice` 96 -> 56, `SmallStack<Task, 8>` 608 -> 288, pinned by `task_and_choice_layout_is_pinned`; `fast_shrink_state_is_shared_across_rearms`. P7 alloc rows unchanged (166 / 101).
- Scratch A/B (forced AST, 5 rounds, min): `real_url_2k` 114.1 -> 72.2 us (-37%), `path_a4star_b_20` 15.5 -> 9.7 us (-37%), `nested_plus_30` 106 -> 62 us (-41%), `nested_alt_40_fail` 173 -> 92 us (-47%), `look_head_repeat_fail_ab20` 1.82 -> 1.04 ms (-43%), `anchor_50k` -25%, `caps_two_short_cap` -24%, `alt_rep_short_cap` -27%, `lit_abc_short_cap` -33%. **Octane `regexp` row on the VM (interleaved, 2 rounds): score 68.2/68.8 -> 70.6/70.6, wall 24.0 -> 23.4 s.**
- Gates: fmt, clippy (workspace, fuzz, both quickjs skins), deny; `cargo test --locked --workspace` 56 suites; `cargo test -p regexp` 73 tests in all three seam modes; test262 language 23726 / built-ins 23821 / annexB 1086 / intl402 3365; gc-stress 33/33 + 25/25; corpus 83 rows five modes `mismatches=0`.

## 2026-12-26 — RegExp runtime: cheap flag/state access, cached keys, direct builtin exec

- Profile (`perf record -F 299`, Octane `regexp` row at `/root/slag-re-task`): `Agent::regexp_state` 4.9% (full `RegExpState` clone incl. heap `flags_text` String per exec and per flag getter), `JsString::from_utf8` 4.2%, `crux::string::lookup` 1.5%, plus generic property lookup/define.
- Change (`crates/runtime/src/agent.rs`, `builtins/regexp.rs`, `builtins/string.rs`): `Agent::regexp_flags` (Copy flags) and `regexp_source`; `get_flag` instance fast path before the `%RegExp.prototype%` check; `regexp_builtin_exec` uses `regexp_match_parts` (`Rc<Regex>` + `Flags`) and passes those to `update_legacy_statics`/`regexp_match_array`; `read_last_index` calls `get_property_key` with the `PropertyKey` directly (no `lookup` + re-intern); cached interned keys via `cached_key!` + `flags_key` + `flag_entries`; key-based property access (`get_property_key`, `set_key`/`set_last_index`, `create_data_property_key`, `create_data_property_index`/`PropertyKey::from_index`); `regexp_exec` calls `regexp_builtin_exec` directly when `Get(R, "exec")` is exactly the realm's `%RegExp.prototype.exec%` intrinsic (SameValue), else the generic call. All spec-ordered observable Gets preserved.
- JS microbench `/tmp/rxbench.js` (200k iters, min of 4, `/tmp/slag-base-rt.exe` vs `/tmp/slag-rt1.exe`): exec -17%, replace -26%, global exec -20%, split -21%, flags -47%, named groups -11%, test -1.6%, new RegExp -2.4%. **Octane `regexp` row on the VM (interleaved, 2 rounds): score 69.2/69.8 -> 92.5/93.5, wall 23.6 s -> 18.6 s.**
- Gates: fmt, clippy (workspace, fuzz, both quickjs skins), deny; `cargo test --locked --workspace` 56 suites (runtime lib 1319); test262 language 23726 / built-ins 23821 / annexB 1086 / intl402 3365; gc-stress 33/33 + 25/25; corpus 83 rows five modes `mismatches=0`.

## 2026-12-26 — RegExp runtime: lazy Annex B legacy statics

- Profile (`perf record -F 299`, Octane `regexp` row at `/root/slag-re-rt1`): `AgentRoots::trace` 5.4%, `Gc<JsString>::new` 3.8%, malloc 3.3%, GC collect ~3%. Cause: `update_legacy_statics` boxed ~14 `JsString` handles (`input`, `lastMatch`, `lastParen`, `leftContext`, `rightContext`, `$1`..`$9`) with `RootScope` + `write_barrier_box` on every successful RegExpBuiltinExec, even when no legacy slot is ever read.
- Change (`crates/runtime/src/realm.rs`, `builtins/regexp.rs`): `RegExpLegacy` stores `input: Option<Value>`, `source: Option<Value>` (the last match's input string, traced), `spans: LegacySpans` (whole span, `$1`..`$9`, `last_paren`) and `capturing_groups`; `update_legacy_statics` records spans with zero allocations; `legacy_static_getter` materializes only the requested slot from `source` on read (undefined before any match, `""` for missing captures/no-group `lastParen`, input setter touches only the input slot). `regexp_builtin_exec` builds the input string handle once and shares it between the legacy `input`/`source` and the result array's `input` property. Tests `legacy_regexp_statics_materialize_from_the_last_match`, `legacy_regexp_statics_ignore_failed_matches_and_input_writes`, `legacy_regexp_statics_track_successive_matches`.
- JS microbench `/tmp/rxbench.js` (200k iters, min of 4, `/tmp/slag-rt1.exe` vs `/tmp/slag-rt2.exe`): exec -12%, replace -16%, global exec -25%, split -35%, named -28%, split_cap -31%, legacy-row -19%; test/flags/new_regexp flat within noise. **Octane `regexp` row on the VM (interleaved, 2 rounds): score 91.7/92.2 -> 118/118, wall 18.9 s -> 14.9 s.**
- Gates: fmt, clippy (workspace, fuzz, both quickjs skins), deny; `cargo test --locked --workspace` 56 suites (runtime lib 1322); test262 language 23726 / built-ins 23821 / annexB 1086 / intl402 3365; gc-stress 33/33 + 25/25; corpus 83 rows five modes `mismatches=0`.

## 2026-12-26 — RegExp runtime: fill match result arrays with `dense_append_fresh`

- Profile (`perf record -F 299`, Octane `regexp` row at `/root/slag-re-rt2`): `regexp_match_parts` 4.2%, `ordinary_property_lookup` 2.3%, `ordinary_get_own_property`/`get_own_property_key` 2.4%, `validate_and_apply` 1.0%, `dense_index_define` 0.84%. `regexp_match_array` defined each capture with `create_data_property_index` (per-element dense write barrier, length mirror and generation bump) and `pair_array` did the same for two first elements.
- Change (`crates/runtime/src/builtins/regexp.rs`): build the result array, the `d`-flag `indices` array and pair arrays empty, append each element with `JsObject::dense_append_fresh(i, value)` (checks fresh dense shape, barrier + push + authoritative length, no allocation so the array itself roots the element), fall back to `create_data_property_index` per element if it returns false, then `publish_dense_length()` once (mirror + generation). String keys `index`/`input`/`groups`/`indices` are defined after the fill; own-property order is unchanged (integer indices ascend first, then string keys in insertion order). Test `exec_result_array_shape_attributes_and_order` checks names/order/descriptors/indices shape; `/tmp/rxshape.js` output identical to the baseline binary (also under `--gc-stress` / `--nursery-stress`).
- Measurement: local rxbench flat within the host noise floor (exec -0.9%, replace +0.5%, exec_g +3.2%, untouched rows up to +3.3%); **Octane `regexp` row on the VM (interleaved, 3 rounds): rt2 wall 15.04/15.46/14.99 (score 118/114/117) vs rt3 wall 14.95/14.98/14.77 (score 119/118/120)** — a small median gain, kept for the removed per-element mirror/generation work.
- Gates: fmt, clippy (workspace, fuzz, both quickjs skins), deny; `cargo test --locked --workspace` 56 suites (runtime lib 1323); test262 language 23726 / built-ins 23821 / annexB 1086 / intl402 3365; gc-stress 33/33 + 25/25; corpus 83 rows five modes `mismatches=0`.

## 2026-12-26 — RegExp runtime: spans fast path for @@replace/@@match/@@split

- Profile (`perf record -F 299`, Octane `regexp` row at `/root/slag-re-rt2`): runtime share spread over `regexp_match_parts` 4.2%, `ordinary_property_lookup` 2.3%, `ordinary_get_own_property`/`get_own_property_key` 2.4%, hashbrown gets 1.2%, `validate_and_apply` 1.0%, `dense_index_define` 0.84%, malloc 2.5%. In `@@replace`, global `@@match` and `@@split`, each intrinsic `regexp_exec` built the full match result array and the protocol read it back through generic Gets, only to produce strings.
- Change (`crates/runtime/src/builtins/regexp.rs`): split the match core into `regexp_match_spans`; `regexp_builtin_exec_spans` returns `ExecSpans { spans, compiled }` (no array/indices, legacy statics still updated with one input handle); `regexp_exec_outcome` performs `Get(R, "exec")` every iteration, returns `Spans` for the intrinsic (or non-callable) path and `Custom(Option<Value>)` for overridden `exec`; the three protocol loops derive matched/index/captures/named groups (`named_groups_object`, shared with `regexp_match_array`) from spans on the intrinsic path and keep all generic Gets for `Custom` results. Non-global `@@match`, `exec`, `@@search`, `matchAll` unchanged. Tests `protocol_spans_path_handles_named_groups_and_unmatched_captures`, `protocol_custom_exec_stays_on_the_generic_path`, `protocol_matches_update_legacy_statics`, `non_global_match_returns_the_result_array`.
- JS microbench `/tmp/rxbench.js` (200k iters, min of 4, `/tmp/slag-rt3base.exe` vs `/tmp/slag-rt4.exe`): replace -29%, split -48%, named_replace -44%, named_split -55%, legacy-row -14%; unrelated rows within ±5% noise. **Octane `regexp` row on the VM (interleaved, 2 rounds): score 113/116 -> 126/126, wall 15.2-15.9 s -> 14.05 s.**
- Gates: fmt, clippy (workspace, fuzz, both quickjs skins), deny; `cargo test --locked --workspace` 56 suites (runtime lib 1327); test262 language 23726 / built-ins 23821 / annexB 1086 / intl402 3365; gc-stress 33/33 + 25/25; corpus 83 rows five modes `mismatches=0`.

## 2026-12-26 — runtime: mix ids in `IdentityHasher` (hashbrown's 7-bit fingerprint)

- Profile (`perf record -F 299`, Octane `regexp` row at `/root/slag-re-rt4`): `regexp_match_parts` 7.35% self, which is the inlined `Agent::regexp_program` lookup in `IdMap<RegExpState>` (`HashMap<u64, V, BuildHasherDefault<IdentityHasher>>`). `IdentityHasher` returned the raw u64 id; hashbrown uses the low bits for the bucket index and the top 7 bits as the SIMD control-byte fingerprint, so small sequential ids all had fingerprint 0 and every occupied slot in a probe group matched and was key-compared across the entry stride (~100 bytes for `RegExpState`).
- Change (`crates/runtime/src/agent.rs`): `IdentityHasher` now applies splitmix64's finalizer (`mix64`, extracted and shared with `MixHasher`), with a `fold_bytes` helper for the byte-oriented `write` path; `write_u64`/`write_u32`/`write_usize` agree and equal keys hash equal. `IdMap` doc updated (non-cryptographic mix). Test `identity_hasher_spreads_sequential_ids` (0..1000 ids give >100 distinct top-7-bit fingerprints and >500 distinct low-16-bit values).
- Note: `regexp_data` has no dead-object reaping, so the map keeps growing with every RegExp ever created (including one per `split` call), which is also why the rxbench map-size rows swing so much — a follow-up slice should reap dead entries like `generators`/`array_iter_data` do.
- Octane `regexp` row on the VM (interleaved, 2 rounds): score 126/126 -> 134/134, wall 13.93/13.94 s -> 13.49 s.
- Gates: fmt, clippy (workspace, fuzz, both quickjs skins), deny; `cargo test --locked --workspace` 56 suites (runtime lib 1328); test262 language 23726 / built-ins 23821 / annexB 1086 / intl402 3365; gc-stress 33/33 + 25/25; corpus 83 rows five modes `mismatches=0`.

## 2026-12-27 — runtime: reap dead RegExp states on GC sweep

- Profile/observation (`perf record -F 299`, Octane `regexp` row at `/root/slag-re-rt5`): `AgentRoots::regexp_data` never removed entries for dead RegExp objects, so every `new RegExp` and every `@@split` call (which creates a per-call sticky splitter RegExp) left an entry behind forever; the table traces `source` and `constructor`, so both the map and the traced root set grew without bound and lookups walked ever-larger maps.
- Change (`crates/runtime/src/builtins/regexp.rs`, `crates/runtime/src/agent.rs`, `crates/runtime/src/snapshot.rs`): `RegExpState` gains `object_addr: usize` set from `object.as_any().addr()` in `regexp_initialize` and the snapshot builder (`0` = never pruned, no box lives at 0). `AgentRoots::reap_dead_regexps(&self, dead)` retains states with `object_addr == 0` or an address not in the sweep's swept-address list; `has_regexps` (self + live agents) is computed in the sweep block and also triggers the `swept_addrs` sort, mirroring `reap_dead_iterators`/`reap_dead_generators`. A RegExp still reachable through roots (incl. a `RootScope`) is marked and never pruned; `compile` replaces the state under the same object address. Tests `dead_regexps_are_reaped_while_a_live_one_keeps_its_state` and `a_regexp_held_by_a_root_scope_is_not_reaped`.
- Reported JS microbench rows (200k iters, min of 4, rt5 vs rt6): new_regexp -52%, named_replace -51%, legacy -49%, named_split -46%, named -34%, split_cap -28%, split -13%, flags -11%; memory ~12x lower on a loop creating 200k unique RegExps.
- **Octane `regexp` row on the VM (interleaved, 3 rounds): score 129/131/131 -> 144/144/150 (median 131 -> 144, +9.9%); wall 13.89/13.83/14.12 s -> 11.81/12.22/12.20 s (median 13.89 -> 12.20 s, -12.2%).**
- Caveat (inherited from iterator/generator reaping): an incremental collection's `swept_addrs` covers only the slices swept in that call, so a state whose object was swept in an earlier slice is dropped on the next full collection; the `swept_addrs` sort runs on any collection with a non-empty regexp/iterator/generator table (the common no-table collection skips it).
- Gates: fmt, clippy (workspace, fuzz, both quickjs skins), deny; `cargo test --locked --workspace` 56 suites; test262 language 23726 / built-ins 23821 / annexB 1086 / intl402 3365; gc-stress 33/33 + 25/25; corpus 83 rows five modes `mismatches=0`.

## 2026-12-27 — regexp AST matcher: sequence runner executes inline elements without per-element tasks

- Profile (`perf record -F 299`, Octane `regexp` row at `/root/slag-re-rt6`; instruction-level `perf annotate`, binary has symtab only): `Matcher::match_at` 39.2% self, `push_choice_at` 5.4%, `regexp_match_spans` 2.0%. Inside `match_at`, ~66% of self samples land on the 32-byte `Task` push into the inline task stack, and the `Task::SeqElem` handler alone is ~42%: for every element of a `Node::Sequence`, it pushed `Task::SeqElem(nodes, i+1)` and `Task::Node(&nodes[i])` and returned to the dispatch loop.
- Change (`crates/regexp/src/engine.rs`): the `Task::SeqElem` arm loops over the sequence. Inline nodes (`Empty`, `Char`, `Any`, `Start`, `End`, `WordBoundary`, `NotWordBoundary`, `Class` without string members) execute via `step_node` inline with one counted step each and no task pushes; a structural node pushes the remaining `SeqElem(nodes, i+1)` and calls `step_node(node)` directly (no `Task::Node` push). `run` returns `None` immediately when a failed dispatch came from budget exhaustion so it never backtracks on a budget stop. `is_inline_node` helper; reverse-direction indexing (lookbehind) preserved. Tests `sequence_runner_matches_literals_mixed_nodes_and_lookbehind`, `sequence_runner_runs_inline_nodes_without_tasks_and_stops_on_budget`; the budget-sweep slot invariants test still passes.
- **Octane `regexp` row on the VM (interleaved, 3 rounds): score 129/148/147 -> 166/167/174 (median 147 -> 167, +13.6%); wall 12.03/13.42/11.89 s -> 10.78/10.61/10.78 s (median 12.03 -> 10.78 s, -10.4%).** Candidate faster in all six runs.
- Gates: fmt, clippy (workspace, fuzz, both quickjs skins), deny; `cargo test --locked --workspace` 56 suites (regexp 75 tests in default, `SLAG_REGEXP_VM=0` and `SLAG_REGEXP_VM=1`); release perf harness `perf` (alloc rows unchanged: 166 / 101); test262 language 23726 / built-ins 23821 / annexB 1086 / intl402 3365; gc-stress 33/33 + 25/25; corpus 83 rows five modes `mismatches=0`.

## 2026-12-27 — regexp AST matcher: remove Task::Node and inline capture bodies

- Profile (`perf record -F 299`, Octane `regexp` row at `/root/slag-re-rt7`; `perf annotate` of `step_node`): `Matcher::match_at` 18.55% self, `Matcher::step_node` 11.36% self (outlined after the previous slice), `push_choice_at` 5.54%. Inside `step_node`, the `Node::Capture` arm pushes `Task::CaptureClose` (5.08% global) and `Task::Node(inner)` (3.16%); `match_at`'s per-attempt root `Task::Node` push is 3.94%.
- Change (`crates/regexp/src/engine.rs`): removed `Task::Node` from the task enum and dispatch; `GreedyRepeat` (non-simple), `LazyRepeat`, `LazyIterate`, `assert_start` and `Capture` call `step_node` directly after pushing their follow-up tasks; `match_at` counts the root step, checks the budget, and runs the root program directly (on failure: return None if exhausted, else `backtrack` then `run`). `is_inline_node` now recurses through `Capture` and all-inline `Sequence` (parser wraps capture bodies in a sequence); a capture with an inline body matches it and commits the normalized span once, with no empty pre-set and no `CaptureClose` (inline nodes read no captures and push no tasks/choices; backtracking rolls captures back to the mark); `Sequence` executes `run_inline_sequence` when all elements are inline; `step_inline_node` counts one budget step per inline element and stops with `exhausted` on limit. Tests `inline_capture_bodies_run_without_tasks`, `structural_capture_bodies_backtrack_and_preserve_spans`; budget-sweep slot test still passes.
- **Octane `regexp` row on the VM (interleaved, 3 rounds): score 172/169/167 -> 183/182/173 (median 169 -> 182, +7.7%); wall 10.29/10.39/10.54 s -> 9.66/10.25/10.13 s (median 10.39 -> 10.13 s, -2.5%; min 10.29 -> 9.66 s, -6.1%).** Candidate faster on score and wall in all three interleaved rounds.
- Gates: fmt, clippy (workspace, fuzz, both quickjs skins), deny; `cargo test --locked --workspace` 56 suites (regexp 77 tests in default, `SLAG_REGEXP_VM=0` and `SLAG_REGEXP_VM=1`); release perf harness `perf` (alloc rows unchanged: 166 / 101); test262 language 23726 / built-ins 23821 / annexB 1086 / intl402 3365; gc-stress 33/33 + 25/25; corpus 83 rows five modes `mismatches=0`.

## 2026-12-27 — regexp AST matcher: inline the leaf `is_inline_node` check

- Profile (`perf record -F 299`, Octane `regexp` row at `/root/slag-re-rt8`): `is_inline_node` 3.18% self: recursive, so never inlined, and called out of line per sequence element from the `SeqElem` loop, `Sequence` prescan and `Capture` check.
- Change (`crates/regexp/src/engine.rs`): `is_inline_node` is now a shallow `#[inline]` predicate for the leaf variants and `Class`; `Capture`/`Sequence` delegate to the out-of-line recursive `is_inline_compound`. No behavior change; 77 regexp tests pass in all three seam modes.
- Octane `regexp` row on the VM (interleaved, 3 rounds): rt8 174/188/189 vs rt9 178/178/188, wall medians 10.43 s vs 10.42 s — **no measurable row change** (statistic sign flips); kept for the removed per-element call.
- Gates: fmt, clippy (workspace, fuzz, both quickjs skins), deny; `cargo test --locked --workspace` 56 suites; release perf harness `perf` (alloc rows unchanged: 166 / 101); test262 language 23726 / built-ins 23821 / annexB 1086 / intl402 3365; gc-stress 33/33 + 25/25; corpus 83 rows five modes `mismatches=0`.

## 2026-12-27 — regexp AST matcher: pool FastShrinkState so Task is Copy

- Profile (`perf record -F 299`, Octane `regexp` row at `/root/slag-re-rt8`): `Matcher::backtrack` 8.88% self, with ~3.15% in the continuation Task restore loop; `Task` was non-`Copy` because `FastShrink` held `Rc<FastShrinkState>`, so `SmallStack::extend_from_slice` cloned tasks with a per-task tag dispatch, and `greedy_simple` allocated an `Rc` plus a fresh `consumed` Vec per invocation.
- Change (`crates/regexp/src/engine.rs`, `crates/regexp/src/small_stack.rs`): pool `FastShrinkState` on the `Matcher` (`fast_shrink: Vec<FastShrinkState>`, `fast_shrink_free: SmallStack<u32, 4>`); `Task::FastShrink { state: u32, level }` carries a slot id, so `Task` and `Choice` derive `Copy`. Slots are released on chain exhaustion, on the no-chain exits of `greedy_simple`, and for dropped choices in `truncate_choices`; backtrack keeps the slot live across the re-arm, and `match_at`'s `reset_fast_shrink_pool` rebuilds the free list while keeping each slot's `consumed` Vec capacity. `SmallStack::extend_from_slice` now requires `T: Copy` (direct inline copy path + bulk spill path); `truncate`/`clear`/drop check `needs_drop::<T>()` so the VM's non-`Copy` instantiations are unchanged. Tests: `assert_fast_shrink_consistent`, `fast_shrink_slots_are_reused_across_matches`, `truncating_choices_releases_fast_shrink_slots`, `copy_extend_and_truncate_keep_the_spill_consistent`, updated `fast_shrink_state_is_shared_across_rearms`; 80 regexp tests in all three seam modes. Harness alloc row `allocs: P7 /(a+)+b/ fail n=30` 166 -> 26 per call (lookahead-under-repeat unchanged 101).
- **Octane `regexp` row on the VM (interleaved, 3 rounds): score 186/183/182 -> 192/196/192 (median 183 -> 192, +4.9%); wall 11.04/10.13/10.78 s -> 10.12/10.46/10.20 s (median 10.78 -> 10.20 s, -5.4%; min 10.13 -> 10.12 s).** Candidate wins all three interleaved pairs on score.
- Corpus 83 rows `mismatches=0`; gates: fmt, clippy (workspace, fuzz, both quickjs skins), deny; `cargo test --locked --workspace` 56 suites; release perf harness `perf`; test262 language 23726 / built-ins 23821 / annexB 1086 / intl402 3365; gc-stress 33/33 + 25/25.

## 2026-12-27 — regexp AST matcher: unified sequence runner, skip trailing no-op continuations

- Profile (`perf record -F 299`, Octane `regexp` row at `/root/slag-re-rt8`/rt10): `Task::SeqElem` pushes were the top remaining engine cost (~3.9% global in `step_node` for Sequence/Alternate, ~2.6% in `run` for the SeqElem continuation). Every `Node::Sequence` entry pushed `SeqElem(nodes, 0)` only to pop it, and the SeqElem loop pushed `SeqElem(nodes, index+1)` even when `index+1 == nodes.len()` (a no-op task; with parser-wrapped capture bodies/single-element sequences, two wasted pushes per entry).
- Change (`crates/regexp/src/engine.rs`): extracted `run_sequence_from(nodes, index)` from the `Task::SeqElem` arm; `dispatch(SeqElem)` delegates to it and `step_node(Node::Sequence)` calls it at 0 (removed the all-inline prescan and `run_inline_sequence`); a structural element pushes the continuation only when `index + 1 < nodes.len()`, otherwise runs `step_node` with no continuation. Test `sequence_runner_skips_trailing_continuation_tasks`; 81 regexp tests in all three seam modes; alloc rows unchanged (26 / 101).
- **Octane `regexp` row on the VM (interleaved, 3 rounds): score 188/187/183 -> 197/198/198 (median 187 -> 198, +5.9%; all three pairs won); wall median 10.49 -> 10.39 s.**
- Corpus 83 rows `mismatches=0`; gates: fmt, clippy (workspace, fuzz, both quickjs skins), deny; `cargo test --locked --workspace` 56 suites; release perf harness `perf`; test262 language 23726 / built-ins 23821 / annexB 1086 / intl402 3365; gc-stress 33/33 + 25/25.

## 2026-12-27 — regexp AST matcher: store Choice.resume in the continuation snapshot

- Profile (`perf record -F 299`, Octane `regexp` row at `/root/slag-re-rt11`): `Matcher::backtrack` 7.33% self, of which ~6.7% global is assembling/copying `choice.resume: Option<Task>` and pushing it onto the task stack; `push_choice_at` 2.81% (mostly the 56-byte `Choice` store); `run_sequence_from` 6.39% and `step_node` 7.01% (remaining SeqElem/CaptureClose pushes).
- Change (`crates/regexp/src/engine.rs`): every choice's resume is fixed at push time, so `snapshot_cont(resume)` appends the resume on top of the copied forward path and `Choice` becomes `{ pos, mark, cont }` (24 bytes, no lifetime). `backtrack` restores the whole slot buffer (continuation + resume), and keeps the slot as `pending_cont_slot` when the restored top task is `FastShrink`; the `FastShrink` re-arm patches the slot buffer's top task to the new level instead of pushing a resume (no snapshot copy, same slot). `truncate_choices` releases a shrink state when a dropped choice's slot top is `FastShrink`; `assert_fast_shrink_consistent` counts states from tasks and choice slot tops. `snapshot_cont` reserves `tasks.len() + 1` up front so appending the resume never causes a second Vec growth (that detail kept the lookahead alloc row at 101 instead of 142). Tests updated plus `choice_resume_tasks_restore_from_continuation_buffers`; layout pins `Choice <= 24`, `SmallStack<Choice, 4> <= 128`; 82 regexp tests in all three seam modes; alloc rows unchanged (26 / 101).
- **Octane `regexp` row on the VM (interleaved, 3 rounds): score 206/198/203 -> 217/213/206 (median 203 -> 213, +4.9%); wall 9.90/10.35/10.12 s -> 9.43/9.58/9.93 s (median 10.12 -> 9.58 s, -5.3%).** Candidate wins all three pairs on both score and wall.
- Corpus 83 rows `mismatches=0`; gates: fmt, clippy (workspace, fuzz, both quickjs skins), deny; `cargo test --locked --workspace` 56 suites; release perf harness `perf`; test262 language 23726 / built-ins 23821 / annexB 1086 / intl402 3365; gc-stress 33/33 + 25/25.

## 2026-12-27 — runtime: single-walk fast path for inherited prototype data in get_property_key

- Profile (`perf record -F 299`, Octane `regexp` row at rt11/rt12): runtime property access ~8% self (`ordinary_property_lookup` 2.30%, hashbrown property-map `get` 1.72%, `get_own_property_key` 1.51%, `ordinary_get_own_property` 1.18%, `get_property_key` 0.71%, `find_ecma_accessor` 0.68%). For an `Ordinary`/`Array` base with no own property, `get_property_key` walked the whole prototype chain once in `find_ecma_accessor` and again in crux's `get_with_receiver_key`, then read the value: `Get(R, "exec")` on a RegExp (own `lastIndex` only, `exec` on `%RegExp.prototype%`) made five own-property lookups.
- Change (`crates/runtime/src/context.rs`): on an own miss for an `Ordinary`/`Array` base, if the immediate prototype is `Ordinary`/`Array` and has an own Data property for the key, return its value directly (receiver-irrelevant, no accessor can fire, nothing further up can shadow it). Prototype accessors, exotic/proxy prototypes and misses fall through to the existing `find_ecma_accessor` + `get_with_receiver_key` path unchanged; the own-accessor behavior is preserved. Six focused tests in `context::tests` (inherited data, Array prototype, own accessor without getter shadowing, inherited getter `this`, data shadowing a further-up accessor, proxy prototype trap).
- Measurement: Octane `regexp` row on the VM (3 interleaved rounds): rt12 212/206/205 vs rt13 205/204/213 — flat within noise (medians 206 vs 205, wall 9.89 vs 10.08 s, sign flips across rounds). Deltablue/richards/splay rows also flat (same-binary score swings of 10-15% swamp it). Kept for the removed duplicate chain walk; no regression established.
- Gates: fmt, clippy (workspace, fuzz, both quickjs skins), deny; `cargo test --locked --workspace` 56 suites (runtime 1336 lib + 1 integration + 2 doc); test262 language 23726 / built-ins 23821 / annexB 1086 / intl402 3365; gc-stress 33/33 + 25/25; corpus 83 rows five modes `mismatches=0`.

## 2026-12-27 — regexp AST matcher: pack Task to 24 bytes and Choice to 16

- Profile (`perf record -F 299`, Octane `regexp` row at `/root/slag-re-rt13`): `run_sequence_from` 8.05% self (71.99% local = `Task::SeqElem` continuation push, 32-byte copy), `step_node` 7.29% (`CaptureClose` push 3.00% global), `run` 6.26%, `push_choice_at` 5.13% (`Choice` 24-byte store 3.53% global).
- Change (`crates/regexp/src/engine.rs`): narrow small non-position indices/counts to `u32` with a debug-asserting `as_u32` helper (positions `pos`/`start`/`iter_start` stay `usize`): `Task::SeqElem` index, `CaptureClose.index`, `AssertDone.mark/cut`, `ClassAdvance.len`, `FastShrink.level`; `Choice.mark` and `Choice.cont`. Sized: `Task` 32 -> 24, `Option<Task>` 32 -> 24, `Choice` 24 -> 16, `SmallStack<Task, 8>` 288 -> 224, `SmallStack<Choice, 4>` 128 -> 96; layout pins updated. No behavior change; 82 regexp tests in all three seam modes; alloc rows unchanged (26 / 101).
- **Octane `regexp` row on the VM (interleaved, 3 rounds): score 214/197/211 -> 218/221/221 (median 211 -> 221, +4.7%); wall 9.62/10.23/9.66 s -> 9.32/9.30/9.32 s (median 9.66 -> 9.32 s, -3.5%).** Candidate wins all three pairs on score and wall.
- Corpus 83 rows `mismatches=0`; gates: fmt, clippy (workspace, fuzz, both quickjs skins), deny; `cargo test --locked --workspace` 56 suites; release perf harness `perf`; test262 language 23726 / built-ins 23821 / annexB 1086 / intl402 3365; gc-stress 33/33 + 25/25.

## 2026-12-27 — runtime: pre-reserve dense array capacity for fresh RegExp result builders

- Profile (frame-pointer call-graph record of the Octane `regexp` row at rt13): allocator leaves ~9.3% of samples; under the runtime regexp builtins, `dense_append_fresh` growth in `regexp_match_array`/`pair_array` accounted for ~1.3% (malloc + realloc + free of the dense `Vec<Value>` growing from capacity 0 even though the result length is known before the fill).
- Change (`crates/crux/src/object.rs`, `crates/runtime/src/builtins/regexp.rs`): `ArraySlots::reserve_elements` (through the existing `elements_mut()` guard so the compiled append cursor and off-heap capacity account refresh on drop) and `JsObject::dense_reserve_fresh(additional)` (no-op off the dense path, never changes length or values). `regexp_match_array` reserves `result.len()` for the match array and the `d`-flag indices array; `pair_array` reserves 2. Crux tests `dense_reserve_fresh_reserves_capacity_and_keeps_the_builder_shape`, `dense_reserve_fresh_is_a_no_op_off_the_dense_path`.
- **Octane `regexp` row on the VM (interleaved, 3 rounds): score 195/205/207 -> 215/209/213 (median 205 -> 213, +3.9%); wall 10.42/10.07/9.83 s -> 9.61/9.77/9.54 s (median 10.07 -> 9.61 s, -4.6%).** Candidate wins all three pairs on score and wall; corpus 83 rows `mismatches=0`.
- Gates: fmt, clippy (workspace, fuzz, both quickjs skins), deny; `cargo test --locked --workspace` 56 suites (crux 361 lib, runtime 1336 lib); test262 language 23726 / built-ins 23821 / annexB 1086 / intl402 3365; gc-stress 33/33 + 25/25.

## 2026-12-27 — runtime: bounded entry + source-unit budget for the compiled-RegExp cache

- Profile (frame-pointer call graph of the Octane `regexp` row at rt13): the Agent compiled-regexp cache capped at 64 entries while the row evaluates 127 distinct regex literals, so the overflow patterns recompiled on every evaluation and their `Node` trees were freed when the RegExp was swept (`parse_disjunction`, `Vec<ClassMember>` growth, `drop_glue<Node>`/`cfree` under `reap_dead_regexps` and GC sweep, ~2-3% of samples).
- Change (`crates/runtime/src/agent.rs`): `MAX_CACHED_REGEXPS` 64 -> 512 plus a `MAX_CACHED_PATTERN_UNITS = 32_768` total source budget tracked in `Agent::compiled_regexp_units` (sum of UTF-16 units across distinct cached source keys, one count per key). A new key needs `len < 512` and `units + pattern.len() <= 32_768` (plus the existing 1024-unit per-source cap); already-known keys still accept new flags variants at either bound. Tests: `more_than_64_small_regexp_patterns_are_cached` (100 distinct patterns all hit), `regexp_cache_units_budget_bounds_many_long_patterns`, adapted `compiled_regexp_cache_is_bounded`; runtime 1338 lib tests pass.
- **Octane `regexp` row on the VM (interleaved, 3 rounds): score 211/201/212 -> 237/231/237 (median 211 -> 237, +12.3%); wall 9.73/10.11/9.60 s -> 8.73/8.75/8.73 s (median 9.73 -> 8.73 s, -10.3%).** Candidate wins all three pairs by a wide margin; corpus 83 rows `mismatches=0`.
- Gates: fmt, clippy (workspace, fuzz, both quickjs skins), deny; `cargo test --locked --workspace` 56 suites (runtime 1338 lib); test262 language 23726 / built-ins 23821 / annexB 1086 / intl402 3365; gc-stress 33/33 + 25/25.

## 2026-12-27 — runtime: reap regexp states without sorting the whole swept-address list

- Profile (frame-pointer call graph of the Octane `regexp` row at rt13; confirmed in rt16): `quicksort::<usize>` 1.02% inclusive, 81% of it called from `Agent::collect_with` (inlined `swept_addrs.sort_unstable()`). The sort ran whenever `has_iterators || has_generators || has_regexps`; on this row a live regexp state makes `has_regexps` true, so every collection sorted the whole swept list just to binary-search the small `regexp_data` table.
- Change (`crates/runtime/src/agent.rs`): `reap_dead_regexps(dead, dead_sorted)` keeps the binary-search path when the list is sorted, and adds an unsorted path that sorts the (smaller) state-address list, scans `dead` against it into the matching addresses, and retains states by those matches. `collect_with` counts total regexp states across agents, sorts `swept_addrs` only when iterators/generators need it or when regexp states outnumber the swept list, and passes `dead_sorted` to the regexp reapers. Test `reap_dead_regexps_sorted_and_unsorted_sweeps_keep_the_same_states` plus existing reap tests.
- **Octane `regexp` row on the VM (interleaved, 3 rounds): score 233/229/228 -> 241/225/250 (median 229 -> 241, +5.2%); wall 8.81/9.01/8.95 s -> 8.63/9.04/8.22 s (median 8.95 -> 8.63 s, -3.6%; min 8.81 -> 8.22 s).** Two pairs clear for the candidate, one roughly tied; consistent with the ~0.8-1.2% `quicksort` share plus noise. Corpus 83 rows `mismatches=0`.
- Gates: fmt, clippy (workspace, fuzz, both quickjs skins), deny; `cargo test --locked --workspace` 56 suites (runtime 1339 lib); test262 language 23726 / built-ins 23821 / annexB 1086 / intl402 3365; gc-stress 33/33 + 25/25.

## 2026-12-27 — runtime: direct RegExpCreate path for regexp literals

- Context: `eval_regexp_literal` (used by the AST literal evaluator and the IR/JIT `Step::RegExpLiteral` slow path) boxed the literal's pattern and flags into two `Handle<JsString>` values, allocated an arguments `Vec`, and called the realm's intrinsic `%RegExp%` through `function::construct`, running the full JS constructor funnel (`IsRegExp` Get, prototype Get, `ToString` coercions, `define_property_key(lastIndex)`, `compile_regexp`, `register_regexp`, then a redundant `set_last_index(0)`) on every literal evaluation.
- Change (`crates/runtime/src/builtins/regexp.rs`, `crates/runtime/src/expr.rs`): added `regexp_create_literal(agent, pattern, flags)` implementing spec RegExpCreate (22.2.3.3) directly: resolve the realm's intrinsic `%RegExp%` and `%RegExp.prototype%`, create the ordinary object with the intrinsic prototype, define `lastIndex` (shared `define_last_index` helper), compile/register through the shared `initialize_regexp_state` tail, and skip the redundant zero `Set` (fresh own writable data `lastIndex` is already 0). `eval_regexp_literal` calls it directly. Tests `regexp_literals_create_fresh_intrinsic_instances`, `regexp_literal_ignores_a_replaced_global_constructor`, `regexp_literal_does_not_read_string_match`.
- Measurement: first 3-round comparison read as a ~2% regression, but 4 fresh interleaved rounds refuted it: rt17 232/245/242/233 (mean 238.0, 8.62 s) vs rt18 232/241/238/244 (mean 238.75, 8.62 s) — **flat on the Octane `regexp` row** (within-binary spread exceeds the delta). Kept as the spec-aligned creation path; runtime 1342 lib tests pass; corpus 83 rows `mismatches=0`.
- Gates: fmt, clippy (workspace, fuzz, both quickjs skins), deny; `cargo test --locked --workspace` 56 suites; test262 language 23726 / built-ins 23821 / annexB 1086 / intl402 3365; gc-stress 33/33 + 25/25; corpus 83 rows `mismatches=0`.

## 2026-12-27 — runtime: plain-literal @@replace fast path

- Context: in `symbol_replace`'s second phase, each match built the matched `JsString`, a captures `Vec<Value>`, the named-groups object, and a `get_substitution_public` result, then called `substring` for every gap and the tail — even when the replacement is a non-functional literal containing no `$`, where GetSubstitution's result is exactly the replacement text.
- Change (`crates/runtime/src/builtins/regexp.rs`): compute `plain_replacement = !functional && replace_text has no '$'`. For `ReplaceHit::Spans` hits with a plain replacement, extract only `(start, end)` and `position`, skip the matched string/captures/groups/GetSubstitution, append the gap directly from the input slice and the replacement text directly; pre-reserve `accumulated` with `string_length` for a plain empty replacement (output is bounded by input). `ReplaceHit::Value` (custom `exec`) keeps the generic-Get path unchanged even for plain replacements, and `$` templates keep `get_substitution_public`. Gap/tail `substring` calls in the general path are also replaced by direct source-slice appends (same clamping). Tests `replace_plain_literal_skips_match_materialization`, `replace_plain_literal_still_uses_the_generic_custom_exec_path`; existing trace-ordering test passes.
- Measurement: Octane `regexp` row on the VM (interleaved, 3 rounds): rt18 226/230/224 (mean 226.7, 9.05 s) vs rt19 217/235/230 (mean 227.3, 9.08 s) — **flat within noise** (rt19 wins 2 of 3 pairs, median +1.8% score, means tied). Kept for the removed per-hit materialization; runtime 1344 lib tests pass; corpus 83 rows `mismatches=0`.
- Gates: fmt, clippy (workspace, fuzz, both quickjs skins), deny; `cargo test --locked --workspace` 56 suites (runtime 1344 lib); test262 language 23726 / built-ins 23821 / annexB 1086 / intl402 3365; gc-stress 33/33 + 25/25; corpus 83 rows `mismatches=0`.

## 2026-12-27 — regexp AST matcher: filter non-viable alternation alternatives

- Profile (frame-pointer call graph of the Octane `regexp` row at rt13): 87% of `push_choice_at` inclusive samples from `Matcher::step_node`'s `Node::Alternate` arm, which snapshotted a choice for every alternative beyond the first even when the alternative's leading literal/class could not match the current character (the choice was created only to be popped immediately after the failed attempt).
- Change (`crates/regexp/src/engine.rs`): `alternative_viable` decides exactly for a leading `Char` (fold/unicode canonicalized) or string-free `Class` (via `class_matches`) using the first-executed atom (forward `alt.first()`, reverse `alt.last()`), and conservatively treats every other leading node (anchors, captures, repeats, backrefs, empty alts, string classes) as viable. The Alternate arm pushes choices only for viable alternatives beyond the first in reverse order, runs the first viable alternative directly via `run_sequence_from` (counting its dispatch step), and returns false when none are viable. Test `alternation_filters_nonviable_leading_atoms`; alloc row `P7 lookahead-under-repeat` 101 -> 59 per call (P7 `(a+)+b` unchanged 26).
- Octane `regexp` row on the VM (interleaved, 3 rounds): rt19 246/239/250 (mean 245.0, 8.45 s) vs rt20 243/243/243 (mean 243.0, 8.41 s) — flat within noise; kept for the removed choices and failed attempts.
- Gates: fmt, clippy (workspace, fuzz, both quickjs skins), deny; `cargo test --locked --workspace` 56 suites (regexp 83 tests in three seam modes); release perf harness `perf`; test262 language 23726 / built-ins 23821 / annexB 1086 / intl402 3365; gc-stress 33/33 + 25/25; corpus 83 rows `mismatches=0`.

## 2026-12-28 — crux/runtime: adopt @@iterator in the shared arguments shape

- Profile (frame-pointer call graph of the Octane `raytrace` row at rt20, `/root/slag-re-rt20fp`, 7,658 samples): the arguments object lifecycle is 15.1% of samples. Creation is 12.5%, and `attach_arguments_iterator` alone is 3.15% inclusive — `well_known("iterator")` (linear name scan + heap-cell RefCell) 0.60% self, `fresh_arguments_data_define` 0.31% self, and the `Map::get_or_create_child_ref` map fork 0.40% — because the wrapper build adopts a shape of indices + `length` + `callee` and then defines `@@iterator` per object.
- Change (`crates/crux/src/map.rs`, `crates/crux/src/object.rs`, `crates/crux/src/symbol.rs`, `crates/runtime/src/function.rs`): the cached `(mapped, count)` arguments shape on the canonical Arguments empty map now includes the `@@iterator` symbol descriptor last (writable, non-enumerable, configurable), and `adopt_arguments_fields` writes the iterator value as the last inline field. The runtime resolves `%Array.prototype.values%` once and passes it into the crux creation calls (mapped create/atoms/restore, unmapped create), which report whether adoption succeeded; `finish_arguments_object` only opens a root scope and calls the define fallback when the shape did not fit `INLINE_FIELDS` (the common path now skips the second root scope too). `arguments_fast_state` accepts the new unmapped layout (iterator in the map, throwing `callee` accessor after it) as well as the vector-only fallback. Added `crux::symbol::iterator()` with a const slot index and used it for the iterator key instead of `well_known("iterator")`. Tests: `arguments_objects_adopt_the_realm_iterator_in_the_shared_shape` (descriptors, identity, `Object.getOwnPropertySymbols`, `Array.from`), the over-inline-fields fallback case, crux fast-read/shape tests updated, snapshot restore asserts the `@@iterator` join and its attributes.
- **Octane `raytrace` row on the VM (interleaved, 4 rounds): rt21 821/842/862/934 (median 852, mean 864.8) -> rt22 847/921/967/987 (median 944, mean 930.5): +10.8% median, +7.6% mean; candidate won all four pairs.** Wall is flat (4.16-4.27 s) because the benchmark is time-boxed. Corpus 83 rows `mismatches=0`.
- Gates: fmt, clippy (workspace, fuzz, both quickjs skins), deny; `cargo test --locked --workspace` 56 suites (crux 362 lib, runtime 1349 lib); test262 language 23726 / built-ins 23821 / annexB 1086 / intl402 3365; gc-stress 33/33 + 25/25; corpus 83 rows `mismatches=0`.

## 2026-12-28 — crux: share the empty-bindings ArgumentsSlots cell and trim the build roots

- Profile/context (rt20 raytrace): `Gc<ArgumentsSlots>::new` 1.27% inclusive / 1.20% self and the box drop (`drop_glue<Vec<ArgumentBinding>>` 0.85%) are charged per empty-bindings arguments object — both the mapped zero-formal wrapper and every unmapped object allocate a fresh cell they never use (`bindings` is empty, the `env` edge is dead). `RootScope::root_value` is 0.99% self across the build and the old finish scope.
- Change (`crates/crux/src/map.rs`, `crates/crux/src/object.rs`, `crates/runtime/src/snapshot.rs`): the canonical Arguments empty map now carries two canonical immutable empty-bindings cells (`mapped-empty`, `unmapped-empty`, env None) beside `arguments_shapes`, traced in `Map::trace` (Map payload stays 288 bytes; `_reserved` 19 -> 3). `mapped_arguments_object_build` and `unmapped_arguments_object_create` hand out the shared handle when `bindings` is empty and keep an owned box only when bindings carry names/env; the empty-formals create paths skip the duplicate-name scan. Build root scopes trimmed: the prototype is covered by the rooted map and `canonical_arguments_empty_map`'s own root, `env` by the rooted slots box, binding names only when non-empty. Snapshot `write_arguments` writes `NO_REF` for the dead parameter environment of an empty-bindings mapped object (the restore ignores it and the builder resolves it to the reading realm's global). Tests: `empty_arguments_objects_share_canonical_slots`, `shared_empty_arguments_slots_survive_gc_stress`, `trace_and_barrier_keep_empty_arguments_slots_reachable`.
- **Octane `raytrace` row on the VM (interleaved, 4 rounds): rt22 931/1012/1000/1016 (median 1006, mean 989.8) -> rt23 982/979/1019/1025 (median 1000.5, mean 1001.3): flat within noise (mean +1.2%, median -0.5%; pairs +5.5%, -3.3%, +1.9%, +0.9%).** Kept for the removed per-call box allocation and roots. Corpus 83 rows `mismatches=0`.
- Gates: fmt, clippy (workspace, fuzz, both quickjs skins), deny; `cargo test --locked --workspace` 56 suites (crux 365 lib, runtime 1349 lib); test262 language 23726 / built-ins 23821 / annexB 1086 / intl402 3365; gc-stress 33/33 + 25/25; corpus 83 rows `mismatches=0`.

## 2026-12-28 — runtime: deferred arguments state and the JIT live-object record

- Context (arguments/apply Phase 2, slice A): the pending elision needs a way for the legacy `Function.prototype.arguments` accessor to materialize the exact arguments object on demand from an activation that never built it, and the Cranelift `create_arguments` helper never recorded `context.arguments_object` at all (asymmetry with the interpreter's `Step::CreateArguments` handler).
- Change (`crates/runtime/src/context.rs`, `crates/runtime/src/agent.rs`, `crates/runtime/src/function.rs`, `crates/runtime/src/ir/{bytecode,cold,vm}.rs`, `crates/runtime/src/jit.rs`, `crates/jit/src/{compiler,helpers,lib}.rs`): `ExecutionContext.arguments_object` is now `ArgumentsState { Unset, Live(Value), Deferred(CallArgs) }`; `CallArgs` is an `Option<Rc<[Value]>>` slice handle (no allocation for the empty list) that `Vm::call_args` and `InlineCallFrame.call_args` now carry, so `Step::DeferArguments` (new, no payload) can record the activation's argument values on the context by cloning the handle. `Agent::activation_arguments` materializes a `Deferred` activation's exact object from the context's own function/realm/lexical environment/args (`materialize_deferred_arguments`: strict or non-simple params unmapped, sloppy simple params mapped with the `EcmaFunction.params` names), caches it back as `Live` for stable identity, and returns null after the activation returns. The JIT `create_arguments` helper now calls `record_live_arguments` like the interpreter. Nothing emits `DeferArguments` yet (slice B does); tests cover the helper, the JIT live record end to end, deferred aliasing/descriptors/identity under interpreter and `--gc-stress`, nested-call `outer.arguments`, and null after return.
- **Octane `raytrace` row on the VM (interleaved, 3 rounds): rt23 932/931/993 (median 932, mean 952) -> rt24 968/960/1013 (median 968, mean 980.3): +3.9% median, +3.0% mean, candidate won all three pairs.** No production path emits the new step yet; the gain is the shared `CallArgs` handle replacing the per-call `Vec` save/restore moves. Corpus 83 rows `mismatches=0`.
- Gates: fmt, clippy (workspace, fuzz, both quickjs skins), deny; `cargo test --locked --workspace` 56 suites (crux 365 lib, runtime 1356 lib, jit 490 lib); test262 language 23726 / built-ins 23821 / annexB 1086 / intl402 3365; gc-stress 33/33 + 25/25; corpus 83 rows `mismatches=0`.

## 2026-12-28 — runtime: elide the arguments object a body only forwards to apply

- Profile/context (rt23/rt24 raytrace): after Phase 1 the remaining arguments lifecycle was `create_mapped_arguments_object_atoms` 7.23% inclusive (build 6.22, adopt 2.66) plus `arguments_fast_read` 2.40%, plus the `do_call_apply` self time. Raytrace's `Class.create` wrappers are `function() { this.initialize.apply(this, arguments); }`: a sloppy zero-formal body whose only `arguments` use is the argArray of `apply`, building a mapped arguments object per constructed object only to have `apply` read it back.
- Change (`crates/runtime/src/ir/compile.rs`, `crates/runtime/src/ir/bytecode.rs`, `crates/runtime/src/ir/vm.rs`, `crates/runtime/src/function.rs`, `crates/jit/src/{compiler,helpers,lib}.rs`, `crates/runtime/src/jit.rs`): `ScopeInfo.deferred_arguments` is computed by `deferred_arguments_qualified` — every reference to `arguments` must be the second operand of a plain two-argument `X.apply(thisArg, arguments)` site, with at least one site; no shadowing binding, no direct `eval`, no `with`, no `.arguments` member read, no arrow/closure capture, no async/generator, and for mapped (sloppy simple-parameter) bodies no assignment to any formal anywhere in the body (including nested closures and object method bodies, which `collect_assigned_expr` now walks). Qualified bodies emit `Step::DeferArguments` at entry (records `ArgumentsState::Deferred(call_args)` on the running context, no object, no slot write) instead of `Step::CreateArguments`, and each site compiles to `Step::CallApply { argc: 1, kind: ApplyKind::OwnArguments }` without compiling the `arguments` expression. `Vm::do_call_apply` handles `OwnArguments`: for the intrinsic `apply` it forwards the activation's `call_args` straight into the direct-call layout (or, if the legacy accessor or an earlier shadowed apply already materialized the object, forwards from `create_list_from_array_like(argumentsObj)`), and for a shadowed `apply` it materializes the real arguments object on demand via `ensure_activation_arguments` and calls the resolved function with it. The JIT lowers `OwnArguments` through the existing `CallApply` helper (kind code 2); no machine fast path (the previous path for an arguments object also went through that helper). Tests: compile classification/disqualification in `eval.rs`; values/this/return/zero/one/many args, `new`, recursion, shadowed own/prototype apply, non-callable TypeError, legacy accessor identity, disqualifications keeping the real mapped object, gc-stress in `builtins/function.rs`; JIT lowering and execution tests in `crates/jit/src/lib.rs`.
- **Octane `raytrace` row on the VM (interleaved, 4 rounds): rt24 971/953/897/1052 (median 962, mean 968.3) -> rt25 1226/1210/1210/1238 (median 1218, mean 1221.0): +26.6% median, +26.1% mean; wall 4.2 s -> 3.1 s.** Program total, same session rt21 vs rt25 (3 rounds): rt21 1023/1037/919 (median 1023, mean 993) -> rt25 1307/1310/1207 (median 1307, mean 1274.7), **+27.8% median / +28.4% mean**. Frame-pointer profile at rt25 (`/tmp/ray25fp.perf`, 7,693 samples): no `create_mapped_arguments_object*`, `adopt_arguments_fields`, `arguments_fast_read` or `attach_arguments_iterator` above 0.2% (arguments lifecycle was 15.1% at rt20); `record_arguments_state` 0.84% self and `do_call_apply` 1.16% self remain. Corpus 83 rows `mismatches=0`.
- Gates: fmt, clippy (workspace, fuzz, both quickjs skins), deny; `cargo test --locked --workspace` 56 suites (crux 365 lib, runtime 1364 lib, jit 494 lib); test262 language 23726 / built-ins 23821 / annexB 1086 / intl402 3365; gc-stress 33/33 + 25/25; corpus 83 rows `mismatches=0`.

## 2026-12-28 — runtime: make the lane/body stats hooks inert when disabled

- Profile (frame-pointer, `/root/slag-re-rt25fp`): `jit::lane_stats::begin` 1.02% self deltablue / 1.37% richards and `body_stats::on` per call, though `SLAG_LANE_STATS`/`SLAG_BODY_STATS` are off — the off-state went through a non-inlined call returning a 3-field tuple via sret (~70% of its samples were prologue/epilogue and tuple stores).
- Change (`crates/runtime/src/jit.rs`): `lane_stats::on()` and `body_stats::on()` are `#[inline(always)]` single relaxed state loads with the env read in a `#[cold] #[inline(never)] init_from`; `lane_stats::begin()` is `#[inline(always)]` and folds to `(false, None, None)` when off, with the tick/`rdtsc` work in a cold `begin_sampled`; `lap` is inline(always) with the counter update inside the `Some` branch. Counter semantics and dump output unchanged when the env vars are set. Tests `forced_off_makes_begin_and_lap_inert`, `cold_init_maps_an_absent_env_var_to_off`, `forced_off_makes_on_false`.
- **Octane on the VM (interleaved, 3 rounds): deltablue rt25 777/841/787 (median 787, mean 801.7) -> rt26 856/817/823 (median 823, mean 832.0): +4.6% median, +3.8% mean (2 of 3 pairs); richards rt25 935/950/941 (median 941) -> rt26 951/938/947 (median 947, mean 945.3): +0.6% median, flat within noise.** Profile at rt26fp (`/tmp/delta26fp.perf`, 6,286 samples): `lane_stats::begin` and `body_stats::on` absent from the sample list; `certified_lane_inline<false>` 12.10% self, `get_member_name` 2.53%, `save_scratch_init` 1.68%, `run_inner_inner` 1.66%, `certified_call` 1.43%, `restore_scratch` 1.30%, `leaf_call_fill` 1.25%, `chain_cell_read` 1.21%, `fill_leaf_frame` 0.97%. Corpus 83 rows `mismatches=0`.
- Gates: fmt, clippy (workspace, fuzz, both quickjs skins), deny; `cargo test --locked --workspace` 56 suites (runtime 1368 lib, jit 494 lib); test262 language 23726 / built-ins 23821 / annexB 1086 / intl402 3365; gc-stress 33/33 + 25/25; corpus 83 rows `mismatches=0`.

## 2026-12-28 — runtime: lane-minimal scratch (attempted, reverted)

- Profile (rt25fp): `Vm::save_scratch_init` 2.26% self deltablue / 2.08% richards and `Vm::restore_scratch` 1.49% / 2.54%, the cost of saving/resetting/restoring the ~120-byte, 21-field `VmScratch` (plus six stack truncations) on every lane call even when the callee body cannot touch most of those fields.
- Attempt (never committed, reverted): a per-body `ScratchUse` descriptor computed from the final step list (unknown steps -> `ALL`, `Call`/`Construct`/`TaggedTemplate` -> `IP|COMPLETION|ARGS|ARGS_BASE`, `CallFast*`/`CallApply` -> `IP|COMPLETION`, `SwitchTest` -> `SWITCH|IP`, pure arithmetic/member/get/local steps -> `EMPTY`), plus `Vm::save_lane_scratch`/`restore_lane_scratch` saving only the named fields and the lane's activation envelope (always: `stack_len`, `acc`, `globals_unshadowed`, `reg_resume`, control/env/builder flags). Tests covered the step mapping, an empty-set inert save, every declared field's round-trip, mixed nested sets, and an installed-JIT nested switch/loop call.
- Measurement: deltablue rt26 830/797/825/836 (median 827.5, mean 822.0) vs rt27 819/835/812/833 (median 826, mean 824.8): flat. richards rt26 920/688/956/866 (median 893; the 688 is an outlier) vs rt27 927/931/932/893 (median 929.5): +4.1% median, pairs +0.8% / +35% / -2.5% / +3.1% — not separable from the 5-10% row noise. Profile rt27fp vs rt26fp: `save` + `restore` self 2.98% -> 2.21% (-26%; inclusive 3.05% -> 2.32%), `certified_call` inclusive 67.64% -> 66.46% (-1.2 pt), but `certified_lane_inline` self 12.10% -> 13.78% (the mask branches and envelope work absorbed the saving); the lane family total is flat.
- Decision: the program's phase-2 gate (`rows < +2%` and `scratch block shrinks < 30%`) is met on both conditions, so the slice is reverted in full (no code kept). Conclusion recorded in `programs/certified-lane.md`: the per-call lane cost is now a set of ~1-2 pt pieces (envelope save/restore, frame fill, context build, callee validation), and the optional scratch fields are a small part because most hot bodies contain a call (CALL bits) and the envelope fields are always saved.

## 2026-12-28 — crux: advance named_version when deferred string keys materialize (member-read program phase 1)

- Context (member-read program phase 1, `programs/member-cells.md`): the compiled member/chain probes accept `named_version == 0` as proof that a receiver owns no string-named property, and the chain-map-cell hit in `Vm::member_chain_get` was re-checking own-absence with `JsObject::has_own_property_atom` (a `RefCell` borrow + linear property-vector scan; 0.74% self deltablue / 0.22% box2d, all from this call site, and 7.1%/2.0% of `Vm::get_member_name` self).
- Invariant fix (`crates/crux/src/object.rs`): auditing the proof found a hole — `JsObject::materialize_properties` rebuilt the property vector from map descriptors without advancing `named_version`, so a compiler-presized object filled through the compiled store while deferred could become non-deferred with string own keys and `named_version == 0`. `materialize_properties` now advances `named_version` when a string key is materialized; test `materializing_deferred_string_keys_advances_the_named_version`.
- Attempt (reverted): `Vm::chain_map_own_absent` dropped the scan when `props_deferred`, for Arrays with a <=1-entry vector (non-index names, dense canonical-index names declined), and for Ordinary/IntegerIndexed/function receivers with `named_version == 0`. Measured box2d rt26 1762/2003/1914/1861 (median 1887.5, mean 1885) vs rt28 1924/1881/1814/1849 (median 1865, mean 1867): flat/mean -1%; deltablue rt26 729/844/822/840 (median 833) vs rt28 805/869/848/751 (median 826.5, mean +1.2%): flat within noise. Profile rt28fp: deltablue `get_member_name` 2.53% -> 2.92% self and `has_own_property_atom` 0.74% -> 0.91% — most receivers carry named properties (`named_version != 0`) so they still scan, and the extra proof branches cost more than the skipped scan. Reverted the VM change; the crux invariant fix is kept.
- Gates: fmt, clippy (workspace, fuzz, both quickjs skins), deny; `cargo test --locked --workspace` 56 suites (crux 366 lib, runtime 1372 lib); test262 language 23726 / built-ins 23821 / annexB 1086 / intl402 3365; gc-stress 33/33 + 25/25; corpus 83 rows `mismatches=0`.

## 2026-12-28 — runtime: map-mirror divergence flag proves own-absence on the chain-map-cell hit

- Context (member-read program phase 1b): after the reverted `named_version == 0` proof, the map-keyed chain cell in `Vm::member_chain_get` still scanned the property vector with `has_own_property_atom` for every receiver that had ever defined a named property (most real objects). The map id already proves `name` is not a descriptor (the cell is recorded only for maps without it); the remaining hole is a vector-only own key.
- Change (`crates/crux/src/object.rs`, `crates/runtime/src/ir/vm.rs`): `JsObject::flags` (packed with the immutable-prototype bit; object stays 304 bytes / 320 arena class) gains `FLAG_VECTOR_DIVERGES`. Invariant: a clean, mapped, non-deferred receiver's property vector is exactly the map's descriptor list (same keys, order, count), so a matching map id plus "cell recorded for a map without `name`" proves the receiver does not own `name`. The bit is set on every audited divergence path — non-empty-map presize creation, `validate_and_apply`/`define_fresh` appends that do not end the map at the new vector slot, accessor conversion/attribute drift that drops the map, mapped deletes that drop the map, Array string keys and spilled indices, `spill_dense_array` with extras, module-namespace raw symbol push — and cleared only by an exact `materialize_properties` rebuild. `Vm::chain_map_own_absent` returns true for deferred receivers and clean Ordinary/IntegerIndexed/Array receivers (with the existing canonical-index declines for dense/spilled indices and `length`), keeps `has_own_property_atom` for diverged receivers and host objects. Tests: crux `an_aligned_define_keeps_the_vector_clean_and_a_vector_only_key_diverges`, `converting_a_mapped_key_to_an_accessor_drops_the_map_and_diverges`, `array_string_and_spilled_keys_diverge_while_a_dense_mirror_stays_clean`, `materializing_deferred_properties_sets_divergence_from_rebuild_exactness`; runtime `a_clean_named_object_uses_the_scan_free_map_chain_proof`, `a_shadowing_own_property_uses_the_exact_path_after_the_map_chain_cell`, `a_clean_array_proves_non_index_absence_and_declines_elements`, `a_deferred_and_a_materialized_receiver_still_take_the_map_chain_cell`, `exotic_receivers_keep_exact_member_reads`.
- **Octane on the VM (interleaved, 4 rounds): deltablue rt26 826/858/829/794 (median 827.5, mean 826.8) -> rt29 836/862/868/851 (median 857, mean 854.3): +3.6% median, +3.3% mean, candidate wins all four pairs.** box2d: first batch rt26 1944/1921/2113/2079 (median 2011, mean 2014) vs rt29 1942/1943/1973/2001 (median 1957.5, mean 1964.8), second batch 6 rounds rt26 1957/1905/1895/2048/1939/1973 (median 1950, mean 1952.8) vs rt29 1910/1866/1960/1878/1939/2021 (median 1924, mean 1929): box2d **~-1.5%** (the per-define flag maintenance and the dense-array canonical-index check on the interpreter-heavy read path). Profile rt29fp: deltablue `has_own_property_atom` absent from the sample list (0.74% self at rt26); `get_member_name` 2.53% -> 2.90% self and `chain_cell_read` 1.21% -> 1.64% (the proof now lives there). Corpus 83 rows `mismatches=0`.
- Gates: fmt, clippy (workspace, fuzz, both quickjs skins), deny; `cargo test --locked --workspace` 56 suites (crux 370 lib, runtime 1373 lib); test262 language 23726 / built-ins 23821 / annexB 1086 / intl402 3365; gc-stress 33/33 + 25/25; corpus 83 rows `mismatches=0`.

## 2026-12-28 — runtime: unified shape-keyed member read cell (attempted, reverted)

- Context (member-read program phase 2, `programs/member-cells.md`): `Vm::get_member_name` walks the own value cell, then `member_chain_get` (identity cell, map-keyed cell with the phase-1b own-absence proof, and a 64-byte identity re-warm), then `member_cell_get` (map/slot/proto cells), each with its own hash. Phase 2 was to add one `(map_id, name)` read cell that answers own and inherited data reads in a single probe ahead of that cascade.
- Attempt (never committed, reverted): `MemberReadCell` — 64 bytes, all-scalar, 1024 slots (64 KB boxed on `AgentRoots`), one hash `(map_id ^ name * MEMBER_MAP_HASH) & 1023`; kinds `OWN` (Ordinary map-described field/vector slot) and `PROTO` (link list + found slot + epoch); precomputed `length`/index-like flags so a hit does not re-parse the atom. Probe placed right after the `member_value_cells` probe and before `member_chain_get`/`member_cell_get`; filled from `member_cell_get_map`, the `member_cell_get`/`resolve_member_cell` vector-slot arms, the `member_chain_get` identity/map hits and `resolve_chain_cell`. Existing tables, compiled probes and `JitCallContext` pointers untouched. Tests covered own (live after in-place write), inherited (method mutation, prototype swap), shadowing/divergence declines, collisions, and exotic receivers.
- Measurement: **box2d** rt29 2013/1943/2030/1994 (median 2003.5, mean 1995) -> rt30 1918/1898/1905/1854 (median 1901.5, mean 1893.8): **-5.1% median / -5.1% mean, candidate loses all four pairs**. **deltablue** rt29 825/832/833/861 (median 832.5, mean 837.8) -> rt30 812/828/799/786 (median 804, mean 806.3): **-3.4% median / -3.8% mean, loses all four pairs**.
- Why: the unified probe was *additive* — an extra 64-byte cell lookup and branch on every read, while the existing cascade stayed for fills and misses — and its 64 KB table adds cache footprint next to the smaller identity chain table and value-cell table. It did not replace the probes it was meant to subsume nor the compiled probe contract. Reverted in full (no code kept); the program closes at its kill criterion (box2d below +1.5%).

## 2026-12-28 — jit: gate respec-driven optimizing-tier promotion by body size

- Context (respec-promotion program phase 1, `programs/respec-opt.md`): `respec_worth` (`crates/jit/src/lib.rs`) set the sticky `force_opt` on any register-tier body whose warm call site recorded enough respec hits and had a spliceable callee. The optimizing tier's splice rebuild pays on small bodies (deltablue's are 6-70 steps: default beats `SLAG_INLINE=0` by +11% and `SLAG_OPT=0` by +16%), but on box2d it promoted two non-stencil bodies (sites 154/554, 152 and 170 steps), compiled them synchronously in the opt tier (~103 ms opt assemble per run) and produced slower code (generated-JIT main samples +37/iter), then deopted on a typer guard and re-promoted via the sticky flag (2 deopts, 4 stale evictions); gbemu lost the same way (includes 122- and 82-step respec bodies, evicted 11).
- Change (`crates/jit/src/lib.rs`): `RESPEC_OPT_MAX_STEPS = 80` (documented with the measured basis) checked at the top of `respec_worth`; an over-bound body stays on the register tier. `lookup_inner` absorbs the respec generation of a refused body in place instead of evicting it (no recompile loop). Recording, `would_splice`, the shape gate and the stencil admissions are unchanged. Tests `respec_worth_accepts_a_body_at_the_step_bound`, `respec_worth_refuses_a_body_over_the_step_bound`, `cache_lookup_does_not_evict_a_respec_refused_large_body`.
- **Octane on the VM (interleaved, 4 rounds): box2d rt29 1920/1900/1960/1890 (median 1910, mean 1917.5, wall 2.43-2.46 s) -> rt31 1990/1962/2053/2061 (median 2007.5, mean 2016.5, wall 2.26-2.38 s): +5.1% median / +5.2% mean, candidate wins all four pairs. gbemu rt29 4827/4796/4711/4778 (median 4787, mean 4778) -> rt31 5067/4992/4964/5013 (median 5002.5, mean 5009): +4.5% median / +4.8% mean, all four pairs; wall 3.01-3.63 -> 2.87-2.94 s. deltablue (control, bodies unaffected): rt29 median 824 (mean 828.3) vs rt31 809.5 (818.5) — within the row's +-4% spread, 3/4 pairs within noise.** JIT diagnostics (`SLAG_JIT_STATS=1`): box2d compiled 114 -> 112, evicted 4 -> 0, deopted 2 -> 0; gbemu evicted 11 -> 9, deopted 1 (the gate-opt site, unchanged); deltablue compiled 77 both, deopted 0. Corpus 83 rows `mismatches=0`.
- Gates: fmt, clippy (workspace, fuzz, both quickjs skins), deny; `cargo test --locked --workspace` 56 suites (crux 370 lib, runtime 1373 lib, jit 497 lib); test262 language 23726 / built-ins 23821 / annexB 1086 / intl402 3365; gc-stress 33/33 + 25/25; corpus 83 rows `mismatches=0`.

## 2026-12-28 — jit: defer the optimizing-tier Cranelift assemble to workers (attempted, reverted)

- Context (respec-promotion program phase 3, `programs/respec-opt.md`): after phase 1, box2d has no opt-tier compiles left, deltablue has ~10 small respec opt bodies and gbemu 3 gate opt bodies; `compile_attempt`'s opt branch always assembled synchronously (`opt_lower::compile`, ~96 ms/run on deltablue), while the register tier already returns `Attempt::Lowered` and lets the background worker assemble.
- Attempt (never committed, reverted): split `opt_lower` at the CLIF boundary (`lower_to_clif` on the main thread, `assemble_lowered` sync), made `Attempt::Lowered(Box<LoweredBody>, bool)` carry the opt flag so `JitCache::lookup_inner` sends the opt CLIF job to the same worker queue and `finish_deferred` installs it with `used_opt` bookkeeping (falling back to `compile_register` on worker materialize failure). Tests: deferred opt body returns the sentinel and installs with `opt_compiled_count == 1`; sync path with `with_async_for_tests(0)`; end-to-end spliced body matches the interpreter. All unit gates green (jit 500 lib).
- Measurement: **deltablue** rt31 868/866/858/854 (median 862, mean 861.5) -> rt32 868/822/851/817 (median 834.5, mean 839.5): **-3.2% median / -2.6% mean, loses 3 of 4 pairs**. **gbemu** rt31 5048/4827/4977/4875 (median 4926, mean 4931.8) -> rt32 4977/4848/4694/4769 (median 4812.5, mean 4822.0): **-2.3% median / -2.2% mean, loses 3 of 4 pairs**. **box2d** flat (no opt bodies after phase 1; median 2026 vs 2010, within noise).
- Why: the synchronous opt compile is paid once at the first call and the opt-tier body then runs at full speed for the rest of the benchmark; deferring it makes the hot body execute on the fallback/register path for the duration of the worker assemble, which for deltablue's small hot bodies costs more than the compile it saved. Reverted in full (no code kept); the program closes: phase 1 landed, phase 2 skipped, phase 3 reverted.

## 2026-12-28 — runtime/jit: fold left-associative `+` chains into one string builder (splay-gc phase 1)

- Context (splay-gc program phase 1, `programs/splay-gc.md`): `GeneratePayloadTree` builds `'String for key ' + tag + ' in leaf node'` per leaf; nested `Step::Binary(Add)` allocates and copies an intermediate `Flat` string for every `+` (`JsString::concat` 10.1% inclusive, 7.5% of `malloc` callers at rt31).
- Change: `Step::AddChain { count: u8 }` (variant 240; `step_stats` variant/bucket updated) and `crates/runtime/src/expr.rs::apply_add_chain`: operands are already evaluated left-to-right on the stack, `ToPrimitive` runs left-to-right in order, and once the running value is a String every remaining operand's `ToString` appends to one `Vec<u16>` finalized once via `JsString::from_utf16_vec` (`Small` if it fits, else one `Flat`); numeric/BigInt/Symbol rules are unchanged. `crates/runtime/src/ir/compile.rs` flattens the left spine of an `Add` chain of 3+ operands only when every operand from index 2 on is hoist-safe: a non-RegExp literal, or a non-throwing identifier read (non-TDZ `Slot`, non-TDZ depth-0 `Context` not per-iteration, or `Acc`) whose every earlier operand is a plain literal (so no earlier `valueOf`/`toString` can mutate it; `this`/global/env/context-chain/TDZ reads declined; two-operand adds and parenthesized forms unchanged). The VM pops operands into an inline/spill buffer rooted for the call; the JIT lowers the step through the new `add_chain` helper (`Helper::AddChain`, four-file mirror); the optimizing tier expands it to the equivalent left-to-right `Op::Add` sequence; leaf/register tiers decline it. Tests: compile-shape positives/negatives (all-ident, unbound global, TDZ slot), differential string/number/object/BigInt/Symbol/throw-order cases, `valueOf`-mutation decline, `valueOf`/`toString` call counts, one-builder seam (`ADD_CHAIN_BUILDERS`), JIT interpreter parity and opt-tier lift.
- **Octane `splay` row on the VM (interleaved, 4 rounds): rt31 1010/1041/985/1008 (median 1009, mean 1011) -> rt33 1701/1666/1737/1665 (median 1683.5, mean 1692.3): +66.8% median / +67.4% mean; SplayLatency 3059.5 -> 3133 (flat/+2.4%).** Wall is flat (~2.95 s) because the suite's measurement loops are time-boxed. Controls (interleaved): box2d +2%, deltablue mean +1.6%, richards -1.7%, regexp +4%, gbemu +3.6%, raytrace -5.5% mean across 7 pairs (no folded hot chain there; the small dip is the cross-binary native-layout swing the perf notes warn about). Frame-pointer profile at rt33fp (`/tmp/splay33fp.perf`, 7,475 samples): `add_chain` 12.16% inclusive (`apply_add_chain` 0.19% self, `append_units` 6.92% incl, `from_utf16_vec` 3.59% incl); `concat_strings`/`JsString::concat` absent from the sample list; `malloc` self ~2.6% vs 4.35% at rt31; the GC/trace/creation stack remains (`collect_incremental` 8.9% self, `ArraySlots::trace` 4.25%, `JsObject::trace` 3.54%, `array_fast_create` 9.93% incl, `object_fast_create` 9.89% incl) for phase 2.
- Gates: fmt, clippy (workspace, fuzz, both quickjs skins), deny; `cargo test --locked --workspace` 56 suites (runtime 1380 lib, jit 499 lib); test262 language 23726 / built-ins 23821 / annexB 1086 / intl402 3365; gc-stress 33/33 + 25/25; corpus 83 rows `mismatches=0`.

## 2026-12-28 — crux: container trace fast paths and a local marker worklist (splay-gc phase 2, attempted, reverted)

- Context (splay-gc program phase 2, `programs/splay-gc.md`): at rt33fp the mark stack was `collect_incremental` 8.90% self + its shade closure 6.30%, trace containers 10.43% (`ArraySlots::trace` 4.25, `JsObject::trace` 3.54, `SmallProps::trace` 1.58, `ObjectKind::trace` 1.06), `seed_minor` closure 3.06%.
- Attempt A (container trace fast paths, `crates/crux/src/value.rs`, `object.rs`): `Value::trace_heap` uses the existing `encoded_box_address` tag-range test (exactly tags BigInt..=Function, same as the old 5-way match) and `Trace for Value` delegates to it; `ArraySlots::trace`/`trace_dirty` use it per element; `PropertyKind`/`PropSlots`/`SmallProps` share `trace_property_kind`/`trace_prop_entry`; `ObjectKind`/`JsObject` visit handle fields directly as `GcAny::as_any`. Visit order, hole/uninitialized skips, RefCell abort and borrow guards unchanged; 5 tests added (`value_trace_heap_matches_value_trace`, dense array inline/dirty, small props inline+spilled, accessor order, collector reachability). 2A measurement rt33 -> rt34 (4 rounds): rt33 median 1701 / mean 1695.3 -> rt34 median 1696.5 / mean 1687.3 (**-0.3% / -0.5%, flat**). rt34fp: trace frames 10.43% -> 9.64% (SmallProps/ObjectKind folded into Props/JsObject), ArraySlots 4.25 -> 4.33, JsObject 3.54 -> 3.55, collect_incremental + closure 15.20% -> 16.13%, seed_minor 3.06 -> 3.04.
- Attempt B (local incremental marker worklist, `crates/crux/src/heap.rs`): `collect_incremental` takes `MARK_WORK` into a local `Vec<usize>` for the slice, shades roots/children through `shade_into` without the `MARK_ACTIVE` TLS test or `RefCell` borrow, merges any TLS entries pushed by host traces, and stores the remaining list back on a non-done slice; abort clears both; 4 tests added (between-slice allocation, write-barrier shade into black object, host TLS shade merge, abort retains all). 2B measurement rt34 -> rt35 (4 rounds): rt34 median 1653.5 / mean 1665.5 -> rt35 median 1693.5 / mean 1680.5 (**+2.4% median / +0.9% mean; pairs -1.3%, -1.6%, +3.4%, +3.3%**). rt35fp: `collect_incremental` + closure 14.69% self (-9% vs rt34), trace frames 9.36%, seed_minor 2.76%; total GC+trace self ~26.8% of samples vs 25.7% at rt31 (1,963 vs 1,932 samples in fixed-time profiles) — far short of the 25% referee gate. A box-kind tag dispatch in the marker was evaluated and not taken: vtable addresses are not sound type identity, a per-box tag needs a trait const + parallel exhaustive match across crates/test types, and `GcHeader::flags` spare bits only make sense with a measured win.
- Verdict: both attempts reverted in full (no code kept). Splay rt33 vs rt35 is flat within the row's spread; the GC/trace referee is not down 25%. Program closes at the phase 2 kill criterion; phases 3-4 not opened. `cargo test -p crux` 379, workspace green, gc-stress 33/33 + 25/25 during the attempt.
