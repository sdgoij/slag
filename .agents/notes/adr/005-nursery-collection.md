# ADR 005 — The young generation is collected in place behind a per-box generation bit, not by a semi-space scavenge

- Date: 2026-12-12
- Status: Accepted

## Context

The heap is a non-moving mark-sweep (`gc-plan.md` GC-1..GC-7): every collection
is a stop-the-world sweep whose phases are O(live), and its trigger
(`maybe_collect`: `live > max(last_collected_live, 1024) * 2`) lets the heap
grow to ~2x the retained count between collections, so the pause is O(live)
too. The 2026-09-15/16 hot-path work raised the allocation rate until that
mattered; a minor costing O(young) reclaims scan-pinned garbage a cohort later
and breaks the loop (`nursery-gc-plan.md` §1). The goal is O(young reachable +
roots + stack words) with in-place promotion; compaction, precise rooting,
concurrent marking and age-2+ promotion are non-goals (§2).

The alternative, a copying semi-space, is blocked by the collector's shape
(§3), and the scavenge note sizes the cost it targeted: minor totals of
481 ms on `splay` (14% of 3.55 s) and 584 ms on `raytrace` (9% of 6.42 s)
against a `d > 50%` rule (`scavenge-plan.md` §1-2). The nursery record
reads **"Status: A0-A7 landed"**; the scavenge record reads **"Status: closed
2026-11-30"** and **"Decision: the scavenge is closed."** (§2, "The last
datum").

The constraint (§3) has three each-sufficient reasons: a live `Gc<T>` can sit
in a callee-saved register the conservative scan cannot see or rewrite;
`Trace::trace(&self, visit: &mut dyn FnMut(GcAny))` hands the visitor the
child, never the field, so nowhere can a forwarding address be written; and
`Agent::collect_garbage_with(&self)` runs with `&self` while relocation needs
mutable access; `RefCell` tracing uses `try_borrow` and aborts mid-borrow.

The nursery note predates the precise-root redesign (ADR 003), which removed the
conservative native-stack scan; its stack-scan constraint and `scan_stack_young`
seed are historical. The implemented minor seeds from the precise roots and the
remembered set only (`Heap::collect_minor_inner` clones `REMEMBERED`).

## Decision

Generations are a per-box bit, promotion is in place, and there is no
from-space, forwarding pointer or field rewrite (§3 "Consequence", §4.2).

- `GcHeader.flags: Cell<u32>` carries `FLAG_LIVE`, `FLAG_MARK`, `FLAG_YOUNG`
  (bit 2) and `FLAG_REMEMBERED` (bit 3). `FLAG_YOUNG` is authoritative:
  `is_young` reads it, since a promoted box keeps its nursery address (A1).
- The cohort is `Heap::young: Vec<usize>`, allocation-ordered addresses pushed
  by `note_alloc`, sorted once per minor so the stack scan binary-searches it,
  and cleared after the sweep (A1, A3).
- The barrier is `crux::heap::write_barrier(target, value)`: remember an old
  target receiving a young value in a TLS `REMEMBERED: Vec<usize>`, deduped by
  `FLAG_REMEMBERED` instead of a per-store hash, drained every collection (A2).
- The minor is `Heap::collect_minor_compacting` (+ a scan-free
  `Heap::collect_minor` for tests). It seeds from the precise roots and the
  remembered set; a young box is traced in full, an old one one level deep via
  `trace_dirty`, so the old graph is never walked. Ephemeron keys test
  `marked || !is_young`; the sweep drops the unmarked and clears mark and young
  on survivors (A3).
- Opt-in slot granularity: `Trace::note_dirty_slot`/`trace_dirty` (the latter
  defaults to the full trace) plus `ArraySlots::dirty_from: Cell<(u32, u32)>`,
  a `COLLECTION_GEN`-stamped low-water mark; `write_barrier_element` lowers the
  mark and records the edge on the same old-target branch (A5.1).
