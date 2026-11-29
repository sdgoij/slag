# javascript-zoo plan: script-level and test262 host parity

Scope: make the `javascript-zoo` harness able to exercise Slag as a test262
engine, not just as a benchmark target. The zoo entry itself lives in the
untracked `javascript-zoo/` fork at `engines/slag/` (commit `f6b5a4e5`,
`feat: add Slag engine`); this note records the engine-side work that fork
needs to score conformance.

The zoo's harness stages a test as one classic script (or a module tree), runs
the engine binary on it, and classifies stdout/stderr. It does not use Slag's
own runner, so anything the engine's `sweep` runner installs privately is
missing. Today that is `--module` and the native `$262` host object.

## Measured gaps

Counts are from the checked-out `test262` submodule and its frontmatter.

| Surface | Fixtures | Current zoo behavior |
|---|---|---|
| `flags: [module]` | 821 | Parsed as a Script and rejected at `import`/`export` |
| `$262.createRealm` | 281 | ReferenceError (unless a JS prelude approximates it) |
| `$262.agent` | 112 | Missing; needs the workers feature |
| `$262.IsHTMLDDA` | 42 | Missing; needs an engine-created host object |
| `$262.evalScript` | 31 | JS prelude's indirect eval approximates it |
| `$262.gc` | 15 | JS no-op; cannot force a collection |
| `$262.AbstractModuleSource` | 8 | Missing |
| `$262.detachArrayBuffer` | 6 | Phase 0 supplies `buffer.transfer()` |

The runtime already has the pieces:

- `Context::{compile_module, add_module_source, instantiate_module,
  evaluate_module, module_namespace, set_host_hooks}` and
  `JsModule::{status, exception, stalled_top_level_await_modules}`.
- `HostHooks::{resolve_imported_specifier, initialize_import_meta_object,
  import_module_dynamically}` for a file loader.
Before this plan the native `$262` logic lived in
  `crates/test262/src/lib.rs` (`install_realm_host_hooks`, plus the `$262`
  bootstrap in `HARNESS_PRELUDE`), and `$262.agent` still lives there
  (`AgentHub`, `install_agent_api`, `install_harness_set_timeout`).

No file-based `HostHooks` loader exists anywhere; the test262 runner instead
pre-registers sources through private helpers (`register_module_recursive`,
`register_fixture_modules`, `scan_literal_imports`, `scan_fixture_siblings`)
using `Agent::add_bytes_module`/`add_source_module`.

## Phases

### Phase 0 — zoo prelude only (no engine change)

Extend `javascript-zoo/engines/slag/prelude.js` with
`$262.detachArrayBuffer`, using `ArrayBuffer.prototype.transfer()` (verified
on the current binary: `b.transfer()` leaves `b.detached === true` and
`b.byteLength === 0`). Keep the existing `global`, no-op `gc`, and indirect
`evalScript`.

Acceptance: a script that creates an ArrayBuffer, calls
`$262.detachArrayBuffer`, and reads `buffer.detached`/`byteLength` prints the
expected result. These six fixtures flip from fail to pass.

### Phase A — native `$262` host object

Move the `$262` installer out of `crates/test262` so the test262 runner and
the CLI share one implementation:

- New `crates/runtime/src/test262_host.rs` with
  `pub fn install(agent: &mut Agent) -> Result<(), JsError>`.
- `Context::install_test262_host()` in `crates/runtime/src/embed.rs` calls it.
- `crates/test262/src/lib.rs` calls the shared function at its two existing
  call sites and deletes the private copy; the `$262` bootstrap lines move
  out of `HARNESS_PRELUDE` (the shared installer creates the object).
- CLI: `Options::test262_object`, `--test262-object`, install before the
  script runs (and in the REPL), plus a parse test and help text.

The installer creates `$262` when absent and adds:

- `global` — this realm's global object.
- `evalScript` — the `%evalScript%` intrinsic (`.notes` / `crates/runtime/src/function.rs`
  dispatches it as a Script, i.e. global declaration instantiation).
