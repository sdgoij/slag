# Environment variables

Slag reads its tuning and diagnostic switches from the process environment.
Two conventions apply throughout:

- **Disable switches** (`SLAG_*`) are on by default; a value of `0` turns the
  feature off, and unset leaves the default. A few are **opt-in** — off unless
  set to a non-`0` value — and are marked as such.
- **Diagnostic switches** (`JIT_*`, `SLAG_JIT_DEOPT_*`) are off unless set, and
  any set value enables them (`SLAG_JIT_DEOPT_PROBE` parses its value as a step
  number).

The engine reads each switch **once** at startup (or at a memoized first use),
so set it on the process, not mid-run. Nothing here needs a special build: the
default build honors every switch. `slag --help` prints the common engine
switches under an `environment variables` heading; this file is the full
reference and adds the test/tooling switches.

## Engine tuning

These choose which optimizations the JIT applies. They are the seams for A/B
measurement and the knobs an embedder can experiment with; `SLAG_OPT` and
`SLAG_TYPER` are the two a user is most likely to want.

| Variable | Default | Effect |
|---|---|---|
| `SLAG_OPT` | on | `=0` disables the **optimizing tier** (the SSA/opt path). The interpreter and the per-step Cranelift tier are unaffected — a body the optimizing tier declines keeps the per-step path either way. `--corpus` labels this mode `register`. |
| `SLAG_TIER_GATE` | on | `=0` disables the per-body **tier gate**, lifting every body through the optimizing tier. By default the optimizing tier is admitted only for a **nested numeric-stencil loop** body (real nesting depth >=2, innermost loop dense in arithmetic/element/local ops and free of calls/constructs/closures/literal allocations, within `SLAG_OPT_MAX_STEPS`): the optimizing tier expands each operand/member guard and call lane into its own block and measures slower on sequential/single-loop bodies (Octane richards +7%, deltablue +11%, splay +4%, raytrace +3%). Navier-stokes' stencil bodies keep the optimizing tier where LICM hoists invariant bounds and the numeric typer unboxes the accumulator. A register-tier body that later proves a warm call site spliceable is still rebuilt into the optimizing tier (see `SLAG_JIT_RESPEC_HITS`), so a body that needs the splice (deltablue) still gets it. The numeric-stencil predicate is provisional (2026-12-19) pending the Cranelift audit and a work/cost-based gate. `=0` restores lift-everything for A/B measurement. |
| `SLAG_TIER_GATE_LOOPS` | on | `=0` restores the **pre-redesign** narrow gate (only a *loop-free* call+member body takes the register tier; every loop body keeps the optimizing tier) — a same-binary seam for pricing the loop extension. |
| `SLAG_OPT_MAX_STEPS` | `320` | a body larger than this many steps takes the register (per-step) tier even with a nested loop. The optimizing tier's only measured Octane win is navier-stokes' stencil body (max 315 steps); the large bodies belong to rows where the register tier wins, and the second compile is not repaid. Same-binary A/B: vs `0` (three rounds) box2d +22.8%, gbemu +13.8%, zlib +5.1%, typescript +4.4%; vs `512` (three rounds) box2d +10.6%, pdfjs +2.7%, code-load +2.7%, crypto +2.5%, navier-stokes and the rest within noise. `=0` disables the cap for measurement. |
| `SLAG_STORE_PINNED` | on | `=0` restores the full `set_member_slot` fallback (the vector `position` lookup and the `map_set` mirror's descriptor scan). By default the compiled shape probe's validated `(map id, name)` read cell supplies the descriptor offset: a deferred/vector-free receiver writes both inline fields and slot-value fields through `deferred_field_write_at` (map/writability/presence revalidated, no descriptor scan), and a non-deferred vector-only key indexes its property-vector slot directly (`write_data_property_slot` with the pinned field). Same-binary A/B (five interleaved rounds): gbemu +3.3%, splay +2.3%, regexp +1.3%. |
| `SLAG_LANE_SPARSE_FILL` | on | `=0` restores the certified-lane frame fill loop that writes every slot. The lane resizes the stack segment to `Undefined` first, so only the provided arguments, the TDZ slots (`uninitialized`) and `this` differ; by default those are the only writes. Same-binary A/B (five interleaved rounds): raytrace +5.8%, zlib +1.9%, mandreel neutral; the lane's `frame_build` share on raytrace falls 7.8%→6.4%. |
| `SLAG_SKIP_NUMERIC_ROOTS` | on | `=0` restores the unconditional `RootScope` around every interpreted `Binary`/`BinaryImm`/`Unary` step and the computed-store helper `assign_computed_plain`. A step whose operand(s) are Numbers has no GC edge to preserve and its numeric op allocates nothing, so the scope is skipped on that path. Same-binary A/B (five interleaved rounds): zlib +5.7% cumulative, gbemu +1.2%. |
| `SLAG_TA_STORE_ALL_KINDS` | on | `=0` restores the register tier's Uint8-only typed-array element store (the pre-extension behavior). By default the register tier inlines every Number element kind, mirroring the optimizing tier: an in-range integral value for Int8/16/32 and Uint8/16/32 (the helper wraps outside the range), a finite Number for Float32/Float64. Same-binary A/B (five interleaved rounds): zlib +12.6%, gbemu neutral. |
| `SLAG_TYPER` | on | `=0` disables the typer's **read guard** (`Op::GuardType` on a member/element read, which lets the arithmetic consuming it lower tag-free). Measured ~perf-neutral on the corpus (both directions within noise); kept on because it is free and can help hot numeric property loops. |
| `SLAG_INLINE` | on | `=0` disables the whole-body **trial-inline splice** (`pass/inline.rs`). A body compiled at its first consult has no site map, so the certified lane records each call site's callee (`CompiledBody::spec`) and the body is recompiled once a site is warm (`SLAG_JIT_RESPEC_HITS`); the map itself comes from that record or, for a body that ran interpreted, from the call-site probe. `SLAG_FEEDBACK=1` prints the probe's totals. |
| `SLAG_INLINE_SITE` | unset | a comma-separated list of caller body sites (`CompiledBody::body_site`) the splice is restricted to, for a same-binary A/B of one caller's contribution. Unset splices every site. |
| `SLAG_INLINE_LEAF` | off | non-`0` lets the splice take a **call-free** callee. Off by default: that shape is what the leaf lane inlines, and splicing it measures up to 38% slower. |
| `SLAG_INLINE_BUDGET` | `256` | a positive integer bounding the inliner's code-growth and self-recursion budget. |
| `SLAG_JIT_RESPEC_HITS` | `1000` | the certified-lane call count at which a warm call site earns one recompile of its caller with the now-warm site map; the floor for the size-scaled threshold below. A body re-specializes at most once; a higher value delays (or, on a short row, avoids) the extra compile. Measured on the Octane churn rows (three-round interleaved same-binary A/B): 200→1000 cut codegens 1656→1623 and stale rebuilds 207→172, with every row neutral-to-better (typescript +1.4%, gbemu +2.1%, box2d +1.9%, pdfjs +3.1%); 10 000 loses deltablue's splice (~-14%). |
| `SLAG_JIT_RESPEC_PER_STEP` | `8` | extra hit count per body step: a larger body costs more to recompile, so its warm site must serve `max(SPEC_REBUILD_HITS, 8 * steps)` calls before the recompile. `=0` restores the flat threshold (same-binary seam). |
| `SLAG_INLINE_LIFT_STEPS` | `8192` | total callee steps the resolver may lift while looking for spliceable sites. The splice budget bounds the *spliced* code, but the resolver lifts and walks a callee before that check; zlib's 312-step site 138 lifted 28,379 steps in 4-5 s. Bounded to 8,192 it lifts 7,725 in ~80 ms; the largest legitimate total measured on the Octane rows is 3,964 (typescript). `=0` disables the bound. |
| `SLAG_JIT_COMPILE_BREAKDOWN` | **off** | one `jit-breakdown` line per codegen, splitting `lift`, the pass pipeline (inliner), `verify`, the lowering and Cranelift's pipeline (`clif_ms`), with the resolver's total `lifted` steps. |
| `SLAG_INLINE_SEED` | on | `=0` keeps the store-reached rule in the splice callee's frame-slot promotion, i.e. refuses a slot read before its first store. The default seeds such a slot (anything but a parameter or the receiver) with the `undefined` its frame word starts as, so `var t; if (c) t = 1; return t;` promotes. Same-binary seam for pricing the seeding. |
| `SLAG_INLINE_CENSUS` | **off** | non-`0` prints one `icensus\t<body>\t<steps>\t<step>\t<callee>\t<hits>\t<verdict>` line per monomorphic call site the pass considered: `spliced`, `no-call`, `refused:callee`, or the op that blocked it (`IdentLoad`, `ContextLoad`, `FrameStore`…). The refusal census whose aggregation is `scratch/inline_census.py`; `hits` is the site's counter at compile time. |
| `SLAG_INLINE_RECORD` | on | `=0` keeps the splice but stops the certified lane recording call sites (`JitCallContext::spec_step` and `offer_spec_call`). Prices the per-call recording store: richards pays ~3% for it but gains nothing (no spliceable site), while deltablue needs it (~5%) to see its warm sites. Diagnostic seam. |
| `SLAG_FEEDBACK` | **off** | non-`0` turns the **call-site feedback probe** (`runtime/src/feedback.rs`) report on: the totals print at exit. The probe itself records whenever `SLAG_INLINE` is on (a `--jitless` run only when this variable asks for the diagnostic). |
| `SLAG_MEMBER_TYPE_FEEDBACK` | **off** | non-`0` turns the **C0 member-read value-type probe** on: the interpreter's `Step::GetMemberName` records, per site, whether the read's result is a `Number`, and at exit prints `mtype\treads|covered|covered_pct|number_sites|not_number_sites`. A site is *consistently Number* after 6 Number reads; the first non-Number **latches** it off forever (the soundness premise of a later typed read — a deopt can never re-type a site and loop). **Measurement only: no lowering consumes it.** It sees only per-step interpreted reads — compiled hot loops and canonical loops lowered to the register tier emit no `Step::GetMemberName` — so its coverage of the hot target rows is ~0 on the default build (raytrace recorded 0.01% covered; `objects/*` 0). Same-binary cost ~noise (<2%) on the compiled rows. Recorded to decide the C-guard/unbox slice is not worth building. |
| `SLAG_GUARD` | on | `=0` disables the read-guard **pruning pass** (`pass/guard.rs`). |
| `SLAG_MEM2REG` | on | `=0` disables top-level **frame-slot promotion** (`pass/mem2reg.rs`). |
| `SLAG_UNBOX` | on | `=0` disables the **raw-f64 chain pass** (`pass/unbox.rs`): arithmetic results are then NaN-box canonicalized per operation instead of where the value leaves the chain. |
| `SLAG_CHAIN_PROBE` | on | `=0` disables the **inline prototype-chain read probe** (`compiler.rs::emit_chain_cell_probe`): a named read then always takes the `get_member_name` helper, as before the cache was inlined. A same-binary seam, since the probe's effect across two binaries mixes in native layout. |
| `SLAG_GLOBAL_INDEX` | on | `=0` restores the **linear scan** for a global cell's property slot (`Vm::resolve_global_cell`); the default serves the slot from the object's lazily built name index once the global object holds more than 64 properties. A same-binary seam: it helps rows with many top-level globals and changes no result. |
| `SLAG_WIDEN` | on | `=0` disables `narrow`'s **effect widening**. |
| `SLAG_STRING_LENGTH` | on | `=0` keeps a `length` read on a String receiver on the general `get_member_name` helper; the default lowers it to a narrow `string_length` helper behind an `is_string` tag test (both tiers). Same-binary seam: a 2M-iteration `.length` probe measured ~20% faster, `strings/concat_loop` ~2.6% (opt) / ~4.6% (register). |
| `SLAG_PAYLOAD_PACING` | on | `=0` disables pacing a **minor** on net off-arena payload growth (`ArraySlots` keeps a dense array's `Vec<Value>` element buffer in an O(1) account). A loop that allocates and discards large element buffers keeps its box count and arena bytes low, so no other trigger fires and the buffers accumulate (a synthetic 2 000 x 100 000-element array loop held 1.6 GB of dead buffers; with pacing, 194 MB). Same-binary seam for pricing it. |
| `SLAG_BUILDER_LENGTH` | on | `=0` restricts the string-builder planner to the sole `<load>, BinStoreReg` append shape. The default also admits a loop that reads the accumulator's `.length` (lowered to `BuilderLength`, served from the builder cursor) or carries slot-independent work, so `for (...) { s += x; n += s.length; }` builds into a native `Vec<u16>` and materializes once at exit instead of boxing `s` per append. Same-binary seam: `strings/concat_loop` measured ~48% faster. |
| `SLAG_HOF_BULK` | on | `=0` restores the per-index `CreateDataPropertyOrThrow` result loop in `Array.prototype.map`/`filter` for a stock-species (plain `%Array.prototype%`) receiver. The default builds a rooted value run and does one `array_extend_dense` (`array_from_values`), skipping the per-element define (barrier + mirror + generation bump). A subclass or a custom `@@species` (an own `constructor`) keeps the exact per-index path. Same-binary seam: `arrays/hof_methods` measured ~11.5% faster. |
| `SLAG_REGEXP_VM` | auto | `=1` forces the Pike VM (`crates/regexp/src/vm.rs`) for any pattern whose construct subset it compiles (no backreferences/lookarounds/`\q{…}` class strings; whole-program simple repeats compile to a `ScanPlan`); `=0` forces the AST matcher; unset uses a shape heuristic: scan-plan shapes and mandatory nested repeats (`min >= 2`) take the VM, other shapes stay on the AST engine (the VM measured equal or slower there). Read once at first use; the VM program is compiled lazily, so AST-engine runs never pay for it. |
| `SLAG_CTX_WALK` | on | `=0` forces every depth-0 capture-context read through the `load_context` helper (the previous, run-cache-backed behaviour). The default emits an inline walk of the live `Declarative` environment record: validate the tag byte, read the `slots`/`run_len` run cells, bounds- and TDZ-check, then one indexed load. The old single-entry run cache thrashed on a polymorphic closure site (many closures alternating) and took the helper every read. Same-binary seam: `calls/closure_capture` ~6%, corpus total ~2-3%. The walk declines (to the helper) on a non-`Declarative`/materialized/out-of-bounds/TDZ record, so a layout surprise costs speed, never correctness. |
| `SLAG_CONST_POOL` | on | `=0` restores the pre-pool literal emission: a no-substitution template literal compiles to `Step::PushStr`, which boxes a fresh `JsString` on **every** evaluation. The default compiles string literals into a traced per-body constant pool (`Step::PushConst(u32)`), so the box is allocated once per body and the interpreter pushes the pooled `Value` (the JIT embeds its bits). The pooled `Value`s are rooted by `Trace for CompiledBody`, so both modes are semantically identical — this is a same-binary seam for pricing the per-evaluation box. |
| `SLAG_PROP_IC` | on | The per-site **member IC** for the opt tier. `=0` restores the plain value-cell / map-cell paths. **Read half**: a `MemberReadRecord { map_id, name, slot }` probed WITHOUT a hash, placed AFTER the object-id value cell (so a warm single-object read never pays it), filled from the shape-resolve slow path for an own inline data field — it warms where the id-keyed value cell thrashes (many distinct same-shape instances). Guards: object tag, non-null `map`, `record.map_id == obj.map.id`, `record.name == atom`, `slot < INLINE_FIELDS`, `in_fields[slot]` not the hole; any miss falls to the unchanged value-cell / shape / chain / `get_member_name` path. **Write half**: a `MemberStoreRecord { map_id, slot }` probed FIRST for a lifted named store / compound store, serving the in-place update of a written, writable inline data field (`write_barrier` only when needed) and refreshing the read-side value cell at the unchanged generation; filled from the map-cell update path (the first store). Guards: object tag, non-null `map`, `record.map_id == obj.map.id` (pins writable + slot since maps are immutable), `props_deferred`, `in_fields[slot]` not a hole, no-barrier-needed, not the global object; any miss falls to the unchanged map-cell / `set_member_slot` / `set_member_name` path. Same-binary seam: `objects/compound_assign` ~9% and `objects/warm_store` ~12% faster, `objects/many_objects_read` ~13% (read half); every other objects row neutral; Octane raytrace/deltablue/earley neutral. |
| `SLAG_JIT_WORK` | `16384` | The executed-work floor at which a body earns a compile. Work counts interpreted steps: each consult adds the body's straight-line step count and each interpreted loop back edge adds the body's step count too. A script/module top-level body with a loop still compiles on its first consult. |
| `SLAG_JIT_WORK_PER_STEP` | `8192` | Executed work required per body step (`work_threshold_for`: `max(SLAG_JIT_WORK, steps * this)`). Compile cost scales with the step count (release ~0.1-0.16 ms/step while interpreted steps are ~10-40 ns), so small bodies promote on the floor while large bodies must run proportionally longer before their compile repays. `=0` restores a flat work threshold; `SLAG_JIT_WORK=0` disables the gate. |
| `SLAG_JIT_EAGER_MS` | `100` | Wall-clock budget (milliseconds) for compiling first-consult loop bodies whose single call would run them too briefly to earn a work-based compile later. Spent once per process; afterwards tier-up is work-based. |
| `SLAG_JIT_EAGER_STEPS` | `512` | The largest body (in steps) the eager budget may spend on. |
| `SLAG_JIT_MAX_STEPS` | `4096` in release, `128` in debug | The body-size cap for compilation. Raise it to price a larger cap on a workload whose hot body sits just over it (`zlib`'s emscripten bodies are 1.3k-3k steps); `8192` was measured worse than `4096`. |
| `SLAG_JIT_VERIFY` | **off in release** | `1` re-enables Cranelift's IR verifier. Release builds skip it (it was ~6% of codegen); debug builds and tests always keep it on. |

## Interpreter

| Variable | Default | Effect |
|---|---|---|
| `SLAG_IR` | `step` | selects the body executor. `SLAG_IR=core` runs each body on the fixed-width core instruction set (`crates/runtime/src/ir/exec.rs`), lowered once per `CompiledBody` from its `Step` stream; the lowered body is cached on the side and traced with its parent. Unset (or any other value) keeps the `Step` interpreter. Read once at first use. |
| `SLAG_CORE_JIT` | `0` | `=1` enables the M4-C Cranelift tier over the core instruction stream, active only when `SLAG_IR=core` is also selected. A supported body is lowered once per `CoreBody` from its core instructions, compiled through the shared SSA IR/`opt_lower`, and run with the existing JIT ABI, cache helpers and working-region discipline; unsupported bodies fall back per body to the core interpreter. Compilation is admitted by accumulated executed work against a calibrated compile-cost model plus a process-wide compile-time budget (not a shape predicate), with a bounded least-used cache and sticky lift/lower refusals. The default `0` (and `SLAG_IR=core` alone) keeps the core interpreter, and the default `step` path is unaffected. Read once at first use. |
| `SLAG_CORE_JIT_WORK` | `16384` | The flat executed-work floor for the core-JIT admission gate. Core work counts one body-length unit per interpreted core entry and per loop back edge; a body below the floor stays on the core interpreter. `=0` disables the work gate entirely. Independent of the Step tier's `SLAG_JIT_WORK`. |
| `SLAG_CORE_JIT_WORK_RATIO` | `2` | Required interpreted work time as a multiple of the estimated per-body compile time. A body is admitted only when `work / SLAG_CORE_JIT_WORK_PER_MS >= ratio * estimated_compile_ms` (plus the floor). The estimate is `(0.5 + units * ms_per_unit) * 1.25`, where `units = instructions + 2 * side-table entries + 4 * loop sites` and `ms_per_unit` is a smoothed blend of the `0.15` bootstrap rate and this process's measured compile ms/unit (clamped). Higher values defer compilation to hotter bodies; `=0` drops the cost term and uses only the flat floor. |
| `SLAG_CORE_JIT_WORK_PER_MS` | `100000` | Interpreted core work units per millisecond used to convert the compile-cost estimate into a work threshold. Calibrated for a mix of tight loops (faster) and call/object-heavy bodies (slower). |
| `SLAG_CORE_JIT_BUDGET_PCT` | `4` | Process-wide compile budget: cumulative measured `compile_ms` plus the estimated cost of a candidate may not exceed this percentage of elapsed wall time since the JIT was installed, plus a bounded initial allowance (`500` ms of virtual elapsed time, about 20 ms at the default 4%) so a short-lived workload can compile its first hot bodies instead of being starved at startup. Budget-declined bodies stay deferred (work is preserved) and retry after more work; `=0` disables the budget. |
| `SLAG_CORE_JIT_MAX_INSTS` | `0` | Static core-body size cap: a body with more core instructions than this is refused (sticky, logged as `too-large`). `0` (the default) disables the cap; work-based admission already scales with body size. |

## JIT diagnostics

Most write to **stderr**. The two census counters (`JIT_HELPER_STATS`, `SLAG_JIT_COVERAGE`) write to **stdout** because the corpus tools parse them there. They are for debugging a workload, not for production.

| Variable | Effect |
|---|---|
| `JIT_DUMP_IR` | dump the optimizing tier's SSA IR for every lifted body (`--- IR ---`). |
| `JIT_DUMP_CLIF` | dump the Cranelift CLIF **and its disassembly** for every lowered body, plus the bail reasons: `opt bail:`, `jit bail:`, `jit skip:` (too large), `jit codegen error:`. |
| `JIT_DUMP_STEPS` | on a lift refusal, dump the blocking step names (`opt-blockers:`) and a shape census (`opt-shapes:`). |
| `JIT_HELPER_STATS` | the `slag` CLI prints per-helper call counts at exit (`helper <index> <count>`). |
| `SLAG_JIT_COMPILE_MS` | **off** | non-`0` prints a `compile-ms\t<body_site>\t<steps>\t<ms>` line per codegen (stderr). One body's compile cost is what a re-specialization spends a second time, so this is the instrument for deciding whether a warm site repays its recompile. |
| `SLAG_JIT_COVERAGE` | **off** | print one `coverage bodies=… loop_bodies=… never_entered=… cold=… entries=…` line at exit (stdout), and at `=2` one `coverage-body site=… steps=… entries=…` line per compiled body. `entries` counts *dispatched* compiled activations, so it under-counts a body reached only by a self/direct compiled call. The S0 dashboard's source (`tools/corpus/coverage.py`). |
| `JIT_LEAF_TRACE` | trace the first few leaf-probe rejections (`leaf-probe reject: <why>`). |
| `SLAG_SLOW_TRACE` | trace the first few `call_slow` certified-lane outcomes (`slow: cached=<bool> served=<bool> err=<bool>`). |
| `SLAG_TRACE` | select **named diagnostic channels**: a comma-separated list of `inline` (the optimizing tier's inliner: sites it found, why it refused), `live` (the values live across each call) and `stackmap` (the user stack maps a body finalized), or `*` for all. Each channel is its own stream, the selection is resolved once, and a disabled channel costs a test with no formatting; an unknown name warns on stderr. Replaces the one-off switches these three used. |
| `SLAG_JIT_DEOPT_PROBE=<step>` | force a deopt guard at that step in every eligible body — exercises the spill/resume path deterministically. |
| `SLAG_JIT_DEOPT_TRACE` | trace each deopt (`jit-deopt step=<n> depth=<n>`). |
| `SLAG_CACHED_BODY` | S3-A seam for the certified call lane: `=0` re-resolves the callee through `ecma_functions` on every visit instead of reading the record-owned body/environment side table. Only for a same-binary A/B (`tools/corpus/seam_ab.py`, `scratch/seam_cached.py`). |
| `SLAG_JIT_STATS` | print one `jit-stats compiled=… refused=… evicted=… deopted=…` line at exit. `=2` also logs each compile's steps/work/calls, `=3` also logs the first 32 deferred consults. |
| `SLAG_CALL_CENSUS` | print one `call-census` line at exit with per-lane call counts (`step_leaf`, `reg_leaf`, `jit_leaf`, `inline_push_ok/fail`, `cert_nested_ok/fail`, `pool_take/return`); inert unless set. |
| `SLAG_CORE_JIT_STATS` | print one `core-jit\tcompiled|refused\tsite=…\tinsts=…` line per compiled/refused core body, one per lift/lower refusal reason, and at exit a `core-jit-stats` summary with `compiled`, `refused`, `deferred` (bodies deferred at least once), `budget_declined` (budget-denied retry attempts), `evicted` and total `compile_ms`; inert unless set. |

A quick recipe for a body that runs slower than expected:

```sh
# Is the optimizing tier taking the body, and if not, why?
JIT_DUMP_CLIF=1 slag workload.js > /dev/null
# What does the body look like after the pass pipeline?
JIT_DUMP_IR=1 slag workload.js > /dev/null
```

## Test and tooling

Not part of the engine; they configure the in-repo runners.

| Variable | Effect |
|---|---|
| `SWEEP` | the test262 sweep area (default `all`). |
| `SWEEP_SAMPLE` | run only that many fixtures per top-level directory (a fast triage sample). |
| `WAST2JSON` | path to wabt's `wast2json`; forces the wabt converter in `wasmtest` instead of the in-process `wast` crate. |
| `WASM_EXCLUSIONS` | the wasm exclusion manifest path (default `crates/wasmtest/wasm-exclusions.txt`). |
| `WASM_JSAPI_TRACE`, `WASM_JSAPI_VERBOSE` | `wasmtest jsapi` diagnostics. |
| `SLAG_BIN` | the binary the `tools/corpus/*.js` runners drive (default `target/release/slag.exe`). |
| `CARGO`, `DENO_DIR`, `DENO_PIN`, `DENO_REPO` | `tools/build-deno.py` (the Rust toolchain, the checkout, the pinned revision, the repo URL). |

## See also: CLI flags

Several knobs are **flags**, not environment variables — the GC/stress controls
(`--gc-stress`, `--gc-verify`, `--nursery-stress`, `--nursery-threshold`,
`--gc-trace`) and the runner mode (`--jitless`, `--bench`, `--jit-bench`,
`--corpus`, `--dump-ast`, `--dump-tokens`, `--print-bytecode`). Run `slag --help`
for the current list.
