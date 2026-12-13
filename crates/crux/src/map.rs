//! Map (hidden class / shape descriptor).
//!
//! Part B: map-based object model. A Map describes the shape of an object —
//! its property descriptors (name, field offset, attributes), prototype, and
//! the transition tree to child maps created by adding new properties.
//!
//! Two objects with the same shape share one Map. Maps are immutable shapes;
//! mutations fork to a child map via the transition tree.
//!
//! A descriptor's field offset addresses the object's per-map storage:
//! offsets below `INLINE_FIELDS` index the in-object `in_fields` mirror;
//! offsets at or above it index the object's property vector at the same
//! position (a map describes every default-attributes key, so for any object
//! carrying the map those keys occupy the vector prefix in descriptor order —
//! see `JsObject`'s transition discipline).

use std::cell::{Cell, OnceCell};
use std::collections::HashMap;
use std::hash::BuildHasherDefault;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::handle::Handle;
use crate::heap::{FxHasher, GcAny, Trace};
use crate::object::JsObject;
use crate::property::PropertyKey;
use crate::string::AtomId;

/// A map descriptor: the name, field offset, and property attributes.
///
/// Attributes are stored as a bitmask: bit 0 = writable, bit 1 = enumerable,
/// bit 2 = configurable (matching PropertyDescriptor semantics).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct MapAttrs(u8);

impl MapAttrs {
    pub const fn new(writable: bool, enumerable: bool, configurable: bool) -> Self {
        Self((writable as u8) | ((enumerable as u8) << 1) | ((configurable as u8) << 2))
    }

    pub fn writable(self) -> bool {
        self.0 & 1 != 0
    }

    pub fn enumerable(self) -> bool {
        self.0 & 2 != 0
    }

    pub fn configurable(self) -> bool {
        self.0 & 4 != 0
    }
}

/// A hidden class descriptor: (property key, field offset, attributes).
pub type MapEntry = (PropertyKey, usize, MapAttrs);

/// A map (V8 hidden class): the shape of objects that share this map.
///
/// Maps are heap-allocated and identity-compared. Two objects with the same
/// shape share one Map.
pub struct Map {
    /// Unique identity for this map.
    id: u64,
    /// Ordered property descriptors. Field offsets below `INLINE_FIELDS`
    /// index the in-object `in_fields` mirror; offsets at or above it index
    /// the object's property vector (the descriptor ordinal is the vector
    /// slot for every map-carrying object).
    descriptors: Vec<MapEntry>,
    /// Prototype of objects described by this map.
    prototype: Option<Handle<JsObject>>,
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
    /// Whole-literal composite transitions (G3): a `Step::ObjectFast`'s key
    /// list → the FINAL child shape, so an object literal resolves its shape
    /// with one lookup instead of one per key. Only the all-default-attributes
    /// fork a literal makes (`MapAttrs::new(true, true, true)`) is keyed, and
    /// only the vector-free head's key list (a literal longer than
    /// `INLINE_FIELDS` skips the cache, as its tail keys go through the
    /// property vector). Bounded so an adversarial literal set cannot grow the
    /// shared canonical empty map without limit. The entries keep the shapes
    /// alive (each child reaches its parent through `back_pointer`).
    composite: HashMap<Box<[AtomId]>, Handle<Map>, BuildHasherDefault<FxHasher>>,
    /// Back-pointer to the parent map in the transition tree.
    back_pointer: Option<Handle<Map>>,
    /// Generation counter: bumped when this map's shape changes.
    generation: Cell<u32>,
    /// The most recent STRING-KEY transition, probed before `transitions`.
    /// A define loop rebuilds one shape sequence per iteration, so each
    /// parent map is asked for the same child on every iteration; the
    /// HashMap probe (an FxHash of the whole key plus a control-byte match)
    /// is pure overhead on that repeat, and a map forks exactly the children
    /// its shape supports, so one entry covers the repeat. Symbol keys keep
    /// the HashMap path (a symbol is a heap edge the cell would have to
    /// trace for every map); the cell's child is already kept alive by
    /// `transitions`, and it is traced below anyway.
    last_transition: Cell<Option<TransitionChild>>,
    /// Lazily built `key → descriptor ordinal` index for wide shapes, so a
    /// lookup is O(1) after one build instead of O(n) per call. Built on the
    /// first `find` above `SHAPE_INDEX_CROSSOVER`; cleared by
    /// `add_descriptor` (the only shape mutation). The descriptor vector owns
    /// and traces the same keys, so the index holds no GC edge of its own and
    /// needs no trace entry.
    shape_index: OnceCell<Box<ShapeIndex>>,
}

