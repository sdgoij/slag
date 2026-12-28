# Slag

> The stony waste matter separated from metals during the smelting or refining of ore.

> A test262 runner. It also happens to execute JavaScript.

Slag is a from-scratch, spec-faithful JavaScript engine in Rust, implementing the ECMAScript® 2027 Language Specification (18th edition). 

The full pinned `test262` corpus is the regression net: **51,998 pass / 0 fail / 0 crash / 0 hang** across 
the `language`, `built-ins`, Annex B and `intl402` sweep areas. That includes **proper tail calls** the 
**Intl**  surface (ECMA-402 Cuts 1–8: NumberFormat, Locale, PluralRules, RelativeTimeFormat, ListFormat, 
DisplayNames, DateTimeFormat, Collator, Segmenter, DurationFormat), and **Temporal**. 

It ships a command-line runner/REPL, a full WebAssembly engine  and its JavaScript API, a small 
embedding API, and drop-in JavaScriptCore C-API bindings.

## Highlights

- **Spec-faithful** — written chapter-by-chapter against the `ecma262`
  submodule's `spec.html`; abstract operations keep the spec's names,
  ordering, and edge cases so conformance bugs are easy to diff.
- **Conformant** — 51,998 passing fixtures, **0 failures / 0 crashes /
  0 hangs** across 51,998 `test262` fixtures (runnable-only; see
  `.notes/conformance.md`). Proper tail calls: 34/34 `tco-*`. Workspace
  tests: 5,633 pass / 0 fail.
- **Complete modern feature surface** — modules (source-text module
  machinery, top-level await, dynamic import), async/await, generators,
  Proxy/Reflect, TypedArrays, SharedArrayBuffer/Atomics with worker
  threads, full Intl (ECMA-402 Cuts 1–8) including its Temporal integration
  (Cut 9), and Temporal.
- **Full WebAssembly runtime + JS API** — a from-scratch engine
  (`crates/wasm`) plus the document/js-api surface, validated against the
  pinned `waspec` corpus: **64,594 core checks / 0 fail** and **1,001
  JS-API tests / 0 fail**. Covers GC (struct/array/i31, casts),
  exceptions, SIMD + relaxed SIMD, memory64, multi-memory, and bulk
  memory; every realm gets the `WebAssembly` global by default — a
  default-on cargo feature (V8/Node parity — no bare-`.wasm`-file
  mode).
- **Compiled WebAssembly** — the wasm engine's Cranelift backend
  (`crates/wasm/src/compile.rs`, "Cut 11") lowers function bodies to native
  machine code and is **on by default for native targets**. It compiles
  lazily (a body compiles the first time execution reaches it, so a module
  pays only for what runs) and falls back to the interpreter per body, which
  stays the equivalence oracle; the compiled path reproduces the corpus's
  totals exactly. Native-only by construction: a wasm32 embed — the browser
  demo included — always runs the interpreter.
