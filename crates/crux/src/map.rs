//! Map (hidden class / shape descriptor).
//!
//! Part B: map-based object model. A Map describes the shape of an object —
//! its property descriptors (name, storage slot, attributes), prototype, and
//! the transition tree to child maps created by adding new properties.
//!
//! Two objects with the same shape share one Map. Maps are immutable shapes;
//! mutations fork to a child map via the transition tree.
//!
//! Descriptors own their storage slot offsets. A data descriptor consumes one
//! slot (its value); an accessor descriptor consumes two slots, the getter
//! followed by the setter. Slots are assigned sequentially as descriptors are
//! added, so on a data-only map a descriptor's slot equals its ordinal, and
//! every existing data-only shape keeps the ordinal layout.
//!
//! A descriptor's slot addresses the object's per-map storage: slots below
//! `INLINE_FIELDS` index the in-object `in_fields` mirror; slots at or above
//! it index the object's property vector at the same position (a map describes
//! every default-attributes key, so for any object carrying the map those keys
//! occupy the vector prefix in descriptor order — see `JsObject`'s transition
//! discipline).

use std::cell::{Cell, OnceCell};
use std::collections::HashMap;
use std::hash::BuildHasherDefault;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::handle::Handle;
use crate::heap::{FxHasher, GcAny, Trace};
use crate::object::{INLINE_FIELDS, JsObject};
use crate::property::PropertyKey;
use crate::string::AtomId;

/// A map descriptor's property attributes and kind.
///
/// Attributes are stored as a bitmask: bit 0 = writable, bit 1 = enumerable,
/// bit 2 = configurable (matching PropertyDescriptor semantics), bit 3 =
/// accessor. An accessor descriptor's storage is a getter/setter pair rather
/// than a data value: `MapAttrs::accessor` sets the flag, and an accessor is
/// never writable.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct MapAttrs(u8);

impl MapAttrs {
    const WRITABLE: u8 = 1 << 0;
    const ENUMERABLE: u8 = 1 << 1;
    const CONFIGURABLE: u8 = 1 << 2;
    const ACCESSOR: u8 = 1 << 3;

    pub const fn new(writable: bool, enumerable: bool, configurable: bool) -> Self {
        Self(
            ((writable as u8) * Self::WRITABLE)
                | ((enumerable as u8) * Self::ENUMERABLE)
                | ((configurable as u8) * Self::CONFIGURABLE),
        )
    }

    /// Attributes of an accessor property (`{ get, set }`). Accessors are
    /// never writable; `writable()` stays false for them.
    pub const fn accessor(enumerable: bool, configurable: bool) -> Self {
        Self(
            Self::ACCESSOR
                | ((enumerable as u8) * Self::ENUMERABLE)
                | ((configurable as u8) * Self::CONFIGURABLE),
        )
    }

    pub fn writable(self) -> bool {
        self.0 & Self::WRITABLE != 0 && !self.is_accessor()
    }

    pub fn enumerable(self) -> bool {
        self.0 & Self::ENUMERABLE != 0
    }

    pub fn configurable(self) -> bool {
        self.0 & Self::CONFIGURABLE != 0
    }

    /// Whether this descriptor is an accessor (`get`/`set`) rather than a data
    /// property. An accessor consumes two storage slots (getter, then setter).
    pub fn is_accessor(self) -> bool {
        self.0 & Self::ACCESSOR != 0
    }
}

/// One stored descriptor: the key, its storage slot, and its attributes.
///
/// `slot` is assigned when the descriptor is added: the map's running slot
/// count, which advances by 1 for a data descriptor and by 2 for an accessor
/// descriptor (getter slot then setter slot). On a data-only map `slot` equals
/// the descriptor's ordinal.
#[derive(Debug, Clone)]
struct Descriptor {
    key: PropertyKey,
    slot: u32,
    attrs: MapAttrs,
}

type DescriptorIndex = HashMap<AtomId, usize, BuildHasherDefault<FxHasher>>;
type CompositeCache = HashMap<Box<[AtomId]>, Handle<Map>, BuildHasherDefault<FxHasher>>;

/// Direct-mapped slots for a small map's string-key lookup. `find_atom`
/// indexes this table by a multiplicative hash of the atom; an occupied slot
/// names the first descriptor that hashed there. A collision or duplicate key
/// falls back to the linear descriptor scan, so the table is only a hint and
/// never changes which ordinal `find` reports.
const SMALL_LOOKUP_SLOTS: usize = 32;

/// Maps with at most this many descriptors answer `find`/`field_offset` with
/// the inline small-index table plus a linear fallback scan instead of
/// allocating and probing a lazy hash index. The common hot shapes (argument
/// objects, freshly constructed objects) have only a handful of descriptors,
/// where the inline table avoids the per-map hash-table allocation.
const SMALL_MAP_LINEAR_SCAN_LIMIT: usize = 8;

/// Number of recent transition edges a map remembers inline. A define loop
/// asks each parent for the same small set of children repeatedly; a few
/// slots cover the common variants (e.g. different argument counts) without
/// the single-entry cache thrashing across them.
const TRANSITION_CACHE_CAP: usize = 4;

/// Slots in the direct-indexed Arguments shape cache. The mapped form carries
/// `count` indices plus `length` and `callee`, so its count ranges over
/// `0..=INLINE_FIELDS - 2`; the unmapped form carries indices plus `length`,
/// so its count ranges over `0..=INLINE_FIELDS - 1`. The cache is lazily
/// allocated on the canonical Arguments empty map only, so its size is
/// bounded by the inline field area rather than by the number of shapes a
/// program can create.
const MAPPED_ARGUMENTS_SHAPES: usize = INLINE_FIELDS - 1;
const UNMAPPED_ARGUMENTS_SHAPES: usize = INLINE_FIELDS;
const ARGUMENTS_SHAPE_SLOTS: usize = MAPPED_ARGUMENTS_SHAPES + UNMAPPED_ARGUMENTS_SHAPES;

/// A map (V8 hidden class): the shape of objects that share this map.
///
/// Maps are heap-allocated and identity-compared. Two objects with the same
/// shape share one Map.
///
/// Descriptors own their storage slots. Data descriptors consume one slot
/// each; accessor descriptors consume two (getter then setter). Slots start at
/// 0 and are assigned sequentially, so on a data-only map a descriptor's slot
/// is its ordinal. `slot_count` is the map's total slot usage, and each
/// descriptor's `slot` is the offset of its first slot.
///
/// `repr(C)` orders the fields so `id` stays at its compiled `MAP_ID_OFFSET`
/// (216 on 64-bit) and the payload stays 288 bytes (the 304-byte GcBox arena
/// class).
#[repr(C)]
pub struct Map {
    /// Ordered property descriptors. Each descriptor carries the storage slot
    /// it owns; a slot below `INLINE_FIELDS` indexes the in-object `in_fields`
    /// mirror, and a slot at or above it indexes the object's property vector.
    /// A data descriptor owns one slot (`slot`), an accessor descriptor owns
    /// two (`slot` for the getter, `slot + 1` for the setter).
    descriptors: Vec<Descriptor>,
    /// Recent transition edges in least-recently-used order (slot 0 is most
    /// recent), probed before `transitions` for both string and symbol keys.
    /// A define loop rebuilds one shape sequence per iteration, so each parent
    /// map is asked for the same child on every iteration; the HashMap probe
    /// (an FxHash of the whole key plus a control-byte match) is pure overhead
    /// on that repeat, and a map forks exactly the children its shape
    /// supports. A hit moves to slot 0; a miss inserts at slot 0 and shifts
    /// the rest right, so the least-recently-used entry falls off the end. The
    /// entries keep their child and key handles alive (they are also held by
    /// `transitions`, and are traced below).
    transition_cache: [Option<TransitionChild>; TRANSITION_CACHE_CAP],
    /// Transition tree: (property name, attributes) → child map created when
    /// a property with exactly those attributes is added. The attributes are
    /// part of the shape: two defines of the same key with different
    /// w/e/c sets (a `{ constructor: 1 }` literal vs a function prototype's
    /// non-enumerable `constructor`) must fork DIFFERENT child maps — a
    /// key-only cache silently reuses the first define's attributes, which
    /// the descriptor-serving read paths then report for the second object.
    /// Fx-hashed (Cut 66): the closure-creation path forks the
    /// function/prototype shapes per property append, and the keys are atom
    /// ids / symbol pointers — not attacker-controlled.
    transitions: HashMap<(PropertyKey, MapAttrs), Handle<Map>, BuildHasherDefault<FxHasher>>,
    /// Batch composite transitions (G3): a literal key list → the FINAL child
    /// shape, so a literal resolves with one lookup instead of one per key.
    /// Boxed lazily because most maps never record a composite transition.
    composite: Option<Box<CompositeCache>>,
    /// Lazy string-key lookup index: atom → the ordinal of the first
    /// descriptor with that key in `descriptors`. Only built on a map with
    /// more than `SMALL_MAP_LINEAR_SCAN_LIMIT` descriptors (small maps use
    /// `small_index`); cleared whenever descriptors change; forks start empty.
    /// Symbol keys are absent here and keep the linear descriptor scan.
    descriptor_index: OnceCell<Box<DescriptorIndex>>,
    /// Prototype of objects described by this map.
    prototype: Option<Handle<JsObject>>,
    /// Back-pointer to the parent map in the transition tree.
    back_pointer: Option<Handle<Map>>,
    /// Unique identity for this map.
    id: u64,
    /// Direct-indexed Arguments shapes keyed by `(mapped, count)` and
    /// allocated lazily on the canonical Arguments empty map. The cache is
    /// meaningful only on that map: the key list is fully determined by the
    /// pair (indices `0..count`, then `length`, then `callee` for the mapped
    /// form), so the common creation path is an array load instead of hashing
    /// an atom slice. The entries are traced below and each child reaches this
    /// map through `back_pointer`; a new map is allocated only when the first
    /// arguments shape is cached.
    arguments_shapes: Option<Box<[Option<Handle<Map>>; ARGUMENTS_SHAPE_SLOTS]>>,
    /// Generation counter: bumped when this map's shape changes.
    generation: Cell<u32>,
    /// Direct-mapped hint table for small-map string-key lookups (see
    /// `SMALL_LOOKUP_SLOTS`). Zero is empty; otherwise the value is
    /// `ordinal + 1`.
    small_index: [u8; SMALL_LOOKUP_SLOTS],
    /// Which key collections hold a `PropertyKey::Symbol` (the only variant
    /// that is a GC edge; `String` keys are interned atoms with no heap
    /// edge). Kept in the padding bytes so the payload layout and id offset
    /// are unchanged; the trace skips an entire key scan when its bit is
    /// clear, which is the common case for every map in a real program.
    symbol_keys: u8,
    /// Total storage slots this map's descriptors consume: one per data
    /// descriptor, two per accessor descriptor. The next `add_descriptor`
    /// assigns its slot from this count. Also kept in the former padding bytes
    /// so the payload stays 288 bytes and `id` keeps its offset.
    slot_count: u32,
    /// Padding that keeps the payload at 288 bytes (the 304-byte GcBox arena
    /// class) while preserving the compiled `Map::id` offset.
    _reserved: [u8; 12],
}

/// A cached transition edge (see `Map::transition_cache`).
#[derive(Debug)]
pub struct TransitionChild {
    pub key: PropertyKey,
    pub attrs: MapAttrs,
    pub child: Handle<Map>,
}

/// Global monotonic counter for map identities.
static MAP_ID_COUNTER: AtomicU64 = AtomicU64::new(1);

/// The byte offset of `Map::id` inside the map box's data region. The JIT's
/// inline shape read loads a `Handle<Map>` from the object's `map` cell,
/// adds `GCBOX_DATA_OFFSET` to reach the map data, and reads the id at this
/// offset — the machine shape-compare pins the descriptor layout on the id.
/// `pub` because the `id` field itself is private.
pub const MAP_ID_OFFSET: usize = std::mem::offset_of!(Map, id);

impl PartialEq for Map {
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id
    }
}
impl Eq for Map {}