- `gc` — `Agent::collect_garbage`.
- `createRealm` — `initialize_host_defined_realm` plus a per-realm
  `evalScript` closure, returning `{ global, evalScript }`.
- `IsHTMLDDA` — `JsObject::is_htmldda_object_create`.
- `AbstractModuleSource` — the realm's `%AbstractModuleSource%` intrinsic.
- `detachArrayBuffer` — native `detach_array_buffer`, which bypasses the
  detach-key check that `ArrayBuffer.prototype.transfer` has. The zoo prelude
  keeps a `transfer()` fallback for binaries that predate `--test262-object`.

Idempotence matters: the test262 runner may call the installer once per
fixture, and the CLI may call it on a context that already has `$262`.

Acceptance: `cargo clippy -- -D warnings` clean; `cargo test -p runtime`
green; a runtime test asserts the members exist and that
`evalScript`/`gc`/`createRealm`/`detachArrayBuffer` behave; the zoo's
`harness/probe.py` `$262` probes pass against the built binary.

### Phase B — `--module` mode and a file loader

Implemented in `crates/cli/src/module_loader.rs`; see Status.

- Add `--module`/`-m` and a `run_module_file` branch.
- Implement `HostHooks::resolve_imported_specifier` (join `./` and `../`
  against the referrer, keyed by the file's canonical path) and
  `initialize_import_meta_object` (`url`).
- Recursively register the entry and its static import graph with
  `Context::add_module_source`, honoring `type: "json"|"text"|"bytes"`;
  pre-register literal `import('…')` specifiers and test262 `*_FIXTURE.*`
  siblings. Scripts that contain an `import()` get the same resolver.
- Alias every dynamic-import target under its raw specifier, because a
  dynamic import inside a promise reaction has no referrer name and the
  engine falls back to that raw key.
- Evaluate with `compile_module` → `instantiate_module` →
  `evaluate_module`; inspect `status()`/`exception()` and report stalled
  top-level await.
- Known limit: a computed dynamic import whose target is not one of the
  registered `_FIXTURE` siblings cannot be resolved.

Acceptance: temp-dir tests for static imports, cycles, JSON attributes,
literal dynamic import, missing module (resolution error), and a negative
parse test; the zoo's module probes pass; `test/language/module-code` and
`test/language/import` slices pass under the zoo harness.

### Phase C — `$262.agent`

Implemented in `crates/runtime/src/test262_agent.rs` behind the `workers`
feature; see Status.

### Phase D — zoo wiring and sweeps

The wiring is in `javascript-zoo/harness/config.yml`: `--module` for
`flags: [module]`, `--can-block` for `CanBlockIsTrue`, `--drain-jobs` for
`async`, and shell probes for `--test262-object`/`--test262-agent`. Remaining:

- Run `harness/probe.py` on the built binary, then the target test262 slices,
  then a full sweep with `--timeout 15`.
- Record the conformance numbers in `engines/slag/README.md`. The zoo's
  generated table needs `data/test262/slag_262.json`, which only the upstream
  data pipeline writes, and the app anchors failure links at `conformance/`
  paths that a local run cannot produce. Until a report exists the section is
  prose (the updater leaves a `## Conformance` section untouched when
  `load_reports` comes back empty), and it gets replaced by the generated
  tables when the pipeline first publishes.

## Order and risk

Do Phase 0 and Phase A first: they are additive, testable in `cargo test`,
and Phase A alone can flip roughly 370 fixtures (createRealm 281, IsHTMLDDA
42, evalScript 31, gc 15, AbstractModuleSource 8). Phase B is the largest and
riskiest change (path identity, cycles, top-level await); Phase C is a
separate slice.

Traps:

- `Context::set_host_hooks` wraps hooks in `RejectionHooks`, which must
  forward every `HostHooks` method. A loader that adds methods the wrapper
  does not forward is silently bypassed.
- `JsModule::status()` maps `EvaluatingAsync` to `Evaluated`, so a pending
  top-level await can look successful; use the stalled-module check or a job
  pump.
- Module keys must be stable across compilation, registration, and
  resolution. Canonicalize once and normalize separators (Windows).
- `$262` must be installed before the harness/test body runs. The zoo
  prepends `assert.js`/`sta.js`, which do not need it; `atomicsHelper.js` and
  test bodies do.

## Status

- 2026-11-27: plan written; Phases 0, A, B and C implemented.
  - Phase 0: `javascript-zoo/engines/slag/prelude.js` now supplies
    `$262.detachArrayBuffer` through `ArrayBuffer.prototype.transfer()`.
  - Phase A: `runtime::test262_host::install` and
    `Context::install_test262_host()` are the single `$262` implementation;
    the test262 runner calls them and the CLI adds `--test262-object`.
    `harness/config.yml` passes the flag when `--help` advertises it, with
    the JS prelude as the fallback.
  - Phase B: `--module`/`-m` and a `.mjs` extension select module mode.
    `cli::module_loader` registers the entry and its static imports,
    re-exports, literal dynamic imports, and test262 `*_FIXTURE.*` siblings
    under canonical-path keys, installs the resolver and `import.meta.url`
    hooks, aliases the entry for self-imports, and reports errored or
    stalled top-level-await modules. A classic script whose source contains
    an `import()` gets the same resolver, with the script's path as the
    referrer; raw-specifier aliases let dynamic imports inside promise
    reactions (which have no referrer name) still resolve. The zoo config
    passes `--module` for `flags: [module]`.
  - Validated: clippy `-D warnings` clean; runtime 1195 tests, CLI 39 tests
    (15 loader tests), test262 3324 passed / 2 ignored. Zoo harness slices
    against the WSL debug build: `probe.py` passes every probe except
    `$262.agent`; `module-code` 596/596; `dynamic-import` 941/941;
    `import.meta` 22/22; `AggregateError` + legacy RegExp accessors (the
    createRealm cross-realm fixtures) 49/49; `ArrayBuffer` +
    `SharedArrayBuffer` 300/300; `WeakRef`/`FinalizationRegistry`/`WeakMap`/
    `WeakSet` 302/302; `import` 124/127, where the three `import-bytes`
    failures are the Windows checkout's CRLF byte count (the fixture files
    are 1-3 bytes longer than upstream's LF sources), not a loader error.
    The run also found a real bug: a `type: "text"|"bytes"` self-import must
    not alias the entry, or the cache answers the JavaScript record and the
    attribute is ignored.
- Known limit: a computed dynamic import whose target is not one of the
  registered `_FIXTURE` siblings cannot be resolved; the engine reports it
  as a missing module.
- Phase C landed: `runtime::test262_agent` (behind `workers`) owns the
  `AgentHub`, the main- and worker-side `$262.agent` installers, and the
  test262 `setTimeout`; `test262` and the CLI both call it, the CLI through
  `--test262-agent`. `--can-block` maps the `CanBlockIsTrue` flag, and
  `--drain-jobs` keeps the async protocol's `waitAsync` timers and promise
  reactions running after the first drain.
- Zoo probe after Phase C: every probe passes, including `$262.agent`.
  `test/built-ins/Atomics` is 381/382; the one failure is
  `Atomics.pause/non-integral-iterationnumber-throws`, an unrelated engine
  gap exposed by the zoo's newer test262 (the engine coerces the argument
  instead of requiring an integral Number).
