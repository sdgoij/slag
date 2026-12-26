use super::*;

/// The direct-mapped member-access cell count (P3): a power of two so the
/// cache index is a mask. `pub` so the jit crate's inline member-cell probe
/// indexes the same table.
///
/// 16 was chosen on the strength of a read-loop probe (64 distinct same-map
/// objects at ~4.2 ns/op, because a read-cell miss only reaches the map
/// live-field path). That reasoning does not hold for every reader of this
/// table: `construct_this_object` resolves a constructor's `prototype` through
/// it, and *that* miss is a full `[[Get]]` plus a fresh `"prototype"` string
/// and an intern. Churn evicts it — `new Item(i).sum()` reads `this.x`/`this.y`
/// on a fresh object, writing two fresh cells per construct — so at 16 the
/// oracle missed nearly every construct. 256 measured -7.9% on
/// `calls/construct_churn` and flat (+-2%) on the member-read rows; 1024 moved
/// nothing further, so 256 is the knee.
pub const MEMBER_CELLS: usize = 256;

/// The read-side member value cell capacity: `(object id, name)` → the cached
/// value the compiled member probes read for own properties and for the found
/// link of a prototype-chain hit. Separate from and 4x larger than
/// [`MEMBER_CELLS`]: a 256-slot table mixes per-instance cells (fresh object
/// ids) with shared prototype cells, and the prototype cells lose collisions
/// — a hot prototype method's cell was evicted by fresh-object reads on every
/// iteration, so the compiled chain tail missed (`proto_ident_other`) and paid
/// the helper (typescript 4.0M misses, gbemu 240k, raytrace 153k). 1024
/// relieves the thrash; 4096 cut gbemu's helper count further (24k vs 45k)
/// but its 98KB footprint measured no better on typescript and worse on the
/// cache-bound box2d/raytrace rows. Boxed on the AgentRoots, so the count
/// costs no hot-struct space.
pub const MEMBER_VALUE_CELLS: usize = 1024;

/// The map-keyed member cell capacity: the shape-keyed read cells and the
/// map-keyed chain cells. Separate from and 16x larger than [`MEMBER_CELLS`]:
/// a program's hot `(map, name)` working set is a product of many shapes and
/// their field names, not a handful of identities. At 256 slots box2d's hot
/// pairs collided under every index (map 779/col2 and map 780/position; then
/// after hashing map 740/825 and map 1078/1347), each eviction costing a full
/// helper read. The write-side shape table already measured its way to 4096
/// ([`MEMBER_MAP_WRITE_CELLS`]). Power of two so the index is a mask; boxed on
/// the Agent, so the count costs no hot-struct space.
pub const MEMBER_MAP_CELLS: usize = 4096;

/// Multiplicative mix for the map-keyed member cell index. The bare
/// `map_id ^ atom` mask collides exactly when consecutive map ids and interned
/// atom ids differ by the same xor (consecutive maps and their consecutively
/// interned field names do). Mixing the atom id separates those correlations;
/// the compiled probes multiply the same constant.
pub const MEMBER_MAP_HASH: u64 = 0x9E37_79B9_7F4A_7C15;

/// The per-site monomorphic named-read record (the `SLAG_PROP_IC` L0 cache).
/// Each compiled `Op::MemberRead` site bakes ONE index into
/// [`Agent::member_read_records`] (a process-global counter, `& (MEMBER_READ_RECORDS-1)`),
/// so the site's probe is a direct `record.map_id == obj.map.id` compare with
/// no runtime hash. A record is a `(map id, name) -> in-fields slot` FACT about
/// an immutable map, so any hit is correct regardless of which site wrote it;
/// a collision only costs a miss-and-refill. `map_id == 0` is the cold/invalid
/// sentinel (map ids start at 1). `slot` is only ever recorded below
/// `INLINE_FIELDS` (the L0 probe serves `in_fields[slot]` inline; overflow
/// slots stay on the existing map-cell path).
#[repr(C)]
#[derive(Clone, Copy)]
pub struct MemberReadRecord {
    pub map_id: u64,
    pub name: crux::AtomId,
    pub slot: u32,
}

impl MemberReadRecord {
    pub const fn empty() -> Self {
        Self {
            map_id: 0,
            name: 0,
            slot: 0,
        }
    }
}

