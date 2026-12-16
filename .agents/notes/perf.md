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
- **Disposition.** Reverted on the local tree and on the VM. The patch is kept
  at `scratch/t1t6.patch` (sha256 `c7681c83…`), the raw runs at
  `scratch/vm-step-compaction-{old,new}.txt`. A retry needs a lever that cuts
  per-step work (fewer executed steps through superinstructions or fused ops,
  or a cheaper lift), not a smaller step.

## 2026-12-14 — P1 as a speed lever (measured negative)

The compact stream was carried to an executable end on `feature/core-isa`: every
`Step` body lowers to a fixed-width 8-byte instruction stream with a per-body
pool and side tables, and a core interpreter runs it. It passes all four test262
areas and the corpus differential, so the comparison is like for like.

10M-iteration loops, `--jitless`, same binary, minimum of interleaved rounds:

| loop | core | Step |
|---|---:|---:|
| `s = (s + i) | 0` | 13.77 ns/iter | 11.35 |
| empty body | 10.59 | 8.13 |

Before the fusion work the arithmetic loop was 60 ns against 10. After the core
path was given the same fused register body and accumulator loop, both paths
execute the identical two dispatches per iteration and call the same leaf
runner; the residual 20 to 30% is the encoding. A `Step` carries its operands
inline, so a dispatch is one match with no decode. A core instruction carries
indices and flags, so a dispatch pays a decode and, for several ops, a side-table
lookup.

For the plan: compactness is a memory and compiler-input win, not an
interpreter-speed win. Any phase that assumes a smaller `Step` stream buys
per-op time should be rejected on this measurement. What buys per-op time is
fewer executed steps (fusion, superinstructions) or unboxed operands in the hot
ops, both orthogonal to width.

## 2026-12-14 — VM2 steady-state gate and corpus parity

Measured on the Windows host, `--jitless`, `node tools/steady/run.js --bin
target/release/slag.exe --rounds 3`, same release binary with `SLAG_VM=2` set
and unset. All six checksums match between the two paths.

| row | default ns/op | VM2 ns/op | VM2/default |
|---|---:|---:|---:|
| arith | 12.96 | 9.52 | 0.73 |
| prop_read | 2.65 | 2.11 | 0.80 |
| prop_write | 13.99 | 10.78 | 0.77 |
| call | 47.14 | 40.81 | 0.87 |
| array | 38.87 | 27.99 | 0.72 |
| string | 123.04 | 47.31 | 0.38 |

Corpus differential: all 83 `tools/corpus/workloads` rows match the default
path's stdout and exit status under `SLAG_VM=2 --jitless`; runtime lib suite
1327 passed. Corpus timings are near parity overall (geomean VM2/default 0.995)
because most rows spend their time in builtins or in the default fallback.

What moved the rows: certified script `var`s in frame slots with call flush and
reload sync (narrowed per loop, skipped for certified callees and matched
intrinsics); int32 regions extended with dense-array element reads, hoisted
own-data member reads and hoisted invariant expressions (checked overflow bails
to the boxed fallback); a leaf call lane for numeric `context_free` callees
without a frame push or round trip, plus a pinned call-site chunk cache and an
`Rc` stack root replacing per-return TLS rewrites.

Conformance on 2026-12-15: all four test262 areas are green under `SLAG_VM=2`
against the clean default baseline (same sweep command, `--batch 32 --timeout
15 --recheck-timeout 15`): language 23726/23726, built-ins 23821/23821, annexB
1086/1086, intl402 3365/3365, with zero fail, skip, crash or hang. The language
sweep first exposed 264 divergences, all fixed: scripts using `arguments` or
direct `eval` now decline VM2 and run on the default path; frame `new.target`,
parenthesized `typeof`, postfix ToNumeric results, computed-key conversion
ordering, object literal own-property/`__proto__` definition, inferred
function names, switch CaseBlock lexical scope, and pre-RHS global assignment
resolution are now implemented. Annex B sloppy block and switch function
declarations decline VM2 lowering and run on the default path as well.

The conformance opcode arms briefly regressed the steady `string` and `call`
rows (string ~65 ns/op, call ~45 ns/op) through hot-loop layout growth. Moving
cold opcode bodies out of `run_frame` into `#[cold] #[inline(never)]` helpers,
keeping the leaf-call path inline, and compiling discarded `for` updates
through the prefix path recovered string to 47.4 ns/op and call to 39.7 ns/op
(paired baseline/candidate, rounds 5).

Non-leaf VM2 calls then got a direct `this` frame slot for ordinary functions
without arrow capture (skipping the function environment and `bind_this_value`),
a direct-mapped 256-entry chunk cache used from the cold call-site miss path
for rotating closures, `GET_INDEX` lowering for computed callee members, and a
`Reference`-free non-global binding read in `load_global_slow`. Direct
single-file `SLAG_VM=2` timings improved closure_capture 345.8 to 160.1 ms
(2.16x), method_call 356.8 to 218.7 ms (1.63x), recursive_fib 245.5 to 210.8 ms
(1.16x) and construct_churn about 1.38x. Note that `--corpus` times go through
the host's default-IR `bench` call path and are insensitive to VM2 changes;
measure direct scripts with `SLAG_VM=2` for interpreter A/B.

The remaining VM2 lag on large programs is outside the steady rows: generic
non-leaf calls still take the `FrameOutcome::Call` round trip, member reads
outside int regions still probe the engine cell, and the object layout is still
416 bytes per `JsObject` (design D6). The next structural lever is the object
size split, then a template tier; the language sweep is the conformance gate
for those.

## 2026-12-15 — Object size split, slices 1-2

`JsObject` payload fell from 416 to 272 bytes (GcBox 432 to 288; arena class
448 to 288) by moving `property_index`, `private_elements`, `boxed` and
`internal_fields` into a lazy `ObjectExtras` box behind `OnceCell` and shrinking
`SmallProps` inline storage from 2 entries to 1 (`INLINE_PROPS = 1`). Ordinary
deferred/map objects and dense arrays allocate no extras box; it is created
only by private elements, boxed primitives, internal fields, or a built
property index. `INLINE_FIELDS = 8` and all JIT-read offsets are unchanged.

## 2026-12-15 — VM2 indexed element fast paths

VM2's computed element read/write fast paths only covered already-materialized
dense Array slots, so typed-array elements and lazy dense-array growth fell to
the key-string and generic property path on every access. Direct single-file
`SLAG_VM=2 --jitless` timing showed `arrays/typed_array.js` at 7.18x the
default jitless time and `arrays/index_loop.js` at 2.26x.

`get_indexed_property_reg` now serves canonical numeric keys through
`Vm::array_element_get` for Arrays and `typed_array_element_get` for
`IntegerIndexed` receivers; `set_indexed_property_reg` uses
`JsObject::array_element_write` (dense append/growth and spilled arrays) and
`typed_array_element_set`. Keys outside the default engine's
integer-`[0, 2^32)` gate, holes and non-Array/typed receivers still take the
cold generic path so prototype chains and setters keep their semantics. Int
regions accept non-BigInt typed-array receivers at `INT_CHECK_DENSE` and
`dense_int_load` reads them exactly, bailing to the boxed fallback on
out-of-range, negative or non-int32 values.

Paired timing, min of 3 alternating runs: `typed_array.js` 1681.0 → 234.0 ms
(7.18x; default jitless 208.8 ms), `index_loop.js` 357.8 → 167.5 ms (2.14x;
default jitless 147.6 ms). Corpus differential 83 files, 0 mismatches; test262
under `SLAG_VM=2` language 23726/23726 and built-ins 23821/23821; runtime lib
suite 1353 passed.

## 2026-12-15 — VM2 prototype-chain read cache

VM2's named-read fast path only served own data properties, so a read that
resolved on the prototype chain ran the full `get_property_key` chain walk on
every iteration. The default interpreter already had a validated chain cache
(`Vm::member_chain_get` / `Vm::resolve_chain_cell` in `ir/vm.rs`) that VM2 was
not using. VM2's `try_read_object_property` now falls through to
`member_chain_get` after its own-property checks, and `get_named_property_slow`
records the resolved chain with `resolve_chain_cell`. The chain cache stores the
resolution (links and slot) and re-reads the value live, keyed by receiver
generation and per-link generations, so own shadowing, intermediate shadowing,
prototype mutation, accessor conversion, `setPrototypeOf`/`__proto__` retargets
and proxy traps all invalidate or bypass it. A chain-hit value is never written
into the receiver's member value cell, which the JIT probe validates without
chain protection.

Paired timing, min of 3 alternating runs (`--jitless`, `SLAG_VM=2`):
`objects/proto_read.js` 392.1 → 132.0 ms (2.97x; default jitless 139.0 ms).
Corpus differential 83 files, 0 mismatches; test262 under `SLAG_VM=2` language
23726/23726 and built-ins 23821/23821; prototype-filtered GC-stress/verify
sweep 31/31; runtime lib suite 1354 passed.

## 2026-12-15 — VM2 global cells in nested frames

VM2 only served the global-value cell when the frame's environment was the
Global record itself, so a nested function capturing an outer binding (whose
environment chain is a declarative record before the Global record) resolved
every global read through `resolve_binding_from` and never warmed or hit the
cell. `objects/proto_read`-style parity for `globals/nested_read.js` was 2.44x
worse than default jitless.

`run_frame` now computes a per-name unshadowed mask for the chunk's global
names when the chunk creates no env of its own (`chunk.scopes.is_empty()`):
walking the entry environment chain to the Global record once, clearing the
bit of any name bound by a declarative record and refusing Object records.
`load_global_reg`/`store_global_reg` (and the superinstruction, script-slot and
intrinsic slow paths) consult the mask per name and pass the Global env record
to the cell load/store, while `load_global_slow` resolves through
`resolve_binding_from` and warms the cell for unshadowed names. Shadowed
names (captured outer bindings) still take the full resolution.

Paired timing, min of 3 alternating runs (`--jitless`, `SLAG_VM=2`):
`globals/nested_read.js` 103.2 → 43.7 ms (2.36x; default jitless 41.9 ms).
Corpus differential 83 files, 0 mismatches; test262 under `SLAG_VM=2` language
23726/23726 and built-ins 23821/23821; runtime lib suite 1355 passed. The
existing `tco-non-eval-global.js` GC-stress timeout at 15 s reproduces on the
default engine too.

## 2026-12-15 — VM2 intrinsic member calls

VM2's compiler recognized only `charCodeAt` as a builtin intrinsic; every other
recognized member call (`Math.abs/ceil/floor/trunc/sqrt`, `Array` methods,
`Map`/`Set` methods, string `indexOf`/`slice`/`split`) resolved the method and
went through `crate::function::call` on every iteration. The compiler now runs
the same member-name recognition over `INTRINSICS` as the default engine
(respecting the zero-arg and single-arg gates) and emits `CALL_INTRINSIC`, with
explicit script flush/reload ops around it instead of an imm-embedded sync
table. The executor's `CALL_INTRINSIC` arm keeps math and `charCodeAt` inline,
dispatches the remaining kinds through `call_intrinsic_fast` (mirroring
`Vm::do_call_intrinsic` and handling the shared `has`/`indexOf` identities), and
on identity mismatch falls back to VM2's own call dispatch (leaf call, pinned
chunk frame call, or generic) rather than the generic-only slow path. That
mismatch fallback keeps user methods named `get`/`has`/`set` fast.

Paired timing, min of 3 alternating runs (`--jitless`, `SLAG_VM=2`):
`math_intrinsics` 197.7 → 142.3 ms (1.39x), `map_churn` 85.6 → 60.9 ms (1.41x),
`set_churn` 111.7 → 85.7 ms (1.30x), `array_reverse` 43.3 → 23.5 ms (1.85x),
`push_pop` 1.18x, `string_indexof` 1.18x, `own_builtin_call` 1.17x; no
regressions (proto_method_call 18.6 → 19.7 ms). Corpus differential 83 files,
0 mismatches; test262 under `SLAG_VM=2` language 23726/23726 and built-ins
23821/23821; Map-filtered GC-stress/verify sweep 47/47; runtime lib suite 1356
passed.

