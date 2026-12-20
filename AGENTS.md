# Working in Slag

Slag is a from-scratch, spec-faithful JavaScript engine in Rust (ECMAScript®
2027) with a per-step interpreter, a register/certified lane, a Cranelift JIT,
WebAssembly, embedder APIs, and drop-in JavaScriptCore/QuickJS facades.
`README.md` describes the engine and its user-facing surface; `ENVIRONMENT.md`
lists environment variables and diagnostic switches; `Cargo.toml` lists the
workspace members.

## Layout and toolchain

- Rust 1.98.0, edition 2024, pinned in `rust-toolchain.toml`.
- `crates/` holds the workspace crates. `fuzz/` is its own workspace, so root
  `--all`/`--workspace` flags never reach it. `jsc`, `v8`, and `xtask` are
  workspace members outside `default-members`.
- The runtime is std-only with opt-in features (`jit`, wasm, the C facades).
- Accepted architecture decisions live in `.agents/notes/adr/`; read the
  relevant ADR before changing that subsystem.

## Development loop

- Work one crate at a time: `cargo check --locked -p <crate>` and
  `cargo test --locked -p <crate> --lib <filter>`. Keep the loop short; run the
  full gates before calling a change done.
- Gates live in the `Justfile`; `.github/workflows/ci.yml` is the source of
  truth when they disagree:
  - `just fmt-check`
  - `just clippy`
  - `just deny`
  - `just test` (workspace, `jsc` included)
  - `just test-wasm-free`
  - `just test-quickjs`
  - `just sweep language|built-ins|annexB|intl402`
  - `just gc-stress`
  - `just wasm-sweep`
  - `just corpus`
- Do not claim a gate passed unless it was run in this session and observed.
- The pre-commit hook runs the lint gate (`just setup` points
  `core.hooksPath` at `.githooks`). Do not bypass a failing hook.

## Test rules

- Every bug fix and new public behavior, `Step`, builtin, command, or error code
  gets a test. Prove the test fails without the change.
- Every new `Step`, builtin, or syntax form reaches every tier and conformance
  area it touches. The interpreter is the oracle.
- No sleeps, no network, no shared test state, no retries to hide flakiness.
  Subprocesses get a timeout.
- Never re-baseline a golden to make a failure pass. Expected values come from
  the spec, the corpus, or a hand-computed example. Digest/golden pins (unicode
  tables, corpus manifest, bytecode/trace goldens) are compatibility
  boundaries; moving one is an explicit decision.
- Fixtures live next to the test under `crates/<crate>/fixtures/<case>/`.
- No `TODO`, `todo!()`, `unimplemented!()`, or placeholder success in `main`.
  No test-only branches in production logic.
- Sweeps: never set a test262 timeout above 15 seconds. Use `--timeout 15
  --recheck-timeout 15`; a hang under the deadline is a result, not a reason to
  raise the deadline.

## Invariants

- The spec target is the pinned `ecma262` submodule's `spec.html`. Keep spec
  operation names, ordering, and edge cases so bugs diff against the spec.
- `unsafe` is confined to the GC heap (`crux`), the stack probe, the JIT and
  wasm compiler glue, and the C-ABI crates (`ffi`, `jsc`, `quickjs`, `v8`). A
  new `unsafe` block states the invariants it relies on.
- Three execution tiers share one front end: the per-step interpreter (oracle),
  the register/certified lane, and the Cranelift JIT (`jit` feature, default in
  the CLI; `--jitless` disables it). A new `Step` or lowering reaches every tier
  that compiles it or is declined explicitly. Compiled code must reproduce the
  interpreter on the corpus.
- Wasm: the Cranelift backend is on by default for native targets, compiles
  lazily per body, and falls back to the interpreter per body as the equivalence
  oracle. A wasm32 embed always interprets.
- `release` uses `lto = "thin"` and `codegen-units = 1`. A/B two builds with
  the same profile and verify the baseline and candidate binaries differ.
  `profile.iter` exists for fast iteration when both sides use it; never compare
  across profiles.
- Tracked text is LF in the index and working tree (`.gitattributes`).

## Rust guidelines

- Prioritize correctness and clarity. Speed is secondary unless the task is a
  performance change.
- Comments explain *why*, not what. No decorative separators, banners, or
  repeated-symbol dividers in any comment style. Do not remove an existing
  comment unless the code it describes is gone or the comment is wrong.
- Prefer editing an existing file unless the change is a new logical component.
- Avoid `unwrap()` and indexing panics; propagate with `?`, use `try_borrow`, and
  check bounds. Never silently discard a fallible result with `let _ =`.
- Prefer `x.clamp(min, max)` over `x.max(min).min(max)`.
- Run clippy after every change and resolve every warning:
  `cargo clippy --locked --workspace --all-targets -- -D warnings` (or
  `just clippy`).

## Performance work

- Price a change with deterministic counters (`perf stat -e
  instructions,cycles`) on the benchmark host, interleaving baseline and
  candidate rounds; report pair wins, not just a median. Verify the two binaries
  have different hashes.
- Every number must come from a command run in this session. Same binary,
  same profile, same host, same order for both sides.
- A structural change may accept a short-term regression; judge it against its
  own mechanism (allocation share, trace cost, compile share), not a single
  wall-clock reading.

## Commits

- Imperative subject with a type prefix (`feat:`, `fix:`, `perf:`, `test:`,
  `docs:`, `refactor:`, `chore:`), under about 50 characters, no trailing
  period. Separate the subject from the body with a blank line; explain what
  and why in the body, or omit it when the subject is enough.
- One commit per change, documentation included.
- Never commit `target/`, `target/build-cache`, generated `docs/slag.wasm`,
  downloaded corpora, `fuzz/artifacts/`, or secrets. Keep the tree clean.
