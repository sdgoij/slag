---
name: slag-object-layout
description: Load when working on Slag's `JsObject` memory footprint, its field layout, or the GC arena's size classes — e.g. considering shrinking or boxing a field for speed or memory, or reading `mem::size_of::<JsObject>()`. Documents the arena's 16-byte granularity and free-list slot reuse, why shrinking a field is speed-neutral unless it removes real hot-path writes (`INLINE_FIELDS` 16 -> 8 paid; boxing `property_index` did not), the `Property` read-density caveat, and how to measure a layout change without fooling yourself.
---

# JsObject layout and the arena size classes

The `JsObject` payload and the allocator that holds it. This is the trap that
costs real measurement time whenever "shrink the struct" is proposed as a perf
lever.

Locations: `crates/crux/src/object.rs` (the `JsObject` fields, `SmallProps`,
`Property`, `ArraySlots`), `crates/crux/src/heap.rs` (`Gc::new` /
`Gc::new_in_place`, `round_up`, `ARENA_GRANULARITY`, `FREE_CLASSES`, the
free list and the chunked bump arena).

## 1. The footprint is a rounded size class, not a byte count

`Gc::new`/`new_in_place` round `size_of::<GcBox<T>>()` up to
`ARENA_GRANULARITY` (16 B), and every box carries a 16 B `GcHeader` (4 flags +
4 rounded size + 8 vtable). The free list has one class per 16-byte rounded
size from 16 to 4096, and **a swept slot is reused by class before the bump
advances** — so in a steady-state loop an allocation is a free-list pop, not
`0.125 ns/byte` of payload.

After the 2026-12-17 class-320 slice the `JsObject` payload is **304 B**
(`mem::size_of`): `kind` 16, `id` 8, the hot `Cell`-handles, `INLINE_FIELDS` 7
(`in_fields` 56), `properties` 144 (`Props`: two inline `(PropertyKey 16,
Property 32)` entries + len + the `Vec`), plus the small tails.
`property_index`, `private_elements`, `boxed` and `internal_fields` live in a
lazily allocated `ObjectExt` (96 B payload, class 112 with header) that fresh
objects never allocate. With the 16 B `GcHeader` the box is **320 B = 5 × 64**.
A guard test pinning the payload size (currently 304) is the cheap way to notice
a layout regression.

## 2. The trap: shrinking a field is speed-neutral

A proposed field shrink only pays for **speed** if it removes *real hot-path
writes*:

- `INLINE_FIELDS` 16 -> 8 removed 64 B of `in_fields`, which is written on
  every object init → a real 2-7% on creation.
- **The arena box class should stay 64-byte aligned.** This held for `Function`
  too: after the class-320 object slice `Function` was 472 B payload → class
  496, and `promise_churn` regressed; a 16-byte pad to 488 B payload → 504 B +
  header → **512 B class (8 × 64)** fixed it (−6 to −10%) and improved the
  closure/object corpus rows, while Octane stayed neutral within noise. The
  landed sizes are `JsObject` 304 B (class 320), `Function` 488 B (class 512). The 2026-12-17
  `ObjectExt` slice first landed the object at 368 B payload / 384 B class
  (6 × 64): `private_elements`/`boxed`/`internal_fields` moved to `ObjectExt`
  (56 B) and `property_index` stayed inline; `construct_churn` -2.2%. Then the
  compact-`Property` attempt produced 352 B payload / **368 B class** and
  regressed `objects/many_objects_read` +6.3–9% in the JIT over 20 reps —
  padding either `Props` or `JsObject` back to class 384 restored baseline
  (8.34 -> 8.36/8.44 ms). The landed class-320 slice combines compact
  `Property` (32 B), `property_index` moved into `ObjectExt` (96 B payload),
  and `INLINE_FIELDS` 8->7: 304 B payload, box **320 B = 5 × 64**. Slot reuse
  still makes the class pop cheap; the win is the removed per-object
  cold-state footprint and aligned stride, not a faster init.

Do not re-open a size lever expecting speed. Clippy also rejects `Box<HashMap>`
(`box_collection`), so a memory-only box needs an explicit justification.

- Boxing a field that is hot for some allocation kind regresses that row: the
  2026-12-17 `FunctionExt` attempt moved `home_object` + `resolver` out of
  `Function` (536→504 payload) but every promise-resolving function uses
  `resolver`, so each paid an extra 64 B box and allocation (592 B total vs
  560) — VM `builtins/promise_churn` regressed +28–44%. It was reverted
  (`scratch/funcext.patch`). Count the extension box's arena class against the
  shrunk payload before moving a field.

## 3. The one that could pay is read density

A smaller `Property` (40 -> ~24) shrinks every property-vector entry and
`SmallProps`, so if it pays it pays as **cache density on reads**, not as a
cheaper allocation. Judge it against read-heavy rows
(`objects/many_objects_read`, `opcost/prop_read`), never a create loop.