/// The per-site read-record table size (power of two; the baked site index is
/// masked by this). A large table keeps cross-site collisions rare; a collision
/// is sound (validated by map id + name) and merely thrashes one slot.
pub const MEMBER_READ_RECORDS: usize = 1024;

/// The per-site named-store record (the `SLAG_PROP_IC` write half). Each
/// compiled named store (`o.x = v`, `o.x += v`) bakes ONE index into
/// [`Agent::member_store_records`], so its fast path is a hash-free
/// `record.map_id == obj.map.id` compare into the inline field update instead
/// of the map-cell hash probe. A record is only ever filled for a WRITTEN,
/// WRITABLE, inline DATA field (a `(map id, slot)` fact about an immutable
/// map), so a map id match pins that `slot < INLINE_FIELDS` is an own writable
/// data property on this shape. `map_id == 0` is the cold sentinel. The value
/// is written/read live, so a value (and type) change at a fixed slot keeps the
/// record valid; only a shape change (which changes the map id) invalidates it.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct MemberStoreRecord {
    pub map_id: u64,
    pub slot: u32,
}

impl MemberStoreRecord {
    pub const fn empty() -> Self {
        Self { map_id: 0, slot: 0 }
    }
}

/// The per-site store-record table size (power of two; the baked site index is
/// masked by this). Collisions are sound (validated by map id) and merely miss.
pub const MEMBER_STORE_RECORDS: usize = 1024;

/// The write-side store-cell table size (L1a warm-store cell): a SEPARATE,
/// larger direct-mapped table than the read cells, because a store-cell
/// miss falls back to the full [[Set]] (~140ns) while a read-cell miss
/// falls back to the map live-field path (~+1ns). A 16-entry write table
/// aliases across any >16-object store loop and every store pays the full
/// [[Set]] (probe: 64-object cycling stores ~140ns/store vs ~20ns warm).
/// Mirrors the GLOBAL_CELLS 32->256 bump (Cut 35 slice 5). The JIT never
/// reads the write cells, so the size is interpreter-only. Power of two so
/// the index is a mask.
pub(crate) const MEMBER_WRITE_CELLS: usize = 4096;

/// Part B, B5.4: the cached constructor boilerplate map — (function id,
/// prototype id, function-object generation) → the final shape the body's
/// `this.*` stores transition to. Re-validated against the function object's
/// generation (a `prototype` redefine/delete bumps it) and the prototype's
/// identity, so a stale entry misses and rebuilds. (The constructor's
/// `prototype` VALUE itself is served by the shared (function id,
/// "prototype") member value cell when warm — the oracle the L1c record-
/// discipline work keeps value-write-exact — not by a generation-keyed cell,
/// which a value write to `prototype` would leave stale.)
#[derive(Clone, Copy)]
pub struct ConstructMapCell {
    pub id: u64,
    pub proto_id: u64,
    pub generation: u32,
    pub map: crux::Handle<crux::Map>,
}

impl Trace for ConstructMapCell {
    fn trace(&self, visit: &mut dyn FnMut(GcAny)) {
        self.map.trace(visit);
    }
}

/// Direct-mapped slots for the constructor caches ([`ConstructMapCell`] and
/// the property-pattern pre-warm; a power of two so the index is a mask).
pub(crate) const CONSTRUCT_PROTO_CELLS: usize = 256;
/// Direct-mapped slots for the constructor property-pattern cache (Cut 35
/// slice 30): function id → the `this.*` property names its body assigns.
/// A power of two so the cache index is a mask; a collision evicts (the
/// pre-warm is an optimization — a miss just means the store path walks
/// the chain on its own).
pub(crate) const CONSTRUCT_PATTERN_CELLS: usize = 256;

/// A cached constructor property pattern: the count of property names and
/// up to four `AtomId`s (the fixed array keeps the cache entry tiny).
pub(crate) type ConstructPatternCell = (u8, [crux::AtomId; 4]);

/// The direct-mapped cache index for a function's property patterns.
pub(crate) fn construct_pattern_index(function_id: u64) -> usize {
    (function_id.wrapping_mul(0x9E37_79B9_7F4A_7C15) as usize) & (CONSTRUCT_PATTERN_CELLS - 1)
}