## 2026-12-15 — VM2 apply/call and function-receiver member reads

`calls/apply_call.js` was 3.2x slower than default jitless because every
`add.apply(null, args)` resolved `Function.prototype.apply` and went through the
builtin call machinery, and because VM2's named-read fast path rejected
`ValueKind::Function` receivers (`Value::as_object` is null for functions), so
`add.apply` re-walked the prototype chain each iteration.

VM2 now compiles member calls named `apply`/`call` to `CALL_APPLY`/`CALL_CALL`
(new opcodes, with explicit script flush/reload ops). At run time the op
compares the resolved method against the realm's `apply`/`call` intrinsic:
identity match checks IsCallable on the receiver and dispatches the target
directly — `call` passes the argument registers as-is (skipping thisArg),
`apply` handles nullish argArray and takes a dense-array fast path that copies
the first params of a leaf-eligible target into the leaf scratch window; any
other shape falls back to the intrinsic builtin. Identity mismatch dispatches
the resolved method normally. Named reads now accept Ordinary/Array-kind
Function receivers through `member_read_object`, so function member reads use
the same warm cell/chain cache as objects.

Paired timing, min of 3 alternating runs (`--jitless`, `SLAG_VM=2`):
`calls/apply_call.js` 319.8 → 93.2 ms (3.43x; default jitless 112.1 ms).
Corpus differential 83 files, 0 mismatches; test262 under `SLAG_VM=2` language
23726/23726 and built-ins 23821/23821; apply-filtered GC-stress/verify sweep
9/9; runtime lib suite 1357 passed.

## 2026-12-15 — VM2 literal folds and batched object literals

VM2 compiled `[k].length` and `({ a: 1 }).a` as real allocations and defined
every object literal property through the cold `OBJECT_DEFINE` helper, so
`opcost/array_alloc.js` was 4.3x and `opcost/object_alloc.js` 2.3x slower than
default jitless. The compiler now mirrors the default engine's literal-member
folds (evaluating element/property expressions in order for side effects, then
pushing the static length or selected property value) and adds an
`OBJECT_FAST` op path that uses `crate::ir::fast_object_names` plus
`crate::ir::object_fast_create` for all-static-key data literals up to 64
properties, adopting the first `INLINE_FIELDS` fields vector-free in one shape
fork. Other literals keep the sequential `OBJECT_DEFINE` path.

Paired timing, min of 3 alternating runs (`--jitless`, `SLAG_VM=2`):
`array_alloc` 64.5 → 15.2 ms (4.24x), `object_alloc` 31.0 → 14.3 ms (2.17x),
`objects/destructure` 466.0 → 349.5 ms (1.33x), `object_spread_fresh` 64.3 →
53.7 ms (1.20x), `object_keys_fresh` 119.7 → 101.3 ms (1.18x), `spread_assign`
1.10x. Corpus differential 83 files, 0 mismatches; test262 under `SLAG_VM=2`
language 23726/23726 and built-ins 23821/23821; literal-filtered
GC-stress/verify sweep 52/52; runtime lib suite 1358 passed.

## 2026-12-15 — VM2 loop safe point, builtin dispatch, array length read

Profiling allocation-heavy VM2 rows exposed that VM2 never ran the loop
back-edge safe point the default interpreter runs, so the young generation was
not paced: `array`-creating loops let 400k young boxes accumulate before one
12.7 ms minor collection plus major sweeps, against the default engine's ~0.5
ms paced minors. GC-heavy rows were therefore 1.5-2x slower in VM2
(`Object.entries`, array literals, `objects/destructure.js`,
`builtins/object_keys.js`, `opcost/array_slice.js`). `backward_safe_point` now
runs on VM2's backward transfers (`JUMP`, conditional jumps, `INT_INC_JUMP`/
`INT_DEC_JUMP` and the superinstruction jumps) with the default engine's
allocation-budget check, sampled every 8 back edges to keep tight loops neutral
while still observing termination requests.

VM2's generic call path now mirrors the default engine's registered-builtin
fast dispatch (`Agent::builtin_call_lookup` -> Handler/Native) for single-realm
calls instead of going through `crate::function::call` every time; host
re-entrant callbacks and resolvers still take the general path. The named-read
fast path also serves dense Array `length` from the slots cell, and the
`literals` slice's `OBJECT_FAST`/fold work remains in the previous commit.

Paired timing, min of 5 alternating runs (`--jitless`, `SLAG_VM=2`, vs the
previous VM2 binary): `builtins/object_keys.js` 102.4 -> 55.9 ms (1.83x),
`objects/destructure.js` 341.4 -> 215.4 ms (1.59x), `opcost/array_slice.js`
68.1 -> 44.9 ms (1.52x), array-literal allocation probes ~1.9-2.1x;
non-allocating loops are neutral (set_churn 1.02x, own_read 0.96x,
index_loop 1.01x). Corpus differential 83 files, 0 mismatches; test262 under
`SLAG_VM=2` language 23726/23726 and built-ins 23821/23821; loop-filtered
GC-stress/verify sweep 10/10; runtime lib suite 1358 passed.

## 2026-12-15 — VM2 closure binding cache and env leaf lane

`calls/closure_capture.js` was 2.2x slower than default jitless because every
closure call walked its environment chain twice by name: `global_cells_for_frame`
resolved each global name with a `crux::lookup` and `has_binding` scan, then
each `LOAD_GLOBAL` repeated the walk through `resolve_binding_from` and
`get_binding_value`, all linear searches comparing `JsString`s. Since a
function template's lexical environment shape is fixed per closure instance,
VM2 now caches the binding's path (outer-link hops + slot index) per global
name in `Chunk.binding_cells`; later frames read the slot directly from their
own environment. `global_cells_for_frame` uses the pooled name handles
instead of re-interning atoms, populates the path cache on first resolution,
and returns the empty global-cell set immediately once all names are known
shadowed. `LOAD_GLOBAL`/`STORE_GLOBAL` consult the cache first; stores keep the
spec checks via `EnvRecord::set_value_at` (barrier, TDZ, const, strictness).

Small pure functions that only read captured bindings, locals and numeric
constants (compiled as a new `env_leaf` marker) now execute in the leaf lane
without a frame or execution-context push once the binding cache is resolved;
any unresolved path, TDZ or non-number falls back to the full VM2 frame. The
leaf executor resolves the callee's closure environment via
`agent.ecma_function`, still runs guarded numeric ops only, and has no
allocation or user-code path. The existing pure-numeric `context_free` marker
and its `push_vm2_frame` caller-environment reuse are unchanged.

Paired timing, min of 5 alternating runs (`--jitless`): `calls/closure_capture.js`
207.3 -> 129.2 ms with the binding cache (1.60x), then 75.6 ms with the env
leaf lane (2.74x total; default jitless 100.8 ms, so VM2 is now 0.73x default).
Corpus differential 83 files, 0 mismatches, 0 timeouts; test262 under
`SLAG_VM=2` language 23726/23726, built-ins 23821/23821, annexB 1086/1086,
intl402 3365/3365; runtime lib suite 1359 passed; clippy -D warnings and
cargo fmt clean.

## 2026-12-15 — VM2 generator loops: GC abort cost, budget polling, capture scopes

`control/generator_loop.js` was 2.13x slower than default jitless (135.8 vs
63.7 ms) even though the generator body itself runs on the default VM. Three
causes stacked up. First, VM2 polled the allocation budget only every 8 back
edges; the generator's default-VM loop polled every iteration and repeatedly
entered `maybe_collect` while `GeneratorState` was mutably borrowed, so every
attempt aborted. Each aborted minor then cleared mark bits by walking the whole
young cohort, making the abort storm quadratic as the cohort grew toward one
202k-box sweep. The minor's abort path now records the young boxes the mark
actually set (`drain_young_work`/`drain_young_promoted` collect them) and clears
only that list, so an aborted collection is O(live young) instead of O(young).
VM2's backward-edge safe point now polls `allocation_budget_exceeded` on every
back edge while keeping the termination check sampled every 8 edges; the VM2
driver catches the budget after `g.next()` returns and paces minors exactly
like the default engine (gc-trace: 6 minors at 32,832 young instead of one
202k sweep), with no tight-loop regression (index_loop 0.96x default,
recursive_fib 0.95x, map_churn 0.94x, set_churn 0.96x).

Second, VM2's capture walk attributed every identifier in a nested function to
all enclosing functions, so the generator's own `var i` forced `bench`'s loop
variable `i` into the environment and blocked local update+jump fusion.
`walk_function`, arrow bodies and accessor bodies now subtract the function's
own parameter and `var` bindings from the references they propagate to the
enclosing capture set (keeping `eval`/`arguments` conservative for
`references_dynamic_binding`), so shadowed locals stay in registers.

Paired timing, min of 5 alternating runs (`--jitless`):
`control/generator_loop.js` 135.8 -> 106.6 ms after the cheap abort path, then
79.5 ms with per-edge budget polling (1.28x default), finally 62.5 ms after the
capture-scope fix (default 68.2 ms, VM2 0.92x default; 2.16x total). Corpus
differential 83 files, 0 mismatches; test262 under `SLAG_VM=2` language
23726/23726, built-ins 23821/23821, annexB 1086/1086, intl402 3365/3365;
generator-filtered `--gc-stress` and `--gc-verify` sweeps 1780/1780 each;
runtime lib suite 1361 passed; crux heap suite 48 passed; clippy -D warnings and
cargo fmt clean.

## 2026-12-15 — VM2 constructor presize and fresh-store fast path

`calls/construct_churn.js` was 2.03x slower than default jitless because VM2
constructors never recorded their `this.*` property pattern, so
`construct_this_object` never pre-sized the receiver map or entered the
vector-free state, and every `this.x =` store ran the generic `[[Set]]` chain
(`set_with_receiver_key`, `Map::find`, `ordinary_property_lookup`). The VM2
compiler now records the first four `this.<name> = ...` writes in
`FunctionTemplate.this_writes`; instantiation and hoisted-function registration
call `store_construct_patterns`, so the existing constructor-map cache and
store-cache pre-warm apply to VM2 bodies.

On the store side, VM2's named-property fast path now fills a deferred
presize hole when the member cell's map id matches: `Vm::deferred_fill_store`
checks the clean chain-verified `MemberMapCell` (map id, name, slot,
writability, descriptor count, direct-prototype identity and generation) and
`JsObject::deferred_field_fill_at` rejects a fill below an already-written field
so define order stays observable, then bumps the generation and refreshes the
read-side value cell. The slow path first tries the shared
`Vm::fresh_store_atom` (fresh-define fast path with chain probe) before falling
back to `put_property`.

Paired timing, min of 5 alternating runs (`--jitless`, absolute times drifted
with host load, so compare ratios): `calls/construct_churn.js` 2.03x -> 0.93x
default, `objects/spread_assign.js` 1.45x -> 1.18x; `calls/method_call.js`
unchanged at 1.55x. Corpus differential 83 files, 0 mismatches; test262 under
`SLAG_VM=2` language 23726/23726, built-ins 23821/23821, annexB 1086/1086,
intl402 3365/3365; runtime lib suite 1363 passed; crux lib suite 309 passed;
constructor-filtered `--gc-verify` 67/67 (the constructor-filtered `--gc-stress`
sweep hits the same pre-existing `tagged-template/constructor-invocation`
write-barrier miss and `for-await-of` async `RefCell` panic that reproduce on
the default engine with `SLAG_VM` unset). clippy -D warnings and cargo fmt clean.

