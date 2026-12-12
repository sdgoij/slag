# ADR 015 — Drop-in facades (JSC C API, `v8` bridge, QuickJS skins) ride on Slag behind a shared `ffi` layer and build only on request

- Date: 2026-12-12
- Status: Accepted — `crates/jsc` and the Rust/C++ `v8` faces are landed and
  exercised by their compat suites; the QuickJS Rust facade and both C skins are
  landed, with its certification matrix partly open

## Context

A host written against a specific engine's API cannot change engines without a
rewrite: Blink includes `v8.h`, Deno and celld depend on the crate `v8`, and
QuickJS hosts include `quickjs.h`. The engine's own embedding API (`crates/slag`)
is the long-term product, so these surfaces are compatibility artifacts, not a
second embedding product (`.notes/quickjs-facade.md` §intro). Two consumers make
the `v8` face load-bearing: Deno pins it through `deno_v8`, and celld requires
`v8 = "152.1"`, so the bridge's version must admit that requirement to be
selected (`README.md` §"The `v8` crate, Deno and Celld").

The archived plan is stale on status: `.notes/chromium-facade.md` still says
"research and design. No code in this repository implements any of it" (line 8),
yet `crates/jsc` and `crates/v8/cpp` now exist and run their samples.

## Decision

Ship four compatibility faces over one engine, plus shared C plumbing, kept out
of the default build:

- **JavaScriptCore C API** — `crates/jsc` exports the `JSContextRef` family
  (`include/JavaScriptCore/*.h`; `src/{context,object,value,string,class,refs}.rs`)
  and is `crate-type = ["lib", "staticlib", "cdylib"]`. Opaque refs are encoded
  ids: objects use the object's own stable id, primitives and strings are ids
  into strongly owned thread-local tables (`crates/jsc/src/lib.rs`).
- **Rust `v8` bridge** — `crates/v8` is `name = "v8"`, `version = "152.1.0"`,
  `publish = false` (`Cargo.toml`). It is a pure-Rust `v8::` surface that calls
  the engine directly — no `binding.cc`, no `bindgen` (`lib.rs`); it takes
  `runtime` with `workers`, the `jit` crate, and `slag` with `wasm`, because V8
  has no interpreted mode.
- **C++ `v8.h` facade** — `crates/v8/cpp` is Route A's A0/A1 over `crates/slagc`
  (a `staticlib`): the vendored `hello-world.cc` and `shell.cc` compile and run
  and handles are indirect slots (`crates/v8/cpp/README.md`).
- **QuickJS** — `crates/quickjs` is an `rquickjs`-shaped Rust facade plus a C
  skin under `src/c/`, selected by the mutually exclusive, non-default `ng` and
  `bellard` features over vendored headers; enabling both trips a
  `compile_error!` (`Cargo.toml`, `src/lib.rs`).

**Shared plumbing — `crates/ffi`.** The JSC and QuickJS C surfaces share panic
containment (`guard`: catch, poison the thread, return `R::default()`), strong
handle tables (`tables`), value/string marshaling (`marshal`), and pending-
exception conversion (`exception`) (`crates/ffi/src/lib.rs`). `ffi` is an
ordinary member and is in `default-members`.

**Built on request.** `jsc`, `v8`, and `quickjs` are workspace members but sit
outside `default-members`, so a bare `cargo build`/`test` skips them
(`Cargo.toml:30-53`). Build with `cargo build -p jsc` (or `-p cli --features
jsc`), `-p v8`, or `-p quickjs --features ng|bellard`. The hosts build through
`tools/build-deno.py` and `tools/build-celld.py`, each redirecting crates.io
`v8` to `crates/v8` with a `[patch.crates-io]` passed via `--config`.

## Consequences

Positive:

- A host compiles unchanged against the headers or crate it already targets,
  while `crates/slag` stays the documented embedding API.
- The C faces share one `ffi` core, and a panic at the boundary poisons the
  thread's isolate instead of unwinding across `extern "C"`.
- Keeping the faces out of `default-members` leaves the default build and test
  sweep untouched.

Negative:

- `v8` must track the `rusty_v8` API at a pinned version (`152.1.0`); a host
  version bump is a porting commit, not a routine update
  (`.notes/chromium-facade.md` §4).
- The JSC facade diverges where the engine does: one context per isolate
  (`JSContextGroupCreate` is accepted but groups share no heap), typed-array
  APIs are documented as compile-time absent, and `finalize` runs on the last
  strong drop so cyclic graphs never finalize (`crates/jsc/src/lib.rs`).
- QuickJS has no bytecode wire compatibility and no `quickjs-libc`; `ng` and
  `bellard` cannot be linked into one process (`.notes/quickjs-facade.md` §1,
  §3).
- `ffi::guard`'s plausible-default is safe for a scripting host but a browser
  must not accept it silently (`.notes/chromium-facade.md` §5); the C++ facade
  goes through `slagc`, not `ffi`.

## Alternatives considered

| Alternative | Why not |
|-------------|---------|
| Make every host adopt `crates/slag` directly | That is a rewrite of existing hosts; the facades exist to avoid it (`crates/v8/lib.rs` sunset note) |
| A flat opaque-id C ABI for the `v8` bridge | It gives up Blink's handle-heavy code shape; the C++ facade keeps indirect slots instead (`.notes/chromium-facade.md` §3) |
| One generic C bridge for JSC and QuickJS | Their ABIs differ (JSC encoded ids vs QuickJS's 16-byte `JSValue`, and `ng` vs `bellard` signatures); the shared part is `ffi`, not the surface |
| Build the faces by default | Adds compile cost and a host-specific dependency to every `cargo build` (`Cargo.toml:30-53`) |
| Publish `crates/v8` as a crates.io replacement | It is a `[patch.crates-io]` stand-in, `publish = false` (`Cargo.toml`) |

## References

- `../../../.notes/chromium-facade.md` — Route A, the measured `v8.h` surface,
  indirect handles (§3), the flat ABI (§5), and the two-heap contract (§6).
- `../../../.notes/quickjs-facade.md` — locked decisions (§1), the `ng`/`bellard`
  split (§3), and the progress log (§15).
- `README.md` §"The `v8` crate, Deno and Celld" — the `152.1.0` version, the two
  hosts, and the smoke/surface harnesses.
- `Cargo.toml:30-53` — the `default-members` exclusion of the three facades.
- `crates/ffi/src/{lib,guard,tables,marshal,exception}.rs` — shared plumbing.
- `crates/jsc/src/lib.rs`, `crates/jsc/include/JavaScriptCore/` — the JSC surface.
- `crates/v8/lib.rs`, `crates/v8/Cargo.toml`, `crates/v8/cpp/README.md` — the
  Rust bridge and its C++ face; `crates/slagc/Cargo.toml` — the `staticlib`.
- `crates/quickjs/src/lib.rs`, `src/c/`, `Cargo.toml` — the QuickJS facade.
- `tools/build-deno.py`, `tools/build-celld.py` — the `[patch.crates-io]` hosts.