/// A map's key → descriptor-ordinal index (Fx-hashed: the keys are atom ids or
/// symbol values, not attacker-controlled text).
type ShapeIndex = HashMap<PropertyKey, usize, BuildHasherDefault<FxHasher>>;

/// A map's most recent string-key transition (see `Map::last_transition`).
#[derive(Debug, Clone, Copy)]
pub struct TransitionChild {
    pub atom: AtomId,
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

impl Trace for Map {
    fn trace(&self, visit: &mut dyn FnMut(GcAny)) {
        if let Some(proto) = self.prototype {
            proto.trace(visit);
        }
        // Descriptor and transition keys are `PropertyKey`s; the Symbol
        // variant holds a GC handle, so the keys are heap edges too.
        for entry in &self.descriptors {
            entry.0.trace(visit);
        }
        for ((key, _attrs), child) in &self.transitions {
            key.trace(visit);
            child.trace(visit);
        }
        for child in self.composite.values() {
            child.trace(visit);
        }
        if let Some(last) = self.last_transition.get() {
            last.child.trace(visit);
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
            prototype,
            transitions: HashMap::default(),
            composite: HashMap::default(),
            back_pointer,
            generation: Cell::new(0),
            last_transition: Cell::new(None),
            shape_index: OnceCell::new(),
        })
    }

    /// The prototype every object on this map inherits (forked children copy
    /// it), so a cached shape can construct its objects without resolving the
    /// intrinsic that produced the prototype again.
    pub fn prototype(&self) -> Option<Handle<JsObject>> {
        self.prototype
    }

    /// Return the map's unique identity.
    pub fn id(&self) -> u64 {
        self.id
    }

    /// The number of properties described by this map.
    pub fn descriptor_count(&self) -> usize {
        self.descriptors.len()
    }

    /// The attributes of the descriptor at `ordinal`, without the key clone
    /// `descriptor_at` pays (a caller that already has the key does not need
    /// it back).
    pub fn attrs_at(&self, ordinal: usize) -> Option<MapAttrs> {
        self.descriptors.get(ordinal).map(|(_, _, attrs)| *attrs)
    }

    /// Whether this map describes a plain, empty object (no properties).
    pub fn is_empty(&self) -> bool {
        self.descriptors.is_empty()
    }

    /// Look up a property key in this map's descriptors.
    ///
    /// A wide shape serves the ordinal from a lazily built key→ordinal index
    /// (O(1) after one build); a narrow one keeps the linear scan, which is
    /// cheaper than the index's key hash for the shape sizes the corpus
    /// actually contains. `SLAG_SHAPE_INDEX=0` forces the scan on every shape
    /// for a same-binary A/B.
    pub fn find(&self, key: &PropertyKey) -> Option<usize> {
        if shape_index_enabled() && self.descriptors.len() > SHAPE_INDEX_CROSSOVER {
            let index = self.shape_index.get_or_init(|| {
                Box::new(
                    self.descriptors
                        .iter()
                        .enumerate()
                        .map(|(ordinal, (key, _, _))| (key.clone(), ordinal))
                        .collect(),
                )
            });
            return index.get(key).copied();
        }
        self.descriptors.iter().position(|(k, _, _)| k == key)
    }

    /// Return the field offset for a property key in this map's descriptors,
    /// or `None` if the key is not described by this map. Every descriptor's
    /// offset is its ordinal (`add_descriptor` assigns the next slot), so this
    /// shares `find`'s index instead of scanning a second time.
    pub fn field_offset(&self, key: &PropertyKey) -> Option<usize> {
        let ordinal = self.find(key)?;
        self.descriptors.get(ordinal).map(|(_, offset, _)| *offset)
    }

    /// The descriptor at `index`, in descriptor order (the order keys were
    /// added as the map forked down its transition chain): the key, its
    /// field offset, and its attributes. `None` past the end. The Option-3
    /// vector-free materialize rebuilds an object's property vector from
    /// these (a map describes every key its object stores while the object's
    /// vector is deferred, in exactly the vector order the defines produced).
    pub fn descriptor_at(&self, index: usize) -> Option<(PropertyKey, usize, MapAttrs)> {
        self.descriptors
            .get(index)
            .map(|(key, offset, attrs)| (key.clone(), *offset, *attrs))
    }