- 2026-11-27, Phase D complete: release build swept over `test/language`,
  `test/built-ins` and `test/annexB` with `--no-intl --no-staging`, 16 jobs,
  15 s timeout: **48239/48243 passed (99.99%)**, peak RSS 282 MB, against an
  LF checkout of test262 at `4a1e96230008fe27367233f7e4947ace176aac5a`.
  Reproduced twice with the same four failures:
  - `built-ins/Array/fromAsync/thisarg-primitive-sloppy.js` — the Symbol
    wrapper does not keep its primitive value as `thisArg`.
  - `built-ins/Atomics/pause/non-integral-iterationnumber-throws.js` —
    `Atomics.pause` coerces instead of requiring an integral Number.
  - `built-ins/Reflect/ownKeys/return-on-corresponding-order-large-index.js`
    — symbols are out of property order after a large integer index.
  - `built-ins/TypedArray/prototype/sort/sorted-values.js` — the
    number-to-string comparison in `TypedArray.prototype.sort`.
  None are zoo-related. Measure with the LF clone (`$HOME/test262-lf`): the
  Windows submodule's CRLF endings add three `import-bytes` failures (fixture
  files 1-3 bytes longer) and a `toString` line-terminator failure.
  The zoo README now records these numbers in a prose `## Conformance`
  section (zoo commit `ae8bd370`): `data/test262/slag_262.json` does not
  exist yet, and the updater leaves an existing `## Conformance` section
  alone when no report is found.
