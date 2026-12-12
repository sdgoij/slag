# ADR 009 — A dense array stores its elements in an `ArraySlots` buffer with a hole sentinel and a length mirror, and the compiled append, read and pop edit that buffer behind validation gates

- Date: 2026-12-12
- Status: Accepted

## Context

An Array is the hottest compound value, and the generic property machinery
(`crates/crux/src/object.rs`: a key atom + `Property` struct + index-map entry
per element) makes every element store and read a lookup. The dense
representation makes the index the position, so a store is a buffer write and a
read a bounds check; the NaN-boxed `Value` (ADR 001) is one machine word, so the
compiled append is a single store. The forcing constraint is that the buffer may
never be a second implementation: a non-w/e/c descriptor, a non-writable
`length`, freeze/seal, or a generic index access must spill the elements into
`properties` and clear `dense` (`ArraySlots` doc). The redesign note records the
measured budget that made the compiled fast path worth its gates
(`dense-store-redesign.md` §"Measured budget").

## Decision

An Array's elements live in an `ArraySlots` buffer, not a property map.

- **Storage.** `ArraySlots` (`crates/crux/src/object.rs`) holds
  `elements: RefCell<Vec<Value>>`, a `length: Cell<f64>`, a `dense: Cell<bool>`,
  the cursor `elem_ptr`/`elem_len`/`elem_cap` (all `Cell`), and `dirty_from`.
- **Hole sentinel.** A hole is `Value::hole()` = `HOLE_BITS`, reserved tag 10
  (`TAG_PREFIX | (10 << 44)`) in `crates/crux/src/value.rs`. Every dense reader
  filters `is_hole()` before `kind()`, whose reserved-tag arm is `unreachable!`.
- **Length mirror.** While `dense`, `slots.length` (the cell) is authoritative
  and `properties[0]` is the mirror pushed by `array_create`. The compiled
  append bumps the cell but leaves the mirror stale (its address is not
  offset-addressable — `PropertyKind::Data { value }` is an enum-variant field),
  so mirror readers consult the cell (`ordinary_get_own_property`,
  `has_own_index_property`, `array_length_dense`, `member_cell_get`) and
  `spill_dense_array` re-materializes the true length from the cell.
- **Cursor.** `elem_len` is the authoritative materialized length; `sync()`
  brings the backing `Vec` up to it, and `DenseElementsMut::drop` calls
  `refresh()` so a safe mutation cannot leave the JIT reading stale geometry.
  `Trace for ArraySlots` walks `0..elem_len` from the cursor, never the `Vec`
  header, because a machine-code append advances `elem_len` without touching the
  header.
- **Compiled append.** `emit_dense_array_append_inline`
  (`crates/jit/src/compiler.rs`) writes `elem_ptr[elem_len]` and bumps
  `elem_len` only after re-checking `[[Extensible]]`, `is_prototype`, the
  `PROTOTYPE_EPOCH` elements-protector compare (`store_chain_clean`), and the
  cursor capacity gate; otherwise it falls to the `DenseArrayAppend` helper.
- **Compiled read.** `emit_element_read` sends a live `array_dense` cursor to
  `emit_dense_element_read_into` (canonical index gate, `idx < elem_len`, not a
  hole; a hole declines so the chain is consulted) and a `typed_array` cursor
  to `emit_typed_array_read_into`.
- **Compiled pop.** `emit_array_pop_inline` shears the tail when `array_dense`
  is non-null, `is_prototype == 0`, `length == elem_len`, `elem_len != 0`, and
  the last element is not a hole; it sets `elem_len`/`length` and bumps
  `generation`, else jumps to the `array_pop` helper.

One note is stale: the redesign note plans an elements-kind byte as its Stage 2,
but the current `ArraySlots` still uses the boolean `dense` and the branchy gate.

## Consequences

Positive:

- An element store is a buffer write and a read is a bounds + not-hole check;
  a served read needs no chain check, since every dense element is a writable
  data property and shadows the prototype chain (`slag-dense-arrays` §8).
- A one-word element (ADR 001) makes the append a single store, and the
  `is_prototype` + `PROTOTYPE_EPOCH` registry replaced the two-link chain
  revalidation with one load + compare (15.5 → ~13.4 ms, §Stage 1).
- The inline pop took `arrays/push_pop` 2.55 → 1.70 ms (−33%), driving
  `ArrayPop` helper calls 1,439,232 → 0 (`slag-dense-arrays` §5c).

Negative:

- The mirror-staleness invariant is a correctness trap: the compiled append
  leaves the mirror stale-low and the compiled pop stale-high, so every reader
  that could observe `properties[0]` must consult the cell.
- The cursor is written by the JIT, not mirrored lazily; any new path that
  mutates `elements` must go through `elements_mut()` or `Trace` misses the
  appended values and collects them.
- A hole that reaches `kind()` panics on the reserved tag, so filtering order
  is load-bearing.
- The gate is ~45 instructions and ~8 branches against V8's ~5 and one map
  branch, so store parity needs the out-of-scope V8-shaped redesign
  (`slag-dense-arrays` §5b).

## Alternatives considered

| Alternative | Why not |
|-------------|---------|
| Keep elements in the property map | Every store pays a key atom + `Property` + index-map entry; the buffer makes the index the position (`ArraySlots` doc) |
| Run the fast path as its own implementation | Divergence risk; spilling into the same generic machinery keeps one semantics (`ArraySlots` doc) |
| Re-sync the mirror on every append | The mirror address is not offset-addressable, so the compiled store cannot write it; readers consult the cell instead (`slag-dense-arrays` §3) |
| V8-shaped Smi integers, f64-free length, elements kinds | A `Value`-representation change touching every consumer, scoped separately (`dense-store-redesign.md` §"What parity would actually require") |
| The elements-kind byte (note Stage 2) | Probed and shelved: forcing the two guards true moved `buildString shape` only 13.43 → 13.23 ms (~1.5% ceiling) for duplicated per-object state (`dense-store-redesign.md` §Stage 2) |

## References

- `../../../.notes/archive/perf/dense-store-redesign.md` — the Stage 1 prototype
  registry + elements protector, the measured budget, Stages 2-4 scoped.
- `../../../.agents/skills/slag-dense-arrays/SKILL.md` — the traps: cursor
  tracing, mirror staleness, the branchy gate, the inline pop and read.
- `crates/crux/src/object.rs` — `ArraySlots`, the cursor, `sync`/`refresh`,
  `Trace`, `array_element_write_dense`, `spill_dense_array`, the mirror.
- `crates/crux/src/value.rs` — `HOLE_BITS`, `TAG_HOLE`, `Value::hole`/`is_hole`.
- `crates/jit/src/compiler.rs` — `emit_dense_array_append_inline`,
  `emit_element_read`, `emit_dense_element_read_into`,
  `emit_typed_array_read_into`, `emit_array_pop_inline`; and
  `crates/jit/src/index_gate.rs` for the shared canonical index gate.
- [ADR 001](001-nan-boxed-values.md) — one element is one NaN-boxed word.