## 2026-12-15 — VM2 method-leaf inline lane and in-place member stores

`calls/method_call.js` stayed at 1.55-1.77x default because every call to a
`this.field` method still paid the full VM2 frame push (`push_vm2_frame`,
environment binding, register window copy and return). The compiler now marks
small method bodies (`method_leaf`) that only load `this`, perform numeric
register ops and read/write own fields of `this`, tracking `this` aliases
through MOVE/LOAD_LOCAL and refusing any numeric op after the first write so a
field alias cannot observe a half-updated body; method-leaf chunks skip
superinstruction fusion so the marker and the unfused opcodes stay aligned.
The call lane validates the receiver is an ordinary deferred-property object,
checks every member site against the receiver's map (all slots in-field,
writable for stores, fields written), then executes the body directly over a
scratch register window with no frame or context push. Any mismatch returns to
the normal call path.

Two supporting changes make this pay. First, `write_member_slot` now follows the
no-bump in-place value discipline: the map shape did not change, so it skips
`bump_generation` and the caller refreshes the read-side value cell through the
new `Vm::note_in_place_member_store`, matching the JIT/probe validation.
Second, named-property reads are inlined (`try_read_object_property` with a cold
`try_read_object_property_slow` split). Because that warm read hits the shared
value cell without touching the per-site `Chunk.member_cells`, the method leaf
resolves any empty member sites once through the cold
`reload_method_leaf_cells` scan of the code's name operands instead of
declining forever.

Paired timing, min of 5 alternating runs (`--jitless`, default vs `SLAG_VM=2`):
`calls/method_call.js` 146.7 -> 135.0 ms (0.92x default, from ~1.8x),
`calls/construct_churn.js` 158.0 -> 124.2 ms (0.79x), `objects/own_read.js`
58.6 -> 44.1 ms (0.75x), `opcost/proto_method_call.js` 19.4 -> 18.5 ms (0.95x).
Corpus differential 83 files, 0 mismatches; test262 under `SLAG_VM=2` language
23726/23726, built-ins 23821/23821, annexB 1086/1086, intl402 3365/3365;
`--gc-verify` on `method_call` and `own_read` clean; runtime lib suite 1365
passed; crux lib suite 309 passed; clippy -D warnings and cargo fmt clean.

## 2026-12-15 — VM2 int-region remainder, read-only globals, and cached call misses

Three interpreter-path fixes from the corpus profile. The empty object literal
in `Object.assign({}, o)` emitted `NEW_OBJECT`, which resolved the prototype
with the hashing `Intrinsics::get("%Object.prototype%")` on every iteration;
it now reads the cached `object_prototype()` accessor. `call_chunk_for` also
cached only VM2 chunk hits, so a builtin call site (`Object.assign`) ran the
`vm2_chunk_for_id` table probe on every call; `CallCell` now carries a
`negative` flag so a checked non-VM2 callee id skips the probe. `Value`'s
cross-crate predicates (`kind`, `as_*`, `take_ref`) are `#[inline]`; they were
a visible slice of the VM2 profile while the default engine inlined their
uses.

Character-loop bytecode previously excluded `%` from int regions, so
`control/nested_loops.js` ran boxed; `INT_REM` is a checked int32 remainder
(ok for int32 operands, bails to the region fallback on zero divisor or
overflow). `analyze_int_for` also now tracks written identifiers: a global
read the loop never writes is loaded once into the int bank with a read-only
`IntBinding`, accepted by the entry guard when the global is a direct
declarative binding or plain data property, and not stored back on exit. This
lets `globals/declarative_read.js` (`const K = 3` read in the loop) run in the
int region instead of falling back to boxed ops.

Paired timing, min of 5 alternating runs (`--jitless`, default vs `SLAG_VM=2`):
`control/nested_loops.js` 1.27x -> 0.65x default, `objects/spread_assign.js`
1.24x -> 1.15x, `globals/declarative_read.js` 1.26x -> 1.16x (matching
`globals/object_read.js` 1.15x), `opcost/baseline.js` ~1.11x,
`calls/method_call.js` ~0.90-0.95x. Corpus differential 83 files, 0
mismatches; test262 under `SLAG_VM=2` language 23726/23726, built-ins
23821/23821, annexB 1086/1086, intl402 3365/3365; runtime lib suite 1365
passed; crux lib suite 309 passed; clippy -D warnings and cargo fmt clean.

## 2026-12-15 — VM2 number regions: f64 bank, dedicated loop, loop-body vars

Steady numeric loops were 1.6-2x slower than the default interpreter because
the int region bank was i32 with checked ops: any accumulation past int32
bailed out to the boxed fallback and restarted the whole loop (hoisted_local
and declarative_read hit this on their first overflow), and the region body
still ran through the oversized `run_frame` match with per-back-edge GC-budget
polling. Three changes:

- The bank is now f64 (still named `ints` in the runtime for minimal churn).
  Arithmetic matches JS Number semantics exactly, so overflow no longer exists;
  bitwise/shift ops apply ToInt32/ToUint32 helpers at the op, and truncate
  contexts use truncating `INT_ADD_WRAP`/`INT_SUB_WRAP`/`INT_NEG_WRAP` plus new
  `INT_MUL_WRAP`/`INT_REM_WRAP`/`INT_TRUNC` (with compiler-side truncation on
  identity/member reads and assignment expressions when the `|0` fold pushes
  the truncate flag down).
- `INT_ENTER` now enters a dedicated `run_int_region` dispatch loop that runs
  the region through `INT_EXIT` (handling the fused `SUPER_INT_GET_PROP_ADD` /
  `SUPER_INT_GET_INDEX_ADD` forms). Arithmetically pure regions (`pure_arith`,
  no member/element access) skip the allocation-budget poll on back edges while
  keeping the sampled termination check.
- Loop-body `var k = expr` declarations are admitted into regions when each
  declaration initializes the name before any read in the iteration (declared
  names and `seen_decl` ordering guard); such a binding is marked `has_entry =
  false` so the preheader does not load an undefined slot and `int_enter` skips
  it. `opcost/baseline.js` now compiles to one int region.

Paired timing (direct file runs, min of alternating rounds; 10x loop variants
where the stock row is startup-dominated): `baseline` 10M 1.57x -> 0.69x
default (stock `baseline.js` 1.15x -> 0.93x), `hoisted_local` 10M 1.61x -> 0.63x
default, `globals/declarative_read.js` 1.19x -> 0.55x, `control/nested_loops`
10x ~0.66x. Corpus differential 83 files, 0 mismatches; test262 under
`SLAG_VM=2` language 23726/23726, built-ins 23821/23821, annexB 1086/1086,
intl402 3365/3365; runtime lib suite 1368 passed; crux lib suite 309 passed;
clippy -D warnings and cargo fmt clean.

## 2026-12-15 — VM2 string-builder lane for append loops

`strings/concat_loop.js` was 1.98x slower than default jitless because every
`s += "x"` ran `JsString::concat` and allocated a fresh string per iteration,
while the default engine lowers loop-local appends to its string builder.
VM2 now compiles an analogous guarded builder loop:

- A `for` loop whose body appends a string literal (or numeric expression) to a
  local accumulator and only reads it via `s.length`, with all other locals in
  the test/body/update proven numeric at entry, emits `BUILDER_ENTER` (guards
  the accumulator is a string and up to two numeric registers, else jumps to a
  compiled boxed fallback loop), `BUILDER_APPEND`, `BUILDER_LENGTH` and
  `BUILDER_STORE` around a fast loop plus a duplicated boxed fallback loop.
- `BuilderState` lives on the VM2 `Frame`, holds a `Vec<u16>` buffer with a
  cached one-unit append fast path, materializes to a `JsString` on store, and
  falls back to the exact generic `+` (materializing first) if a non-string
  operand appears. `execute` flushes an active builder if a frame returns or
  errors.
- `fuse_chunk` now remaps `BUILDER_ENTER`'s fallback immediate like the other
  jump opcodes; without that, fusion shifted the fallback target into the
  middle of the boxed loop (caught by the non-string-seed unit test).

Paired timing (direct file runs): `tools/corpus/workloads/strings/concat_loop.js`
1.98x -> 1.11x default; 2M-iteration variant 3.63x -> 1.34x. Corpus differential
83 files, 0 mismatches; test262 under `SLAG_VM=2` language 23726/23726,
built-ins 23821/23821, annexB 1086/1086, intl402 3365/3365; runtime lib suite
1369 passed; clippy -D warnings and cargo fmt clean.

## 2026-12-15 — VM2 compound-member and loop-tail superinstructions

`objects/compound_assign.js` (`o.x += 1; s += o.x;`) ran 1.46x slower than
default jitless because VM2's generic loop dispatched about ten separate ops
per iteration while the default engine's leaf body fused them. Four fusion
patterns now cover that shape:

- `MemberAddImmSetProp`: `Load, GET_PROP_NAME, LOAD_IMM, ADD_NUM, SET_PROP_NAME`
- `MemberAddRegSetProp`: `Load, GET_PROP_NAME, Load, ADD_NUM, SET_PROP_NAME`
- `GlobalGlobalGetPropAddStore`: `Load, Load, GET_PROP_NAME, ADD_NUM, Store`
- `LocalIncStoreJump`: `LOAD_LOCAL, INC, STORE_LOCAL, JUMP`

Each arm executes the constituent steps in order with the same helpers, so any
sequence matching the opcode pattern is semantically unchanged. `SUPER_LAST`
now covers the new kinds so the following opcode constants (CALL_INTRINSIC,
INT_*, etc.) shift consistently.

Paired timing (direct file runs): `objects/compound_assign.js` 1.46x -> 1.09x
default. Corpus differential 83 files, 0 mismatches; test262 under
`SLAG_VM=2` language 23726/23726, built-ins 23821/23821, annexB 1086/1086,
intl402 3365/3365; runtime lib suite 1368 passed + the timing-gated
`jit::tests::lookup_info_gates_loop_bodies_below_the_work_threshold` (flaky
under concurrent host load, passes alone); clippy -D warnings and cargo fmt
clean.

## 2026-12-15 — VM2 vector-property read caching for builtin objects

`builtins/math_intrinsics.js` was 1.64x slower than default jitless (and
`opcost/math_call.js` 1.32x) although both tiers emitted `CALL_INTRINSIC`.
The profile was dominated by `Math.floor`/`Math.sqrt`/`Math.abs` member reads:
the Math object outgrows the map's inline-field descriptors, so its later
keys live only in the property vector. VM2's member-cell slow path only
looked up map-described keys, missed every time, and ran the full generic
`get_property_key` plus `update_member_cell`/`resolve_chain_cell` per call.

`try_read_object_property_slow` now also falls back to the property vector for
ordinary non-deferred objects, matching the key and data-kind before returning
the value; the existing warm value cell then serves subsequent reads by object
id/name/generation. Member-cell vector slots are key-validated on reuse, and the
vector fallback intentionally does not record a member cell (vector slots and
map fields share the slot number space for the first INLINE_FIELDS entries).

Paired timing (direct file runs): `builtins/math_intrinsics.js` 1.64x -> 0.73x
default, `opcost/math_call.js` 1.32x -> 0.88x, 5x math-intrinsics variant 1.64x
-> 0.76x. Corpus differential 83 files, 0 mismatches; test262 under `SLAG_VM=2`
language 23726/23726, built-ins 23821/23821, annexB 1086/1086, intl402
3365/3365; runtime lib suite 1369 passed; clippy -D warnings and cargo fmt
clean.

## 2026-12-15 — VM2 inline shape-cell member reads

VM2's `try_read_object_property` fast path only served the warm
`member_value_cells` hit before calling the cold
`try_read_object_property_slow`, even when the site's shape cell matched the
receiver's map and pointed at an initialized inline field. The same shape-cell
check was the first thing the slow path did, so every cold object read paid a
cold call just to re-check one map id and read one field.