/// Record a function body's collected `this.*` property writes (Cut 35
/// slice 30) for `construct_this_object`'s store-cache pre-warm.
pub(crate) fn store_construct_patterns(
    agent: &mut Agent,
    function_id: u64,
    this_writes: (usize, [crux::AtomId; 4]),
) {
    let index = construct_pattern_index(function_id);
    agent.construct_property_patterns[index] = Some((this_writes.0 as u8, this_writes.1));
}
/// The read-side array-element value cache entry (Cut 35 slice 13): the
/// cached value of `array[index]` at the array's generation for a spilled
/// (non-dense) plain Array — dense arrays read their element buffer directly
/// and neither consult nor fill this cell. A generation match means no
/// own-property change since the read (slice 11 bumps every mutation,
/// including in-place element writes; `spill_dense_array` also bumps, so a
/// dense-era cell cannot validate once spilled), so the value is current
/// without re-borrowing the property vector.
#[derive(Clone, Copy)]
pub(crate) struct ArrayElementValueCell {
    pub id: u64,
    pub index: u64,
    pub generation: u32,
    pub value: Value,
}

impl Trace for ArrayElementValueCell {
    fn trace(&self, visit: &mut dyn FnMut(GcAny)) {
        self.value.trace(visit);
    }
}

/// The array-length cache entry (Cut 35 slice 13): the cached length of a
/// plain Array at its generation — the for-of fast path re-reads the length
/// every step, and a generation match skips the property-vector borrow and
/// the number conversion.
pub(crate) struct ArrayLengthCell {
    pub id: u64,
    pub generation: u32,
    pub length: u64,
}
/// The write-side chain-cache entry (Cut 22): (prototype id, key atom,
/// walked-chain length, per-link generations).
pub(crate) type MemberStoreCell = (u64, crux::AtomId, u32, [u32; 4]);
/// The read-side value-cache entry (Cut 35 slice 11): the cached value of
/// `object.name` at the object's generation — a generation match means no
/// own-property change since the read (every mutation path bumps,
/// including `set_key`'s in-place value update), so the value is current
/// without re-borrowing the property vector. `#[repr(C)]` with all-scalar
/// fields so the compiled `GetMemberName` probe reads them at fixed
/// offsets (`offset_of!`).
#[repr(C)]
#[derive(Clone, Copy)]
pub struct MemberValueCell {
    pub id: u64,
    pub name: crux::AtomId,
    pub generation: u32,
    pub value: Value,
}

impl MemberValueCell {
    /// An empty cell: `id` is an impossible object id, so the compiled
    /// probe's validation never matches it and the read falls to the full
    /// Get.
    pub(crate) const fn empty() -> Self {
        Self {
            id: u64::MAX,
            name: 0,
            generation: 0,
            value: Value::Undefined,
        }
    }
}

/// The direct-mapped size of the string-key → atom cache (the computed-read
/// cell table). Boxed on the Agent, so the count costs no hot-struct space.
pub const COMPUTED_READ_CELLS: usize = 64;

/// The multiplicative hash applied to a key Value's bits for the
/// computed-read cell index (see [`computed_read_cell_index`]). A plain
/// `bits & 63` reads only the box address's low bits — 64 slots from six
/// address bits — which collides for the handful of keys one object holds
/// (measured: a five-key switch loop lost two of five keys to aliasing),
/// so the index mixes all 64 bits and keeps the high ones, the same
/// discipline as `leaf_record_slot`.
pub const COMPUTED_READ_INDEX_MUL: u64 = 0x9E37_79B9_7F4A_7C15;
/// The shift applied after [`COMPUTED_READ_INDEX_MUL`] (the high bits carry
/// the mix; the low bits are the alignment-zero payload).
pub const COMPUTED_READ_INDEX_SHIFT: u32 = 40;

/// The computed member read's key cache (G8): `o[k]` for a String `k`, mapping
/// the key Value's identity to its interned atom so the compiled probe can run
/// BEFORE the key is converted — a monomorphic `o[k]` loop then resolves the
/// name with no `intern` and no helper (`GetMemberComputed` measured 35 ns/read
/// with a helper per read against 7 ns for the equivalent named `.a` read whose
/// machine probe hits, 2026-09-28).
///
/// This cell deliberately does NOT cache a VALUE. An in-place value write
/// (`JsObject::write_data_property_slot`, the JIT's `SetMemberSlot`) does not
/// bump the receiver's generation — it refreshes `member_value_cells` instead
/// (see the `set_key`/`write_data_property` notes) — so a value cached here
/// would go stale on the next store. The compiled probe instead takes the atom
/// from this cell and reads the value from `member_value_cells`, whose
/// invalidation the store paths already maintain. Both the key box and the
/// interned atom are immutable (strings are immutable; the interner is
/// append-only), so this cell never needs invalidation. `#[repr(C)]` so the
/// compiled probe reads it at fixed offsets; the key box is traced so its
/// identity stays live.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct ComputedReadCell {
    pub key: Value,
    pub atom: crux::AtomId,
}

