# ADR 012 — Own properties live in a per-shape descriptor vector plus inline fields and a property vector, and member access is served by direct-mapped value, shape and write cells over linear shape scans

- Date: 2026-12-12
- Status: Accepted (the cell fast paths are landed; a per-shape descriptor index and typed member reads remain open)

## Context

The object model is V8-shaped: a `JsObject` carries a hidden-class `map`, `INLINE_FIELDS` inline fields, and a
property vector (`crates/crux/src/object.rs`). But the shape resolves a key by scan — `Map::find` is
`descriptors.iter().position(|(k, _, _)| k == key)` and `field_offset` a second scan
(`crates/crux/src/map.rs:211`, `:215`) — so cold reads are O(n) and building a shape is O(n²) compares. Value
and map cells were bolted onto this linear core rather than indexing the shape (`design-audit.md` #3).

Keys are already interned atoms — `PropertyKey::String(AtomId)` (`crates/crux/src/property.rs:16`) — and
`member_reference` builds one from the `Name` atom without re-interning (`slag-property-writes` §2), so audit
#2's round trip is largely gone. And `perf-call-member.md` #M1 measured richards: prototype reads are 93.84%
of member-read misses, yet the chain-cell guard fix that cut helper calls 71% moved nothing (+1.4%/+1.6%
noise, reverted). The member lane is not the lever; the call lane is. The audit is a snapshot at `1624b5d6`;
where note and code disagree the code wins — it says 16 inline fields in a 416-byte `JsObject` (#5), but the
constant is `INLINE_FIELDS = 8` (`object.rs:242`).

## Decision

**Keep the hidden-class representation (map descriptors + inline fields + property vector) as the authoritative
store, and serve hot member access with direct-mapped read/write cells in front of its linear scans.**

- **Shape.** `Map` (`crux/map.rs`) holds `id`, `descriptors: Vec<Descriptor>` (`Descriptor = { key,
  attrs }`; the field offset is the descriptor ordinal), a prototype and a transition tree. Offsets below
  `INLINE_FIELDS` index `in_fields`; offsets at or above it equal the property-vector slot. Small maps
  probe a 32-slot `small_index` hint table before the linear fallback; maps over `SMALL_MAP_LINEAR_SCAN_LIMIT`
  build a lazily boxed string-atom index. A map is immutable after a fork, so a map id pins the descriptor
  layout. (Updated 2026-12-18: the old `MapEntry` tuple with its stored offset is gone; see `map.rs`.)
- **Storage.** `JsObject` holds `map`, `in_fields: [Cell<Value>; INLINE_FIELDS]`, `properties: SmallProps`
  (inline `[MaybeUninit; INLINE_PROPS]` + heap `Vec`, object.rs:216), a lazy `property_index` built at 16+
  entries (object.rs:3148), `props_deferred` (Option-3 vector-free) and `generation`. A vector-free object is
  read synthetically from the map descriptor + `in_fields[ordinal]` by `ordinary_property_lookup`
  (object.rs:3121); `Property` is `{ kind, enumerable, configurable }` with `PropertyKind::Data { value,
  writable }` (object.rs:181).
- **Writers, two disciplines.** BUMP mutates then `bump_generation()` — `set_key`'s in-place writable update
  (object.rs:3953), defines, deletes, accessor conversion, transitions. NO-BUMP + REFRESH does an in-place
  value write and fronts the read cell at the unchanged generation — `write_data_property` (object.rs:4020),
  `write_data_property_slot` (object.rs:4142, with the `pinned_field` map-id mirror),
  `deferred_field_write`/`_field`/`_at` (object.rs:4252). A slot is resolved only through `property_slot`,
  which materializes a deferred object (object.rs:3189); recorders use `deferred_field_value` instead.
- **Read cells.** `MemberValueCell { id, name, generation, value }` (`ir.rs:3784`) in `member_value_cells`,
  direct-mapped by `(object_id ^ name) & (MEMBER_CELLS - 1)`, `MEMBER_CELLS = 256` (`ir.rs:3617`, `:6924`).
  `MemberMapCell { map_id, name, slot, clean, proto_id, proto_gen, writable, count }` (`ir.rs:4025`) is the
  shape-keyed cell shared by every instance of a map. `MemberChainCell { id, name, generation, slot,
  link_count, links: [(u64, u32); 2] }` (`ir.rs:3978`) keys a prototype resolution by receiver identity.
  Readers: `member_cell_get` / `member_cell_get_map` / `member_chain_get` (`ir.rs:7217`, `:7119`, `:7289`).
- **Write cells.** `MemberWriteCell { id, name, generation, slot, map_id, field }` (`ir.rs:3921`) in
  `member_write_cells`, a 4096-entry mask (`MEMBER_WRITE_CELLS`, `ir.rs:3688`), plus shape-keyed
  `MemberMapWriteCell { map_id, name, slot, field }` (`ir.rs:3950`) as the L2 fallback when the identity
  table thrashes. `put_value` probes the cell first (`context.rs:985`) and records it after a cold
  full-`[[Set]]` (`context.rs:1133` → `warm_store_record`, `ir.rs:8300`); the hit path is `warm_store_put` →
  `write_data_property_slot` (`ir.rs:7967`).
- **JIT.** A compiled read is `emit_member_read_chained` → `emit_member_cell_probe` (value cell) → the shape
  cell → `emit_chain_cell_probe` → `GetMemberName`; a store is `emit_validated_member_store` (shape probe) →
  `emit_deferred_field_store`, then `SetMemberSlot` or `SetMemberName` (`crates/jit/src/compiler.rs`).
- **Not part of this decision.** A per-shape `atom → slot` index (audit #3's fix) has *not* landed: `Map::find`
  is still linear. Typed member reads were probed and rejected as scoped — the recorder is blind to compiled hot
  reads and >2/3 of fully interpreted reads are non-Number (`member-type-feedback.md`).

## Consequences

Positive:

- A warm read is one value-cell load validated by `(id, generation)`, and a warm store skips `put_value`'s
  namespace/receiver probes, accessor walk and descriptor machinery (skill §2).
- The shape cell is shared by every map instance, and the L2 write cell survives a store loop whose working
  set exceeds `MEMBER_WRITE_CELLS` (`warm_store_map_put`, `ir.rs:8050`).
- No-bump + refresh keeps value caches exact without invalidating every `(id, generation)`-keyed entry on a
  value write (skill §1).

Negative:

- Cold resolution used a linear `Map::find`/`field_offset` scan; a lazy per-map `AtomId → ordinal`
  index now makes string-key lookups O(1) (symbol keys keep the scan; 2026-12-17), while building a
  shape is still O(n²) copies because forks clone the descriptor vector (audit #3); every own lookup of
  a vector-free object routes through it (`object.rs:3130`). Environment name lookups were linear too;
  a lazy thresholded name→slot index now serves `DeclarativeEnv`/`EnvNames` (2026-12-17).
- Three representations of one property set (map descriptors, inline fields, vector) with a documented
  invariant; `property_slot` materializes a deferred object, and the pinned-field map-id re-check must stay as
  the backstop (skill §4, §1).
- The member lane is measured as not-a-lever for richards; the chain-cell fix was neutral and reverted, so
  further IC work here is capped and the remaining large win is the call lane (`perf-call-member.md` §M1
  follow-up).

## Alternatives considered

| Alternative | Why not |
|-------------|---------|
| Per-shape `atom → slot` descriptor index (audit #3) | String-key lookup half landed lazily (2026-12-17): O(1) string lookups, symbol linear fallback; the descriptor-vector clone on fork keeps shape build O(n²) |
| Make `AtomId` the key end to end (audit #2) | Landed in the identifier/member fallbacks (P2a, 2026-12-17): `get_member_name`, global/super paths, and `resolve_binding_atom` keep the atom; `from_js_string` remains on `&JsString` host entry points and env binding tables |
| Record `named_version` / warm a vector receiver's chain cell | Implemented and measured: cut `GetMemberName` calls 71%, richards unchanged at +1.4%/+1.6% noise — reverted (`perf-call-member.md` §M1 follow-up) |
| Typed (unboxed) member reads with a value-tag guard | Rejected as scoped: no generation bump on a type change, the recorder sees only interpreted reads, >2/3 of that ceiling is non-Number (`member-type-feedback.md`) |
| A hidden-class-chain IC with no linear fallback | Out of scope: the audit prices it as a shape index (audit #3), and the measured member lane bounds the payoff |

## References

- `../../../.notes/design-audit.md` — #2 (atom/string round trip), #3 (linear shape scans and the proposed
  descriptor index), #5 (object header).
- `../../../.notes/perf-call-member.md` — the member lane, M1 census (`read_proto` 93.84%), the reverted
  chain-cell fix.
- `../../../.notes/member-type-feedback.md` — the typed-read recorder and its "not worth building as scoped"
  verdict.
- `../../../.agents/skills/slag-property-writes/SKILL.md` — §1 the two store disciplines, §2 the L1a store
  cell, §4 `property_slot` materializes.
- `crates/crux/src/object.rs` — `Map`/`Property`/`SmallProps`, `property_slot`, `write_data_property`,
  `write_data_property_slot`, `deferred_field_write*`, `map_store_field`, `ordinary_property_lookup`;
  `crates/crux/src/map.rs` — `Map`, `Descriptor`, `find`, `find_atom`, `field_offset`.
- `crates/runtime/src/ir.rs` — `MemberValueCell`, `MemberMapCell`, `MemberChainCell`, `MemberWriteCell`,
  `warm_store_put`, `warm_store_record`; `crates/runtime/src/context.rs` — `put_value`.
- `crates/jit/src/compiler.rs` — `emit_member_read_chained`, `emit_chain_cell_probe`,
  `emit_validated_member_store`, `emit_deferred_field_store`.
