# The core-runtime program: object model, baseline tier, and call lanes

- Date: 2026-12-18
- Status: Phase 1-2 landed 2026-12-18; Phase 3a/3b landed 2026-12-20; Phase 4 T1/T2 landed 2026-12-18 and 4b (background compile) landed 2026-12-25 (4a baseline emitter parked on feature/baseline-emitter); Phase 5 baseline recorded and slice 2 (callee-prologue frame build) explored and reverted 2026-12-25; Phase 5 slice 3 (in-place lane scratch) landed 2026-12-25; Phase 6 budget written and in progress 2026-12-25.
- Benchmark home: `root@donoteat.nl` (6x AMD EPYC-Milan, 24 GB RAM, Ubuntu 24.04.5), node v24.24.0, rust 1.98.0.
- Baseline commit: `b3a7b5c2` (`main`).
- Supersedes: the phase order of [`core-structural.md`](core-structural.md) after its phase 4 stopped (2026-12-17). Its landed phases (1, 2, 5, 6) and its never-worse invariants stay.

## 0. The thesis

The previous program fixed the fallback's data structures and the
call/activation plumbing. A `perf` profile at `b3a7b5c2` says the remaining gap
is not the JIT's dispatch loop: on the object-heavy rows only 9-25% of samples
are in generated JIT code (`raytrace` 9%, `gbemu` 9%, `box2d` 19%, `deltablue`
25%), while the rest is the shared Rust runtime: object/shape/property
machinery, string creation and interning, glibc allocation, the Cranelift
compiler, and the certified-lane frame build. Only `navier-stokes` (pure
numeric, optimizing tier) is 87% JIT code, and it is 8.85x the interpreter.

The compiled tiers are thin wrappers over the same slow core the interpreter
uses. V8 gets those operations fast with maps (in-object properties, shared
descriptor arrays, transition caches, inline caches), pointer compression, a
page bump allocator, a fast baseline compiler (Sparkplug: no IR, no register
allocator), background compilation, and lightweight arguments/call frames. This
program rebuilds those cores instead of tuning the gate or another helper call.

## 1. Target

- **Primary metric**: the Octane geomean `node/slag` over the rows that score in
  both engines on the VM (`node v24.24.0`). Phase 0 records the baseline `G0`;
  the program target is **`G0 / 2`** (the gap halved), with no scored row below
  its `b3a7b5c2` score at a phase boundary. The last recorded sweep is the
  2026-12-11 survey's 64.5x on Windows; the VM baseline is re-measured in
  Phase 0 and is the number of record.
- **Never worse**: `jit/reg >= 0.95` on every scored row at a phase boundary
  (the baseline violates it on `box2d`: `jit/reg = 0.829`; Phase 4's tier/cost
  work must resolve it, or a gate correction ships before that boundary);
  corpus differential `mismatches=0` across jit/register/jitless/node; test262
  0 fail / 0 crash / 0 hang; `cargo clippy --workspace --all-targets -- -D
  warnings` and `cargo fmt --all --check` clean; docs in the same commit.
- **Not a target**: a single row's headline, a micro-benchmark, the corpus
  total, another gate knob, or a helper-call-count cut without a wall change.

**Mechanism referees** (self-time in the `perf` profile at `b3a7b5c2`; measure
the same build and rows after each phase):

| Referee | Baseline (b3a7b5c2) | Target |
|---|---|---|
| Object/property core on raytrace (`crux::object`+`crux::map` + `crux::string` + libc) | 28.4% + 5.5% + 14.7% = 48.6% | <= 24% (halved) |
| Mapped arguments + apply path on raytrace (inclusive) | `create_mapped_arguments_object` 31.3% + `do_call_apply` 14.6% = 45.9% | <= 10% |
| Allocator/copy share (libc + kernel) | raytrace 16.5%, box2d 9.5%, gbemu 12.6% | halve all three |
| Main-thread compile self-time | box2d 37.2%, gbemu 22.8%, deltablue 16.0% | <= 5% each |
| Call-lane machinery (`runtime::jit` + call-lane `Vm`) on deltablue | 24.2% | <= 10% |
| Per-call feedback/lane scans on gbemu (`record_call_site` 3.76% + `has_lane_step_hazard` 2.58% + `restore_control_state` 1.62%) | 8.0% | <= 1% combined |
| Tier split on box2d (`jit/reg`) | 0.829 | >= 0.95 |
| JIT vs interpreter on box2d/gbemu/pdfjs (`jit/jitless`) | 0.837 / 0.940 / 0.939 | >= 1.0 |

## 2. Measured baseline (2026-12-18, HEAD `b3a7b5c2`, VM)

The profile binary is `HEAD` built with `cargo build --profile prof -p cli`
(`CARGO_PROFILE_PROF_DEBUG=2` for call graphs; release codegen preserved) from
`/root/slag-p2b-env-src`; `/root/slag-lane1b` is the release binary of the same
source. `perf record -F 999 -g --call-graph dwarf,16384`; rows are
`/root/zoo/bench/<row>.js`; raw data is in `/root/perf/*.data` with flat
reports `*.flat.txt`. Hardware counters come from `perf stat` on
`/root/slag-lane1b`.

### 2.1 Tier split (2 rounds rotated, default gate, score median)

Higher score = faster; `reg` is `SLAG_OPT=0`, `jitless` is `--jitless`.

| row | jit | reg | jitless | jit/reg | jit/jitless |
|---|---:|---:|---:|---:|---:|
| richards | 703.5 | 724.5 | 243.5 | 0.971 | 2.889 |
| deltablue | 740.5 | 630.5 | 311.5 | 1.174 | 2.377 |
| raytrace | 517.5 | 504.0 | 449.5 | 1.027 | 1.151 |
| earley-boyer | 635.5 | 640.5 | 505.0 | 0.992 | 1.258 |
| splay | 3352 | 3403 | 3117.5 | 0.985 | 1.075 |
| navier-stokes | 6646 | 4987.5 | 751 | 1.333 | 8.850 |
| gbemu | 2462 | 2511 | 2620 | 0.980 | 0.940 |
| box2d | 1048.5 | 1265.5 | 1253 | 0.829 | 0.837 |
| pdfjs | 1225.5 | 1265 | 1304.5 | 0.969 | 0.939 |

Not measured in the split (slow rows, measure at Phase 0): crypto, regexp,
mandreel, code-load, zlib, typescript.

### 2.2 Tier gate (`SLAG_TIER_GATE=0` = lift everything; 3 rounds interleaved)

| row | gate on | gate off | off/on |
|---|---:|---:|---:|
| deltablue | 729 | 662 | 0.908 |
| raytrace | 508 | 466 | 0.917 |
| earley-boyer | 631 | 610 | 0.967 |
| splay | 3282 | 3240 | 0.987 |
| box2d | 1128 | 844 | 0.748 |
| gbemu | 2368 | 2343 | 0.989 |
| pdfjs | 1246 | 1206 | 0.968 |
| navier-stokes | 6256 | 6618 | 1.058 |

Gate policy is still right on 7 of 8 rows. Follow-ups (5 interleaved reps):

- box2d: default 1030 (963..1093), all-register (`SLAG_OPT=0`) 1172 (+13.8%),
  no-opt-nested (`SLAG_OPT_MAX_STEPS=1`) 1182 (+14.8%), no-respec
  (`SLAG_INLINE=0`) 1074 (+4.3%). The gate's nested-loop `<= 320`-step opt
  admission is a net ~14% loss on box2d; respec `force_opt` costs ~4%.
- navier-stokes: default 6446 (6356..6625), all-register 4908 (-23.9%),
  no-opt-nested 4961 (-23.0%), no-respec 6586 (+2.2%, within noise). The
  nested-loop opt body is the whole win. `SLAG_OPT_MAX_STEPS` sweep (2 reps):
  cap 1 -> 5044, 64 -> 4857.5, 128 -> 4801, 192 -> 6162.5, 256 -> 6290.5,
  320 -> 6546.5: the winning opt body is between 129 and 192 steps.
- The gate policy itself is not re-tuned in this program; box2d's `jit/reg`
  failure is recorded and must be resolved by the tier/cost phase.

### 2.3 Compile census (`SLAG_JIT_STATS=1`, `SLAG_JIT_COVERAGE=1`, `SLAG_JIT_COMPILE_MS=1`)

| row | wall | compile_ms | compile/wall | compiled | evicted | deopted | coverage bodies |
|---|---:|---:|---:|---:|---:|---:|---:|
| box2d | 4.8 s | 2098.6 | 44% | 120 | 7 | 9 | 95 |
| gbemu | 4.6 s | 1207.5 | 26% | 115 | 10 | 3 (3 refused) | 101 |
| deltablue | 2.0 s | 346.8 | 17% | 78 | 15 | 3 | 53 |
| pdfjs | 5.0 s | 641.1 | 13% | 63 | 2 | 3 | 53 |
| raytrace | 6.3 s | 291.0 | 5% | 42 | 0 | 0 | 32 |
| splay | 3.0 s | 142.1 | 5% | 28 | 0 | 0 | 22 |

`JIT_DUMP_CLIF=1` on gbemu reports 3 per-step refusals: `unsupported step`
(83, 195 and 321 steps).

### 2.4 `perf` self-time by dso

| row | mode | JIT code | slag binary | libc | kernel |
|---|---|---:|---:|---:|---:|
| deltablue | jit | 24.6% | 68.7% | 4.9% | 1.7% |
| raytrace | jit | 9.1% | 74.3% | 14.7% | 1.9% |
| raytrace | jitless | 0% | 83.9% | 14.5% | 1.6% |
| gbemu | jit | 9.0% | 78.3% | 4.9% | 7.8% |
| gbemu | jitless | 0% | 90.2% | 4.0% | 5.8% |
| box2d | jit | 18.6% | 71.9% | 5.8% | 3.6% |
| box2d | jitless | 0% | 91.3% | 4.0% | 4.7% |
| navier-stokes | jit | 87.1% | 9.3% | 0.5% | 3.1% |
| navier-stokes | jitless | 0% | 96.9% | 1.0% | 2.1% |

`perf` labels JIT code `[JIT] tid` in the dso report. In the flat symbol
report, JIT addresses are the high hex addresses (`>= 0x100000000`); the small
hex addresses in libc are stripped libc internals (for example `0xab1fc` is
inside glibc's malloc locker: `lock cmpxchg` / lock wake; `0x188599` is an AVX2
byte-compare routine).

### 2.5 Engine self-time split (jit rows, percent of samples)

`call lanes` = `runtime::jit` + the per-call `Vm` scaffolding
(`run_nested_construct`, `run_certified_call_nested_impl`, `save_scratch`,
`restore_scratch`, `run_leaf_entry`, etc.). `runtime other` includes the
interpreter's step helpers and `has_lane_step_hazard` / `record_call_site` /
`restore_control_state`.

| row | compile | interp loop | vm member ops | call lanes | crux obj/map | crux string+other | runtime other | libc | JIT code | kernel |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| deltablue | 16.0 | 1.7 | 7.6 | 24.2 | 6.4 | 5.5 | 6.0 | 4.9 | 25.1 | 1.7 |
| raytrace | 3.9 | 3.7 | 4.6 | 11.1 | 28.4 | 10.8 | 11.1 | 14.7 | 8.5 | 1.8 |
| gbemu | 22.8 | 15.0 | 13.1 | 4.4 | 4.2 | 4.1 | 12.7 | 4.8 | 8.8 | 7.7 |
| box2d | 37.2 | 5.2 | 6.6 | 5.4 | 5.6 | 3.9 | 6.5 | 5.9 | 19.0 | 3.6 |
| navier-stokes | 4.6 | 2.0 | 0 | 0 | 0 | 0 | 1.6 | 0.6 | 87.9 | 3.1 |

### 2.6 Hardware counters (`perf stat`, release binary)