/// Bits of [`Map::symbol_keys`]: which key collections of a map hold a
/// `PropertyKey::Symbol` edge. String keys are `AtomId`s with no heap edge, so
/// a map without symbols can skip its descriptor/transition key scans.
const SYMBOL_DESCRIPTOR_KEY: u8 = 1 << 0;
const SYMBOL_TRANSITION_KEY: u8 = 1 << 1;
const SYMBOL_CACHE_KEY: u8 = 1 << 2;

#[cfg(test)]
thread_local! {
    /// Number of descriptor-key scans a test thread's `Map::trace` ran
    /// (regression counter: a string-only map must skip the scan).
    static MAP_DESCRIPTOR_KEY_SCANS: std::cell::Cell<usize> =
        const { std::cell::Cell::new(0) };
}

impl Trace for Map {
    fn trace(&self, visit: &mut dyn FnMut(GcAny)) {
        if let Some(proto) = self.prototype {
            proto.trace(visit);
        }
        // Descriptor and transition keys are `PropertyKey`s; the Symbol
        // variant holds a GC handle, so the keys are heap edges too. The
        // per-collection flag avoids the key scan (and the per-descriptor
        // symbol check) when the map has only atom keys.
        if self.symbol_keys & SYMBOL_DESCRIPTOR_KEY != 0 {
            #[cfg(test)]
            MAP_DESCRIPTOR_KEY_SCANS.with(|count| count.set(count.get() + 1));
            for entry in &self.descriptors {
                if let PropertyKey::Symbol(symbol) = &entry.key {
                    symbol.trace(visit);
                }
            }
        }
        for ((key, _attrs), child) in &self.transitions {
            if self.symbol_keys & SYMBOL_TRANSITION_KEY != 0
                && let PropertyKey::Symbol(symbol) = key
            {
                symbol.trace(visit);
            }
            child.trace(visit);
        }
        if let Some(composite) = &self.composite {
            for child in composite.values() {
                child.trace(visit);
            }
        }
        if let Some(cache) = &self.arguments_shapes {
            for child in cache.iter().flatten() {
                child.trace(visit);
            }
        }
        for cached in self.transition_cache.iter().flatten() {
            if self.symbol_keys & SYMBOL_CACHE_KEY != 0
                && let PropertyKey::Symbol(symbol) = &cached.key
            {
                symbol.trace(visit);
            }
            cached.child.trace(visit);
        }
        if let Some(bp) = self.back_pointer {
            bp.trace(visit);
        }
    }
}

impl Map {
    /// Create a new map describing a prototype-less object.
    pub fn new_empty(prototype: Option<Handle<JsObject>>) -> Handle<Self> {
        Self::new(prototype, None)
    }

    /// Create a new map with a back-pointer to its parent.
    pub fn new(
        prototype: Option<Handle<JsObject>>,
        back_pointer: Option<Handle<Map>>,
    ) -> Handle<Self> {
        Handle::new(Self {
            id: MAP_ID_COUNTER.fetch_add(1, Ordering::Relaxed),
            descriptors: Vec::new(),
            descriptor_index: OnceCell::new(),
            prototype,
            transitions: HashMap::default(),
            composite: None,
            arguments_shapes: None,
            back_pointer,
            generation: Cell::new(0),
            transition_cache: std::array::from_fn(|_| None),
            small_index: [0; SMALL_LOOKUP_SLOTS],
            symbol_keys: 0,
            slot_count: 0,
            _reserved: [0; 12],
        })
    }

    /// The prototype every object on this map inherits (forked children copy
    /// it), so a cached shape can construct its objects without resolving the
    /// intrinsic that produced the prototype again.
    #[inline]
    pub fn prototype(&self) -> Option<Handle<JsObject>> {
        self.prototype
    }

    /// Return the map's unique identity.
    #[inline]
    pub fn id(&self) -> u64 {
        self.id
    }

    /// The number of properties described by this map.
    #[inline]
    pub fn descriptor_count(&self) -> usize {
        self.descriptors.len()
    }

    /// The number of storage slots this map's descriptors consume: one per
    /// data descriptor, two per accessor descriptor (getter then setter).
    #[inline]
    pub fn slot_count(&self) -> usize {
        self.slot_count as usize
    }

    /// The number of slots the descriptor at `ordinal` consumes: 1 for a data
    /// descriptor, 2 for an accessor descriptor. `None` past the end.
    #[inline]
    pub fn slot_count_for(&self, ordinal: usize) -> Option<usize> {
        self.descriptors.get(ordinal).map(
            |descriptor| {
                if descriptor.attrs.is_accessor() { 2 } else { 1 }
            },
        )
    }

    /// The attributes of the descriptor at `ordinal`, without the key clone
    /// `descriptor_at` pays (a caller that already has the key does not need
    /// it back). `is_accessor()` on the result tells whether the descriptor
    /// owns two slots (getter, setter) instead of one data slot.
    #[inline]
    pub fn attrs_at(&self, ordinal: usize) -> Option<MapAttrs> {
        self.descriptors
            .get(ordinal)
            .map(|descriptor| descriptor.attrs)
    }