impl ComputedReadCell {
    /// An empty cell: `key` is `undefined` (bits 0), which no String key's bits
    /// can equal, so the compiled probe's validation never matches and the read
    /// falls to the full Get.
    pub(crate) const fn empty() -> Self {
        Self {
            key: Value::Undefined,
            atom: 0,
        }
    }
}

/// The direct-mapped slot for a computed read, mirrored by the compiler's probe
/// (`emit_element_read`) and pinned by
/// `the_emitter_and_runtime_computed_read_slots_agree`: the key's Value bits
/// hashed by [`COMPUTED_READ_INDEX_MUL`]/[`COMPUTED_READ_INDEX_SHIFT`]. A box
/// means one atom for every receiver, so the cell is shared across receivers.
pub fn computed_read_cell_index(key_bits: u64) -> usize {
    (key_bits.wrapping_mul(COMPUTED_READ_INDEX_MUL) >> COMPUTED_READ_INDEX_SHIFT) as usize
        & (COMPUTED_READ_CELLS - 1)
}

impl Trace for ComputedReadCell {
    fn trace(&self, visit: &mut dyn FnMut(GcAny)) {
        // The key box is what makes the identity match sound, so it must stay
        // live while the cell does.
        self.key.trace(visit);
    }
}

/// `MemberWriteCell::field` value when no map-pinned field is recorded:
/// the object was dictionary-mode or its map did not describe the key when
/// the cell was recorded (a vector-only property).
pub(crate) const MEMBER_WRITE_FIELD_NONE: u8 = u8::MAX;

/// Encode a map-pinned descriptor offset into a store cell's `u8` `field`:
/// offsets below `u8::MAX` (the `MEMBER_WRITE_FIELD_NONE` sentinel) fit.
/// A map describing a key at or above it records no pinned field (the
/// direct own-data fallback serves those warm stores). A pinned field below
/// `INLINE_FIELDS` is an in-object mirror; at or above it the field equals
/// the key's map-pinned vector slot (written by the store itself).
pub(crate) fn encode_pinned_field(offset: usize) -> u8 {
    match u8::try_from(offset) {
        Ok(field) if field != MEMBER_WRITE_FIELD_NONE => field,
        _ => MEMBER_WRITE_FIELD_NONE,
    }
}

/// The number of shape-keyed store cells ([`MemberMapWriteCell`], L2): the
/// same direct-mapped capacity as the (id, name) write table. Power of two
/// so the index is a mask.
pub(crate) const MEMBER_MAP_WRITE_CELLS: usize = MEMBER_WRITE_CELLS;

/// The write-side value-cache entry (L1a warm-store fast path): (id,
/// name, generation, slot) — "at this generation, `name` is an own
/// writable data property of `id` at property-vector `slot`". A member
/// write whose (id, name, generation) match stores directly at the slot
/// — no [[Set]] re-derivation. Sound because an own writable data
/// property shadows the entire chain (spec 7.3.3 step 3 — the chain is
/// consulted only when the own property is absent), so no setter
/// tracking is needed, and the slice-11 discipline (every own-property
/// mutation bumps the generation, including in-place `set_key`) makes a
/// generation match pin the recorded slot's content.
///
/// L1c: the cell also records the map pin of the property — the (map id,
/// descriptor offset) assigned by the object's map (see
/// `JsObject::map_store_field`) — so a warm write mirrors the in-object
/// value at the pinned offset without re-scanning the map's descriptors
/// (an offset at or above `INLINE_FIELDS` equals the recorded vector slot,
/// which the write already stored). The same generation gate pins the map
/// (every structural change — define, delete, accessor conversion, map
/// transition — bumps), and a map id pins its descriptor layout (maps are
/// immutable after creation). `map_id` is 0 and `field` is
/// `MEMBER_WRITE_FIELD_NONE` when no pin is recorded.
#[derive(Clone, Copy)]
pub(crate) struct MemberWriteCell {
    pub id: u64,
    pub name: crux::AtomId,
    pub generation: u32,
    pub slot: usize,
    /// The map id whose descriptors assign the pinned offset (`field`), 0
    /// when no pin is recorded (a dictionary-mode or vector-only property).
    pub map_id: u64,
    /// The map-pinned descriptor offset, or `MEMBER_WRITE_FIELD_NONE` when
    /// no pin is recorded (a dictionary-mode or vector-only property).
    pub field: u8,
}

