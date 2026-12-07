# Inline capture-context read (Cut: `SLAG_CTX_WALK`)

## What changed

A compiled depth-0 capture-context read (`base`/`k` in a closure body) used to
consult a **single-entry resolved-run cache** on the `Vm` (`ctx_run` /
`lex_run`), and take the `load_context` helper whenever the live environment
did not match the cached key. On a polymorphic closure site — 64 closures
alternating, `fns[i & 63](i)` — the one entry thrashed, so *every* read paid the
helper.

The read now walks the live environment record in machine code instead
(`emit_context_slot_read` in `compiler.rs`, `emit_context_read` in
`opt_lower.rs`):

1. Load `body_context` (or `lexical_env` for a per-iteration read), a
   `Gc<EnvRecord>` **box** pointer.
2. Add `env_record_offset()` (the `GcBox` header) and read the tag byte;
   decline unless it is `Declarative`.
3. Add `env_declarative_payload_offset()`, read the record's `slots` cursor and
   new `run_len` cell; bounds-check the slot.
4. One indexed load; decline on the TDZ sentinel.

Every decline takes the helper, so a record the walk cannot model (non-
declarative, materialized to `bindings`, out of bounds, TDZ) is a slow read,
never a wrong one.

## Layout plumbing it relies on

- `EnvRecord` is `#[repr(C, u8)]` with explicit discriminants: tag at offset 0,
  shared payload offset. Without `repr(C)` the tag is not at a fixed offset
  (a first attempt with `#[repr(u8)]` read the wrong byte and the walk declined
  every read).
- `DeclarativeEnv` gained `run_len: Cell<u32>`, kept in sync with `slots` (set
  in `new_fixed_environment` / `new_per_iteration_environment`, zeroed in
  `materialize_shared`) so the bounds check is one fixed-offset load rather than
  a walk into the shared `EnvNames` table.
- `crux::heap::gc_payload_offset::<T>()` exposes the `GcBox` → payload offset;
  the walk had to add it (a `Gc<T>` stores the box pointer, not `&*gc`).
- `env_layout_is_inline_readable()` validates the assumptions once and gates the
  seam, so a future layout change falls back to the helper.

## Measured effect (same-binary seam, the only reliable instrument here)

`SLAG_CTX_WALK=1` vs `=0` on one binary, warm corpus runner:

- `calls/closure_capture`: ~6% (24.3-25.3 ms vs 26.4-26.6 ms).
- corpus total: ~2-3%.

Cross-binary comparison is **not** usable for this delta — a fresh build vs the
cached HEAD build swung most rows 10-30% (native layout), including rows the
walk cannot reach.

## The finding that matters more

The context-read helper is only **~1.5 ns** (`closure_capture` drops ~1.5 ms
when 1M depth-0 helper calls are removed). It is **not** the bottleneck. The
`calls/closure_capture` row still costs ~24 ns/iteration (node: ~1.8 ns) with
**zero** call helpers per iteration — the cost is the closure-call machinery and
per-call frame/environment setup in the compiled code, not the captured-variable
reads. An earlier "the 1-closure probe is 13 ms faster, so the helper is 13 ns"
inference was a probe-attribution error (it compared 1 closure vs 64, folding in
megamorphic call dispatch). The next lever is the call lane, profiled from the
`%jit_opt_body` loop disassembly, not the context read.
