# ADR 017 — The executing engine takes the standard library plus a small audited set of leaf crates, and every heavier dependency is an opt-in feature a host requests, gated by `deny.toml`

- Date: 2026-12-12
- Status: Accepted — the base surface and each exception are encoded in the manifests, and `deny.toml` gates the graph in CI

## Context

The engine ships as a redistributable binary and a published workspace and must
compile to `wasm32` (`deny.toml`; `README.md`). A default dependency costs every
embedder and target, and a copyleft or unvetted transitive in a patch release
would change what can be released. `PLAN.md` §4.10 allows a short, sanctioned
core-correctness set in the base (`num-bigint`, `num-traits`, `ryu`, `half` for
numbers; the `unicode-*` set for text), keeps `unicode` the only crate that may
pull Unicode data crates, and says "all deps are optional except the core
correctness ones." The README states the rule as its **Portable** highlight:
"no third-party runtime dependencies beyond the Rust standard library … with
opt-in exceptions."

## Decision

**The crates that execute JavaScript sit on the standard library plus only an
audited set of leaf crates; every heavier or portability-relevant dependency is
an opt-in cargo feature a host requests or a separate workspace member built on
request, and `deny.toml` checks the resulting graph.**

Base (always on): `crux` takes the §4.10 numeric leaves (`num-bigint 0.4`,
`num-traits 0.2`, `ryu 1`, `half 2`) plus `libc 0.2`; `unicode` takes
`unicode-id`, `unicode-normalization 0.1.25`, `unicode-properties`,
`unicode-script`; `byteblock` has none (`crates/{crux,unicode,byteblock}/Cargo.toml`).
`runtime` scopes `libc` to `[target.'cfg(unix)'.dependencies]`.

Exceptions (opt-in):

- **JIT — Cranelift + `region`.** `crates/jit` takes `cranelift-codegen`,
  `cranelift-control`, `cranelift-frontend`, `cranelift-native` (all pinned
  `=0.137.1`), `region 4`, `target-lexicon 0.13` (`crates/jit/Cargo.toml`). The
  `jit` feature gates it: on by default in the CLI (`crates/cli/Cargo.toml`,
  `default = ["jit", "wasm"]`), off by default in the embed crate
  (`crates/slag/Cargo.toml`, `jit = ["dep:jit"]`), and an unconditional
  dependency of `crates/v8`, whose boundary has no interpreted mode
  (`crates/v8/Cargo.toml`). `region` has no `wasm32` backend, so a `wasm32`
  embed is interpreter-only (ADR 014).
- **raylib / raygui — the `rl` host module.** `crates/runtime` takes an
  optional `raylib-sys 6.0.0` and exposes `raylib = ["dep:raylib-sys"]`,
  `raygui = ["raylib", "raylib-sys/raygui"]`, `gpu-skinning`
  (`crates/runtime/Cargo.toml`; `crates/runtime/src/raylib.rs`), passed through
  by `crates/slag` and `crates/cli`. Off because it compiles raylib (bindgen +
  cmake) and needs a display.
- **`jsc` — drop-in JavaScriptCore C API.** Separate member, absent from
  `default-members` (`Cargo.toml`); build-dep `cc = "1"`; `cargo build -p jsc`
  or `jsc = ["dep:jsc"]` on the CLI (`crates/{jsc,cli}/Cargo.toml`).
- **`v8` — the `rusty_v8` stand-in.** Separate member, `publish = false`,
  absent from `default-members`; takes `jit`, `bitflags 2`, `serde_json 1`,
  `slag` (`crates/v8/Cargo.toml`); `cargo build -p v8` on request.
- **`quickjs` — the QuickJS / `rquickjs` facade.** Separate member absent from
  `default-members`, `default = []`, mutually exclusive `ng`/`bellard`, `cc = "1"`
  build-dep (`crates/quickjs/Cargo.toml`).

Enforcement: `deny.toml` sets `[graph] all-features = true` over three native
targets plus `wasm32-unknown-unknown`; a permissive-licence allowlist (MIT,
Apache-2.0, Apache-2.0 WITH LLVM-exception, BSD-2/3-Clause, ISC, Zlib,
Unicode-3.0, BSL-1.0, Unlicense) with `private = { ignore = true }`;
`yanked = "deny"`, `unmaintained = "workspace"`, unknown registry/git denied;
and two skips (`shlex =1.3.0` via `raylib-sys`, `hashbrown =0.16.1` via `gimli`).

## Consequences

Positive:

- The base engine builds on any std target, including the `wasm32` demo, and the
  only native-only path (`region`) fails at compile time off native (ADR 014).
- An embedder pays only for what it opts into: `slag`'s `jit` is off by default
  and `raylib` does not exist unless asked for.
- One file (`deny.toml`) rules licences, sources, advisories, and duplicate
  versions for the whole graph, the exception graphs included via
  `all-features`; `unicode` alone may pull Unicode data crates.

Negative:

- The exceptions still enter the graph under `all-features`; a licence mismatch
  only an exception triggers is caught only when CI builds that graph.
- The `=0.137.1` Cranelift pin forces `multiple-versions = "warn"` and the
  `hashbrown 0.16.1` skip; `raylib-sys` forces the `shlex 1.3.0` skip.
- The `jsc`, `v8`, and `quickjs` members sit outside `default-members`, so a
  plain `cargo build` never compiles them and they can rot between builds.
- The README's "standard library" shorthand understates the base; `PLAN.md`
  §4.10 defines the sanctioned set, and `libc` sits outside it as a platform shim.

## Alternatives considered

| Alternative | Why not |
|-------------|---------|
| Always link Cranelift | Pays the JIT dependency tree for every embed, including ones that never JIT; `jit` is off in `slag` for exactly this |
| Ship `raylib` in the base engine | Compiles a C library (bindgen + cmake) and needs a display; `rl` is a host module, not core |
| Keep `jsc`/`v8`/`quickjs` in `default-members` | Compatibility artifacts; building them by default grows every `cargo build` (`Cargo.toml` excludes them) |
| Vet dependencies by hand per PR | Drifts; `deny.toml` checks the real graphs (`all-features`, four targets) and denies unknown sources |
| Allow any permissive crate ad hoc | A copyleft or unvetted transitive in a patch release changes what can be released; the licence allowlist is the gate |

## References

- `PLAN.md` §4.10 — the sanctioned core crates and "all deps optional except
  the core correctness ones".
- `deny.toml` — licences, advisories, sources, duplicate-version policy.
- `README.md` — the "Portable" highlight; `Cargo.toml` — `default-members`
  excluding `jsc`, `v8`, `quickjs`.
- `crates/{jit,runtime,slag,cli}/Cargo.toml` — feature tables gating the
  exceptions; `crates/{jsc,v8,quickjs}/Cargo.toml` — on-request members.
- `../../../.notes/quickjs-facade.md`, `../../../.notes/embedding.md` — facade
  arguments (`embedding.md` §9 is cited by `crates/v8/Cargo.toml`).
- ADR 014 — the native-only Cranelift path and the `wasm32` `compile_error!`.