/// The shape-keyed store cell (L2): `(map id, name)` -> the property's
/// vector slot and map-pinned field, valid for ANY ordinary object whose
/// CURRENT map is `map_id`. A map id pins the descriptor layout (maps are
/// immutable after creation; a structural change transitions the object off
/// the map or drops it), so a hit needs no per-object identity or
/// generation — a store loop over any number of same-shape instances is
/// O(1), where the (id, name)-keyed `member_write_cells` table thrashes
/// once the object working set exceeds its size. Probed only after the
/// (id, name) cell misses, and recorded only for keys the map describes: a
/// vector-only (spilled or non-transitionable) property is NOT map-pinned —
/// two objects can share a live map yet hold different vectors after it, so
/// their slot for such a key is per-object and only the (id, name) cell is
/// safe. For a map-described key the slot IS the descriptor ordinal on
/// every instance (the L1c transition discipline), so one cell serves the
/// whole shape.
#[derive(Clone, Copy)]
pub(crate) struct MemberMapWriteCell {
    pub map_id: u64,
    pub name: crux::AtomId,
    pub slot: usize,
    /// The map-pinned descriptor offset: below `INLINE_FIELDS` the in-object
    /// field the write mirrors; at or above it the offset equals `slot` (the
    /// vector write is the store). Never `MEMBER_WRITE_FIELD_NONE`: only
    /// map-described keys are recorded, so the pinned field is always real.
    pub field: u8,
}

/// The prototype-chain read cache (2026-09-01): the RESOLUTION of
/// `(receiver id, name)` found on the prototype chain — re-validated by
/// the receiver's generation (an own property appearing on the receiver
/// bumps it) and each cached link's (id, generation) (a link's own
/// mutation or a proto replacement bumps a generation). Deeper links
/// than the found one cannot shadow its own data property, so the probe
/// never walks past the cached links. `links[0]` is the receiver's
/// prototype; `link_count` is 1 when the property is on the first link,
/// 2 when on the second. The VALUE is deliberately NOT cached: a chain
/// hit re-reads the found property live (through the found link's member
/// value cell when warm, else the recorded vector `slot`), so a value
/// write to the found link's own property — a warm store that must not
/// bump the link's generation under the L1c record discipline — is always
/// observed (the slot is stable while the link's generation is unchanged,
/// which the walk validates). `epoch` is the `PROTOTYPE_EPOCH` at which the
/// links were last validated: while it still matches the live epoch no
/// prototype link was reassigned and no registered prototype had a
/// structural change, so the recorded links are still current and the
/// interpreter skips the walk (it still re-reads the value live). All-scalar;
/// no trace edges.
/// Field order is load-bearing: `link_count` then `epoch` fill the 4-byte
/// gap before `links`, keeping `links` at offset 32 and the whole cell at
/// exactly 64 bytes (one cache line). `slot` is the found property's vector
/// slot (a `u32`, refused when it would overflow — a vector never approaches
/// that bound).
#[repr(C)]
#[derive(Clone, Copy)]
pub struct MemberChainCell {
    pub id: u64,
    pub name: crux::AtomId,
    pub generation: u32,
    pub slot: u32,
    pub link_count: u8,
    pub epoch: u64,
    pub links: [(u64, u32); 2],
}

const _: () = assert!(std::mem::size_of::<MemberChainCell>() == 64);

impl MemberChainCell {
    /// An empty cell: map ids start at 1, so 0 never matches the compiled
    /// probe's live map id, and the prototype epoch starts at 1, so 0 never
    /// matches a live epoch either.
    pub(crate) const fn empty() -> Self {
        Self {
            id: 0,
            name: 0,
            generation: 0,
            slot: 0,
            link_count: 0,
            epoch: 0,
            links: [(0, 0); 2],
        }
    }
}