- 2026-11-27, the four failures are fixed and the same sweep is now
  **48243/48243 (100%)**:
  - Symbol identity: `Symbol.for` returns a fresh box per call carrying the
    registry symbol's `id`, and `Value` equality is content-based
    (`Symbol::id`), but the JIT's strict-equality inline compared raw
    NaN-boxed bits — so compiled `===` answered false for one symbol
    (`A === B` false while `Object.is(A, B)` true). Both inlines
    (`compiler.rs::emit_strict_eq_inline`, `opt_lower.rs::emit_strict_eq`)
    now decline Symbol/Symbol to the helper, as they already did for
    String/String and BigInt/BigInt. This also fixed `Reflect.ownKeys`.
  - `Atomics.pause` coerced its argument; it now requires an integral Number
    and throws a TypeError otherwise (non-Number values included).
  - `%TypedArray%.prototype.sort` let `-0` and `+0` compare equal;
    CompareTypedArrayElements steps 7-8 now order `-0` first.
  Validated: clippy `-D warnings` clean; runtime 1197, jit 407, test262 3324
  (+2 ignored), cli 43 tests pass; the zoo sweep above is 100%. A regression
  test for the symbol case lives in `crates/jit/src/lib.rs`
  (`installed_jit_symbol_strict_equality_uses_the_registry_id`).
- 2026-11-27, registry interning: `Agent::roots.global_symbol_registry` now
  stores the `Handle<Symbol>` it hands out instead of a `Symbol` value, so
  every `Symbol.for` of a key returns the same box. `Value` equality is
  already id-based, but the JIT's value caches and the dense-array/register
  lanes compare bits, so one box per entry keeps both views agreeing (the
  Symbol/Symbol helper decline stays as the safety net). Touches
  `symbol_for` in `builtins/symbol.rs`, `embed.rs` and the v8 shim, plus the
  snapshot deserializer; a runtime test asserts the bits are equal and that
  `Symbol('z')` still yields a fresh value each time.
- 2026-11-27, `Symbol.replace` collects first: the spec (22.2.7.3 steps
  10-16) collects every match before applying replacements, so a replacer
  that recompiles the RegExp cannot change the match set. The old inline
  loop re-exec'd after `compile()` reset `lastIndex` and looped until OOM on
  `staging/sm/RegExp/replace-compile.js`; that fixture now passes in both
  modes, and the runtime test that asserted the ES5 ordering now asserts
  `"bbb"`.
- 2026-11-27, full-suite measurement (no `--no-intl --no-staging`):
  **53001/53167 (99.69%)**, peak RSS 4.2 GB. `language` 23645/23645,
  `built-ins` 23512/23512, `annexB` 1086/1086 (all 100%); `intl402`
  3320/3324, `staging` 1328/1484, `harness` 110/116. The remaining gaps are
  four `NumberFormat` unit-format cases (ja-JP/zh-TW spacing and the
  matching `formatToParts`), 156 `staging/sm` fixtures (proposals and
  SpiderMonkey-shell expectations, including two >15 s stress fixtures and
  one >4 GB one), and six `test/harness` self-tests. Three `staging/sm`
  fixtures fail only in the sloppy scenario and pass in strict, which is
  worth a separate look.