| row | cycles jit / jitless | instructions jit / jitless | IPC jit / jitless | branch-misses jit / jitless |
|---|---|---|---|---|
| raytrace | 27.88B / 28.60B (-2.5%) | 62.92B / 72.77B (-13.6%) | 2.26 / 2.54 | 0.86% / 0.71% |
| gbemu | 20.40B / 22.87B (-10.8%) | 62.77B / 91.67B (-31.5%) | 3.08 / 4.01 | 0.70% / 0.29% |
| box2d | 20.61B / 17.76B (+16.1%) | 46.24B / 51.93B (-10.9%) | 2.24 / 2.92 | 1.39% / 0.80% |
| navier-stokes | 8.98B / 18.69B (-51.9%) | 37.63B / 77.54B (-51.5%) | 4.19 / 4.15 | 0.16% / 0.12% |
| deltablue | 8.77B / - | 24.08B / - | 2.75 / - | 0.98% / - |

`cache-misses` is not supported by the VM's PMU (always 0); `cycles`,
`instructions`, `branches` and `branch-misses` are.

### 2.7 Hot symbols and inclusive paths

- **raytrace_jit** inclusive: `step_construct_from_args` 62.5%,
  `run_nested_construct` 61.3%, `create_mapped_arguments_object` 31.3% (1.47%
  self), `JsObject::define_property_key` 16.8% inclusive / 5.77% self,
  `do_call_apply` 14.6%. Self: `get_own_property_key` 4.34%,
  `ordinary_property_lookup` 2.85%, `validate_and_apply` 2.11%,
  `ordinary_get_own_property` 1.84%, `has_own_property_key` 1.68%,
  `with_heap_cell<RefCell<EmptyMapCache>>`/`canonical_empty_map` 1.93%,
  `JsString::from_utf8` 2.90%, `intern` 1.41%, `Map::find` 0.92%,
  `Map::field_offset` 0.86%. libc: `0xab1fc` malloc lock path 3.82%,
  `malloc` 1.88%, `realloc` 1.49%, `0x188599` AVX2 compare 1.17%,
  `cfree` 0.53%. `raytrace_jitless`: `run_inner_inner` 14.13% and the same
  object/member costs.
- **deltablue_jit**: `certified_lane_inline` 12.26% self (19.33% inclusive),
  `certified_call` 1.16% self (18.63% inclusive), `save_scratch` 1.52%,
  `restore_scratch` 1.16%, `record_call_site` 1.16%,
  `run_certified_call_nested_impl` 1.05%, `get_member_name` 3.19%,
  `chain_cell_read` 2.24%, `Value::kind` 1.61%, `run_inner_inner` 1.27%.
- **gbemu_jit**: `run_inner_inner` 13.85% self, `get_member_name` 4.33%,
  `record_call_site` 3.76%, `member_cell_get` 2.74%,
  `CompiledBody::has_lane_step_hazard` 2.58%,
  `JsObject::has_own_property_atom` 2.25%, `restore_control_state` 1.62%,
  `run_certified_call_nested_impl` 1.09%. Also 3 bodies refused by the
  per-step tier (`unsupported step`).
- **box2d_jit**: `regalloc2::ion::Env::run` 5.03%, `run_inner_inner` 4.79%,
  `regalloc2::ion::Env::try_to_allocate_bundle_to_reg` 2.96%,
  `regalloc2::ion::Env::init` 2.90%, `cranelift::egraph::elaborate` 2.07%,
  `InstDataEtorIter::next` 1.73%, `BTreeMap::range` 1.38%,
  `certified_lane_inline` 1.38%, `member_cell_get` 1.24%,
  `machinst::compile` 1.21%.
- **navier_jit**: JIT code 87.9%, compile 4.6%, kernel 3.1%, interpreter 2.0%.
  **navier_jitless**: `run_inner_inner` 37.97%, `update_value` 8.89%,
  `cold_misc` 7.61%, `trunc` 5.36%, `get_member_computed` 5.25%,
  `crux::string::intern` 4.56%, `apply_binary` 2.54%, `lookup` 2.39%,
  `assign_computed_plain` 2.37%, `to_primitive` 2.15%,
  `array_element_get` 2.09%, `abstract_relational` 2.07%.
- **gbemu_jitless**: `run_inner_inner` 33.18%, `get_member_name` 6.28%,
  `has_own_property_atom` 2.84%, `member_cell_get` 2.73%, `cold_misc` 2.61%,
  `update_value` 2.37%, `decode_element` 1.76%, `trunc` 1.73%.
- **box2d_jitless**: `run_inner_inner` 32.68%, `get_member_name` 8.94%,
  `member_cell_get` 6.54%, `member_cell_get_map` 2.84%,
  `try_push_inline_call` 1.63%, `warm_store_put` 1.61%.

Key root causes visible in source:

- `raytrace.js:439` uses the ES5 idiom
  `function() { this.initialize.apply(this, arguments); }` (Prototype's
  `Class.create`). `create_mapped_arguments_object` (`runtime/src/function.rs:4689`,
  `crux/src/object.rs:2851`) builds a parameter-map object, allocates two
  `Function::create_builtin` closures per formal parameter, allocates
  `JsString::from_utf8` for every index/name, and runs full
  `define_property_key`/`define_property` for every argument, length, getter/
  setter, `@@iterator` and `callee`.
- Both compiled tiers go through Cranelift (`jit/src/compiler.rs: lower` then
  `assemble`), with `opt_level=speed`; there is no fast non-optimizing baseline
  compiler and compilation runs synchronously on the executing thread.
- `CompiledBody::self_call_eligible` calls `has_shared_vm_step_hazard()` which
  scans every step of the body on each call (`ir/bytecode.rs:2383`); only
  `certified_callee_eligible` caches its verdict.
- The interpreter's `CallFast` path calls `record_call_site` per call
  (`ir/vm.rs:3106`), which builds `callee_call_info` and clones the body `Rc`;
  it is active in JIT mode because feedback recording is on.
- Property keys and arguments still go through `JsString::from_utf8`/`intern`/
  `lookup` on hot paths, including computed member reads in `--jitless`.

## 3. Out of scope

- Tier-gate knobs (`SLAG_TIER_GATE`, `SLAG_TIER_GATE_LOOPS`,
  `SLAG_OPT_MAX_STEPS`, respec thresholds) and one-row gate patches. box2d's
  `jit/reg` failure is fixed by the tier/cost phase, not by retuning the gate.
- Step compaction (closed by the phase-3 kill), the superinstruction pass
  (refused, 0% of scored jit rows), helper-call-count cuts with no wall change.
- A from-scratch VM rewrite: keep the interpreter oracle and the tier
  architecture; delete special cases only when the core makes them obsolete.
- Corpus-total tuning, micro-benchmark headline work, docs-only follow-ups for
  a landed change.

## 4. Phase table

| # | Phase | Change | Referee | Expected | Gate / kill |
|---|---|---|---|---|---|
| 0 | Baseline | VM Octane node/slag sweep (15 rows) + profile baseline (this section) | `G0`; all §2 numbers | reproducible baseline | VM idle; prof binary release codegen; record in `perf.md` |
| 1 | Mapped arguments + apply | Store arguments indices in `ArgumentsSlots`/object slots; no per-formal getter/setter `Function` allocation, no parameter-map object with accessor defines, no `from_utf8` per index; fast `Function.prototype.apply` over an arguments object | raytrace inclusive `create_mapped_arguments_object` 31.3% + `do_call_apply` 14.6% -> <=10%; `define_property_key` 16.8% inclusive down | raytrace row >=1.4x, jitless too; corpus neutral | <15% raytrace gain or any corpus mismatch -> revert |
| 2 | Object/shape/property core | Shared descriptor arrays and transition-cached shapes; fresh-object define as direct slot/transition without descriptor validation; fast `get_own_property_key`/`ordinary_property_lookup`/`has_own_property_key`; remove `RefCell`/heap-cell empty-map lookup; ensure the shape atom index serves hot `Map::find`/`field_offset` | raytrace `crux::object`+`crux::map` 28.4% -> <=14%; define/get/validate self-time halved; box2d/gbemu member ops down | raytrace +30-50% with phase 1; box2d/gbemu +5-15% | <20% reduction on referees -> stop before phase 3 |
| 3 | Allocation + string keys | GC-arena/bump allocation for objects, property storage and strings instead of per-object libc malloc/realloc/memcpy; no per-object property-vector clone; `PropertyKey::Atom` end-to-end on define/get; no `JsString::from_utf8`/`intern` on hot paths (including argument indices) | libc(+kernel) share raytrace 16.5% -> <=8%, box2d 9.5%, gbemu 12.6% -> half; `from_utf8`+`intern`+`lookup` raytrace 5.5% -> <=2%; navier_jitless intern/lookup 8.2% -> <=2% | raytrace +20-40%, alloc-heavy rows +10-20%, jitless rows better | allocation share not -30% -> stop |
| 4 | Baseline tier + background compile | Sparkplug-style fast codegen for the per-step tier (two linear passes, no IR/regalloc, fixed frame slots, shared helper calls) or move Cranelift compilation off the main thread; optimize-tier admission by cost; resolve box2d's nested-loop opt admission and the 3 gbemu unsupported-step refusals | compile self-time box2d 37.2% / gbemu 22.8% / deltablue 16.0% -> <=5% each; `compile_ms`/wall; jit/reg >=0.95 all rows | box2d/gbemu/pdfjs jit >= jitless; storm rows +15-25%; deltablue +5-10% | compile share not <=5% on box2d/gbemu -> stop |
| 5 | Call lanes + feedback | Compile calls as direct native call sequences with a fixed frame layout instead of the certified-lane `JitCallContext`/frame build; precompute lane eligibility on the body; move feedback recording off the interpreter hot path | deltablue call-lane 24.2% -> <=10% (`certified_lane_inline` 12.26% -> <=3%); gbemu `record_call_site`+`has_lane_step_hazard`+`restore_control_state` 8.0% -> <=1% | deltablue +10-20%, raytrace/gbemu call paths +5-10% | <20% on call-heavy rows -> stop |
| 6 | Interpreter per-step cost (contingent) | Only if jitless rows still dominate after 1-5: address `run_inner_inner` 33-38% and step helpers (`update_value`, `cold_misc`, `trunc`, `get_member_computed`, ...) | jitless self-time table in §2.5/§2.7 | to be set from phase 1-5 results | only if jitless still dominates the geomean; <10% -> stop |

### Phase detail

**Phase 1 — Mapped arguments + apply.** `create_mapped_arguments_object` is
called for every sloppy call whose body observes `arguments`; the common ES5
constructor wrapper passes it straight to `initialize.apply(this, arguments)`.
Model the parameter map inside `ArgumentsSlots` (no visible object with
accessor descriptors; no two builtin closures per formal), keep index values on
the object, define `length`/`@@iterator`/`callee` through the fast fresh-object
path, and let `apply` read the argument indices and length directly. This is a
spec-conforming implementation of CreateMappedArgumentsObject, not a benchmark
hack; it also removes the `define_property_key`, `from_utf8` and allocator
samples that currently pile up under it. Rollback seam: keep the old builder
behind an env seam until the phase gate. Budget: 2-3 days.

**Phase 2 — Object/shape/property core.** Turn the shape into a shared,
immutable descriptor table with transition cache and per-map atom index used
unconditionally; make fresh-object property definition a slot append/transition
rather than `validate_and_apply`/descriptor-scan work; replace the
`with_heap_cell<RefCell<EmptyMapCache>>`/`canonical_empty_map` lookup with a
direct canonical map; make `get_own_property_key`/`ordinary_property_lookup`/
`has_own_property_key` short paths for maps with the atom index. This is the
core V8's objects-and-maps design exists for: in-object slots, shared
descriptor arrays, transition trees, dense maps. Rollback seam: old path behind
the existing property-entry seam until phase gate. Budget: 1-2 weeks.

**Phase 3 — Allocation + string keys.** Objects, `Props` vectors and strings are
still served by glibc (`0xab1fc` malloc locker, `malloc`, `realloc`, `memcpy`).
Move JS-object/property/string storage to the GC arena/bump allocator, avoid
cloning descriptor/property vectors per object, and carry `AtomId` property
keys end to end on define/get so no `JsString::from_utf8`/`intern`/`lookup`
runs per property operation (including argument index names and computed
member keys). Budget: 1-2 weeks.