/// Part B, B5.2: map-keyed read-cell cache `(map_id, name) → slot` — the
/// fast path for fresh objects whose map describes the property: a map id
/// pins the descriptor layout, so a match is valid for ANY ordinary object
/// whose CURRENT map is `map_id` — no per-object identity or generation. The
/// offset addresses the object's own `in_fields` (shared map, per-object
/// storage). `#[repr(C)]` with all-scalar fields so the compiled
/// `GetMemberName` probe reads the shared cells at fixed offsets
/// (`offset_of!`), mirroring `MemberValueCell`; `empty()`'s impossible map
/// id never matches.
///
/// The `clean`/`proto_id`/`proto_gen` fields gate the compiled vector-free
/// FILL (a fresh define, unlike the read the other fields serve): a
/// map-described key whose field is an unwritten hole is spec-absent, so
/// [[Set]] must consult the prototype chain (an accessor/non-writable there
/// blocks or redirects the define). The interpreter records `clean` only
/// after its chain-verified fill (`fast_fresh_store`), together with the
/// receiver's direct prototype (id, generation); the machine fill re-checks
/// that the fill-time receiver's direct prototype is the same, unchanged
/// object before writing the field inline. A mutation of the direct
/// prototype (an accessor conversion, a defineProperty) bumps its
/// generation and declines the fill to the exact helper.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct MemberMapCell {
    pub map_id: u64,
    pub name: crux::AtomId,
    pub slot: usize,
    /// 1 when the cell was recorded by a chain-verified fill (the receiver's
    /// prototype chain held no accessor/non-writable for `name`); 0 for a
    /// read-record, which never validates the chain.
    pub clean: u32,
    /// The recording receiver's direct prototype id (0 when it had none).
    pub proto_id: u64,
    /// The recording receiver's direct prototype generation.
    pub proto_gen: u32,
    /// Whether the descriptor is writable. A map id pins its descriptor
    /// layout AND attributes (maps are immutable), so this is valid for every
    /// instance of the shape. The compiled vector-free UPDATE gate
    /// (an in-place `in_fields` write of a written, writable field) reads it;
    /// a non-writable descriptor declines to the exact helper.
    pub writable: u32,
    /// The map's descriptor count. Only map-described ordinals can hold a
    /// written field (the map is immutable for its id), so every field at or
    /// above this is still the hole `init_ordinary` left; the compiled fill
    /// gate bounds its higher-field scan by it instead of always loading all
    /// `INLINE_FIELDS` slots.
    pub count: u32,
}

impl MemberMapCell {
    /// An empty cell: `map_id` is impossible (map ids start at 1), so the
    /// compiled probe's validation never matches it and the read falls
    /// through to the descriptor scan.
    pub(crate) const fn empty() -> Self {
        Self {
            map_id: u64::MAX,
            name: 0,
            slot: 0,
            clean: 0,
            proto_id: 0,
            proto_gen: 0,
            writable: 0,
            count: 0,
        }
    }
}

impl Trace for MemberValueCell {
    fn trace(&self, visit: &mut dyn FnMut(GcAny)) {
        self.value.trace(visit);
    }
}

/// The direct-mapped global-var cell count: a power of two so the cache
/// index is a mask. Bigger than the member cells because a script's
/// top-level names (`n`, `i`, `s`, ...) all probe this table; a collision
/// evicts and the reference path re-resolves. `pub` so the jit crate's
/// inline global fast path can index the same table.
pub const GLOBAL_CELLS: usize = 256;

/// The direct-mapped leaf-inline cache (Cut 34): the per-function data
/// `do_call_fast` needs to run a leaf inline — the compiled ir, strictness,
/// and (for a leaf that reads an environment) the closure env — keyed by
/// function id. Function ids are never reused, so a hit needs no generation
/// check. Sized so a megamorphic call site — many leaf callees through one
/// call step — keeps their records live: the compiled hit path's env lane
/// re-derives a leaf's closure env through this cache on every call (G15), so
/// a table smaller than the site's callee count sends each call to the
/// `ecma_functions` table instead. Boxed so the Agent's hot-field cache
/// footprint stays small (the Cut 27 lesson: an inline copy regressed the leaf
/// path).
pub(crate) const LEAF_CACHE: usize = 256;

