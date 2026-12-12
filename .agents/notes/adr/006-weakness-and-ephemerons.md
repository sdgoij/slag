# ADR 006 — Weakness is a tracing property, not a storage shape

- Date: 2026-12-12
- Status: Accepted

## Context

`WeakMap`, `WeakSet`, `WeakRef` and `FinalizationRegistry` all hang off
`AgentRoots` (`crates/runtime/src/agent.rs`). A weak table must not keep its own
keys alive, yet the value of an entry should live exactly as long as the key
does — a liveness condition the collector could not express with an ordinary
strong or absent edge. The first engine gave weak tables their own storage shape
(`Vec<MapEntry>`/`Vec<SetEntry>`) with a linear `find_index` scan, and the skill
records the price: 25.9 s to build and 12.4 s to walk a 100 000-entry map. The
host-object work later needed the same machinery for weak persistent handles and
deferred finalizers, and its constraint — a weak handle must never report (and
never resurrect) a target the collector reclaimed — had to hold here too
(`../../../.notes/host-object-gc.md` §4.2, §4.3).

## Decision

A weak collection stores exactly what the strong collection stores; the roots'
`trace` is what makes it weak.

- A `WeakMap` is a `MapCollection` (`entries` + a `KeyedIndex` + `collided`) in
  `AgentRoots::weak_map_data`; a `WeakSet` is a `SetCollection` in
  `weak_set_data`. `MapCollection`/`SetCollection` and their `slot`/`get_value`/
  `set`/`push_new`/`remove`/`rebuild_index` live in
  `crates/runtime/src/builtins/keyed.rs`.
- `AgentRoots::trace` does not trace those entries as strong children. Per live
  entry it calls `note_ephemeron(key, value)` — the key box and the value box (a
  `WeakSet` element is both) — into `EPHEMERONS` (`crates/crux/src/heap.rs`).
- `resolve_ephemerons` promotes a value only once its key is marked, as a
  worklist to a fixpoint: an edge is examined when, and only when, its key
  becomes marked, so the cost is O(edges + boxes promoted). A
  `resolve_precise_ephemerons` variant runs the same fixpoint over an explicit
  `AddrSet` when the minor's dead set must come from true reachability rather
  than mark bits.
- A minor counts an end reachable via `minor_reachable` =
  `is_marked() || !is_young()`, because a minor never sweeps an old box.
- `WeakRef` targets (`weak_ref_targets`) and `FinalizationRegistry` cells
  (`finalization_registries`) are cell tables rather than `MapCollection`s: a
  dead target is cleared (a `WeakRef` reads `undefined`; a dead registry cell
  is dropped, its held value captured into a cleanup job).
  `sweep_weak_handles(&swept)` runs once from each sweep (`collect_minor_inner`
  and `collect_from_work`) so a host handle learns its target was reclaimed,
  and `FinalizationRegistry` cleanups ride the deferred `pending_cleanup_jobs`
  queue, never the sweep (`.notes/host-object-gc.md` §4.2).
- `AgentRoots::compact_weak_tables` (the `CompactHook`) runs between mark and
  sweep, while dead boxes are still readable, and `Vec::retain`s each
  collection's `entries` to the live keys. Because `retain` renumbers later
  slots, it calls `rebuild_index()` immediately after.
- `has_weak_structures` gates whether the collector builds the dead set and
  invokes the hook at all; every weak structure must be listed there.

## Consequences

Positive:

- One storage implementation serves strong and weak maps and sets; only the
  tracing differs, so lookups stay on the indexed `slot()` path instead of an
  O(n) scan.
- The ephemeron fixpoint is linear in edges plus promotions, not a pass per
  level, so a `WeakMap` used as a linked list does not degrade to minutes.
- Compaction runs before the sweep, so a dead key's box is still readable and
  its address cannot yet have been reused.

Negative:

- The `has_weak_structures` enumeration is easy to forget: a missing weak
  structure is never compacted, and the first symptom is a wrong answer, not a
  crash.
- Compaction must `rebuild_index()`; skipping it leaves rows pointing at slots
  that now hold other keys, and `slot()`'s validated fast path hides the miss.
- Lookups may never fall back to the linear `find_index` on the main path: on a
  collection holding a dangling key it can match a live object that reused the
  slot.
- The minor needs a scan-free precise pass (the `resolve_precise_ephemerons`
  counterpart) or a stack word can keep a target alive across every minor; the
  skill records this as a bug fixed 2026-11-30.
- A test that asserts a key died must make it truly unreachable — a top-level
  `var` is a global property and stays rooted.

## Alternatives considered

| Alternative | Why not |
|-------------|---------|
| A distinct weak-entry storage shape with a linear scan | Every lookup is O(n); 25.9 s to build / 12.4 s to walk 100 000 entries |
| A pass-per-level ephemeron fixpoint | O(edges × depth); a 100 000-deep `WeakMap` chain took minutes |
| A second heap with a cross-heap mark (cppgc-shaped) | Slag's host objects already live in the JS arena, so a second collector buys nothing and costs one (`.notes/host-object-gc.md` §3) |
| Hosts pin and release in their own `Drop`, no GC participation | Cycles between host and JS values leak forever (§3 option C) |

## References

- `../../../.notes/host-object-gc.md` — §4.2 (deferred finalizers), §4.3 (weak
  persistent handles), §3 (options), §7 (traps).
- `.agents/skills/slag-weak-tables/SKILL.md` — storage, ephemerons, compaction,
  the `has_weak_structures` gate, and the lookup rule.
- `crates/crux/src/heap.rs` — `EPHEMERONS`, `note_ephemeron`,
  `resolve_ephemerons`, `resolve_precise_ephemerons`, `sweep_weak_handles`.
- `crates/runtime/src/agent.rs` — `weak_map_data`, `weak_set_data`,
  `weak_ref_targets`, `finalization_registries`, `compact_weak_tables`,
  `has_weak_structures`.
- `crates/runtime/src/builtins/keyed.rs` — `MapCollection`, `SetCollection`,
  their `slot`/`rebuild_index`.