The fast path now performs that inline shape-cell check directly: when the
site cell has a nonzero map id matching `object.map`, the slot is below
`INLINE_FIELDS`, and the field is not the uninitialized sentinel, the value is
returned and the warm value cell is refreshed without entering the slow path.
Objects with a different shape, accessors, holes, vector properties, or
prototype-chain hits still fall through to the cold path unchanged.

Paired timing (direct file runs, rounds=5): `objects/many_objects_read.js`
1.140x -> 1.111x default jitless; `opcost/object_alloc.js` 1.144x -> 1.179x,
`objects/destructure.js` 1.113x -> 1.108x, `calls/direct_leaf.js` 1.002x
(previous 1.307x attributed to host noise, ratios drift by ~5% on these
startup-dominated rows). Corpus differential 83 files, 0 mismatches; test262
under `SLAG_VM=2` language 23726/23726, built-ins 23821/23821, annexB
1086/1086, intl402 3365/3365; runtime lib suite 1369 passed; clippy
-D warnings and cargo fmt clean.

## 2026-12-15 — VM2 computed-member key and read caching

`opcost/dyn_key_read.js` (`props[strs[k & 3]]`) ran 1.252x slower than
default jitless. Everything past the numeric-index branch in
`get_indexed_property_reg` fell to `get_indexed_property_slow`, which ran the
full `to_property_key` (ToPrimitive + ToString + intern) on a String key every
iteration and then the generic `get_property_key` lookup, never filling the
computed-read key cell or the member caches the default engine warms.

- `index_key` now consults the shared `agent.roots.computed_read_cells`
  (key Value bits -> atom) for String keys before converting: a hit skips
  `to_property_key` entirely, a miss interns directly and records the cell.
- `get_indexed_property_slow` on a String atom read of an object/function goes
  through `Vm::member_cell_get` (warm value cell + map cell) and
  `Vm::resolve_member_cell` on a miss, matching `get_member_computed`.
- `get_indexed_property_reg` only calls `dense_index_load` for integral
  Numbers, so String keys skip the array-kind probe.

Paired timing (direct file runs, rounds=5): `opcost/dyn_key_read.js`
1.252x -> 1.071x default jitless; 1M-iteration variant (`scratch/dyn_key_big.js`)
1.336x -> 1.053x; `opcost/element_read.js` 0.947x; `objects/proto_read.js`
1.090x (unchanged within noise). Corpus differential 83 files, 0 mismatches;
test262 under `SLAG_VM=2` language 23726/23726, built-ins 23821/23821, annexB
1086/1086, intl402 3365/3365; runtime lib suite 1369 passed; clippy
-D warnings and cargo fmt clean.

## 2026-12-15 — VM2 forEach callback lane and method-leaf dispatch guard

`opcost/array_for_each.js` was 1.222x slower than default jitless (1.386x on a
1M-iteration variant). VM2's `call_intrinsic_fast` explicitly returned `None`
for `ArrayForEach`, so every call fell through `call_intrinsic_slow` ->
`call_function_or_builtin` -> `builtins::array::for_each` -> `CallbackVm` and
the pooled-Vm `try_leaf_call_cached` path once per element, while the default
engine's `do_call_intrinsic` walks the dense array and runs the callback's leaf
body directly.

- `CALL_INTRINSIC` now handles `ArrayForEach` through
  `array_for_each_intrinsic`: when the callback is a VM2 EcmaScript function
  with an eligible leaf chunk (at most two parameters) it walks the dense
  elements and calls `try_leaf_call` in the caller's `leaf_regs` scratch,
  falling back to `function::call` for an element the leaf lane declines and to
  the generic builtin path before any callback when the lane is not eligible.
  Holes use the same `has_property` + `get_property` probe as the builtin.
- Plain-call arms now test `chunk.method_leaf` before calling the
  out-of-line `try_method_leaf_call`, which was otherwise paid on every call
  even when the callee was not a method leaf.

Paired timing (direct file runs, rounds=4): `opcost/array_for_each.js`
1.222x -> 0.839x default jitless; 1M variant 1.386x -> 0.735x;
`opcost/array_for_each_js.js` 1.195x -> 0.988x (1M variant 1.200x -> 0.988x);
`opcost/js_call.js` 1.157x -> 1.072x (1M variant 1.367x -> 1.072x);
`calls/direct_leaf.js` 0.999x. Corpus differential 83 files, 0 mismatches;
test262 under `SLAG_VM=2` language 23726/23726, built-ins 23821/23821, annexB
1086/1086, intl402 3365/3365; runtime lib suite 1369 passed; clippy
-D warnings and cargo fmt clean.

## 2026-12-15 — VM2 indexed read/write kind dispatch

`arrays/typed_array.js` was 1.186x slower than default jitless. Both
`get_indexed_property_reg` and `set_indexed_property_reg` probed the dense
array helpers first and then re-checked the object kind for the TypedArray
path, so every typed-array element read/write paid a failed `dense_index_*`
(and, on reads, a failed `array_element_get`) probe before reaching
`typed_array_element_get`/`set`.

Both handlers now dispatch on the receiver's `ObjectKind` inside the integral
index branch: `Array` runs the dense helpers, `IntegerIndexed` goes straight to
the typed-array accessor, and every other kind falls to the cold property path.
Non-integral and non-number indices skip the object probes entirely.

Paired timing (direct file runs, rounds=4): `arrays/typed_array.js`
1.186x -> 1.040x default jitless; `opcost/element_write.js` 1.089x -> 1.064x;
`opcost/element_read.js` 0.953x; `opcost/typed_array_for_each.js` 0.953x;
`opcost/array_at.js` 0.995x. Corpus differential 83 files, 0 mismatches;
test262 under `SLAG_VM=2` language 23726/23726, built-ins 23821/23821, annexB
1086/1086, intl402 3365/3365; runtime lib suite 1369 passed; clippy
-D warnings and cargo fmt clean.

## 2026-12-15 — VM2 masked-indexed member accumulate superinstruction

`objects/many_objects_read.js` (`s += os[i & 1023].w`) was 1.173x slower than
default jitless. The loop body compiled to nine separate instructions —
three loads, the mask immediate and `BIT_AND_NUM`, `GET_INDEX`,
`GET_PROP_NAME`, `ADD_NUM`, `STORE_LOCAL` — plus its already-fused test and
increment supers, so every iteration paid nine dispatches.

`AddMaskedIndexPropStore` fuses that exact sequence:
`Load, Load, Load, LOAD_IMM, BIT_AND_NUM, GET_INDEX, GET_PROP_NAME, ADD_NUM,
Store`. The executor runs each constituent step through the same helpers and
site operands; the pattern table's longest-match pass now produces it for
array-of-object accumulate loops.

Paired timing (direct file runs, rounds=4): `objects/many_objects_read.js`
1.173x -> 1.042x default jitless; `objects/own_read.js` 0.667x,
`arrays/index_loop.js` 0.770x, `arrays/typed_array.js` 1.059x. Corpus
differential 83 files, 0 mismatches; test262 under `SLAG_VM=2` language
23726/23726, built-ins 23821/23821, annexB 1086/1086, intl402 3365/3365;
runtime lib suite 1369 passed; clippy -D warnings and cargo fmt clean.

## 2026-12-15 — VM2 switch-compare superinstruction

`control/switch_dispatch.js` was 1.091x slower than default jitless. VM2
lowers a `switch` to a linear strict-equality chain, and every case emitted
three instructions (`LOAD_IMM`, `STRICT_EQ`, `JUMP_IF_TRUE`), so the cycling
selector paid ~13.5 dispatches per iteration for the compares before the body.

`SwitchCompareJump` fuses that triple. Its executor loads the immediate, runs
the comparison through a numeric fast path (falling back to
`crux::ops::is_strictly_equal`), stores the Boolean into the original
destination register, and branches with the same backward safe point as
`JUMP_IF_TRUE`.

Paired timing (direct file runs, rounds=5): `control/switch_dispatch.js`
1.091x -> 0.706x default jitless; `control/for_in.js` 1.014x;
`objects/many_objects_read.js` 1.105x (was 1.042x in the previous slice's run,
within host layout/noise drift). Corpus differential 83 files, 0 mismatches;
test262 under `SLAG_VM=2` language 23726/23726, built-ins 23821/23821, annexB
1086/1086, intl402 3365/3365; runtime lib suite 1369 passed; clippy
-D warnings and cargo fmt clean.

The switch slice accidentally dropped `#[inline(always)]` from
`numeric_fast_binary_op`, regressing unrelated VM2 loops by ~20%; the
attribute is restored in the follow-up fix (`control/switch_dispatch.js` now
0.640x, `objects/destructure.js` 1.084x, `objects/warm_store.js` 1.104x,
`globals/nested_read.js` 0.977x, `objects/compound_assign.js` 1.106x).

## 2026-12-15 — Inline VM2 member-slot writes and value-cell refresh

Profiling `objects/warm_store.js` showed `write_member_slot` (4.5%) and
`note_in_place_member_store` (2.2%) as out-of-line calls on every warm member
store from VM2's fast path. `write_member_slot` now carries
`#[inline(always)]`, and `Vm::note_in_place_member_store` /
`Vm::refresh_written_value_cell` are inlined into the callers that already
inline the surrounding store path.

Paired timing (direct file runs, rounds=5): `objects/warm_store.js`
1.104x -> 1.054x default jitless; `objects/compound_assign.js` 1.106x ->
1.081x; `objects/destructure.js` 1.135x; `globals/nested_read.js` 1.009x.
Corpus differential 83 files, 0 mismatches; test262 under `SLAG_VM=2` language
23726/23726, built-ins 23821/23821, annexB 1086/1086, intl402 3365/3365;
runtime lib suite 1369 passed; clippy -D warnings and cargo fmt clean.

## 2026-12-15 — VM2 property-store and three-term accumulate superinstructions

`objects/destructure.js` was 1.13–1.14x slower than default jitless. Its
fresh-object loop did four `var x = o.p` reads as `Load, GET_PROP_NAME,
STORE_LOCAL` and summed three locals with `Load, Load, Load, ADD_NUM, Load,
ADD_NUM, ADD_NUM, STORE_LOCAL`, so each iteration paid separate dispatches for
every load and store around the property reads and adds.

- `LoadGetPropStore` fuses `Load, GET_PROP_NAME, Store` (the `var a = o.p`
  shape); the longer pattern wins over the existing two-step `GlobalGetProp`.
- `AddSumStore` fuses `Load, Load, Load, ADD_NUM, Load, ADD_NUM, ADD_NUM, Store`
  (the `s += a + b + d` tail).

Both executors run the constituent steps through the same helpers and site
operands.

Paired timing (direct file runs, rounds=5, two runs): `objects/destructure.js`
1.135x -> 1.052x / 1.108x default jitless; `objects/warm_store.js` 1.080x;
`objects/compound_assign.js` 1.072x; `globals/nested_read.js` 1.098–1.132x
(layout/host drift on rows these patterns do not touch); `opcost/dyn_key_read.js`
1.110–1.136x (drift). Corpus differential 83 files, 0 mismatches; test262
under `SLAG_VM=2` language 23726/23726, built-ins 23821/23821, annexB
1086/1086, intl402 3365/3365; runtime lib suite 1369 passed; clippy
-D warnings and cargo fmt clean.

## 2026-12-15 — VM2 for-in lowering

VM2 rejected `for-in` at compile time, so every body containing one fell back
to the default IR engine. On `language/statements/for-in/head-let-fresh-binding-per-iteration.js`
that fallback was ~1.12x slower than running the loop natively, and on
`control/for_in.js` the fallback masked the row entirely.