    /// Add a property descriptor, returning the assigned field offset.
    pub fn add_descriptor(&mut self, key: PropertyKey, _offset: usize, attrs: MapAttrs) -> usize {
        let field = self.descriptors.len();
        // A symbol key is a heap edge: a young symbol added to an old map must
        // be recorded (the map's trace visits its descriptor keys).
        if let PropertyKey::Symbol(symbol) = &key {
            crate::heap::write_barrier_handle(self, *symbol);
        }
        self.descriptors.push((key, field, attrs));
        // The index is a function of the descriptor vector. A descriptor is
        // only appended while a shape is being built, before any lookup, so
        // this normally clears an unbuilt cell.
        self.shape_index.take();
        self.generation.set(self.generation.get().wrapping_add(1));
        field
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
        // The child describes the parent's whole shape plus the new key
        // (`add_descriptor` assigns the next offset, so the parent's
        // descriptor count is the child's field offset for the new key).
        child.descriptors = self.descriptors.clone();
        child.add_descriptor(key.clone(), 0, attrs);
        // The transition table stores a young child map in a possibly-old
        // parent: an old->young edge the minor collector must know about.
        crate::heap::write_barrier_handle(self, child);
        self.transitions.insert((key, attrs), child);
        child
    }

    /// Get or create a child map for a new property key. A map describes
    /// every key its objects append (there is no descriptor cap): the new
    /// key's offset is the parent's descriptor count, and the caller is
    /// responsible for appending the key at that vector position (the
    /// L1c transition discipline on `JsObject`). Returns `None` only when
    /// the caller passes a `&mut` to a map that cannot fork.
    pub fn get_or_create_child(
        &mut self,
        key: PropertyKey,
        attrs: MapAttrs,
    ) -> Option<Handle<Map>> {
        let atom = match &key {
            PropertyKey::String(atom) => Some(*atom),
            _ => None,
        };
        // The repeat-transition fast path: a define loop rebuilding one shape
        // sequence asks each parent for the same child every iteration.
        if let Some(atom) = atom
            && let Some(last) = self.last_transition.get()
            && last.atom == atom
            && last.attrs == attrs
        {
            return Some(last.child);
        }
        if let Some(child) = self.transitions.get(&(key.clone(), attrs)) {
            if let Some(atom) = atom {
                self.last_transition.set(Some(TransitionChild {
                    atom,
                    attrs,
                    child: *child,
                }));
            }
            return Some(*child);
        }
        // The offset must come from the box layout, never a literal.
        let back = unsafe { Handle::<Map>::from_payload(self) };
        let mut child = Map::new(self.prototype, Some(back));
        // The child describes the parent's whole shape plus the new key
        // (`add_descriptor` assigns the next offset, so the parent's
        // descriptor count is the child's field offset for the new key).
        child.descriptors = self.descriptors.clone();
        child.add_descriptor(key.clone(), 0, attrs);
        // The transition table stores a young child map in a possibly-old
        // parent: an old->young edge the minor collector must know about.
        crate::heap::write_barrier_handle(self, child);
        self.transitions.insert((key, attrs), child);
        if let Some(atom) = atom {
            self.last_transition
                .set(Some(TransitionChild { atom, attrs, child }));
        }
        Some(child)
    }

    /// Get the generation counter (for IC invalidation).
    pub fn generation(&self) -> u32 {
        self.generation.get()
    }

    /// The cached whole-literal shape for exactly `names` (G3), if the
    /// composite transition was recorded. The caller must use only the
    /// all-default-attributes fork a `Step::ObjectFast` makes.
    pub fn composite_child(&self, names: &[AtomId]) -> Option<Handle<Map>> {
        self.composite.get(names).copied()
    }

    /// Record the whole-literal shape for `names` (G3). A no-op once the
    /// cache is at its cap, so a program with many distinct literal shapes
    /// cannot grow the shared canonical empty map without limit (the uncached
    /// shapes still resolve through the transition tree).
    pub fn set_composite_child(&mut self, names: &[AtomId], child: Handle<Map>) {
        const COMPOSITE_CAP: usize = 1024;
        if self.composite.len() < COMPOSITE_CAP {
            // The cache stores a young shape in a possibly-old map: an old->young
            // edge the minor collector must know about.
            crate::heap::write_barrier_handle(self, child);
            self.composite.insert(names.into(), child);
        }
    }
}

/// Descriptor widths at or below this keep the linear scan: over a handful of
/// interned-atom keys a scan is cheaper than hashing into the index. Matches
/// `JsObject`'s property-vector index crossover (`INDEX_THRESHOLD`). The corpus
/// census found no shape wider than this, so the index is insurance for wide
/// object shapes, not a win on the current rows.
const SHAPE_INDEX_CROSSOVER: usize = 16;

/// `SLAG_SHAPE_INDEX=0` forces the linear scan for every shape. Cached once: a
/// per-call `std::env::var` would take the environment lock inside a hot path.
fn shape_index_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        std::env::var("SLAG_SHAPE_INDEX")
            .map(|value| value != "0")
            .unwrap_or(true)
    })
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
    entries: Vec<(Option<u64>, Handle<Map>)>,
}