- **Cranelift JIT** — compiled bodies run as native machine
  code via [Cranelift](https://cranelift.dev): inline number/string fast
  paths, direct-mapped global/member value cells, and register-resident
  fast loops. Compiled with the `jit` feature (on by default in the CLI;
  the embed crate opts in with `--features slag/jit`) and active for every
  run unless `--jitless` disables it; `--jit-bench` times JIT vs
  interpreter. Design and status: `.notes/archive/perf/jit-report.md`; the
  plan of record: `.notes/register-tier-plan.md`.
- **Portable** — the executing engine sits on the Rust standard library
  plus a small audited set of leaf crates (`PLAN.md` §4.10): `num-bigint`,
  `num-traits`, `ryu`, `half` for numbers, the `unicode-*` crates in
  `crates/unicode` for text, and `libc` as a platform shim. Heavier
  dependencies are opt-in exceptions: the experimental JIT (`crates/jit`)
  pulls in Cranelift and `region` when the `jit` feature is enabled (on by
  default in the CLI; the embed crate opts in with `--features slag/jit`),
  the `raylib` feature (`crates/runtime/src/raylib.rs`) compiles raylib's C
  library for the `rl` host module, and the `jsc` drop-in is a separate
  on-request build (below). The Unicode property-escape tables are a
  checked-in generated file (`crates/unicode/src/derived_regexp_tables.rs`),
  regenerated offline from the pinned corpus fixtures (see Quick start), so
  they can never drift from what the tests assert.
- **Embeddable** — the `slag` crate exposes the Rust embedding API
  (`Context`, `JsValue`/`JsObject`, `HostCallbacks`, optional Cranelift JIT
  hook), plus a drop-in JavaScriptCore C API (`crates/jsc`) built on
  request (`cargo build -p cli --features jsc`, or `cargo build -p jsc`).

## Quick start

Run it in the browser: the [live demo](https://sdgoij.github.io/slag/)
compiles the same engine to WebAssembly.

Requires a stable Rust toolchain (edition 2024). The engine builds without
any submodule checked out; the pinned `test262` corpus is needed only to run
the conformance sweep. The RegExp property-escape tables are checked in
(`crates/unicode/src/derived_regexp_tables.rs`) and regenerated from the
fixtures with `cargo run -p xtask -- unicode-tables`.

```sh
cargo run -p xtask -- build         # cached release build: slag, sweep, wasmtest
cargo build --release               # or a plain, uncached cargo build
target/release/slag --version
target/release/slag script.js [args...]   # run a script
target/release/slag                       # REPL

git submodule update --init test262       # optional: the conformance corpus
```

`cargo run -p xtask -- build` keys a cache under `target/build-cache` on the
content of the working tree, so revisiting a revision (during a bisect, an A/B
run, or after toggling a change) restores the binaries in about a second instead
of relinking for minutes. `-p cli` builds only `slag` and `leak`; `--print-key`
shows which entry the current tree maps to. `just` wraps the common invocations
(`just build-cli`, `just lint`, `just bench`).

The CLI exposes `process.argv` and, with `--allow-fs[=ROOT]`, a minimal `fs`
(`readFileSync`/`writeFileSync`/`readdirSync`/`statSync`) to scripts; without a
root the global sees the whole filesystem, with one every path is canonicalized
and must stay inside it. `readFileSync` returns the raw bytes as a `Uint8Array`
unless a `'utf8'` encoding is passed. The CLI also accepts `--dump-ast`,
`--dump-tokens`, `--print-bytecode` (dump the compiled `Step` stream),
`--bench` (interpreter micro-benchmarks), `--module` (run the file as an
ES module; `.mjs` implies it), `--test262-object` (install
test262's `$262` host object), `--test262-agent` (install `$262.agent` with
worker threads), `--can-block` (let `Atomics.wait` block on the main agent),
`--drain-jobs` (keep draining async jobs after the run), and — when the JIT
feature is
compiled, the default — `--jitless` (disable the Cranelift JIT for the run;
it is on by default) and `--jit-bench` (time JIT vs interpreter). Scripts
get the full `WebAssembly` global in every realm, matching V8/Node; the
JS API is a default-on cargo feature (drop it with
`cargo build -p cli --no-default-features --features jit`). `--help`
lists the optional flags and the compiled features (`wasm`, `jit`, ...).
`--jsx` parses
the input with the opt-in JSX extension (`<element/>` syntax desugaring to
`rlx.h(...)` calls); `--jsx-factory PATH` selects a classic factory path such as
`React.createElement` (with `--jsx-fragment PATH` for fragments such as
`React.Fragment`), and a `.jsx` file runs as a module when JSX is enabled.
Building the
CLI with the `raylib` feature exposes the `rl` host module to every
script (`cargo run -p cli --features raylib -- game.js`); add `raygui`
(`--features raylib,raygui`) to also get raygui's controls as `rl.gui*`. The
`--stack-size`, `--max-old-space`, and `--harmony-*` knobs are accepted
for compatibility (no-ops for now).

CI builds and publishes six archives on a `v*` tag —
`slag-<version>-<platform>` and `slag-raylib-<version>-<platform>` for
windows-x86_64, linux-x86_64 and linux-aarch64, as `.zip` on Windows and
`.tar.gz` elsewhere, alongside a `SHA256SUMS` file. Each archive is the
single `slag` binary (the raylib variant links raylib and raygui statically)
plus this readme and the licence.

## Embedding

The `slag` crate is the Rust embedding API — a single dependency for
`Context` (a fresh agent, realm, and host globals per instance), the
`JsValue`/`JsObject` handle types, `HostCallbacks`, and (with the `jit`
feature) the Cranelift JIT hook. A full walkthrough lives in
`crates/slag/examples/embed.rs` (`cargo run -p slag --example embed`; add
`--features slag/jit` for the JIT).

```rust
use slag::{Context, JsValue};

let mut context = Context::new()?;

// Evaluate a script in the global scope.
let value = context.eval("1 + 2")?;
println!("{value}"); // 3

// Call a script-defined function with host-provided arguments.
let function = context.eval("function double(x) { return x * 2; }; double")?;
let doubled = context.call(
    &function,
    &JsValue::undefined(),
    &[JsValue::number(21.0)],
)?;
println!("{doubled}"); // 42
```

`HostCallbacks` routes `console` output and promise-rejection tracking;
`install_process_argv` installs a Node-style `process.argv`. Native functions
register from Rust with `Context::register_fn` (a global) or
`Context::create_function` plus `Context::create_object` (a namespace object to
hang them on); the callback receives a `FunctionCall` — `this`, the arguments,
agent-backed coercions, re-entrant `call`/`construct`/`eval`, and value
construction — and returns `Ok(JsValue)` or `Err(JsError)`, with
`JsValue::thrown()` for throwing an arbitrary value. `Context::create_constructor`
builds a host constructor instead
(the fresh instance arrives as `this`, and `FunctionCall::{is_construct,
new_target}` distinguish a `new` call), and `Context::define_accessor` defines a
getter/setter pair backed by host closures:

```rust
context.register_fn("host_sum", 2, Box::new(|call| {
    let a = call.arg(0).and_then(|v| v.as_number()).unwrap_or(0.0);
    let b = call.arg(1).and_then(|v| v.as_number()).unwrap_or(0.0);
    Ok(JsValue::number(a + b))
}))?;
```

A realm can be written as a snapshot blob (`Context::write_snapshot`) and
restored into a fresh `Context` (`Context::read_snapshot`), skipping evaluation
of what the blob carries. `Context::write_snapshot_with_modules` also carries a
set of `JsModule` records — source, name, status, environment and evaluation
error — and `Context::read_snapshot_with_modules` hands the rebuilt modules
back in the order they were written, with `JsModule::name` naming the specifier
they were compiled under. No host callbacks travel: delete the `console` and
timers `Context::new` installs before writing.

For development hot replacement, `Context::replace_modules(&[ModuleUpdate])`
stages a batch of updated JavaScript modules, links and evaluates them
synchronously over the staged graph and the unchanged live graph, requires every
updated module's export interface to stay the same, and commits by swapping each
record's definition and environment while retargeting existing importers'
indirect bindings. Module identity, cached namespace objects and `import.meta`
are preserved; a failed stage leaves the old graph intact. Newly imported
modules come from sources registered with `Context::add_module_source`.
`Context::module_dependencies` and `Context::module_importers` expose the
resolved static graph (canonical specifier keys) for planning updates. The
semantics are recorded in `.agents/notes/adr/019-module-hot-replacement.md`.

For declarative
UI, `Context::install_rlx` installs a small virtual-element layer — `rlx.h`
trees driven frame-by-frame with `rlx.present`, retained per-path state via
`rlx.useState`, and control events dispatched to `onClick`/`onChange` —
that can sit on top of the raylib surface below. `Context::eval_jsx` parses
scripts with the opt-in JSX extension, which desugars `<element/>` syntax to
`rlx.h(...)` calls. `Context::eval_with_jsx(source, &JsxConfig)` takes a
classic factory/fragment configuration instead (`JsxConfig::classic`,
`classic_without_fragments`, or the legacy `rlx` config), and
`Context::set_jsx_config` lets `compile_module` and `add_module_source` carry
the same configuration into ES modules (`add_module_source_with_jsx` sets it
per source). Snapshots carry each module's JSX configuration with its record.

### The `rl` host module

With the `raylib` feature, `Context::install_raylib` exposes a host
surface to scripts as the `rl` global: window control, `beginDrawing`/
`draw*`/`endDrawing` 2D primitives, a small 3D surface
(`beginMode3D`/`drawCube`/`drawGrid`, needs raylib's `rmodels` module),
input queries, plus raylib's palette and key/mouse
constants. Textures and images are part of it as well: `loadTexture` and
`loadImage` resolve an embedded asset by name (any format raylib decodes,
from the name's extension) or a path on disk, `textureWidth`/`textureHeight`
and `imageWidth`/`imageHeight`/`imagePixel` read what they hold, and
`drawBillboardRec`/`drawQuad3D` draw a source rectangle — a flipbook frame,
or a decal lying on the ground — with `beginBlendMode`/`endBlendMode`
(raylib's `BLEND_*` modes, the custom pair included: `setBlendFactors` and
`setBlendFactorsSeparate` take the `BLEND_FACTOR_*`/`BLEND_EQUATION_*` enums),
`setTextureFilter` and `unloadTexture` alongside.
The binding table in `crates/runtime/src/raylib.rs` is the authoritative
surface list. Building with `raygui` as well (`--features raylib,raygui`)
additionally installs raygui's immediate-mode controls (`rl.guiButton`,
`rl.guiSlider`, ...) for UI inside the render loop. `--features gpu-skinning`
moves skeletal animation off the CPU: raylib then uploads each mesh's bone
attributes and leaves the per-vertex deform buffers unallocated, so
`updateModelAnimation` only computes the bone matrices and the model's own
shader does the skinning — route the model through one that declares
`boneMatrices`, `vertexBoneIndices` and `vertexBoneWeights` (`setModelShader`),
since raylib's default shader does not skin, and read `rl.GPU_SKINNING` to learn
which way a build went. A model that cannot go through such a shader — a mod's,
or one whose shader failed to compile — gets the CPU pass back for itself with
`rl.setModelCpuSkinning(model, true)`. A script owns the whole render loop, exactly like a raylib C
example — `while (!rl.windowShouldClose()) { rl.beginDrawing(); ...;
rl.endDrawing(); }`. raylib's window state is bound to the thread that
installed the module; calls from worker agents throw a clean `TypeError`
instead of racing it.

```sh
cargo run -p slag --example raylib_demo --features slag/raylib
cargo run -p slag --example raylib_voxel --features slag/raylib,slag/jit   # first-person voxel sandbox
cargo run -p slag --example raygui_demo --features slag/raygui            # raygui control panel (also needs a display)
cargo run -p slag --example rlx_demo --features slag/raygui              # declarative JSX UI (rlx layer, state + events)
cargo run -p cli --features raylib -- game.js
```

### The `v8` crate, Deno and Celld

`crates/v8` is a stand-in for `rusty_v8`: it is named `v8` at the API version it
replaces (`152.1.0`), so a host that depends on the crates.io `v8` resolves to
it. Where `rusty_v8` crosses into C++ through `binding.cc` and bindgen, this is a
pure-Rust implementation of the `v8::` surface on top of the engine — handles,
scopes, isolates, contexts, modules, promises, and the inspector's `Runtime`
domain, enough to drive `deno repl`. It also carries what a host serving from a
thread pool needs: `SharedIsolate` (an isolate behind a lock, entered through a
`Locker`) and `Send + Sync` `Global` handles. It is not in the default build,
like `crates/jsc`: `cargo build -p v8` builds it on request, and nothing in the
workspace depends on it. The engine has no interpreted mode, so the JIT is a
dependency of this crate rather than a feature of it.

Two hosts are built on it. Both are wired the same way: a script clones a pinned
commit and redirects the crates.io `v8` its tree resolves to `crates/v8` with a
`[patch.crates-io]` handed to cargo through `--config`, so the checkout is never
edited.

```sh
python3 tools/build-deno.py            # release; also --debug, --pin, --deno-dir, --dry-run
./deno/target/release/deno run -A tools/deno_smoke.js
./deno/target/release/deno run -A tools/deno_surface.js

python3 tools/build-celld.py           # cargo check -p celld; --build for the binary, --release for the shipped profile
```

**Deno** resolves the bridge through the `v8` its `deno_v8` facade pulls;
`tools/build-deno.py` reconciles the lock and builds `-p deno`. The two harnesses
are the embedding checklist — `deno_smoke.js` (32 cases of ECMAScript and
web-platform surface) and `deno_surface.js` (29 cases of what a host leans on:
workers, `serve`/HTTP, WebSocket, `node:` builtins, streams, the crypto and fs
subtleties) — and both pass under the built `deno`. CI builds Deno on Slag for
linux-x86_64, linux-aarch64 and windows-x86_64 and attaches the archives to a
release. The Linux build additionally needs `cmake` (`libz-sys` builds zlib-ng
through it) and `libclang-dev` (bindgen for `libsqlite3-sys`); the Windows build,
on MSVC, needs neither.

**celld** (`github.com/denoland/celld`, pinned at the `v0.6.3` commit `8702f6d`)
is the second, and it is the one that keeps `SharedIsolate` honest: it runs the
programmatic Workers platform — Workers, Durable Objects over SQLite, KV,
queues, D1, R2, Workflows — and serves them from a thread pool.
`tools/build-celld.py` checks that celld's `v8 = "152.1"` requirement admits the
bridge (a requirement that no longer does is a decision for celld's own tree, so
the script reports it rather than rewriting the manifest), reconciles the lock,
and runs `cargo check -p celld` by default, since that is the question this
bridge has to keep answering; `--build` produces the binary and `--release` the
profile the archive ships. Its native dependencies (the SQLite build, the TLS
stack the tunnel needs) do not build on Windows, so on Windows the script runs
cargo inside WSL (`--native` opts out, `CELLD_WSL_DISTRO` picks the distro), and
`celld dev` needs `esbuild` to bundle a Worker (the build does not). CI builds
celld on linux-x86_64 and linux-aarch64 — the two Linux architectures celld's own
releases build — serves `examples/hello` (a Worker) and `examples/counter` (a
Durable Object over its own SQLite, one counter per name) through `celld dev`, and
attaches `celld-<version>-<platform>.tar.gz`, carrying celld's own version with
its `LICENSE` and `NOTICE`, to a release.

## Conformance

The pinned `test262` submodule is the regression net: the sweep runner
(`cargo run --release -p test262 --bin sweep`) runs any area in parallel,
timeout-guarded batches, and the `unicode` property-escape tables are
generated from the same fixtures (`cargo run -p xtask -- unicode-tables`; the
result is checked in). CI sweeps all four areas on
Linux and Windows and fails on a `fail`, `crash` **or** `hang` — at a 30s
batch deadline with a 60s per-fixture recheck rather than the 15s local
methodology, since the runner VMs are slower than the machine below and the
deadline is wall clock (a batch that overruns is re-decided fixture by
fixture, so a reported `hang` is one that missed the recheck deadline on its
own); current result (release build, this machine, 15s deadlines):

| Area | Total | Pass | Fail | Skip | Hang | Pass % of runnable |
|---|---|---|---|---|---|---|
| language | 23,726 | 23,726 | 0 | 0 | 0 | 100.0% |
| built-ins | 23,821 | 23,821 | 0 | 0 | 0 | 100.0% |
| annexB | 1,086 | 1,086 | 0 | 0 | 0 | 100.0% |
| intl402 | 3,365 | 3,365 | 0 | 0 | 0 | 100.0% |
| **Total** | **51,998** | **51,998** | **0** | **0** | **0** | **100.0%** |

No skips remain. The last one, `Temporal/Duration/prototype/total/`
`relativeto-date-limits.js`, was a real engine bug: for a zero duration the
nudge window's end (`relativeTo + 1 day`) was never materialised because the
sign passed to `ComputeNudgeWindow` was 0 instead of the spec's +1. The sign
is now normalised to ±1 at both `RoundRelativeDuration` and
`TotalRelativeDuration`, so the out-of-range window end is validated and the
fixture passes. Every other gate this
table used to carry has closed: `await-dictionary` (89) and `ShadowRealm` (64)
landed and their gates were removed, the 152 `intl402` proposal skips landed
with the `Intl.Locale-info` and canonical-time-zone work, and the 4
CRLF-affected fixtures run under a clean LF checkout. The 458 hangs this table
used to report are closed too: the RegExp property-escape cluster, the
dense-elements and typed-array work, and the Temporal `since`/`until`
day-difference loop all landed, and the last one — `intl402`'s quadratic walk
over every pair of the 444 supported time zones — went from 18.7s to 4.4s when
the intrinsics probe stopped encoding a UTF-16 string per name lookup (see
Performance). The full methodology and triage live in `.notes/conformance.md`.

## WebAssembly

Slag also ships a from-scratch WebAssembly engine and the full
`WebAssembly` JavaScript API (document/js-api). The engine
(`crates/wasm`) implements binary decoding, validation, and execution for
the pinned WebAssembly spec corpus, covering the merged post-MVP
proposals: typed references and tail calls, tables and bulk memory,
exceptions (`throw`/`try_table`/`throw_ref`), SIMD and relaxed SIMD, GC
(`struct`/`array`/`i31`, `ref.test`/`ref.cast` and subtyping), memory64,
and multi-memory. The JS-API layer surfaces
`WebAssembly.Module/Instance/Memory/Table/Global/Tag/Exception`, the error
constructors, `compile`/`instantiate`/`validate`, `WebAssembly.JSTag`,
BigInt/i64 across the JS boundary, and shared-memory grow semantics.
`WebAssembly` is installed in every realm by default, so CLI/embed
scripts use it exactly as they would under V8 or Node (there is
deliberately no bare `.wasm`-file mode — Node and d8 do not have one
either). The JS API is a default-on cargo feature of `runtime` (the CLI
mirrors it): `cargo build -p cli --no-default-features --features jit`
produces a wasm-free binary.

Conformance is gated by the pinned `waspec` submodule (init it with `git
submodule update --init` alongside `test262`): the core corpus — the
baseline files plus each proposal directory — and the JS-API fixtures all
report **0 failures and 0 pendings**:

| Suite | Pass / fail |
|---|---|
| baseline `core/*.wast` | 20,662 / 0 |
| `exceptions/` | 105 / 0 |
| `simd/` | 25,990 / 0 |
| `relaxed-simd/` | 77 / 0 |
| `multi-memory/` | 912 / 0 |
| `memory64/` | 8,709 / 0 |
| `gc/` | 654 / 0 |
| `bulk-memory/` | 7,485 / 0 |
| **core total** | **64,594 / 0** |
| JS-API (`js-api`) | 1,001 / 0 |

The only non-runnable files are documented taxonomy entries, not silent
skips: three harness-tooling files in the baseline (`annotations`,
module-linking `instance`, and `names` — confusing-unicode export names),
one `gc/type-subtyping.wast` whose multi-supertype text the `wast`
grammar rejects, and the out-of-scope `gc`/`js-string` JS-API proposals
(the embedder-limit `limits.any.js` runs on demand). The rules that last
file covers are pinned instead by
`crates/wasmtest/fixtures/type-subtyping.wast`, which
`cargo test -p wasmtest` gates.

Run the sweeps with the `wasmtest` runner. Duplicate `.wast` file names
across directories share the runner's cache key, so each suite directory
runs separately:

```sh
cargo run -p wasmtest -- run --strict waspec/test/core/*.wast  # baseline (top-level files)
cargo run -p wasmtest -- run --strict waspec/test/core/simd     # ... and each proposal dir
cargo run -p wasmtest -- run --strict waspec/test/core/gc
cargo run -p wasmtest -- jsapi waspec/test/js-api               # the JS-API fixtures
```

`wasmtest run` exits non-zero on a `fail`; `--strict` makes it exit non-zero on
a `pending` as well, which is how the "0 pendings" claim above is enforced
rather than trusted — the documented sweeps pass `--strict`. A `skip` is a
written taxonomy entry in `crates/wasmtest/wasm-exclusions.txt`, never a silent
miss, and never fails. The decoder's malformed/unsupported boundary — the
encodings the vendored corpus never reaches — is *additionally* pinned by
`crates/wasmtest/fixtures/decoder-classification.wast`, which
`cargo test -p wasmtest` runs and fails on any pending.

`--compiled` runs a sweep through the compiled path instead (it is the native
default, so plain `run` forces the interpreter to keep the oracle reachable);
`wasmtest equiv` runs each suite through both and reports the first command
whose outcomes diverge.

The implementation plan, cut history, and status live in
`.notes/wasm-plan.md`.

## Performance

Two harnesses measure the engine, and both are reproducible from the repo:
the CLI's micro-suite (`slag --jit-bench` runs the same bodies through the
Cranelift JIT and the interpreter) and the cross-engine workload corpus
(`node tools/corpus/bench.js` runs the workloads under Slag and V8, each with
its JIT and with it disabled — see `tools/corpus/README.md`). The optimization
switches behind these numbers (`SLAG_OPT`, `SLAG_TYPER`, the inline/pass seams,
and the `JIT_*` diagnostics) are documented in `ENVIRONMENT.md`. The numbers
below are one machine (AMD Ryzen 9 7950X, Windows 11, rustc 1.96.0, node
v24.12.0): medians of five runs for the micro-suite and of three for the
corpus. A corpus row's spread is wide — the `for-in` language row's
interpreter column spans 706-861 ms across those three runs — so the runs are
compared row by row and the row and family medians are what is reported.
The release profile is part of the measurement, not an aside: `[profile.release]`
pins `codegen-units = 1` + `lto = "thin"`, because at cargo's default 16 codegen
units the same source built two ways is laid out differently and differs by up
to ~13% on the interpreter's own paths — a spread larger than any source change
these tables record. The standing detail, the benchmark gates, and the deferred
work live in `.notes/perf.md`; the record before it — the dated journal and the
per-arc notes — is archived at `.notes/archive/perf/`.

### The JIT against the interpreter

Ratio < 1 means the JIT is faster than the interpreter (`result-ok` checks
both paths computed the same value):

| Body | Interpreter | JIT | Ratio |
|---|---|---|---|
| `wide leaf call` | 21.12 ms | 1.784 ms | 0.08x |
| `bare loop` | 6.62 ms | 0.590 ms | 0.09x |
| `property read` | 8.30 ms | 0.732 ms | 0.09x |
| `arithmetic` | 7.24 ms | 0.720 ms | 0.10x |
| `global read` | 11.30 ms | 1.456 ms | 0.13x |
| `builtin call` | 4.70 ms | 0.716 ms | 0.15x |
| `function calls` | 6.27 ms | 0.961 ms | 0.15x |
| `typed-array read` | 73.71 ms | 11.651 ms | 0.16x |
| `string concat` | 1.12 ms | 0.188 ms | 0.17x |
| `typed-array length` | 11.49 ms | 2.030 ms | 0.18x |
| `buildString shape` | 74.56 ms | 14.470 ms | 0.19x |
| `typed-array write` | 28.37 ms | 6.135 ms | 0.22x |
| `non-leaf call` | 26.23 ms | 5.850 ms | 0.22x |
| `compound assign` | 3.87 ms | 1.054 ms | 0.27x |
| `apply leaf call` | 18.21 ms | 5.225 ms | 0.29x |
| `buildString full` | 63.08 ms | 18.660 ms | 0.30x |

`builtin call` and `non-leaf call` are the two rows that cannot inline — a body
that contains a call is not a leaf, and a crux-native builtin is not a JS leaf —
so both engines run the general call path there and the ratio is set by that
machinery, not by code generation. `typed-array read` is the one row this suite
gained over `v0.1.0-preview.2`; the rest of the set is unchanged.
`.notes/archive/perf/perf.md` has the per-shape probe and what each row moved.

Most of the suite lifts into the optimizing tier now — 13 of the 16 bodies on
this build; the three that keep the per-step body are blocked on `CallApply` or
`TypedArrayLengthHoist`. The raw-f64 pass keeps both accumulators in f64
registers: `bare loop` is 0.590 ms against the per-step lane's 0.70 ms. In
`arithmetic` the counter is an int32 (the loop-counter pass proved it) and its
float uses convert, which was measured ~18% behind a per-step loop-carried f64
counter (whose back edge is a 4-cycle `vaddsd`) when the tier became the
default; `.notes/archive/perf/perf.md` has the measurement.

One row needs a caveat: `wide leaf call`'s interpreter column is the suite's
noisiest (±20% run to run), and it is the single row the pinned release profile
did not help — the suite measured it +21% and an isolated 3M-iteration probe of
the same shape +17%, while a later session could not separate the two profiles
at all. Every other row is stable in either direction, and the profile
decision rests on the column totals (interpreter −12%), not on that row.

### Against V8

The corpus runner checks parity as well as time: all four engine/mode
combinations return the same value for every workload (`mismatches 0`).
Gap = Slag ms / V8 ms, so > 1 means V8 was faster. The corpus is 81 workloads
(77 at the previous release; the new rows are `builtins/async_churn`,
`builtins/promise_churn`, and two fresh-object `opcost` rows). Family rows are
per-family medians across the three runs, the `All` row the median of the three
run totals:

| Family | Workloads | JIT gap | Interpreter gap |
|---|---|---|---|
| arrays | 6 | 9.60x | 3.21x |
| builtins | 7 | 21.00x | 14.72x |
| calls | 6 | 8.84x | 3.04x |
| control | 5 | 12.45x | 3.21x |
| globals | 4 | 2.19x | 0.74x |
| language | 3 | 5.14x | 4.56x |
| objects | 7 | 8.36x | 1.86x |
| opcost | 38 | 11.60x | 3.21x |
| strings | 5 | 9.48x | 4.15x |
| **All** | **81** | **10.75x** | **4.12x** |

A sample of the per-workload rows (the command above prints all 81), ms per
`bench()` call:

| Workload | Slag JIT | Slag interp | V8 JIT | V8 `--jitless` | JIT gap | Interp gap |
|---|---|---|---|---|---|---|
| `arrays/for_of_dense.js` | 7.6 | 48.7 | 1.8 | 67.7 | 4.22x | 0.72x |
| `arrays/typed_array.js` | 17.3 | 149.8 | 1.1 | 40.7 | 15.73x | 3.68x |
| `builtins/json_roundtrip.js` | 38.9 | 40.7 | 12.5 | 15.5 | 3.11x | 2.63x |
| `builtins/math_intrinsics.js` | 10.2 | 62.1 | 149.9 | 182.0 | 0.07x | 0.34x |
| `calls/direct_leaf.js` | 11.3 | 55.1 | 1.1 | 36.4 | 10.27x | 1.51x |
| `calls/recursive_fib.js` | 47.4 | 217.3 | 7.2 | 38.1 | 6.58x | 5.70x |
| `control/generator_loop.js` | 33.9 | 46.7 | 2.3 | 10.0 | 14.74x | 4.67x |
| `globals/declarative_read.js` | 2.4 | 17.5 | 0.6 | 13.8 | 4.00x | 1.27x |
| `globals/hoisted_local.js` | 2.5 | 17.7 | 0.6 | 13.8 | 4.17x | 1.28x |
| `globals/nested_read.js` | 2.4 | 17.6 | 95.0 | 102.7 | 0.03x | 0.17x |
| `globals/object_read.js` | 2.4 | 17.9 | 89.4 | 99.1 | 0.03x | 0.18x |
| `objects/destructure.js` | 3.6 | 158.5 | 0.8 | 52.3 | 4.50x | 3.03x |
| `objects/own_read.js` | 2.9 | 36.8 | 1.3 | 59.8 | 2.23x | 0.62x |
| `objects/warm_store.js` | 34.5 | 78.6 | 2.4 | 54.3 | 14.38x | 1.45x |
| `strings/char_ops.js` | 3.4 | 19.8 | 0.4 | 5.9 | 8.50x | 3.36x |

The `globals` family is the one family that is a controlled experiment rather
than a workload: the same loop reading the same value as a top-level `const`
(`declarative_read`), hoisted into a local first (`hoisted_local`), read through
the global object (`object_read`), and read through the same global object from a
helper nested inside another function (`nested_read` — the shape a mod's kernels
have). All four stay in a 2.4-2.5 ms band, with `hoisted_local` the slowest at
~2.5 ms. Two gaps were closed there: the cell
was never warmed for the global env's declarative record (a top-level `const`
cost 52.5 ms — 21x), and it was never *probed* from a body whose env chain was
not the bare global record (a nested helper's global read cost 130.2 ms per 1M
reads — 50x). A declarative cell is load-only, and both stay valid because the
global environment bumps the global object's generation on every declarative
mutation, and because an in-place member write to a global refreshes the cell
(the in-place store deliberately does not bump). See
`.notes/archive/perf/frame-cost-profile.md` §4b.

The `builtins` family is the noisiest row here and its ratio is now set by the
two async workloads: `promise_churn` and `async_churn` queue 2000
promises/awaits per `bench()` and the runner never drains the job queue between
timed calls, so what they time is the pending-await state table — whose cost is
quadratic in the queue depth (`.notes/archive/perf/perf.md`) — against a sub-millisecond V8
baseline. `async_churn` alone reads 69-132x across the three runs, which is why
that family's mean lands anywhere between 18.1 and 27.0.

Read the gaps as "where the work is", not as a verdict on the engine shape:
the corpus's own README records the workloads V8 folds or scalar-evolves to a
near-constant, so a row's JIT ratio can measure V8's specialization as much as
Slag's machinery; a sub-1 gap means Slag was faster on that workload.

The cost that remains is structural rather than interpretive. The two
`language` fixtures are ~45% of the corpus's total gap, and their bodies are
per-iteration closures plus the `for (let x in obj)` per-iteration environment;
a closure costs ~340 ns to create, where node eliminates the non-escaping one
outright (0.6 ns/iteration). Register work does not reach that: the
materialization census and the per-iteration lifts measured at parity
(1.00-1.02x against `SLAG_OPT=0`), so the phase plan starts at function-object
creation itself — the allocation, not another lift, with inlining and escape
analysis behind it. `.notes/register-tier-plan.md` has the ordering and the
ablation behind each number.

### Against the previous release (`v0.1.0-preview.2`)

The same corpus and micro-suite were run against the `v0.1.0-preview.2` tag
(2026-09-26). That session's corpus was 77 workloads; it is 81 now, so this
section is a fixed snapshot and its "now" column is the build of that session,
not the table above. The micro-suite is the cleaner comparison — both binaries
print `result-ok`, i.e. every row compiled on both — and there three rows moved
2x or more while the rest are flat:

| Micro row | preview.2 JIT | now JIT | Change |
|---|---|---|---|
| `builtin call` | 2.523 ms | 0.716 ms | 3.5x faster |
| `non-leaf call` | 13.831 ms | 5.850 ms | 2.4x faster |
| `typed-array write` | 13.418 ms | 6.135 ms | 2.2x faster |
| `function calls` | 0.823 ms | 0.961 ms | ~flat (some slower) |
| `wide leaf call` | 1.832 ms | 1.784 ms | ~flat |
| every other row | — | — | within noise |

(`typed-array read` is new since preview.2: 15 rows there, 16 now.)

The corpus moved further, but its headline needs a caveat read first. Overall
the corpus means went from `mean-jitGap` 116.05 / `mean-jlGap` 9.19 to
**12.22** / **3.94** — yet that is dominated by the `opcost` family (36 of the
77 rows), and `tools/corpus/README.md` says a two-binary pair is a measurement
only if each binary's own control row is stable: *"If a binary's own control
row — `baseline` — has moved, the pair is not a measurement of anything."* It
moved here, 2.4 ms → 0.3 ms — a real ~8x gain on the `i & MASK` / `| 0` bare
loop — so the `opcost` per-row deltas are not a clean per-operation
attribution. Excluding `opcost`, the remaining 41 rows went from a JIT gap of
**34.81x to 10.29x** (≈3.4x closer to V8) and an interpreter gap of **6.31x to
4.05x**:

| Family | Workloads | JIT gap (preview.2 → now) | Interpreter gap (preview.2 → now) |
|---|---|---|---|
| arrays | 6 | 35.22x → 10.80x | 5.87x → 3.71x |
| builtins | 5 | 15.22x → 7.76x | 6.64x → 4.06x |
| calls | 6 | 24.25x → 11.03x | 5.00x → 5.25x |
| control | 5 | 26.74x → 15.41x | 5.45x → 4.52x |
| globals | 4 | 2.12x → 2.46x | 0.69x → 0.84x |
| language | 3 | 13.16x → 9.36x | 7.03x → 8.60x |
| objects | 7 | 90.32x → 9.10x | 3.24x → 2.49x |
| strings | 5 | 36.04x → 14.69x | 17.32x → 4.57x |
| opcost (see caveat) | 36 | 208.57x → 14.42x | 12.46x → 3.81x |
| **All** | **77** | **116.05x → 12.22x** | **9.19x → 3.94x** |
| **All, excluding `opcost`** | **41** | **34.81x → 10.29x** | **6.31x → 4.05x** |

Only one round was run per binary, so per-workload cross-binary rows carry the
±warm-up band the corpus README describes; the family and overall means are the
number to read. The shape: the JIT closed the most on objects, arrays, strings
and calls, the interpreter improved most on strings and `opcost`, and the
`globals` family — already at parity — is the one that did not move.

### Temporal and Intl dispatch (fixed)

A Temporal property read or method call used to cost 11-41µs against ~0.25µs
for a `Date` method. Three changes, all keyed off
`crates/runtime/src/realm.rs`:

1. The intrinsics table was keyed by `JsString` — which is UTF-16, so every
   `Intrinsics::get(name)` probe encoded a fresh UTF-16 string before it could
   hash. Keyed by `Rc<str>`, a probe borrows instead: a `PlainDate` getter
   11.2µs → 2.0µs, `withTimeZone` 41.6µs → 7.5µs.
2. `define` now also records each intrinsic's name(s) by function id (a set per
   id, because spec aliases such as `%Array.prototype.values%` /
   `%Array.prototype[Symbol.iterator]%` are one object), so a chain dispatcher
   resolves its callee once per call and its arms become string compares
   (`ResolvedNames::is`) instead of table probes: 155 probe sites across the
   temporal (`shell`, `duration`, `instant`, `mod`) and Intl (`mod` + 11
   modules) chains, plus 13 construct-side sites.