- New opcodes `FOR_IN_BEGIN` (enumerate `r[a]` into frame cursor `b`, replacing
  `r[a]` with the coerced base object) and `FOR_IN_NEXT` (advance cursor `c` for
  base `r[b]`, write the next live key into `r[a]`, or jump to `imm` when
  exhausted). Cursors live per frame; the cached `ForInKeys` value lists are
  rooted through a `ForInRoots` RefCell traced by the VM2 root source, so keys
  keep their identity (and the computed-read key cache hits) without per-key
  allocation. Keys are popped on exhaustion and per-frame truncation cleans up
  on return; generation-tracked fast enumerations skip the per-key
  `for_in_key_still_visited` probe.
- The compiler lowers `for (var x in e)`, `for (let/const x in e)` and
  `for (x in e)` with identifier heads; destructuring/initialized/using heads
  still fall back. Lexical heads use the same per-iteration environment machinery
  as `for` loops: a TDZ environment wraps RHS evaluation only when the RHS
  mentions the head binding, a fresh loop environment holds the per-iteration
  binding, and captured bindings get `ENTER_PER_ITERATION` copies each
  iteration. Direct assignment heads resolve/checked-store each iteration;
  register var heads receive the key directly from `FOR_IN_NEXT`.
- `begin_loop_sync` now wraps for-in like the other loops, so top-level script
  slots flush/reload around loop bodies.
- Added the `AddComputedStore` superinstruction for `s += o[k]` tails
  (`Load, Load, Load, GET_INDEX, ADD_NUM, Store`).
- Fixes found by the conformance sweep: `RESOLVE_GLOBAL_ASSIGN` needs a
  `global_names` index (not a constant-pool index), and `for_in_next` must
  accept function receivers through `context::as_object` (bound functions).

Paired timing (direct file runs, rounds=5): `head-let-fresh-binding-per-iteration.js`
1.12x -> 1.119x (pure VM2; fallback removed) — measured 1.049–1.12x across runs;
`control/for_in.js` 1.138–1.144x (was fallback ~1.0x; VM2's for-in is ~14%
slower than the default IR loop on this microbenchmark). Corpus differential 83
files, 0 mismatches; test262 under `SLAG_VM=2` language 23726/23726, built-ins
23821/23821, annexB 1086/1086, intl402 3365/3365; runtime lib suite 1369
passed; clippy -D warnings and cargo fmt clean.

Follow-up: the cursor keeps its key list as `Option<ForInKeys>` instead of
swapping in a fresh `Rc<Vec>` on exhaustion; that per-loop allocation showed up
as ntdll heap time (15.8% outside-image samples) and now disappears
(`control/for_in.js` 1.138x -> 1.047x, 1M variant 1.216x -> 1.067x;
`head-let-fresh-binding-per-iteration.js` 1.084x). All gates re-run clean
(language 23726/23726, built-ins 23821/23821, annexB 1086/1086, intl402
3365/3365, runtime 1369 passed, corpus 83/0 mismatches).

## 2026-12-15 — VM2 string and computed indexed reads

Default `get_member_computed` has two GET_INDEX fast paths VM2's
`get_indexed_property_reg` lacked: a primitive String's in-range canonical
numeric index reads the single code unit directly (spec StringGetOwnProperty),
and a String key consults the immutable `computed_read_cells` key->atom cache
before converting through `to_property_key`.

- The numeric branch now also handles a String base (`strs[k & 3]`) by slicing
the unit and building the one-unit string, matching default's fast path.
- The String-key branch probes `computed_read_cells` inline and, on an object or
function receiver, serves the own data value via `Vm::member_cell_get`; a
String base with the `length` atom returns its length directly. Primitive
receivers skip the probe (their computed reads still take the full path).

Paired timing (direct file runs, rounds=5): `opcost/prim_prop.js` 1.18x ->
1.10x default jitless (the string indexed read); `opcost/dyn_key_read.js`
1.15x, 1M variant 1.21x (the inline computed-read probe is roughly flat on
this row; the slow-path call was already warm); `objects/proto_read.js` 1.13x
and `objects/destructure.js` 1.14x on the current host. Full 1-round corpus
ranking: VM2 ahead on 60 of 83 rows, worst laggard `calls/direct_leaf.js` at
1.25x. Corpus differential 83 files, 0 mismatches; test262 under `SLAG_VM=2`
language 23726/23726, built-ins 23821/23821, annexB 1086/1086, intl402
3365/3365; runtime lib suite 1369 passed; clippy -D warnings and cargo fmt
clean.

## 2026-12-15 — VM2 direct-into-register operands for call blocks

`calls/direct_leaf.js` (`s += leaf(i)` in a 2M loop) compiled each call
operand as `LOAD_LOCAL temp, slot` followed by `MOVE block+N, temp`: four
redundant instructions per iteration for the callee and one argument, with the
same pattern in every call, `new`, and array literal.

- `compile_expr_to(expr, dest)` writes simple `Ident`, `Literal`, `This` and
parenthesized expressions straight into the reserved destination register; it
falls back to `compile_expr` + `MOVE` for complex expressions and restores
`next_reg` as before.
- Used for call callee/receiver and argument slots, `new` callee/arguments,
array literal elements, and tagged-template tag/substitutions.

Paired timing (direct file runs, rounds=5): `calls/direct_leaf.js` 1.10–1.12x
-> 0.83–0.97x default jitless (20M-loop probe 1.127x -> 0.913x);
`opcost/js_call.js` 1.04x -> 0.99x; `calls/method_call.js` 0.77x;
`calls/construct_churn.js` 0.78x; `opcost/array_alloc.js` 1.00x;
`objects/warm_store.js` 1.06x (host/layout drift on untouched rows). Corpus
differential 83 files, 0 mismatches; test262 under `SLAG_VM=2` language
23726/23726, built-ins 23821/23821, annexB 1086/1086, intl402 3365/3365;
runtime lib suite 1369 passed; clippy -D warnings and cargo fmt clean.

## 2026-12-15 — VM2 probes the proto chain cache before own reads

`objects/proto_read.js` (`o.m`/`o.n` on a receiver with one own property and
one prototype link) was 1.10–1.13x slower than default jitless. VM2's inline own
read missed its warm/shape cells every time, then the cold slow path scanned
the receiver's map and property vector (profile: `Map::find` 16.3%,
`try_read_object_property_slow` 11.2%) before finally calling
`member_chain_get`. Default's `get_member_name` probes the chain cache first,
because a chain hit proves the receiver owns no such name.

- `try_read_object_property` now calls `Vm::member_chain_get` after the warm
and shape-cell own-read checks miss and before the cold own-resolution slow
path; the duplicate trailing chain call in the slow path is removed.

Paired timing (direct file runs, rounds=5): `objects/proto_read.js`
1.13x -> 0.86x default jitless (20M-loop probe 1.11x -> 0.84x);
`objects/own_read.js` 0.59x; `opcost/proto_method_call.js` 0.87x;
`objects/many_objects_read.js` 1.03x and `objects/destructure.js` 1.07x
(host drift on rows this does not touch). Corpus differential 83 files, 0
mismatches; test262 under `SLAG_VM=2` language 23726/23726, built-ins
23821/23821, annexB 1086/1086, intl402 3365/3365; runtime lib suite 1369
passed; clippy -D warnings and cargo fmt clean.

## 2026-12-15 — VM2 fresh-store fast path for string computed keys

`language/statements/for-in/head-let-fresh-binding-per-iteration.js` creates
fresh objects and runs `fns[x] = function () { return x; }` in a for-in loop
inside a 100k-iteration wrapper. VM2's `SET_INDEX` only had numeric fast paths
for Array/TypedArray receivers, so every String-key store on an ordinary
object went through the cold `set_indexed_property_slow` and `put_property`
(profile: 2.96% of the row).

- `set_indexed_property_reg` now probes the immutable `computed_read_cells`
key cache inline for String indices and, on a hit, tries
`Vm::fresh_store_atom` before the slow path.
- `set_indexed_property_slow` also tries `fresh_store_atom` for String keys
(after `index_key`) before falling back to `put_property`, so eager conversion
still gets the fresh-define path.

Paired timing (direct file runs, rounds=5):
`head-let-fresh-binding-per-iteration.js` 1.08–1.10x -> 1.027x default
jitless; `control/for_in.js` 0.985x; `objects/warm_store.js` 1.021x;
`objects/destructure.js` 1.031x; `objects/many_objects_read.js` 1.015x;
`objects/compound_assign.js` 1.064x and `opcost/dyn_key_read.js` 1.075x
(host drift). Corpus differential 83 files, 0 mismatches; test262 under
`SLAG_VM=2` language 23726/23726, built-ins 23821/23821, annexB 1086/1086,
intl402 3365/3365; runtime lib suite 1369 passed; clippy -D warnings and
cargo fmt clean.

## 2026-12-15 — VM2 masked-index and nested read superinstructions

`opcost/dyn_key_read.js` (`s = (s + props[strs[k & 3]]) | 0`) was the top
remaining laggard at ~1.10x. The loop prelude `k = i & MASK` and the nested
computed accumulation each dispatched one op at a time (14 dispatches per
iteration), and expression statements whose assignment result is discarded
still emitted a result `MOVE` (`s = ... | 0;`, `o.d = i;`).

- `compile_expr_discard` routes `ExprKind::Assign` through a discard flag in
`compile_assign_inner` / `compile_assign_member`, suppressing the trailing
result `MOVE` for both identifier and member assignments.
- `LoadLoadAndStore` fuses `Load, Load, BIT_AND_NUM, Store` (the `k = i & MASK`
prelude).
- `AddNestedMaskedIndex` fuses the 9-step
`Load, Load, Load, Load, LOAD_IMM, BIT_AND_NUM, GET_INDEX, GET_INDEX, ADD_NUM`
nested read accumulation (`acc + obj[table[k & mask]]`); its executor body is
out of line so `run_frame` does not grow (an inlined first cut moved
`warm_store`/`compound_assign` by ~4–7% through layout). A `LoadImmAdd`
pattern was tried and dropped (no measurable win, extra arm).

Paired timing (direct file runs, rounds=7): `opcost/dyn_key_read.js`
1.10x -> 0.947x default jitless (1M variant 1.17x -> 0.928x);
`opcost/element_write.js` 1.05x; `objects/compound_assign.js` 1.063x;
`language/statements/for-in/head-let-fresh-binding-per-iteration.js` 1.014x;
`objects/warm_store.js` 1.075x; `opcost/baseline.js` 0.953x. Corpus
differential 83 files, 0 mismatches; test262 under `SLAG_VM=2` language
23726/23726, built-ins 23821/23821, annexB 1086/1086, intl402 3365/3365;
runtime lib suite 1369 passed; clippy -D warnings and cargo fmt clean.

## 2026-12-15 — VM2 load-load member-store superinstruction

`objects/warm_store.js` (`o.d = i; s += o.d;`) still dispatched `o.d = i` as
`Load, Load, SET_PROP_NAME` after the discarded result move was removed,
and was ~1.07x slower than default jitless.

- `LoadLoadSetProp` fuses `Load, Load, SET_PROP_NAME` (a local/global receiver
and value feeding a named store) and runs the same
`set_named_property_reg` fast path.

Paired timing (direct file runs, rounds=7): `objects/warm_store.js`
1.075x -> 1.014x default jitless; `objects/destructure.js` 1.021x;
`language/statements/for-in/head-let-fresh-binding-per-iteration.js` 1.017x;
`objects/many_objects_read.js` 1.047x; `objects/spread_assign.js` 0.855x;
`opcost/dyn_key_read.js` 0.990x; `objects/compound_assign.js` 1.085x and
`opcost/baseline.js` 0.925x. Corpus differential 83 files, 0 mismatches;
test262 under `SLAG_VM=2` language 23726/23726, built-ins 23821/23821,
annexB 1086/1086, intl402 3365/3365; runtime lib suite 1369 passed; clippy
-D warnings and cargo fmt clean.