**Phase 4 — Baseline tier + background compile.** 37% of box2d and 23% of
gbemu is regalloc2/Cranelift on the main thread. Split the tier: a fast
baseline lowering from `Step`s with fixed slots and direct helper calls (no
IR/regalloc), compiling in two linear passes like Sparkplug; keep the
optimizing tier for bodies whose hot-loop shape (navier stencil) pays after
the cost model. Then move the Cranelift compile off the main thread with the
GC-safe handoff. Also use the cost model to stop the box2d nested-loop
admission loss and support the 3 refused gbemu bodies (83/195/321 steps).
Budget: 2 weeks (4a baseline codegen, 4b background compile), each subphase has
its own gate.

**Phase 5 — Call lanes + feedback.** The certified-lane frame build
(`certified_lane_inline` 12.3% self on deltablue) and its scratch save/restore
are per-call Rust machinery. Emit calls with a fixed native frame layout and a
direct call sequence; cache `self_call_eligible`/hazard verdicts on
`CompiledBody`; stop `record_call_site` from doing a `Rc` clone and map insert
on every interpreted call (only record at sites the inliner will read, or use a
slot-indexed inline record). Budget: 1-2 weeks.

## 5. Dependencies and ordering

- Phase 1 is independent and validates the fresh-object define path before the
  wider core change; phase 2 needs no new external dependency; phase 3 rides on
  phase 2's shared shapes; phases 4 and 5 change the compiled-tier conventions
  and should follow 2/3 (they can run in parallel only if write sets are split
  cleanly); phase 6 is contingent on the phase 1-5 geomean.
- Phase 0's VM Octane sweep is a precondition for quoting `G0`; every phase
  boundary refreshes the same sweep and the profile referees.

## 6. Budget, rollback, unit of work

- Budget: Phase 0 one day; phases 1-5 roughly 6-9 weeks, one phase at a time.
  Phase 6 only with a new written budget.
- Rollback: each phase keeps the old path behind an env/feature seam or the old
  builder until its phase gate passes; a phase that misses its kill is deleted
  at its rollback commit, not carried.
- Unit: one phase per commit series; the per-commit 2% row gate is re-scoped to
  the phase boundary (intermediate commits say which rows regressed and why in
  the commit message); corpus differential, test262, clippy and fmt are never
  waived; docs ship in the same commits.

## 7. Measurement protocol

- **Profile build**: `. /root/.cargo/env && cd /root/slag-p2b-env-src &&
  CARGO_TARGET_DIR=/root/slag-prof-target CARGO_PROFILE_PROF_DEBUG=2 cargo
  build --profile prof -p cli` (~3 min). The profile inherits release codegen
  with line tables; do not quote timings from a different build.
- **Record**: `perf record -F 999 -g --call-graph dwarf,16384 -o
  /root/perf/<name>.data -- <prof-bin> [--jitless] /root/zoo/bench/<row>.js`.
- **Flat self-time**: `perf report --stdio -i <data> --no-children --sort
  symbol --call-graph none`; **inclusive**: add `--children`; **dso split**:
  `--sort dso`. Demangle with `c++filt`.
- **Counters**: `perf stat -e cycles,instructions,branches,branch-misses --
  /root/slag-lane1b <args> <row>.js` (cache-misses is 0 on this VM).
- **Compile/census**: `SLAG_JIT_STATS=1 SLAG_JIT_COVERAGE=1
  SLAG_JIT_COMPILE_MS=1 <bin> <row>.js`.
- **Row comparisons**: same-binary seams first (env switches in one binary),
  interleaved rounds, min-of-N; two-binary A/B only as a gate and never below
  the release-layout floor; keep a control row. Small rows (<5 ms) use the
  same-binary seam only.
- **Profile referees are primary**: wall scores drift; self-time shares on the
  same recorded row with the same prof binary are the structural evidence for
  a phase. Record both at every phase boundary.

## 8. Risks

- Object/shape changes reach GC tracing, `crates/jit/src/cells.rs` fixed
  offsets, the snapshot writer and the v8 facade; gates: full runtime/jit/crux
  tests, `--gc-stress`, test262, corpus differential.
- Baseline compiler surface: support the per-step tier's existing step subset
  first, fall back per body to the old tier/interpreter while in progress; the
  interpreter remains the equivalence oracle (`--jit-bench`).
- Background compilation needs GC-safe handoff; 4a (synchronous fast baseline)
  delivers most of the compile-share win without that risk; 4b is separate.
- Mapped arguments must preserve spec aliasing and test262 Annex B/strict
  behavior; keep the old path behind the seam until the phase gate.
- box2d's `jit/reg = 0.829` is a baseline violation of the never-worse rule;
  phase 4's tier/cost work must resolve it, otherwise a gate correction lands
  before the phase-4 boundary.
- Keep the corpus rows and other Octane rows in the gate; one row's big win is
  not the program's target.

## 9. Definition of done

- `G0` recorded on the VM with node v24.24.0 and the 15-row protocol; the final
  Octane geomean re-measured with the same protocol; `<= G0 / 2` or a recorded
  miss.
- Every mechanism referee in §1 met (or its phase killed and deleted) with the
  date, build and commands in `.agents/notes/perf.md`.
- Tier split: `jit/reg >= 0.95` on every scored row; `jit >= jitless` on
  box2d/gbemu/pdfjs; corpus 83 rows `mismatches=0`; test262 pass counts
  re-verified; clippy and fmt clean.
- Each phase's rollback path removed only after its gate; the perf journal
  entry and the area docs land with the phase.

## 10. Status

- **Phase 1 landed 2026-12-18**: mapped arguments + apply fast path.
  `ArgumentsSlots.mapped` separates mappedness from the now-optional
  `parameter_map`; creation uses `fresh_arguments_data_define` with cached
  atoms; the runtime attaches `@@iterator` once; `arguments_fast_list` feeds
  `create_list_from_array_like` and `Vm::do_call_apply`; `delete_key`
  materializes deferred Arguments first; Arguments shapes use a separate
  `canonical_arguments_empty_map` (arguments-kind bit in EmptyMapCache key) so
  JIT map-id cells cannot serve stale mapped fields. Gates: crux 326, runtime
  1276, jit 448, corpus 83 rows `mismatches=0`, fmt/clippy clean.
  Measured on VM (`/root/slag-lane1b` -> `/root/slag-args2`, interleaved):
  raytrace jit +52.5% median / +46.5% min, raytrace `--jitless` +36.8% / +38.7%,
  deltablue -2.7% median (3 reps), pdfjs +1.6%, gbemu +0.8%. Profile
  (`/root/perf/raytrace_jit_p1fix.*`): create_mapped_arguments_object 31.3%
  -> 18.63% inclusive, do_call_apply 14.6% -> 10.47%, define_property_key
  16.8% -> 0%, crux object+map+string+libc 48.6% -> 28.37%, libc dso 14.7%
  -> 3.67%. Referee mapped-arguments+apply <= 10% is not yet met (29.1%);
  residual is Map::find/get_or_create_child/define_fresh/index_atom (phase 2/3)
  and the mapped-with-formals parameter-map closures. Phase 1 gate passed
  (raytrace >= 1.4x, corpus neutral), so Phase 2 is next.
- **Phase 2 in progress (slice 1 landed 2026-12-18)**: small-map linear
  lookup (`<= 8` descriptors), 4-entry LRU transition cache covering string
  and symbol keys, and the fixed-table `index_atom` memo. Gates: crux 335,
  runtime 1276, jit 448, corpus 83 rows `mismatches=0`, fmt/clippy clean.
  VM (`/root/slag-args2` -> `/root/slag-args3`): raytrace jit +6.3%/+2.4%
  median (min +2.6/+3.1), raytrace jitless +4.1%, box2d 7-rep +3.5%,
  deltablue control within noise. Profile: Map::get_or_create_child 4.11%
  -> 2.72%, index_atom 2.26% -> 0.89%, Map::find 4.44% -> 3.81%, crux
  object+map+string+libc 28.41% -> 26.11%. Phase 2 referees not yet met
  (object+map target <= 14%, currently ~21%; object+map+string+libc target
  <= 24%, currently ~26%). Next slice: cached intrinsics and arguments-shape
  batch creation, then the broader property lookup/define core.
- **Phase 2 slice 2 landed 2026-12-18**: cached `%ThrowTypeError%` /
  `%Array.prototype.values%` intrinsics (plus `%Object.prototype%` getter
  reuse) and arguments-shape batch adoption through the arguments composite
  cache. Gates: crux 339, runtime 1278, jit 448, corpus 83 rows
  `mismatches=0`, fmt/clippy clean. VM (`/root/slag-args3` ->
  `/root/slag-args4`): raytrace jit 6-rep +7.4% median / +8.8% min (6/6
  pairs); raytrace jitless -0.7% median; box2d -0.5% (5 reps); gbemu -2.9%
  (3 reps, compile-heavy, walls near equal); deltablue control +3.0%.
  Profile: Intrinsics::get 3.30% -> 0.12%, create_mapped_arguments_object
  inclusive 19.56% -> 12.56%, Map::find 3.81% -> 1.96%,
  get_or_create_child 2.72% -> 1.26%, define_fresh 4.41% -> 1.70%.
  Remaining Phase 2 referees: object+map 19.75% (target <= 14%),
  object+map+string+libc 24.87% (target <= 24%); next target
  `Map::composite_child` self-time 3.53% plus broader property lookup/define.
- **Phase 2 slice 3 landed 2026-12-18**: lazy direct-indexed arguments shape
  cache keyed by `(mapped, count)` on the canonical Arguments empty map
  (`size_of::<Map>()` 280 -> 288 bytes, same 304-byte GcBox class); arguments
  shapes no longer touch the literal `composite` cache. Gates: crux 344,
  runtime 1279, jit 448, corpus 83 rows `mismatches=0`, GC-stress sweeps
  33/33 + 25/25, fmt/clippy clean. VM clean baseline (`/root/slag-args4b` =
  `dfc7ef54` vs `/root/slag-args6`): raytrace jit medians +2.6% (6 reps) /
  -1.2% (8 reps, ±13% outlier pairs, walls equal); jitless 8-rep +0.5%
  median, 7/8 pair wins; box2d -2.4% bimodal noise; deltablue control
  +3.5%. Profile: Map::composite_child 3.53% self gone,
  adopt_arguments_fields inclusive 5.70% -> 3.72%,
  create_mapped_arguments_object inclusive 12.56% -> 11.16%, crux
  object+map+string+libc 24.87% -> 23.05% (referee <= 24% met), object+map
  19.75% -> 18.05% (target <= 14% open; Map::find 2.41%, define_fresh 1.46%
  next).
- **Phase 2 slice 4 landed 2026-12-18**: compact `Descriptor` (offset =
  ordinal), 32-slot `small_index` hint + linear fallback, lazily boxed
  `descriptor_index`/`composite`, direct `define_fresh` fill, borrowed-key
  transition/cell APIs, `attrs_at`/`find_atom` lookups; Map 288 bytes / id
  offset 216 unchanged. The prototype-local canonical-map cache was dropped
  after review (strong transition-tree retention). Gates: crux 346, runtime
  1279, jit 448, corpus 83 rows `mismatches=0`, GC-stress sweeps 33/33 +
  25/25, fmt/clippy clean. Clean-baseline VM A/B (`/root/slag-args8-base` vs
  crux-only `/root/slag-args8-crux2`): raytrace jit +1.9% median / +2.5% min
  (5 reps), jitless +0.1% median, deltablue control +4.5%, box2d +1.8%
  median (8 reps, bimodal). Profile p3base -> p3cand: crux object+map 18.24%
  -> 16.84% (target <= 14% open), object+map+string+libc 22.30% -> 21.41%.
  A parallel runtime member-path slice (own-cell ordering + warm-store rooting
  and probe dedup) was rejected: the deferred root was a gc-stress UAF, and
  the fixed runtime-only binary measured -4.3% raytrace jit / -2.3% jitless /
  -3.6% deltablue control vs base, so it was reverted.
