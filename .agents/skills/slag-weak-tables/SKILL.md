---
name: slag-weak-tables
description: Load when touching Slag's WeakMap/WeakSet/WeakRef/FinalizationRegistry handling — `builtins/keyed.rs`, `AgentRoots::weak_map_data`, `compact_weak_tables`, `note_ephemeron`/`EPHEMERONS` in `crates/crux/src/heap.rs`, or the weak branches of the snapshot writer and the v8 facade. Covers why weakness is a tracing property and not a storage shape (a weak table is a `MapCollection`), the compaction slot-renumbering rule, the `has_weak_structures` gate that decides whether entries are pruned at all, why lookups may never fall back to the linear `find_index`, and how a dangling key (a swept box whose slot was reused) reads as a wrong `key_word`.
---

# Slag weak tables

`WeakMap`, `WeakSet`, `WeakRef` and `FinalizationRegistry` all hang off
`AgentRoots` (`crates/runtime/src/agent.rs`). What makes them weak is *how the
roots trace them*, never the shape of the data: a `WeakMap`'s entries must not
be traced as strong children, or the map would keep its own keys alive.

## Storage is the strong collection's

`weak_map_data: RefCell<IdMap<Rc<RefCell<MapCollection>>>>` — the same
`MapCollection` (`entries` + `KeyedIndex` + `collided`) a strong `Map` keeps.
`MapCollection`'s `slot` / `get_value` / `set` / `push_new` / `remove` /
`rebuild_index` live in `builtins/keyed.rs`.

`weak_set_data: RefCell<IdMap<Rc<RefCell<SetCollection>>>>` — likewise the
`SetCollection` (`entries` + `KeyedIndex` + `collided`) a strong `Set` keeps;
its `add` / `contains` / `remove` / `rebuild_index` are in `builtins/keyed.rs`.

The history is why both are: as `Vec<MapEntry>` / `Vec<SetEntry>` with a
`find_index` / `find_set_index` linear scan, every lookup was O(n) — 25.9 s to
build a 100 000-entry map and 12.4 s to walk it. A new weak structure starts
from the strong collection's storage for the same reason.

## Tracing: register ephemerons, do not trace

The roots' `trace` walks each weak collection and calls
`note_ephemeron(key, value)` per live entry — the key box and the value box —
instead of tracing them. `crates/crux/src/heap.rs` turns those into a fixpoint:
a value is reachable only once its key is. A minor collection's rule is
`is_marked() || !is_young()` on both ends, because a minor never sweeps an old
box. See `slag-scaling-defects` for the fixpoint's shape and the
"copy the registrations, never take them" trap.

`WeakRef` and `FinalizationRegistry` targets are cell tables
(`weak_ref_targets`, `finalization_registries`), not ephemerons: they are
cleared when the target dies, and `sweep_weak_handles(&swept)` is what tells a
handle its target was swept — called from both the major's and the minor's
sweep, because each sweeps its own cohort.

## Compaction runs before the sweep, and renumbers slots

`AgentRoots::compact_weak_tables` (the `CompactHook`) runs between the mark and
the sweep, while the dead boxes are still allocated, so a dead key's box is
still readable and its address cannot have been reused. It `retain`s each
collection's `entries` to the live keys.

**`Vec::retain` renumbers every later slot**, so the `KeyedIndex` rows are
stale the moment it runs: the compaction must call `rebuild_index()` right
after. Skipping it leaves rows pointing at slots that now hold other keys, and
since `slot()`'s fast path validates the row against the stored key, the miss
is silent — every lookup for those keys falls through to a miss.

The hook is the only place weak entries are pruned. If it does not run, an
entry whose key was swept keeps a *dangling* `Value`, and the next collection
sees a live box at that address (the slot was reused) and deliberately keeps
it.

## The `has_weak_structures` gate