## 2026-12-15 — VM2 per-site closure template registration

`head-let-fresh-binding-per-iteration.js` creates three closures per
100k-iteration wrapper call. VM2's `VM2_FUNCTIONS` was a `HashMap<u64,
Rc<FunctionTemplate>>` keyed by each closure's unique function id, so every
closure inserted a map entry and the root source traced every template once
per instance (profile: `register_vm2_function` 2.7%, `trace_chunk_tree` 1.9%,
pinned-root tracing 1.5%).

- Replaced the id map with a chunked table (`Vm2FunctionTable`) indexed by the
sequential function id: direct slot access, no hashing, chunks allocated on
first use.
- Added a `registered` flag to `FunctionTemplate`; only the first closure of a
site pushes the shared template into the thread's unique `VM2_TEMPLATES`
root-tracing list, so the collector traces one chunk per site instead of one
per closure instance.

Paired timing (direct file runs, rounds=7):
`language/statements/for-in/head-let-fresh-binding-per-iteration.js`
1.017x -> 0.842x default jitless; `calls/closure_capture.js` 0.753x;
`builtins/async_churn.js` 1.000x; `calls/construct_churn.js` 0.778x;
`builtins/promise_churn.js` 1.084x; `calls/direct_leaf.js` 1.018x;
`opcost/baseline.js` 0.946x. Corpus differential 83 files, 0 mismatches;
test262 under `SLAG_VM=2` language 23726/23726, built-ins 23821/23821,
annexB 1086/1086, intl402 3365/3365; runtime lib suite 1369 passed; clippy
-D warnings and cargo fmt clean.

## 2026-12-15 — VM2 per-site closure creation facts

VM2 instantiated ordinary and arrow closures with `site: None`, so every
closure creation re-probed the source/body/params caches and the compiled-body
table instead of reusing the first creation's resolved facts the way the
default step path's `SiteCell` does.

- Added a per-template `SiteCell` to `FunctionTemplate` and passed it to
`instantiate_function`, `instantiate_function_expression` and
`instantiate_arrow`. Methods and accessors still take the uncached path.

Paired timing (direct file runs, rounds=7):
`language/statements/for-in/head-let-fresh-binding-per-iteration.js`
0.842x -> 0.827x default jitless; `calls/closure_capture.js` 0.753x -> 0.737x;
`builtins/async_churn.js` 0.975x; `builtins/promise_churn.js` 1.084x -> 1.068x;
`calls/direct_leaf.js` 0.987x; `app/frame_render.js` 0.914x;
`opcost/baseline.js` 0.914x. Corpus differential 83 files, 0 mismatches;
test262 under `SLAG_VM=2` language 23726/23726, built-ins 23821/23821,
annexB 1086/1086, intl402 3365/3365; runtime lib suite 1369 passed; clippy
-D warnings and cargo fmt clean.

## 2026-12-15 — VM2 native try/catch lowering

VM2 rejected any `try` statement, so every function containing one fell back
to the legacy Step engine; the test262 harness preludes (`assert.throws`) and
`control/try_catch_loop.js` therefore never exercised VM2.

- New `TRY_PUSH`/`TRY_POP` opcodes keep per-frame handler records (catch pc,
env at entry, env-stack length, error register). `TRY_PUSH` targets are
protected and relocated by superinstruction fusion. On a `run_frame` error,
`route_vm2_error` converts a kind-only error to a realm throwable at the
throwing frame before unwinding, pops frames/contexts/env slots/for-in roots,
and resumes the catching frame at its catch pc with the thrown value in the
handler's register. Break paths pop handlers statically via `try_depth`.
- The compiler lowers `try { } catch (e) { }` when there is no finalizer and
the catch pattern is a simple identifier (empty catch and register/env
bindings both work). `try/finally` still falls back.
- Enabling try/catch exposed a pre-existing computed-member evaluation-order
divergence in VM2: computed assignment/update keys were converted with
`TO_PROPERTY_KEY` before the RHS/nullish check. Added `CHECK_PROP_KEY` (nullish
check then in-place conversion) for compound/update refs and deferred simple
assignment conversion to `SET_INDEX`; `get_indexed_property_slow` and
`set_indexed_property_slow` now nullish-check before key conversion.

Paired timing (direct file runs, rounds=5): `control/try_catch_loop.js`
~1.05x fallback -> 0.661x default jitless; `language/statements/try/completion-values.js`
still 1.005x (finally paths fall back); `opcost/baseline.js` 0.953x;
`objects/compound_assign.js` 1.076x. Corpus differential 83 files, 0
mismatches; test262 under `SLAG_VM=2` language 23726/23726, built-ins
23821/23821 (incl. cross-realm `Proxy/revocable/tco-fn-realm`), annexB
1086/1086, intl402 3365/3365; runtime lib suite 1369 passed; clippy -D
warnings and cargo fmt clean.

## 2026-12-15 — VM2 native for-of lowering

VM2 also rejected `for-of`, routing those functions to the legacy Step engine.

- New `FOR_OF_BEGIN`/`FOR_OF_NEXT`/`FOR_OF_CLOSE` opcodes drive a frame-rooted
for-of entry stack (`ForOfRoots`, traced with the array/iterator/next values).
`FOR_OF_BEGIN` records the loop code range `[start, end)`; `FOR_OF_NEXT` walks
fast arrays via `Vm::array_length`/`array_element_get` or the generic
`crate::expr::iterator_step`; exhaustion pops the entry. `FOR_OF_BEGIN` and
`FOR_OF_NEXT` targets are protected/relocated by superinstruction fusion.
- Abrupt exits close iterators: caught throws close entries whose range does
not contain the handler pc with `iterator_close_throw`, uncaught frame pops
close with throw semantics, `RETURN` closes with return semantics (first
error wins), and `break` emits `FOR_OF_CLOSE` for exited loops. Head bindings
support `var`, `let`/`const` (including captured per-iteration envs) and
identifier assignment targets; destructuring and `for await` still fall back.

Paired timing (direct file runs, rounds=5): `arrays/for_of_dense.js` 0.996x
default jitless (neutral; the legacy fast path is already comparable);
`opcost/baseline.js` 0.929x. Corpus differential 83 files, 0 mismatches;
test262 under `SLAG_VM=2` language 23726/23726, built-ins 23821/23821,
annexB 1086/1086, intl402 3365/3365; runtime lib suite 1369 passed; clippy
-D warnings and cargo fmt clean.

## 2026-12-15 — VM2 fallback reduction (control flow, destructuring, operators)

Lowered a large block of constructs that previously forced a whole script or
function onto the legacy Step engine:

- **Control flow**: `break`, `continue`, labelled statements and labelled
  `break`/`continue`, plus `debugger`. A compile-time unwind stack
  (`UnwindEntry::{Env, ForOf, Try}`) records runtime cleanups in nesting order,
  so transfers emit `EXIT_SCOPE` / `FOR_OF_CLOSE` / `TRY_POP` (and now inline
  `finally` copies) from innermost outward.
- **try/finally**: `TRY_PUSH_FINALLY` routes a throw to an inline finalizer copy
  followed by `THROW`; static `return`/`break`/`continue` inline enclosing
  finalizers before transferring. `try { } finally { }` without catch is
  lowered, and catch patterns can destructure.
- **Destructuring**: `ITER_BEGIN`/`ITER_NEXT`/`ITER_REST`/`ITER_END` drive a
  frame-rooted destructuring iterator (shares `ForOfRoots`; abrupt exits close
  with throw semantics) and `OBJECT_REST` copies unbound own keys. Object,
  array, nested, default, rest and computed-key patterns work in `var`/`let`/
  `const` declarations, assignments, `for-in`/`for-of` heads and catch params.
- **Parameters**: default, rest and destructuring parameter lists lower with a
  separate parameter environment (captured defaults/values live in env;
  body vars/lexicals get their own inner scope). Rest parameters receive a
  frame register filled from the call's argument slice via `Chunk.rest_param`.
- **Operators**: logical assignment (`&&=`, `||=`, `??=`) including named
  evaluation for identifier targets; `delete` for members and identifiers;
  optional chaining (`?.`, `?.[]`, `?.()`) with reference-preserving
  parenthesised member callees; array literal holes and spread; spread call and
  `new` arguments (`ARRAY_BEGIN`/`ARRAY_HOLE`/`ARRAY_APPEND`/`ARRAY_SPREAD`,
  `CALL_SPREAD`, `NEW_SPREAD`).

Remaining fallbacks are the large machinery families: async/generator
functions (`yield`/`await`/`for await`), classes (private fields, `super`,
`new.target`), `with`, explicit resource management (`using`), `eval`/
`arguments`, Annex B block/statement-position functions, and dynamic import
(module bodies never enter VM2).

Verification: runtime lib suite 1374 passed; corpus differential 83 files, 0
mismatches; test262 under `SLAG_VM=2` language 23726/23726, built-ins
23821/23821, annexB 1086/1086, intl402 3365/3365; clippy -D warnings and
cargo fmt clean.

## 2026-12-15 — VM2 dynamic import

VM2 compiled `ExprKind::ImportCall` as unsupported and fell back to the legacy
engine. It now lowers natively to a new `IMPORT_CALL` opcode: the compiler
evaluates the specifier first and the options expression only when present
(preserving side-effect order), flushes and reloads script slots around the
runtime call, and emits the phase in the immediate with a `has_options` bit.
The executor dispatches to `crate::module::dynamic_import` with rooted
specifier/options values and stores the resulting Promise. Tests cover both
fuse settings, specifier/options order and omitted options, phase encoding,
and job-driven promise fulfillment and rejection.

Verification: runtime lib suite 1376 passed; corpus differential 83 files, 0
mismatches; clippy -D warnings and cargo fmt clean.

## 2026-12-15 — class closure factory seam

First prep slice for lowering classes in VM2: `class.rs` now creates every
class closure through a crate-private `ClassFactory` trait keyed by a stable
`ClassSlot` (element index plus `ExplicitConstructor`/`DefaultConstructor`/
`Method`/`Getter`/`Setter`/`StaticFieldInitializer`/`StaticBlock`). The
default implementation delegates to the existing `function.rs` paths, so all
class semantics (scope, private environment, descriptors, home objects,
names, static ordering) stay in `build_class`. The public class evaluation
entry points keep their signatures and delegate to factory-aware variants.
Instance field initializers remain AST-based until the field slice extends
the seam.

Verification: runtime lib suite 1377 passed; clippy -D warnings and cargo fmt
clean.

## 2026-12-15 — VM2 base classes

VM2 now lowers base class declarations and expressions natively. The compiler
precompiles constructor, default-constructor, method and accessor bodies as
strict `FunctionTemplate`s into a `ClassSite` (element templates, inferred
binding name, computed-key registers) and emits `CLASS_BEGIN`/`CLASS_FINISH`.
Computed public element names evaluate in source order with immediate
`ToPropertyKey` conversion; class declarations join lexical scopes with TDZ;
anonymous class expressions get legacy-style NamedEvaluation; the capture
walkers descend into class elements. The executor creates the class/private
environments, drives `class_definition_evaluation_with_scope_and_factory` via
`Vm2ClassFactory`, restores env/private/strict state on finish and error, and
rejects bare constructor calls (`C()`, `.call`, `.apply`). The construct fast
path declines derived, default-derived, and field/private/decorator-bearing
constructors.

Heritage (`extends`), instance/static fields, static blocks, private elements,
decorators and auto-accessors still decline VM2 at the class boundary.

Verification: runtime lib suite 1383 passed; corpus differential 83 files, 0
mismatches; targeted test262 under `SLAG_VM=2` class/definition 65/65,
class/accessor-name-inst 45/45, expressions/class/method 42/42; clippy -D
warnings and cargo fmt clean.

## 2026-12-15 — VM2 class heritage

VM2 now lowers `class ... extends ...`. After `CLASS_BEGIN` establishes the
strict class environment, the compiler evaluates the heritage expression and
emits a new `CLASS_HERITAGE` opcode that resolves it immediately
(`IsConstructor`, superclass `prototype` read) before computed element names,
matching spec 15.7.14. The resolved `Heritage` lives in `ClassEvalState` and
is mirrored into two reserved frame registers for GC rooting. `class.rs`
exposes `Heritage`/`resolve_heritage` and a factory-aware
resolved-heritage entry point; raw-heritage callers keep their existing
behavior. Derived/default-derived construction and `super` bodies continue
on the safe IR fallback until their own slices.

Verification: runtime lib suite 1390 passed; corpus differential 83 files, 0
mismatches; targeted test262 under `SLAG_VM=2` statements/class/subclass
145/145, statements/class/definition 65/65; clippy -D warnings and cargo fmt
clean.

## 2026-12-15 — VM2 class fields and static blocks

VM2 class lowering now admits public instance fields, static fields and
static blocks. `ClassSite.elements` carries `None` for field/static-block
slots; instance field initializers remain AST `function::ClassField` entries
evaluated by `initialize_instance_elements`, and static field/static block
closures are still created through `DefaultClassFactory` (existing IR body
path). Computed field/static-field names evaluate in source order with the
other computed element names. Constructors carrying fields bypass the VM2
construct fast path and use the existing IR construction route.

Private fields/methods, auto-accessors and decorators still decline VM2 at
the class boundary.

Verification: runtime lib suite 1396 passed; corpus differential 83 files, 0
mismatches; targeted test262 under `SLAG_VM=2` statements/class/elements
1534/1534, expressions/class/elements 1428/1428; clippy -D warnings and cargo
fmt clean.

## 2026-12-15 — VM2 private class elements

VM2 now lowers private class elements. New `GET_PRIVATE`/`SET_PRIVATE` ops
resolve the private name through the running private environment and call
`context::private_get`/`private_set` (rooting operands across accessor calls);
`PRIVATE_IN` implements `#name in obj` with the non-object TypeError check.
The compiler lowers private member reads, plain/compound/logical assignments,
prefix/postfix updates, private method calls with receiver `this`, optional
chain private members and tagged-template private tags. Private fields,
methods, accessors and parser-desugared auto-accessors (`accessor x`,
`accessor #x`) compile natively; class/element decorators still decline VM2,
and `super`/`new.target` remain per-template IR fallback. Instance fields and
static initializers still execute on the existing AST/runtime path.