- **Phase 2 slice 5 landed 2026-12-18 (Phase 2 closed at gate)**: arguments
  apply fast path (`arguments_fast_read` validation + direct in_fields/vector
  reads, `arguments_fast_extend` without per-call Vec, validate-before-truncate
  stack contract, direct `adopt_arguments_fields` field writes; mapped
  zero-formal materialized layouts included). Gates: crux 351, runtime 1284,
  jit 448, corpus 83 rows `mismatches=0`, GC-stress sweeps 33/33 + 25/25,
  fmt/clippy clean. VM (`/root/slag-args8-crux2` -> `/root/slag-args10`): wall
  flat within noise (raytrace jit +0.7%, jitless -0.2%, deltablue -0.1%,
  gbemu 0.0%, box2d +9.4% bimodal noise). Profile p3cand -> p4a:
  arguments_fast_list 1.19% + adopt_fresh_vector_free_fields 1.12% gone, new
  arguments_fast_* 1.01%; adopt_arguments_fields inclusive 4.00% -> 2.63%;
  DSO slag 80.17% -> 79.57%, libc 3.74% -> 3.16%, kernel 2.58% -> 2.10%,
  JIT 13.39% -> 15.01%; crux object+map+string+libc 21.41% -> 20.74%.
  Phase 2 referee status: object+map 16.59% (target <=14% open),
  object+map+string+libc 20.74% (<=24% met); define/get/validate self-time
  near zero (define_property_key 5.77% -> 0, get_own_property_key 4.34% ->
  ~0, ordinary_property_lookup 2.85% -> ~0.7, validate_and_apply 2.11% -> 0).
  Phase 2 gate met; proceeding to Phase 4.

### Phase 4 design findings (drafted 2026-12-18)

- Compile cost is **98-99% Cranelift `ctx.compile`** (IR/egraph/regalloc/
  machinst): `SLAG_JIT_COMPILE_BREAKDOWN` on HEAD gives box2d clif 3201 ms /
  assemble 3205 ms, gbemu 1998/2002, deltablue 479/480; the opt IR lift+
  passes+verify are <0.5% and `ExecutableCode::new` ~4 ms. Tuning the opt
  front end cannot move the referee; the compile gate must bypass Cranelift.
- **gbemu refusals**: `Step::UpdateMemberComputed` exists in the interpreter
  (`cold.rs`) and opt lift, but has no `emit_step` arm or `step_name` entry;
  the 3 refused bodies (83/195/321 steps) are `++this.memory[0xFF05]` /
  `++parentObj.memory[0xFF44]` loops routed to the per-step tier. Adding the
  per-step arm (mirroring `UpdateMemberName`, plus a slow helper if needed)
  is the minimal T1.
- **box2d opt-admission loss**: `body_loop_count` (`compile.rs`) counts a
  `FastLoopHead` plus its `RunRegBody`/back-edge target as multiple headers
  and does not measure nesting, so the `<= 1` gate misclassifies box2d's
  sequential/small loops into the optimizing tier (18 opt bodies, 1032 ms of
  3205 ms codegen). Replace with real loop spans/depth plus an inner-loop
  numeric-stencil predicate (outer calls allowed like navier `lin_solve`),
  and gate respec/`force_opt` by the same benefit (note `feedback::inliner_wanted`
  doc says off-by-default while code defaults on).
- **4a baseline emitter**: a `crates/jit/src/baseline` direct x86-64 emitter
  (one analysis pass + one linear emit pass, no CLIF/regalloc), same entry
  ABI/`Compiled` metadata/working-region stack/helpers/safepoints as the
  per-step tier; fixed callee-saved bases and frame slots, helper calls direct
  (values live in traced stack/frame/spill slots, never only in a register
  across a helper). Ring 1 covers core stack/locals/arithmetic/control/member/
  calls/literals/context/loop LeafOps with per-body fallback for unsupported
  steps; `SLAG_BASELINE=0` seam. Baseline-first; promote to the optimizing tier
  only on a second-stage work threshold + static stencil benefit. 4b background
  compile is conditional on 4a missing the compile-share referee. (Parked
  2026-12-19 on `feature/baseline-emitter`; see the direction revision below.)
- Task order: T0 census diagnostic, T1 gbemu `UpdateMemberComputed`, T2 loop
  shape + opt admission + respec gating, T3a/T3b baseline emitter rings,
  T4 baseline-first promotion cost model, T5 conditional background compile.
  Referees: compile self-time box2d 37.2% / gbemu 22.8% / deltablue 16.0% ->
  <=5% each; `jit/reg >= 0.95` all scored rows; box2d/gbemu/pdfjs jit >=
  jitless; no scored row below `b3a7b5c2`; corpus/test262/gc-stress clean.
  T3-T5 are paused/superseded by the 2026-12-19 direction revision below.

- **Phase 4 T1 landed 2026-12-18**: `Step::UpdateMemberComputed` per-step
  lowering (inline Number path + slow helper mirroring `cold.rs`, `step_name`
  entry, interpreter-equivalence and GC-stress tests). `SLAG_JIT_STATS=1`
  gbemu `refused=3 -> 0`, `compiled=115 -> 154`. VM gbemu jit 6-rep +29.3%
  median / +20.5% min (6/6 pair wins; wall 4.68 s -> 4.17 s); box2d -1.2%
  bimodal; raytrace +1.8%; deltablue control -4.4%. gbemu profile cycles
  21.28e9 -> 17.26e9, JIT share 9.06% -> 17.84% (compile share in shares rose
  because 3 more bodies compile in a shorter run; absolute compile work is
  the remaining Phase 4 target). Gates: crux 351, runtime 1284, jit 450,
  corpus 83 rows `mismatches=0`, GC-stress sweeps 33/33 + 25/25, fmt/clippy
  clean. Next Phase 4 task: T2 loop-shape/opt-admission gate + respec gating,
  then T3 baseline emitter.
- **Phase 4 T2 landed 2026-12-18**: `LoopShape` intervals/depth + nested
  numeric-stencil predicate drives the automatic opt gate; respec splice
  promotion kept for register-tier callers after measuring that gating it lost
  deltablue -11.5%. Gates: crux 351, runtime 1299, jit 453, corpus 83 rows
  `mismatches=0`, GC-stress sweeps 33/33 + 25/25, fmt/clippy clean. VM
  (`/root/slag-t1-cand` -> `/root/slag-t2b-cand`): box2d +14.8% median / +7.4%
  min (6/6; opt 21 -> 2, default/reg 1.002), deltablue +7.2% (5/5; opt 13-14
  -> 5), navier -0.2% (opt 6 -> 4, default/reg 1.334), gbemu +0.3% (min
  +3.6; opt 20 -> 13), raytrace +9.0% (3/3, 3 reps). Compile ms box2d
  1875-1930 -> 1583, gbemu 1449-1481 -> 1438, deltablue 310-323 -> 262,
  navier 98.6 -> 100.5. Next: T3 baseline emitter (compile share still
  Cranelift-dominated; T2 only moved opt bodies to the register tier).

### 2026-12-19 direction revision: park the baseline emitter; audit Cranelift first

**What went wrong in the last two tasks.**

1. **T2's optimizing-tier gate is benchmark-shaped.** The condition on main is
   `SLAG_OPT && SLAG_TIER_GATE && !force_opt` and `steps <= 320`
   (`SLAG_OPT_MAX_STEPS`) and `body_opt_beneficial`: `max_depth >= 2`, an
   innermost loop with no calls/constructs/closures/literal allocations/
   import/arguments/suspend/destructure steps, and density floors
   (`numeric = arith + elem >= 4`, `arith >= 2`, `numeric * 5 >= span_len`,
   `numeric >= member_name`, `numeric + local >= 2 * member_name`). That was
   fitted to keep navier-stokes' stencil loops in opt and route box2d/gbemu/
   deltablue bodies to the register tier. The ~15% box2d gain came mostly from
   *removing* bodies from the optimizing tier, not from making the optimizing
   tier good. It is a temporary admission correction, not a general cost
   model, and must be replaced after the audit below.
2. **Respec must not be gated by the stencil predicate.** Measured on the
   baseline binary: disabling respec drops deltablue -11.5% median (3/3) while
   improving box2d +5.6% and gbemu +4.0%; respec-forced body sizes overlap
   across rows. Splice promotion stays allowed for register-tier callers.
3. **The baseline emitter was a third architecture.** `feature/baseline-emitter`
   holds `a567e753` (T3a-1 direct x86-64 skeleton) + `4fc9539e` (T3a-2 loops,
   safepoints, `FastLoopHead`/`RunRegBody`/LeafOps WIP, known safepoint-probe
   bug: the `setae` test follows an `xor` that clears flags, so it fires every
   back edge). Adding interpreter + per-step Cranelift + opt Cranelift + hand
   x86-64 emitter multiplies maintenance and already surfaced duplicate per-step/
   baseline bugs (postfix `UpdateLocal`, relational-jump TDZ, optional-chain
   `JumpIfNullishKeep` stack drift). It compiled ~0 hot Octane bodies without
   T3b's call/member/literal coverage, and its first useful gate would still be
   a compile-share target that only moves work off Cranelift rather than
   answering why the Cranelift compiler is weak.
4. **Compile share is a symptom; generated-code quality is the root question.**
   Compile time is 98-99% Cranelift `ctx.compile` (IR/egraph/regalloc/
   machinst), while the opt front end is <0.5%. At runtime the engine spends
   ~70-80% in helper/interpreter code (`slag` DSO) and JIT code is only ~9-17%
   of samples; the per-step tier emits one CLIF block per `Step` with most
   non-trivial work as helper calls and stack/frame memory traffic, and opt is
   only demonstrably faster on one stencil shape. We have not established that
   Cranelift is being used properly (SSA locals, helper-call shape, register
   allocation, pass quality, machine-code density), nor that it cannot be made
   fast enough.

**Fixes kept on main.** `403b535d` cherry-picks the non-baseline fixes from the
parked branch: `UpdateValueSlowWithOld` postfix `UpdateLocal` result, relational
jump TDZ checks, per-step optional-chain `JumpIfNullishKeep` stack contract, and
`FastLoopBind` non-Number coercion. `f0d2af37` (T1) and `8c96c04c` (T2) remain;
`8c96c04c`'s numeric-stencil gate is explicitly provisional.

**What to do instead (revised Phase 4).**

1. **Do not maintain a separate baseline compiler.** Keep main at the two
   Cranelift tiers for now. The parked branch is reference only; revisit a
   hand emitter only if the audit proves a single Cranelift compiler cannot
   meet both compile-cost and runtime constraints, and then it must *replace*
   the per-step tier, not live beside it.
2. **E1 — audit the Cranelift implementation (first task).** Dump CLIF and
   generated machine code for representative bodies: navier stencil (opt),
   raytrace/deltablue/gbemu member+call loops (per-step), box2d loops, and a
   small arithmetic body. Measure emitted instructions per Step, helper-call
   and memory load/store density, SSA/local-promotion quality, regalloc spills,
   and stack-map/rooting cost. Check whether the opt pipeline actually improves
   these bodies or only adds guards/expansion; check what the per-step CLIF
   looks like (one block per step, helper calls, loads/stores) and whether
   Cranelift idioms are being used at all. Include a same-body comparison of
   interpreter vs per-step CLIF vs opt CLIF time/op.
3. **E2 — characterise where runtime goes in compiled code.** Split JIT self
   time into native arithmetic/control vs helper calls vs frame/stack memory
   traffic per row; compare against interpreter instruction counts and helper
   shares. The goal is to explain why compiled rows are 10-265x node rather
   than assuming compile cost is the only problem.
4. **E3 — choose one architecture from evidence.** Either (a) fix/complete the
   single Cranelift compiler (SSA locals, direct calls, proper helper lowering,
   better opt passes, one tier that wins broadly) with compilation cost handled
   by a principled policy (work-based admission, deduplicated/persistent code,
   background compile), or (b) reject Cranelift on measured evidence and build
   one deliberately simple compiler architecture that replaces both tiers.
   Produce a written decision with referees before implementing either.
5. **E4 — replace the stencil gate with a real cost model.** Once E1-E3 show
   what the compiler can do, set tier admission by measured compile cost per
   step/body vs dynamic work/benefit (and background compile if needed), not
   by a hand-tuned inner-loop shape predicate. Until then, treat
   `body_opt_beneficial` as a temporary guard, not a design.
6. Keep corpus 83 rows `mismatches=0`, GC-stress sweeps, clippy/fmt, and the
   tier invariants (`jit/reg >= 0.95`, `jit >= jitless` on box2d/gbemu/pdfjs)
   as gates for every experiment; measure on the VM with clean same-binary
   A/B or clean-baseline profiles.

### 2026-12-19 E1/E2 audit results and E3 decision