    /// Whether this map describes a plain, empty object (no properties).
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.descriptors.is_empty()
    }

    #[inline]
    fn small_slot(atom: AtomId) -> usize {
        ((atom.wrapping_mul(0x9E37_79B1) >> 27) as usize) & (SMALL_LOOKUP_SLOTS - 1)
    }

    #[inline]
    fn insert_small_descriptor(&mut self, atom: AtomId, ordinal: usize) {
        if ordinal >= SMALL_MAP_LINEAR_SCAN_LIMIT {
            return;
        }
        let slot = Self::small_slot(atom);
        // Only the first key to hash into a slot is recorded; a collision or a
        // duplicate key stays reachable through the linear fallback scan.
        if self.small_index[slot] == 0 {
            self.small_index[slot] = (ordinal as u8) + 1;
        }
    }

    fn rebuild_small_index(&mut self) {
        self.small_index = [0; SMALL_LOOKUP_SLOTS];
        for ordinal in 0..self.descriptors.len().min(SMALL_MAP_LINEAR_SCAN_LIMIT) {
            let atom = match &self.descriptors[ordinal].key {
                PropertyKey::String(atom) => *atom,
                PropertyKey::Symbol(_) => continue,
            };
            self.insert_small_descriptor(atom, ordinal);
        }
    }

    fn descriptor_index(&self) -> &DescriptorIndex {
        let index = self.descriptor_index.get_or_init(|| {
            let mut index = HashMap::default();
            for (ordinal, descriptor) in self.descriptors.iter().enumerate() {
                if let PropertyKey::String(atom) = &descriptor.key {
                    index.entry(*atom).or_insert(ordinal);
                }
            }
            Box::new(index)
        });
        index.as_ref()
    }

    /// Look up a string-key property atom's descriptor ORDINAL. The small-index
    /// hint and the lazy index store ordinals directly; the fallback scan
    /// returns the position. Callers that need the storage slot translate
    /// through `descriptors[ordinal].slot` (see [`Self::find_atom`]).
    #[inline]
    fn find_ordinal_atom(&self, atom: AtomId) -> Option<usize> {
        if self.descriptors.len() <= SMALL_MAP_LINEAR_SCAN_LIMIT {
            let entry = self.small_index[Self::small_slot(atom)];
            if entry == 0 {
                return None;
            }
            let ordinal = (entry - 1) as usize;
            if let Some(descriptor) = self.descriptors.get(ordinal)
                && let PropertyKey::String(found) = &descriptor.key
                && *found == atom
            {
                return Some(ordinal);
            }
            return self.descriptors.iter().position(|descriptor| {
                matches!(&descriptor.key, PropertyKey::String(found) if *found == atom)
            });
        }
        self.descriptor_index().get(&atom).copied()
    }

    /// Look up a string-key property atom in this map's descriptors and return
    /// the descriptor's storage slot (the field offset). The small-index hint
    /// and the lazy index store descriptor ordinals, which are translated to
    /// the owning descriptor's `slot` on the way out.
    #[inline]
    pub fn find_atom(&self, atom: AtomId) -> Option<usize> {
        let ordinal = self.find_ordinal_atom(atom)?;
        Some(self.descriptors[ordinal].slot as usize)
    }

    /// Look up a property key in this map's descriptors and return its storage
    /// slot (field offset).
    #[inline]
    pub fn find(&self, key: &PropertyKey) -> Option<usize> {
        let ordinal = self.find_ordinal(key)?;
        Some(self.descriptors[ordinal].slot as usize)
    }

    /// Look up a property key in this map's descriptors and return the
    /// descriptor's ORDINAL (its position in creation order, which is also the
    /// index `descriptor_at`/`attrs_at` take). Accessor descriptors consume
    /// two storage slots, so a descriptor's ordinal and its slot diverge after
    /// the first accessor; callers that fetch attributes must use the ordinal
    /// and callers that index storage must use `find`/`field_offset`.
    #[inline]
    pub fn find_ordinal(&self, key: &PropertyKey) -> Option<usize> {
        match key {
            PropertyKey::String(atom) => self.find_ordinal_atom(*atom),
            PropertyKey::Symbol(_) => self
                .descriptors
                .iter()
                .position(|descriptor| descriptor.key == *key),
        }
    }

    /// The descriptor ordinal that owns storage `slot`: a data descriptor's
    /// single slot, or either slot of an accessor pair (getter at `slot`,
    /// setter at `slot + 1`). Returns `None` when `slot` is past the map's
    /// slot usage.
    pub fn ordinal_for_slot(&self, slot: usize) -> Option<usize> {
        if slot >= self.slot_count as usize {
            return None;
        }
        // Descriptor slots are assigned sequentially, so they are strictly
        // increasing and the owning descriptor is the last whose slot <= slot.
        let index = self
            .descriptors
            .partition_point(|descriptor| descriptor.slot as usize <= slot);
        let ordinal = index.checked_sub(1)?;
        let descriptor = &self.descriptors[ordinal];
        let span = if descriptor.attrs.is_accessor() { 2 } else { 1 };
        (slot < descriptor.slot as usize + span).then_some(ordinal)
    }

    /// Return the field offset (storage slot) for a property key in this map's
    /// descriptors, or `None` if the key is not described by this map. For a
    /// data-only map this is the descriptor ordinal; an accessor descriptor
    /// shifts every following descriptor's slot by one extra slot.
    #[inline]
    pub fn field_offset(&self, key: &PropertyKey) -> Option<usize> {
        self.find(key)
    }

    /// The descriptor at `index`, in descriptor order (the order keys were
    /// added as the map forked down its transition chain): the key, its first
    /// storage slot, and its attributes. `None` past the end. The middle value
    /// is the descriptor's assigned slot, not its ordinal: for a data-only map
    /// the two coincide, while an accessor descriptor owns two slots (getter
    /// at `slot`, setter at `slot + 1`) so later descriptors sit at
    /// `slot == ordinal + 1`. The Option-3 vector-free materialize rebuilds an
    /// object's property vector from these (a map describes every key its
    /// object stores while the object's vector is deferred, in exactly the
    /// vector order the defines produced).
    pub fn descriptor_at(&self, index: usize) -> Option<(PropertyKey, usize, MapAttrs)> {
        self.descriptors.get(index).map(|descriptor| {
            (
                descriptor.key.clone(),
                descriptor.slot as usize,
                descriptor.attrs,
            )
        })
    }

    /// Add a property descriptor, returning the assigned first storage slot.
    /// The slot is the map's current slot count; a data descriptor advances
    /// the slot count by 1, an accessor descriptor by 2 (getter then setter).
    pub fn add_descriptor(&mut self, key: PropertyKey, _offset: usize, attrs: MapAttrs) -> usize {
        let ordinal = self.descriptors.len();
        let slot = self.slot_count;
        let slots = if attrs.is_accessor() { 2 } else { 1 };
        // A symbol key is a heap edge: a young symbol added to an old map must
        // be recorded (the map's trace visits its descriptor keys).
        if let PropertyKey::Symbol(symbol) = &key {
            crate::heap::write_barrier_handle(self, *symbol);
            self.symbol_keys |= SYMBOL_DESCRIPTOR_KEY;
        }
        self.descriptor_index.take();
        let string_atom = match &key {
            PropertyKey::String(atom) => Some(*atom),
            PropertyKey::Symbol(_) => None,
        };
        self.descriptors.push(Descriptor { key, slot, attrs });
        self.slot_count += slots;
        if let Some(atom) = string_atom {
            self.insert_small_descriptor(atom, ordinal);
        }
        self.generation.set(self.generation.get().wrapping_add(1));
        slot as usize
    }

    /// Fork this map with a new property: create a child map with the
    /// descriptor added, and cache it in the transition tree.
    pub fn add_transition(
        &mut self,
        key: PropertyKey,
        _offset: usize,
        attrs: MapAttrs,
    ) -> Handle<Map> {
        if let Some(child) = self.transitions.get(&(key.clone(), attrs)) {
            return *child;
        }
        // Create a back-pointer handle to *this* allocation (not a new box).
        // The offset must come from the box layout, never a literal.
        let back = unsafe { Handle::<Map>::from_payload(self) };
        let mut child = Map::new(self.prototype, Some(back));
        // The child describes the parent's whole shape plus the new key; it
        // inherits the parent's descriptors (with their assigned slots) and
        // slot count, so `add_descriptor` assigns the next slot.
        child.descriptors = self.descriptors.clone();
        child.slot_count = self.slot_count;
        child.rebuild_small_index();
        child.symbol_keys = self.symbol_keys & SYMBOL_DESCRIPTOR_KEY;
        child.add_descriptor(key.clone(), 0, attrs);
        // The transition table stores a young child map (and possibly a young
        // symbol key) in a possibly-old parent: an old->young edge the minor
        // collector must know about.
        crate::heap::write_barrier_handle(self, child);
        if let PropertyKey::Symbol(symbol) = &key {
            crate::heap::write_barrier_handle(self, *symbol);
            self.symbol_keys |= SYMBOL_TRANSITION_KEY;
        }
        self.transitions.insert((key, attrs), child);
        child
    }

    /// Probe the small transition cache for `(key, attrs)`. A hit moves to
    /// slot 0 so a repeated shape walk stays on the first comparison and the
    /// hot edge survives the next eviction.
    #[inline]
    fn cached_transition(&mut self, key: &PropertyKey, attrs: MapAttrs) -> Option<Handle<Map>> {
        if let Some(entry) = &self.transition_cache[0]
            && entry.attrs == attrs
            && &entry.key == key
        {
            return Some(entry.child);
        }
        for index in 1..self.transition_cache.len() {
            if let Some(entry) = &self.transition_cache[index]
                && entry.attrs == attrs
                && &entry.key == key
            {
                let child = entry.child;
                let entry = self.transition_cache[index].take();
                for slot in (1..=index).rev() {
                    let previous = self.transition_cache[slot - 1].take();
                    self.transition_cache[slot] = previous;
                }
                self.transition_cache[0] = entry;
                return Some(child);
            }
        }
        None
    }

    /// Record a transition edge as the most recent in the small cache: insert
    /// at slot 0 and shift the rest right, dropping the least-recently-used
    /// tail entry when full. Both the key (for symbols) and the child are heap
    /// handles stored in a possibly-old map box, so their write barriers are
    /// kept.
    fn cache_transition(&mut self, key: PropertyKey, attrs: MapAttrs, child: Handle<Map>) {
        if let PropertyKey::Symbol(symbol) = &key {
            crate::heap::write_barrier_handle(self, *symbol);
            self.symbol_keys |= SYMBOL_CACHE_KEY;
        }
        crate::heap::write_barrier_handle(self, child);
        let entry = TransitionChild { key, attrs, child };
        for index in (1..self.transition_cache.len()).rev() {
            let previous = self.transition_cache[index - 1].take();
            self.transition_cache[index] = previous;
        }
        self.transition_cache[0] = Some(entry);
    }

    /// Get or create a child map for a new property key. A map describes
    /// every key its objects append (there is no descriptor cap): the new
    /// key's slot is the parent's slot count, and the caller is responsible
    /// for appending the key's value(s) at that vector position (the L1c
    /// transition discipline on `JsObject`). Returns `None` only when the
    /// caller passes a `&mut` to a map that cannot fork.
    #[inline]
    pub fn get_or_create_child(
        &mut self,
        key: PropertyKey,
        attrs: MapAttrs,
    ) -> Option<Handle<Map>> {
        self.get_or_create_child_ref(&key, attrs)
    }

    /// Borrowing form of [`Self::get_or_create_child`]: the common repeat
    /// transition needs no owned key clone.
    #[inline]
    pub(crate) fn get_or_create_child_ref(
        &mut self,
        key: &PropertyKey,
        attrs: MapAttrs,
    ) -> Option<Handle<Map>> {
        if let Some(child) = self.cached_transition(key, attrs) {
            return Some(child);
        }
        self.get_or_create_child_slow(key, attrs)
    }

    fn get_or_create_child_slow(
        &mut self,
        key: &PropertyKey,
        attrs: MapAttrs,
    ) -> Option<Handle<Map>> {
        if let Some(child) = self.transitions.get(&(key.clone(), attrs)) {
            let child = *child;
            self.cache_transition(key.clone(), attrs, child);
            return Some(child);
        }
        // The offset must come from the box layout, never a literal.
        let back = unsafe { Handle::<Map>::from_payload(self) };
        let mut child = Map::new(self.prototype, Some(back));
        // The child describes the parent's whole shape plus the new key; it
        // inherits the parent's descriptors (with their assigned slots) and
        // slot count, so `add_descriptor` assigns the next slot.
        child.descriptors = self.descriptors.clone();
        child.slot_count = self.slot_count;
        child.rebuild_small_index();
        child.symbol_keys = self.symbol_keys & SYMBOL_DESCRIPTOR_KEY;
        child.add_descriptor(key.clone(), 0, attrs);
        // The transition table stores a young child map (and possibly a young
        // symbol key) in a possibly-old parent: an old->young edge the minor
        // collector must know about.
        crate::heap::write_barrier_handle(self, child);
        if let PropertyKey::Symbol(symbol) = key {
            crate::heap::write_barrier_handle(self, *symbol);
            self.symbol_keys |= SYMBOL_TRANSITION_KEY;
        }
        self.transitions.insert((key.clone(), attrs), child);
        self.cache_transition(key.clone(), attrs, child);
        Some(child)
    }

    /// Get the generation counter (for IC invalidation).
    #[inline]
    pub fn generation(&self) -> u32 {
        self.generation.get()
    }

    /// The cached batch literal shape for exactly `names` (G3), if the
    /// composite transition was recorded. The key carries no attributes: it
    /// is only for the all-default-attributes fork an ordinary canonical
    /// empty map's composite writer records.
    pub fn composite_child(&self, names: &[AtomId]) -> Option<Handle<Map>> {
        self.composite.as_deref()?.get(names).copied()
    }

    /// Record the batch literal shape for `names` (G3), matching the ordinary
    /// canonical empty map's composite writer contract (see
    /// `composite_child`). A no-op once the cache is at its cap, so a program
    /// with many distinct literal shapes cannot grow the shared canonical
    /// empty map without limit (the uncached shapes still resolve through the
    /// transition tree).
    pub fn set_composite_child(&mut self, names: &[AtomId], child: Handle<Map>) {
        const COMPOSITE_CAP: usize = 1024;
        let has_room = self
            .composite
            .as_deref()
            .is_none_or(|composite| composite.len() < COMPOSITE_CAP);
        if !has_room {
            return;
        }
        // The cache stores a young shape in a possibly-old map: an old->young
        // edge the minor collector must know about.
        crate::heap::write_barrier_handle(self, child);
        let composite = self
            .composite
            .get_or_insert_with(|| Box::new(HashMap::default()));
        composite.insert(names.into(), child);
    }

    fn arguments_shape_slot(mapped: bool, count: usize) -> Option<usize> {
        let slots = if mapped {
            MAPPED_ARGUMENTS_SHAPES
        } else {
            UNMAPPED_ARGUMENTS_SHAPES
        };
        if count >= slots {
            return None;
        }
        Some(if mapped {
            count
        } else {
            MAPPED_ARGUMENTS_SHAPES + count
        })
    }

    /// The cached Arguments shape for `(mapped, count)` on the canonical
    /// Arguments empty map, if the direct cache has recorded it. The cache is
    /// meaningful only on that map and keyed by `(mapped, count)`: the shape
    /// is fully determined by the pair (indices `0..count`, then `length`,
    /// then `callee` for the mapped form). Counts whose tail does not fit
    /// `INLINE_FIELDS` return `None` (the caller keeps its per-property
    /// fallback).
    pub(crate) fn arguments_shape(&self, mapped: bool, count: usize) -> Option<Handle<Map>> {
        let slot = Self::arguments_shape_slot(mapped, count)?;
        let cache = self.arguments_shapes.as_deref()?;
        cache.get(slot).copied().flatten()
    }

    /// Record the canonical Arguments shape for `(mapped, count)` on the
    /// canonical Arguments empty map (see `arguments_shape`).
    pub(crate) fn set_arguments_shape(&mut self, mapped: bool, count: usize, child: Handle<Map>) {
        let Some(slot) = Self::arguments_shape_slot(mapped, count) else {
            return;
        };
        // The cache stores a young shape in a possibly-old map: an old->young
        // edge the minor collector must know about.
        crate::heap::write_barrier_handle(self, child);
        let cache = self
            .arguments_shapes
            .get_or_insert_with(|| Box::new([None; ARGUMENTS_SHAPE_SLOTS]));
        (**cache)[slot] = Some(child);
    }
}

/// The canonical empty maps for the entered heap.
///
/// One per heap, like every cache of handles: a `Handle<Map>` names a box in one
/// arena, and the cache is pruned against that arena's mark
/// ([`drop_unmarked_empty_maps`]), so a cache shared across arenas would hand a
/// later isolate a map the sweep freed.
///
/// `entries` is authoritative (the prunes walk it); `direct` is a fast path over
/// it. Object creation overwhelmingly asks for the same prototype, so a hash of
/// the prototype id lands on one slot and a single comparison answers instead of
/// a scan — a program with many prototypes (every class in it) otherwise pays
/// the whole list on every object it creates. Both are always rebuilt together,
/// so a slot can never name a map the prune dropped.
struct EmptyMapCache {
    direct: Vec<EmptyMapSlot>,
    entries: Vec<(u64, Handle<Map>)>,
}

/// One direct-mapped slot, 16 bytes so the whole table stays a few cache
/// lines. `map: None` marks the slot empty (object ids can be any `u64`,
/// including 0); `key` carries the prototype identity and the arguments-kind
/// bit.
#[derive(Clone, Copy)]
struct EmptyMapSlot {
    key: u64,
    map: Option<Handle<Map>>,
}

/// Power of two; the corpus' object creation is monomorphic per site, so a
/// handful of slots would do — the size only spreads distinct prototypes.
const EMPTY_MAP_DIRECT_SLOTS: usize = 64;

/// The top bit of an empty-map cache key marks the Arguments exotic's shape.
/// Object ids are dense increasing integers and the null prototype keeps its
/// own reserved key, so reserving bit 63 keeps every (prototype, kind) pair
/// distinct without changing the slot layout.
const ARGUMENTS_MAP_KEY_BIT: u64 = 1 << 63;

fn empty_map_key(prototype: Option<Handle<JsObject>>, arguments: bool) -> u64 {
    let proto = prototype
        .map(|p| p.id() & !ARGUMENTS_MAP_KEY_BIT)
        .unwrap_or(!ARGUMENTS_MAP_KEY_BIT);
    if arguments {
        proto | ARGUMENTS_MAP_KEY_BIT
    } else {
        proto
    }
}

impl EmptyMapCache {
    fn new() -> Self {
        Self {
            direct: vec![EmptyMapSlot { key: 0, map: None }; EMPTY_MAP_DIRECT_SLOTS],
            entries: Vec::new(),
        }
    }

    #[inline]
    fn slot(key: u64) -> usize {
        // Object ids are dense small integers, so a multiplicative mix (the
        // `leaf_cache` shape) spreads them without a real hash.
        (key.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 32) as usize & (EMPTY_MAP_DIRECT_SLOTS - 1)
    }

    #[inline]
    fn lookup(&self, key: u64) -> Option<Handle<Map>> {
        let slot = &self.direct[Self::slot(key)];
        if slot.map.is_some() && slot.key == key {
            slot.map
        } else {
            None
        }
    }