Verification: runtime lib suite 1408 passed; corpus differential 83 files, 0
mismatches; targeted test262 under `SLAG_VM=2`
statements/class/elements/private 187/187, expressions/class/elements/private
102/102; clippy -D warnings and cargo fmt clean.

## 2026-12-15 — arguments fallback narrowed, class name shadowing fixed

`arguments` no longer rejects whole scripts. `compile_script_with` now rejects
on `eval` anywhere (unchanged conservative rule) or `arguments` in script
lexical scope only; `build_function_template` returns an unsupported error
when a function's own lexical scope references `arguments` (walking nested
arrows because they inherit the binding, skipping nested ordinary
functions/methods/accessors/class field/static-block bodies). Those templates
become per-function IR fallbacks while the surrounding script/function runs
on VM2. `vm2_slots_safe` stays conservative, so nested `arguments` disables
script slots without disabling VM2.

Also fixed a class-name TDZ regression exposed by the full language sweep:
while compiling heritage and computed-key expressions, the class's own name
is now mapped to a runtime class-environment binding so it shadows enclosing
locals (`class x extends x {}` inside a function throws ReferenceError).

Verification: runtime lib suite 1413 passed; corpus differential 83 files, 0
mismatches; targeted test262 under `SLAG_VM=2` arguments 717/717; full
language sweep 23726/23726 after the class-name fix; clippy -D warnings and
cargo fmt clean.

## 2026-12-15 — VM2 new.target and FunctionEnv plumbing

`ExprKind::MetaProperty` now lowers `new.target` to `LOAD_NEW_TARGET`
(`context::get_new_target`); `import.meta` still declines VM2. Compiling
`new.target` sets `needs_this`/`captured_this` so the function frame builds a
`FunctionEnv` carrying `this` and `[[NewTarget]]` instead of using the direct
`this_slot` path; existing arrow propagation makes enclosing functions create
the shared env for `() => new.target` chains. Ordinary functions keep the
`this_slot`/method-leaf fast paths when they do not use `new.target`.

Verification: runtime lib suite 1418 passed; corpus differential 83 files, 0
mismatches; targeted test262 under `SLAG_VM=2` expressions/new.target 14/14,
expressions/super 94/94; clippy -D warnings and cargo fmt clean.

## 2026-12-15 — VM2 super property and method access

VM2 now lowers `super` property and method access. New `SUPER_THIS_CHECK`,
`SUPER_BASE`, `SUPER_GET_NAME`/`SUPER_GET_COMPUTED`,
`SUPER_SET_NAME`/`SUPER_SET_COMPUTED` and `SUPER_DELETE` ops back reads,
plain/compound/logical writes, prefix/postfix updates, calls (name, computed,
parenthesized, spread) and `delete super.x`; `SUPER_BASE`/`SUPER_THIS_CHECK`
preserve legacy evaluation order (this check before computed keys, base
capture before key coercion). Compiling any `super` usage forces the
`FunctionEnv` path (`needs_this`/`captured_this`) so `get_super_base` and
`resolve_this_binding` see the method home object and receiver; arrow
propagation covers arrows nested in methods. `super()` constructor calls,
tagged super templates, optional super chains and super private forms still
fall back to IR per template; fields/static initializers remain on the
existing runtime path.

Verification: runtime lib suite 1424 passed; corpus differential 83 files, 0
mismatches; targeted test262 under `SLAG_VM=2` `*super*` 505/505,
statements/class/super 8/8; clippy -D warnings and cargo fmt clean.

## 2026-12-15 — VM2 derived super() and construct fast path

VM2 now lowers derived-constructor `super(...)` and `super(...spread)` with
`SUPER_CTOR`, `SUPER_CALL` and `SUPER_CALL_SPREAD` (super constructor resolved
before arguments; construct with the running `new.target`, bind `this`, then
`initialize_instance_elements`). Derived constructor templates keep `this` in
a `FunctionEnv`, and derived VM2 construct frames start with an uninitialized
`this` (no pre-created object, no initial binding); `SUPER_CALL` binds it and
subsequent `this`/super access works. Derived frame returns are validated after
the callee frame is popped: object/function wins, `undefined` resolves the
bound `this`, other primitives throw TypeError. The construct fast path now
admits explicit derived constructors, including classes with fields/private
methods/decorator initializers (initialized by `SUPER_CALL`); base constructors
with fields/private/decorators and `default_derived` constructors stay on the
IR path. The superclass constructor itself still runs through the IR path.

Verification: runtime lib suite 1428 passed; corpus differential 83 files, 0
mismatches; targeted test262 under `SLAG_VM=2` `*super*` 505/505,
statements/class/subclass 145/145; clippy -D warnings and cargo fmt clean.

## 2026-12-15 — VM2 Annex B function declarations

Removed the VM2 Annex B rejection guards and lowered sloppy block/switch and
statement-position function declarations. Each body records Annex B hoist
targets by declaration span, adds var-scoped bindings (register or env,
reusing existing var/param/function bindings, suppressed for parameters,
`arguments`, lexicals and conflicts), and copies the block binding into the
var target at declaration evaluation through the new `ANNEX_B_COPY` opcode
(depth-addressed environment store; skips globals with a lexical declaration).
Statement-position declarations build a transient block environment for
self-reference independence and store the closure into the hoisted binding at
evaluation time. Strict block functions stay lexical-only. Script Annex B
targets global bindings and conservatively disables script slots when Annex B
declarations are present. `async`/generator block functions remain lexical.

Verification: runtime lib suite 1438 passed; corpus differential 83 files, 0
mismatches; test262 under `SLAG_VM=2`: annexB 1086/1086,
statements/function 451/451; full language sweep 23726/23726; clippy -D
warnings and cargo fmt clean.

## 2026-12-15 — VM2 using declarations

VM2 now lowers synchronized `using` declarations. `using` names join lexical
scopes as immutable (const-like) TDZ bindings in blocks, switch clauses,
function bodies, script top level and for/for-of heads; scopes that directly
contain `using` force a declarative environment record even when no binding is
captured. Initializers lower with NamedEvaluation, then the new `USING_INIT`
opcode calls `create_disposable_resource(Sync)` and registers the resource on
the current environment before immutable pattern binding. Disposal uses
`dispose_env_resources`/`Completion`: `EXIT_SCOPE` disposes normally; frame
return/fall-off and error routing dispose abandoned active environments
innermost-first and fold disposal errors into `SuppressedError`; `exec::run`
disposes the script base/global environment with the script completion.
`script.rs::is_constant_declaration` now treats `using`/`await using`
declarations as constant so global/function instantiation matches the spec.
`await using` declarations/heads still decline VM2 and fall back to IR.

Verification: runtime lib suite 1454 passed; corpus differential 83 files, 0
mismatches; test262 under `SLAG_VM=2`: `*using*` language 190/190,
built-ins `*disposable*` 22/22, annexB 1086/1086; clippy -D warnings and cargo
fmt clean.

## 2026-12-15 — VM2 with statements

VM2 now lowers `with` statements. Per-body analysis detects `with` (skipping
nested function/class bodies) and forces that body's local bindings into
environment records (params, vars, lexicals, catch/loop heads, Annex B and
using scopes), while nested functions keep local registers and only resolve
free names dynamically when their closure chain may contain a with object.
`ENTER_WITH`/`LEAVE_WITH` push/pop the object environment (`new_object_environment`
with @@unscopables support and nullish TypeError). Identifier operations use
uncached dynamic resolution (`dynamic_env` disables binding/global cell caches)
and a rooted per-frame reference stack (`RESOLVE_IDENT_PUSH`, `GET_REF_VALUE`,
`GET_REF_THIS`, `POP_REF`, `STORE_REF_POP`) for reference-before-RHS assignment,
compound/logical/update, destructuring stores, identifier calls (with-object
`this`), `typeof` and `delete`. With environments participate in unwind/return/
try/catch paths, and script slot certification is disabled for `with` scripts.

Verification: runtime lib suite 1465 passed; corpus differential 83 files, 0
mismatches; test262 under `SLAG_VM=2`: `*statements/with*` 181/181,
`*with*` language 706/706, annexB 1086/1086; clippy -D warnings and cargo fmt
clean.

## 2026-12-15 — VM2 decorators

VM2 now admits class and element decorators instead of declining them.
Decorator expressions stay on the existing `class.rs`/`decorators.rs` legacy
AST evaluation path inside `build_class`; the compiler exposes the frame
state that path needs. Decorator expressions are walked as captured regardless
of the surrounding walk's in-function flag, so bindings referenced by
decorators live in environment records (params, block/loop/catch scopes, and
nested closure captures alike). A decorated
class inside a function sets `needs_this`/`captured_this`, giving the frame
a `FunctionEnv` for `this`, `new.target` and `super` and keeping `this` out
of the direct slot path; existing arrow propagation carries the env
requirement outward. No new opcodes or `Chunk` fields were needed.

Verification: runtime lib suite 1475 passed; corpus differential 83 files, 0
mismatches; test262 under `SLAG_VM=2`: `*decorator*` 20/20,
`*statements/class*` 4367/4367, `*expressions/class*` 4059/4059, annexB
1086/1086, full language sweep 23726/23726; clippy -D warnings and cargo fmt
clean.