3. Both namespace fronts (`builtins/intl/mod.rs`, `builtins/temporal/mod.rs`)
   then walked their sub-dispatchers in turn, each of which resolved the
   callee's names again — thirteen times over for one `format` call. They now
   route on the `%Intl.<Name>…%` / `%Temporal.<Name>…%` prefix first
   (`component_of` plus a table of sub-dispatcher pointers) and keep the walk
   as the fallback for the names no component claims (the
   `%IntlSegmentsPrototype…%` iterators), so a routing miss costs time and
   never a verdict.

Final: getters **0.63µs** (`PlainDate.prototype.year`; `day`, `hour`,
`epochNanoseconds` and `timeZoneId` land at 0.57-0.92µs), `withTimeZone`
**2.3µs**, `Intl.DateTimeFormat.prototype.format` 5.8µs → 3.1µs. The control
row does not move (`Date.getTime` 0.26µs), and `--jitless` tracks the same
rows (0.62-0.99µs, `withTimeZone` 2.5µs), so this is the dispatch and not code
generation.
`Intl.NumberFormat` construction (~9.5µs) is locale resolution rather than
dispatch, which is why the routing leaves it alone. The first two steps are
also what cut `control/generator_loop` from 182 ms to 94 ms in the corpus above
and closed `intl402`'s zone-matrix fixture (18.7s → 4.4s).