    #[inline]
    fn fill(&mut self, key: u64, map: Handle<Map>) {
        let index = Self::slot(key);
        self.direct[index] = EmptyMapSlot {
            key,
            map: Some(map),
        };
    }

    /// Rebuild the direct slots from `entries` (after a prune). `entries` is a
    /// handful of prototypes, so this is cheaper than leaving the fast path
    /// cold for the creations that follow a collection.
    fn reindex(&mut self) {
        self.direct
            .iter_mut()
            .for_each(|slot| *slot = EmptyMapSlot { key: 0, map: None });
        // `entries` is small; a colliding pair keeps the later one, which is
        // the same thing an insert does.
        for index in 0..self.entries.len() {
            let (key, map) = self.entries[index];
            self.fill(key, map);
        }
    }
}

fn with_empty_map_cache<R>(body: impl FnOnce(&std::cell::RefCell<EmptyMapCache>) -> R) -> R {
    crate::heap::with_heap_cell(|| std::cell::RefCell::new(EmptyMapCache::new()), body)
}

/// Get or create a canonical empty map for the given prototype.
///
/// Uses prototype identity (via `id()`) as the cache key. Objects with the
/// same prototype share one empty map; objects with different prototypes
/// (including null vs. null) get separate maps.
pub fn canonical_empty_map(prototype: Option<Handle<JsObject>>) -> Handle<Map> {
    canonical_empty_map_of_kind(prototype, false)
}

/// Get or create the canonical empty map for an Arguments exotic object.
///
/// Arguments objects carry populated maps whose in-object fields can be stale
/// for mapped indices (the parameter-map accessors own those reads), so a
/// compiled member probe that validates by map id must never see an ordinary
/// object share their shape. The map itself is an empty shape like
/// [`canonical_empty_map`]; only the cache key and its transition tree are
/// separate.
pub fn canonical_arguments_empty_map(prototype: Option<Handle<JsObject>>) -> Handle<Map> {
    canonical_empty_map_of_kind(prototype, true)
}

fn canonical_empty_map_of_kind(
    prototype: Option<Handle<JsObject>>,
    arguments: bool,
) -> Handle<Map> {
    // Every constructor that takes a prototype funnels through here, so this
    // is where a new link is registered with the elements protector before any
    // child can record a clean-chain verdict against it.
    crate::object::mark_prototype(prototype.as_ref());
    let key = empty_map_key(prototype, arguments);
    // The cache lookup must not hold its borrow across `Map::new_empty`: a
    // `--gc-stress` collection fires inside the allocation, and the sweep's
    // cache prune (`drop_unmarked_empty_maps`) needs the borrow.
    let cached = with_empty_map_cache(|cache| {
        let mut cache = cache.borrow_mut();
        if let Some(map) = cache.lookup(key) {
            return Some(map);
        }
        // A collision, or the first ask for this prototype: fall back to the
        // authoritative list and remember the answer in the slot.
        let found = cache
            .entries
            .iter()
            .find(|(k, _)| *k == key)
            .map(|(_, handle)| *handle);
        if let Some(map) = found {
            cache.fill(key, map);
        }
        found
    });
    if let Some(handle) = cached {
        return handle;
    }
    // The prototype handle is a Rust local across the Map allocation; under
    // precise roots a `--gc-stress` collection inside `new_empty` would sweep
    // the prototype before the map stores it (the `Map -> JsObject` audit
    // miss).
    let mut roots = crate::heap::RootScope::new();
    if let Some(proto) = prototype {
        roots.root_box(proto);
    }
    let handle = Map::new_empty(prototype);
    with_empty_map_cache(|cache| {
        let mut cache = cache.borrow_mut();
        cache.entries.push((key, handle));
        cache.fill(key, handle);
    });
    handle
}

/// Drop the cached canonical empty maps whose boxes the just-finished mark
/// will sweep. The cache is the only owner of an empty map once the last
/// live object using it dies, and the collector does not trace the cache, so
/// an unpruned entry would dangle into every later object creation with that
/// prototype (`Heap::collect_from_work` calls this with the final mark bits
/// still set, right before the sweep frees the unmarked boxes). An entry
/// whose box survived the mark stays valid: boxes are only freed inside a
/// collection, so a surviving entry cannot go stale before the next sweep.
pub(crate) fn drop_unmarked_empty_maps() {
    with_empty_map_cache(|cache| {
        let mut cache = cache.borrow_mut();
        cache.entries.retain(|(_, map)| map.as_any().is_marked());
        cache.reindex();
    });
}