- 2026-11-27, the harness and sloppy-only gaps are closed, and the sweep is
  **53010/53167 (99.70%)** with `test/harness` at 116/116 and no failures in
  `language`, `built-ins` or `annexB`:
  - The template object (`GetTemplateObject`, spec 12.2.9.3) was an array
    with a null prototype, so the array generics (`map`, `join`) were
    missing from a tagged template's strings argument — test262's
    `deepEqual` formatting helpers call `strings.map`. It is created with
    `%Array.prototype%` now.
  - `Reflect.construct` accepted a non-constructor `newTarget`; it uses the
    runtime-level `IsConstructor` (arrows, generators, async functions and
    methods have no `[[Construct]]`), which is what test262's
    `isConstructor.js` helper probes.
  - `%TypedArray%.prototype.sort` was fixed for `-0` earlier, but the
    optimizing tier still lost the sign: CSE compares `Imm`, whose derived
    `PartialEq` made `Float(-0.0) == Float(0.0)`, so a `-0` constant was
    merged into a neighbouring `+0`. `Imm` now compares floats by bits.
  - `narrow` inferred a frame slot's type from the body's stores alone, so
    `while (x.length < n) x += x;` over a string parameter typed the load
    `Number` and lowered the add as f64 (`x` became NaN —
    `staging/sm/String/replace-math.js`, and this is also why the three
    "sloppy-only" failures looked mode-dependent). Parameters, `this` and
    `arguments` are `Function::extern_slots` and never type-inferred.
  - A class definition is strict code (spec 15.2.1), so its heritage and
    computed-name expressions now run with `strict` forced on (the VM's
    `ClassBegin` saves the enclosing strictness, `ClassFinish` and the try
    frame restore it); `staging/sm/class/strictExecution.js` passes. Object
    literal methods deliberately keep inheriting the enclosing strictness —
    test262's `method-definition/*-no-strict` fixtures require the sloppy
    `this` coercion.
  - `Symbol.replace` collects all matches before calling the replacer (spec
    22.2.7.3), which removed an OOM loop when a replacer recompiles the
    RegExp (`staging/sm/RegExp/replace-compile.js`).
  - The registry now hands out one box per `Symbol.for` entry (see the
    previous entry).
  Validated: clippy `-D warnings` clean; runtime 1202, jit 409, test262 3324
  (+2 ignored), v8 380 and cli 43 tests pass. Regression tests:
  `installed_jit_negative_zero_survives_common_subexpression_elimination`,
  `installed_jit_a_string_parameter_keeps_its_type_in_a_loop`,
  `class_parts_are_strict_from_a_sloppy_script`,
  `template_objects_are_arrays_with_array_dot_prototype`,
  `construct_rejects_a_non_constructor_new_target`,
  `replace_collects_matches_before_a_recompiling_replacer`. Remaining: 4
  `intl402/NumberFormat` unit-format cases and 153 `staging/sm` fixtures.
- 2026-11-27, the Intl unit patterns are fixed: ja-JP and zh-TW's short
  `kilometer-per-hour` patterns carried no space (and zh-TW's long form had
  none around the number), so `format` answered `-987km/h` where CLDR says
  `-987 km/h` and `formatToParts` was one `literal` part short. The data table
  (`builtins/intl/number_data.rs`) now matches the fixtures for both locales,
  and the full suite is **53014/53167 (99.71%)** with `intl402` at
  3324/3324, `language`, `built-ins`, `annexB` and `harness` all 100%, and
  only the 153 `staging/sm` fixtures left. Regression test:
  `unit_display_patterns_space_the_number_where_cldr_does`.