/// One atom→boxed-string cache cell: the atom it holds and the box its string
/// was materialized into (see `Agent::atom_string_value`).
pub(crate) type AtomStringCell = std::cell::Cell<Option<(crux::AtomId, crux::Value)>>;

/// The direct-mapped atom→boxed-string cells (see
/// [`crate::agent::Agent::atom_string_value`]): `SetFunctionName` and
/// object-literal naming spell the same name on every evaluation of a site,
/// and each one boxed a fresh `JsString` for it.
pub(crate) const ATOM_STRING_CELLS: usize = 64;

/// One enumerable-key cache cell: the object it was filled for, the generation
/// it was filled at, and that object's enumerable own string keys as
/// ready-made JS values.
///
/// Only an `ObjectKind::Ordinary` object is cached, and only its *keys* — the
/// property vector is the whole key set for that kind, and every mutation that
/// can add, remove, reorder or re-classify a key bumps the object's generation
/// (`set_key`, `define_property_key`, `define_fresh`, `delete_key`,
/// `map_add_property_cell`), so a generation match validates the list. That is
/// what lets `Object.keys` hand out the same string values on every call
/// instead of allocating one per key: strings are immutable and primitives
/// have no identity, so sharing them is unobservable.
///
/// The values are traced through the cell: they live in a Rust-heap `Rc`, which
/// the collector cannot see on its own.
pub(crate) struct EnumKeyCell {
    pub id: u64,
    pub generation: u32,
    pub keys: std::rc::Rc<[Value]>,
}

impl Trace for EnumKeyCell {
    fn trace(&self, visit: &mut dyn FnMut(GcAny)) {
        for key in self.keys.iter() {
            key.trace(visit);
        }
    }
}

/// The enumerable-key cache size (a direct-mapped table over object ids).
pub(crate) const ENUM_KEY_CELLS: usize = 64;

/// The same enumerable-key values keyed by the base's SHAPE (live map id)
/// instead of its identity: the identity cell above can never hit for a fresh
/// object, which is what `Object.keys` sees inside a loop. The gate and the
/// soundness argument are [`described_shape_map`]'s.
pub(crate) struct EnumKeyShapeCell {
    pub map_id: u64,
    pub keys: std::rc::Rc<[Value]>,
}

impl Trace for EnumKeyShapeCell {
    fn trace(&self, visit: &mut dyn FnMut(GcAny)) {
        for key in self.keys.iter() {
            key.trace(visit);
        }
    }
}

/// A cached same-stack record: everything `try_push_inline_call` reads out of
/// the `ecma_functions` map, resolved once per body. A body enters this table
/// only after passing every gate the lane needs (the record's resumable/class
/// flags and `same_stack_eligible`), so an entry's presence IS the verdict —
/// and function ids are never reused, so a hit needs no generation check, the
/// same rule `leaf_cache` follows.
#[derive(Clone)]
pub(crate) struct SameStackEntry {
    pub ir: std::rc::Rc<CompiledBody>,
    pub environment: EnvRef,
    pub realm: Handle<crate::realm::Realm>,
    pub strict: bool,
    /// The body's own text, which the frame this call pushes runs
    /// ([`EcmaFunction::parse_text`]).
    pub parse_text: Option<std::rc::Rc<JsString>>,
}

impl Trace for SameStackEntry {
    fn trace(&self, visit: &mut dyn FnMut(GcAny)) {
        // `ir` is native `Rc` data whose `Step` constants hold no GC edges (see
        // `LeafEntry::trace`); the rest are handles.
        self.environment.trace(visit);
        self.realm.trace(visit);
        self.parse_text.trace(visit);
    }
}

/// The same-stack record cache: function id -> [`SameStackEntry`]. Sized like
/// `LEAF_CACHE`, and for the same reason — a megamorphic recursion or call
/// step must keep its callees' records live, or every call falls back to the
/// HashMap this exists to skip.
pub(crate) const SAME_STACK_CACHE: usize = 256;

/// The direct-mapped installed-builtin handler cache (Cut 81): function id
/// -> the agent-dependent builtin's native handler, populated lazily from
/// the thread-local `BUILTIN_HANDLERS` registry on a miss. Registrations
/// happen once at realm bootstrap and never change, so a filled cell is
/// never stale (mirrors `leaf_cache`); ids are never reused, so a hit needs
/// no generation check. Boxed per the Cut 27 lesson.
pub(crate) const BUILTIN_HANDLER_CELLS: usize = 128;