The 2026-12-17 compact-`Property` work canonicalizes absent accessor halves to
`Value::Undefined` (`Property` 40→32 B, entry 56→48 B). Alone it left `JsObject`
at 352 B / class 368 (not 64-aligned) and regressed `many_objects_read` +6.3–9%
in the JIT; the landed class-320 slice (`Property` 32 B + `property_index` in
`ObjectExt` + `INLINE_FIELDS` 7) restores alignment and measures neutral there,
−7.5–9% on `objects/spread_assign`, and +2–7% on four Octane rows (deltablue
+6.6%, box2d +6.9%, gbemu +2.7%, richards +2.0%). `promise_churn` is noisy and
not conclusive; watch it on the next slice.

## 4. Measuring a layout change

- Isolated 1M-iteration micros, min of 5 runs.
- Run a **null control** (a binary against itself) first: ~0.99-1.01 is the
  noise floor, and same-binary noise is smaller than cross-binary noise.
- Cross-binary layout noise can exceed 1%, so a ±3% swing on one row is not
  evidence — corroborate with a second shape and a control row the change
  cannot touch (`bare`, `arith`). An `INLINE_FIELDS`-adjacent "before" binary
  is only a valid baseline if its source state matches.

## Relationship to the other skills

- `slag-dense-arrays` — the `ArraySlots` element buffer, the compiled append
  and read (the same `crates/crux/src/object.rs`).
- `slag-property-writes` — the named-member store machinery and the two store
  disciplines.
- `slag-gc-rooting` — retaining GC values in Rust locals across an allocation,
  and the arena's mark/sweep mechanics.

## 5. Latency around the create is hidden by the init

Shaving latency off the calls around an allocation does not move creation
rows, even when an isolated allocation microbench says the win is large:

- folding the allocation counter and the stress flag from two thread-locals
  into one was 6.32 -> 5.20 ns per `Gc::new` in a hot ring (-18%), and moved
  no end-to-end row at all;
- a one-entry inline cache for `canonical_empty_map` cut its lookup 2.7 ->
  1.98 ns, but `ordinary_object_create` stayed at 14.3 ns (~0.3 ns surfaced).

The payload init's stores overlap the surrounding latency. Judge this area on
the creation loop (or corpus rows), never on the helper in isolation, and
prefer changes that remove *stores* over changes that remove delay.

### The instrument trap inside this trap

`SLAG_CLOSURE_PHASES` (the closure-creation phase timers, `.notes/perf.md`
§2026-11-17) is the same distortion one level up. An `rdtsc` pair cannot be
overlapped by the work between the two reads, so a sub-100 ns phase reads far
above its marginal cost, and the instrument's own empty-block calibration does
not correct for it — an empty block has no work to serialize. On a creation row
that measures 239 ns wall, the phase lines summed to ~430 ns after subtracting
the calibration, and its `callee_total` implies a 4–5x inflation. **Do not
attribute sub-100 ns work with it**; it is useful only for ordering ("the box is
bigger than the record build"), never for a number.

What *is* solid from that pass: `size_of::<JsObject>()` (304 B payload after
the class-320 slice; 368 after `ObjectExt`, 416 before) and
`size_of::<Function>()` (488 B payload including its 16-byte alignment pad,
512 arena box) — ~10x a V8 object header — and a micro that keeps 1 M boxes
live reads 110 ns per 432-byte payload purely from first-touch pages, so a
"box cost" micro is only meaningful with recycling in the loop.

## 6. Making a length addressable: the `Props` mirror

The compiled member probes need `properties.len() == 0` as a machine test ("this
receiver's own keys cannot shadow the chain"). The right test is
`SmallProps::len`, but it lives inside `RefCell<SmallProps>`, and `RefCell`'s
payload offset is not guaranteed — so there is no `offset_of!` for it, and the
plan of record treated that as a reason to shrink the problem.

The workable end state is a wrapper: `Props { inner: RefCell<SmallProps>, len:
Cell<u32> }` with `borrow()`/`borrow_mut()` where the mutation guard derefs to
`SmallProps` and refreshes `len` **on drop**, and
`pub const PROPS_LEN_OFFSET = offset_of!(JsObject, properties) + offset_of!(Props,
len)`. Two properties of that shape are what make it safe to expose:

- **The maintenance is structural, not a list of sites.** There are ~18
  `properties.borrow_mut()` call sites; a bare `Cell<u8>` field on `JsObject`
  would need all of them (and every future one) to remember, and a missed one is
  a *silent* wrong value, not a compile error. The Drop guard cannot be missed.
- **`u32`, saturating.** `u32::try_from(len).unwrap_or(u32::MAX)` only turns "very
  long" into "non-empty", which is the conservative answer for a `== 0` test.

Cost at the time was 424 → 432 B (the guard test then pinned 432); after the
2026-12-17 class-320 slice the guard pins **304 B** with the mirror still
inline, and the arena class is 320 (5 × 64). Measured on unaffected rows:
+0.6 / +1.5 / +1.6% (cross-binary layout noise), with the array rows it exists for
moving -22 to -42%.

A caveat worth knowing before trusting a `named_version`-based gate instead:
array `length` defines do **not** advance `named_version` and array-length writes
are in place, so a fresh array reads `named_version == 0` — not 1.