What is left is the methods' own work — a getter still costs ~0.6µs against
the 11.2µs it started at — plus the twelve other chains (`array_buffer`,
`iterator`, `generator`, `promise`, `error`, `symbol`, `function`, `weakref`,
`disposable`, `proxy`, `reflect`, `module_source`), which keep the same probe
shape and can take the same mechanical conversion (a `let resolved = …` per
dispatcher plus the condition rewrite); their measured costs are 0.4-3µs per
call, so the win there is smaller. Twelve modules already dispatch O(1) through
the `handler_for`/`BuiltinHandler` tables registered at `Intrinsics::define`
time (`crates/runtime/src/builtins/array.rs` is the model) and need nothing.

## Repository layout

| Crate | Responsibility |
|---|---|
| `unicode` | Code-point tables, case conversion, ID_Start/ID_Continue, derived `\p{...}` tables (generated from the corpus at build time) |
| `byteblock` | The refcounted byte block behind an ArrayBuffer's `[[ArrayBufferData]]` (an `Rc<RefCell<Vec<u8>>>`; atomic words under `workers`), with the geometry box the JIT reads. A leaf crate so the wasm engine can share one block with the runtime — the prerequisite for aliasing a linear memory instead of copying it |
| `crux` | `Value`, strings, property keys, completion records, GC handles |
| `syntax` | `SourceText`, `Span`, `Token`, the full AST |
| `lexer` | Tokenizer: lexical goals, comments, literals, ASI |
| `parser` | Recursive-descent parser, cover grammar, early errors |
| `regexp` | RegExp pattern parser + backtracking matcher |
| `runtime` | Realms, environments, evaluation, modules, all built-ins (incl. Intl + Temporal), `Context` |
| `wasm` | WebAssembly engine: decode, validation, and execution (GC, exceptions, SIMD + relaxed SIMD, memory64/multi-memory, bulk memory) |
| `wasmtest` | The pinned `waspec` corpus + the wasm conformance runner (`run` for core, `jsapi` for the JS-API fixtures) |
| `jit` | Experimental Cranelift JIT backend for the interpreter's certified `Step` bytecode (CLI feature `jit`, on by default) |
| `ffi` | Shared C-ABI plumbing for the drop-in surfaces (handle tables, value/string marshaling) |
| `jsc` | Drop-in JavaScriptCore C API (`JSContextRef` family) backed by Slag; not in the default build (`cargo build -p jsc`, or alongside the CLI with `cargo build -p cli --features jsc`) |
| `v8` | Stand-in for `rusty_v8` (named `v8` at API version 152.1.0) that runs Deno and celld on Slag; not in the default build (`cargo build -p v8`, or `python3 tools/build-deno.py` / `tools/build-celld.py` to build a whole host) |
| `cli` | The `slag` binary (script runner + REPL) |
| `test262` | The pinned corpus + the sweep runner |