/// A cached leaf-inline record: everything the inline call path reads off
/// the `ecma_functions` record, captured so the per-call table lookup is
/// skipped on a hit.
#[derive(Clone)]
pub(crate) struct LeafEntry {
    pub ir: std::rc::Rc<CompiledBody>,
    pub strict: bool,
    /// The function's [[Environment]], kept only when the leaf reads an
    /// environment (`CompiledBody::leaf_uses_env`).
    pub environment: Option<EnvRef>,
    /// The certified base-constructor leaf verdict (Cut 35 slice 15): the
    /// `Construct` step shares the leaf cache, so a construct-inlineable
    /// callee skips the `ecma_functions` table lookup it paid per
    /// construct.
    pub construct_inline: bool,
}

impl Trace for LeafEntry {
    fn trace(&self, visit: &mut dyn FnMut(GcAny)) {
        // `ir` is native `Rc` data — `Step`'s constants (flat strings,
        // bigints, primitives) hold no GC edges — so only the env is traced.
        self.environment.trace(visit);
    }
}

/// The global call-site leaf cache entry (Cut 35 slice 12): a resolved
/// [`LeafEntry`] for a stable global callee, valid while the global object
/// keeps its identity and generation (every global-object mutation bumps,
/// slice 11). The compiler's never-assigned + no-call-like-args guard makes
/// the callee stable for the script's duration, so the per-call
/// cell-load/kind/realms/lookup validation chain is skipped on a hit.
pub(crate) struct GlobalLeafCell {
    pub name: crux::AtomId,
    pub global_id: u64,
    pub global_generation: u32,
    pub entry: LeafEntry,
}

impl Trace for GlobalLeafCell {
    fn trace(&self, visit: &mut dyn FnMut(GcAny)) {
        self.entry.trace(visit);
    }
}

/// The slot-callee leaf cache entry (Cut 35 slice 12): a resolved
/// [`LeafEntry`] for a frame-slot callee (a certified-value var holding a
/// certified closure). The slot's current value is validated by its heap
/// payload — the same closure keeps the same allocation — and the held
/// `callee` keeps that closure alive, so a payload match means the cached
/// entry (ir + closure env) is exactly the callee's. The slot index is the
/// direct-mapped key; a different body's same-index slot misses on the
/// payload.
pub(crate) struct SlotLeafCell {
    pub payload: u64,
    /// Held for its drop side effect: the strong ref keeps the callee's
    /// closure allocation alive, so its payload can never be reused while
    /// the cache entry exists (the payload compare is then exact). Never
    /// read.
    #[allow(dead_code)]
    pub callee: Value,
    pub entry: LeafEntry,
}

/// A call site's negative leaf verdict: this exact callee is not
/// leaf-inlineable (a non-leaf `EcmaScript` body, a builtin, a bound
/// function). Kept in its own table so the positive cell's hot path is
/// untouched; the verdict is a property of the function record, and ids are
/// never reused. The held `callee` pins the payload, so a recycled address
/// cannot match a stale entry.
#[derive(Clone, Copy)]
pub(crate) struct NotLeafCell {
    pub payload: u64,
    #[allow(dead_code)]
    pub callee: Value,
}

impl Trace for NotLeafCell {
    fn trace(&self, visit: &mut dyn FnMut(GcAny)) {
        self.callee.trace(visit);
    }
}

impl Trace for SlotLeafCell {
    fn trace(&self, visit: &mut dyn FnMut(GcAny)) {
        self.callee.trace(visit);
        self.entry.trace(visit);
    }
}

/// The direct-mapped slot-callee leaf cache size (Cut 35 slice 12): a
/// power of two so the index is a mask. The upper half serves value callees
/// (`fns[i](x)` and other calls whose callee arrives on the stack), so it
/// must hold a call site's cycling callee set. 256 still thrashed the
/// 64-closure bench (7 calls in 8 missed, the set colliding into a handful of
/// cells) and sent every miss through `fast_call_core`'s full lookup and a
/// cache rewrite; 1024 holds the set and the leaf hit becomes the whole call.
pub(crate) const SLOT_LEAF_CELLS: usize = 1024;
