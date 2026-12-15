# ADR 004 — A GC box lives at a rounded size class in a free-list arena, not in its own allocation

- Date: 2026-12-12
- Status: Accepted

## Context

The `Rc`-based ownership model leaked every cycle: long-running processes grew
without bound, `WeakRef.deref()` never returned `undefined`, and WeakMap/WeakSet
entries were never collected. The preflight in `gc-plan.md` §"4. Preflight
decisions" (D1) weighed existing crates against a custom collector and chose "a
custom arena (`Vec<Slot>` + free list) and a mark-sweep collector", because the
engine needs ephemeron-aware weak tables, a `--gc-stress` mode, and precise
tracing of the VM value stacks — none of which a general crate provides — while
the project's self-contained ethos rules out a large dependency.

Two constraints shaped the arena. A value is one NaN-boxed `u64` (ADR 001), so
the box must sit at a 16-byte-aligned address recoverable from the payload; and
the collector must be **non-moving**, because `Handle<T>` is a raw box pointer
(`gc-redesign.md` §"Status (stages A-D landed)"; §"Target" item 5 defers a
moving young generation until indirect handles exist — "Do not start here").

## Decision

All GC-managed payloads are allocated in the thread-local `Heap` in
`crates/crux/src/heap.rs`; there is no per-object allocator call.

- **Bump arena of stable chunks.** `Heap::chunks` is a `Vec<ArenaChunk>`, each a
  `Box<[u8]>` of `ARENA_CHUNK_SIZE` (1 MiB, larger for a huge box) with a bump
  cursor. A chunk's buffer address never moves, so box addresses stay stable
  across chunk growth — the property the raw-pointer `Handle<T>` depends on.
- **16-byte granularity.** Every box's footprint is rounded up to
  `ARENA_GRANULARITY = 16`, which keeps the bump pointer aligned for any box
  whose alignment is ≤ 16 and makes the arena walk exact.
- **One class ladder.** `class_size` rounds a request to a 16-byte multiple up to
  4096, then to the next geometric class (8192, 16384, … 2 GiB).
  `FREE_CLASSES = 256 + 20` gives one free list per class.
- **A 16-byte header records the class.** Every `GcBox<T>` begins with
  `#[repr(C)] GcHeader { flags: Cell<u32>, size: u32, vtable: &'static VTable }`:
  the live/mark bits, the box's *class* size (not the requested size), and the
  trace/drop/size vtable. Sweep and the arena walk step by `size`, so a slot can
  only be handed to a request of the same class.
- **Free-list reuse before bumping.** `Heap::alloc` pops a slot from
  `free[class]` when one is swept, else bumps. A dead box's payload is dropped
  (`vtable.drop`), the live flag cleared, and the slot pushed back on the same
  class — it is never returned to the allocator. Only a chunk left with no live
  box is released whole, and its slots are purged from the free lists.
- **Mark is iterative, sweep restores slots.** `Heap::collect` marks from the
  precise roots through an explicit worklist (`collect_from_work`), so a deep
  rope or prototype chain cannot overflow the native stack; `sweep_marked`
  performs the drop-and-recycle pass that both the full collector and the
  incremental cycle's finishing slice share.
- **The object footprint is a rounded class, not a byte count.** `JsObject`
  (`crates/crux/src/object.rs`) is pinned by a guard test
  (`the_object_payload_stays_in_the_288_byte_arena_class`, currently `272` B);
  with the 16-byte header that is 288 and rounds into the arena's 288-byte
  class. The cold slots (`property_index`, `private_elements`, `boxed`,
  `internal_fields`) live behind one lazy `ObjectExtras` box and
  `INLINE_PROPS = 1`. `INLINE_FIELDS = 8` bounds the in-object `in_fields`
  array; keys past the cap are vector-pinned.

## Consequences

Positive:

- Cycle leaks close. The leak harness reports `cycle` oscillating ~9–13 MB at
  200k iterations (previously +690 MB linear) and `chain` ~9–13 MB (previously
  +2.4 GB) (`gc-plan.md` §"GC-1" Status).
- In a steady-state loop an allocation is a free-list pop rather than
  first-touch of fresh pages, so the class pop, not the payload byte count, is
  the cost (`slag-object-layout` §1).
- Large-box churn recycles its chunk instead of bumping a new one per box; a
  16-iteration 900 KB churn stays within one extra 2 MiB of committed arena
  (`gc-redesign.md` §"Stage D lands").
- Stable addresses keep raw-pointer generation and the JIT's `offset_of!` field
  reads sound; no handle indirection is paid.

Negative:

- Shrinking a field is speed-neutral unless it removes real hot-path writes.
  Boxing `property_index` cut the payload 408 → 368 B and the arena box
  432 → 384 B (~11%) with `{a:i}`, a 24-property literal, `[]` and
  `new Array(3)` all within noise (`slag-object-layout` §2).
- Every box pays 16 header bytes, and every allocation pays 16-byte rounding;
  the header's `size` must be the class, or the arena walk and the free list
  disagree.
- Slots above the ladder are never reclaimed, and a chunk is only returned when
  every slot in it is dead, so fragmentation cannot be compacted away. That is
  the cost accepted for non-moving handles.

## Alternatives considered

| Alternative | Why not |
|-------------|---------|
| An existing crate (`gc`, `broom`) | Lacks ephemeron-aware weak tables, `--gc-stress`, and precise VM-stack tracing; the self-contained ethos rules out a large dependency (`gc-plan.md` D1) |
| `Box::new` per object | A malloc/free per allocation; `Gc::new` replaced it with a bump + size-classed free-list reuse (`crates/crux/src/heap.rs`, `Gc::new` doc) |
| A single flat size class per object | A large-box churn would bump a new chunk per box instead of recycling; Stage D added geometric classes and per-object release |
| A moving/compacting collector | `Handle<T>` is a raw box pointer, so a move would dangle every handle; deferred behind indirect handles |

## References

- `../../../.notes/gc-plan.md` — D1 (arena + mark-sweep), GC-1 (heap module,
  slice 3 wiring), the leak-harness numbers. Its banner records that the
  mark-sweep is now generational; the arena substrate decision is unchanged.
- `../../../.notes/gc-redesign.md` — Stage D (class ladder + large-object reuse),
  the non-moving target, and the sliced sweep.
- `../../../.agents/skills/slag-object-layout/SKILL.md` — the 16-byte
  granularity, `INLINE_FIELDS` 16 → 8, and the size-neutrality measurement.
- `crates/crux/src/heap.rs` — `Heap`, `ArenaChunk`, `GcHeader`, `ARENA_GRANULARITY`,
  `class_size`, `free_index`, `FREE_CLASSES`, `alloc`, `collect`, `sweep_marked`.
- `crates/crux/src/object.rs` — `JsObject`, `INLINE_FIELDS`, the size guard test.