**E1 — Cranelift codegen/CLIF audit (read-only dumps, local + VM).**

- Tier structure: per-step tier is a stack-machine lowering: one CLIF block
  per `Step`, every push/pop/top and local is a memory load/store, every
  step ends with an unconditional jump. Measured 18–64 CLIF insts/step,
  35–76 machine insts/step; e.g. `arith` per-step 53 blocks/372 machine insts
  for 20 steps. The opt tier removes the working stack only where typing/
  mem2reg succeeds; real navier `lin_solve` opt still has 41 FrameLoad +
  23 FrameStore + 11 ContextLoad + 11 UpdateValue in 145 IR ops -> 705 CLIF
  blocks/6466 machine insts.
- Cranelift codegen itself is sound when fed a tight SSA body: an `i++` int
  lane loop lowers to ~3 instructions / 3.1 cycles per iteration
  (`arith_inc` opt 11.3 instr/3.1 cyc vs per-step 30.8/13.8; `arith` with
  `i=i+1` stays f64 + `fcvt_to_sint_sat` at 50 instr/28.8 cyc opt).
  Micro bodies: opt beats per-step on numeric (196ms vs 243ms), member
  (572ms vs 1089ms), membercall (578ms vs 741ms), and stencil (436 vs 679ms)
  — opt is not inherently slow; the corpus losses are about polymorphism/
  guards/deopts/compile churn and large expansions (E2).
- Concrete optimizing-pass defects found:
  1. **Hot-path guard flushes**: `mem2reg::insert_flushes` inserts an
     unconditional `FrameStore` before every guard instead of in the guard's
     deopt branch; with unboxing it also emits `Canon` per flush. Stencil-local
     hot loop shows 10 FrameStore + 10 Canon per inner iteration; disabling
     typer drops census frame_store 14 -> 4 and canon 32 -> 13; disabling
     mem2reg lowers stencil dynamic instructions 9.85B -> 9.28B.
  2. **`UpdateValue`/`ContextLoad` typing gaps**: `UpdateValue` lifts as
     `Type::Unknown` and is absent from `narrow::is_numeric_inst`;
     `mem2reg::non_heap_slots` rejects any slot stored from an Unknown value,
     so every `i++` / slot-counter loop keeps its counter in a frame slot.
     `ContextLoad` is untyped and `Effects::call`, so captured closure
     variables (`width/height/rowSize/iterations` in navier `lin_solve`) are
     reloaded every iteration and block narrowing. Leaf bodies also get zero
     read guards (`guard_reads && !body.leaf`), leaving closure stencils on
     checked arithmetic (opt only 10% fewer instr than per-step).
  3. **`mem2reg::store_reach` fixpoint direction**: initializes
     `reach_out=false` and ANDs predecessors (least fixpoint) where this is a
     must-assignment analysis (greatest fixpoint); outer loop counters/
     accumulators stay `FrameLoad`/`FrameStore` on `twoloop`/stencil while
     the inner slot promotes.
  4. **Per-op expansion drives compile time**: Cranelift compile scales with
     CLIF size (~2.5–3 µs/CLIF inst): stencil-local 3151 insts -> 5.7ms,
     navier lin_solve 4808 -> 6.8ms, per-step set_bnd 20259 -> 27.6ms.
     Element/member/guard lowering expands into multi-way inline checks plus
     cold fallback/deopt blocks (e.g. 9-way typed-array read, per-guard deopt
     mirror blocks); Cranelift `ctx.compile` is 86–99.8% of compile time.
  5. **GC roots**: neither lowerer calls `append_user_stack_map_entry`; opt
     mirrors live heap values into explicit work-region spill slots (15/18/34
     slots for stencil-local/closure/navier lin_solve; 0 for arith), written
     unconditionally and never cleared; `SLAG_OPT_ROOTS=0` removes ~3.6% of
     dynamic instructions on stencil_t. Opt frames/callee-saves are often
     larger than per-step (624B/17 saves vs 304B/10 on stencil-local).
  6. Helper calls are always `movabs; call *%rax` + pending-byte check per
     call (lower priority; helper work dominates).

**E2 — runtime decomposition on main HEAD `796a62e7` (clean VM profile).**

- DSO self shares: navier-stokes 88.5% [JIT] / 9.0% engine; deltablue 26.2%
  JIT / 66.1% engine; box2d 22.5/68.6; gbemu 20.7/67.2; raytrace 15.3/78.7;
  pdfjs 4.6/78.1. Only navier is predominantly compiled code.
- Compile self-time: box2d 33.4% (1507ms/5s), gbemu 30.1% (1404ms/4.3s),
  deltablue 15.0% (313ms), pdfjs 10.6%, raytrace 5.9%, navier 5.0%.
- Deltablue is helper-bound: `runtime::jit` self 19.1%, `certified_lane_inline`
  14.17% self, `certified_call` 18.6% incl, `call_slow` 13.1% incl,
  `get_member_name` 9.7% incl. Gbemu: `has_own_property_atom` 5.14% self,
  string lookup/set paths ~2.3%, compile 30%. Box2d: interpreter
  `run_inner_inner` 4.19%, VM member helpers ~6%, compile 33%. Raytrace:
  interpreter VM ~30%, `runtime::jit` self 7.3%, crux object/map/string 14.7%,
  GC 5.8%. Pdfjs: GC/trace 37.2% (`Step::trace` 20.25%, `CompiledBody::trace`
  5.04%, `Map::trace` 4.90%, `collect_incremental` 1.31%).
- Call-heavy microbenchmark: JIT 229.8 ns/op vs interpreter 167.0 ns/op
  (1.38x slower) — call_slow/certified call overhead; numeric loop JIT 2.68x
  faster; property loop 3.21x faster.

**E3 decision.**

1. **Keep one Cranelift architecture.** Cranelift's own codegen is sound when
   given tight SSA IR; the defects are upstream in the opt lift/passes/
   lowering, and the per-step tier feeds it a stack-machine. Do not revive a
   separate baseline emitter; main stays at the two Cranelift tiers until the
   opt pipeline is fixed.
2. **Priority order (bounded tasks):**
   - **A1**: fix `mem2reg::store_reach` to greatest-fixpoint must-assignment
     and add promotion tests for outer counters/accumulators.
   - **A2**: move guard slot flushes out of the hot path into the guard's
     deopt branch (and avoid `Canon` for flushes); add deopt-reconstruction
     differential tests.
   - **A3**: type `UpdateValue`/slot counters (lift/narrow/mem2reg) and
     `ContextLoad` (type or hoist invariant loads); allow leaf-body guards
     where sound; extend the int lane beyond `plan_loop_int` (handle
     `i=i+1`/`(x+y)|0`, avoid software sat conversions).
   - **A4**: shrink/hoist per-op expansions (typed-array kind/bounds, member
     map guards, guard deopt blocks) and use Cranelift stack maps/root spills
     only where needed; this attacks both runtime instruction count and
     compile cost.
   - **E4**: after A1-A4, replace the provisional stencil gate with a
     measured work/cost admission model (compile ms vs dynamic benefit and
     background compile if needed).
3. **Parallel tracks outside opt IR (from E2):** call/helper lowering
   (`call_slow`/`certified_lane_inline`/`lookup_info` on deltablue/gbemu/
   box2d), member/object fast paths (raytrace/gbemu), and GC trace work
   (pdfjs immutable `Step`/`CompiledBody`/`Map` tracing, 37%). Each is a
   separate bounded program; do not fold into the opt pass fixes.

- **A1 landed 2026-12-19**: `mem2reg::store_reach` switched to a true
  greatest-fixpoint must-assignment (optimistic true, entry fixed false,
  unreachable-from-entry blocks forced false via a DFS); tests cover nested
  outer counter/accumulator promotion and conditional-store soundness.
  Gates: crux 354, runtime 1301, jit 459, aarch64 check, corpus 83 rows
  `mismatches=0`, GC-stress sweeps 33/33 + 25/25, fmt/clippy clean. No
  isolated speed claim yet (combined VM run with GC trace slice was flat on
  non-pdfjs rows; promotes more opt slots, measured after A2/A3).
- **GC trace slice landed 2026-12-19**: `CompiledBody` caches its immutable
  heap-edge list (steps/consts/reg_ops) keyed by first vector allocation with
  `Drop` cleanup and TLS `try_with` fallback (mutable scope/feedback/spec
  traced every time); `AgentRoots::trace` dedups shared `Rc<CompiledBody>` per
  root walk; `Map` tracks symbol-key presence in its padding (size/id offsets
  unchanged) so `Map::trace` skips key scans when no symbol keys exist.
  VM combined run (`/root/slag-main-audit` -> `/root/slag-a1gc-cand`): pdfjs
  +45.4% median / +36.5% min (3/3; wall 4.80 -> 3.41 s); `--gc-trace` minor
  avg 1329 -> 894 µs / max 11868 -> 2785 µs, major avg 2968 -> 1330 µs /
  max 12278 -> 2859 µs at identical collection counts; profile GC/trace self
  37.17% -> 10.36%, `Step::trace` 20.25% -> 0.06%, `CompiledBody::trace`
  5.04% -> 2.81%, `Map::trace` 4.90% -> 0.53%, cycles 22.01e9 -> 13.64e9.
  Other rows flat/within noise (navier +0.3%, gbemu +0.2%, box2d -2.5%
  bimodal, deltablue -0.9%, raytrace -0.9%). Gates: crux 354, runtime 1301,
  jit 459, aarch64 check, corpus 83 rows `mismatches=0`, GC-stress sweeps
  33/33 + 25/25, fmt/clippy clean. Next: A2 deopt-only guard flushes.
- **A2 landed 2026-12-19**: `mem2reg`'s guard flushes are now `Op::DeoptStore`
  (arg value, `Imm::Slot`) lowered only in the guard's cold deopt branch
  (`F64` bitcast + `canon_double`, `I32` `int_to_bits`), so a successful guard
  pays neither the store nor the raw-float canonicalization; `unbox` skips
  `Canon` for `DeoptStore`, `live` excludes it from GC safepoints (no root set
  or spill), `guard::run` drops a pruned guard's `DeoptStore`s, and a leftover
  unconsumed `DeoptStore` is refused by lowering. Gates: crux 354, runtime
  1301, jit 470, aarch64 check, corpus 83 rows `mismatches=0`, GC-stress
  sweeps 33/33 + 25/25, fmt/clippy clean. VM deterministic (doDeterministic)
  perf-stat A/B against a clean `4e49121a` base: raytrace/box2d/gbemu/navier
  dynamic instructions ~identical (-0.02%..-0.001%) — the current opt-tier
  stencil bodies guard rarely in their hot loops; a guard-heavy opt probe
  (`a2probe.js`, nested loops with member-read guards) measures -1.2%
  instructions / -1.5% cycles. Score deltas on the non-opt rows are
  noise/layout (instruction counts unchanged). Benefit is the mechanism and
  the A3 prerequisite, not an Octane row win. Next: A3.
- **A3 landed 2026-12-19 (partial)**: `narrow` types `Op::UpdateValue` as a
  Number when its operand is numeric (effects `pure`, never `Int`), which lets
  `mem2reg` promote `x++`/`x--` slots; `opt_lower` lowers a Number-typed
  `UpdateValue` inline (`f64 ± 1` + canonicalize, no tag branch/helper);
  `loop_counter` rewrites a bounded `UpdateValue p ± 1` counter to
  `IntAdd`/`IntSub` with an Int constant/init/param (the `p++` int lane).
  `unbox`/`emit_guard` move live-stack canonicalization for
  `Check`/`GuardType`/`GuardCallee` into the guard's cold deopt branch
  (`F64` bitcast + `canon_double`, `I32` `int_to_bits`), so raw floats in the
  mirrored stack no longer pay hot-path `Canon`. Gates: crux 354, runtime
  1301, jit 479, aarch64 check, corpus 83 rows `mismatches=0`, GC-stress
  sweeps 33/33 + 25/25, fmt/clippy clean. VM vs clean A2 base: navier-stokes
  score **+5.0% median (4/4 pairs)**, deterministic instructions 156.98B ->
  150.12B (-4.4%), cycles 37.13B -> 34.16B (-8.0%); box2d/gbemu/deltablue/
  raytrace deterministic instructions unchanged (-0.17%..+0.002%).
  - **A3b (ContextLoad Number read guard) rejected**: it promoted the
    remaining navier closure slots (frame_store 22 -> 0, frame_load 15 -> 0 per
    iteration) but regressed navier score -11% and cycles +12% (guards 29 ->
    73, canon 2 -> 15/iter, IPC 4.31 -> 3.95; icache/branch misses flat). The
    guard-per-read check and promotion-induced canon/move traffic cost more
    than the frame traffic it removed. Revisit after A4 (shrink guard/deopt
    expansion) or with a loop-invariant context-read strategy that adds no
    per-iteration guard. Remaining A3 items: ContextLoad typing/hoisting,
    leaf-body guards where sound.