## 2026-12-15 — VM2 field and static initializer bodies

VM2 now compiles and executes class field initializer expressions, static
field initializers, and static blocks as strict zero-argument method
templates on the class site. `compile_class` synthesizes `{ return expr; }`
for fields with initializers (and the block body for static blocks) and
stores their templates in `ClassSite.elements`; an init-less field stays
`None`. `ClassFactory` gains `instance_field_initializer`; `build_class`
creates precompiled instance closures, sets their private environment, the
prototype home object (for `super`), and the `class_field_initializer`
marker, and stores them as traced `ClassField::initializer` values while
keeping the AST for fallback and name inference. `Vm2ClassFactory` now
instantiates static field and static block templates instead of delegating
to the legacy factory; unsupported bodies become fallback templates and run
through the AST-backed closure path.

Initializer calls from Rust/class.rs go through a standalone VM2 root call
entry (`vm2::call_with_vm2` / `exec::try_call_function`) that sets up
rooting, this/new.target binding, ExecutionContext cleanup, throwable
conversion, and the `class_field_initializer` depth protocol, falling back
to legacy `function::call` when the closure has no registered VM2 template.
`push_vm2_frame` lets a context-free root call use the callee record's
environment when there is no caller frame.

Verification: runtime lib suite 1485 passed; corpus differential 83 files, 0
mismatches; test262 under `SLAG_VM=2`: `*class*` 8749/8749, annexB
1086/1086, full language sweep 23726/23726; clippy -D warnings and cargo fmt
clean.

## 2026-12-15 — VM2 eval

VM2 no longer rejects a whole script for `eval`. A script containing any
syntactic direct eval call anywhere in its subtree forces every script-body
binding into environment records, disables script slots, and sets
`dynamic_env`. Top-level direct eval calls lower to new `EVAL_CALL` /
`EVAL_CALL_SPREAD` opcodes: when the callee is the realm `%eval%`
intrinsic, the executor calls `perform_eval(agent, source, strict, true)`
(non-string arguments returned unchanged); otherwise it performs an
ordinary call preserving the resolved receiver (shadowed and `with` eval).
Indirect eval stays on the normal call path. Any function-shaped template
(ordinary function, arrow, method, accessor, constructor, field/static
initializer) whose AST subtree contains a syntactic direct eval call is
emitted as a legacy AST fallback template, preserving `arguments`, local
`var` declarations, `this`/`new.target`/`super`/private env, and
sloppy/strict eval semantics. Catch-parameter `ScopeDef`s are marked so
Annex B.3.5 exempts them from direct eval's var/lexical collision check.
Also fixed indirect `%eval%` dispatch in `function::call_inner` to return
non-string arguments unchanged per spec.

Verification: runtime lib suite 1491 passed; corpus differential 83 files,
0 mismatches; test262 under `SLAG_VM=2`: `*eval*` 1166/1166, annexB
1086/1086, full language sweep 23726/23726; clippy -D warnings and cargo
fmt clean.

## 2026-12-16 — VM2 fallback-family performance check (unflattering)

The fallback slices above were gated on correctness only and landed without
performance referee rows. The live tracking plan is
`.agents/notes/programs/vm2.md`. Same-session interleaved runs, same
`target/release/slag.exe` binary, `--jitless`, min of 3 alternating runs,
checksums matched on every row:

| steady row | default ns/op | VM2 ns/op | VM2/default |
|---|---:|---:|---:|
| arith | 12.934 | 8.381 | 0.65 |
| prop_read | 2.724 | 1.915 | 0.70 |
| prop_write | 16.035 | 10.729 | 0.67 |
| call | 45.084 | 44.421 | 0.99 |
| array | 37.723 | 30.699 | 0.81 |
| string | 121.687 | 88.975 | 0.73 |

The steady `string` row regressed 47.31 → 88.975 ns/op on VM2 compared with
the 2026-12-14 record (default stayed ~122 ns/op), a 1.88x VM2 regression
against that record. The other steady rows held or improved slightly.

Direct feature rows (`tools/steady/features/`, run with
`node tools/steady/run.js --bin target/release/slag.exe --suite features --compare-env SLAG_VM=2 --rounds 3 --mode jitless`):

| feature row | default ms | VM2 ms | default/VM2 | verdict |
|---|---:|---:|---:|---|
| plain-class (3M `new C().m(i)`) | 1173.0 | 3108.0 | 0.38x | VM2 2.65x slower |
| decorators (3M decorated method loop) | 1149.8 | 3013.5 | 0.38x | VM2 2.62x slower |
| fields (500k derived ctor with fields) | 2011.6 | 2304.3 | 0.87x | VM2 1.15x slower |
| plain-field (500k base ctor with field) | 998.0 | 1569.5 | 0.64x | VM2 1.57x slower |
| eval-hot (10M loop + `var keep = eval`) | 138.4 | 84.4 | 1.64x | VM2 faster |
| eval-direct (10M loop + one top-level eval) | 7787.3 | 110.1 | 70.76x | VM2 faster (default uncertified generic) |

Landing fallback families on VM2 is not a performance win on class-shaped
rows: plain-class already shows a 2.65x VM2 regression with no decorators or
fields, so the overhead is in VM2's class construction/method path. P1 in
the VM2 program is to clear that before more fallback admission; P2 is the
steady string layout drift; P3 is async/generators, base constructors with
fields, and direct eval inside functions; P4 is the object/activation/template
phases from `vm-design.md`.

## 2026-12-16 — P0/P1: same-binary referee rows and VM2 class/global-cell fix

P0: the feature workloads are now tracked under `tools/steady/features/`
(`plain-class`, `decorators`, `fields`, `plain-field`, `eval-hot`,
`eval-direct`) and `tools/steady/run.js` supports `--suite steady|features|all`
and `--compare-env NAME=VALUE`, which runs the same binary interleaved with
the variable unset (A) and set (B) with checksum checks.

P1 root cause: `run_frame` disabled `GlobalCells` whenever `chunk.classes`
was non-empty, so any top-level script containing a class lost the global-cell
fast path for the whole frame, including code outside the class. The default
engine keeps its script-global path even when slot certification fails.
`GlobalCells` now records the entry environment and only serves cells/binding
paths while the current environment is pointer-equal to it; a class
environment temporarily disables fast cells while active. Base constructors
with fields/private methods/decorator initializers now take the VM2 construct
fast path and run `InitializeInstanceElements` in `new_op` before the
constructor frame (derived constructors still initialize via `SUPER_CALL`).

Same-binary feature rows (`--suite features --compare-env SLAG_VM=2 --rounds
3 --mode jitless`):

| row | default ns/op | VM2 ns/op | default/VM2 | prior |
|---|---:|---:|---:|---:|
| plain-class | 374.774 | 369.130 | 1.015 | 0.38x |
| decorators | 375.057 | 367.103 | 1.022 | 0.38x |
| fields | 4369.517 | 4110.684 | 1.063 | 0.87x |
| plain-field | 1940.590 | 1338.453 | 1.450 | 0.64x |
| eval-hot | 14.810 | 8.693 | 1.704 | 1.64x |
| eval-direct | 727.962 | 13.349 | 54.534 | 70.76x (noise) |

Steady rows on the same binary: arith 8.568 ns/op (1.58x over default),
prop_read 2.111 (1.35x), prop_write 11.211 (1.48x), call 45.493 (1.04x),
array 31.424 (1.28x), string 94.905 (1.32x). `call` no longer lags default;
`string` remains near 2x the 2026-12-14 47.31 ns/op record (P2).

Gates: runtime lib suite 1493 passed; corpus differential 83 workloads, 0
mismatches; test262 under `SLAG_VM=2`: full language 23726/23726, annexB
1086/1086; clippy -D warnings and cargo fmt clean.

## 2026-12-16 — P2: intrinsic calls keep the sync-free matched path

The 2026-12-15 intrinsic-member-call rework moved `CALL_INTRINSIC`'s script
sync from the instruction immediate to explicit `SCRIPT_FLUSH`/`SCRIPT_RELOAD`
ops around every call. The steady `string` loop therefore flushed `s` and
reloaded all three script slots each iteration even though the call resolved
to the matched `charCodeAt` intrinsic and ran no user code. The compiler now
encodes the flush table in the immediate again (`intrinsic | site << 8 |
(table + 1) << 16`, with the old explicit-op fallback when the 16-bit field
would overflow). The executor already had both halves: matched calls skip the
sync, and a mismatch falls back to `call_intrinsic_slow`, which flushes before
and reloads after the call.

Same binary, `--suite steady --compare-env SLAG_VM=2 --rounds 5 --mode
jitless` (noisy host; runner prints spreads): arith 8.953 ns/op (1.61x over
default), prop_read 2.258 (1.37x), prop_write 11.549 (1.49x), call 46.613
(1.03x), array 33.557 (1.25x), string 58.476 (2.18x, down from 94.905). The
residual vs the 2026-12-14 47.31 ns/op string record tracks the same VM2-only
drift on array and call (15-24%) while default stayed flat, so it is dispatch
layout growth rather than script sync.

Gates: runtime lib suite 1494 passed (new compile test checks the embedded
flush table); corpus differential 83 workloads, 0 mismatches; test262 under
`SLAG_VM=2`: full language 23726/23726, annexB 1086/1086; clippy -D warnings
and cargo fmt clean.

## 2026-12-16 — P3 slice: default-derived constructors and leaf external calls

Default derived constructors (`class D extends B {}`) had no VM2 template, so
`new_op` sent them to the legacy construct path. It now runs the spec
synthesis directly: `GetSuperConstructor` from the constructor's live
`[[Prototype]]`, `Construct` with `new.target = D`, then
`InitializeInstanceElements` for `D`. The other half of the class field cost
was the external call lane: `initialize_instance_elements` calls compiled
field initializer closures through `vm2::call_with_vm2`, whose
`try_call_function` always built a full VM2 stack, frame and root guard even
for a constant `x = 1` body (~1 us per field). `try_call_function` now tries
the leaf lane (`try_leaf_call`) for `leaf_eligible` chunks and falls through to
the full setup only when the leaf declines.

New feature row `tools/steady/features/default-derived.js`. Same binary,
`--suite features --compare-env SLAG_VM=2 --rounds 3 --mode jitless`: plain-class
1.061x, decorators 1.060x, fields 1.138x (was 1.017x), plain-field 1.853x (was
1.450x), default-derived 1.225x, eval-hot 1.620x, eval-direct 64.8x (noise).

Gates: runtime lib suite 1495 passed; corpus differential 83 workloads, 0
mismatches; test262 under `SLAG_VM=2`: language 23726/23726, built-ins
23821/23821, annexB 1086/1086; clippy -D warnings and cargo fmt clean.

## 2026-12-16 — default base constructors construct without a frame

A base class with no explicit constructor carried a VM2 template for the
synthesized `constructor() {}` and pushed a full VM2 frame on every `new`.
The default base constructor is now marked (`default_base`) and `new_op`
synthesizes it directly: create `this` with the callee as `new_target`, run
`InitializeInstanceElements`, return with no frame push. Both the VM2 and
legacy class factories use `instantiate_default_base_constructor`.

Same binary, `--suite features --compare-env SLAG_VM=2 --rounds 3 --mode
jitless`: plain-class 1.282x (was 1.061x), decorators 1.283x (was 1.060x),
fields 1.191x, plain-field 1.893x, default-derived 1.256x, eval-hot 1.559x.

Gates: runtime lib suite 1496 passed; corpus differential 83 workloads, 0
mismatches; test262 under `SLAG_VM=2`: language 23726/23726, built-ins
23821/23821, annexB 1086/1086; clippy -D warnings and cargo fmt clean.