- 2026-11-29, the Deno smoke test is green again: every WebIDL interface
  (`TextEncoder`, `URL`, `EventTarget`, `crypto`, the `Deno` fs ops that
  encode a path, the global `dispatchEvent`) answered `Illegal invocation`
  after the boot snapshot restore. The cause was a *correct* fix elsewhere:
  `validate_and_apply` now rejects a value change on a non-configurable,
  non-writable data property (spec 10.1.6.4 step 4.d), and a class's own
  `prototype` is exactly that. The restore rebuilds a carried class from its
  source (a class constructor's `[[SourceText]]` is the class), so the
  evaluation makes a prototype of its own, and the property list's define was
  the only thing re-pointing `prototype` at the object the graph carries. That
  define used to be *accepted* because the old check only fired when the
  descriptor left `writable` out; `Ok(false)` is discarded by
  `define_properties`, so the orphan silently stayed and the carried prototype
  — the one a module's captured `C.prototype` and every post-definition write
  like `webidl.configureInterface` saw — became a second object that no
  instance was on. The restore now writes the carried value in place first
  (`JsObject::overwrite_data_property_value`, an engine-internal write for a
  descriptor both sides own), which leaves the define a no-change. Regression
  test: `a_classs_prototype_is_the_carried_object`.
- 2026-11-29, the 4 GB OOM (`staging/sm/regress/regress-610026`) is closed.
  The fixture evaluates a 4 MB string of 2^21 empty blocks, then two more of
  ~2^22. Measured per empty block: 1.22 KB resident, against two bytes of
  source. Three costs, each measured on its own:
  - **Four dead steps per block.** A block statement compiled
    `ListBegin; EnterBlock; LeaveBlock; ListEnd`. For an *empty* block all four
    are unobservable: `ListBegin`/`ListEnd` save and restore the same
    completion, and the entered environment declares nothing and nothing inside
    can read the scope or `return`/`break` past it. `StmtKind::Block` now emits
    nothing at all for an empty body. At 2^20 blocks that alone took the peak
    from 1247 MB to 309 MB (1.22 -> 0.30 KB/block).
  - **An unbounded eval parse cache.** `EVAL_PARSE_CACHE` kept every distinct
    eval source's AST for the life of the process, so the fixture's three
    evals pinned three multi-hundred-megabyte ASTs (2.97 GB). `script_bodies`
    had the same shape for compiled bodies. Both are now bounded by
    `CACHED_SOURCES` (64 entries, one arbitrary entry evicted on insert) and
    `MAX_CACHED_SOURCE` (1 MiB of source): the caches exist for re-evaluating
    one source, and a loop that builds a new string each iteration gains
    nothing from them. Measured: 200 000 distinct eval sources went from 867 MB
    and climbing to a flat 15 MB, and three distinct 2^19-block evals from
    455 MB to 310 MB.
  The fixture is now 1.23 GB in 5.3 s (it was killed at the harness's 4 GB
  cap), the full zoo sweep is **53157/53167 (99.98%), 10 failed** — the two
  `staging/sm` timeouts plus the documented out-of-scope set — with no
  regressions. Regression test:
  Regression test:
  `evaluating_distinct_sources_keeps_the_caches_bounded`.
- 2026-11-29, the `new Function` half of the same leak is closed too. A dynamic
  function's AST is built for one instantiation and dropped when the call
  returns, so the two *site* caches could never answer for it — and an entry
  pinned the body, the param slice and the assembled source per call, which in
  turn kept the corresponding `compiled_bodies` entry alive. Both caches are
  keyed by an address the entry assumes is never reused (the body's, and the
  params cache by the body's), so the fix is not to bound them but to stop
  routing this one path through them: `instantiate_function_from_source` makes
  the body and param `Rc`s directly, so they die with the record. That also
  removed the last true retention behind `compiled_bodies`, which is now
  keyed by a body liveness-checked through a `Weak` (a reaped record hands the
  address back to the allocator, so a stale entry could serve a *different*
  body the wrong IR — the `f3165680` hazard in general form) and reclaims dead
  entries when a sweep reaps their records. Measured: 200 000 `new Function`
  calls went from 537 MB to 159 MB, and to 35 MB with a major collection every
  5 000 iterations — the residual is GC pacing for Rust-side garbage, not
  retention. Regression tests: `dynamic_functions_do_not_pin_their_bodies`,
  `the_compiled_body_table_reclaims_bodies_that_are_gone`.
  Still open, measured: the site caches themselves are unbounded by design (the
  params cache keys on the body address precisely because the body is never
  dropped), so a host that keeps creating closures from *new parses* — a
  REPL, or a long-lived `eval` loop with distinct sources — grows them;
  `EVAL_PARSE_CACHE`'s bound is what now keeps that case in check.
- 2026-11-29, the two remaining `staging/sm` timeouts are closed, both pure
  performance defects.
  - **`TypedArray.prototype.sort` was an insertion sort** — O(n²). The staged
    fixture sorts a 262 144-element `Int16Array` and took 33 s. The insertion
    sort was there for the spec's "a comparator's abrupt completion stops the
    sort" rule, but a stable merge sort satisfies that just as immediately (it
    returns on the first failing comparison, so no further comparisons run).
    `sort_indexed_properties` now calls the array built-ins' `stable_sort_by`:
    sort 33 s -> 76 ms, and the whole fixture 2.9 s.
  - **A `WeakMap` was a `Vec` with a linear scan.** 100 000 `set`/`get` calls
    took 25.9 s to build and 12.4 s to walk. The table is now a
    `MapCollection` — the same entries-plus-hash-index a strong `Map` keeps —
    so the lookups are O(1): build 40 ms, walk 41 ms. Making it weak is how the
    roots trace it (keys are ephemerons, not strong children), not the shape of
    its data.
  - **A `WeakSet` was the same `Vec` with the same linear scan.** No fixture
    exercised it and nothing measured it, so this is structural symmetry rather
    than a staged-fixture win: `weak_set_data` is a `SetCollection` now (the
    entries-plus-index a strong `Set` keeps), the compaction calls its
    `rebuild_index`, and the snapshot writer and the v8 facade read
    `data.entries`. Two things are worth recording.
    - **The compaction's slot renumbering is the hazard, not the weakness.**
      `Vec::retain` moves every survivor down, so an index row left over from
      before the collection points at the wrong element:
      `the_compaction_keeps_a_weak_sets_survivors_findable` adds 500 kept and
      500 dying elements interleaved and requires every survivor to answer
      `has` afterwards. It fails with the `rebuild_index()` removed, which is
      the mutation that matters here — with all entries surviving, nothing
      renumbers and the test would pass anyway.
    - **An in-process weakness assertion measures the script, not the table.**
      A first attempt filled the set from a script, nulled the array that held
      the elements, scrubbed the native stack and collected: all 1 000 survived.
      The elements were not being retained by the weak table — a `var` binding
      holding the array outlives the `run_script` call that made it, and one
      retained array retains every element in it, which no stack scrub reaches.
      Filling the set from Rust instead (`#[inline(never)]` helper, only the
      table holding the boxes) collects all 1 000, which is what
      `a_weak_set_holds_its_elements_only_weakly` pins; the pre-existing
      ephemeron-lifetime tests cover the script-driven path through the heap's
      live count.
  - **The GC's ephemeron fixpoint was a pass per chain level.** The fixture is
    a `WeakMap` used as a linked list 100 000 deep, so each pass marked one more
    link and re-scanned every edge: O(edges × depth), 84 s for one collection.
    It is a worklist now — an edge is examined when, and only when, its key
    becomes marked — for O(edges + boxes promoted): the same collection is
    44 ms at 100 000 links (and 68 ms for a 80 000-link chain end to end).
    The minor's fixpoint took the same treatment (it had grown its own copy of
    the loop). One trap, recorded because the first attempt got it wrong: the
    registrations must **stay** in `EPHEMERONS` — the GC-4 precise pass resolves
    them against its own mark set and the conservative pass then resolves the
    same edges against the mark bits. Consuming them (taking the list) silently
    truncated a chain after ~3 000 links while every fixture still passed, which
    is what `a_weak_map_chain_survives_a_collection` pins.
  The full zoo sweep is now **53159/53167 (99.98%), 8 failed** — the documented
  out-of-scope set, with no timeouts and no OOM — and the sweep takes 3m19s.
  The reusable procedure (measure the slope, retention vs pacing, the
  pristine-binary bisect) and the census of defects live in
  `.agents/skills/slag-scaling-defects`.
