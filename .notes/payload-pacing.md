# Pacing minors on off-arena payload growth (2026-12-07)

## The gap

The collection triggers pace on arena bytes (`Heap::allocated_bytes`, the live
box footprint) and box count. A dense array's element buffer is a
`Vec<Value>` on the Rust heap, not in the arena, so it is invisible to both.
A loop that allocates and discards large element buffers keeps its box count
below the nursery (32k) and its arena bytes below `NURSERY_BYTES` (16 MiB), so
**no trigger fires** and the dead buffers accumulate until the script ends.

Measured on a synthetic (2 000 iterations x 100 000-element arrays, each
discarded): **peak 1.6 GB, all of it dead**. With the fix, **194 MB**. Time
unchanged (~13.5 s); the work dominates, not the collection.

## The mechanism

- `crates/crux/src/object.rs` — `ArraySlots` maintains an O(1) account of its
  element buffer: add `capacity * size_of::<Value>()` in `new`, adjust on a
  capacity change in `sync`/`refresh` (`account_capacity`), subtract the
  accounted capacity in `Drop`. Capacity changes only on a `Vec` grow
  (geometric, rare), so the hot path is a compare, not an atomic. Every element
  mutation goes through `elements_mut()` (whose guard `Drop` calls `refresh`),
  so growth is always seen.
- `crates/crux/src/heap.rs` — a **thread-local** `OFF_HEAP_PAYLOAD: Cell<usize>`
  (`note_off_heap_payload` / `off_heap_payload`). Thread-local, not per-heap,
  on purpose: a payload's `Drop` runs during a sweep with `&mut Heap` borrowed
  and `with_state` asserting against it, so the account must not go through the
  heap state. Balanced add/subtract; saturating so drift cannot wrap.
- `LAST_MINOR_PAYLOAD` (per-heap) snapshots the account at each collection; the
  agent's minor trigger fires when `off_heap_payload() - last_minor_payload()`
  exceeds `NURSERY_BYTES * minor_growth`. Pacing on the **delta** means a large
  but stable live payload does not re-arm a minor every check, and
  `minor_growth` backs off (up to 8x) after an empty minor exactly as the
  arena-byte trigger does.

## Why a minor, not a major

The accumulating buffers are **young** garbage. A minor collects them cheaply
(young + roots) and their `Drop` releases the buffers back to the account; a
major would walk the whole live set to reclaim the same thing. The major byte
trigger is left unchanged.

## Seam and validation

`SLAG_PAYLOAD_PACING=0` disables it (same-binary A/B; see `ENVIRONMENT.md`).
Interleaved min-of-3 on richards / deltablue / splay / earley-boyer /
navier-stokes under both settings: all deltas within noise (navier reports
`collections=0` either way, so the seam cannot move it). Corpus **83/83
identical** to the pristine pre-change binary, to `SLAG_OPT=0`, and to the seam
off. `cargo test --workspace` green; `array_element_buffers_are_accounted_and
_reclaimed_on_sweep` pins the account and its release.

## Scope / still open

The account covers **dense array element buffers only** — the dominant large
off-arena payload after the string-slice fix. Spilled property vectors and live
string buffers are still unaccounted (string buffers are bounded now; a
`Sliced` over a `Flat` parent shares the parent's `Arc` and owns nothing). A
future extension follows the same shape: hook the container's capacity change
into `note_off_heap_payload`.
