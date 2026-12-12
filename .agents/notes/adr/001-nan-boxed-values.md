# ADR 001 — A JavaScript value is one NaN-boxed machine word

- Date: 2026-12-12
- Status: Accepted; the `Rc` handle was superseded by the arena `Gc<T>` in ADR 004

## Context

The first `Value` was a Rust enum — `Undefined | Null | Boolean(bool) |
Number(f64) | BigInt | String | Symbol | Object | Function` — about 16 bytes
with the `Rc` handle variants. Every array element, argument, environment slot,
and VM-stack entry paid that width, and every type test was an enum match. The
performance milestone had to shrink the value and make dispatch a single compare
before the GC work could replace `Rc` with an arena heap.

## Decision

A value is a single `u64`, NaN-boxed, in `crates/crux/src/value.rs`.

- A value is *tagged* when its top 16 bits are `0x7FF8` (a quiet NaN with bits
  50-48 zero). The tag is bits 47-44; the payload is bits 43-0, holding the `Rc`
  pointer shifted right 4 (the allocation is 16-byte aligned, so this recovers a
  48-bit address space).
- Every other bit pattern is a double, stored exactly. Signaling NaNs and quiet
  NaNs with bits 50-48 non-zero survive as-is. A quiet NaN whose top 16 bits are
  exactly `0x7FF8` collides with the tag region and is canonicalized on box to
  `CANON_NAN` (`0x7FF9_0000_0000_0000`); JavaScript cannot observe a NaN payload,
  so this is unobservable.
- Tags are `0x0` undefined, `0x1` null, `0x2` false, `0x3` true, `0x4` BigInt,
  `0x5` String, `0x6` Symbol, `0x7` Object, `0x8` Function; `0x9`-`0xF` reserved.
- At this milestone `Handle<T>` was `Rc<T>`, so the box was **not** `Copy`:
  `Clone` reconstructed the `Rc` (`Rc::from_raw` → clone → forget) and `Drop`
  reconstructed and dropped, keeping refcounts exact. The GC milestone later
  replaced `Rc<T>` with `Gc<T>` — a `Copy`, non-owning raw box pointer — so
  `Value` is `Copy` today (ADR 004); the refcount detail here is historical.
- Every tag accessor rejects doubles first. A double's bits 47-44 can collide
  with a heap tag (`65.0` reads as the BigInt tag), and an unguarded accessor
  would reconstruct an `Rc` from the double's low bits.
- The layout is **frozen**: `TAG_MASK`, `TAG_PREFIX`, `PAYLOAD_MASK`, and
  `CANON_NAN` are public constants the JIT reads for its inline tag checks and
  its TypedArray float read.

## Consequences

Positive:

- A value is one machine word; arrays, arguments, and VM stacks halve in width.
- Tag dispatch is one compare, and the JIT can inline it from the frozen
  constants.
- The arithmetic fast paths became direct-double operations; the milestone gate
  (arithmetic ≥ 2x) closed at 2.2x once the shapes work landed.

Negative:

- At the milestone the box was not `Copy`: a move was cheap, but a `Clone`/`Drop`
  rebuilt the `Rc` with an `unsafe` manual refcount. The GC milestone's `Gc<T>`
  (ADR 004) removed that cost and made `Value` `Copy`.
- The NaN canonicalization is a correctness trap: every path that boxes an f64
  (including the JIT's raw-buffer TypedArray read) must apply the same rewrite,
  or a stored `f64::NAN` reads back as `Undefined`.
- `match`/`if let`/`matches!` sites had to move to `kind()` and the `as_*`
  accessors across the workspace.

## Alternatives considered

| Alternative | Why not |
|-------------|---------|
| Keep the enum (~16 bytes) | Every element and stack slot pays double width; dispatch stays a multi-arm match |
| Box the enum to shrink the slot | Every access is an indirection and an allocation for the immediate types |
| Pointer tagging that loses the f64 range | A JavaScript number is an IEEE double; the tag must live in an unobservable NaN payload |

## References

- `crates/crux/src/value.rs` — the layout, the frozen constants, the accessors.
- [ADR 004](004-arena-heap.md) — the arena `Gc<T>` that replaced `Rc<T>`.
- `../../../.notes/archive/perf/perf.md` §"NaN-boxed `Value` milestone (done)" —
  the migration record and the benchmark gate.
- `../../../.notes/archive/perf/perf.md` §"NaN-boxed values" — the design as it
  was proposed.