- **A3b landed 2026-12-19 (revisited)**: `Step::LoadContextSlot` takes the
  typer's Number read guard when `guard_reads` is on, and `unbox` only keeps a
  loop-header parameter raw when every hot instruction use is raw-friendly
  (boundary uses like `UpdateValue`/element keys keep it a canonical Number
  word; terminator uses do not clear raw). Gates: crux 354, runtime 1301, jit
  484, aarch64 check, corpus 83 rows `mismatches=0`, GC-stress sweeps 33/33 +
  25/25, fmt/clippy clean. VM vs A3: navier-stokes score +2.4% median (5 reps,
  3/5 pair wins), deterministic instructions 150.12B -> 146.08B (-2.7%),
  cycles 34.20B -> 33.67B (-1.5%); box2d/gbemu/deltablue/raytrace
  deterministic instructions unchanged. Cumulative vs clean A2: navier
  instructions 156.98B -> 146.08B (-6.9%). Remaining A3/A4 items: leaf-body
  guards where sound, ContextLoad hoisting, guard deopt expansion shrinking,
  root spill reduction (the `SLAG_OPT_ROOTS=0` ~2.3% gap remains; A4a/A4b
  root-dedup attempts did not capture it).
- **A4 partial (gate shrink) 2026-12-19**: `index_gate::canonical_index` now
  uses one unsigned compare on the converted i64 for the `[0, 2^32-1)` range
  check after the exact f64 round trip (5 CLIF ops vs 9 per element access,
  shared by both tiers' eight element sites). Targeted jit tests pass (484);
  no new VM run per measurement budget. Prior A4 root-spill attempts (pure
  safepoints, frame-anchored dedup, and both combined on top of A3b) measured
  no instruction delta and were reverted.

### 2026-12-20 Phase 3 kickoff: allocation + string keys

Phase 3 is the next unstarted phase in the plan's order (§4/§5): move
object/property/string storage off per-object libc malloc/realloc and carry
property keys as `AtomId` end to end, so no `JsString::from_utf8`/`intern`/
`lookup` runs per property operation. The phase's own referees: libc(+kernel)
share halved (raytrace 16.5% -> <=8%, box2d 9.5%, gbemu 12.6% -> half);
`from_utf8`+`intern`+`lookup` raytrace 5.5% -> <=2%, navier_jitless
intern/lookup 8.2% -> <=2%; kill if the allocation share does not drop 30%.

Slices:

- **3a — AtomId property keys end to end (this slice).**
  - `context::to_property_key`: fast paths for the primitive keys that run no
    user code, before `to_primitive`/`to_string`/`intern`:
    - String: use the existing agent string-box -> atom cache (the
      `ComputedReadCell` table in `ir/cells.rs`, indexed by the key Value's
      bits; strings are immutable and the interner append-only) and on a miss
      `crux::intern(s.as_slice())` directly — no `to_string` owned `JsString`
      copy. All computed read/write/RMW paths share this cache through
      `to_property_key`.
    - Number: a canonical array index (`0 <= n < 4294967295`, integral;
      `-0` maps to `index_atom(0)`) resolves with `crux::string::index_atom`
      without formatting the number or interning it; other numbers fall
      through to ToString + intern.
    - Symbol is its own key; Boolean/Undefined/Null use `intern_utf8` of the
      literal instead of allocating a `JsString` via `to_string`.
  - `crux::convert::to_property_key`: the same String/Number/Symbol fast
    paths (no agent cache there).
  - Rollback: single revert; no data-layout or format change.
  - Gate (slice, folded into the phase gate): targeted crux/runtime tests,
    clippy, corpus `mismatches=0`, GC-stress sweeps; profile check of the
    `intern`/`lookup`/`from_utf8` shares and `from_utf8`-allocation removal.

- **3b — property storage in the GC arena.** Replace `SmallProps.heap:
  Vec<(PropertyKey, Property)>` with an arena-allocated, GC-owned property
  slot box (`PropSlots`: payload `len`/`cap` plus trailing entries, allocated
  through a new variable-size box constructor `Gc::new_with_tail`). Spill
  from the 2 inline slots allocates a 4-slot box; growth allocates 2x and
  copies (the old box becomes GC garbage). `SmallProps::trace` visits the
  slot box and the box's `Trace` walks the live entries; `heap_size` drops to
  0 for the arena-held slots. Installing a young slot box into a possibly-old
  `JsObject` takes the old→young write barrier (`Props` keeps its owner box
  identity, linked at `JsObject::link_self_handle`, or the install goes
  through a `JsObject`-level borrow guard). `remove`/`truncate` mutate the
  box in place and move back into the inline slots when `len <= 2`;
  `SmallProps::clone` copies into a fresh slot box.
  - Gate: crux/runtime/jit tests, GC-stress sweeps 33/33 + 25/25, corpus
    `mismatches=0`, profile `malloc`/`realloc` share on the referee rows.

- **3c — string storage in the GC arena.** `JsString::Flat(Arc<[u16]>)` and
  the rope/cons/sliced flatten caches move to arena-allocated unit boxes
  (`Gc<Units>`, trailing `[u16]` via `Gc::new_with_tail`), traced by the
  parent `JsString`; `from_utf8`/`from_utf16` fill the unit box directly
  (no intermediate `Vec` + `Arc` copy). Every owned `JsString` stored outside
  a traced box (`LOOKUP_MEMO`, caches, etc.) is audited and either rooted or
  kept on non-GC storage first.
  - Gate: corpus `mismatches=0`, GC-stress, string/allocation profile shares.

- **Phase 3a/3b landed 2026-12-20** (working tree, commit
  `perf(crux): move spilled properties to the GC arena`): `SmallProps`' spilled
  property vector is now an arena-allocated GC box (`PropSlots`: box payload
  `len`/`cap` plus trailing entries via `Gc::with_tail`), grown by allocating
  a 2x box and copying (the old box is GC garbage), with `Trace` visiting the
  slot box and its live entries; old-object -> young-box installs take the
  `write_barrier_owner` path at `PropsMut::drop`, and an old slot box that
  gains a young property value is remembered itself (`write_barrier_box`).
  `JsObject` payload 304 -> 296 B (same 320 B arena class; `Function` pad
  16 -> 24 B keeps the 512 B class). `context::to_property_key` and
  `crux::convert::to_property_key` gained primitive fast paths (String via
  the agent string-box -> atom cache, canonical Number index via
  `index_atom`, Symbol/literal keys without `to_string`). Gates: crux 354,
  runtime 1301 (+2 new old-object/slot-box minor-barrier tests), jit 484,
  fmt/clippy clean, GC-stress sweeps 33/33 + 25/25, corpus 83 rows
  `mismatches=0`. Perf A/B on the VM is still pending (the push/build
  step was interrupted).

- **Call-path and member-probe fast paths landed 2026-12-20**: `CompiledBody::self_call_eligible` caches its verdict in `self_gate` (the per-call step scan `has_lane_step_hazard`, 2.58% self gbemu); `record_call_site` takes a monomorphic repeat-callee fast path (`CallSite::repeat_on` / `Feedback::repeat_call`, no body lookup or diagnostic atomics unless `SLAG_FEEDBACK`) and `callee_call_info` borrows the compiled body instead of cloning its `Rc` (3.76% self gbemu, 1.16% deltablue); `JsObject::has_own_property_atom` exits on the lock-free empty-property mirror before the `RefCell` borrow (5.14% self gbemu). Two new `feedback` tests cover the repeat fast path. `cargo check -p runtime --tests` clean; targeted tests run before the new tests: feedback 17, ir 86, certified 10, crux object 120, jit 484.

**Recorded negative (Phase 4 A4 block layout, deprioritized).** On `e056916e`
(`/root/slag-a3c-cand`): box2d compiles 100 events / 12,204 steps / 1696.5 ms,
gbemu 164 / 11,064 / 1515.7 ms; `JIT_DUMP_CLIF=1 JIT_DUMP_SITE=712` is 114,872
CLIF insts in 25,690 blocks with a `jmp` per step. Synthetic 16-step bodies
(`SLAG_OPT=0`): arith 439 CLIF insts / 1.6 ms, member read 721, array read 652,
call 818. Step-boundary jumps are ~3% of the CLIF; the bulk is inlined probe
expansions. Block layout has no proof of a material win, so it is dropped.

### Phase 5 baseline and slice-2 result (2026-12-25, HEAD `bd10e224`)

- Fresh `SLAG_LANE_STATS=1` sweep on the VM (`/root/slag-mapped`, one run per
  row): the certified-lane frame build (pre-entry) + restore is richards
  62.68% + ~15.6% (~78% combined), deltablue 47.73% + ~14.3% (~62%), raytrace
  21.14%, typescript 16.37%, gbemu 15.36%, earley-boyer 12.36%, box2d 8.74%,
  pdfjs 7.58%, crypto 4.69%, mandreel 2.18%, splay 1.79%, zlib 1.25%, regexp
  0.63%, navier-stokes/code-load 0% (no lane frame reached). Deltablue per
  phase (instrumented cyc/call): lookup 33.5, this 30.1, scratch 33.7, resize
  40.8, fill 28.2, ctx 62.0, restore 75.0 (pre 250.7). Full table in
  `.agents/notes/perf.md` 2026-12-25.
- **Instrumentation correction (same entry):** each `lane_stats::lap` adds
  ~20-25 cycles of `rdtsc` + atomic RMW to the next lap's delta, so the six
  pre-entry laps inflate `pre_cyc` by ~120-130 cycles/call and the table's
  shares are ~2x the real ones. Real deltablue pre ~143 + restore ~63 =
  ~36% of the TSC window (not 62%); richards ~44% (not 78%). Real deltablue
  phases: restore ~63, ctx ~45, lookup ~20-25, resize ~20-22, scratch
  ~13-17, this ~8-10, fill ~6-8.
- **Slice 2 — callee-prologue frame build (explored and rejected).** Implemented
  the `JitCallContext` lane fields, `lane_prologue` flags, stack-pointer/cap
  offsets and the per-step entry prologue driven by the body's static
  `ScopeInfo`; all tests, clippy and corpus (83 rows, five modes,
  `mismatches=0`) passed. Deltablue cycles were flat after unrolling the tail
  (median 9054M vs 9055M; instructions -2-5%, IPC down), so the slice was
  reverted (perf.md 2026-12-25). The frame fill is not the lever: the Rust fill
  is already cheap and vectorized.
- **Next Phase 5 work:** the remaining real lane costs were restore ~63, ctx
  copy ~45, lookup ~20-25, scratch ~13-17. The scratch/restore item landed as
  slice 3 (see below) and the member-store runner-up landed as a separate
  slice; remaining: ctx copy ~45 and lookup ~20-25.
- **Member-store slice (2026-12-25, after the Phase 5 rejection):** the
  `SLAG_MEMBER_STATS` store sub-buckets showed the compiled narrow helper was
  dominated by vector-authoritative map-described keys, with the pinned O(1)
  vector write gated to `>= INLINE_FIELDS` and the scan fallback never warming
  the shape cell. `store_pinned_vector_slot` now serves every mapped key and
  `set_member_slot` records the `(map id, name)` read cell after the scan
  fallback. VM: gbemu instructions -1.3% (49.77B -> 49.12B), typescript -1.26%
  (278.5B -> 275.0B), box2d -0.3%, splay/raytrace neutral; census
  `store_slot_vector_write` 2.92M -> 47 (gbemu), 1.45M -> 40k (box2d),
  21.5M -> 22k (typescript). Gates green; corpus 83 rows `mismatches=0`;
  test262 four areas and gc-stress 0 fail. Details in perf.md 2026-12-25.
  The residual gbemu store cost (~5.4% self) is the helper call + guard; an
  inline machine vector store needs a machine-addressable vector layout.
- **Phase 5 slice 3 — certified-lane scratch save/restore (2026-12-25, landed
  after `aeb57fbe`):** `Vm::save_scratch_init(&mut MaybeUninit<VmScratch>,
  full, env_swapped)` writes the 120-byte `VmScratch` in place
  (`MaybeUninit::write`, folding `save_scratch_full`'s `control_saved` flip)
  and `Vm::restore_scratch(&VmScratch)` reads it by reference; the two
  compiled lanes and the five interpreter nested-run sites use one
  uninitialised slot, removing the sret-temp + aggregate-copy store-forwarding
  stalls (prof: `certified_lane_inline` 15.70% -> 13.01% self, top instruction
  65.6% -> 4.3%; `restore_scratch` 1.93% -> 1.41%). VM scores (interleaved,
  median): deltablue 799 -> 849 (+6.3%, 7/7 pairs), raytrace 880 -> 938 (+6.6%,
  9/9), earley-boyer 711 -> 730 (+2.7%, 3/5), gbemu +1.3%, richards +1.3%,
  box2d +1.2%, typescript -0.5% (flat). Gates green; corpus 83 rows
  `mismatches=0`; test262 four areas 23726/1086/3365/23821; gc-stress 33/33 +
  25/25. Details in perf.md 2026-12-25, including the time-boxed-runner metric
  trap: `perf stat cycles:u` on these rows is constant by construction; use
  the printed score, or set `BenchmarkSuite.config.doDeterministic = true`.
  **Remaining Phase 5 lane costs:** ctx copy ~45 cycles/call (the ~30-field
  `JitCallContext` literal at fixed offsets generated code reads) and lookup
  ~20-25 (`resolve_cached_callee`). The callee-prologue slice was re-tested
  with deterministic row copies and rejected again: instructions -0.8%, cycles
  flat on deltablue and +1-4% worse on richards/earley-boyer (perf.md
  2026-12-25); the Rust frame fill is not the lever.

## 11. Phase 6 — interpreter per-step cost (budget written 2026-12-25)

Gate for opening the phase: the jitless rows still sit below the default tier on every scored row and well below node (`gbemu` jitless 2411 vs jit ~3700; `box2d` 1317 vs ~1390; `raytrace` 716 vs ~930; `navier-stokes` 776 vs ~4000; `typescript` 3237 vs ~3570): the default tier still runs the interpreter on most rows, so the interpreter per-step cost sets the floor for both modes. `--jitless` self-time at HEAD `f918cd75` (`/root/slag-scratch`, `perf record -F 999`, 1s rows, one run per row):

| row | run_inner_inner | next hot self-time symbols |
|---|---:|---|
| gbemu | 34.3% | get_member_name 7.0, has_own_property_atom 3.3, cold_misc 3.2, update_value 2.2, member_cell_get 2.0, get_member_computed 1.9, trunc 1.8, do_call_fast 1.8, apply_binary 1.6, assign_computed_plain 1.6, ContextStack::push 1.4, string::lookup 1.3 |
| box2d | 39.4% | get_member_name 10.3, member_cell_get 5.75, member_cell_get_map 2.56, warm_store_put 1.7, try_push_inline_call 1.5, do_call_fast 1.2, ContextStack::push 1.1 |
| raytrace | 22.3% | get_member_name 5.7, run_nested_construct 3.8, ContextStack::push 2.6, assign_member 2.5, run_inner 2.3, do_call_fast 2.0, GC 2.0, run_leaf_entry 1.9, try_push_inline_call 1.9, restore_control_state 1.6 |
| navier-stokes | 38.0% | cold_misc 8.3, update_value 6.8, intern 6.3, get_member_computed 5.4, trunc 4.5, array_element_get 3.8, lookup 3.6, assign_computed_plain 2.6, array_element_write 2.6, to_primitive 2.0 |
| typescript | 21.7% | get_member_name 5.9, member_cell_get 2.65 |

Slices (each one commit series, measured jitless first, deterministic row copies where possible; budget ~1 week):

- **6a — canonical array-index check without libm `trunc`** (navier jitless `trunc` 4.5% + `get_member_computed` 5.4% + `to_property_key`): the `number.fract() == 0.0` guard lowers to a libm `trunc` call on x86-64 baseline; replace with an integral/range compare behind one `crux::convert` helper, used at `context::to_property_key`, `crux::convert::to_property_key`, `Vm::get_member_computed`/`assign_computed_plain`/`compound_member_computed`/`update_member_computed` and the `assign_member_computed` helper in `jit.rs`. Referee: `trunc` out of the profile; navier jitless +>=3%; keep only if the deterministic navier jitless cycles drop.
- **6b — `update_value` Number fast path** (navier jitless 6.8% self, gbemu 2.2%): check `old.as_number()` before `to_numeric` (which is generic and inlined into update_value's self-time) and return `(*old, Number(n +- 1.0))`; keep BigInt/other values on `to_numeric`. Referee: `update_value` self share; navier jitless.
- **6c — compound computed member read/write without re-boxing the key** (navier jitless `intern` 6.3%, `lookup` 3.6%, `cold_misc` 8.3%): `GetMemberComputedKeep` converts the key via `to_property_key` and then re-boxes the resulting atom via `crux::lookup(id)` + `Handle::new` (a fresh GC string box per compound op) so the write step can convert it again; the re-boxed string misses the computed-read cell and re-interns in `AssignMemberComputed`. For primitive keys (Number/String/Symbol/Boolean/nullish) ToPropertyKey is pure and repeatable: keep the ORIGINAL key Value on the stack, serve the read through `get_member_computed`'s numeric/cell fast paths instead of generic `get_property_key`, and let `AssignMemberComputed` reconvert the primitive key (Number -> `index_atom`, no intern/allocation). Only an object/function key (whose ToPrimitive can run user code) keeps the converted key. Referee: `intern`/`lookup` out of the navier profile; navier jitless +>=5%; gate: deterministic navier jitless cycles.
- **6d — move the hottest `cold_misc` steps inline into `run_inner_inner`** (navier `cold_misc` 8.3%, gbemu 3.2%): census the executed step variants with `--features step-stats` on jitless rows; move the top arms (e.g. `GetMemberComputed`, `GetMemberComputedKeep`, `AssignMemberComputed`, `JumpIfTrue`/`JumpIfFalseKeep`, `JumpIf*Imm`, `StoreLocal`, `Inc`/`Dec`, `LoadGlobal`/`StoreGlobal`, `PushStr`, `TemplateSub`) inline, leaving the truly cold ones in `cold_misc`. Referee: `cold_misc` self share; jitless rows.
- **6e — interpreter named-member read path** (box2d jitless 10.3% `get_member_name` + 7.4% `member_cell_get` inclusive, gbemu 7.0%): streamline `get_member_name`/`member_cell_get`: two `length_atom()` OnceLock loads per read, the redundant kind test after `member_chain_get`, the chain-cell probe ahead of the own cell; collapse/hoist and check the own-property warm value cell first. Referee: `get_member_name`+`member_cell_get` shares; box2d/gbemu jitless.
- **6f — interpreter call path** (raytrace jitless `ContextStack::push` 2.6%, `run_nested_construct` 3.8%, `try_push_inline_call` 1.9%, `do_call_fast` 2.0%; gbemu 1.8% `do_call_fast`): only if 6a-6e leave headroom.

Gate for the phase: jitless deterministic instructions and cycles on gbemu/box2d/raytrace/navier-stokes down (or unchanged with the specific slice reverted), corpus 83 rows `mismatches=0`, test262 four areas unchanged, gc-stress 33/33 + 25/25, fmt/clippy clean. Kill: a slice whose deterministic instructions do not drop on its referee row is reverted.

- **6a/6b landed 2026-12-25** (after `f918cd75`): `crux::convert::canonical_index` replaces the `fract()` guard in `context::to_property_key`, `crux::convert::to_property_key`, `Vm::{get_member_computed, assign_computed_plain, compound_member_computed, update_member_computed}` and `jit::fast_array_element_write`; `update_value` takes a Number fast path. Deterministic jitless A/B: navier-stokes instructions 131.12B -> 119.67B (-8.7%), cycles -5.1% (3/3 pairs); gbemu -3.0% instructions, -3.4% cycles (3/3); box2d -0.4%/flat; default tier neutral (gbemu -0.5% instructions, no cycle regression). Gates green; corpus `mismatches=0`; test262 four areas; gc-stress 33/33 + 25/25. Next: 6c (compound computed member key re-boxing: navier `intern` 6.3% + `lookup` 3.6% + `cold_misc` 8.3%), then 6d (cold_misc inline hot steps) and 6e (named-member read path).

- **6c landed 2026-12-25** (after `fb093ec1`): `GetMemberComputedKeep` keeps the original primitive key on the stack and reads through `get_member_computed`; only Object/Function keys convert-once and re-box (no fresh `Handle::new` string box per compound op). Deterministic jitless: navier-stokes instructions 119.67B -> 115.47B (-3.5%), cycles -12.3% (3/3 pairs); gbemu -0.1%/flat; box2d flat; default tier neutral. New ir tests for primitive reconversion and single object-key conversion. Gates green; corpus `mismatches=0`; test262 four areas; gc-stress. Next: 6d (cold_misc inline hot steps; get the `--features step-stats` variant census first) and 6e (named-member read path).

- **6d landed 2026-12-25** (after `a74aa5fd`): the cold step families return a register-sized `ColdFlow { Next, Outcome, Error }` with the rare payloads parked on `Vm::cold_outcome`/`cold_error`; the handler bodies live in `#[inline(always)] cold_*_body` methods so the `Result<StepControl, JsError>` never crosses the wrapper's call boundary (the first closure attempt was not inlined and regressed navier +3.8%). Deterministic jitless: gbemu cycles 18.08B -> 17.54B (-3.0%, 3/3), navier instructions -1.1%/cycles -0.8%, raytrace -0.13%, box2d flat; the `movupd` sret stall after `call cold_misc` is gone (`cold_misc` 10.33% -> 8.54% self). `Vm` 1088 -> 1176 bytes (budget test updated). Gates green. Remaining interpreter costs: the dispatch jump table (~38% of `run_inner_inner`), `get_member_computed` 9.4%, `to_property_key`'s `Result<PropertyKey, JsError>` copy (next: primitive-key fast path returning a register-sized `Option<PropertyKey>`), `lookup` 2.8%, `update_value` 5.3%. Next: 6e (primitive `to_property_key` without the Result sret), 6f (named-member read path), 6g (cold_misc inline hot arms) if it still pays.

- **6e explored and rejected 2026-12-25** (after `c8ce39f1`): a register-returned `primitive_property_key -> Option<PropertyKey>` (16 bytes) replacing the `Result<PropertyKey, JsError>` sret call at the computed-key sites did not move deterministic jitless instructions (navier 114.15B -> 114.20B, gbemu flat; cycles noise), and the `movapd` copy stayed at another site in `cold_misc`; reverted (perf.md 2026-12-25). Remaining Phase 6 targets: the dispatch jump table (~38% of `run_inner_inner`), 6f (`get_member_name`/`member_cell_get` on box2d/gbemu), `lookup` 3.9% and `update_value` 8.4% on navier, 6g cold_misc inlined hot arms.

- **6f landed 2026-12-25** (after `2395d453`): `get_member_name` collapses the two `length_atom()` checks and probes the warm own value cell `(id, name, generation)` before `member_chain_get` (dense-Array `length` keeps `member_cell_get`'s slots-cell precedence; miss order unchanged). Deterministic jitless: box2d instructions -9.2%/cycles -5.6%, gbemu -7.2%/-2.5%, richards -5.4%/-2.7%, raytrace -3.1%/-2.7%, deltablue -2.8%/-2.3%, earley-boyer -0.6%/-0.4%, navier flat (24 own reads); default JIT mode box2d -1.2% instructions, gbemu -1.0% (no regression). New ir test `an_own_value_cell_serves_the_read_before_the_chain_probe`. Gates green; corpus `mismatches=0`; test262 four areas; gc-stress. Next: the dispatch jump table (~38% of `run_inner_inner`), the interpreter call path (raytrace `ContextStack::push` 2.6%, `run_nested_construct` 3.8%, `try_push_inline_call` 1.9%, `do_call_fast` 2.0%), and the remaining cold_misc inline arms.

- **6g landed 2026-12-25** (after `1f557ac4`): the variant census (step-stats) showed the computed-member/update family (`GetMemberComputed` 10.8% of navier steps, `AssignMemberComputed` 3.3%, `Inc` 2.9%, plus `GetMemberComputedKeep`/`UpdateMemberComputed`/`Dec`) was hot but routed through the 536-byte `cold_misc` frame and 75-way switch. Inlining those arms into the main match regressed 6 of 7 rows (+0.7-3.1% instructions, raytrace cycles +8.7%) from the larger loop's register pressure even at 6 arms; the landed change instead adds a dedicated `Vm::cold_member` family (`#[cold] #[inline(never)]` wrapper + `#[inline(always)] cold_member_body`, `ColdFlow` contract) with one new call-site arm in `run_inner_inner`. Deterministic jitless (base `/root/slag-6f`, cand `/root/slag-6g3`): navier instructions 114.153B -> 111.468B (-2.35%), cycles -5.2%; gbemu -0.72% instructions; raytrace -0.03%/-3.2% cycles; richards -0.03%/-3.4% cycles; box2d/deltablue/earley-boyer <= -0.16% instructions, none regress. Default JIT mode: navier -0.7% instructions/-1.3% cycles, others flat. Gates green; corpus `mismatches=0`; test262 four areas; gc-stress. Next: the dispatch chain (~30% of `run_inner_inner` self) and the cold-family split template for the remaining hot clusters.

- **In-place object/Map creators landed 2026-12-25** (after `67852e63`): the remaining `Handle::new(Self { ... })` creators in `crates/crux/src/object.rs` (mapped/unmapped arguments, `with_kind` External/Host/Promise, IsHTMLDDA, String, Proxy, IntegerIndexed, ModuleNamespace) and `Map::new` in `crates/crux/src/map.rs` now initialize in place via `Handle::new_in_place` (shared `init_with_kind`/`create_in_place`; allocating dependencies resolved before the call; RootScope rooting and `link_self_handle` retained). Deterministic instructions: raytrace jitless -0.82%, default -1.06%; other rows -0.01..-0.18% (box2d/richards flat). Deltablue cycles showed a +2.5-3% layout swing with flat instructions and an identical Octane score median (765 vs 765, 5 pairs). Gates green; corpus `mismatches=0`; test262 four areas; gc-stress.

- **Phase 0 VM Octane sweep recorded 2026-12-25**: node v24.24.0 vs slag on the 15 rows, baseline `b3a7b5c2` (`/root/slag-lane1b`) and current `53132f65` (`/root/slag-inplace`), same host/protocol (details in perf.md 2026-12-25). Geomean speedup +31.1% since the baseline; geomean node/slag gap 75.6x -> 57.7x (24% of the gap closed; `G0/2` ~37.8x). Biggest moves: gbemu +116%, box2d +93%, pdfjs +88%, raytrace +80%, typescript +64%; deltablue/crypto/zlib/regexp still ~flat; splay unresolved (bimodal order effect).

- **Deltablue target opened 2026-12-25** (after `9fabb5ea`): profile `30.3%` JIT code, `11.4%` certified lane, `2.7%` scratch save/restore, `3.0-3.8%` `get_member_name`, `1.6%` `JsString::from_utf8`; tier split 796 default / 654 register / 355 jitless vs node 149070 (~190x). First slice landed: the map-keyed chain-hit warm write builds the 64-byte `MemberChainCell` in place instead of through an unaligned stack temporary (42.5% of `get_member_name` self was one reload from that temp). Deterministic deltablue default instructions -0.15%, cycles ~-1.0%; other rows flat/neutral. Gates green; corpus `mismatches=0`; test262; gc-stress. Next: the lane's per-call costs and the string/member helper paths.

- **Deltablue slice 2 landed 2026-12-25** (after `11aa56f1`): the dense-push chain-clean walk's `has_index_keyed_own_property` ran `canonical_numeric_index_string` (parse + `number::to_string` → `JsString::from_utf8`) on every prototype property name; a leading-character fast reject in `canonical_numeric_index_string` skips non-numeric names. Deterministic deltablue: default instructions -1.97% (cycles ~-2.3%), jitless -0.84%; other rows within -0.03%, no regressions. New crux test; gates green; corpus `mismatches=0`; test262 four areas; gc-stress.

- **Deltablue slice 3 landed 2026-12-26** (after `7ffea635`): the chain-clean record gate's `has_index_keyed_own_property` rescanned every prototype key through `canonical_index` on each query; an 8-byte generation-stamped `JsObject.index_keyed_verdict` cell caches the verdict (dense-Array early return uncached; scan split out as `scan_index_keyed_own_property`). `JsObject` payload 296 -> 304 B (arena class 320 exact), `Function._pad` 24 -> 16 keeps 488 B / 512 class. Deterministic deltablue default instructions -2.32% (cycles -2.6%), jitless -0.93%; jitless other rows earley-boyer -2.17%, gbemu -0.75%, box2d -0.47%, raytrace/richards flat; no regressions. Gates green; corpus `mismatches=0`; test262 four areas; gc-stress 33/33 + 25/25.

- **Deltablue slice 4 landed 2026-12-26** (after `100d607c`): the lane's `resolve_cached_callee` re-hashed the record slot and re-checked the descriptor identity the record gate had validated; `record_certified` now returns the slot with the descriptor and the lane passes it down, so only the side entry's `callee_id`/`body_site` check (the same discriminator) and the `Rc::clone` liveness pin remain — the clone cannot go, because a sweep's `gc_safepoint`, `set_debug_attached` and a nested probe can clear or rewrite the side-table slot mid-run. Deterministic deltablue default instructions -0.35%; jitless rows flat. Gates green; corpus `mismatches=0`; test262 four areas; gc-stress 33/33 + 25/25.

- **Lane per-call frame package rejected 2026-12-26** (after `72b722b1`): a three-part candidate — 16-wide `fill_undefined_slots` plus omitting the slack for non-calling bodies, `Agent::lane_contexts` depth-indexed `JitCallContext` reuse, and an allowlisted narrow scratch save/restore — was checked for soundness (member-store helpers push on `vm.stack`, so those steps keep the slack; narrow scratch restricted to the call lane since `certified_construct_lane` has an interpreter caller) and then **regressed every default-tier row** (deltablue +0.1-0.2%, box2d +0.21%, gbemu +1.22%, raytrace +0.27%, earley-boyer +0.10%, richards +0.43%). Reverted; profile shares from the prof build did not transfer to release.

- **Interpreter chain cell epoch slice landed 2026-12-26** (after `72b722b1`): `MemberChainCell` gained `epoch: u64` (64 bytes kept by `slot: u32` and field order), and an identity-keyed cell hit whose epoch matches skips the prototype walk; the walk also stops before fetching the last link's prototype; the map-keyed arm skips the own-name scan for a `props_deferred` receiver. The map-keyed epoch variant was rejected: a shape-keyed cell does not pin `[[Prototype]]`, and after adding the required direct-prototype check the gain vanished and three rows regressed. Deterministic jitless instructions: deltablue -0.63%, richards -0.98%, raytrace -0.14%, gbemu -0.03%, box2d/earley-boyer flat; deltablue default flat. Gates green; corpus `mismatches=0`; test262 four areas; gc-stress 33/33 + 25/25.

- **Interpreter per-op slice landed 2026-12-26** (after `3db3f28d`): `JsError` boxed to one pointer (`Result<Value, JsError>` 56 -> 16 B), `CtlResult` payload-free with the outcome parked on `Vm::cold_outcome` (`Result<CtlResult, JsError>` 56 -> 16 B), and the `GetMemberName` arm computes its feedback-probe inputs only when the probes are enabled. Deterministic jitless instructions: deltablue -6.97% (cycles -12.6%), box2d -9.18%, richards -5.85%, gbemu -5.44%, raytrace -3.98%, earley-boyer -1.96%, navier-stokes -0.92%; deltablue default -0.69%. Gates green; corpus `mismatches=0`; test262 four areas; gc-stress. Next: the `ExecutionContext`/`InlineCallFrame` per-call copies and the dispatch chain.

- **Interpreter per-op slice 2 landed 2026-12-26** (after `e6b92b65`): per-call `ExecutionContext` and `InlineCallFrame` writes done in place (`ContextStack::push_in_place` with `reserve`/`spare_capacity_mut`/`set_len`, `save_scratch_init` writing straight into the frame's `scratch` slot, `pop_inline_call` reading the frame without moving it and `ptr::read`-ing only the non-Copy fields). Deterministic jitless instructions: deltablue -2.77% (cycles -3.6%), richards -2.00% (cycles -4.2%), earley-boyer -0.81%, raytrace -0.71%, box2d -0.46%, gbemu -0.44%, navier-stokes flat; deltablue default flat. Gates green; corpus `mismatches=0`; test262 four areas; gc-stress. Next: the dispatch chain (~4.5% of deltablue jitless).

- **Interpreter same-stack call cold-state reuse landed 2026-12-26** (after `1ebeb3d6`): `restore_control_state` retains an emptied `Box<VmCold>` and its `saved_control` capacity when `Vm::cold_retain` is set; `pop_inline_call` sets it when its frame had `control_saved`, so the same-stack call no longer allocates and frees the box and the Vec buffer per call. The flag is on `Vm` (size 1128), not `VmScratch` or a `save_scratch_init` parameter, so the compiled lanes stay byte-identical to HEAD. Deterministic jitless instructions: richards -7.3% (cycles ~-10%), other jitless rows within -0.01..+0.02%, default tier flat. Rejected in the same investigation: a single-decode `get_member_name` restructure (LLVM already CSEs the decodes; +0.3-1.0% on jitless) and an env-only `SavedControl` variant (richards calls carry a live `list_stack`; the `Option<EnvStack>` frame field added 0.1-0.5% to every push). Gates green; corpus `mismatches=0`; test262 four areas; gc-stress 33/33 + 25/25. Next: the remaining per-op targets (the dispatch chain, `get_member_computed`/`update_value` on navier), the regexp engine proposals, and the JIT optimization ratio.

- **Interpreter step update fast path landed 2026-12-26** (after `7e8684f1`): `update_value` is an `#[inline]` wrapper over `#[inline(never)] update_value_slow`, so the Number case that `Step::UpdateLocal` and `cold_member`'s `Inc`/`Dec` hit on numeric loops runs inline without the sret `(Value, Value)` tuple, matching the register-leaf arms. Deterministic jitless instructions: navier-stokes -2.31%, gbemu -0.73%, deltablue -0.15%, box2d -0.09%, richards -0.05%, raytrace/earley-boyer -0.03%; default tier flat (box2d -0.24%). Gates green; corpus `mismatches=0`; test262 four areas; gc-stress 33/33 + 25/25. Next: navier's computed-member path (`get_member_computed` 11.6% + `cold_member` 8.7% + `assign_computed_plain` 3.4% + `array_element_get` 5.2% self).

- **Interpreter array element read landed 2026-12-26** (after `8f3cb03b`): the dense branches of `array_element_get`/`resolve_array_element` no longer write an `ArrayElementValueCell`; the cell is only read on the non-dense path and `spill_dense_array` bumps the generation, so a dense-era entry can never validate. Deterministic jitless instructions: navier-stokes -1.49%, deltablue -0.10%, box2d -0.11%, gbemu -0.10%, earley-boyer -0.05%, richards/raytrace flat; default tier flat (deltablue -0.15%). A single-decode restructure of `get_member_computed` was rejected: it saved gbemu -0.62% (typed-array receivers) but cost navier +1.7% (plain-array reads gained ~14 instructions from the materialised `canonical_index` Option and pre-call kind dispatch). Gates green; corpus `mismatches=0`; test262 four areas; gc-stress 33/33 + 25/25. Next: the typed-array probe duplication (`array_element_get` failing before the typed-array check), `assign_computed_plain`'s numeric write, and the `cold_member` wrapper/prologue cost.