- Triggers split per level with independent backoff (`note_minor_collection`,
  `major_disabled`/`minor_disabled`), sized by `Agent::nursery_threshold` (the
  32 k knee; `scavenge-plan.md` §2). `--nursery-stress`, `--gc-trace` and
  `--gc-verify` are the telemetry and the nets (A5).
- No second JIT path: `gc_safepoint` calls the same `Agent::maybe_collect`. The
  inline dense append stays inline for a non-heap value or a young container,
  and bails a heap value into an old box to the barrier-running helper;
  `box_ptr_is_young` reads `GC_FLAG_YOUNG` (A6).

## Consequences

Positive:

- The minor pause is flat in the live set: `chain` 226us -> 183us while live
  grew 18.9k -> 39.7k, the growing `array` 191us -> 185us while live grew
  78.7k -> 450.6k; a minor is one to two orders cheaper than a major (A7).
- The exactness verifier lands before anything depends on the barrier and
  `--gc-verify` makes a gap fail loudly: `sweep all` 48,464 pass / 0 fail / 158
  skip / 0 crash / 0 hang; `--gc-stress` 48,005 pass / 0 fail / 0 crash (A2-A7).

Negative:

- The design was written against the conservative scan; the precise-root
  redesign (ADR 003) removed it, so a minor now rests entirely on `RootScope`
  discipline. A missed root is a use-after-free under a minor too.
- Barrier incompleteness is a use-after-free, and JIT inline stores are machine
  code invisible to Rust review; the store-site audit and verifiers are the net.
- Mark-bit consumers assuming "unmarked = dead" must learn `is_marked_or_old`;
  `drop_unmarked_empty_maps` and the empty-map cache were live bugs (A3, §6).
- `--gc-stress` cannot audit normal-mode old->young stores (its per-allocation
  collection promotes each fresh box first); a normal-mode `--gc-verify` can.
- Old is forever in v1: age-2 promotion (`SLAG_AGE_PROMOTE`) measured negative
  (`tree10` +12.2%, `escape_keeponly` +21.6%) and was reverted (§9).

## Alternatives considered

| Alternative | Why not |
|-------------|---------|
| Copying semi-space (A-D1) | `Trace`'s visitor gets the child, not the slot; relocation needs a second mutable surface over 178 impls, and a conservative payload rewrite could corrupt a number (`nursery-gc-plan.md` §3; `scavenge-plan.md` §2, §6 Phase 2) |
| Chunk reset, teardown list, or sweeping at chunk reuse | Each only moves the per-dead-box visit; a 31%-survival cohort (`earley-boyer`) has survivors in every chunk (`scavenge-plan.md` §2) |
| Arena-walk young enumeration with a per-chunk `young_count` | Free-list reuse scatters young boxes into old-heavy chunks, degrading toward O(live) (`nursery-gc-plan.md` §4.3) |
| Box-granular remembered set | An old container that keeps being mutated costs O(container) per minor forever; A5.1's slot low-water mark is the fix (A5, A5.1) |
| Age-2 promotion | Measured negative on its target shapes; the extra minor re-marks a survivor (§9) |
| Barrier machine code in the inline dense append | The cost was the container check gating primitive appends, not the helper call; refining the guard removed it (A6, A7) |

## References

- `../../../.notes/nursery-gc-plan.md` — §3 the constraint, §4 the design, §5
  cuts A0-A7 with gates, §9 the 2026-12-07 measurements.
- `../../../.notes/scavenge-plan.md` — §2 the byte model and closing datum, §6
  Phase 2 kept as a future specification.
- `crates/crux/src/heap.rs` — the flags, `Heap::young`, `write_barrier`,
  `Trace::trace_dirty`, `Heap::collect_minor`.
- `crates/crux/src/object.rs` — `ArraySlots::dirty_from` and `trace_dirty`.
- `crates/runtime/src/agent.rs` — `Agent::nursery_threshold`, per-level triggers.