/// A3: prune the cache after a *minor* collection — the young-generation
/// counterpart of [`drop_unmarked_empty_maps`]. A minor marks only young boxes
/// and sweeps only young boxes, so an old entry is alive by definition and
/// must be kept (pruning on mark bits alone would drop every cached map the
/// minor did not happen to reach). Only a young entry the mark did not reach is
/// garbage: the cache is the sole owner of an empty map once its last live
/// object dies, and the collector does not trace the cache, so a swept entry
/// would dangle into every later object creation with that prototype.
///
/// Called with the minor's final mark bits, right before its sweep.
pub(crate) fn drop_unmarked_young_empty_maps() {
    with_empty_map_cache(|cache| {
        let mut cache = cache.borrow_mut();
        cache.entries.retain(|(_, map)| {
            let map = map.as_any();
            !map.is_young() || map.is_marked()
        });
        cache.reindex();
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn map_attrs_bits() {
        let a = MapAttrs::new(true, false, false);
        assert!(a.writable());
        assert!(!a.enumerable());
        assert!(!a.configurable());
        assert!(!a.is_accessor());

        let b = MapAttrs::new(false, true, false);
        assert!(!b.writable());
        assert!(b.enumerable());
        assert!(!b.configurable());
        assert!(!b.is_accessor());

        let c = MapAttrs::new(true, true, true);
        assert!(c.writable());
        assert!(c.enumerable());
        assert!(c.configurable());
        assert!(!c.is_accessor());

        let accessor = MapAttrs::accessor(true, true);
        assert!(accessor.is_accessor());
        assert!(!accessor.writable());
        assert!(accessor.enumerable());
        assert!(accessor.configurable());
        assert_ne!(accessor, MapAttrs::new(false, true, true));

        let silent = MapAttrs::accessor(false, false);
        assert!(!silent.writable());
        assert!(!silent.enumerable());
        assert!(!silent.configurable());
        assert!(silent.is_accessor());
    }

    #[test]
    fn accessor_descriptors_consume_two_slots() {
        let data = MapAttrs::new(true, true, true);
        let accessor = MapAttrs::accessor(true, true);
        let mut map = Map::new_empty(None);
        let get = PropertyKey::from_utf8("g");
        let value = PropertyKey::from_utf8("v");

        assert_eq!(map.add_descriptor(get.clone(), 0, accessor), 0);
        assert_eq!(map.slot_count(), 2);
        assert_eq!(map.slot_count_for(0), Some(2));
        assert_eq!(map.descriptor_count(), 1);

        assert_eq!(map.add_descriptor(value.clone(), 0, data), 2);
        assert_eq!(map.slot_count(), 3);
        assert_eq!(map.slot_count_for(1), Some(1));
        assert_eq!(map.descriptor_count(), 2);
        assert_eq!(map.slot_count_for(2), None);

        assert_eq!(map.descriptor_at(0), Some((get.clone(), 0, accessor)));
        assert_eq!(map.descriptor_at(1), Some((value.clone(), 2, data)));
        assert_eq!(map.descriptor_at(2), None);
        assert_eq!(map.field_offset(&get), Some(0));
        assert_eq!(map.field_offset(&value), Some(2));
        assert_eq!(map.find(&value), Some(2));
        assert_eq!(map.attrs_at(0), Some(accessor));
        assert!(map.attrs_at(0).unwrap().is_accessor());
        assert!(!map.attrs_at(1).unwrap().is_accessor());
    }

    #[test]
    fn accessor_and_data_transitions_fork_and_reuse_by_attrs() {
        let data = MapAttrs::new(false, true, true);
        let accessor = MapAttrs::accessor(true, true);
        let mut parent = Map::new_empty(None);
        let x = PropertyKey::from_utf8("x");
        let y = PropertyKey::from_utf8("y");

        let mut data_child = parent.get_or_create_child(x.clone(), data).unwrap();
        let mut accessor_child = parent.get_or_create_child(x.clone(), accessor).unwrap();
        assert_ne!(data_child.id(), accessor_child.id());
        assert_eq!(parent.transitions.len(), 2);
        assert!(!data_child.attrs_at(0).unwrap().is_accessor());
        assert!(accessor_child.attrs_at(0).unwrap().is_accessor());
        assert_eq!(data_child.slot_count(), 1);
        assert_eq!(accessor_child.slot_count(), 2);

        // The same accessor (key, attrs) pair reuses the child and its layout.
        let again = parent.get_or_create_child(x.clone(), accessor).unwrap();
        assert_eq!(accessor_child.id(), again.id());
        assert_eq!(again.slot_count(), 2);

        // A cloned/continued child preserves the parent's slots: the new data
        // key lands after the accessor's two slots.
        let grown = accessor_child.get_or_create_child(y.clone(), data).unwrap();
        assert_eq!(grown.descriptor_count(), 2);
        assert_eq!(grown.slot_count(), 3);
        assert_eq!(grown.descriptor_at(0), Some((x.clone(), 0, accessor)));
        assert_eq!(grown.descriptor_at(1), Some((y.clone(), 2, data)));
        assert_eq!(grown.field_offset(&x), Some(0));
        assert_eq!(grown.field_offset(&y), Some(2));
        let grown_again = accessor_child.get_or_create_child(y.clone(), data).unwrap();
        assert_eq!(grown.id(), grown_again.id());
        assert_eq!(
            grown_again.descriptor_at(1),
            Some((PropertyKey::from_utf8("y"), 2, data))
        );

        // A data-only fork from the same parent keeps ordinal layout.
        let data_grown = data_child
            .get_or_create_child(PropertyKey::from_utf8("y"), data)
            .unwrap();
        assert_eq!(data_grown.slot_count(), 2);
        assert_eq!(data_grown.field_offset(&y), Some(1));
    }

    #[test]
    fn small_hint_and_index_lookup_return_slots_with_accessor_shift() {
        let data = MapAttrs::new(true, true, true);
        let accessor = MapAttrs::accessor(true, true);

        // Within the small-map hint threshold: the accessor takes slots 0 and
        // 1, so the following string key's descriptor ordinal 1 owns slot 2.
        let mut small = Map::new_empty(None);
        small.add_descriptor(PropertyKey::from_utf8("acc"), 0, accessor);
        let shifted = PropertyKey::from_utf8("shifted");
        small.add_descriptor(shifted.clone(), 0, data);
        assert!(small.descriptor_index.get().is_none());
        assert_eq!(
            small.find_atom(crate::string::intern_utf8("shifted")),
            Some(2)
        );
        assert_eq!(small.find(&shifted), Some(2));
        assert_eq!(small.field_offset(&shifted), Some(2));
        assert_eq!(small.find_atom(crate::string::intern_utf8("acc")), Some(0));
        assert_eq!(small.find_atom(crate::string::intern_utf8("missing")), None);

        // Past the threshold: the lazy index stores ordinals and returns the
        // descriptor's slot.
        let mut large = Map::new_empty(None);
        large.add_descriptor(PropertyKey::from_utf8("acc"), 0, accessor);
        for i in 0..SMALL_MAP_LINEAR_SCAN_LIMIT {
            large.add_descriptor(PropertyKey::from_utf8(&format!("p{i}")), 0, data);
        }
        assert!(large.descriptor_index.get().is_none());
        let target = PropertyKey::from_utf8("target");
        let target_slot = SMALL_MAP_LINEAR_SCAN_LIMIT + 2;
        assert_eq!(large.add_descriptor(target.clone(), 0, data), target_slot);
        assert_eq!(large.descriptor_count(), SMALL_MAP_LINEAR_SCAN_LIMIT + 2);
        assert_eq!(large.slot_count(), target_slot + 1);
        assert_eq!(
            large.find_atom(crate::string::intern_utf8("target")),
            Some(target_slot)
        );
        assert!(large.descriptor_index.get().is_some());
        assert_eq!(large.find(&target), Some(target_slot));
        assert_eq!(large.field_offset(&target), Some(target_slot));
        assert_eq!(
            large.find_atom(crate::string::intern_utf8("p0")),
            Some(2),
            "the data keys after the accessor are shifted by one slot"
        );
        assert_eq!(large.find_atom(crate::string::intern_utf8("acc")), Some(0));
    }

    #[test]
    fn find_ordinal_reports_descriptor_positions_with_accessor_shift() {
        let data = MapAttrs::new(true, true, true);
        let accessor = MapAttrs::accessor(true, true);
        let acc = PropertyKey::from_utf8("acc");
        let shifted = PropertyKey::from_utf8("shifted");
        let tail = PropertyKey::from_utf8("tail");

        // Small-map hint table: ordinals are 0, 1, 2 while slots are 0, 2, 3.
        let mut small = Map::new_empty(None);
        small.add_descriptor(acc.clone(), 0, accessor);
        small.add_descriptor(shifted.clone(), 0, data);
        small.add_descriptor(tail.clone(), 0, data);
        assert_eq!(small.find_ordinal(&acc), Some(0));
        assert_eq!(small.find_ordinal(&shifted), Some(1));
        assert_eq!(small.find_ordinal(&tail), Some(2));
        assert_eq!(small.find_ordinal(&PropertyKey::from_utf8("missing")), None);
        assert_eq!(small.find(&acc), Some(0));
        assert_eq!(small.find(&shifted), Some(2));
        assert_eq!(small.find(&tail), Some(3));
        assert_eq!(small.ordinal_for_slot(0), Some(0));
        assert_eq!(small.ordinal_for_slot(1), Some(0));
        assert_eq!(small.ordinal_for_slot(2), Some(1));
        assert_eq!(small.ordinal_for_slot(3), Some(2));
        assert_eq!(small.ordinal_for_slot(4), None);

        // Past the linear-scan threshold the lazy index also reports ordinals.
        let mut large = Map::new_empty(None);
        large.add_descriptor(acc.clone(), 0, accessor);
        for i in 0..SMALL_MAP_LINEAR_SCAN_LIMIT {
            large.add_descriptor(PropertyKey::from_utf8(&format!("p{i}")), 0, data);
        }
        assert_eq!(large.find_ordinal(&acc), Some(0));
        assert_eq!(large.find_ordinal(&shifted), None);
        let p0 = PropertyKey::from_utf8("p0");
        assert_eq!(large.find_ordinal(&p0), Some(1));
        assert_eq!(large.find(&p0), Some(2));
        let last = PropertyKey::from_utf8(&format!("p{}", SMALL_MAP_LINEAR_SCAN_LIMIT - 1));
        assert_eq!(large.find_ordinal(&last), Some(SMALL_MAP_LINEAR_SCAN_LIMIT));
        assert_eq!(large.find(&last), Some(SMALL_MAP_LINEAR_SCAN_LIMIT + 1));
        assert_eq!(
            large.ordinal_for_slot(SMALL_MAP_LINEAR_SCAN_LIMIT + 1),
            Some(SMALL_MAP_LINEAR_SCAN_LIMIT)
        );

        // Symbol keys scan linearly and report the descriptor position.
        let symbol = PropertyKey::Symbol(Handle::new(crate::symbol::Symbol::new(None)));
        let mut sym_map = Map::new_empty(None);
        sym_map.add_descriptor(acc.clone(), 0, accessor);
        sym_map.add_descriptor(symbol.clone(), 0, data);
        assert_eq!(sym_map.find_ordinal(&symbol), Some(1));
        assert_eq!(sym_map.find(&symbol), Some(2));
        assert_eq!(sym_map.ordinal_for_slot(2), Some(1));
    }

    #[test]
    fn empty_map_is_empty() {
        let map = Map::new_empty(None);
        assert!(map.is_empty());
        assert_eq!(map.descriptor_count(), 0);
        assert_eq!(map.find(&PropertyKey::from_utf8("x")), None);
    }

    #[test]
    fn add_descriptor() {
        let mut map = Map::new_empty(None);
        let key = PropertyKey::from_utf8("x");
        let offset = map.add_descriptor(key.clone(), 0, MapAttrs::new(true, true, true));
        assert_eq!(offset, 0);
        assert_eq!(map.descriptor_count(), 1);
        assert_eq!(map.find(&key), Some(0));
    }

    #[test]
    fn a_minor_prunes_a_cache_only_young_empty_map() {
        // A3: the canonical empty-map cache is not traced, so a minor must
        // prune the entry whose young box it sweeps — an unpruned entry would
        // hand the swept box back to every later object creation with that
        // prototype.
        let cached = canonical_empty_map(None);
        // Nothing roots the cached map: the cache is its only owner and is not
        // a root, so the minor sweeps it.
        let swept = crate::heap::with_heap_mut(|heap| heap.collect_minor(&[]));
        assert!(
            swept.contains(&cached.as_any().addr()),
            "the cache-only young map is swept"
        );
        // The entry was pruned, so the next lookup yields a live map. Without
        // the prune it hands back the swept handle, whose live bit the sweep
        // cleared (no allocation happens in between, so no slot reuse can mask
        // that).
        let fresh = canonical_empty_map(None);
        assert!(
            fresh.as_any().is_live(),
            "the pruned entry yields a live map"
        );
    }

    #[test]
    fn transition_back_pointer_targets_the_parent_box() {
        // The child's `back_pointer` must resolve to the parent's BOX, not an
        // interior address: the collector traces it, so a stale header offset
        // hands the mark phase a bogus header (the A0 header grows 8 -> 16,
        // which is what made this a crash rather than a leak).
        let mut parent = Map::new_empty(None);
        let child = parent
            .get_or_create_child(PropertyKey::from_utf8("x"), MapAttrs::new(true, true, true))
            .unwrap();
        let back = child.back_pointer.expect("a forked child keeps its parent");
        assert!(
            back.ptr_eq(parent),
            "the back-pointer must be the parent box"
        );
    }

    #[test]
    fn add_transition_caches() {
        let mut map = Map::new_empty(None);
        let child1 = map.add_transition(
            PropertyKey::from_utf8("a"),
            0,
            MapAttrs::new(true, true, true),
        );
        let child2 = map.add_transition(
            PropertyKey::from_utf8("a"),
            0,
            MapAttrs::new(true, true, true),
        );
        assert_eq!(child1.id(), child2.id());
        assert_eq!(map.transitions.len(), 1);
    }

    #[test]
    fn same_key_different_attrs_fork_distinct_children() {
        // A transition's child map bakes in the define's attributes; two
        // defines of the same key with different w/e/c sets from the same
        // parent must fork DIFFERENT children (a key-only cache would reuse
        // the first define's attributes and report them for the second
        // object's descriptors — the `{constructor: 1}`-literal vs function
        // prototype poisoning).
        let mut map = Map::new_empty(None);
        let key = PropertyKey::from_utf8("constructor");
        let default = map
            .get_or_create_child(key.clone(), MapAttrs::new(true, true, true))
            .unwrap();
        let non_enum = map
            .get_or_create_child(key.clone(), MapAttrs::new(true, false, true))
            .unwrap();
        assert_ne!(default.id(), non_enum.id());
        assert!(default.descriptor_at(0).unwrap().2.enumerable());
        assert!(!non_enum.descriptor_at(0).unwrap().2.enumerable());
        assert_eq!(map.transitions.len(), 2);
        // The same (key, attrs) pair still dedupes.
        let again = map
            .get_or_create_child(key.clone(), MapAttrs::new(true, false, true))
            .unwrap();
        assert_eq!(non_enum.id(), again.id());
    }

    #[test]
    fn child_inherits_parent_descriptors() {
        let mut map = Map::new_empty(None);
        let x = PropertyKey::from_utf8("x");
        let mut child1 = map
            .get_or_create_child(x.clone(), MapAttrs::new(true, true, true))
            .unwrap();
        // Child 1 describes x at offset 0.
        assert_eq!(child1.field_offset(&x), Some(0));
        let y = PropertyKey::from_utf8("y");
        let child2 = child1
            .get_or_create_child(y.clone(), MapAttrs::new(true, true, true))
            .unwrap();
        // Child 2 describes the parent's whole shape plus y — the child
        // inherits the descriptors, so the new key gets the next offset.
        assert_eq!(child2.field_offset(&x), Some(0));
        assert_eq!(child2.field_offset(&y), Some(1));
        assert_eq!(child2.descriptor_count(), 2);
        // The transition is cached: a second fork returns the same child.
        let again = child1
            .get_or_create_child(y.clone(), MapAttrs::new(true, true, true))
            .unwrap();
        assert_eq!(child2.id(), again.id());
    }

    #[test]
    fn transitions_continue_past_the_inline_field_capacity() {
        // Maps describe every default key an object appends — there is no
        // 4-descriptor cap. Offsets stay ordinal-consistent (the descriptor
        // count at fork time) so the map pins each key's vector slot.
        let mut current = Map::new_empty(None);
        let limit = crate::object::INLINE_FIELDS + 3;
        for i in 0..limit {
            let key = PropertyKey::from_utf8(&format!("k{i}"));
            let child = current
                .get_or_create_child(key.clone(), MapAttrs::new(true, true, true))
                .unwrap();
            assert_eq!(child.descriptor_count(), i + 1);
            // The new key's offset is its descriptor ordinal; earlier keys
            // keep theirs (children inherit the parent's descriptors).
            assert_eq!(child.field_offset(&key), Some(i));
            current = child;
        }
        assert_eq!(current.descriptor_count(), limit);
        assert_eq!(current.field_offset(&PropertyKey::from_utf8("k0")), Some(0));
        assert_eq!(
            current.field_offset(&PropertyKey::from_utf8(&format!("k{}", limit - 1))),
            Some(limit - 1)
        );
    }

    #[test]
    fn composite_child_caches_the_whole_literal_walk() {
        // G3: a `Step::ObjectFast` resolves its shape in one composite lookup
        // instead of one transition per key. The cached value must be exactly
        // the map the per-key walk produces, be keyed by the FULL key list, and
        // leave the map untouched until the caller records it.
        let mut map = Map::new_empty(None);
        let atoms = |keys: &[&str]| -> Vec<AtomId> {
            keys.iter()
                .map(|name| crate::string::intern_utf8(name))
                .collect()
        };
        let names = atoms(&["a", "b", "c"]);
        assert_eq!(map.composite_child(&names).map(|m| m.id()), None, "cold");
        let attrs = MapAttrs::new(true, true, true);
        let mut shape = map;
        for name in &names {
            shape = shape
                .get_or_create_child(PropertyKey::String(*name), attrs)
                .expect("forks");
        }
        let walked = shape.id();
        // The walk itself does not populate the composite cache (the caller
        // records it only after the object adopts the shape).
        assert_eq!(map.composite_child(&names).map(|m| m.id()), None);
        map.set_composite_child(&names, shape);
        assert_eq!(map.composite_child(&names).map(|m| m.id()), Some(walked));
        // A prefix and a different key list must not match.
        assert_eq!(map.composite_child(&names[..2]).map(|m| m.id()), None);
        assert_eq!(
            map.composite_child(&atoms(&["a", "b", "d"]))
                .map(|m| m.id()),
            None
        );
        // The cached shape describes the same property layout as the walk.
        assert_eq!(shape.field_offset(&PropertyKey::from_utf8("b")), Some(1));
        assert_eq!(shape.descriptor_count(), 3);
    }

    #[test]
    fn canonical_empty_map_caches() {
        let proto = JsObject::ordinary_object_create(None);
        let m1 = canonical_empty_map(Some(proto));
        let m2 = canonical_empty_map(Some(proto));
        assert_eq!(m1.id(), m2.id());
    }

    #[test]
    fn canonical_empty_map_null_proto() {
        let m1 = canonical_empty_map(None);
        let m2 = canonical_empty_map(None);
        assert_eq!(m1.id(), m2.id());
    }

    #[test]
    fn canonical_empty_map_different_protos() {
        let proto1 = JsObject::ordinary_object_create(None);
        let proto2 = JsObject::ordinary_object_create(None);
        let m1 = canonical_empty_map(Some(proto1));
        let m2 = canonical_empty_map(Some(proto2));
        // Different prototypes → different maps
        assert_ne!(m1.id(), m2.id());
    }

    #[test]
    fn canonical_arguments_empty_map_is_distinct_and_cached() {
        for proto in [None, Some(JsObject::ordinary_object_create(None))] {
            let ordinary = canonical_empty_map(proto);
            let arguments = canonical_arguments_empty_map(proto);
            assert_ne!(
                arguments.id(),
                ordinary.id(),
                "the Arguments shape must not share an id with an ordinary object"
            );
            assert_eq!(canonical_arguments_empty_map(proto).id(), arguments.id());
        }
        let proto1 = JsObject::ordinary_object_create(None);
        let proto2 = JsObject::ordinary_object_create(None);
        assert_ne!(
            canonical_arguments_empty_map(Some(proto1)).id(),
            canonical_arguments_empty_map(Some(proto2)).id()
        );
    }

    /// The direct-mapped fast path must agree with the authoritative list for
    /// every prototype, including ones that share a slot (more prototypes than
    /// slots), where a direct miss must fall back to the entries list.
    #[test]
    fn canonical_empty_map_direct_path_agrees_with_the_list() {
        let protos: Vec<_> = (0..(super::EMPTY_MAP_DIRECT_SLOTS * 3))
            .map(|_| JsObject::ordinary_object_create(None))
            .collect();
        let first: Vec<_> = protos
            .iter()
            .map(|proto| {
                (
                    canonical_empty_map(Some(*proto)).id(),
                    canonical_arguments_empty_map(Some(*proto)).id(),
                )
            })
            .collect();
        // A second pass hits the direct slots (and the collision fallback for
        // the prototypes that share one).
        for (proto, (ordinary, arguments)) in protos.iter().zip(&first) {
            assert_eq!(canonical_empty_map(Some(*proto)).id(), *ordinary);
            assert_eq!(canonical_arguments_empty_map(Some(*proto)).id(), *arguments);
        }
        // Every (prototype, kind) pair has its own map, so a slot collision
        // can never serve the wrong one.
        let mut ids: Vec<_> = first.iter().flat_map(|(a, b)| [*a, *b]).collect();
        ids.sort_unstable();
        ids.dedup();
        assert_eq!(ids.len(), first.len() * 2);
        // Force the direct-slot miss path: the second prototype overwrites
        // the shared slot, and the first then has to resolve through the
        // authoritative entries list.
        let colliding = protos
            .iter()
            .enumerate()
            .find_map(|(index, first)| {
                let first_slot = EmptyMapCache::slot(empty_map_key(Some(*first), false));
                protos[index + 1..].iter().find_map(|second| {
                    (EmptyMapCache::slot(empty_map_key(Some(*second), false)) == first_slot)
                        .then_some((*first, *second))
                })
            })
            .expect("more prototypes than slots must share a slot");
        let first_map = canonical_empty_map(Some(colliding.0));
        let second_map = canonical_empty_map(Some(colliding.1));
        assert_ne!(first_map.id(), second_map.id());
        assert_eq!(canonical_empty_map(Some(colliding.0)).id(), first_map.id());
        assert_eq!(canonical_empty_map(Some(colliding.1)).id(), second_map.id());
    }

    #[test]
    fn generation_bumps() {
        let mut map = Map::new_empty(None);
        let gen0 = map.generation();
        map.add_descriptor(
            PropertyKey::from_utf8("x"),
            0,
            MapAttrs::new(true, true, true),
        );
        assert!(map.generation() > gen0);
    }

    #[test]
    fn find_and_field_offset_across_chained_transitions_and_direct_descriptors() {
        let attrs = MapAttrs::new(true, true, true);
        let mut current = Map::new_empty(None);
        for (i, name) in ["a", "b", "c", "d", "e"].iter().enumerate() {
            let key = PropertyKey::from_utf8(name);
            current = current.get_or_create_child(key, attrs).unwrap();
            assert_eq!(current.find(&PropertyKey::from_utf8(name)), Some(i));
            assert_eq!(current.field_offset(&PropertyKey::from_utf8(name)), Some(i));
        }
        for (i, name) in ["a", "b", "c", "d", "e"].iter().enumerate() {
            let key = PropertyKey::from_utf8(name);
            assert_eq!(current.find(&key), Some(i));
            assert_eq!(current.field_offset(&key), Some(i));
        }
        assert_eq!(current.find(&PropertyKey::from_utf8("z")), None);
        assert_eq!(current.field_offset(&PropertyKey::from_utf8("z")), None);

        let mut direct = Map::new_empty(None);
        let x = PropertyKey::from_utf8("x");
        let y = PropertyKey::from_utf8("y");
        assert_eq!(direct.add_descriptor(x.clone(), 0, attrs), 0);
        assert_eq!(direct.add_descriptor(y.clone(), 0, attrs), 1);
        assert_eq!(direct.find(&x), Some(0));
        assert_eq!(direct.find(&y), Some(1));
        assert_eq!(direct.field_offset(&x), Some(0));
        assert_eq!(direct.field_offset(&y), Some(1));
        assert_eq!(direct.find(&PropertyKey::from_utf8("missing")), None);
    }

    #[test]
    fn index_handles_many_descriptors() {
        let attrs = MapAttrs::new(true, true, true);
        let mut map = Map::new_empty(None);
        for i in 0..64 {
            let key = PropertyKey::from_utf8(&format!("p{i}"));
            assert_eq!(map.add_descriptor(key, 0, attrs), i);
        }
        assert_eq!(map.descriptor_count(), 64);
        for i in 0..64 {
            let key = PropertyKey::from_utf8(&format!("p{i}"));
            assert_eq!(map.find(&key), Some(i));
            assert_eq!(map.field_offset(&key), Some(i));
        }
        assert_eq!(map.find(&PropertyKey::from_utf8("p64")), None);
        assert_eq!(map.field_offset(&PropertyKey::from_utf8("p64")), None);
    }

    #[test]
    fn small_maps_use_the_hint_table_and_crossing_the_threshold_builds_the_index() {
        let attrs = MapAttrs::new(true, true, true);
        let mut map = Map::new_empty(None);
        for i in 0..SMALL_MAP_LINEAR_SCAN_LIMIT {
            let ordinal = map.add_descriptor(PropertyKey::from_utf8(&format!("p{i}")), 0, attrs);
            assert_eq!(ordinal, i);
        }
        assert_eq!(map.descriptor_count(), SMALL_MAP_LINEAR_SCAN_LIMIT);
        let last = PropertyKey::from_utf8(&format!("p{}", SMALL_MAP_LINEAR_SCAN_LIMIT - 1));
        assert_eq!(map.find(&last), Some(SMALL_MAP_LINEAR_SCAN_LIMIT - 1));
        assert_eq!(
            map.field_offset(&last),
            Some(SMALL_MAP_LINEAR_SCAN_LIMIT - 1)
        );
        assert_eq!(map.find(&PropertyKey::from_utf8("missing")), None);
        assert_eq!(map.field_offset(&PropertyKey::from_utf8("missing")), None);
        assert!(
            map.descriptor_index.get().is_none(),
            "a map at the limit uses the hint table without allocating the index"
        );

        let extra = PropertyKey::from_utf8(&format!("p{}", SMALL_MAP_LINEAR_SCAN_LIMIT));
        assert_eq!(
            map.add_descriptor(extra.clone(), 0, attrs),
            SMALL_MAP_LINEAR_SCAN_LIMIT
        );
        assert_eq!(map.find(&extra), Some(SMALL_MAP_LINEAR_SCAN_LIMIT));
        assert_eq!(map.field_offset(&extra), Some(SMALL_MAP_LINEAR_SCAN_LIMIT));
        assert!(
            map.descriptor_index.get().is_some(),
            "one descriptor past the limit uses the lazy index"
        );
    }

    #[test]
    fn symbol_keys_use_the_linear_fallback() {
        let attrs = MapAttrs::new(true, true, true);
        let mut map = Map::new_empty(None);
        let sym1 = Handle::new(crate::symbol::Symbol::new(None));
        let sym2 = Handle::new(crate::symbol::Symbol::new(None));
        map.add_descriptor(PropertyKey::from_utf8("x"), 0, attrs);
        assert_eq!(map.add_descriptor(PropertyKey::Symbol(sym1), 0, attrs), 1);
        assert_eq!(map.add_descriptor(PropertyKey::Symbol(sym2), 0, attrs), 2);
        assert_eq!(map.find(&PropertyKey::from_utf8("x")), Some(0));
        assert!(
            map.descriptor_index.get().is_none(),
            "small maps keep string lookups on the hint table without the lazy index"
        );
        assert_eq!(map.find(&PropertyKey::Symbol(sym1)), Some(1));
        assert_eq!(map.find(&PropertyKey::Symbol(sym2)), Some(2));
        assert_eq!(map.field_offset(&PropertyKey::Symbol(sym1)), Some(1));
        assert_eq!(map.field_offset(&PropertyKey::Symbol(sym2)), Some(2));
        let other = Handle::new(crate::symbol::Symbol::new(None));
        assert_eq!(map.find(&PropertyKey::Symbol(other)), None);
        assert_eq!(map.field_offset(&PropertyKey::Symbol(other)), None);
    }

    #[test]
    fn find_and_field_offset_handle_strings_and_symbols_past_the_threshold() {
        let attrs = MapAttrs::new(true, true, true);
        let mut map = Map::new_empty(None);
        for i in 0..=SMALL_MAP_LINEAR_SCAN_LIMIT {
            map.add_descriptor(PropertyKey::from_utf8(&format!("p{i}")), 0, attrs);
        }
        let sym = Handle::new(crate::symbol::Symbol::new(None));
        let sym_ordinal = map.add_descriptor(PropertyKey::Symbol(sym), 0, attrs);
        assert_eq!(sym_ordinal, SMALL_MAP_LINEAR_SCAN_LIMIT + 1);
        let string_key = PropertyKey::from_utf8("p0");
        let symbol_key = PropertyKey::Symbol(sym);
        assert_eq!(map.find(&string_key), Some(0));
        assert!(map.descriptor_index.get().is_some());
        assert_eq!(map.field_offset(&string_key), Some(0));
        assert_eq!(map.find(&symbol_key), Some(sym_ordinal));
        assert_eq!(map.field_offset(&symbol_key), Some(sym_ordinal));
        let other = Handle::new(crate::symbol::Symbol::new(None));
        assert_eq!(map.find(&PropertyKey::Symbol(other)), None);
        assert_eq!(map.field_offset(&PropertyKey::Symbol(other)), None);
    }

    #[test]
    fn duplicate_descriptor_keys_keep_the_first_ordinal() {
        let attrs = MapAttrs::new(true, true, true);
        let x = PropertyKey::from_utf8("x");
        let y = PropertyKey::from_utf8("y");
        let mut map = Map::new_empty(None);
        assert_eq!(map.add_descriptor(x.clone(), 0, attrs), 0);
        assert_eq!(map.add_descriptor(y.clone(), 0, attrs), 1);
        assert_eq!(map.add_descriptor(x.clone(), 0, attrs), 2);
        assert_eq!(map.find(&x), Some(0));
        assert_eq!(map.field_offset(&x), Some(0));
        assert_eq!(map.find(&y), Some(1));
        assert_eq!(map.field_offset(&y), Some(1));
        assert_eq!(map.find(&PropertyKey::from_utf8("missing")), None);
    }

    #[test]
    fn duplicate_key_transitions_keep_the_index_in_sync() {
        let mut parent = Map::new_empty(None);
        let key = PropertyKey::from_utf8("constructor");
        let attrs_a = MapAttrs::new(true, true, true);
        let attrs_b = MapAttrs::new(true, false, true);
        let mut child_a = parent.get_or_create_child(key.clone(), attrs_a).unwrap();
        let mut child_b = parent.get_or_create_child(key.clone(), attrs_b).unwrap();
        assert_eq!(child_a.find(&key), Some(0));
        assert_eq!(child_b.find(&key), Some(0));
        assert_eq!(child_a.field_offset(&key), Some(0));
        assert_eq!(child_b.field_offset(&key), Some(0));
        let y = PropertyKey::from_utf8("y");
        let child_ay = child_a.get_or_create_child(y.clone(), attrs_a).unwrap();
        let child_by = child_b.get_or_create_child(y.clone(), attrs_a).unwrap();
        assert_eq!(child_ay.find(&key), Some(0));
        assert_eq!(child_ay.find(&y), Some(1));
        assert_eq!(child_ay.field_offset(&key), Some(0));
        assert_eq!(child_ay.field_offset(&y), Some(1));
        assert_eq!(child_by.find(&key), Some(0));
        assert_eq!(child_by.find(&y), Some(1));
    }

    #[test]
    fn child_map_after_get_or_create_child_returns_the_right_offsets() {
        let attrs = MapAttrs::new(true, true, true);
        let mut map = Map::new_empty(None);
        let a = PropertyKey::from_utf8("a");
        let b = PropertyKey::from_utf8("b");
        let c = PropertyKey::from_utf8("c");
        map.add_descriptor(a.clone(), 0, attrs);
        let mut child = map.get_or_create_child(b.clone(), attrs).unwrap();
        assert_eq!(child.find(&a), Some(0));
        assert_eq!(child.find(&b), Some(1));
        assert_eq!(child.field_offset(&a), Some(0));
        assert_eq!(child.field_offset(&b), Some(1));
        assert_eq!(child.find(&c), None);
        let grandchild = child.get_or_create_child(c.clone(), attrs).unwrap();
        assert_eq!(grandchild.find(&a), Some(0));
        assert_eq!(grandchild.find(&b), Some(1));
        assert_eq!(grandchild.find(&c), Some(2));
        assert_eq!(grandchild.field_offset(&a), Some(0));
        assert_eq!(grandchild.field_offset(&b), Some(1));
        assert_eq!(grandchild.field_offset(&c), Some(2));
    }

    #[test]
    fn forked_child_builds_its_own_index_lazily_and_mutation_invalidates() {
        let attrs = MapAttrs::new(true, true, true);
        let mut map = Map::new_empty(None);
        for i in 0..SMALL_MAP_LINEAR_SCAN_LIMIT {
            map.add_descriptor(PropertyKey::from_utf8(&format!("p{i}")), 0, attrs);
        }
        let a = PropertyKey::from_utf8("a");
        let a_ordinal = map.add_descriptor(a.clone(), 0, attrs);
        assert_eq!(a_ordinal, SMALL_MAP_LINEAR_SCAN_LIMIT);
        assert_eq!(map.descriptor_count(), SMALL_MAP_LINEAR_SCAN_LIMIT + 1);
        assert_eq!(map.find(&a), Some(a_ordinal));
        assert!(map.descriptor_index.get().is_some());

        let b = PropertyKey::from_utf8("b");
        let mut child = map.get_or_create_child(b.clone(), attrs).unwrap();
        assert!(child.descriptor_index.get().is_none());
        assert_eq!(child.find(&a), Some(a_ordinal));
        assert!(child.descriptor_index.get().is_some());
        let b_ordinal = a_ordinal + 1;
        assert_eq!(child.find(&b), Some(b_ordinal));
        assert_eq!(child.field_offset(&a), Some(a_ordinal));
        assert_eq!(child.field_offset(&b), Some(b_ordinal));

        let c = PropertyKey::from_utf8("c");
        let c_ordinal = child.add_descriptor(c.clone(), 0, attrs);
        assert_eq!(c_ordinal, b_ordinal + 1);
        assert!(child.descriptor_index.get().is_none());
        assert_eq!(child.find(&c), Some(c_ordinal));
        assert_eq!(child.field_offset(&a), Some(a_ordinal));
        assert_eq!(child.find(&PropertyKey::from_utf8("missing")), None);

        child.add_descriptor(a.clone(), 0, attrs);
        assert_eq!(child.find(&a), Some(a_ordinal));
        assert_eq!(child.field_offset(&a), Some(a_ordinal));
        assert_eq!(child.find(&c), Some(c_ordinal));
    }

    fn cached_transition_keys(map: &Map) -> Vec<PropertyKey> {
        map.transition_cache
            .iter()
            .flatten()
            .map(|entry| entry.key.clone())
            .collect()
    }

    #[test]
    fn transition_cache_evicts_least_recently_used_and_promotes_hits() {
        let attrs = MapAttrs::new(true, true, true);
        let key = |name: &str| PropertyKey::from_utf8(name);
        let a = key("a");
        let b = key("b");
        let c = key("c");
        let d = key("d");
        let e = key("e");

        // Four distinct transitions fill the cache, newest at slot 0.
        let mut parent = Map::new_empty(None);
        let child_a = parent.get_or_create_child(a.clone(), attrs).unwrap();
        let child_b = parent.get_or_create_child(b.clone(), attrs).unwrap();
        let child_c = parent.get_or_create_child(c.clone(), attrs).unwrap();
        let child_d = parent.get_or_create_child(d.clone(), attrs).unwrap();
        assert_eq!(
            cached_transition_keys(&parent),
            vec![d.clone(), c.clone(), b.clone(), a.clone()]
        );

        // A fifth insertion evicts the least-recently-used (first-inserted)
        // entry `a` and keeps the four most recent entries cached.
        let child_e = parent.get_or_create_child(e.clone(), attrs).unwrap();
        assert_eq!(
            cached_transition_keys(&parent),
            vec![e.clone(), d.clone(), c.clone(), b.clone()]
        );
        assert_eq!(parent.transitions.len(), 5);
        // Even after eviction every edge still resolves to its original child.
        assert_eq!(
            parent.get_or_create_child(a.clone(), attrs).unwrap().id(),
            child_a.id()
        );
        assert_eq!(
            parent.get_or_create_child(b.clone(), attrs).unwrap().id(),
            child_b.id()
        );
        assert_eq!(
            parent.get_or_create_child(c.clone(), attrs).unwrap().id(),
            child_c.id()
        );
        assert_eq!(
            parent.get_or_create_child(d.clone(), attrs).unwrap().id(),
            child_d.id()
        );
        assert_eq!(
            parent.get_or_create_child(e.clone(), attrs).unwrap().id(),
            child_e.id()
        );

        // A cache hit promotes its entry, so the next insertion evicts the
        // actual least-recently-used edge rather than the promoted one.
        let mut parent = Map::new_empty(None);
        let child_a = parent.get_or_create_child(a.clone(), attrs).unwrap();
        let _ = parent.get_or_create_child(b.clone(), attrs).unwrap();
        let _ = parent.get_or_create_child(c.clone(), attrs).unwrap();
        let _ = parent.get_or_create_child(d.clone(), attrs).unwrap();
        assert_eq!(
            parent.get_or_create_child(a.clone(), attrs).unwrap().id(),
            child_a.id()
        );
        assert_eq!(
            cached_transition_keys(&parent),
            vec![a.clone(), d.clone(), c.clone(), b.clone()]
        );
        let _ = parent.get_or_create_child(e.clone(), attrs).unwrap();
        assert_eq!(
            cached_transition_keys(&parent),
            vec![e.clone(), a.clone(), d.clone(), c.clone()]
        );
        assert_eq!(
            parent.transitions.len(),
            5,
            "all five shapes remain in the transition map"
        );
    }

    #[test]
    fn transition_cache_repeats_string_and_symbol_children() {
        let attrs = MapAttrs::new(true, true, true);
        let mut parent = Map::new_empty(None);
        let string_key = PropertyKey::from_utf8("length");
        let symbol = Handle::new(crate::symbol::Symbol::new(None));
        let symbol_key = PropertyKey::Symbol(symbol);

        let string_child = parent
            .get_or_create_child(string_key.clone(), attrs)
            .unwrap();
        let string_again = parent
            .get_or_create_child(string_key.clone(), attrs)
            .unwrap();
        assert_eq!(string_child.id(), string_again.id());

        let symbol_child = parent
            .get_or_create_child(symbol_key.clone(), attrs)
            .unwrap();
        let symbol_again = parent
            .get_or_create_child(symbol_key.clone(), attrs)
            .unwrap();
        assert_eq!(symbol_child.id(), symbol_again.id());
        assert_ne!(string_child.id(), symbol_child.id());
        assert_eq!(parent.transitions.len(), 2);
        let cached = parent
            .transition_cache
            .iter()
            .filter(|slot| slot.is_some())
            .count();
        assert_eq!(cached, 2, "both repeated transitions stay cached");
    }

    #[test]
    fn transition_cache_holds_multiple_children_and_eviction_preserves_identity() {
        let attrs = MapAttrs::new(true, true, true);
        let attrs_non_enum = MapAttrs::new(true, false, true);
        let mut parent = Map::new_empty(None);
        let a = PropertyKey::from_utf8("a");
        let b = PropertyKey::from_utf8("b");
        let c = PropertyKey::from_utf8("c");
        let d = PropertyKey::from_utf8("d");
        let sym = Handle::new(crate::symbol::Symbol::new(None));
        let sym_key = PropertyKey::Symbol(sym);

        let child_a = parent.get_or_create_child(a.clone(), attrs).unwrap();
        let child_sym = parent.get_or_create_child(sym_key.clone(), attrs).unwrap();
        let child_a_non_enum = parent
            .get_or_create_child(a.clone(), attrs_non_enum)
            .unwrap();
        let child_b = parent.get_or_create_child(b.clone(), attrs).unwrap();
        assert_eq!(parent.transitions.len(), 4);
        assert_ne!(child_a.id(), child_a_non_enum.id());
        assert_ne!(child_a.id(), child_sym.id());

        // Repeated lookups hit the multi-entry cache and return the same maps.
        assert_eq!(
            parent.get_or_create_child(a.clone(), attrs).unwrap().id(),
            child_a.id()
        );
        assert_eq!(
            parent
                .get_or_create_child(sym_key.clone(), attrs)
                .unwrap()
                .id(),
            child_sym.id()
        );
        assert_eq!(
            parent
                .get_or_create_child(a.clone(), attrs_non_enum)
                .unwrap()
                .id(),
            child_a_non_enum.id()
        );
        assert_eq!(
            parent.get_or_create_child(b.clone(), attrs).unwrap().id(),
            child_b.id()
        );

        // A new shape is created through the transition map; older entries
        // still resolve to the same child after a cache slot is evicted.
        let child_c = parent.get_or_create_child(c.clone(), attrs).unwrap();
        let child_c_again = parent.get_or_create_child(c.clone(), attrs).unwrap();
        assert_eq!(child_c.id(), child_c_again.id());
        assert_eq!(parent.transitions.len(), 5);
        assert_eq!(
            parent.get_or_create_child(a.clone(), attrs).unwrap().id(),
            child_a.id()
        );
        assert_eq!(
            parent
                .get_or_create_child(sym_key.clone(), attrs)
                .unwrap()
                .id(),
            child_sym.id()
        );
        let child_d = parent.get_or_create_child(d.clone(), attrs).unwrap();
        assert_eq!(
            parent.get_or_create_child(d, attrs).unwrap().id(),
            child_d.id()
        );
        assert_eq!(
            parent.get_or_create_child(b, attrs).unwrap().id(),
            child_b.id()
        );
    }

    #[test]
    fn trace_visits_cached_transition_children_and_symbol_keys() {
        let attrs = MapAttrs::new(true, true, true);
        let mut parent = Map::new_empty(None);
        let string_key = PropertyKey::from_utf8("s");
        let symbol = Handle::new(crate::symbol::Symbol::new(None));
        let symbol_key = PropertyKey::Symbol(symbol);

        let string_child = parent.get_or_create_child(string_key, attrs).unwrap();
        let symbol_child = parent.get_or_create_child(symbol_key, attrs).unwrap();
        assert_eq!(parent.transition_cache.iter().flatten().count(), 2);
        // Drop the transition map so only the cache owns the edges; the trace
        // must still visit both child maps and the cached symbol key handle.
        parent.transitions.clear();
        let mut visited = Vec::new();
        Trace::trace(&*parent, &mut |any| visited.push(any.addr()));
        assert!(
            visited.contains(&string_child.as_any().addr()),
            "cached string-key child must be traced"
        );
        assert!(
            visited.contains(&symbol_child.as_any().addr()),
            "cached symbol-key child must be traced"
        );
        assert!(
            visited.contains(&symbol.as_any().addr()),
            "cached symbol key handle must be traced"
        );
    }

    #[test]
    fn arguments_shape_cache_is_direct_indexed_and_separates_forms_and_counts() {
        let mut map = Map::new_empty(None);
        assert!(map.arguments_shape(true, 0).is_none(), "cold cache");
        assert!(map.arguments_shape(false, 0).is_none(), "cold cache");
        let mapped = Map::new_empty(None);
        let unmapped = Map::new_empty(None);
        let mapped_two = Map::new_empty(None);
        map.set_arguments_shape(true, 0, mapped);
        map.set_arguments_shape(false, 0, unmapped);
        map.set_arguments_shape(true, 2, mapped_two);
        assert_eq!(
            map.arguments_shape(true, 0).map(|m| m.id()),
            Some(mapped.id())
        );
        assert_eq!(
            map.arguments_shape(false, 0).map(|m| m.id()),
            Some(unmapped.id())
        );
        assert_eq!(
            map.arguments_shape(true, 2).map(|m| m.id()),
            Some(mapped_two.id())
        );
        assert_ne!(
            map.arguments_shape(true, 0).map(|m| m.id()),
            map.arguments_shape(false, 0).map(|m| m.id()),
            "mapped and unmapped slots never alias"
        );
        assert!(map.arguments_shape(true, 1).is_none());
        assert!(map.arguments_shape(false, 2).is_none());
        assert!(
            map.arguments_shape(true, INLINE_FIELDS - 1).is_none(),
            "mapped count leaves only INLINE_FIELDS - 2 index slots"
        );
        assert!(
            map.arguments_shape(false, INLINE_FIELDS).is_none(),
            "unmapped count leaves INLINE_FIELDS - 1 index slots"
        );
        let max_mapped = Map::new_empty(None);
        let max_unmapped = Map::new_empty(None);
        map.set_arguments_shape(true, INLINE_FIELDS - 2, max_mapped);
        map.set_arguments_shape(false, INLINE_FIELDS - 1, max_unmapped);
        assert_eq!(
            map.arguments_shape(true, INLINE_FIELDS - 2).map(|m| m.id()),
            Some(max_mapped.id())
        );
        assert_eq!(
            map.arguments_shape(false, INLINE_FIELDS - 1)
                .map(|m| m.id()),
            Some(max_unmapped.id())
        );
        let mut fresh = Map::new_empty(None);
        fresh.set_arguments_shape(true, INLINE_FIELDS - 1, max_mapped);
        assert!(fresh.arguments_shape(true, INLINE_FIELDS - 1).is_none());
        assert!(
            fresh.arguments_shapes.is_none(),
            "an out-of-range record does not allocate the cache"
        );
    }

    #[test]
    fn trace_and_barrier_keep_cached_arguments_shapes_reachable() {
        let mut parent = Map::new_empty(None);
        let child = Map::new_empty(None);
        parent.set_arguments_shape(true, 3, child);
        let mut visited = Vec::new();
        Trace::trace(&*parent, &mut |any| visited.push(any.addr()));
        assert!(
            visited.contains(&child.as_any().addr()),
            "cached arguments shape must be traced"
        );
        let roots = [parent.as_any()];
        let swept = crate::heap::with_heap_mut(|heap| heap.collect(&roots));
        assert!(
            !swept.contains(&child.as_any().addr()),
            "a major collection must keep the cached arguments shape alive"
        );
        assert!(
            !parent.as_any().is_young(),
            "the rooted parent is promoted to old"
        );

        let young = Map::new_empty(None);
        parent.set_arguments_shape(true, 3, young);
        let swept = crate::heap::with_heap_mut(|heap| heap.collect_minor(&[]));
        assert!(
            !swept.contains(&young.as_any().addr()),
            "the write barrier must keep a young arguments shape alive across a minor"
        );
        assert!(young.as_any().is_live());
    }

    #[test]
    fn first_arguments_shape_store_on_an_old_map_records_the_barrier() {
        let mut parent = Map::new_empty(None);
        let roots = [parent.as_any()];
        let _ = crate::heap::with_heap_mut(|heap| heap.collect(&roots));
        assert!(
            !parent.as_any().is_young(),
            "the rooted parent is promoted to old"
        );
        assert!(
            parent.arguments_shapes.is_none(),
            "the old map has no arguments shape cache yet"
        );

        let young = Map::new_empty(None);
        parent.set_arguments_shape(false, 1, young);
        let swept = crate::heap::with_heap_mut(|heap| heap.collect_minor(&[]));
        assert!(
            !swept.contains(&young.as_any().addr()),
            "the first fill on an old map must barrier the young shape"
        );
        assert!(young.as_any().is_live());
    }

    #[test]
    #[cfg(target_pointer_width = "64")]
    fn map_layout_keeps_the_id_offset_and_payload_size() {
        // 288 + the 16-byte GcBox header is the 304-byte arena class.
        assert_eq!(std::mem::size_of::<Map>(), 288);
        assert_eq!(MAP_ID_OFFSET, 216);
    }

    #[test]
    fn small_index_handles_collisions_duplicates_and_forks() {
        let attrs = MapAttrs::new(true, true, true);
        let mut groups: HashMap<usize, Vec<AtomId>> = HashMap::new();
        let mut i = 0u32;
        while groups.values().all(|atoms| atoms.len() < 4) {
            let atom = crate::string::intern_utf8(&format!("collide{i}"));
            groups.entry(Map::small_slot(atom)).or_default().push(atom);
            i += 1;
        }
        let group = groups
            .into_values()
            .find(|atoms| atoms.len() >= 4)
            .expect("a colliding group");
        let mut map = Map::new_empty(None);
        for (ordinal, atom) in group.iter().take(4).enumerate() {
            assert_eq!(
                map.add_descriptor(PropertyKey::String(*atom), 0, attrs),
                ordinal
            );
        }
        map.add_descriptor(PropertyKey::String(group[0]), 0, attrs);
        assert_eq!(map.descriptor_count(), 5);
        assert_eq!(map.find_atom(group[0]), Some(0));
        for (ordinal, atom) in group.iter().enumerate().skip(1) {
            assert_eq!(map.find_atom(*atom), Some(ordinal));
            assert_eq!(map.field_offset(&PropertyKey::String(*atom)), Some(ordinal));
        }
        let missing = crate::string::intern_utf8("not-in-the-map");
        assert_eq!(map.find_atom(missing), None);
        let mut child = map
            .get_or_create_child(
                PropertyKey::String(crate::string::intern_utf8("child")),
                attrs,
            )
            .expect("forks");
        assert_eq!(child.find_atom(group[0]), Some(0));
        assert_eq!(child.find_atom(group[3]), Some(3));
        let grandchild = child
            .get_or_create_child(
                PropertyKey::String(crate::string::intern_utf8("grandchild")),
                attrs,
            )
            .expect("forks");
        assert_eq!(grandchild.find_atom(group[2]), Some(2));
        assert_eq!(grandchild.find_atom(missing), None);
    }

    #[test]
    fn map_trace_skips_descriptor_key_scans_without_symbols_and_visits_symbols() {
        let attrs = MapAttrs::new(true, true, true);
        let mut map = Map::new_empty(None);
        for name in ["a", "b", "c", "d"] {
            map.add_descriptor(PropertyKey::from_utf8(name), 0, attrs);
        }
        assert_eq!(map.symbol_keys & SYMBOL_DESCRIPTOR_KEY, 0);
        MAP_DESCRIPTOR_KEY_SCANS.with(|count| count.set(0));
        let mut visited = Vec::new();
        Trace::trace(&*map, &mut |any| visited.push(any.addr()));
        assert_eq!(
            MAP_DESCRIPTOR_KEY_SCANS.with(|count| count.get()),
            0,
            "a string-only map skips its descriptor key scan"
        );

        let symbol = Handle::new(crate::symbol::Symbol::new(None));
        map.add_descriptor(PropertyKey::Symbol(symbol), 0, attrs);
        assert_ne!(map.symbol_keys & SYMBOL_DESCRIPTOR_KEY, 0);
        MAP_DESCRIPTOR_KEY_SCANS.with(|count| count.set(0));
        let mut visited = Vec::new();
        Trace::trace(&*map, &mut |any| visited.push(any.addr()));
        assert_eq!(MAP_DESCRIPTOR_KEY_SCANS.with(|count| count.get()), 1);
        assert!(
            visited.contains(&symbol.as_any().addr()),
            "the symbol descriptor key is a traced edge"
        );

        // A forked child inherits the descriptor-symbol bit with the cloned
        // descriptor list and traces the same symbol.
        let child = map
            .get_or_create_child(PropertyKey::from_utf8("forked"), attrs)
            .expect("fork");
        assert_ne!(child.symbol_keys & SYMBOL_DESCRIPTOR_KEY, 0);
        let mut child_visited = Vec::new();
        Trace::trace(&*child, &mut |any| child_visited.push(any.addr()));
        assert!(child_visited.contains(&symbol.as_any().addr()));

        // Major and incremental collections keep the symbol alive.
        let roots = [map.as_any()];
        let swept = crate::heap::with_heap_mut(|heap| heap.collect(&roots));
        assert!(
            !swept.contains(&symbol.as_any().addr()),
            "a major must keep the symbol descriptor key alive"
        );
        let mut no_hook = |_dead: &[usize], _retain: &mut dyn FnMut(crate::heap::GcAny)| {};
        let mut slices = 0;
        let swept = loop {
            if let Some(swept) = crate::heap::with_heap_mut(|heap| {
                heap.collect_incremental(&roots, usize::MAX, false, &mut no_hook)
            }) {
                break swept;
            }
            slices += 1;
            assert!(slices < 64, "the incremental sweep loop must make progress");
        };
        assert!(
            !swept.contains(&symbol.as_any().addr()),
            "an incremental major must keep the symbol descriptor key alive"
        );
    }

    #[test]
    fn transition_only_symbol_keys_are_traced_and_barriered() {
        let attrs = MapAttrs::new(true, true, true);
        let mut map = Map::new_empty(None);
        let roots = [map.as_any()];
        let _ = crate::heap::with_heap_mut(|heap| heap.collect(&roots));
        assert!(!map.as_any().is_young(), "the rooted map is old");

        let symbol = Handle::new(crate::symbol::Symbol::new(None));
        let child = map.add_transition(PropertyKey::Symbol(symbol), 0, attrs);
        assert_ne!(
            map.symbol_keys & SYMBOL_TRANSITION_KEY,
            0,
            "add_transition records the transition-symbol bit"
        );
        assert_eq!(
            map.symbol_keys & SYMBOL_CACHE_KEY,
            0,
            "add_transition does not populate the transition cache"
        );
        assert_eq!(map.transition_cache.iter().flatten().count(), 0);

        let mut visited = Vec::new();
        Trace::trace(&*map, &mut |any| visited.push(any.addr()));
        assert!(
            visited.contains(&symbol.as_any().addr()),
            "the transition-only symbol key is a traced edge"
        );
        assert!(
            visited.contains(&child.as_any().addr()),
            "the transition child is a traced edge"
        );

        let swept = crate::heap::with_heap_mut(|heap| heap.collect_minor(&[]));
        assert!(
            !swept.contains(&symbol.as_any().addr()),
            "the transition-key barrier and trace keep the young symbol alive"
        );
        assert!(
            !swept.contains(&child.as_any().addr()),
            "the transition child survives the minor"
        );
    }

    #[test]
    fn minor_keeps_a_young_symbol_descriptor_on_an_old_map() {
        let attrs = MapAttrs::new(true, true, true);
        let mut map = Map::new_empty(None);
        let roots = [map.as_any()];
        let _ = crate::heap::with_heap_mut(|heap| heap.collect(&roots));
        assert!(!map.as_any().is_young(), "the rooted map is old");
        let symbol = Handle::new(crate::symbol::Symbol::new(None));
        map.add_descriptor(PropertyKey::Symbol(symbol), 0, attrs);
        let swept = crate::heap::with_heap_mut(|heap| heap.collect_minor(&[]));
        assert!(
            !swept.contains(&symbol.as_any().addr()),
            "the barrier and descriptor-symbol trace keep the young symbol alive"
        );
        assert!(symbol.as_any().is_live());
    }
}
