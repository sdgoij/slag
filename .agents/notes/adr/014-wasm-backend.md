# ADR 014 — WebAssembly is a from-scratch decoder, validator, and interpreter, with a lazy per-body Cranelift backend that is native-default and never runs on wasm32

- Date: 2026-12-12
- Status: Accepted — decoder, validator, interpreter, and Cut 11 are landed; the
  compiled path is on by default for native targets and absent on wasm32

## Context

The engine was built **interpreter-first**, because a spec-faithful core is what
every later optimisation must agree with. It follows the
spec chapters — `binary.rs` is ch. 5, `valid.rs` ch. 3, `exec.rs` ch. 4 —
and is from scratch: its only dependency is the workspace leaf `byteblock`.

The interpreter is a flat operand-stack machine (`Instr` in `instr.rs`, the
`Engine::step` loop in `exec.rs`), not host recursion: frames are heap
structures, calls push a frame, tail calls replace the top one, and depth is
bounded by `DEFAULT_DEPTH_LIMIT` (4096) so `assert_exhaustion` holds.
It is correct but slow — measured ~60–100× native per
interpretation layer — so Cut 11 is a **performance path, not a conformance
cut**: the interpreter stays the oracle and the compiler “must not change
observable behavior”. The planned cranelift pin was 0.134.3
while the crate pins `0.137.1`, and the first-reach threshold did not
land — `ensure_compiled` compiles every body execution reaches.

## Decision

**Decode and validate from scratch, execute on an interpreter that is the
equivalence oracle, and additionally lower each body to native code with
Cranelift — lazily, per body, falling back to the interpreter per body — for
native targets only.**

- **Decoder.** `binary::decode` turns bytes into `Module`; structural failures
  are `Malformed`, only unimplemented features `Unsupported` — the split the
  runner's `assert_*` verdicts rest on.
- **Validator.** `valid::validate` type-checks with the spec's operational
  algorithm — operand and control stacks (`valid.rs:1-11`) — reporting `Invalid`
  versus `Unsupported`, distinct from “cannot judge” (`valid.rs:28-37`).
- **Interpreter.** `Store`/`Instance` own the pools and explicit frames;
  `Engine::run`/`Engine::step` (`exec.rs:4516`, `4686`) are the shipped path and
  the oracle; `Store::set_compile(false)` forces it (`exec.rs:2996-3002`).
- **Compiler.** `compile::compile_body` (`compile.rs:467`) lowers one body to a
  `CompiledFunc` (64-bit-word ABI, `i32` trap code, `compile.rs:83-91`); a
  non-lowerable body returns `None`, never a wrong program (`compile.rs:1-10`).
- **Lazy, per body.** `instantiate` compiles nothing; `Store::ensure_compiled`
  (`exec.rs:3017`) compiles a body on first reach, installs it in
  `Instance.compiled`, and publishes it in `Instance.entries`. Every compiled
  call site treats a zero entry as “not compiled” (`exec.rs:856-861`).
- **Per-body fallback.** `ensure_compiled` returns `None` for an
  interpreter-forced store, a host-reachable body (`exec.rs:3036`), or a
  non-lowerable one (`compile.rs:489`); the call helper routes interpreted/host
  callees through the interpreter (`NATIVE_CALL_DEPTH` 64, `exec.rs:131`).
- **Native default, wasm32 never.** `runtime` activates `wasm/compile` from a
  `cfg(not(target_arch = "wasm32"))` table, so native embeds get it without a
  flag; `crates/wasm` defaults it off because it cannot express “native only”
  (`crates/{wasm,runtime}/Cargo.toml`). On wasm32 the combination is a
  `compile_error!` naming cranelift's `region` (no wasm32 backend), so a wasm
  embed always runs the interpreter (`lib.rs:5-8`); `Store::set_compile(false)`
  is the per-store way back.

## Consequences

Positive:

- The compiled path reproduces the corpus totals — 64,594 core checks / 0 fail
  and 1,001 JS-API tests / 0 fail — and the coverage gate
  compiles 8,264/8,264 definitions with 0 equiv divergences.
- Lazy compilation removes the eager cost: `fixtures/many-bodies.wast` (1,001
  bodies, two reached) falls 0.25 s → 0.054 s, level with the interpreter's
  0.053 s.
- The envelope is large: call-free leaf ~80×, call-per-iteration ~14×, memory
  store+load ~37×, GC aggregate ~8.9×, with register
  SIMD the narrowest margin at ~4.8×. Fallback is structural, not an allowlist:
  eligibility derives from predicates the compiler already computes, so a body
  can only decline, never miscompile.

Negative:

- Two implementations of the numeric semantics must agree: the compiler
  reproduces canonical-quiet-NaN and signed-zero `fmin`/`fmax` (`compile.rs:18-22`).
- The caller-owned scratch caps params+results, shapes, and `array.new_fixed` at
  `SCRATCH_SLOTS` = 256 u64 words; oversized bodies stay interpreted
  (`compile.rs:150-154`).
- A body whose callee graph can reach a token'd host import can never compile,
  and compiled entries are never invalidated.
- Direct compiled-to-compiled calls add an unaccounted native frame, so only a
  call-free callee may be reached that way.

## Alternatives considered

| Alternative | Why not |
|-------------|---------|
| Reuse `crates/jit` for wasm | It is bound to the JS `Step` VM; the wasm compiler lives in `crates/wasm` behind its own `compile` feature |
| Interpreter only, no native tier | Correct but ~60–100× native per layer, while the probes measure 8.9×–80× wins |
| Compile the whole module at instantiate | 0.25 s of compile on a 1,001-body module whose two reached bodies do not need it |
| Enable the compiled path on wasm32 | `region` has no wasm32 backend; the crate rejects it with a `compile_error!` (`lib.rs:5-8`) |
| Allow direct calls to call-bearing callees | Adds native frames without depth accounting; the corpus caught it as a stack overflow |
| A work/hit compile threshold (Cut 69 analogue) | Proposed but not landed; lazy first-reach is current policy |

## References

- `crates/wasm/src/{binary,valid,exec,compile}.rs` — `decode`/`Error`,
  `validate`/`Error`, `Store`/`Instance`/`ensure_compiled`/`wasm_call_helper`,
  `compile_body`/`CompiledFunc`/`run_compiled`; `crates/runtime/Cargo.toml` —
  the native target table; `crates/wasmtest/src/main.rs` — `equiv`.
