# ADR 003 — Every live GC value is reachable from a precise root, and the conservative native-stack scan is gone

- Date: 2026-12-12
- Status: Accepted

## Context

The collector reached a value only when a native-stack word happened to name its
box. That conservative scan was the constraint behind most of the rest of the
design:

- the arena walk stayed address-sorted (`Heap::order`) only so the scan could
  binary-search it, and a stale stack word pinned its old target, so retention was
  over-approximated and `--gc-verify` had to tolerate imprecision;
- `StressSuppress` / `is_compiling` existed because a compile holds unrooted
  handles in Rust locals the scan cannot see;
- incremental marking was **unsound** — the stack changes between slices, so a
  value can land on it after the roots were scanned;
- moving collections were impossible, because `Gc<T>` is a raw pointer and the
  scan only knows addresses.

The note concludes that precise roots are the prerequisite for the incremental,
non-moving collector, not an optimization.

## Decision

Precise roots are the only mode; every collection is seeded from `pinned_roots`
alone and the conservative scan is deleted.

Root forms, all in `crates/crux/src/heap.rs`:

- `RootScope` — a thread-local `GcAny` slot stack (`ROOT_SCOPE_SLOTS`).
  `root_value`/`root_box`/`root_slice` root a `Value`, a handle, or a slice;
  `Drop` truncates to the recorded depth and `trace_root_scopes` feeds the slots.
- The throw-root table — `root_throw_value`/`unroot_throw_value`, plus the
  refcounted `root_keep_alive`/`unroot_keep_alive` for a non-LIFO lifetime;
  `JsError` registers its value so a throw survives allocating frames.
- Pins and registered `RootSource` tables.

`pinned_roots` is the one seed: the caller's roots plus `PINNED`, `ROOT_SOURCES`,
`ROOT_SCOPE_SLOTS`, and `THROW_ROOTS`. Every `Heap::collect*` entry, including
the incremental and compacting variants, goes through it.

What was removed: `Heap::stack_bounds` (all four platform variants),
`scan_stack`/`scan_stack_young`, `collect_with_stack`,
`collect_minor_with_stack`, the `young_table` scratch, and the per-heap
`PRECISE_ROOTS` flag. The root APIs are unconditional, and `set_precise_roots`
is a no-op kept only so `--precise-roots` and the harness keep their command
lines. `scan_regions` stays: it reads registered memory regions (a queued job's
captured locals), not the native stack.

`StressSuppress` is deleted; its windows now root buffers explicitly, and
`is_compiling()` is only the compile-time guard for the `steps` literal buffer.

Soundness rule: a `Value`, `Gc<T>`, or `Handle<T>` local may not outlive an
allocation or safe point unless in a `RootScope`, a registered root source, a
pin, or the throw-root table. `Handle<T>` stays the cross-call form and `Value`
stays `Copy`, so a builtin registers once per scope, not per value.

`verify_barrier` (A2) asserts that no reachable old box holds a young child the
barrier never recorded; it judges only containers reachable from the precise
roots, so dead garbage is not a false positive. `--gc-stress` (collect on every
allocation and a minor at every safe point) is the net for an unrooted local.

## Consequences

Positive:

- Retention is exact: nothing is kept alive by a stale or ambiguous stack word.
- Incremental marking is sound — roots are exact, so no stack snapshot is needed
  and there is no floating garbage from stale words.
- The reasons for the address-sorted arena walk and the JIT collection gate are
  gone, which is what lets the collector be restructured.
- The scan-disabled run passes every fixture in all four areas (built-ins 23,821,
  language 23,726, annexB 1,086, intl402 3,365; each 0 fail / 0 crash / 0 hang),
  and `cargo test --workspace`, `clippy -D warnings`, `fmt --check` are clean.
- Tests that need a value to be *unreachable* now just drop its root; the old
  `scrub_stack` / retry workarounds are obsolete.

Negative:

- Every runtime local held across an allocation must be rooted by hand; a missed
  root is a silent use-after-free when the box is swept and its slot reused. The
  fix is a call-site root, not a collector change, so the audit is a long tail.
- `StressSuppress` could not simply be deleted: a bulk removal of the ~57 windows
  took `built-ins` from 0 to ~700 failures under `--gc-stress`, so each window
  had to become an explicit root.
- No moving young generation: `Handle<T>` is still a raw box pointer, and a move
  would stale every Rust local.

## Alternatives considered

| Alternative | Why not |
|-------------|---------|
| Keep the conservative native-stack scan | Over-approximates retention with stale stack words and makes incremental marking unsound |
| Keep the scan as a fallback "just in case" | It hides exactly the bugs the audit exists to find, and it is the reason incremental marking is unsound |
| Register each `Value` individually | `Value` must stay `Copy` for slot and stack traffic; a scope registers one record per scope, not per value |
| Take a stack snapshot per incremental slice | Unnecessary once roots are exact |
| Start with a moving young generation | `Gc<T>` is a raw pointer and every Rust local would go stale; it needs indirect handles first |

## References

- `../../../.notes/gc-redesign.md` — `## Why the present design cannot be tuned
  into a good one`, `## Target`, `## Root model`, `## Migration`, `## Invariants
  and guards`, `## Do not`, and `## Status (stages A-D landed)` (the "Stage B
  lands" and "Stage B completes" entries).
- `crates/crux/src/heap.rs` — `RootScope`, `pinned_roots`, `trace_root_scopes`,
  `root_throw_value`/`root_keep_alive`, `set_precise_roots`, `verify_barrier`.
- `.agents/skills/slag-gc-rooting/SKILL.md` — the local-buffer rooting trap and
  the `--gc-stress` diagnosis.