## Documentation

- `AGENTS.md` — the working agreement: gates, workflow, and invariants
- `ENVIRONMENT.md` — every environment variable (engine tuning, JIT diagnostics, tooling) and the CLI-flag knobs
- `PLAN.md` — the implementation plan, per-phase spec coverage, and status
- `.agents/notes/adr/` — architecture decision records (the live decisions)
- `.agents/notes/` — design notes and the live performance journal
- `.notes/` — **archived** (frozen journals, plans, and measurements; see `.notes/README.md`). The historical detail is still there, including:
  - `.notes/conformance.md` — conformance methodology, results, and triage
  - `.notes/gc-plan.md` — the GC milestone plan (arena heap + mark-sweep, cut-by-cut)
  - `.notes/barrier-uaf.md` — open: a write-barrier miss / suspected use-after-free in the promise/arguments path under `--gc-stress`
  - `.notes/intl-plan.md` — the ECMA-402 (Intl) implementation plan and cut status
  - `.notes/perf.md` — the performance journal up to 2026-12-12
  - `.notes/register-tier-plan.md` — the plan of record for closing the gap to V8 (function-object creation, then inlining and the typed value)
  - `.notes/archive/perf/` — the closed performance history (its `README.md` indexes the log and the per-arc notes)

## License

MIT OR Apache-2.0
