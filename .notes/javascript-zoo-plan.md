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

Deferred; scope recorded here so Phase A does not grow into it.

- Add `--module`/`-m` and a `run_module_file` branch.
- Implement `HostHooks::resolve_imported_specifier` (join `./` and `../`
  against the referrer, normalize to stable POSIX-shaped keys, reject escapes
  outside the entry root) and `initialize_import_meta_object` (`url`, `main`).
- Recursively register the entry and its static import graph with
  `Context::add_module_source`, honoring `type: "json"|"text"|"bytes"`;
  pre-register literal `import('…')` specifiers and test262 `*_FIXTURE.*`
  siblings.
- Evaluate with `compile_module` → `instantiate_module` →
  `evaluate_module`; inspect `status()`/`exception()` and report stalled
  top-level await.
- Known limit: computed dynamic imports cannot be resolved without a
  context-aware loader; test262's literal/`_FIXTURE` forms are covered.

Acceptance: temp-dir tests for static imports, cycles, JSON attributes,
literal dynamic import, missing module (resolution error), and a negative
parse test; the zoo's module probes pass; `test/language/module-code` and
`test/language/import` slices pass under the zoo harness.

### Phase C — `$262.agent` (optional)

Move `AgentHub`, `install_agent_api`, and `install_harness_set_timeout` into
runtime behind a feature; the CLI would enable `runtime/workers`. Gate with a
separate flag and let the zoo config detect it from `--help`. This is the 112
Atomics/SharedArrayBuffer fixtures; the engine's own sweep already covers
them, so it is not on the critical path.

### Phase D — zoo wiring and sweeps

- `harness/config.yml`: add `{ if: 'flags:module', then: '--module' }` and a
  shell probe for `--test262-object`; drop the JS prelude once the binary
  advertises both (keep it as a fallback for older builds).
- Run `harness/probe.py` on the built binary, then the target test262 slices,
  then a full sweep with `--timeout 15 --recheck-timeout 15`.
- Regenerate the conformance section of `engines/slag/README.md` from the
  data pipeline.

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

- 2026-11-27: plan written; Phase 0 and Phase A implemented.
  - Phase 0: `javascript-zoo/engines/slag/prelude.js` now supplies
    `$262.detachArrayBuffer` through `ArrayBuffer.prototype.transfer()`.
  - Phase A: `runtime::test262_host::install` and
    `Context::install_test262_host()` are the single `$262` implementation;
    the test262 runner calls them and the CLI adds `--test262-object`.
    `harness/config.yml` passes the flag when `--help` advertises it, with
    the JS prelude as the fallback.
  - Validated: `cargo clippy --all-targets -- -D warnings` clean; runtime
    `test262_host` tests 5/5; CLI tests 22/22; `cargo test -p test262`
    3324 passed / 2 ignored.
  - End-to-end: zoo-assembled
    `test/built-ins/AggregateError/proto-from-ctor-realm.js` passes with
    `--test262-object` and fails on the pre-Phase-A release binary; the
    assembled `ArrayBuffer/prototype/detached/detached-buffer.js` fixture
    passes through both the native flag and the Phase 0 prelude fallback.
- Next: Phase B (`--module`), then Phase D's sweep wiring.