/// One direct-mapped slot, 16 bytes so the whole table stays a few cache
/// lines. `map: None` marks the slot empty (object ids can be any `u64`,
/// including 0); `key` is `u64::MAX` for the null prototype, which has no id.
#[derive(Clone, Copy)]
struct EmptyMapSlot {
    key: u64,
    map: Option<Handle<Map>>,
}

/// Power of two; the corpus' object creation is monomorphic per site, so a
/// handful of slots would do — the size only spreads distinct prototypes.
const EMPTY_MAP_DIRECT_SLOTS: usize = 64;

fn empty_map_key(prototype: Option<Handle<JsObject>>) -> u64 {
    prototype.map(|p| p.id()).unwrap_or(u64::MAX)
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
            self.fill(key.unwrap_or(u64::MAX), map);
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
    // Every constructor that takes a prototype funnels through here, so this
    // is where a new link is registered with the elements protector before any
    // child can record a clean-chain verdict against it.
    crate::object::mark_prototype(prototype.as_ref());
    let key = empty_map_key(prototype);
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
            .find(|(k, _)| k.unwrap_or(u64::MAX) == key)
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
        cache.entries.push((prototype.map(|p| p.id()), handle));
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

    /// A width comfortably past `SHAPE_INDEX_CROSSOVER`.
    const LET_WIDE: usize = 64;

    #[test]
    fn map_attrs_bits() {
        let a = MapAttrs::new(true, false, false);
        assert!(a.writable());
        assert!(!a.enumerable());
        assert!(!a.configurable());

        let b = MapAttrs::new(false, true, false);
        assert!(!b.writable());
        assert!(b.enumerable());
        assert!(!b.configurable());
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
    fn wide_shape_index_serves_every_descriptor() {
        // Above the crossover the index is built on the first lookup; every
        // ordinal must resolve, and an absent key must stay absent.
        let mut map = Map::new_empty(None);
        let keys: Vec<PropertyKey> = (0..LET_WIDE)
            .map(|i| PropertyKey::from_utf8(&format!("k{i}")))
            .collect();
        for (ordinal, key) in keys.iter().enumerate() {
            let field = map.add_descriptor(key.clone(), 0, MapAttrs::new(true, true, true));
            assert_eq!(field, ordinal);
        }
        assert!(map.descriptor_count() > SHAPE_INDEX_CROSSOVER);
        for (ordinal, key) in keys.iter().enumerate() {
            assert_eq!(map.find(key), Some(ordinal));
            assert_eq!(map.field_offset(key), Some(ordinal));
        }
        assert_eq!(map.find(&PropertyKey::from_utf8("absent")), None);
    }

    #[test]
    fn adding_a_descriptor_invalidates_a_built_index() {
        // The index is a function of the descriptor vector: a later append
        // must not serve a stale ordinal for the new key.
        let mut map = Map::new_empty(None);
        for i in 0..LET_WIDE {
            map.add_descriptor(
                PropertyKey::from_utf8(&format!("k{i}")),
                0,
                MapAttrs::new(true, true, true),
            );
        }
        // Build the index.
        assert_eq!(map.find(&PropertyKey::from_utf8("k0")), Some(0));
        let late = PropertyKey::from_utf8("late");
        let field = map.add_descriptor(late.clone(), 0, MapAttrs::new(true, true, true));
        assert_eq!(map.find(&late), Some(field));
        assert_eq!(map.field_offset(&late), Some(field));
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

    /// The direct-mapped fast path must agree with the authoritative list for
    /// every prototype, including ones that share a slot (more prototypes than
    /// slots) and a repeat ask after the list has been re-scanned.
    #[test]
    fn canonical_empty_map_direct_path_agrees_with_the_list() {
        let protos: Vec<_> = (0..(super::EMPTY_MAP_DIRECT_SLOTS * 3))
            .map(|_| JsObject::ordinary_object_create(None))
            .collect();
        let first: Vec<_> = protos
            .iter()
            .map(|proto| canonical_empty_map(Some(*proto)).id())
            .collect();
        // A second pass hits the direct slots (and the collision fallback for
        // the prototypes that share one).
        for (proto, id) in protos.iter().zip(&first) {
            assert_eq!(canonical_empty_map(Some(*proto)).id(), *id);
        }
        // Every prototype has its own map, so a slot collision can never serve
        // the wrong one.
        let mut ids = first.clone();
        ids.sort_unstable();
        ids.dedup();
        assert_eq!(ids.len(), first.len());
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
}