`Agent::has_weak_structures` decides whether the collector builds the dead set
and calls the compaction hook at all — it is a pure size/perf gate (gathering
and sorting the cohort is ~31% of a minor's pause otherwise). It enumerates
every weak structure: `weak_map_data`, `weak_set_data`, `finalization_registries`,
`stack_traces`, `weak_ref_targets`.

**A new weak structure must be added to that list.** Otherwise its entries are
never compacted, which is invisible until something reads a dangling key: the
first symptom is a wrong answer, not a crash.

## Lookups: the index, never the scan

`MapCollection::slot` — never `find_index` — is the lookup path. `find_index`
survives as the exact-scan safety net for a genuine 64-bit `key_word`
collision (`collided`) and for the set-methods' local result lists. Calling it
on the main path is both the O(n) mistake and, on a collection that holds a
dangling key, an *incorrect* hit: `same_value` compares object boxes by
pointer, and a dangling key's pointer can be the pointer of a live object that
merely reused the slot.

That is also how to recognize the failure from outside: `has(k)` false while a
linear scan still finds `k`, or `key_word` appearing to change for the same
object. Both mean the key's box was swept and the slot reused — a compaction
bug (or a broken ephemeron fixpoint), not an index bug.

## Keeping a key alive

`preserve_weak_target(&key)` runs on every insert. It is what lets a key that
the embedding only holds weakly (a native object, a `WeakRef` target) serve as
a `WeakMap` key without being collected out from under the entry.

## The snapshot and the v8 facade read `entries`

Both walk `collection.entries` (`snapshot.rs` for the writer and the
`KEYED_WEAK_MAP` restore, `crates/v8/object.rs` for the console preview's
`preview_entries_of`). A restore builds the collection with
`MapCollection::from_entries(pairs)`, which also builds the index — a restore
that inserts the entries directly would leave `slot()` missing every key.

## A minor must derive its weak dead set from a scan-free mark

The major has a GC-4 precise pass (`collect_from_work`): when a weak structure
exists, the compaction's dead set comes from a mark seeded by the *precise*
roots, so a stale stack word cannot keep a `WeakRef`/`FinalizationRegistry`
target alive. The minor had no counterpart until 2026-11-30, so a target whose
address was still a word on the native stack survived **every** minor while the
next major reclaimed it — `finalization_registry_cleanup_job_runs_under_minor`
was the fixture that showed it (`swept=1` under a minor, `swept=2` under a major
at the same point).

`collect_minor_inner` now does the same, with the dead set restricted to the
young cohort and gated on `weak_present`, so a collection with no weak structure
still skips the O(live) pass entirely. Keep the gate: on the allocation
benchmarks it is the difference between a root walk per minor and none.

When a minor *should* keep something, the old-key counter-test
(`an_old_weak_map_key_keeps_a_young_value_across_a_minor`) is what proves the
precise pass did not over-collect: an old, reachable key is in the precise mark,
so `resolve_precise_ephemerons` promotes its young value.

## A test that asserts a key died must make it unreachable

`weak_map_ephemeron_lifetime_under_minor` and its `WeakSet` sibling create their
"dead" key with a top-level `var`, and a top-level `var` is a **global object
property** — `globalThis.dead` is defined, the key is strongly reachable from an
old box, and a minor correctly keeps it. The assertions still passed because
`after < grown` compares whole-heap live counts, and unrelated boxes were swept
in the target's place (1, 2 or 4 of them, varying run to run). Any change to
collection timing silently turns such a test from vacuous to failing.

Scope the key (`(function () { var dead = {}; wm.set(dead, v); })()`) and assert
on something the collection owns — the entry list via `weak_map_entries` /
`weak_set_entries`, or a `WeakRef`'s cleared target — not on a `live_count()`
delta. Checking `globalThis.<name>` is the cheap way to prove a fixture's key
really is garbage.

## Related

`slag-scaling-defects` for the ephemeron fixpoint's cost and its
registrations trap; `slag-gc-rooting` for values held in Rust locals across a
collection.
