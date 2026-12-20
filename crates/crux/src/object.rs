//! Ordinary and exotic objects (spec ch. 10).
//!
//! Phase 5 completes the object model: properties are data or accessor
//! descriptors (spec 6.2.5) with full `ValidateAndApplyPropertyDescriptor`
//! semantics (10.1.6.4), and every essential internal method dispatches on
//! the object's `ObjectKind` with ordinary fallthrough. Exotic objects:
//! Array (10.4.2, length/index synchronization), String (10.4.3, virtual
//! code-unit properties), and Arguments (10.4.4, mapped parameters).
//! Integer-Indexed, Proxy, and Module namespace exotics join with their
//! owning phases (12, 16, 7).

use std::cell::{Cell, Ref, RefCell, RefMut};
use std::fmt;
use std::hash::BuildHasherDefault;
use std::mem::MaybeUninit;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::error::{ErrorKind, JsError};
use crate::function::call;
use crate::handle::Handle;
use crate::heap::{FxHasher, GcAny, Trace};
use crate::host::LookupPhase;
use crate::host_array::HostArrayOps;
use crate::map::{Map, MapAttrs, canonical_arguments_empty_map, canonical_empty_map};
use crate::ops::{same_value, same_value_zero};
use crate::property::{PropertyDescriptor, PropertyKey};
use crate::string::{AtomId, JsString, callee_atom, length_atom, lookup};
use crate::symbol::well_known;
use crate::value::{Value, ValueKind, is_callable};

/// The property key `"length"`, built from the cached atom. Every array
/// creation, every array length write and every define on an array needs this
/// key, and `PropertyKey::from_utf8` re-interns it on each call — a `Vec<u16>`
/// allocation plus the interner's process-wide lock.
fn length_key() -> PropertyKey {
    PropertyKey::String(length_atom())
}

/// Whether `key` is the string `"length"`, compared by atom id for the same
/// reason as [`length_key`]: the comparison sites are on the per-write path
/// (`write_data_property`, the ordinary define fast path), where interning
/// just to compare is pure cost.
fn is_length_key(key: &PropertyKey) -> bool {
    matches!(key, PropertyKey::String(id) if *id == length_atom())
}

/// The arguments-list length cap shared by the fast path and
/// `create_list_from_array_like`: a finite non-negative integer no larger than
/// 2^20.
fn arguments_fast_length(value: Value) -> Option<usize> {
    let length = value.as_number()?;
    if !length.is_finite() || length < 0.0 || length.fract() != 0.0 || length > (1 << 20) as f64 {
        return None;
    }
    Some(length as usize)
}

const ITERATOR_SYMBOL_DESCRIPTION: &[u16] = &[
    b'S' as u16,
    b'y' as u16,
    b'm' as u16,
    b'b' as u16,
    b'o' as u16,
    b'l' as u16,
    b'.' as u16,
    b'i' as u16,
    b't' as u16,
    b'e' as u16,
    b'r' as u16,
    b'a' as u16,
    b't' as u16,
    b'o' as u16,
    b'r' as u16,
];

/// Whether `key` is the canonical `@@iterator` well-known symbol. The quick
/// description check skips `well_known` (and its heap lookup/allocation) for
/// every other symbol; the pointer check then rejects a user symbol with the
/// same description.
fn is_well_known_iterator_key(key: &PropertyKey) -> bool {
    let PropertyKey::Symbol(symbol) = key else {
        return false;
    };
    let Some(description) = &symbol.description else {
        return false;
    };
    if description.as_slice() != ITERATOR_SYMBOL_DESCRIPTION {
        return false;
    }
    symbol.ptr_eq(crate::symbol::well_known("iterator"))
}

thread_local! {
    /// The realm objects created right now belong to. Realm bootstrap sets it
    /// (a realm's global object and its intrinsics are built before the realm
    /// record exists, so the prototype cannot answer yet); elsewhere it is 0
    /// and [`realm_for`] falls back to the prototype. 0 is "no realm".
    static CREATION_REALM: Cell<u32> = const { Cell::new(0) };
}

/// The realm objects created right now belong to, for the one case a
/// prototype cannot answer; 0 when nothing says.
pub fn current_realm() -> u32 {
    CREATION_REALM.with(Cell::get)
}

/// Run `body` with `realm` as the realm of every object created inside it.
/// Restores the previous realm on the way out (realm bootstrap can nest: a host
/// builds a context while another is being built).
pub fn with_realm<T>(realm: u32, body: impl FnOnce() -> T) -> T {
    struct Restore(u32);
    impl Drop for Restore {
        fn drop(&mut self) {
            CREATION_REALM.with(|slot| slot.set(self.0));
        }
    }
    let previous = set_current_realm(realm);
    let _restore = Restore(previous);
    body()
}

/// Set the realm objects created right now belong to, answering the previous
/// one. The runtime's execution-context stack mirrors its push and pop on this
/// pair, so an object created while code runs belongs to the realm that code
/// runs in; [`with_realm`] is the scoped form.
pub fn set_current_realm(realm: u32) -> u32 {
    CREATION_REALM.with(|slot| slot.replace(realm))
}

/// The realm a fresh object belongs to: the realm of the prototype it is
/// created on, or — for an object that has none — the realm being built.
///
/// The prototype comes first because it is the more specific fact: a realm
/// builds its own intrinsics, so `{}` created from realm A's `%Object.prototype%`
/// belongs to A even when the realm being executed differs (a cross-realm
/// constructor call, which V8's map-carried native context answers the same
/// way). Only a protoless object needs the ambient: realm bootstrap creates the
/// global object and `%Object.prototype%` before anything can name a realm, and
/// `Object.create(null)` has no prototype to ask.
fn realm_for(prototype: Option<Handle<JsObject>>) -> u32 {
    match prototype {
        Some(object) => object.realm(),
        None => current_realm(),
    }
}

thread_local! {
    /// The object ids this thread may still hand out: the next one and the
    /// end of the block it reserved (see [`next_object_id`]).
    static OBJECT_IDS: std::cell::Cell<(u64, u64)> = const { std::cell::Cell::new((0, 0)) };
    /// Primitive-wrapper boxes the arena sweep dropped since the runtime
    /// last drained the queue. Each entry is the wrapper's object id; the
    /// runtime (which keeps the id-keyed per-object data tables) removes the
    /// matching records at its next collection trigger. Ids are
    /// process-global and never reused, so a stale id in the queue is a
    /// harmless no-op for an agent that never registered it.
    static DEAD_WRAPPER_IDS: std::cell::RefCell<Vec<u64>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// Drain the ids of the primitive-wrapper boxes the sweep dropped since the
/// last call ([`Agent::maybe_collect`] runs it at every collection trigger).
pub fn take_dead_wrapper_ids() -> Vec<u64> {
    DEAD_WRAPPER_IDS.with(|queue| std::mem::take(&mut *queue.borrow_mut()))
}

/// The next unreserved block of object ids.
static OBJECT_ID_BLOCKS: AtomicU64 = AtomicU64::new(1);

/// The identity hash a host keys a table by, from an object id
/// (`v8::Object::GetIdentityHash`).
///
/// Ids are consecutive, so folding one to the width a host sees must mix it:
/// keeping only the low bits (or forcing the low bit non-zero) makes every
/// neighbouring pair collide, which turns a host's table into a linear probe.
/// The result is odd, so it is never zero — a host reads zero as "no identity".
pub fn identity_hash(id: u64) -> i32 {
    let mut mixed = id.wrapping_add(0x9E37_79B9_7F4A_7C15);
    mixed = (mixed ^ (mixed >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    mixed = (mixed ^ (mixed >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    mixed ^= mixed >> 31;
    ((mixed as u32) | 1) as i32
}

/// How many ids a thread reserves at once. One atomic per block rather than one
/// per object is what keeps the construct hot path (GC-5) to a cell update,
/// which is why the counter was thread-local to begin with.
const OBJECT_ID_BLOCK: u64 = 1 << 16;

/// The next object identity key (see [`JsObject::id`]).
///
/// The ids must be unique for the whole *process*, not per thread: a
/// `SharedIsolate` enters one heap on whichever thread takes its lock, and the
/// id-keyed tables (promises, generators, the wrapper data) live on that heap.
/// Two threads numbering from the same base make a plain object answer
/// `is_promise` for another thread's promise — celld's `__readResponse returned
/// a promise` 500, about one run in ten.
fn next_object_id() -> u64 {
    OBJECT_IDS.with(|ids| {
        let (next, end) = ids.get();
        if next < end {
            ids.set((next + 1, end));
            return next;
        }
        let start = OBJECT_ID_BLOCKS.fetch_add(OBJECT_ID_BLOCK, Ordering::Relaxed);
        ids.set((start + 1, start + OBJECT_ID_BLOCK));
        start
    })
}

/// The data/accessor union of a stored property (spec 6.2.5 table).
#[derive(Debug, Clone, PartialEq)]
pub enum PropertyKind {
    Data {
        value: Value,
        writable: bool,
    },
    /// Absent accessor halves are canonicalized to `Value::Undefined`.
    Accessor {
        get: Value,
        set: Value,
    },
}

/// A fully populated own property: attributes plus a data or accessor value.
#[derive(Debug, Clone, PartialEq)]
pub struct Property {
    pub kind: PropertyKind,
    pub enumerable: bool,
    pub configurable: bool,
}

impl Trace for PropertyKind {
    fn trace(&self, visit: &mut dyn FnMut(GcAny)) {
        match self {
            PropertyKind::Data { value, .. } => value.trace(visit),
            PropertyKind::Accessor { get, set } => {
                if !get.is_undefined() {
                    get.trace(visit);
                }
                if !set.is_undefined() {
                    set.trace(visit);
                }
            }
        }
    }
}

impl Trace for Property {
    fn trace(&self, visit: &mut dyn FnMut(GcAny)) {
        self.kind.trace(visit);
    }
}

/// One stored property: its key and descriptor.
type PropEntry = (PropertyKey, Property);

/// The inline capacity of the property vector: entries beyond this many live
/// in an arena-allocated [`PropSlots`] box.
const INLINE_PROPS: usize = 2;

/// An arena-allocated, GC-owned property slot array (Phase 3b). The box holds
/// the live count and the reserved capacity; the entries themselves sit in the
/// box's trailing storage (see `Gc::with_tail`), so a spilled property vector
/// is one arena slot, traced and swept as one box, instead of a per-object
/// `Vec` allocated and reallocated through libc.
///
/// Entries are plain data — interned atoms, `Value` words and `Handle`s, none
/// owning Rust-heap storage — so there is no per-entry drop; the collector
/// traces the live prefix `[0, len)`.
#[repr(C)]
pub struct PropSlots {
    len: Cell<u32>,
    cap: u32,
    /// Zero-length marker at the entries offset; the storage is the box's
    /// trailing bytes, never this field.
    data: [PropEntry; 0],
}

impl PropSlots {
    /// Byte offset of the first entry from this header's address. `with_tail`
    /// places the tail at `align_up(header + size_of::<PropSlots>(), align)`,
    /// which equals this offset because the header is a word plus the
    /// zero-length array marker (the same layout `InlineArray` uses).
    const ENTRIES_OFFSET: usize = std::mem::offset_of!(PropSlots, data);

    /// Allocate an empty slot array with room for `cap` entries, in the GC
    /// arena with the entries in the same slot.
    fn new_box(cap: usize) -> Handle<PropSlots> {
        assert!(
            std::mem::align_of::<PropEntry>() <= std::mem::align_of::<usize>(),
            "a property entry must not out-align a word"
        );
        assert!(
            std::mem::offset_of!(PropSlots, data) == std::mem::size_of::<usize>(),
            "the entries offset must match the tail placement"
        );
        let cap = u32::try_from(cap).expect("a property vector capacity must fit in u32");
        let bytes = (cap as usize).saturating_mul(std::mem::size_of::<PropEntry>());
        let tail_align = std::mem::align_of::<PropEntry>().max(Self::ENTRIES_OFFSET);
        // SAFETY: the tail is `cap` entries at `ENTRIES_OFFSET` from the
        // payload, and `len`/`cap` describe the live prefix; `trace` visits
        // exactly `[0, len)`.
        unsafe {
            Handle::<PropSlots>::with_tail(bytes, tail_align, |payload, _tail| {
                payload.write(PropSlots {
                    len: Cell::new(0),
                    cap,
                    data: [],
                });
            })
        }
    }

    #[inline]
    fn entries_ptr(&self) -> *mut PropEntry {
        (self as *const Self as *mut u8).wrapping_add(Self::ENTRIES_OFFSET) as *mut PropEntry
    }

    #[inline]
    fn len(&self) -> usize {
        self.len.get() as usize
    }

    #[inline]
    fn capacity(&self) -> usize {
        self.cap as usize
    }

    #[inline]
    fn entries(&self) -> &[PropEntry] {
        // SAFETY: `[0, len)` entries are initialized in the box's trailing
        // storage, which the box owns.
        unsafe { std::slice::from_raw_parts(self.entries_ptr(), self.len.get() as usize) }
    }

    /// Move `entry` into the next slot; false when the box is full.
    fn try_push(&self, entry: PropEntry) -> bool {
        let len = self.len.get() as usize;
        if len == self.capacity() {
            return false;
        }
        // SAFETY: `len < cap` is inside the trailing storage.
        unsafe { self.entries_ptr().add(len).write(entry) };
        self.len.set((len + 1) as u32);
        true
    }

    fn clear(&self) {
        self.len.set(0);
    }

    fn truncate(&self, len: usize) {
        if len < self.len.get() as usize {
            self.len.set(len as u32);
        }
    }

    /// Remove and return the entry at `index`, shifting the tail left.
    fn remove(&self, index: usize) -> PropEntry {
        let len = self.len.get() as usize;
        debug_assert!(index < len);
        // SAFETY: `index < len <= cap`; the trailing entries are initialized
        // and owned by this box.
        unsafe {
            let ptr = self.entries_ptr();
            let entry = ptr.add(index).read();
            std::ptr::copy(ptr.add(index + 1), ptr.add(index), len - index - 1);
            self.len.set((len - 1) as u32);
            entry
        }
    }

    /// Move the entry at `index` out without removing it from the count (the
    /// caller clears the box immediately after moving the surviving prefix).
    fn take_entry(&self, index: usize) -> PropEntry {
        debug_assert!(index < self.len.get() as usize);
        // SAFETY: `index` is inside the live prefix.
        unsafe { self.entries_ptr().add(index).read() }
    }
}

impl Trace for PropSlots {
    fn trace(&self, visit: &mut dyn FnMut(GcAny)) {
        for entry in self.entries() {
            entry.trace(visit);
        }
    }

    const DROP_MAY_RELEASE: bool = false;

    fn drop_releases_heap(&self) -> bool {
        false
    }
}

/// An inline-capacity property vector (GC-5, V8's in-object properties):
/// the first `INLINE_PROPS` entries live inside the object, so the common
/// small object (a constructor's fresh `this` with a couple of fields) never
/// allocates the property buffer. When the inline capacity is exceeded the
/// inline entries move into an arena-allocated [`PropSlots`] box, so the live
/// entries are always one contiguous region and `Deref` exposes the slice
/// interface the property machinery uses (`len`, `iter`, indexing, `first`,
/// `last`, `position`).
pub struct SmallProps {
    inline: [MaybeUninit<PropEntry>; INLINE_PROPS],
    len: usize,
    /// The spilled entries when `len > INLINE_PROPS`. Retained (with box
    /// `len == 0`) after a shrink back into the inline array so the next spill
    /// reuses the box's capacity, like the old `Vec` retained its buffer.
    slots: Option<Handle<PropSlots>>,
}

/// Inline field capacity for fresh objects (Part B, B5.2). The map assigns
/// property offsets below this into the in-object `in_fields` array; a key
/// whose descriptor offset is at or above it is stored in the property
/// vector at that offset (the vector position equals the descriptor ordinal
/// for every map-carrying object — the L1c transition discipline).
/// `pub` so the runtime's constructor-boilerplate presize can cap how many
/// keys a map may describe before their values are stored (pre-described
/// fields only exist as in-object holes).
///
/// Seven slots: a descriptor below this is a single-load
/// machine-addressable in-object field served by the compiled shape gate,
/// and the vector-free field-only state covers ordinary records up to this
/// many keys. Keys past the cap are Option-1 vector-pinned (the probe
/// measured ~30% slower compiled reads at scale for a >cap ordinal — the
/// vector is a RefCell'd sometimes-inline store, not addressable). The
/// cost is the Cells on every `JsObject` of every kind; the field/vector
/// boundary, the vector-free materialize threshold, and the JIT shape gate
/// all follow this constant.
pub const INLINE_FIELDS: usize = 7;

/// The own-property vector plus a lock-free mirror of its length.
///
/// The mirror exists for the compiled member probes, which need "this
/// receiver's own string-keyed properties cannot shadow the chain" as a
/// machine-readable test (`len() == 0`). The length itself lives inside a
/// `RefCell` payload, whose offset is not guaranteed, so there is no
/// `offset_of!` for it — hence a mirror beside the cell.
///
/// It is refreshed by the guard [`Props::borrow_mut`] returns, so no mutation
/// site can forget it: the discipline that keeps a mirror honest is structural
/// rather than a rule to remember. A mutation through `borrow_mut` that leaves
/// the length unchanged still pays one store, which is noise beside the define
/// it is part of.
pub struct Props {
    inner: RefCell<SmallProps>,
    len: Cell<u32>,
    /// The owning object's handle (a self-reference, not an edge), linked by
    /// `JsObject::link_self_handle`: lets a mutation that installs a young
    /// [`PropSlots`] box take the old-object write barrier at guard drop.
    owner: Cell<Option<Handle<JsObject>>>,
}

/// The mutation guard for [`Props`]: derefs to the vector and refreshes the
/// length mirror when dropped.
pub struct PropsMut<'a> {
    inner: RefMut<'a, SmallProps>,
    len: &'a Cell<u32>,
    owner: Option<Handle<JsObject>>,
    slots_before: Option<Handle<PropSlots>>,
}

impl Clone for Props {
    fn clone(&self) -> Self {
        let inner = self.inner.borrow().clone();
        Self {
            inner: RefCell::new(inner),
            len: self.len.clone(),
            owner: Cell::new(None),
        }
    }
}

impl Props {
    pub fn new() -> Self {
        Self {
            inner: RefCell::new(SmallProps::new()),
            len: Cell::new(0),
            owner: Cell::new(None),
        }
    }

    /// Record the owning object so a spilled-property growth can take its
    /// write barrier; called once, right after the object's box exists.
    fn set_owner(&self, owner: Handle<JsObject>) {
        self.owner.set(Some(owner));
    }

    pub fn borrow(&self) -> Ref<'_, SmallProps> {
        self.inner.borrow()
    }

    pub fn try_borrow(&self) -> Result<Ref<'_, SmallProps>, std::cell::BorrowError> {
        self.inner.try_borrow()
    }

    pub fn borrow_mut(&self) -> PropsMut<'_> {
        let inner = self.inner.borrow_mut();
        let slots_before = inner.slots;
        PropsMut {
            inner,
            len: &self.len,
            owner: self.owner.get(),
            slots_before,
        }
    }

    /// The mirrored length: exact for any object small enough to be a `u32`
    /// property vector, saturating above (a saturating mirror can only ever
    /// report "non-empty", which is the conservative answer).
    pub fn len(&self) -> u32 {
        self.len.get()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

impl Default for Props {
    fn default() -> Self {
        Self::new()
    }
}

impl std::ops::Deref for PropsMut<'_> {
    type Target = SmallProps;

    fn deref(&self) -> &SmallProps {
        &self.inner
    }
}

impl std::ops::DerefMut for PropsMut<'_> {
    fn deref_mut(&mut self) -> &mut SmallProps {
        &mut self.inner
    }
}

impl Drop for PropsMut<'_> {
    fn drop(&mut self) {
        self.len
            .set(u32::try_from(self.inner.len()).unwrap_or(u32::MAX));
        if let Some(slots) = self.inner.slots {
            // A mutation that installed a new slot box created an old-object
            // -> young-box edge; remember the object so the next minor traces
            // it.
            if let Some(owner) = self.owner {
                let installed = match self.slots_before {
                    Some(before) => !Handle::ptr_eq(before, slots),
                    None => true,
                };
                if installed {
                    crate::heap::write_barrier_owner(owner.as_any(), slots.as_any());
                }
            }
            // The slot box owns the entries now; an old slot box that gained a
            // young property value must be in the remembered set itself (a
            // minor tracing the JsObject stops at the old child box).
            crate::heap::write_barrier_box(&*slots);
        }
    }
}

impl Trace for Props {
    fn trace(&self, visit: &mut dyn FnMut(GcAny)) {
        // `RefCell`'s trace skips a cell that is mutably borrowed
        // mid-collection (per-allocation `--gc-stress`), which the guard keeps
        // working because the borrow is the same `RefMut`.
        self.inner.trace(visit);
    }

    fn heap_size(&self) -> usize {
        self.inner.try_borrow().map_or(0, |inner| inner.heap_size())
    }
}

impl Default for SmallProps {
    fn default() -> Self {
        Self::new()
    }
}

impl SmallProps {
    pub fn new() -> Self {
        Self {
            inline: [const { MaybeUninit::uninit() }; INLINE_PROPS],
            len: 0,
            slots: None,
        }
    }

    fn slice(&self) -> &[PropEntry] {
        if self.len <= INLINE_PROPS {
            // SAFETY: entries `[0, len)` are initialized.
            unsafe { std::slice::from_raw_parts(self.inline.as_ptr() as *const _, self.len) }
        } else {
            self.slots
                .as_ref()
                .expect("a spilled property vector lives in its slot box")
                .entries()
        }
    }

    fn slice_mut(&mut self) -> &mut [PropEntry] {
        if self.len <= INLINE_PROPS {
            // SAFETY: entries `[0, len)` are initialized and not aliased.
            unsafe { std::slice::from_raw_parts_mut(self.inline.as_mut_ptr() as *mut _, self.len) }
        } else {
            let slots = self
                .slots
                .as_ref()
                .expect("a spilled property vector lives in its slot box");
            // SAFETY: `&mut self` grants unique access and `slots` is the only
            // handle to the box, so the live entries are not aliased.
            unsafe { std::slice::from_raw_parts_mut(slots.entries_ptr(), self.len) }
        }
    }

    pub fn push(&mut self, entry: PropEntry) {
        if self.len < INLINE_PROPS {
            self.inline[self.len].write(entry);
            self.len += 1;
            return;
        }
        if self.len == INLINE_PROPS {
            // Spill: move the inline entries into the slot box (the inline
            // array is left empty; the live entries are then contiguous
            // there). Reuse a box a previous truncate retained for its
            // capacity; otherwise allocate one with the old `Vec`'s initial
            // growth (inline capacity + 1).
            let slots = match self.slots {
                Some(slots) if slots.capacity() > INLINE_PROPS => {
                    slots.clear();
                    slots
                }
                _ => {
                    let slots = PropSlots::new_box(INLINE_PROPS + 1);
                    self.slots = Some(slots);
                    slots
                }
            };
            for i in 0..INLINE_PROPS {
                // SAFETY: all inline entries are initialized at
                // `len == INLINE_PROPS`; `assume_init_read` moves each out.
                let moved = unsafe { self.inline[i].assume_init_read() };
                let pushed = slots.try_push(moved);
                debug_assert!(pushed);
            }
            let pushed = slots.try_push(entry);
            debug_assert!(pushed);
            self.len += 1;
            return;
        }
        let mut slots = self
            .slots
            .expect("a spilled property vector lives in its slot box");
        if slots.len() == slots.capacity() {
            let grown = PropSlots::new_box((slots.capacity() * 2).max(slots.len() + 1));
            for old in slots.entries() {
                let pushed = grown.try_push(old.clone());
                debug_assert!(pushed);
            }
            self.slots = Some(grown);
            slots = grown;
        }
        let pushed = slots.try_push(entry);
        debug_assert!(pushed);
        self.len += 1;
    }

    /// Remove and return the entry at `index`, preserving insertion order
    /// (the shift mirrors `Vec::remove`).
    pub fn remove(&mut self, index: usize) -> PropEntry {
        if self.len > INLINE_PROPS {
            let slots = self
                .slots
                .expect("a spilled property vector lives in its slot box");
            let entry = slots.remove(index);
            self.len -= 1;
            // Shrink back into the inline array once the count fits — the
            // slice invariants require the live entries to be in `inline`
            // exactly when `len <= INLINE_PROPS`.
            if self.len == INLINE_PROPS {
                for i in 0..INLINE_PROPS {
                    let moved = slots.take_entry(i);
                    self.inline[i].write(moved);
                }
                slots.clear();
            }
            entry
        } else {
            // SAFETY: `index < len`, so the slot is initialized.
            let entry = unsafe { self.inline[index].assume_init_read() };
            for i in index..self.len - 1 {
                // SAFETY: slots `i` and `i + 1` are initialized; the read
                // moves `i + 1` out and the write overwrites `i` (which was
                // already moved out on the first iteration or shifted).
                unsafe {
                    self.inline[i].write(self.inline[i + 1].assume_init_read());
                }
            }
            self.len -= 1;
            entry
        }
    }

    /// Drop the tail beyond `len`, preserving the prefix (mirrors
    /// `Vec::truncate`). The slot box holds every entry once the count spills
    /// past the inline capacity (the slice invariants: live entries are in
    /// `inline` exactly when `len <= INLINE_PROPS`), so truncating past the
    /// inline region trims the box, and truncating into it moves the
    /// surviving prefix back into `inline` (like `remove`'s shrink-back).
    pub fn truncate(&mut self, len: usize) {
        if len >= self.len {
            return;
        }
        if self.len > INLINE_PROPS {
            let slots = self
                .slots
                .expect("a spilled property vector lives in its slot box");
            if len <= INLINE_PROPS {
                for i in 0..len {
                    let moved = slots.take_entry(i);
                    self.inline[i].write(moved);
                }
                // Keep the box: a truncated-to-inline vector is refilled
                // through `push`'s spill path, which reuses the retained
                // capacity (the chunked `buildString` fill-reset pattern
                // would otherwise re-pay the growth per chunk).
                slots.clear();
            } else {
                slots.truncate(len);
            }
        } else {
            // The never-spilled case: the truncated tail lives in the inline
            // array, which `Drop` only covers up to `len` — drop it here or
            // the entries leak (a truncated Gc handle would also pin its
            // target past the object's drop).
            // SAFETY: entries [len, self.len) are initialized.
            for i in len..self.len {
                unsafe { self.inline[i].assume_init_drop() };
            }
        }
        self.len = len;
    }
}

impl Clone for SmallProps {
    fn clone(&self) -> Self {
        let mut cloned = SmallProps::new();
        for entry in self.iter() {
            cloned.push(entry.clone());
        }
        cloned
    }
}

impl Drop for SmallProps {
    fn drop(&mut self) {
        if self.len <= INLINE_PROPS {
            // SAFETY: entries `[0, len)` are initialized.
            for i in 0..self.len {
                unsafe { self.inline[i].assume_init_drop() };
            }
        }
        // The slot box is a GC child handle (`Copy`); it is swept with the
        // collector, not here.
    }
}

impl std::ops::Deref for SmallProps {
    type Target = [PropEntry];
    fn deref(&self) -> &Self::Target {
        self.slice()
    }
}

impl std::ops::DerefMut for SmallProps {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.slice_mut()
    }
}

impl Trace for SmallProps {
    fn trace(&self, visit: &mut dyn FnMut(GcAny)) {
        if let Some(slots) = self.slots {
            // The box is a heap child that must stay marked; its own `Trace`
            // walks the live entries.
            slots.trace(visit);
        }
        if self.len <= INLINE_PROPS {
            // SAFETY: entries `[0, len)` are initialized inline.
            for i in 0..self.len {
                unsafe { self.inline[i].assume_init_ref() }.trace(visit);
            }
        }
    }

    fn heap_size(&self) -> usize {
        // The slot box is an arena box (accounted by its own header); the
        // inline array lives in the object's box.
        0
    }
}

impl Property {
    pub fn data(value: Value, writable: bool, enumerable: bool, configurable: bool) -> Self {
        Self {
            kind: PropertyKind::Data { value, writable },
            enumerable,
            configurable,
        }
    }

    pub fn accessor(
        get: Option<Value>,
        set: Option<Value>,
        enumerable: bool,
        configurable: bool,
    ) -> Self {
        // A completed accessor descriptor fills missing getter/setter fields
        // with *undefined*; storing those as absent keeps the stored form
        // canonical.
        let get = get
            .filter(|v| !v.is_undefined())
            .unwrap_or(Value::Undefined);
        let set = set
            .filter(|v| !v.is_undefined())
            .unwrap_or(Value::Undefined);
        Self {
            kind: PropertyKind::Accessor { get, set },
            enumerable,
            configurable,
        }
    }

    /// spec 6.2.5.7: present if [[Value]] or [[Writable]] is present.
    pub fn is_data(&self) -> bool {
        matches!(self.kind, PropertyKind::Data { .. })
    }

    /// spec 6.2.5.6: present if [[Get]] or [[Set]] is present.
    pub fn is_accessor(&self) -> bool {
        matches!(self.kind, PropertyKind::Accessor { .. })
    }

    /// The data property's [[Value]], or `None` for accessors.
    pub fn value(&self) -> Option<Value> {
        match &self.kind {
            PropertyKind::Data { value, .. } => Some(*value),
            PropertyKind::Accessor { .. } => None,
        }
    }

    /// The data property's [[Writable]], or `None` for accessors.
    pub fn writable(&self) -> Option<bool> {
        match &self.kind {
            PropertyKind::Data { writable, .. } => Some(*writable),
            PropertyKind::Accessor { .. } => None,
        }
    }

    pub fn getter(&self) -> Option<Value> {
        match &self.kind {
            PropertyKind::Accessor { get, .. } => (!get.is_undefined()).then_some(*get),
            PropertyKind::Data { .. } => None,
        }
    }

    pub fn setter(&self) -> Option<Value> {
        match &self.kind {
            PropertyKind::Accessor { set, .. } => (!set.is_undefined()).then_some(*set),
            PropertyKind::Data { .. } => None,
        }
    }

    /// The stored property as a fully populated Property Descriptor.
    pub fn to_descriptor(&self) -> PropertyDescriptor {
        match &self.kind {
            PropertyKind::Data { value, writable } => PropertyDescriptor {
                value: Some(*value),
                writable: Some(*writable),
                get: None,
                set: None,
                enumerable: Some(self.enumerable),
                configurable: Some(self.configurable),
            },
            PropertyKind::Accessor { get, set } => PropertyDescriptor {
                value: None,
                writable: None,
                get: Some(*get),
                set: Some(*set),
                enumerable: Some(self.enumerable),
                configurable: Some(self.configurable),
            },
        }
    }

    /// Build the stored form of a complete descriptor (`desc.complete()`
    /// must have been called first).
    pub fn from_descriptor(desc: &PropertyDescriptor) -> Option<Property> {
        let enumerable = desc.enumerable?;
        let configurable = desc.configurable?;
        if desc.is_data_descriptor() {
            Some(Property {
                kind: PropertyKind::Data {
                    value: desc.value?,
                    writable: desc.writable?,
                },
                enumerable,
                configurable,
            })
        } else if desc.is_accessor_descriptor() {
            let get = desc
                .get
                .filter(|v| !v.is_undefined())
                .unwrap_or(Value::Undefined);
            let set = desc
                .set
                .filter(|v| !v.is_undefined())
                .unwrap_or(Value::Undefined);
            Some(Property {
                kind: PropertyKind::Accessor { get, set },
                enumerable,
                configurable,
            })
        } else {
            None
        }
    }
}

/// The exotic-object kind, selecting internal-method behaviour (spec ch. 10).
#[derive(Debug, Clone)]
pub enum ObjectKind {
    Ordinary,
    /// Array exotic (spec 10.4.2); `length` lives in `properties` while
    /// spilled, in the `ArraySlots` cell while dense.
    Array(Handle<ArraySlots>),
    /// String exotic (spec 10.4.3): virtual code-unit index properties.
    String(Handle<JsString>),
    /// Arguments exotic (spec 10.4.4): mapped parameter bindings.
    Arguments(Handle<ArgumentsSlots>),
    /// Proxy exotic (spec 10.5): every internal method is a handler trap.
    Proxy(Handle<crate::proxy::ProxySlots>),
    /// A promise (spec 27.2.1): its Promise Record — [[PromiseState]], the
    /// reaction lists, [[IsHandled]] and the shared [[AlreadyResolved]] slot —
    /// hangs off the object so the collector traces it with the object that
    /// owns it. Boxed rather than inline because every `JsObject` pays for the
    /// largest variant, and a promise record is much larger than any other
    /// kind's payload.
    Promise(Handle<crate::heap::GcCell<crate::promise::PromiseData>>),
    /// TypedArray (Integer-Indexed) exotic shell (spec 10.4.5).
    IntegerIndexed(Handle<TypedArraySlots>),
    /// Module namespace exotic (spec 10.4.6).
    ModuleNamespace(Handle<ModuleNamespaceSlots>),
    /// The host's `$262.IsHTMLDDA` (Annex B.3.7): an object with an
    /// [[IsHTMLDDA]] internal slot — `typeof` "undefined", falsy, callable
    /// (returns null), and loosely equal to null/undefined.
    IsHTMLDDA,
    /// A host `External` (v8::External): an ordinary object carrying a host
    /// pointer. All internal methods are ordinary; the pointer is opaque.
    External(usize),
    /// A host-defined exotic (JSC `JSClassRef` objects, V8 handler
    /// objects): internal methods dispatch to a [`crate::host::HostOps`]
    /// implementation with ordinary fallback, and the values the host retains
    /// on the object (`host_object_retain`) are traced from it, so they are the
    /// collector's rather than the host's to root by hand.
    Host(std::rc::Rc<crate::host::HostObject>),
}

/// The [[ParameterMap]] of an arguments exotic object (spec 10.4.4): an
/// ordinary object holding accessor properties that read/write the mapped
/// formal parameter bindings. `env` roots the environment the accessors
/// read from — it is not a language value, so it rides along as an opaque
/// GC edge (GC-2: the accessor closures capture the environment handle
/// directly; the object keeps the box alive). `formals` is the parameter
/// list the map was built from, kept because a mapped accessor's name lives
/// only inside its closure: the map's keys are indices, so nothing else here
/// can say which binding an entry reads, and a snapshot has to write that
/// name.
#[derive(Clone)]
pub struct ArgumentsSlots {
    /// Present only when at least one index maps a formal parameter binding;
    /// a sloppy arguments object whose formals map nothing (a zero-formal
    /// wrapper, or more formals than arguments passed) keeps `None` and pays
    /// no parameter-map lookup on every property operation.
    pub parameter_map: Option<Handle<JsObject>>,
    /// Whether this is the mapped (sloppy simple-parameter) arguments form,
    /// independent of whether any index currently maps a formal.
    pub mapped: bool,
    pub env: Option<crate::heap::GcAny>,
    pub formals: Vec<crate::string::JsString>,
}

#[derive(Clone, Copy)]
enum ArgumentsFastStorage {
    DeferredFields,
    MaterializedVector,
}

/// A validated fast-read plan for a simple arguments object's index values
/// (see [`JsObject::arguments_fast_read`]).
#[derive(Clone, Copy)]
pub struct ArgumentsFastRead {
    length: usize,
    storage: ArgumentsFastStorage,
}

impl ArgumentsFastRead {
    pub fn len(&self) -> usize {
        self.length
    }

    pub fn is_empty(&self) -> bool {
        self.length == 0
    }
}

impl ArgumentsSlots {
    pub fn is_mapped(&self) -> bool {
        self.mapped
    }
}

impl std::fmt::Debug for ArgumentsSlots {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ArgumentsSlots")
            .field("parameter_map", &self.parameter_map.is_some())
            .field("mapped", &self.mapped)
            .field("env", &self.env.is_some())
            .field("formals", &self.formals)
            .finish()
    }
}

/// The TypedArray (Integer-Indexed) exotic slots (spec 10.4.5.1): the viewed
/// buffer, the element type, and the byte geometry. The buffer is shared
/// with the [[ArrayBufferData]] storage.
#[derive(Debug, Clone)]
pub struct TypedArraySlots {
    /// [[ViewedArrayBuffer]] as a language value (the `buffer` accessor).
    pub buffer_object: Value,
    /// The shared byte storage ([[ArrayBufferData]] of the viewed buffer).
    pub buffer: crate::typed_array::SharedBuffer,
    /// The element type (spec 25.2.1: [[TypedArrayName]] table).
    pub element_type: crate::typed_array::ElementType,
    /// [[ByteLength]]: the number of bytes this view covers.
    pub byte_length: usize,
    /// [[ByteOffset]]: the offset of the first element in the buffer.
    pub byte_offset: usize,
    /// [[ArrayLength]]: the number of elements. For a view over a resizable
    /// buffer created without an explicit length this is "auto": the value
    /// tracks the buffer via [`typed_array_effective_length`].
    pub array_length: usize,
    /// Whether [[ArrayLength]] is auto (spec 25.2.2.1 step 12: a view over a
    /// resizable buffer without an explicit length).
    pub auto_length: bool,
}

/// The [[Exports]] of a module namespace exotic object (spec 10.4.6). Phase
/// 7 populates it from the module's export list; until then a namespace
/// exposes no properties and rejects every mutation. `deferred` marks the
/// import-defer namespace form ([[Deferred]] = true): property access
/// triggers the module's synchronous evaluation (the runtime dispatches the
/// trigger — crux cannot reach the agent).
#[derive(Debug, Clone, Default)]
pub struct ModuleNamespaceSlots {
    pub exports: Vec<PropertyKey>,
    pub deferred: bool,
}

impl Trace for ArgumentsSlots {
    fn trace(&self, visit: &mut dyn FnMut(GcAny)) {
        if let Some(parameter_map) = &self.parameter_map {
            parameter_map.trace(visit);
        }
        if let Some(env) = &self.env {
            visit(*env);
        }
        // A formal name is a `JsString`, which is a rope rather than a leaf
        // when it was built by concatenation, so its own edges have to be
        // traced like any other string's.
        for formal in &self.formals {
            formal.trace(visit);
        }
    }
}

impl Trace for TypedArraySlots {
    fn trace(&self, visit: &mut dyn FnMut(GcAny)) {
        // The viewed buffer is a shared-memory buffer (Rc/Arc, deliberately
        // not GC-managed); only the buffer language value has an edge.
        self.buffer_object.trace(visit);
    }

    fn heap_size(&self) -> usize {
        // The view's byte extent. Two views over one buffer each report it
        // (conservative: over-reports a shared buffer, never under-reports).
        self.byte_length
    }
}

/// The Array exotic's dense element storage (spec 10.4.2). While `dense`
/// is set, elements `0..length-1` live in the `elements` buffer — the
/// index IS the position, so a store is a Vec write with no key atom,
/// `Property` struct, or lazy index-map entry — and `length` lives in the
/// lock-free cell; while dense `properties` holds only named (non-index)
/// properties — `length` is synthesized from the cell. The buffer is lazy: it holds `0..elements.len()` and is
/// extended with `hole` markers on demand, so `new Array(1e9)` sets the
/// cell without allocating. Any operation the buffer cannot represent
/// exactly (a non-w/e/c element descriptor, non-writable length,
/// freeze/seal, a generic index-keyed access) spills: the elements are
/// materialized into `properties` in index order and `dense` clears —
/// the array then behaves exactly like the generic properties path, so
/// the buffer is a fast path, never a second implementation.
#[derive(Debug)]
pub struct ArraySlots {
    elements: RefCell<Vec<Value>>,
    /// [[Length]] (a lock-free `Cell`, the `prototype` pattern).
    pub length: Cell<f64>,
    /// Whether the dense fast path is active; cleared by a spill.
    pub dense: Cell<bool>,
    /// The compiled dense-append cursor: an explicit, layout-stable view of
    /// `elements` for the JIT's inline append. `elem_ptr` is the buffer base,
    /// `elem_cap` its capacity in elements, and `elem_len` the authoritative
    /// materialized length — the compiled append writes `elem_ptr[elem_len]`
    /// and bumps `elem_len` in place, and the `elements` Vec's own length is
    /// brought up to `elem_len` by `sync` before any safe access.
    pub elem_ptr: Cell<*mut Value>,
    pub elem_len: Cell<usize>,
    pub elem_cap: Cell<usize>,
    /// A5.1: the lowest element index a young value was stored at since the last
    /// collection, stamped with that interval's generation (`u32::MAX`-free — a
    /// mismatched stamp reads as "nothing dirty"). A minor collection traces
    /// `dirty_from..elem_len` instead of the whole buffer, so an append-only
    /// array costs O(appended) per minor rather than O(length). Staleness only
    /// ever over-traces, never under-traces: the bound is the minimum over the
    /// interval, so a stale (too low) value visits a superset.
    pub dirty_from: Cell<(u32, u32)>,
    /// The host behaviour answering this array's structural operations, or
    /// `None` for an engine array. It is host state, not a language value, so
    /// it has no trace edge (a host that must keep a value alive retains it on
    /// a companion host object).
    host: RefCell<Option<std::rc::Rc<dyn HostArrayOps>>>,
}

impl ArraySlots {
    pub fn new(elements: Vec<Value>, length: f64) -> Self {
        let mut elements = elements;
        let elem_ptr = elements.as_mut_ptr();
        let (elem_len, elem_cap) = (elements.len(), elements.capacity());
        crate::heap::note_off_heap_payload((elem_cap * std::mem::size_of::<Value>()) as isize);
        Self {
            elements: RefCell::new(elements),
            length: Cell::new(length),
            dense: Cell::new(true),
            elem_ptr: Cell::new(elem_ptr),
            elem_len: Cell::new(elem_len),
            elem_cap: Cell::new(elem_cap),
            dirty_from: Cell::new((0, 0)),
            host: RefCell::new(None),
        }
    }

    /// The host behaviour answering this array's structural operations, if it
    /// is a host array. Cloned out of the cell so a hook may delegate back into
    /// the array (which re-enters this accessor) with no borrow held.
    pub fn host_ops(&self) -> Option<std::rc::Rc<dyn HostArrayOps>> {
        self.host.borrow().clone()
    }

    /// Bring the backing Vec's length up to the cursor: the compiled append
    /// grows `elem_len` without touching the Vec header. Must not be called
    /// while a guard is live.
    fn sync(&self) {
        let len = self.elem_len.get();
        let mut elements = self.elements.borrow_mut();
        if elements.len() != len {
            // SAFETY: `[elements.len(), len)` were written by the compiled
            // append under a valid cursor, and the capacity gate held, so the
            // slots are initialized and in bounds. `Value` is `Copy`.
            unsafe { elements.set_len(len) };
        }
        self.elem_ptr.set(elements.as_mut_ptr());
        self.account_capacity(elements.capacity());
    }

    /// Re-derive the cursor from the backing Vec (after a safe mutation or a
    /// buffer move).
    pub fn refresh(&self) {
        let elements = self.elements.borrow();
        self.elem_ptr.set(elements.as_ptr() as *mut Value);
        self.elem_len.set(elements.len());
        self.account_capacity(elements.capacity());
    }

    /// Keep the heap's off-arena payload account in step with the element
    /// buffer's size. Capacity changes only on a `Vec` grow (rare, geometric),
    /// so this is a compare on the hot path, not an atomic in the common case.
    /// The account feeds minor-collection pacing: a loop that allocates large
    /// element buffers it discards keeps its box count small, and the arena
    /// byte trigger never sees the buffers.
    fn account_capacity(&self, capacity: usize) {
        let previous = self.elem_cap.get();
        if capacity != previous {
            let delta =
                ((capacity as isize) - (previous as isize)) * std::mem::size_of::<Value>() as isize;
            crate::heap::note_off_heap_payload(delta);
            self.elem_cap.set(capacity);
        }
    }

    pub fn elements(&self) -> Ref<'_, Vec<Value>> {
        self.sync();
        self.elements.borrow()
    }

    pub fn elements_mut(&self) -> DenseElementsMut<'_> {
        self.sync();
        DenseElementsMut {
            slot: self,
            inner: Some(self.elements.borrow_mut()),
        }
    }
}

impl Drop for ArraySlots {
    fn drop(&mut self) {
        // Subtract the *accounted* capacity (what `new`/`account_capacity`
        // added), keeping the ledger balanced even if the buffer grew without a
        // `sync` since. The `Vec` itself is freed here by its own `Drop`.
        let bytes = self.elem_cap.get() * std::mem::size_of::<Value>();
        crate::heap::note_off_heap_payload(-(bytes as isize));
    }
}

/// A mutable guard over a dense array's element buffer; on drop it refreshes
/// the compiled append cursor (a `Vec` mutation may have moved the buffer or
/// changed its length).
pub struct DenseElementsMut<'a> {
    slot: &'a ArraySlots,
    inner: Option<RefMut<'a, Vec<Value>>>,
}

impl std::ops::Deref for DenseElementsMut<'_> {
    type Target = Vec<Value>;
    fn deref(&self) -> &Vec<Value> {
        match &self.inner {
            Some(inner) => inner,
            None => unreachable!("dense elements guard used after drop"),
        }
    }
}

impl std::ops::DerefMut for DenseElementsMut<'_> {
    fn deref_mut(&mut self) -> &mut Vec<Value> {
        match &mut self.inner {
            Some(inner) => inner,
            None => unreachable!("dense elements guard used after drop"),
        }
    }
}

impl Drop for DenseElementsMut<'_> {
    fn drop(&mut self) {
        self.inner = None;
        self.slot.refresh();
    }
}

/// The largest hole span the dense buffer will materialize before spilling:
/// a write at `index` far past the buffer's end (e.g. `a[2^31] = v`) would
/// otherwise allocate billions of `None` slots and hang the process.
const DENSE_HOLE_SPILL_CAP: usize = 65536;

/// `SLAG_JIT_SPILL_TRACE`: dump the array state when the dense representation
/// spills. Diagnostic only; resolved once.
static SPILL_TRACE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();

impl Trace for ArraySlots {
    fn trace(&self, visit: &mut dyn FnMut(GcAny)) {
        let len = self.elem_len.get();
        if len == 0 {
            return;
        }
        // Borrow instead of reading the cached cursor: a guard held across an
        // allocation may have moved the buffer, and the cached `elem_ptr` then
        // points at freed memory. A live mutable guard is the same condition
        // every other container answers with an aborted sweep.
        let elements = match self.elements.try_borrow() {
            Ok(elements) => elements,
            Err(_) => {
                crate::heap::note_aborted_trace();
                return;
            }
        };
        let len = len.min(elements.capacity());
        let ptr = elements.as_ptr();
        // SAFETY: the borrow keeps the buffer alive, and `[0, len)` was written
        // either through the Vec or by the compiled append under its capacity
        // gate. Holes are not heap references, so they trace as no-ops.
        for index in 0..len {
            unsafe { (*ptr.add(index)).trace(visit) };
        }
    }

    fn heap_size(&self) -> usize {
        self.elements.try_borrow().map_or(0, |elements| {
            elements.capacity() * std::mem::size_of::<Value>()
        })
    }

    /// A5.1: record the element slot a young value landed in (the barrier's
    /// old-target path). The stored index is the minimum over the interval, so
    /// a minor can start there and be sure it covers every young element.
    fn note_dirty_slot(&self, index: u32) {
        let generation = crate::heap::collection_generation();
        let (stored_generation, stored_index) = self.dirty_from.get();
        if stored_generation != generation || index < stored_index {
            self.dirty_from.set((generation, index));
        }
    }

    /// A5.1: the minor's bounded trace — every element from the lowest dirty
    /// index to the current end. An append-only array therefore costs its newly
    /// appended elements, and a stale mark (or none) costs a full scan, which is
    /// what the box-granular set did for every store anyway.
    fn trace_dirty(&self, visit: &mut dyn FnMut(GcAny)) {
        let (generation, from) = self.dirty_from.get();
        let len = self.elem_len.get();
        let elements = match self.elements.try_borrow() {
            Ok(elements) => elements,
            Err(_) => {
                crate::heap::note_aborted_trace();
                return;
            }
        };
        let len = len.min(elements.capacity());
        let ptr = elements.as_ptr();
        // A5.1's own net: the bound must be a superset of this box's young
        // elements, or a minor sweeps a reachable one. `--gc-verify` turns it
        // on; it is O(below the mark) and therefore only for the verifier.
        if crate::heap::verify_minor_enabled() {
            for index in 0..(from as usize).min(len) {
                // SAFETY: `index < len <= elem_len` is inside the live buffer.
                let value = unsafe { *ptr.add(index) };
                assert!(
                    !crate::heap::value_box_is_young(value),
                    "A5.1 dirty bound misses a young element at index {index} \
                     (dirty_from={from}, len={len})"
                );
            }
        }
        if generation != crate::heap::collection_generation() {
            return;
        }
        let from = from as usize;
        if from >= len {
            return;
        }
        // SAFETY: as `trace`; `from < len <= elem_len` is inside the live buffer.
        for index in from..len {
            unsafe { (*ptr.add(index)).trace(visit) };
        }
    }
}

impl Trace for ModuleNamespaceSlots {
    fn trace(&self, _visit: &mut dyn FnMut(GcAny)) {
        // Exports are interned property keys (AtomId), not heap edges.
    }
}

impl Trace for ObjectKind {
    fn trace(&self, visit: &mut dyn FnMut(GcAny)) {
        match self {
            ObjectKind::String(s) => s.trace(visit),
            ObjectKind::Arguments(slots) => slots.trace(visit),
            ObjectKind::Proxy(slots) => slots.trace(visit),
            ObjectKind::Promise(data) => data.trace(visit),
            ObjectKind::IntegerIndexed(slots) => slots.trace(visit),
            ObjectKind::ModuleNamespace(slots) => slots.trace(visit),
            ObjectKind::Array(slots) => slots.trace(visit),
            // A host object's retained values are real edges: the host cannot
            // trace them itself, so the engine owns the list.
            ObjectKind::Host(object) => object.trace(visit),
            // Ordinary, IsHTMLDDA and External carry no GC heap edges.
            _ => {}
        }
    }
}

impl ObjectKind {
    pub fn name(&self) -> &'static str {
        match self {
            ObjectKind::Ordinary => "Object",
            ObjectKind::Array(_) => "Array",
            ObjectKind::String(_) => "String",
            ObjectKind::Arguments(_) => "Arguments",
            ObjectKind::IsHTMLDDA => "HTMLDDA",
            ObjectKind::Proxy(_) => "Proxy",
            ObjectKind::Promise(_) => "Promise",
            ObjectKind::IntegerIndexed(_) => "TypedArray",
            ObjectKind::ModuleNamespace(_) => "Module",
            ObjectKind::External(_) => "External",
            ObjectKind::Host(_) => "Host",
        }
    }
}

/// A PrivateElement Record (spec 10.1.4): a private field or method added
/// to an object's [[PrivateElements]] when its class constructor runs.
#[derive(Debug, Clone)]
pub struct PrivateElement {
    /// The Private Name's unique id.
    pub name_id: u64,
    pub kind: PrivateElementKind,
}

#[derive(Debug, Clone)]
pub enum PrivateElementKind {
    Field(Value),
    Method(Value),
    Accessor {
        get: Option<Value>,
        set: Option<Value>,
    },
}

impl Trace for PrivateElementKind {
    fn trace(&self, visit: &mut dyn FnMut(GcAny)) {
        match self {
            PrivateElementKind::Field(value) | PrivateElementKind::Method(value) => {
                value.trace(visit)
            }
            PrivateElementKind::Accessor { get, set } => {
                if let Some(get) = get {
                    get.trace(visit);
                }
                if let Some(set) = set {
                    set.trace(visit);
                }
            }
        }
    }
}

impl Trace for PrivateElement {
    fn trace(&self, visit: &mut dyn FnMut(GcAny)) {
        self.kind.trace(visit);
    }
}

/// The realm-wide elements protector (V8's `NoElementsProtector`): bumped
/// whenever a registered prototype gains or changes an own property, or a
/// prototype link is reassigned. The compiled dense append re-validates its
/// cached clean-chain verdict against this with one load + compare instead
/// of re-walking the two live prototype links per store. A plain (non-TLS)
/// `static` so the JIT can materialize its address with `iconst`; being
/// process-global it over-invalidates across agents, which is sound. Starts
/// at 1 — 0 is reserved for "no verdict recorded".
pub static PROTOTYPE_EPOCH: AtomicU64 = AtomicU64::new(1);

#[cfg(test)]
std::thread_local! {
    /// A unit-test build gives each test thread its own protector. The
    /// production epoch is process-global by design (the JIT bakes its
    /// address into compiled code), but the unit tests run in parallel and a
    /// sibling test's prototype mutation must not invalidate a verdict another
    /// test is asserting.
    static TEST_PROTOTYPE_EPOCH: AtomicU64 = const { AtomicU64::new(1) };
}

/// The live elements-protector epoch (see [`PROTOTYPE_EPOCH`]). A unit-test
/// build reads a per-thread copy so parallel tests cannot disturb each other's
/// cached verdicts; production reads the process-global static.
#[inline]
fn prototype_epoch() -> u64 {
    #[cfg(test)]
    {
        TEST_PROTOTYPE_EPOCH.with(|epoch| epoch.load(Ordering::Relaxed))
    }
    #[cfg(not(test))]
    {
        PROTOTYPE_EPOCH.load(Ordering::Relaxed)
    }
}

/// Advance the elements protector, invalidating every cached clean-chain
/// verdict. Relaxed: it only needs to be observed by the same agent, and the
/// JIT's plain load pairs with it.
#[inline]
pub fn bump_epoch() {
    #[cfg(test)]
    {
        TEST_PROTOTYPE_EPOCH.with(|epoch| {
            epoch.fetch_add(1, Ordering::Relaxed);
        });
    }
    #[cfg(not(test))]
    {
        PROTOTYPE_EPOCH.fetch_add(1, Ordering::Relaxed);
    }
}

/// Register `proto` as a prototype: mark it so a later own-property change to
/// it advances [`PROTOTYPE_EPOCH`]. Idempotent, and a plain load/store (not a
/// read-modify-write) so object creation stays cheap; a concurrent marking
/// race is benign (the flag is monotone).
pub fn mark_prototype(proto: Option<&Handle<JsObject>>) {
    if let Some(proto) = proto
        && !proto.is_prototype.get()
    {
        proto.is_prototype.set(true);
    }
}

/// The host's internal fields for one object: opaque pointers the engine never
/// interprets, so `trace` visits nothing.
///
/// The object is the only reference to this box, so the fields die with it. That
/// is what keeps a recycled arena slot from handing a later object an earlier
/// object's pointer, which is why they are not a table keyed by address.
pub struct InternalFields {
    fields: RefCell<Vec<usize>>,
    /// `v8::Object::IsApiWrapper`: an embedder template made this object.
    api_wrapper: bool,
}

impl InternalFields {
    fn new(count: usize, api_wrapper: bool) -> Self {
        Self {
            fields: RefCell::new(vec![0; count]),
            api_wrapper,
        }
    }
}

impl Trace for InternalFields {
    fn trace(&self, _visit: &mut dyn FnMut(GcAny)) {}
}

/// Cold per-object state, kept in its own lazily allocated GC box so the
/// common object never carries (or touches) these fields inline. A fresh
/// `JsObject` has `ext == None`; a read of a cold field returns the empty
/// answer without allocating, and the first write allocates the box through
/// `JsObject::ext_or_init`.
pub struct ObjectExt {
    /// [[PrivateElements]] (spec 10.1.4): private fields and methods added
    /// by InitializeInstanceElements.
    private_elements: RefCell<Vec<PrivateElement>>,
    /// The wrapped value of a primitive wrapper object (spec 10.4.2
    /// [[NumberData]]/[[BooleanData]]/[[BigIntData]]), mirrored on the object
    /// so crux's ToPrimitive/ToNumber coerce a boxed primitive without
    /// invoking the agent-dispatched `valueOf`. Set once right after creation,
    /// then read-only. The BigInt variant stores a GC handle (a `Copy` handle
    /// into the heap), so `boxed` is a trace edge.
    boxed: Cell<Option<BoxedPrimitive>>,
    /// The host's internal fields (`v8::Object::SetAlignedPointerInInternalField`)
    /// and the API-wrapper bit (`v8::Object::IsApiWrapper`), or `None` for an
    /// object no embedder template made.
    internal_fields: Cell<Option<Handle<InternalFields>>>,
    /// Lazy key→position index over the owning object's `properties`, built
    /// on the first lookup once the vector is large enough and invalidated by
    /// structural changes (insert/delete). Value updates in place keep it
    /// valid. The property order vector stays authoritative; the index is a
    /// derived cache, so an absent extension (or a `None` slot) means not
    /// built. A read never allocates the extension; the first build does.
    property_index: RefCell<
        Option<std::collections::HashMap<PropertyKey, usize, BuildHasherDefault<FxHasher>>>,
    >,
}

impl ObjectExt {
    fn new() -> Self {
        Self {
            private_elements: RefCell::new(Vec::new()),
            boxed: Cell::new(None),
            internal_fields: Cell::new(None),
            property_index: RefCell::new(None),
        }
    }
}

impl Trace for ObjectExt {
    fn trace(&self, visit: &mut dyn FnMut(GcAny)) {
        self.private_elements.trace(visit);
        self.boxed.trace(visit);
        self.internal_fields.trace(visit);
        // The index duplicates keys already traced through the owner's
        // `properties`, but trace its symbol keys defensively: a symbol box
        // that a derived cache still holds must not be swept if the borrow is
        // unavailable mid-collection.
        if let Ok(index) = self.property_index.try_borrow()
            && let Some(map) = index.as_ref()
        {
            for key in map.keys() {
                key.trace(visit);
            }
        }
    }

    fn heap_size(&self) -> usize {
        // Out-of-line storage owned by this extension box. Every live GC box
        // reports its own heap_size through `Heap::payload_bytes`, so the
        // owning `JsObject` must not add these again.
        let private_bytes = self.private_elements.try_borrow().map_or(0, |elements| {
            elements.capacity() * std::mem::size_of::<PrivateElement>()
        });
        let index_bytes = self.property_index.try_borrow().map_or(0, |index| {
            index.as_ref().map_or(0, |map| {
                map.capacity() * std::mem::size_of::<(PropertyKey, usize)>()
            })
        });
        private_bytes + index_bytes
    }
}

/// An ECMAScript object. Equality is identity: each object carries a unique
/// `id` (mirroring `Symbol`), so `Handle<JsObject>` equality and the derived
/// `PartialEq` on `Value` are identity tests.
#[derive(Clone)]
pub struct JsObject {
    /// The unique identity (mirrors `Symbol`); `pub` so the JIT's inline
    /// global fast path can read it in place (via `offset_of!`) to validate
    /// its global-value cells.
    pub id: u64,
    pub kind: ObjectKind,
    /// The dense-buffer handle when this object is a dense Array (the JIT's
    /// inline element-store gate): set at array creation, cleared on spill. A
    /// lock-free `Cell` mirroring `kind`/`slots.dense` so the JIT can read
    /// it via `offset_of!` without matching the `ObjectKind` enum's layout.
    pub array_dense: Cell<Option<Handle<ArraySlots>>>,
    /// The TypedArray slots handle when this object is an Integer-Indexed
    /// exotic (the JIT's inline element-store gate, gap-close M5c): set at
    /// typed-array creation, never cleared (a TypedArray never changes
    /// kind). A lock-free `Cell` mirroring `kind` so the JIT can read the
    /// slots via `offset_of!` without matching the `ObjectKind` enum's
    /// layout; the authoritative reference stays in `kind` (the GC traces
    /// it), so the mirror adds no liveness edge.
    pub typed_array: Cell<Option<Handle<TypedArraySlots>>>,
    /// [[Prototype]]; `None` when the prototype is *null*. A lock-free
    /// `Cell` (the handle is `Copy`): `get_prototype_of` runs on every
    /// member read/store and prototype-chain walk, and the RefCell borrow
    /// was measurable there (the Cut 27 lesson, applied to the hottest
    /// field in the struct).
    pub prototype: Cell<Option<Handle<JsObject>>>,
    /// Hidden class / shape descriptor for this object.
    ///
    /// Part B: parallel map-based shape. B5.1 — parallel shape only:
    /// `map` is allocated and wired, reads/writes stay through `SmallProps`.
    pub map: Cell<Option<Handle<Map>>>,
    /// Inline property storage for fresh objects (Part B, B5.2). The map
    /// assigns descriptor offsets below `INLINE_FIELDS` into this array; a
    /// descriptor at or above it addresses the property vector at the same
    /// offset. The read path checks the map first and reads from
    /// `in_fields` when a field offset is present. `pub` so the JIT's inline
    /// shape read addresses it in place (`offset_of!`). An unset slot holds
    /// `Value::uninitialized()` (reserved tag 9 — never a stored property
    /// value), so a machine read tests presence with one load and an
    /// exact-bits compare.
    pub in_fields: [Cell<Value>; INLINE_FIELDS],
    /// [[Extensible]].
    pub extensible: Cell<bool>,
    /// Whether this object is an immutable prototype exotic object (spec
    /// 9.4.7): `[[SetPrototypeOf]]` accepts only a SameValue prototype.
    immutable_prototype: Cell<bool>,
    /// A generation counter bumped by any own-property or prototype change
    /// (Cut 22): the write-side chain cache re-validates a cached "the chain
    /// holds no accessor/non-writable for this key" verdict against the
    /// chain links' generations, so a mutation invalidates it exactly. `pub`
    /// so the JIT's inline global fast path can read it in place (via
    /// `offset_of!`) to validate its global-value cells.
    pub generation: Cell<u32>,
    /// Whether this object has ever gained or lost a STRING-keyed own property
    /// (the named-property version). Distinct from `generation`, which also
    /// advances on dense element writes: a compiled prototype-chain method
    /// read can trust its cached resolution for a receiver whose version is
    /// still 0, because no named own property has ever shadowed the chain —
    /// element churn does not affect that. `pub` so the JIT reads it in place
    /// via `offset_of!`.
    pub named_version: Cell<u32>,
    /// Whether this object is registered as a [[Prototype]] of another object
    /// (set by `mark_prototype` at the child's creation or on
    /// `set_prototype_of`). When set, any own-property change to this object
    /// advances `PROTOTYPE_EPOCH`, so the compiled dense append's cached
    /// clean-chain verdict re-validates with one compare. `pub` so the JIT can
    /// read it in place via `offset_of!`.
    pub is_prototype: Cell<bool>,
    /// The `PROTOTYPE_EPOCH` value at which `array_element_write` last
    /// recorded a clean two-link chain from this Array: "at that epoch the
    /// chain was exactly two Ordinary/Array links, neither holding an
    /// index-keyed own property". A missing-element store skips the per-index
    /// prototype walk while the global epoch is unchanged (0 = no verdict).
    /// The Array's own generation is deliberately not part of it: its own
    /// dense appends bump it on every store, which would miss on the exact
    /// pattern the cache exists for.
    pub store_chain_clean: Cell<u64>,
    /// Own properties in insertion order (the [[OwnPropertyKeys]] string
    /// order for ordinary objects), in lazily allocated cold storage. A fresh
    /// or shape-backed object carries only `None`; the box is allocated on the
    /// first dictionary mutation. `Box` is Rust heap (not a GC box), so it
    /// needs no trace edge, but `Trace` must still visit the `Props` inside it
    /// and `drop_releases_heap` must release it.
    dictionary: RefCell<Option<Box<Props>>>,
    /// Lock-free mirror of the dictionary vector length (also `props_len`
    /// inside `Props`), beside the cold box; refreshed after every helper
    /// mutation. `pub` so the compiled chain probes can read it by offset
    /// (`PROPS_LEN_OFFSET`).
    pub props_len: Cell<u32>,
    /// The shape-backed (vector-free) state: when set, the dictionary vector
    /// is EMPTY
    /// and NOT authoritative — every own property is a map descriptor (with
    /// the descriptor's own attrs) whose value is live in `in_fields[ordinal]`
    /// below `INLINE_FIELDS`, or in the `slot_values` box at or above it. A
    /// fresh define then skips the authoritative vector push (the measured
    /// ~44ns/key define cost) and hot reads are served by `map_field`;
    /// `materialize_properties` rebuilds the vector from the descriptors and
    /// converts the object to dictionary mode (dropping the map) the first
    /// time a structural consumer needs it. A constructor-presize object
    /// enters the state on its first body-store fill (the map already
    /// describes the presized fields as unwritten holes), so a hole can never
    /// be mistaken for an own property — presence stays field-checked
    /// (`field_written`/`map_field` return `None` on an unwritten field).
    /// `pub` so the JIT's inline vector-free store gate reads it in place
    /// (`offset_of!`).
    pub props_deferred: Cell<bool>,
    /// Cold per-object state in a lazily allocated GC box: [[PrivateElements]],
    /// the boxed-primitive mirror, the host internal fields, and the lazy
    /// property key index. `None` for a fresh object; the accessors allocate
    /// it only when a cold feature is written or the index is built, so the
    /// common object never pays for it.
    ext: Cell<Option<Handle<ObjectExt>>>,
    /// A weak back-reference to the owning handle, so internal methods that
    /// need `this` as a language value (accessor invocation, the arguments
    /// mapping) can recover the real handle instead of a copy. Strong under
    /// the GC model: a self-cycle, which the collector handles (the handle
    /// and its box are one entity). A lock-free `Cell`: written once by
    /// `link_self_handle`, read on every `self_value`/`handle` (the hot
    /// [[Set]] receiver path), and the handle is `Copy`.
    self_handle: Cell<Option<Handle<JsObject>>>,
    /// When this object is a function's object part, a back-reference to
    /// that function so a prototype link recovers the function value (e.g.
    /// `Object.getPrototypeOf(Int8Array)` is %TypedArray% the function, not
    /// its object part). Strong: the function and its object part live and
    /// die together (the Rc model's weak ref existed only to break the cycle,
    /// which the collector handles). A lock-free `Cell` (write-once, the
    /// handle is `Copy`).
    pub function_self: Cell<Option<Handle<crate::function::Function>>>,
    /// The realm this object was created in ([`JsObject::realm`]); 0 is "no
    /// realm". A field rather than a lookup through the shape, because an
    /// object that drops to dictionary mode loses its map (`drop_map`), and
    /// that is precisely what an access-checked host object does: every define
    /// on a template instance changes its attributes. The `u32` keeps the
    /// payload inside the 208-byte arena class (see the guard test at the end
    /// of this file).
    realm: Cell<u32>,
    /// Deferred property values for descriptor ordinals at or above
    /// `INLINE_FIELDS`: the map owns keys/attributes, this box owns only the
    /// values (indexed by `ordinal - INLINE_FIELDS`).
    slot_values: Cell<Option<Handle<crate::value_slots::ValueSlots>>>,
}

/// The byte offset of the mirrored own-property length inside the object,
/// for the compiled chain probe's "the receiver can own no `name`" gate
/// (`props_len == 0`). The mirror sits directly on `JsObject` beside the
/// lazily allocated dictionary storage, whose `Props` length is refreshed
/// after every mutation.
pub const PROPS_LEN_OFFSET: usize = std::mem::offset_of!(JsObject, props_len);

impl JsObject {
    /// The handle naming the box this object lives in, for rooting `self`
    /// across a lazy allocation. Every public constructor links `self_handle`;
    /// the payload fallback covers a boxed object built without one.
    fn rooted_self_handle(&self) -> Handle<JsObject> {
        self.self_handle
            .get()
            .unwrap_or_else(|| unsafe { Handle::<JsObject>::from_payload(self) })
    }

    /// The extension box, allocating and installing it on first use. The
    /// allocation can trigger a `--gc-stress` collection, so `self` is rooted
    /// across it, and the new edge is recorded with the write barrier.
    fn ext_or_init(&self) -> Handle<ObjectExt> {
        if let Some(ext) = self.ext.get() {
            return ext;
        }
        let mut roots = crate::heap::RootScope::new();
        roots.root_box(self.rooted_self_handle());
        let ext = Handle::new(ObjectExt::new());
        roots.root_box(ext);
        crate::heap::write_barrier_handle(self, ext);
        self.ext.set(Some(ext));
        ext
    }

    /// The wrapped primitive of a primitive-wrapper object, or `None`.
    pub fn boxed_primitive(&self) -> Option<BoxedPrimitive> {
        self.ext.get().and_then(|ext| ext.boxed.get())
    }

    /// Record the wrapped primitive of a primitive-wrapper object.
    pub fn set_boxed_primitive(&self, value: BoxedPrimitive) {
        let mut roots = crate::heap::RootScope::new();
        roots.root(&value);
        let ext = self.ext_or_init();
        if let BoxedPrimitive::BigInt(bigint) = value {
            crate::heap::write_barrier_handle(&*ext, bigint);
        }
        ext.boxed.set(Some(value));
    }

    /// How many internal fields this object carries
    /// (`v8::Object::InternalFieldCount`); 0 for an object no embedder template
    /// made.
    pub fn internal_field_count(&self) -> usize {
        self.ext
            .get()
            .and_then(|ext| ext.internal_fields.get())
            .map_or(0, |fields| fields.fields.borrow().len())
    }

    /// Whether an embedder template made this object
    /// (`v8::Object::IsApiWrapper`).
    pub fn is_api_wrapper(&self) -> bool {
        self.ext
            .get()
            .and_then(|ext| ext.internal_fields.get())
            .is_some_and(|fields| fields.api_wrapper)
    }

    /// Give this object `count` internal fields, all null, and record whether it
    /// is an API wrapper. The engine calls this once, at creation: a second call
    /// would drop the host's pointers, so it does nothing.
    pub fn set_internal_fields(&self, count: usize, api_wrapper: bool) {
        if self
            .ext
            .get()
            .and_then(|ext| ext.internal_fields.get())
            .is_some()
        {
            return;
        }
        let mut roots = crate::heap::RootScope::new();
        roots.root_box(self.rooted_self_handle());
        let ext = self.ext_or_init();
        let fields = Handle::new(InternalFields::new(count, api_wrapper));
        roots.root_box(fields);
        crate::heap::write_barrier_handle(&*ext, fields);
        ext.internal_fields.set(Some(fields));
    }

    /// Write one internal field. `false` when the object has no such field.
    pub fn set_internal_field(&self, index: usize, pointer: usize) -> bool {
        let Some(fields) = self.ext.get().and_then(|ext| ext.internal_fields.get()) else {
            return false;
        };
        let mut fields = fields.fields.borrow_mut();
        let Some(slot) = fields.get_mut(index) else {
            return false;
        };
        *slot = pointer;
        true
    }

    /// The pointer in one internal field, 0 when the object has no such field.
    pub fn internal_field(&self, index: usize) -> usize {
        self.ext
            .get()
            .and_then(|ext| ext.internal_fields.get())
            .and_then(|fields| fields.fields.borrow().get(index).copied())
            .unwrap_or(0)
    }

    /// Look up `key` in the lazy property index, building it from `props` on
    /// first use (the only path that allocates the extension for the index).
    fn property_index_lookup(&self, props: &SmallProps, key: &PropertyKey) -> Option<usize> {
        if let Some(ext) = self.ext.get()
            && let Some(map) = ext.property_index.borrow().as_ref()
        {
            return map.get(key).copied();
        }
        let ext = self.ext_or_init();
        // SAFETY: `self.ext` holds a traced handle to the box for the whole
        // borrow of `self`, and the arena never moves a box.
        let ext: &ObjectExt = unsafe { &*ext.as_ptr() };
        let mut slot = ext.property_index.borrow_mut();
        if slot.is_none() {
            *slot = Some(
                props
                    .iter()
                    .enumerate()
                    .map(|(position, (name, _))| (name.clone(), position))
                    .collect(),
            );
        }
        slot.as_ref().unwrap().get(key).copied()
    }

    /// Insert a newly appended key into the property index when it is already
    /// built. Never allocates the extension or builds the index.
    fn property_index_insert(&self, key: &PropertyKey, position: usize) {
        let Some(ext) = self.ext.get() else {
            return;
        };
        if let Some(index) = &mut *ext.property_index.borrow_mut() {
            index.insert(key.clone(), position);
        }
    }

    /// Invalidate the lazy property index. A no-op when the extension (or the
    /// index) was never built.
    fn clear_property_index(&self) {
        let Some(ext) = self.ext.get() else {
            return;
        };
        *ext.property_index.borrow_mut() = None;
    }

    /// Whether the lazy property index has been built. A read: it never
    /// allocates the extension.
    #[cfg(test)]
    fn property_index_built(&self) -> bool {
        self.ext.get().is_some_and(|ext| {
            ext.property_index
                .try_borrow()
                .is_ok_and(|index| index.is_some())
        })
    }

    /// A shared borrow of [[PrivateElements]], or `None` when the object has
    /// no extension box (hence no private elements). Reads never allocate.
    pub fn private_elements(&self) -> Option<Ref<'_, Vec<PrivateElement>>> {
        let ext = self.ext.get()?;
        // SAFETY: `self.ext` holds a traced handle to the box for the whole
        // borrow of `self`, and the arena never moves a box.
        let ext: &ObjectExt = unsafe { &*ext.as_ptr() };
        Some(ext.private_elements.borrow())
    }

    /// Replace an existing private field's value in place (PrivateSet for a
    /// Field element). The write barrier targets the extension box, which owns
    /// the vector's edges. Returns false when the object has no such element.
    pub fn replace_private_field(&self, name_id: u64, value: Value) -> bool {
        let Some(ext) = self.ext.get() else {
            return false;
        };
        let mut elements = ext.private_elements.borrow_mut();
        let Some(existing) = elements
            .iter_mut()
            .find(|existing| existing.name_id == name_id)
        else {
            return false;
        };
        crate::heap::write_barrier(&*ext, value);
        existing.kind = PrivateElementKind::Field(value);
        true
    }

    /// Merge a private accessor into an existing element of the same name
    /// (spec 15.7.14 steps 33-37), or add it when absent.
    pub fn merge_private_accessor_element(&self, element: PrivateElement) -> Result<(), JsError> {
        let accessor = match &element.kind {
            PrivateElementKind::Accessor { get, set } => Some((*get, *set)),
            _ => None,
        };
        if let Some((get, set)) = accessor
            && let Some(ext) = self.ext.get()
        {
            let mut elements = ext.private_elements.borrow_mut();
            if let Some(existing) = elements
                .iter_mut()
                .find(|existing| existing.name_id == element.name_id)
                && let PrivateElementKind::Accessor {
                    get: existing_get,
                    set: existing_set,
                } = &mut existing.kind
            {
                for value in [get, set].into_iter().flatten() {
                    crate::heap::write_barrier(&*ext, value);
                }
                if get.is_some() {
                    *existing_get = get;
                } else {
                    *existing_set = set;
                }
                return Ok(());
            }
        }
        self.private_element_add(element)
    }
}

impl Trace for JsObject {
    fn trace(&self, visit: &mut dyn FnMut(GcAny)) {
        self.kind.trace(visit);
        // `prototype` is a lock-free `Cell` now: the handle is traced
        // directly (always readable, no mid-mutation abort). The mutable
        // collections stay RefCells: `RefCell<T>`'s trace skips a cell that
        // is mutably borrowed mid-collection (per-allocation `--gc-stress`)
        // and aborts the sweep instead of panicking. Tracing the cold
        // dictionary box also marks symbol keys (a symbol description may be a
        // rope).
        if let Some(proto) = self.prototype.get() {
            proto.trace(visit);
        }
        if let Some(m) = self.map.get() {
            m.trace(visit);
        }
        for field in &self.in_fields {
            let value = field.get();
            if !value.is_uninitialized() {
                value.trace(visit);
            }
        }
        match self.dictionary.try_borrow() {
            Ok(dictionary) => {
                if let Some(props) = dictionary.as_ref() {
                    props.trace(visit);
                }
            }
            // A mutable borrow mid-collection cannot read the dictionary; abort
            // the sweep (retain everything) like the inner `RefCell` did.
            Err(_) => crate::heap::note_aborted_trace(),
        }
        if let Some(slots) = self.slot_values.get() {
            slots.trace(visit);
        }
        // The strong function back-reference keeps the function alive while
        // its object part is reachable; `self_handle` is a self-cycle
        // (redundant to mark). The cold extension box carries the private
        // elements, the boxed mirror and the host fields; tracing the handle
        // marks the box, whose own trace visits those edges.
        self.function_self.trace(visit);
        if let Some(ext) = self.ext.get() {
            ext.trace(visit);
        }
    }

    fn heap_size(&self) -> usize {
        // Only the out-of-line storage this box itself owns. The extension
        // box is a separate GC box and `Heap::payload_bytes` walks every live
        // box, so adding its `heap_size` here would double-count it. The cold
        // property storage is a Rust-heap `Box`, so it is counted here.
        self.cold_properties_heap_size()
    }

    fn request_finalize(&self) {
        if let ObjectKind::Host(object) = &self.kind {
            crate::host::request_finalize(object, self.id);
        }
    }

    // A plain object owns no Rust heap: the property vector has not spilled,
    // the key index is unbuilt, and there are no private elements, so
    // `drop_in_place::<JsObject>` is a chain of empty checks (measured ~7 ns
    // per box on a dead cohort, the sweep's dominant term).
    const DROP_MAY_RELEASE: bool = false;

    fn drop_releases_heap(&self) -> bool {
        if !matches!(self.kind, ObjectKind::Ordinary) {
            return true;
        }
        // A spilled property vector is an arena box swept by the collector,
        // not Rust-heap storage this object's drop must release.
        //
        // A cold extension owns out-of-line storage of its own (private
        // elements, the lazy property index, host internal fields, and, for a
        // primitive wrapper, the dead-wrapper id the Drop queues), and the
        // cold property dictionary is a Rust-heap `Box` whose drop must free
        // it. Return true so `drop_in_place::<JsObject>` runs whenever either
        // is present.
        if self.ext.get().is_some() {
            return true;
        }
        match self.dictionary.try_borrow() {
            Ok(dictionary) => dictionary.is_some(),
            Err(_) => true,
        }
    }
}

/// The wrapped value of a primitive wrapper object (spec 10.4.2).
/// `Copy`: the BigInt variant holds a GC handle, never an owned integer, so
/// the mirror can live in a lock-free `Cell`.
#[derive(Debug, Clone, Copy)]
pub enum BoxedPrimitive {
    Number(f64),
    BigInt(Handle<crate::BigInt>),
    Boolean(bool),
}

impl Trace for BoxedPrimitive {
    fn trace(&self, visit: &mut dyn FnMut(GcAny)) {
        if let BoxedPrimitive::BigInt(b) = self {
            b.trace(visit);
        }
    }
}

impl PartialEq for JsObject {
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id
    }
}
impl Eq for JsObject {}

impl Drop for JsObject {
    fn drop(&mut self) {
        // A primitive-wrapper box died (the sweep reclaimed it — a Gc box is
        // only ever freed there, and a live root would have kept it). The
        // runtime's id-keyed wrapper tables (`number_data`/`boolean_data`/
        // `bigint_data`) hold one entry per wrapper and have no other
        // eviction, so queue the id for the next collection trigger. Only
        // wrappers register: `boxed` is set once at creation and never
        // cleared, so the check is a cheap filter that keeps ordinary
        // objects (the construct hot path) off the queue.
        if self.boxed_primitive().is_some() {
            // `try_with`: a heap teardown can run this at thread exit, after the
            // queue's own TLS slot is gone. A dead id nobody will drain is
            // harmless.
            let _ = DEAD_WRAPPER_IDS.try_with(|queue| queue.borrow_mut().push(self.id));
        }
    }
}

impl fmt::Debug for JsObject {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}#{}", self.kind.name(), self.id)
    }
}

impl JsObject {
    /// When this object is a function's object part, the function as a
    /// language value (so a prototype link like `Object.getPrototypeOf(f)`
    /// keeps `typeof`/`is_constructor` working).
    pub fn function_value(&self) -> Option<Value> {
        self.function_self.get().map(Value::Function)
    }

    /// Run `f` over the property vector. A fresh or shape-backed object has no
    /// cold storage, so `f` sees an empty stack `SmallProps` (no allocation,
    /// no borrow).
    fn with_property_vector<R>(&self, f: impl FnOnce(&SmallProps) -> R) -> R {
        let dictionary = self.dictionary.borrow();
        match dictionary.as_deref() {
            Some(props) => {
                let props = props.borrow();
                f(&props)
            }
            None => {
                let empty = SmallProps::new();
                f(&empty)
            }
        }
    }

    /// Run `f` over the mutable property vector, allocating the cold `Props`
    /// box on first mutation and installing the owner handle so the slot-box
    /// write barrier can fire. The guard drops before `R` is returned (so the
    /// inner `PropsMut` refreshes `Props::len` and barriers the slots box), and
    /// the `JsObject` mirror `props_len` is refreshed from the resulting length.
    fn with_property_vector_mut<R>(&self, f: impl FnOnce(&mut SmallProps) -> R) -> R {
        {
            let mut dictionary = self.dictionary.borrow_mut();
            if dictionary.is_none() {
                let props = Box::new(Props::new());
                props.set_owner(self.rooted_self_handle());
                *dictionary = Some(props);
            }
            let props = dictionary
                .as_ref()
                .expect("cold property storage was just allocated");
            let result = {
                let mut guard = props.borrow_mut();
                f(&mut guard)
            };
            self.props_len.set(props.len());
            result
        }
    }

    /// The property-vector entry count without taking a mutable borrow: the
    /// lock-free length mirror on the object, matching `SmallProps::len`.
    #[inline]
    fn property_vector_len(&self) -> usize {
        self.props_len.get() as usize
    }

    /// Whether the property vector is empty (the compiled chain probe's gate).
    #[inline]
    fn property_vector_is_empty(&self) -> bool {
        self.props_len.get() == 0
    }

    /// Heap bytes owned by the cold property storage (the Rust-heap `Props`
    /// box plus anything its `Trace::heap_size` reports).
    fn cold_properties_heap_size(&self) -> usize {
        match self.dictionary.try_borrow() {
            Ok(dictionary) => dictionary
                .as_ref()
                .map_or(0, |props| std::mem::size_of::<Props>() + props.heap_size()),
            Err(_) => 0,
        }
    }

    /// The raw object with ordinary behaviour (no handle back-reference).
    /// Used to embed an object inside `Function`; constructors that hand out
    /// a `Handle` call `link_self_handle` on the way out.
    pub fn basic_object_create(prototype: Option<Handle<JsObject>>) -> Self {
        Self::basic_object_create_with_map(prototype, canonical_empty_map(prototype))
    }

    /// The raw ordinary object on a specific map (Part B, B5.4): the
    /// constructor boilerplate path pre-sizes the final shape, so the object
    /// skips the canonical-empty-map lookup.
    fn basic_object_create_with_map(prototype: Option<Handle<JsObject>>, map: Handle<Map>) -> Self {
        Self {
            id: next_object_id(),
            kind: ObjectKind::Ordinary,
            realm: Cell::new(realm_for(prototype)),
            array_dense: Cell::new(None),
            typed_array: Cell::new(None),
            prototype: Cell::new(prototype),
            map: Cell::new(Some(map)),
            in_fields: [const { Cell::new(Value::uninitialized()) }; INLINE_FIELDS],
            extensible: Cell::new(true),
            immutable_prototype: Cell::new(false),
            generation: Cell::new(0),
            named_version: Cell::new(0),
            store_chain_clean: Cell::new(0),
            is_prototype: Cell::new(false),
            dictionary: RefCell::new(None),
            props_len: Cell::new(0),
            props_deferred: Cell::new(false),
            slot_values: Cell::new(None),
            ext: Cell::new(None),
            self_handle: Cell::new(None),
            function_self: Cell::new(None),
        }
    }

    /// Initialize a fresh ordinary object's fields directly in an
    /// uninitialized slot (the in-place arena path, `Gc::new_in_place`).
    /// Every field is written with `ptr::write` — a plain assignment would
    /// drop the slot's stale value first. Must mirror
    /// `basic_object_create_with_map`'s field set exactly.
    pub(crate) unsafe fn init_ordinary(
        this: *mut Self,
        prototype: Option<Handle<JsObject>>,
        map: Handle<Map>,
    ) {
        // SAFETY: the caller guarantees `this` points at an uninitialized
        // slot sized for `Self`.
        unsafe {
            std::ptr::write(std::ptr::addr_of_mut!((*this).id), next_object_id());
            std::ptr::write(std::ptr::addr_of_mut!((*this).kind), ObjectKind::Ordinary);
            std::ptr::write(
                std::ptr::addr_of_mut!((*this).realm),
                Cell::new(realm_for(prototype)),
            );
            std::ptr::write(std::ptr::addr_of_mut!((*this).array_dense), Cell::new(None));
            std::ptr::write(std::ptr::addr_of_mut!((*this).typed_array), Cell::new(None));
            std::ptr::write(
                std::ptr::addr_of_mut!((*this).prototype),
                Cell::new(prototype),
            );
            std::ptr::write(std::ptr::addr_of_mut!((*this).map), Cell::new(Some(map)));
            std::ptr::write(
                std::ptr::addr_of_mut!((*this).in_fields),
                [const { Cell::new(Value::uninitialized()) }; INLINE_FIELDS],
            );
            std::ptr::write(std::ptr::addr_of_mut!((*this).extensible), Cell::new(true));
            std::ptr::write(
                std::ptr::addr_of_mut!((*this).immutable_prototype),
                Cell::new(false),
            );
            std::ptr::write(std::ptr::addr_of_mut!((*this).generation), Cell::new(0));
            std::ptr::write(std::ptr::addr_of_mut!((*this).named_version), Cell::new(0));
            std::ptr::write(
                std::ptr::addr_of_mut!((*this).is_prototype),
                Cell::new(false),
            );
            std::ptr::write(
                std::ptr::addr_of_mut!((*this).store_chain_clean),
                Cell::new(0),
            );
            std::ptr::write(
                std::ptr::addr_of_mut!((*this).dictionary),
                RefCell::new(None),
            );
            std::ptr::write(std::ptr::addr_of_mut!((*this).props_len), Cell::new(0));
            std::ptr::write(
                std::ptr::addr_of_mut!((*this).props_deferred),
                Cell::new(false),
            );
            std::ptr::write(std::ptr::addr_of_mut!((*this).slot_values), Cell::new(None));
            std::ptr::write(std::ptr::addr_of_mut!((*this).ext), Cell::new(None));
            std::ptr::write(std::ptr::addr_of_mut!((*this).self_handle), Cell::new(None));
            std::ptr::write(
                std::ptr::addr_of_mut!((*this).function_self),
                Cell::new(None),
            );
        }
    }

    pub(crate) fn link_self_handle(object: &Handle<JsObject>) {
        object.self_handle.set(Some(*object));
    }

    /// The object as a language value, recovering the original handle.
    pub fn self_value(&self) -> Value {
        self.self_handle
            .get()
            .map(Value::Object)
            .unwrap_or(Value::Undefined)
    }

    /// Recover the owning handle of an embedded object (a `Function`'s object
    /// part); `None` for raw copies without a back-reference.
    pub fn handle(&self) -> Option<Handle<JsObject>> {
        self.self_handle.get()
    }

    /// The object's unique identity ([[ObjectId]]), used by the runtime to
    /// key per-object state (promises, generators) in agent-side tables.
    pub fn id(&self) -> u64 {
        self.id
    }

    /// The realm this object was created in, as the realm record's own
    /// signifier; 0 when nothing recorded one (a host built the object outside
    /// any context, from a protoless prototype).
    ///
    /// This is what a cross-realm access check and the security token compare:
    /// an access from realm A to an object of realm B goes through the object's
    /// check, and an access within one realm does not. An object with no realm
    /// is treated as the caller's own.
    pub fn realm(&self) -> u32 {
        self.realm.get()
    }

    /// Part B, B5.2: map-based read fast path. Check the object's map for
    /// a descriptor of `key`, then read the value at the assigned offset:
    /// `in_fields` below `INLINE_FIELDS`, `slot_values` at or above it while
    /// shape-backed. Returns `None` when the object is dictionary mode (no
    /// map), the key is not described by the map, or the field was never
    /// written (a boilerplate pre-sized in-object field the body skipped is
    /// not an own property yet) — the caller falls through to
    /// SmallProps/prototype chain.
    #[inline]
    pub fn map_get(&self, key: &PropertyKey) -> Option<Value> {
        let map = self.map.get()?;
        let ordinal = map.find_ordinal(key)?;
        let (_, slot, attrs) = map.descriptor_at(ordinal)?;
        if attrs.is_accessor() {
            return None;
        }
        self.map_field(slot)
    }

    /// Part B, B5.2: map-based write fast path. Check the object's map for
    /// a descriptor of `key`, then write the value into its storage slot:
    /// `in_fields` below `INLINE_FIELDS`, `slot_values` at or above it while
    /// shape-backed. Returns `false` when the object is dictionary mode (no
    /// map), the key is not in the map, or is an accessor descriptor (a data
    /// write must never clobber a getter/setter slot). A map-described key at
    /// or above `INLINE_FIELDS` on a non-deferred object has no shape slot
    /// storage and is declined.
    #[inline]
    pub fn map_set(&self, key: &PropertyKey, value: Value) -> bool {
        let map = match self.map.get() {
            Some(map) => map,
            None => return false,
        };
        let Some(ordinal) = map.find_ordinal(key) else {
            return false;
        };
        let Some((_, offset, attrs)) = map.descriptor_at(ordinal) else {
            return false;
        };
        if attrs.is_accessor() {
            return false;
        }
        if offset < INLINE_FIELDS {
            crate::heap::write_barrier(self, value);
            self.in_fields[offset].set(value);
            true
        } else if self.props_deferred.get() {
            self.set_slot_value(offset, value);
            true
        } else {
            false
        }
    }

    /// Whether a map descriptor is an own property on a shape-backed object:
    /// a data descriptor is present once its slot is written (an unwritten
    /// constructor-presize slot is a hole), and an accessor descriptor is
    /// present once either half is written (creation writes both, with
    /// `undefined` for a missing half).
    #[inline]
    fn deferred_descriptor_present(&self, slot: usize, attrs: MapAttrs) -> bool {
        if attrs.is_accessor() {
            self.slot_value(slot).is_some() || self.slot_value(slot + 1).is_some()
        } else {
            self.slot_value(slot).is_some()
        }
    }

    /// The deferred value at storage slot `slot`, or `None` for an unwritten
    /// hole or a slot outside the deferred storage.
    #[inline]
    fn slot_value(&self, slot: usize) -> Option<Value> {
        if slot < INLINE_FIELDS {
            let value = self.in_fields.get(slot)?.get();
            return if value.is_uninitialized() {
                None
            } else {
                Some(value)
            };
        }
        let index = slot - INLINE_FIELDS;
        let value = self.slot_values.get()?.get(index)?;
        if value.is_uninitialized() {
            None
        } else {
            Some(value)
        }
    }

    /// Ensure the deferred value array covers `needed` ordinals at and above
    /// `INLINE_FIELDS`, growing by a fresh GC box when the current one is
    /// full. Holes are represented by `Value::uninitialized()`.
    fn ensure_slot_capacity(&self, needed: usize) -> Handle<crate::value_slots::ValueSlots> {
        if let Some(slots) = self.slot_values.get()
            && slots.capacity() >= needed
        {
            while slots.len() < needed {
                assert!(slots.try_push(Value::uninitialized()));
            }
            return slots;
        }
        let old = self.slot_values.get();
        let old_len = old.map_or(0, |slots| slots.len());
        let cap = needed
            .max(old.map_or(0, |slots| slots.capacity()) * 2)
            .max(4);
        let mut roots = crate::heap::RootScope::new();
        roots.root_box(self.rooted_self_handle());
        let slots = crate::value_slots::ValueSlots::new_box(cap);
        roots.root_box(slots);
        if let Some(old) = old {
            for i in 0..old_len {
                let value = old.get(i).unwrap_or(Value::uninitialized());
                assert!(slots.try_push(value));
            }
        }
        while slots.len() < needed {
            assert!(slots.try_push(Value::uninitialized()));
        }
        crate::heap::write_barrier_handle(self, slots);
        self.slot_values.set(Some(slots));
        slots
    }

    /// Write a deferred descriptor's value. Slots below `INLINE_FIELDS`
    /// live in `in_fields`; the rest live in the GC value-slot box.
    fn set_slot_value(&self, slot: usize, value: Value) {
        if slot < INLINE_FIELDS {
            crate::heap::write_barrier(self, value);
            self.in_fields[slot].set(value);
            return;
        }
        let index = slot - INLINE_FIELDS;
        let slots = self.ensure_slot_capacity(index + 1);
        crate::heap::write_barrier(self, value);
        slots.set(index, value);
        // The value-slot box is the old child a minor must trace when it is
        // not young itself (the same discipline as `PropsMut::drop`).
        crate::heap::write_barrier_box(&*slots);
    }

    /// Part B, B5.3: read the value at a map-assigned storage slot directly
    /// (the runtime's map cache pins `(map_id, name) → slot`, so the read skips
    /// the descriptor scan). Below `INLINE_FIELDS` the inline field is read;
    /// at or above it the GC value-slot box while shape-backed, or the
    /// property vector entry at the descriptor ORDINAL on a map-carrying
    /// non-deferred object. `None` when the object is dictionary mode (no
    /// map), the slot is out of range, belongs to an accessor descriptor, is
    /// unwritten, or the vector slot holds no data property.
    #[inline]
    pub fn map_field(&self, slot: usize) -> Option<Value> {
        let map = self.map.get()?;
        // Data-only maps keep slot == descriptor ordinal, so skip the lookup.
        let ordinal = if map.slot_count() == map.descriptor_count() {
            if slot >= map.descriptor_count() {
                return None;
            }
            slot
        } else {
            let ordinal = map.ordinal_for_slot(slot)?;
            if map
                .attrs_at(ordinal)
                .is_some_and(|attrs| attrs.is_accessor())
            {
                return None;
            }
            ordinal
        };
        if slot < INLINE_FIELDS {
            return self.slot_value(slot);
        }
        if self.props_deferred.get() {
            return self.slot_value(slot);
        }
        self.with_property_vector(|props| match props.get(ordinal) {
            Some((_, property)) => property.value(),
            None => None,
        })
    }

    /// Part B, B5.3: transition the object's map for a new property.
    /// Creates a child map with a descriptor for the key and returns it.
    /// Returns `None` if the object has no map. The caller decides whether
    /// the transition is sound: a new descriptor at or above `INLINE_FIELDS`
    /// addresses the property vector at the descriptor ordinal, so the key
    /// must be appended at exactly that position (see the define paths).
    pub fn map_add_property_cell(&self, key: PropertyKey, attrs: MapAttrs) -> Option<Handle<Map>> {
        self.map_add_property_cell_at_ref(&key, attrs)
            .map(|(child, _)| child)
    }

    /// [`Self::map_add_property_cell`] plus the field offset the child
    /// assigns the key: `add_descriptor` places a fresh key at the parent's
    /// descriptor count, which is exactly the child's descriptor ordinal for
    /// it. A define that already knows the key is absent can therefore write
    /// the in-object field directly instead of re-finding the descriptor it
    /// just created.
    pub fn map_add_property_cell_at(
        &self,
        key: PropertyKey,
        attrs: MapAttrs,
    ) -> Option<(Handle<Map>, usize)> {
        self.map_add_property_cell_at_ref(&key, attrs)
    }

    #[inline]
    fn map_add_property_cell_at_ref(
        &self,
        key: &PropertyKey,
        attrs: MapAttrs,
    ) -> Option<(Handle<Map>, usize)> {
        let mut map = self.map.get()?;
        // The new descriptor takes the parent's slot count as its storage
        // offset (accessor descriptors shift every later slot past the
        // descriptor ordinal).
        let slot = map.slot_count();
        let child = map.get_or_create_child_ref(key, attrs)?;
        crate::heap::write_barrier_handle(self, child);
        self.map.set(Some(child));
        self.bump_generation();
        Some((child, slot))
    }

    /// Whether a fresh key may transition this object's map: a transition
    /// adds the key at descriptor ordinal `map.descriptor_count()`, which is
    /// only a sound storage address when the key will land at that vector
    /// position — i.e. the property vector currently holds exactly the map's
    /// described prefix (its length equals the descriptor count). Dictionary
    /// objects carry no map and never transition.
    fn map_transition_aligned(&self) -> bool {
        match self.map.get() {
            Some(map) => self.property_vector_len() == map.descriptor_count(),
            None => false,
        }
    }

    /// A property added or updated by the full define path (`validate_and_apply`)
    /// landed in the authoritative `properties` vector. A shape-backed object
    /// was converted to dictionary mode by `materialize_properties` before the
    /// apply, and a fresh ordinary object's canonical empty map is the only
    /// remaining map an ordinary object can carry here: drop it so the object
    /// is never map + vector at once. Only Ordinary objects carry a map shape
    /// in the runtime's read path, so exotic kinds skip this.
    fn sync_map_after_define(&self, _key: &PropertyKey, _property: &Property) {
        if !matches!(self.kind, ObjectKind::Ordinary) {
            return;
        }
        if self.map.get().is_some() {
            self.map.set(None);
        }
    }

    /// Drop the map when the map described the deleted key. Materialization
    /// already converted a shape-backed object to dictionary mode; this is the
    /// backstop for a delete of a key on an object still carrying a map (a
    /// shared map's shape must not outlive the deleted own property).
    fn drop_map_if_mapped(&self, key: &PropertyKey) {
        if self
            .map
            .get()
            .is_some_and(|m| m.find_ordinal(key).is_some())
        {
            self.map.set(None);
        }
    }

    /// OrdinaryObjectCreate (spec 10.1.13). The object is initialized in
    /// place in the arena, skipping the stack-temp build + memcpy that
    /// `Handle::new(Self {...})` pays (the ~528B `JsObject` copy measured
    /// ~80ns per allocation on the hot paths).
    pub fn ordinary_object_create(prototype: Option<Handle<JsObject>>) -> Handle<JsObject> {
        let map = canonical_empty_map(prototype);
        let object = Handle::new_in_place(|ptr: *mut Self| {
            // SAFETY: `init_ordinary` writes every field of the fresh slot.
            unsafe { Self::init_ordinary(ptr, prototype, map) }
        });
        Self::link_self_handle(&object);
        object
    }

    /// OrdinaryObjectCreate on a pre-built map (Part B, B5.4): the
    /// constructor boilerplate path starts the object on the constructor's
    /// final shape, so its `this.x =` stores are in-place field writes.
    pub fn ordinary_object_create_with_map(
        prototype: Option<Handle<JsObject>>,
        map: Handle<Map>,
    ) -> Handle<JsObject> {
        let object = Handle::new_in_place(|ptr: *mut Self| {
            // SAFETY: `init_ordinary` writes every field of the fresh slot.
            unsafe { Self::init_ordinary(ptr, prototype, map) }
        });
        Self::link_self_handle(&object);
        object
    }

    /// Create a host `External` object (v8::External): ordinary behaviour
    /// plus an opaque host pointer stored in the kind.
    pub fn external_object_create(
        pointer: usize,
        prototype: Option<Handle<JsObject>>,
    ) -> Handle<JsObject> {
        let object = Handle::new(Self::with_kind(ObjectKind::External(pointer), prototype));
        Self::link_self_handle(&object);
        object
    }

    /// Create a host exotic object: internal methods dispatch to `ops` with
    /// ordinary fallback (JSC `JSClassRef` objects, V8 handler objects), and the
    /// object owns an edge list a host fills through
    /// [`JsObject::host_object_retain`].
    pub fn host_object_create(
        ops: std::rc::Rc<dyn crate::host::HostOps>,
        prototype: Option<Handle<JsObject>>,
    ) -> Handle<JsObject> {
        let kind = ObjectKind::Host(std::rc::Rc::new(crate::host::HostObject::new(ops)));
        let object = Handle::new(Self::with_kind(kind, prototype));
        Self::link_self_handle(&object);
        object
    }

    /// Create a promise object (spec 27.2.1) with its Promise Record.
    ///
    /// The record and the object name each other — the resolvers settle the
    /// promise, and the object owns the record — so the back edge is filled
    /// here, before either is handed out.
    pub fn promise_object_create(
        prototype: Option<Handle<JsObject>>,
    ) -> (
        Handle<JsObject>,
        Handle<crate::heap::GcCell<crate::promise::PromiseData>>,
    ) {
        let data = Handle::new(crate::heap::GcCell::new(
            crate::promise::PromiseData::pending(),
        ));
        // The record is a bare handle until the object exists; building the
        // object resolves its map (a GC allocation), which under precise roots
        // would sweep the record.
        let mut roots = crate::heap::RootScope::new();
        roots.root_box(data);
        let object = Handle::new(Self::with_kind(ObjectKind::Promise(data), prototype));
        Self::link_self_handle(&object);
        data.borrow_mut().promise = Value::Object(object);
        (object, data)
    }

    /// Retain `value` on this host object: `value` stays reachable from the
    /// collector for as long as this object is, and one retention is dropped by
    /// [`JsObject::host_object_release`].
    ///
    /// This is how a host keeps a language value alive across calls without a
    /// persistent handle of its own — the C surfaces hold values a host object
    /// owns — and it is engine-owned for two reasons: a C host cannot implement
    /// a tracer, and only the object's own box can be remembered by the write
    /// barrier, which a store has to run (an old host object that gains a young
    /// edge is otherwise invisible to the next minor collection).
    ///
    /// An object that is not a host object retains nothing.
    pub fn host_object_retain(&self, value: Value) {
        let ObjectKind::Host(object) = &self.kind else {
            return;
        };
        object.retain(value);
        crate::heap::write_barrier(self, value);
    }

    /// Drop one retention of `value` taken by
    /// [`JsObject::host_object_retain`]; releasing a value that was never
    /// retained is a no-op, as is releasing from an object that is not a host
    /// object.
    pub fn host_object_release(&self, value: Value) {
        if let ObjectKind::Host(object) = &self.kind {
            object.release(value);
        }
    }

    /// Tell a host object that script made its identity outlive the references
    /// to it: it is now held by a `WeakRef`, a `WeakMap`, a `WeakSet`, or a
    /// `FinalizationRegistry`, or it just gained a private element. A no-op for
    /// every other kind of object.
    ///
    /// This is the engine's counterpart of Ladybird's `preserve_identity` hook:
    /// a host whose object can be recreated from the wrapped implementation must
    /// stop doing that once script can observe the wrapper's identity.
    pub fn preserve_identity(&self) {
        if let ObjectKind::Host(object) = &self.kind {
            object.behaviour().preserve_identity(self);
        }
    }

    /// This object's host class's read-caching contract
    /// ([`HostOps::read_caching`]), or `None` for an object the member read
    /// cells must not serve. Always `None` for a non-host object — the caller
    /// already knows an ordinary object's answer.
    ///
    /// [`HostOps::read_caching`]: crate::host::HostOps::read_caching
    pub fn host_read_caching(&self) -> Option<crate::host::ReadCaching> {
        match &self.kind {
            ObjectKind::Host(object) => object.behaviour().read_caching(),
            _ => None,
        }
    }

    /// The ordinary field layout with `kind` replaced (the `External`/`Host`
    /// constructors' common body). A `Drop` impl makes the struct-update
    /// spread (`..Self::basic_object_create(..)`) illegal — moving fields out
    /// of a type with drop glue is an error — so the shared constructor
    /// spells the fields out once.
    fn with_kind(kind: ObjectKind, prototype: Option<Handle<JsObject>>) -> Self {
        // `canonical_empty_map` below allocates a Map box on a cache miss, and
        // a `--gc-stress` collection there sweeps any handle `kind` holds (a
        // promise record, a dense-element box, a proxy/typed-array shell): the
        // struct under construction is only a stack value. Root the kind (and
        // the prototype, which `realm_for`/the map also read) across it.
        let mut roots = crate::heap::RootScope::new();
        roots.root(&kind);
        if let Some(prototype) = prototype {
            roots.root_box(prototype);
        }
        Self {
            id: next_object_id(),
            kind,
            realm: Cell::new(realm_for(prototype)),
            array_dense: Cell::new(None),
            typed_array: Cell::new(None),
            prototype: Cell::new(prototype),
            map: Cell::new(Some(canonical_empty_map(prototype))),
            in_fields: [const { Cell::new(Value::uninitialized()) }; INLINE_FIELDS],
            extensible: Cell::new(true),
            immutable_prototype: Cell::new(false),
            generation: Cell::new(0),
            named_version: Cell::new(0),
            store_chain_clean: Cell::new(0),
            is_prototype: Cell::new(false),
            dictionary: RefCell::new(None),
            props_len: Cell::new(0),
            props_deferred: Cell::new(false),
            slot_values: Cell::new(None),
            ext: Cell::new(None),
            self_handle: Cell::new(None),
            function_self: Cell::new(None),
        }
    }

    /// The host's `$262.IsHTMLDDA` (Annex B.3.7): an object with the
    /// [[IsHTMLDDA]] internal slot.
    pub fn is_htmldda_object_create(prototype: Option<Handle<JsObject>>) -> Handle<JsObject> {
        let object = Handle::new(Self {
            id: next_object_id(),
            kind: ObjectKind::IsHTMLDDA,
            realm: Cell::new(realm_for(prototype)),
            array_dense: Cell::new(None),
            typed_array: Cell::new(None),
            prototype: Cell::new(prototype),
            map: Cell::new(Some(canonical_empty_map(prototype))),
            in_fields: [const { Cell::new(Value::uninitialized()) }; INLINE_FIELDS],
            extensible: Cell::new(true),
            immutable_prototype: Cell::new(false),
            generation: Cell::new(0),
            named_version: Cell::new(0),
            store_chain_clean: Cell::new(0),
            is_prototype: Cell::new(false),
            dictionary: RefCell::new(None),
            props_len: Cell::new(0),
            props_deferred: Cell::new(false),
            slot_values: Cell::new(None),
            ext: Cell::new(None),
            self_handle: Cell::new(None),
            function_self: Cell::new(None),
        });
        Self::link_self_handle(&object);
        object
    }

    /// ArrayCreate (spec 10.4.2.2): a fresh Array with `length` set via
    /// OrdinaryDefineOwnProperty (writable, non-enumerable, non-configurable).
    /// While dense the length lives only in `ArraySlots.length`; the property
    /// vector starts empty and holds named entries only.
    pub fn array_create(
        prototype: Option<Handle<JsObject>>,
        length: f64,
    ) -> Result<Handle<JsObject>, JsError> {
        if length > 4294967295.0 || length.is_nan() || length < 0.0 || length.trunc() != length {
            return Err(JsError::new(
                ErrorKind::RangeError,
                "Invalid array length".into(),
            ));
        }
        let slots = Handle::new(ArraySlots::new(Vec::new(), length));
        // The element storage is held across the JsObject allocation below. A
        // bare `Handle` is not a root under precise roots, and `--gc-stress`
        // collects after every allocation, so without this the slot is swept and
        // the array is born pointing at a freed box (the `JsObject ->
        // ArraySlots` write-barrier miss the root audit reports).
        let mut roots = crate::heap::RootScope::new();
        roots.root_box(slots);
        // In-place init: `Handle::new(Self { .. })` would build the whole
        // JsObject on the stack and memcpy it into the arena slot (~80ns per
        // allocation on the hot creation paths — the `new_in_place` lesson);
        // array literals and `new Array` create arrays constantly. The map
        // (which can allocate) is resolved before the heap borrow.
        let map = canonical_empty_map(prototype);
        let array = Handle::new_in_place(|this: *mut Self| {
            // SAFETY: `new_in_place` hands back the fresh slot; this closure
            // writes every field before returning. The `slots` handle was
            // allocated before the heap borrow (`new_in_place`'s init must
            // not allocate through the heap).
            unsafe {
                std::ptr::write(std::ptr::addr_of_mut!((*this).id), next_object_id());
                std::ptr::write(
                    std::ptr::addr_of_mut!((*this).kind),
                    ObjectKind::Array(slots),
                );
                std::ptr::write(
                    std::ptr::addr_of_mut!((*this).realm),
                    Cell::new(realm_for(prototype)),
                );
                std::ptr::write(
                    std::ptr::addr_of_mut!((*this).array_dense),
                    Cell::new(Some(slots)),
                );
                std::ptr::write(std::ptr::addr_of_mut!((*this).typed_array), Cell::new(None));
                std::ptr::write(
                    std::ptr::addr_of_mut!((*this).prototype),
                    Cell::new(prototype),
                );
                std::ptr::write(std::ptr::addr_of_mut!((*this).map), Cell::new(Some(map)));
                std::ptr::write(
                    std::ptr::addr_of_mut!((*this).in_fields),
                    [const { Cell::new(Value::uninitialized()) }; INLINE_FIELDS],
                );
                std::ptr::write(std::ptr::addr_of_mut!((*this).extensible), Cell::new(true));
                std::ptr::write(
                    std::ptr::addr_of_mut!((*this).immutable_prototype),
                    Cell::new(false),
                );
                std::ptr::write(std::ptr::addr_of_mut!((*this).generation), Cell::new(0));
                std::ptr::write(std::ptr::addr_of_mut!((*this).named_version), Cell::new(0));
                std::ptr::write(
                    std::ptr::addr_of_mut!((*this).is_prototype),
                    Cell::new(false),
                );
                std::ptr::write(
                    std::ptr::addr_of_mut!((*this).store_chain_clean),
                    Cell::new(0),
                );
                std::ptr::write(
                    std::ptr::addr_of_mut!((*this).dictionary),
                    RefCell::new(None),
                );
                std::ptr::write(std::ptr::addr_of_mut!((*this).props_len), Cell::new(0));
                std::ptr::write(
                    std::ptr::addr_of_mut!((*this).props_deferred),
                    Cell::new(false),
                );
                std::ptr::write(std::ptr::addr_of_mut!((*this).slot_values), Cell::new(None));
                std::ptr::write(std::ptr::addr_of_mut!((*this).ext), Cell::new(None));
                std::ptr::write(std::ptr::addr_of_mut!((*this).self_handle), Cell::new(None));
                std::ptr::write(
                    std::ptr::addr_of_mut!((*this).function_self),
                    Cell::new(None),
                );
            }
        });
        Self::link_self_handle(&array);
        Ok(array)
    }

    /// A host array: an Array exotic object whose [[DefineOwnProperty]], [[Set]],
    /// and [[Delete]] consult `ops` first (Ladybird's `JS_HOST_CLASS_ARRAY`).
    ///
    /// The array starts in the generic element form — no dense buffer and no
    /// compiled element lane — so every element operation runs the interpreter
    /// and therefore reaches the three hooks; the dense buffer would let an
    /// element write or a `push` mutate the array without asking. Indexed reads
    /// are consequently the generic properties lookup, and a host that needs to
    /// keep a value alive retains it on a companion host object
    /// ([`JsObject::host_object_retain`]), since an Array has no edge list.
    pub fn host_array_create(
        prototype: Option<Handle<JsObject>>,
        ops: std::rc::Rc<dyn HostArrayOps>,
    ) -> Handle<JsObject> {
        let array = Self::array_create(prototype, 0.0)
            .unwrap_or_else(|_| unreachable!("zero is a valid Array length"));
        let ObjectKind::Array(slots) = &array.kind else {
            unreachable!("array_create returns an Array");
        };
        *slots.host.borrow_mut() = Some(ops);
        slots.dense.set(false);
        array.array_dense.set(None);
        // A non-dense (generic) Array keeps the canonical `length` entry as
        // the first vector property, which the generic paths read.
        let mut roots = crate::heap::RootScope::new();
        roots.root_box(array);
        array.with_property_vector_mut(|props| {
            props.push((
                length_key(),
                Property::data(Value::Number(0.0), true, false, false),
            ));
        });
        array
    }

    /// The Array exotic's own [[DefineOwnProperty]] (spec 10.4.2.1), for a host
    /// array hook that adds a property rather than replacing the operation
    /// (Ladybird's `js_host_array_array_define_own_property`).
    pub fn host_array_delegate_define_own_property(
        &self,
        key: &PropertyKey,
        desc: &PropertyDescriptor,
    ) -> Result<bool, JsError> {
        array_define_own_property(self, key, desc)
    }

    /// The Array exotic's own [[Set]] (spec 10.4.2.5), for a host array hook
    /// that adds to the array rather than replacing the operation.
    pub fn host_array_delegate_set(
        &self,
        key: &PropertyKey,
        value: Value,
        receiver: Value,
        throw: bool,
    ) -> Result<bool, JsError> {
        ordinary_set(self, key, value, receiver, throw)
    }

    /// The Array exotic's own [[Delete]] (spec 10.4.2.6), for a host array hook
    /// that adds to the array rather than replacing the operation.
    pub fn host_array_delegate_delete(&self, key: &PropertyKey) -> Result<bool, JsError> {
        self.array_delete(key)
    }

    /// Bulk-append a fully-materialized element run to a fresh, dense Array
    /// (the fused array literal's tail): one `elements_mut` borrow, one buffer
    /// grow, one length update, and one generation bump instead of a
    /// `create_data_property_index` per element. The array must be a fresh
    /// young dense Array (whose elements are the canonical w/e/c run `0..n`)
    /// and unobservable while this runs, so no per-element write barrier is
    /// needed — a young target can hold no old→young edge.
    pub fn array_extend_dense(&self, values: &[Value]) -> Result<(), JsError> {
        let ObjectKind::Array(slots) = &self.kind else {
            return Err(JsError::new(ErrorKind::TypeError, "not an array".into()));
        };
        if !slots.dense.get() {
            return Err(JsError::new(
                ErrorKind::TypeError,
                "not a dense array".into(),
            ));
        }
        let start = slots.length.get() as usize;
        {
            let mut elements = slots.elements_mut();
            if elements.len() < start {
                elements.resize(start, Value::hole());
            }
            elements.extend_from_slice(values);
        }
        // The array is normally young here, but under a collection between
        // the create and the extend its slots box can already be old; record
        // every young element or a minor sweep frees it under the array.
        for (offset, value) in values.iter().enumerate() {
            crate::heap::write_barrier_element(&**slots, *value, (start + offset) as u64);
        }
        let length = (start + values.len()) as f64;
        slots.length.set(length);
        self.write_length_mirror(length);
        self.bump_generation();
        Ok(())
    }

    /// Fill this already-sized dense array from another array's dense run
    /// `[start, end)` in one copy: the bulk form of a result loop that would
    /// otherwise define one index at a time (`Array.prototype.slice`'s dense
    /// path — `dense_index_define` was 11.8% of a 4-element `slice` loop). The
    /// caller has sized `length` to `end - start`, which is what species
    /// create does, so the run replaces the elements and the length stands.
    pub fn array_copy_dense_from(
        &self,
        src: &Self,
        start: usize,
        end: usize,
    ) -> Result<(), JsError> {
        let ObjectKind::Array(dst) = &self.kind else {
            return Err(JsError::new(ErrorKind::TypeError, "not an array".into()));
        };
        let ObjectKind::Array(source) = &src.kind else {
            return Err(JsError::new(ErrorKind::TypeError, "not an array".into()));
        };
        if !dst.dense.get() || !source.dense.get() {
            return Err(JsError::new(
                ErrorKind::TypeError,
                "not a dense array".into(),
            ));
        }
        let count = end.saturating_sub(start);
        if dst.length.get() as usize != count {
            return Err(JsError::new(
                ErrorKind::TypeError,
                "array_copy_dense_from: length does not match the run".into(),
            ));
        }
        // The two element vectors are separate `RefCell`s unless the caller
        // passed the receiver as its own source; that case copies through a
        // buffer so the borrows never overlap.
        if self.id() == src.id() {
            let run: Vec<Value> = {
                let elements = source.elements();
                elements.get(start..end).unwrap_or(&[]).to_vec()
            };
            self.array_copy_dense_run(dst, source, &run)?;
        } else {
            let elements = source.elements();
            let run = elements.get(start..end).unwrap_or(&[]);
            self.array_copy_dense_run(dst, source, run)?;
        }
        Ok(())
    }

    /// The shared tail of [`Self::array_copy_dense_from`]: replace `dst`'s run
    /// with `run`, record the barriers, and bump.
    fn array_copy_dense_run(
        &self,
        dst: &ArraySlots,
        _source: &ArraySlots,
        run: &[Value],
    ) -> Result<(), JsError> {
        {
            let mut elements = dst.elements_mut();
            elements.clear();
            elements.extend_from_slice(run);
        }
        // A collection between the create and the copy can have aged the slots
        // box already, so every young element needs its barrier (the same
        // reason `array_extend_dense` records them).
        for (offset, value) in run.iter().enumerate() {
            crate::heap::write_barrier_element(dst, *value, offset as u64);
        }
        self.bump_generation();
        Ok(())
    }

    /// StringCreate (spec 10.4.3.2): a String exotic with the virtual
    /// code-unit index properties and the `length` data property.
    pub fn string_create(
        value: JsString,
        prototype: Option<Handle<JsObject>>,
    ) -> Result<Handle<JsObject>, JsError> {
        let length = value.len() as f64;
        // The inner string box is allocated before the wrapper, and the
        // wrapper's own allocation is a per-allocation stress collection point:
        // root the inner box (and then the wrapper, across the `length`
        // define) rather than leaving them as bare Rust temporaries.
        let mut roots = crate::heap::RootScope::new();
        let string_value = Handle::new(value);
        roots.root_box(string_value);
        let string = Handle::new(Self {
            id: next_object_id(),
            kind: ObjectKind::String(string_value),
            realm: Cell::new(realm_for(prototype)),
            array_dense: Cell::new(None),
            typed_array: Cell::new(None),
            prototype: Cell::new(prototype),
            map: Cell::new(Some(canonical_empty_map(prototype))),
            in_fields: [const { Cell::new(Value::uninitialized()) }; INLINE_FIELDS],
            extensible: Cell::new(true),
            immutable_prototype: Cell::new(false),
            generation: Cell::new(0),
            named_version: Cell::new(0),
            store_chain_clean: Cell::new(0),
            is_prototype: Cell::new(false),
            dictionary: RefCell::new(None),
            props_len: Cell::new(0),
            props_deferred: Cell::new(false),
            slot_values: Cell::new(None),
            ext: Cell::new(None),
            self_handle: Cell::new(None),
            function_self: Cell::new(None),
        });
        roots.root_box(string);
        Self::link_self_handle(&string);
        let length_desc = PropertyDescriptor {
            value: Some(Value::Number(length)),
            writable: Some(false),
            get: None,
            set: None,
            enumerable: Some(false),
            configurable: Some(false),
        };
        string.ordinary_define_own_property(&length_key(), &length_desc)?;
        Ok(string)
    }

    /// The object half of ProxyCreate (spec 10.5.14): the proxy's own slots
    /// are set up by `crate::proxy::proxy_create`.
    pub fn proxy_object_create(slots: crate::proxy::ProxySlots) -> Handle<JsObject> {
        // The slots box is allocated before the proxy wrapper; root it across
        // the wrapper's allocation.
        let mut roots = crate::heap::RootScope::new();
        let slots_handle = Handle::new(slots);
        roots.root_box(slots_handle);
        let proxy = Handle::new(Self {
            id: next_object_id(),
            kind: ObjectKind::Proxy(slots_handle),
            realm: Cell::new(realm_for(None)),
            array_dense: Cell::new(None),
            typed_array: Cell::new(None),
            prototype: Cell::new(None),
            map: Cell::new(Some(canonical_empty_map(None))),
            in_fields: [const { Cell::new(Value::uninitialized()) }; INLINE_FIELDS],
            extensible: Cell::new(true),
            immutable_prototype: Cell::new(false),
            generation: Cell::new(0),
            named_version: Cell::new(0),
            store_chain_clean: Cell::new(0),
            is_prototype: Cell::new(false),
            dictionary: RefCell::new(None),
            props_len: Cell::new(0),
            props_deferred: Cell::new(false),
            slot_values: Cell::new(None),
            ext: Cell::new(None),
            self_handle: Cell::new(None),
            function_self: Cell::new(None),
        });
        Self::link_self_handle(&proxy);
        proxy
    }

    /// TypedArrayCreate (spec 25.2.4.1): an Integer-Indexed exotic with the
    /// full slot set (buffer, element type, byte geometry).
    pub fn integer_indexed_object_create(
        slots: TypedArraySlots,
        prototype: Option<Handle<JsObject>>,
    ) -> Result<Handle<JsObject>, JsError> {
        // The slots box is allocated before the object; root it across the
        // object's allocation (`typed_array` also holds the same box).
        let mut roots = crate::heap::RootScope::new();
        let slots_handle = Handle::new(slots);
        roots.root_box(slots_handle);
        let object = Handle::new(Self {
            id: next_object_id(),
            kind: ObjectKind::IntegerIndexed(slots_handle),
            realm: Cell::new(realm_for(prototype)),
            array_dense: Cell::new(None),
            typed_array: Cell::new(Some(slots_handle)),
            prototype: Cell::new(prototype),
            map: Cell::new(Some(canonical_empty_map(prototype))),
            in_fields: [const { Cell::new(Value::uninitialized()) }; INLINE_FIELDS],
            extensible: Cell::new(true),
            immutable_prototype: Cell::new(false),
            generation: Cell::new(0),
            named_version: Cell::new(0),
            store_chain_clean: Cell::new(0),
            is_prototype: Cell::new(false),
            dictionary: RefCell::new(None),
            props_len: Cell::new(0),
            props_deferred: Cell::new(false),
            slot_values: Cell::new(None),
            ext: Cell::new(None),
            self_handle: Cell::new(None),
            function_self: Cell::new(None),
        });
        roots.root_box(object);
        Self::link_self_handle(&object);
        Ok(object)
    }

    /// The module namespace's `@@toStringTag` property key (spec 26.3.1).
    fn namespace_to_string_tag_key() -> PropertyKey {
        PropertyKey::Symbol(well_known("toStringTag"))
    }

    /// The module namespace's `@@toStringTag` value: "Module", or
    /// "Deferred Module" for the import-defer form (spec 26.3.1).
    fn namespace_tag_value(slots: &ModuleNamespaceSlots) -> JsString {
        let tag = if slots.deferred {
            "Deferred Module"
        } else {
            "Module"
        };
        crate::string::JsString::from_utf8(tag)
    }

    /// ModuleNamespace [[DefineOwnProperty]] (spec 10.4.6.5): only no-change
    /// defines of the non-configurable exports/@@toStringTag succeed; any other
    /// key is rejected (the object is not extensible).
    fn namespace_define_own_property(
        slots: &ModuleNamespaceSlots,
        key: &PropertyKey,
        desc: &PropertyDescriptor,
    ) -> Result<bool, JsError> {
        let current = if slots.exports.contains(key) {
            Some(Property::data(Value::Undefined, true, true, false))
        } else if key == &Self::namespace_to_string_tag_key() {
            Some(Property::data(
                Value::String(Handle::new(Self::namespace_tag_value(slots))),
                false,
                false,
                false,
            ))
        } else {
            None
        };
        let Some(current) = current else {
            return Ok(false);
        };
        if desc.configurable == Some(true) {
            return Ok(false);
        }
        if let Some(enumerable) = desc.enumerable
            && enumerable != current.enumerable
        {
            return Ok(false);
        }
        if desc.is_generic_descriptor() {
            return Ok(true);
        }
        if desc.is_accessor_descriptor() != current.is_accessor() {
            return Ok(false);
        }
        if current.is_accessor() {
            if let Some(get) = &desc.get
                && !same_value(get, &current.getter().unwrap_or(Value::Undefined))
            {
                return Ok(false);
            }
            if let Some(set) = &desc.set
                && !same_value(set, &current.setter().unwrap_or(Value::Undefined))
            {
                return Ok(false);
            }
        } else if let Some(writable) = desc.writable
            && writable != current.writable().unwrap_or(true)
        {
            return Ok(false);
        } else if let Some(value) = &desc.value
            && !same_value(value, &current.value().unwrap_or(Value::Undefined))
        {
            // The stored export value is a placeholder (the live binding is read
            // through the runtime); any explicit value differs from it.
            return Ok(false);
        }
        Ok(true)
    }

    /// ModuleNamespaceObjectCreate (spec 10.4.6.2): a non-extensible object
    /// with *null* prototype exposing only the (Phase 7) exports. `deferred`
    /// creates the import-defer form ([[Deferred]] = true).
    pub fn module_namespace_object_create(
        exports: Vec<PropertyKey>,
        deferred: bool,
    ) -> Result<Handle<JsObject>, JsError> {
        // The slots box is allocated before the wrapper; root it (and the
        // wrapper, across the `@@toStringTag` define) rather than leaving them
        // bare Rust temporaries.
        let mut roots = crate::heap::RootScope::new();
        let slots_handle = Handle::new(ModuleNamespaceSlots { exports, deferred });
        roots.root_box(slots_handle);
        let object = Handle::new(Self {
            id: next_object_id(),
            kind: ObjectKind::ModuleNamespace(slots_handle),
            realm: Cell::new(realm_for(None)),
            array_dense: Cell::new(None),
            typed_array: Cell::new(None),
            prototype: Cell::new(None),
            map: Cell::new(Some(canonical_empty_map(None))),
            in_fields: [const { Cell::new(Value::uninitialized()) }; INLINE_FIELDS],
            extensible: Cell::new(false),
            immutable_prototype: Cell::new(false),
            generation: Cell::new(0),
            named_version: Cell::new(0),
            store_chain_clean: Cell::new(0),
            is_prototype: Cell::new(false),
            dictionary: RefCell::new(None),
            props_len: Cell::new(0),
            props_deferred: Cell::new(false),
            slot_values: Cell::new(None),
            ext: Cell::new(None),
            self_handle: Cell::new(None),
            function_self: Cell::new(None),
        });
        roots.root_box(object);
        Self::link_self_handle(&object);
        // spec 26.3.1: `@@toStringTag` is an own data property ("Module", or
        // "Deferred Module" for the deferred form, non-writable,
        // non-enumerable, non-configurable); it is not part of [[Exports]],
        // so it is stored as an ordinary property.
        let slots = match &object.kind {
            ObjectKind::ModuleNamespace(slots) => slots,
            _ => unreachable!(),
        };
        object.with_property_vector_mut(|props| {
            props.push((
                PropertyKey::Symbol(well_known("toStringTag")),
                Property::data(
                    Value::String(Handle::new(Self::namespace_tag_value(slots))),
                    false,
                    false,
                    false,
                ),
            ));
        });
        // The tag string is young while `object` may already have been promoted
        // by one of the per-allocation collections above; the raw vector push
        // bypasses the store barrier, so record the edge explicitly.
        crate::heap::write_barrier_box(&*object);
        Ok(object)
    }

    /// CreateMappedArgumentsObject (spec 10.4.4.2). `make_getter`/`make_setter`
    /// build the native functions that read/write a formal parameter binding
    /// (MakeArgGetter/MakeArgSetter); the runtime supplies closures over the
    /// parameter environment at call time (Phase 7).
    pub fn mapped_arguments_object_create(
        prototype: Option<Handle<JsObject>>,
        func: Value,
        formals: &[JsString],
        args: &[Value],
        make_getter: impl Fn(&JsString) -> Value,
        make_setter: impl Fn(&JsString) -> Value,
    ) -> Result<Handle<JsObject>, JsError> {
        // spec 10.4.4.2 steps 18-24: the parameter map; the last parameter of a
        // duplicated name wins the mapping, and only passed arguments map.
        // Resolve the entries before allocating: a mapped arguments object
        // whose formals map nothing needs no parameter-map object at all.
        let mut mapped_names: Vec<JsString> = Vec::new();
        let mut mapped_entries: Vec<(usize, &JsString)> = Vec::new();
        let mut index = formals.len() as isize - 1;
        while index >= 0 {
            let name = &formals[index as usize];
            if !mapped_names.contains(name) {
                mapped_names.push(name.clone());
                if (index as usize) < args.len() {
                    mapped_entries.push((index as usize, name));
                }
            }
            index -= 1;
        }
        // `map` lives inside the arguments object's slots only after the object
        // is built, and that construction resolves the canonical empty map (a
        // GC allocation); the object itself is then a bare handle across the
        // getter/setter creation and the property defines.
        let mut roots = crate::heap::RootScope::new();
        if let Some(prototype) = prototype {
            roots.root_box(prototype);
        }
        roots.root_value(func);
        let map = if mapped_entries.is_empty() {
            None
        } else {
            let map = JsObject::ordinary_object_create(None);
            roots.root_box(map);
            Some(map)
        };
        let slots_handle = Handle::new(ArgumentsSlots {
            parameter_map: map,
            mapped: true,
            env: None,
            formals: formals.to_vec(),
        });
        roots.root_box(slots_handle);
        let obj = Handle::new(Self {
            id: next_object_id(),
            kind: ObjectKind::Arguments(slots_handle),
            realm: Cell::new(realm_for(prototype)),
            array_dense: Cell::new(None),
            typed_array: Cell::new(None),
            prototype: Cell::new(prototype),
            map: Cell::new(Some(canonical_arguments_empty_map(prototype))),
            in_fields: [const { Cell::new(Value::uninitialized()) }; INLINE_FIELDS],
            extensible: Cell::new(true),
            immutable_prototype: Cell::new(false),
            generation: Cell::new(0),
            named_version: Cell::new(0),
            store_chain_clean: Cell::new(0),
            is_prototype: Cell::new(false),
            dictionary: RefCell::new(None),
            props_len: Cell::new(0),
            props_deferred: Cell::new(false),
            slot_values: Cell::new(None),
            ext: Cell::new(None),
            self_handle: Cell::new(None),
            function_self: Cell::new(None),
        });
        Self::link_self_handle(&obj);
        roots.root_box(obj);
        // spec steps 15-16 (index properties, length) and step 26 (the mapped
        // `callee` data property). The object is fresh and the parameter map
        // has no entries yet, so these defines skip the [[DefineOwnProperty]]
        // mapping hooks.
        if !obj.adopt_arguments_fields(args, func) {
            for (index, value) in args.iter().enumerate() {
                let key = PropertyKey::from_index(index as u64);
                if !obj.fresh_arguments_data_define(&key, *value, true, true, true) {
                    obj.define_property_key(&key, &PropertyDescriptor::data(*value))?;
                }
            }
            let length_key = PropertyKey::String(length_atom());
            let length_value = Value::Number(args.len() as f64);
            if !obj.fresh_arguments_data_define(&length_key, length_value, true, false, true) {
                obj.define_property_key(
                    &length_key,
                    &PropertyDescriptor {
                        value: Some(length_value),
                        writable: Some(true),
                        get: None,
                        set: None,
                        enumerable: Some(false),
                        configurable: Some(true),
                    },
                )?;
            }
            // spec step 26: `callee` is an ordinary data property on the mapped
            // form; @@iterator is joined by the runtime (it needs the realm's
            // %Array.prototype.values%, which crux cannot name).
            let callee_key = PropertyKey::String(callee_atom());
            if !obj.fresh_arguments_data_define(&callee_key, func, true, false, true) {
                obj.define_property_key(
                    &callee_key,
                    &PropertyDescriptor {
                        value: Some(func),
                        writable: Some(true),
                        get: None,
                        set: None,
                        enumerable: Some(false),
                        configurable: Some(true),
                    },
                )?;
            }
        }
        // spec steps 18-24: the parameter map is populated after every
        // object-level property define, so it has no entries while those
        // define (the fresh-define contract requires an unmapped key).
        if let Some(map) = map.as_ref() {
            for (index, name) in mapped_entries.iter() {
                let name: &JsString = name;
                let getter = make_getter(name);
                roots.root_value(getter);
                let setter = make_setter(name);
                roots.root_value(setter);
                map.define_property_key(
                    &PropertyKey::from_index(*index as u64),
                    &PropertyDescriptor {
                        value: None,
                        writable: None,
                        get: Some(getter),
                        set: Some(setter),
                        enumerable: Some(false),
                        configurable: Some(true),
                    },
                )?;
            }
        }
        Ok(obj)
    }

    /// CreateUnmappedArgumentsObject (spec 10.4.4.9): an ordinary object
    /// with index properties and `length`, plus a throwing `callee` accessor;
    /// @@iterator is attached by the runtime (it needs the realm's
    /// %Array.prototype.values%, which crux cannot name).
    pub fn unmapped_arguments_object_create(
        prototype: Option<Handle<JsObject>>,
        args: &[Value],
        thrower: Value,
    ) -> Result<Handle<JsObject>, JsError> {
        let mut roots = crate::heap::RootScope::new();
        if let Some(prototype) = prototype {
            roots.root_box(prototype);
        }
        roots.root_value(thrower);
        let slots_handle = Handle::new(ArgumentsSlots {
            parameter_map: None,
            mapped: false,
            env: None,
            formals: Vec::new(),
        });
        roots.root_box(slots_handle);
        let obj = Handle::new(Self {
            id: next_object_id(),
            kind: ObjectKind::Arguments(slots_handle),
            realm: Cell::new(realm_for(prototype)),
            array_dense: Cell::new(None),
            typed_array: Cell::new(None),
            prototype: Cell::new(prototype),
            map: Cell::new(Some(canonical_arguments_empty_map(prototype))),
            in_fields: [const { Cell::new(Value::uninitialized()) }; INLINE_FIELDS],
            extensible: Cell::new(true),
            immutable_prototype: Cell::new(false),
            generation: Cell::new(0),
            named_version: Cell::new(0),
            store_chain_clean: Cell::new(0),
            is_prototype: Cell::new(false),
            dictionary: RefCell::new(None),
            props_len: Cell::new(0),
            props_deferred: Cell::new(false),
            slot_values: Cell::new(None),
            ext: Cell::new(None),
            self_handle: Cell::new(None),
            function_self: Cell::new(None),
        });
        Self::link_self_handle(&obj);
        roots.root_box(obj);
        if !obj.adopt_arguments_fields(args, Value::Undefined) {
            for (index, value) in args.iter().enumerate() {
                let key = PropertyKey::from_index(index as u64);
                if !obj.fresh_arguments_data_define(&key, *value, true, true, true) {
                    obj.define_property_key(&key, &PropertyDescriptor::data(*value))?;
                }
            }
            let length_key = PropertyKey::String(length_atom());
            let length_value = Value::Number(args.len() as f64);
            if !obj.fresh_arguments_data_define(&length_key, length_value, true, false, true) {
                obj.define_property_key(
                    &length_key,
                    &PropertyDescriptor {
                        value: Some(length_value),
                        writable: Some(true),
                        get: None,
                        set: None,
                        enumerable: Some(false),
                        configurable: Some(true),
                    },
                )?;
            }
        }
        // spec 10.4.4.9 step 7: `callee` is a throwing accessor; @@iterator is
        // joined by the runtime (it needs the realm's %Array.prototype.values%).
        let callee_key = PropertyKey::String(callee_atom());
        obj.define_property_key(
            &callee_key,
            &PropertyDescriptor {
                value: None,
                writable: None,
                get: Some(thrower),
                set: Some(thrower),
                enumerable: Some(false),
                configurable: Some(false),
            },
        )?;
        Ok(obj)
    }

    /// Validate the canonical index storage of an arguments object with no
    /// parameter map and return its readable index count and the storage those
    /// values live in. A mapped parameter map, a deleted or redefined index,
    /// an added or reordered descriptor, a hole, or a non-writable length
    /// declines so the caller takes the spec [[Get]] path.
    fn arguments_fast_state(&self) -> Option<(usize, ArgumentsFastStorage)> {
        let ObjectKind::Arguments(slots) = &self.kind else {
            return None;
        };
        if slots.parameter_map.is_some() {
            return None;
        }
        let mapped = slots.is_mapped();
        if self.props_deferred.get() {
            let map = self.map.get()?;
            // The canonical Arguments layouts this fast path pins are all data
            // descriptors, where slot == ordinal. Any accessor descriptor shifts
            // the slots past its ordinal; decline and let the exact path run.
            if map.slot_count() != map.descriptor_count() {
                return None;
            }
            let len_ord = map.find_ordinal(&length_key())?;
            if !self.property_vector_is_empty() {
                return None;
            }
            if !map.attrs_at(len_ord).is_some_and(|attrs| attrs.writable()) {
                return None;
            }
            let length_value = self.slot_value(len_ord)?;
            let length = arguments_fast_length(length_value)?;
            if length != len_ord {
                return None;
            }
            for index in 0..len_ord {
                let (key, _, _attrs) = map.descriptor_at(index)?;
                if key != PropertyKey::from_index(index as u64) || !self.field_written(index) {
                    return None;
                }
            }
            let tail_start = len_ord + 1;
            let tail_len = map.descriptor_count().saturating_sub(tail_start);
            if mapped {
                if !(1..=2).contains(&tail_len) {
                    return None;
                }
                let (key, _, _) = map.descriptor_at(tail_start)?;
                if key != PropertyKey::String(callee_atom()) || !self.field_written(tail_start) {
                    return None;
                }
                if tail_len == 2 {
                    let (key, _, _) = map.descriptor_at(tail_start + 1)?;
                    if !is_well_known_iterator_key(&key) || !self.field_written(tail_start + 1) {
                        return None;
                    }
                }
            } else {
                if tail_len > 1 {
                    return None;
                }
                if tail_len == 1 {
                    let (key, _, _) = map.descriptor_at(tail_start)?;
                    if !is_well_known_iterator_key(&key) || !self.field_written(tail_start) {
                        return None;
                    }
                }
            }
            return Some((length, ArgumentsFastStorage::DeferredFields));
        }
        // Dictionary-mode canonical layouts: the unmapped form keeps its
        // throwing `callee` accessor after `length`; the mapped zero-formal
        // form carries its data callee; either may have @@iterator appended.
        // The property vector is authoritative, so validate it directly.
        self.with_property_vector(|props| {
            let props_len = props.len();
            let mut len_ord = 0usize;
            while len_ord < props_len {
                let (key, property) = props.get(len_ord)?;
                if *key == PropertyKey::from_index(len_ord as u64) && property.is_data() {
                    len_ord += 1;
                } else {
                    break;
                }
            }
            if props_len != len_ord + 2 && props_len != len_ord + 3 {
                return None;
            }
            let (length_key_stored, length_property) = props.get(len_ord)?;
            if *length_key_stored != length_key() {
                return None;
            }
            let PropertyKind::Data {
                value: length_value,
                writable,
            } = &length_property.kind
            else {
                return None;
            };
            if !*writable {
                return None;
            }
            let length = arguments_fast_length(*length_value)?;
            if length != len_ord {
                return None;
            }
            let (callee_key_stored, callee_property) = props.get(len_ord + 1)?;
            if *callee_key_stored != PropertyKey::String(callee_atom()) {
                return None;
            }
            if mapped {
                let PropertyKind::Data { writable, .. } = &callee_property.kind else {
                    return None;
                };
                if !*writable || callee_property.enumerable || !callee_property.configurable {
                    return None;
                }
            } else if !callee_property.is_accessor() {
                return None;
            }
            if props_len == len_ord + 3 {
                let (iterator_key, iterator_property) = props.get(len_ord + 2)?;
                if !is_well_known_iterator_key(iterator_key) || iterator_property.enumerable {
                    return None;
                }
                let PropertyKind::Data {
                    writable: iterator_writable,
                    ..
                } = &iterator_property.kind
                else {
                    return None;
                };
                if !*iterator_writable || !iterator_property.configurable {
                    return None;
                }
            }
            Some((length, ArgumentsFastStorage::MaterializedVector))
        })
    }

    fn arguments_fast_values_into(
        &self,
        storage: ArgumentsFastStorage,
        length: usize,
        out: &mut Vec<Value>,
    ) -> bool {
        match storage {
            ArgumentsFastStorage::DeferredFields => {
                for index in 0..length {
                    let Some(value) = self.slot_value(index) else {
                        return false;
                    };
                    out.push(value);
                }
                true
            }
            ArgumentsFastStorage::MaterializedVector => self.with_property_vector(|props| {
                for index in 0..length {
                    let Some((_, property)) = props.get(index) else {
                        return false;
                    };
                    let Some(value) = property.value() else {
                        return false;
                    };
                    out.push(value);
                }
                true
            }),
        }
    }

    /// Validate the fast-read layout without mutating any output.
    pub fn arguments_fast_read(&self) -> Option<ArgumentsFastRead> {
        let (length, storage) = self.arguments_fast_state()?;
        Some(ArgumentsFastRead { length, storage })
    }

    /// Append the values captured by a validated [`ArgumentsFastRead`].
    pub fn arguments_fast_extend_read(
        &self,
        read: ArgumentsFastRead,
        out: &mut Vec<Value>,
    ) -> bool {
        self.arguments_fast_values_into(read.storage, read.length, out)
    }

    /// The own indexed values of an arguments object whose indices are plain
    /// data properties (no mapped parameter bindings), for
    /// CreateListFromArrayLike / `Function.prototype.apply` fast paths.
    ///
    /// Returns `None` when the spec [[Get]] path must run: a mapped parameters
    /// object, an accessor or missing element, or a `length` that is not a
    /// non-negative integer within the caller's cap. No GC allocation occurs
    /// here (the Vec and interner memo may allocate Rust memory), so the
    /// returned values need only be rooted by the caller before its next GC
    /// allocation.
    pub fn arguments_fast_list(&self) -> Option<Vec<Value>> {
        let read = self.arguments_fast_read()?;
        let mut values = Vec::with_capacity(read.length);
        if !self.arguments_fast_extend_read(read, &mut values) {
            return None;
        }
        Some(values)
    }

    /// Append the own indexed values of a simple arguments object directly to
    /// `out`, avoiding the per-call Vec of [`Self::arguments_fast_list`].
    /// Returns `Some(length)` when the fast state accepted; on `None` `out` is
    /// left unchanged. No GC allocation occurs here, so the values need only
    /// be rooted by the caller before its next GC allocation.
    pub fn arguments_fast_extend(&self, out: &mut Vec<Value>) -> Option<usize> {
        let base = out.len();
        let read = self.arguments_fast_read()?;
        out.reserve(read.length);
        if !self.arguments_fast_extend_read(read, out) {
            out.truncate(base);
            return None;
        }
        Some(read.length)
    }

    /// spec 7.3.10 IsExtensible.
    pub fn is_extensible(&self) -> Result<bool, JsError> {
        match &self.kind {
            ObjectKind::Proxy(slots) => crate::proxy::is_extensible(slots),
            ObjectKind::ModuleNamespace(_) => Ok(false),
            _ => Ok(self.extensible.get()),
        }
    }

    /// OrdinaryPreventExtensions (spec 10.1.5.2) with the proxy trap and the
    /// TypedArray override (spec 10.4.5.1).
    pub fn prevent_extensions(&self) -> Result<bool, JsError> {
        match &self.kind {
            ObjectKind::Proxy(slots) => return crate::proxy::prevent_extensions(slots),
            // A TypedArray backed by a resizable buffer can gain or lose
            // integer-indexed properties when the buffer is resized, and a
            // length-tracking view's indices move with the buffer, so
            // preventing extensions would violate the extensibility
            // invariants; only a fixed-length view of a fixed-length (or
            // shared) buffer is freezable (spec 10.4.5.1 +
            // IsTypedArrayFixedLength 10.4.5.15).
            ObjectKind::IntegerIndexed(slots) => {
                if slots.auto_length || (slots.buffer.is_resizable() && !slots.buffer.is_shared()) {
                    return Ok(false);
                }
            }
            ObjectKind::ModuleNamespace(_) => return Ok(true),
            _ => {}
        }
        self.extensible.set(false);
        Ok(true)
    }

    /// OrdinaryGetPrototypeOf (spec 10.1.1.1) with the exotic overrides.
    pub fn get_prototype_of(&self) -> Result<Option<Handle<JsObject>>, JsError> {
        match &self.kind {
            ObjectKind::Proxy(slots) => crate::proxy::get_prototype_of(slots),
            ObjectKind::ModuleNamespace(_) => Ok(None),
            _ => Ok(self.prototype.get()),
        }
    }

    /// OrdinaryGetPrototypeOf (spec 10.1.2.1): the prototype the shape records,
    /// with no class dispatch. A host class that defers to the ordinary method
    /// calls this.
    pub fn ordinary_get_prototype_of(&self) -> Result<Option<Handle<JsObject>>, JsError> {
        Ok(self.prototype.get())
    }

    /// OrdinarySetPrototypeOf (spec 10.1.2.2): no cycles, and no prototype
    /// change once non-extensible.
    pub fn set_prototype_of(&self, proto: Option<Handle<JsObject>>) -> Result<bool, JsError> {
        match &self.kind {
            ObjectKind::Proxy(slots) => return crate::proxy::set_prototype_of(slots, proto),
            // A module namespace never changes its prototype, but a
            // same-value `null` assignment succeeds (spec 10.4.6.2 + 9.4.7.1
            // SetImmutablePrototype: true when V is SameValue(current)).
            ObjectKind::ModuleNamespace(_) => return Ok(proto.is_none()),
            _ => {}
        }
        let current = self.get_prototype_of()?;
        let same = match (&current, &proto) {
            (Some(a), Some(b)) => Handle::ptr_eq(*a, *b),
            (None, None) => true,
            _ => false,
        };
        // spec 9.4.7: an immutable prototype exotic object (e.g.
        // %Object.prototype%) never changes its prototype; only a SameValue
        // assignment succeeds (SetImmutablePrototype, spec 9.4.7.1).
        if self.immutable_prototype.get() {
            return Ok(same);
        }
        if same {
            return Ok(true);
        }
        if !self.extensible.get() {
            return Ok(false);
        }
        if let Some(proto) = &proto {
            let mut ancestor = Some(*proto);
            while let Some(obj) = ancestor {
                if obj.id == self.id {
                    return Ok(false);
                }
                // spec 9.1.2.2 step 8c: the cycle scan stops at any object
                // whose [[GetPrototypeOf]] is not the ordinary internal
                // method (proxies, module namespace objects), since a proxy's
                // prototype can change at any time.
                match &obj.kind {
                    ObjectKind::Proxy(_) | ObjectKind::ModuleNamespace(_) => break,
                    _ => ancestor = obj.get_prototype_of()?,
                }
            }
        }
        mark_prototype(proto.as_ref());
        if let Some(proto) = proto {
            crate::heap::write_barrier_handle(self, proto);
        }
        self.prototype.set(proto);
        // A link reassignment can extend or replace the chain of every child
        // that cached a clean-chain verdict, and the new link may have had
        // index properties before it was registered, so invalidate them all.
        bump_epoch();
        self.bump_generation();
        Ok(true)
    }

    /// Sets the [[Prototype]] the shape records without running
    /// [[SetPrototypeOf]] (a built-in installing a prototype before exposure).
    /// No cycle or extensibility check; the caller owns that contract. Marking
    /// and cache invalidation match [`set_prototype_of`]'s tail.
    pub fn set_prototype(&self, prototype: Option<Handle<JsObject>>) {
        mark_prototype(prototype.as_ref());
        if let Some(prototype) = prototype {
            crate::heap::write_barrier_handle(self, prototype);
        }
        self.prototype.set(prototype);
        bump_epoch();
        self.bump_generation();
    }

    /// Mark this object as an immutable prototype exotic object (spec
    /// 9.4.7): its `[[SetPrototypeOf]]` accepts only a SameValue prototype.
    pub fn mark_immutable_prototype(&self) {
        self.immutable_prototype.set(true);
    }

    /// OrdinaryGetOwnProperty (spec 10.1.7.1) with exotic fallback: `None`
    /// when the object does not have an own property `key`.
    pub fn get_own_property(&self, key: &JsString) -> Result<Option<Property>, JsError> {
        self.get_own_property_key(&PropertyKey::from_js_string(key))
    }

    pub fn get_own_property_key(&self, key: &PropertyKey) -> Result<Option<Property>, JsError> {
        match &self.kind {
            ObjectKind::Proxy(slots) => crate::proxy::get_own_property(slots, key),
            ObjectKind::IntegerIndexed(slots) => typed_array_get_own_property(self, slots, key),
            ObjectKind::ModuleNamespace(slots) => {
                if slots.exports.contains(key) {
                    // spec 10.4.6.8: exported bindings appear as own data
                    // properties (writable, enumerable, non-configurable);
                    // the runtime reads the live binding value.
                    return Ok(Some(Property::data(Value::Undefined, true, true, false)));
                }
                if key == &Self::namespace_to_string_tag_key() {
                    return Ok(Some(Property::data(
                        Value::String(Handle::new(Self::namespace_tag_value(slots))),
                        false,
                        false,
                        false,
                    )));
                }
                self.ordinary_get_own_property(key)
            }
            ObjectKind::String(string) => match self.ordinary_get_own_property(key)? {
                Some(property) => Ok(Some(property)),
                None => Ok(string_get_own_property(string, key)),
            },
            ObjectKind::Arguments(slots) => {
                let Some(property) = self.ordinary_get_own_property(key)? else {
                    return Ok(None);
                };
                // spec 10.4.4.1 steps 3-6: mapped index properties reflect the
                // current parameter binding through the map's getter.
                if let Some(map) = slots.parameter_map.as_ref()
                    && map.has_own_property_key(key)?
                {
                    let value = map.get_key(key)?;
                    return match property.kind {
                        PropertyKind::Data { writable, .. } => Ok(Some(Property::data(
                            value,
                            writable,
                            property.enumerable,
                            property.configurable,
                        ))),
                        PropertyKind::Accessor { .. } => Ok(Some(property)),
                    };
                }
                Ok(Some(property))
            }
            ObjectKind::Host(ops) => match ops.get_own_property(self, key) {
                Some(result) => result.map(Some),
                None => self.ordinary_get_own_property(key),
            },
            _ => self.ordinary_get_own_property(key),
        }
    }

    /// OrdinaryGetOwnProperty with no exotic fallback: `None` when the object's
    /// own property table does not carry `key`, and never a host object's
    /// `HostOps` answer.
    ///
    /// This is the question V8's "real named property" API asks an object with an
    /// interceptor (`HasRealNamedProperty`, `GetRealNamedProperty`): the
    /// interceptor is skipped and the ordinary own property is what answers.
    pub fn ordinary_get_own_property(
        &self,
        key: &PropertyKey,
    ) -> Result<Option<Property>, JsError> {
        // Array fast paths: `length` is the cell while dense (the synthesized
        // canonical property), the `properties[0]` mirror after a spill; a
        // dense element at `index` is the buffer slot; no own index property
        // can exceed the current length. Both make sequential element fills
        // O(1) instead of O(n²).
        if let ObjectKind::Array(slots) = &self.kind {
            if is_length_key(key) {
                if slots.dense.get() {
                    return Ok(Some(Property::data(
                        Value::Number(slots.length.get()),
                        true,
                        false,
                        false,
                    )));
                }
                return self
                    .with_property_vector(|props| Ok(props.first().map(|(_, p)| p.clone())));
            }
            if let Some(index) = array_index_of(key) {
                let length = if slots.dense.get() {
                    slots.length.get()
                } else {
                    self.with_property_vector(|props| {
                        if let Some((_, length_prop)) = props.first()
                            && let PropertyKind::Data { value, .. } = &length_prop.kind
                        {
                            value.as_number().unwrap_or(f64::NAN)
                        } else {
                            f64::NAN
                        }
                    })
                };
                if (index as f64) >= length {
                    return Ok(None);
                }
                if slots.dense.get() {
                    // An in-range index is the buffer slot: a hole reads
                    // absent, a value the canonical w/e/c element.
                    let elements = slots.elements();
                    return Ok(elements
                        .get(index as usize)
                        .filter(|value| !value.is_hole())
                        .map(|value| Property::data(*value, true, true, true)));
                }
            }
        }
        Ok(self.ordinary_property_lookup(key))
    }

    /// Find the property slot for `key` — a lazy hash index for objects with
    /// enough properties, a linear scan otherwise. The index is rebuilt on
    /// the first lookup after a structural change (insert/delete); in-place
    /// value updates keep it valid.
    #[inline]
    fn ordinary_property_lookup(&self, key: &PropertyKey) -> Option<Property> {
        // Shape-backed: the map describes exactly the own properties and the
        // slots hold their values, so a descriptor hit IS the own property.
        // Serve it synthetically instead of converting to dictionary mode —
        // the point of the state is that presence/read consumers (a
        // literal's duplicate-key probe, a [[GetOwnProperty]] on a hot
        // constructed object) never pay to rebuild the vector. Only genuine
        // structural consumers (delete, redefinition, slot resolution) convert
        // to dictionary mode; enumeration reads the descriptors directly.
        if self.props_deferred.get() {
            let map = self.map.get()?;
            let ordinal = map.find_ordinal(key)?;
            let (_, slot, attrs) = map.descriptor_at(ordinal)?;
            if attrs.is_accessor() {
                let get = self.slot_value(slot);
                let set = self.slot_value(slot + 1);
                if get.is_none() && set.is_none() {
                    return None;
                }
                return Some(Property::accessor(
                    Some(get.unwrap_or(Value::Undefined)),
                    Some(set.unwrap_or(Value::Undefined)),
                    attrs.enumerable(),
                    attrs.configurable(),
                ));
            }
            let value = self.slot_value(slot)?;
            return Some(Property::data(
                value,
                attrs.writable(),
                attrs.enumerable(),
                attrs.configurable(),
            ));
        }
        const INDEX_THRESHOLD: usize = 16;
        self.with_property_vector(|props| {
            // A fresh object (a constructor's new `this` before its first store)
            // has no own properties — return without paying the property_index
            // RefCell borrow (the construct bench's `this.x =` hot path).
            if props.is_empty() {
                return None;
            }
            if props.len() >= INDEX_THRESHOLD {
                return props
                    .get(self.property_index_lookup(props, key)?)
                    .map(|(_, p)| p.clone());
            }
            match key {
                PropertyKey::String(atom) => {
                    let atom = *atom;
                    props.iter().find_map(|(name, property)| match name {
                        PropertyKey::String(stored) if *stored == atom => Some(property.clone()),
                        _ => None,
                    })
                }
                PropertyKey::Symbol(_) => props
                    .iter()
                    .find(|(name, _)| name == key)
                    .map(|(_, property)| property.clone()),
            }
        })
    }

    /// The property-vector slot of an own property, via the lazy index (or
    /// a linear scan below the threshold), without cloning the property.
    /// `None` when absent. Callers that cache a slot must re-validate it
    /// against the stored key afterwards (the index tracks structural
    /// changes, but value updates keep it valid).
    /// Ensure the object's own properties live in the dictionary vector,
    /// converting a shape-backed object if needed. The conversion keeps the
    /// generation so callers that snapshot a generation before caching a
    /// vector slot (the runtime's member and global cells) stay valid across
    /// it; map-keyed cells still invalidate through the dropped map.
    pub fn ensure_dictionary_storage(&self) {
        self.materialize_properties_preserving_generation();
    }

    pub fn property_slot(&self, key: &PropertyKey) -> Option<usize> {
        // A key absent from a shape-backed object has no vector slot, so do
        // not convert it: materializing drops the map, which is the key the
        // chain cache shares across fresh instances of one shape. A prototype
        // method read on every fresh receiver would otherwise materialize each
        // instance before `resolve_chain_cell` could record the shared cell.
        if self.props_deferred.get() {
            let map = self.map.get()?;
            let ordinal = map.find_ordinal(key)?;
            let (_, slot, attrs) = map.descriptor_at(ordinal)?;
            let present = if attrs.is_accessor() {
                self.slot_value(slot).is_some() || self.slot_value(slot + 1).is_some()
            } else {
                self.field_written(slot)
            };
            if !present {
                return None;
            }
        }
        // A slot is a vector position: a shape-backed object converts to
        // dictionary mode first (its own properties exist, so reporting None
        // would read as absent to the chain-cache walkers and slot recorders).
        // The conversion preserves the object's own keys/values/attrs, so it
        // keeps the generation: a chain-cell resolver snapshots a link's
        // generation before resolving its slot and would otherwise record a
        // stale link. Map-keyed cells still invalidate via the dropped map.
        self.materialize_properties_preserving_generation();
        const INDEX_THRESHOLD: usize = 16;
        self.with_property_vector(|props| {
            if props.len() >= INDEX_THRESHOLD {
                self.property_index_lookup(props, key)
            } else {
                props.iter().position(|(name, _)| name == key)
            }
        })
    }

    /// The number of entries in the dictionary property vector: 0 for a
    /// shape-backed object (its vector is empty and the map descriptors are
    /// authoritative). Callers that need a shape-backed object's descriptor
    /// count read the map directly.
    #[inline]
    pub fn own_property_count(&self) -> usize {
        if self.props_deferred.get() {
            0
        } else {
            self.property_vector_len()
        }
    }

    /// Read the dictionary-vector entry at `slot` without cloning its
    /// `Property`. Returns `None` when `slot` is out of range. Shape-backed
    /// objects have an empty vector, so every slot is out of range.
    pub fn with_property_at<R>(
        &self,
        slot: usize,
        f: impl FnOnce(&PropertyKey, &Property) -> R,
    ) -> Option<R> {
        self.with_property_vector(|props| props.get(slot).map(|(key, property)| f(key, property)))
    }

    /// The live data value and writability of the dictionary-vector entry at
    /// `slot`, when it holds `key` as a data property. Returns `None` for an
    /// out-of-range slot, a different stored key, or an accessor property.
    pub fn data_property_at(&self, slot: usize, key: &PropertyKey) -> Option<(Value, bool)> {
        self.with_property_vector(|props| {
            let (stored, property) = props.get(slot)?;
            if stored != key {
                return None;
            }
            match &property.kind {
                PropertyKind::Data { value, writable } => Some((*value, *writable)),
                PropertyKind::Accessor { .. } => None,
            }
        })
    }

    /// Visit the dictionary property vector as a slice without cloning or
    /// allocating. Shape-backed objects expose an empty slice (their own
    /// properties live in the map descriptors, not the vector).
    pub fn with_own_properties<R>(&self, f: impl FnOnce(&[(PropertyKey, Property)]) -> R) -> R {
        self.with_property_vector(|props| f(props))
    }

    /// Write `array[index]` — a canonical array index on a plain Array —
    /// without the full `[[Set]]` machinery. An existing own writable data
    /// element updates in place (the `[[Set]]` own-descriptor short-circuit
    /// never consults the chain); a missing element (a hole fill or a dense
    /// append) creates the own data property after checking that the
    /// prototype chain is all ordinary objects with no own property at
    /// `index` (an accessor anywhere would intercept the write, and a
    /// proxy's traps must run) — a dense append additionally requires a
    /// writable length. `Ok(None)` means the caller must fall back to the
    /// full `[[Set]]`.
    pub fn array_element_write(&self, index: u64, value: Value) -> Result<Option<()>, JsError> {
        // Dense growth / spill can allocate before the element is written; the
        // value is a Rust local across it (the `ArraySlots -> JsObject` audit
        // miss).
        let mut roots = crate::heap::RootScope::new();
        roots.root_value(value);
        let ObjectKind::Array(slots) = &self.kind else {
            return Ok(None);
        };
        if slots.dense.get() {
            return self.array_element_write_dense(slots, index, value);
        }
        // Spilled array: the generic properties path, unchanged.
        let key = PropertyKey::from_index(index);
        let Some(length) = self.with_property_vector(|props| {
            let (_, length_property) = props.first()?;
            let PropertyKind::Data {
                value: length_value,
                writable: length_writable,
            } = &length_property.kind
            else {
                return None;
            };
            let length = length_value.as_number()?;
            // A dense append grows the array, so the length must be writable.
            if !length_writable && (index as f64) >= length {
                return None;
            }
            Some(length)
        }) else {
            return Ok(None);
        };
        if (index as f64) < length
            && let Some(slot) = self.property_slot(&key)
        {
            // An existing own element: the [[Set]] own-descriptor
            // short-circuit updates a writable data element in place — no
            // chain consult.
            return self.with_property_vector_mut(|props| {
                if let Some((stored, property)) = props.get_mut(slot)
                    && *stored == key
                    && let PropertyKind::Data {
                        writable: true,
                        value: slot_value,
                        ..
                    } = &mut property.kind
                {
                    crate::heap::write_barrier(self, value);
                    *slot_value = value;
                    self.bump_generation();
                    return Ok(Some(()));
                }
                Ok(None)
            });
        }
        if (index as f64) > length {
            return Ok(None);
        }
        // No own element (a hole fill or the dense append): the prototype
        // chain must be clean and the array extensible. The cached verdict
        // covers only the chain, so the extensibility gate stays first (a
        // non-extensible array falls back regardless of the chain).
        if !self.extensible.get() {
            return Ok(None);
        }
        if !self.store_chain_clean_hit() && !self.store_chain_walk(index) {
            return Ok(None);
        }
        // Dense append (index == length): push the element and bump the
        // length in place, exactly like `array_define_own_property`'s fast
        // append — the guards (extensible, chain clean, index == length) are
        // already verified above, so the define machinery's re-interned
        // "length" key, descriptor completion, and last-entry re-checks are
        // skipped. An index of 2^32-1 would grow the length past the array
        // maximum (2^32-1): the define machinery's ArraySetLength throws a
        // RangeError there, so fall back.
        if (index as f64) == length && index <= 0xFFFF_FFFE {
            crate::heap::write_barrier(self, value);
            return self.with_property_vector_mut(|props| {
                let position = props.len();
                props.push((
                    key.clone(),
                    Property {
                        kind: PropertyKind::Data {
                            value,
                            writable: true,
                        },
                        enumerable: true,
                        configurable: true,
                    },
                ));
                self.property_index_insert(&key, position);
                if let Some((_, length_prop)) = props.first_mut()
                    && let PropertyKind::Data { value: slot, .. } = &mut length_prop.kind
                {
                    *slot = Value::Number((index + 1) as f64);
                }
                self.bump_generation();
                Ok(Some(()))
            });
        }
        if self.create_data_property_key(&key, value)? {
            Ok(Some(()))
        } else {
            Ok(None)
        }
    }

    /// The dense-buffer element write: in-place update / hole fill / append
    /// with no key atom, `Property` struct, or lazy index-map entry. The
    /// semantics are the [[Set]] fast path's exactly: an existing own
    /// writable element updates without a chain consult; a hole fill and the
    /// append verify the chain is clean (Slice 1b) and the array extensible;
    /// `index > length` falls back (the full [[Set]] grows via
    /// `array_define_own_property`).
    fn array_element_write_dense(
        &self,
        slots: &Handle<ArraySlots>,
        index: u64,
        value: Value,
    ) -> Result<Option<()>, JsError> {
        let length = slots.length.get();
        if (index as f64) < length {
            let mut elements = slots.elements_mut();
            let hole = !matches!(elements.get(index as usize), Some(v) if !v.is_hole());
            if hole {
                // A huge hole span (e.g. `a[2^31] = v` on a short array)
                // must not materialize billions of slots: fall back, and
                // `array_define_own_property` spills the buffer instead.
                if index as usize > elements.len() + DENSE_HOLE_SPILL_CAP {
                    return Ok(None);
                }
                drop(elements);
                // A hole fill creates an own property: the chain walk and
                // the extensibility gate run first.
                if !self.extensible.get() {
                    return Ok(None);
                }
                if !self.store_chain_clean_hit() && !self.store_chain_walk(index) {
                    return Ok(None);
                }
                let mut elements = slots.elements_mut();
                if elements.len() <= index as usize {
                    elements.resize(index as usize + 1, Value::hole());
                }
                crate::heap::write_barrier_element(&**slots, value, index);
                elements[index as usize] = value;
            } else {
                crate::heap::write_barrier_element(&**slots, value, index);
                elements[index as usize] = value;
            }
            self.bump_generation();
            return Ok(Some(()));
        }
        if (index as f64) > length {
            return Ok(None);
        }
        // Dense append (index == length): the array must be extensible, the
        // chain clean, and the growth within the array-index maximum (an
        // index of 2^32-1 would push the length past its limit — the define
        // machinery throws a RangeError there, so fall back).
        if index > 0xFFFF_FFFE || !self.extensible.get() {
            return Ok(None);
        }
        if !self.store_chain_clean_hit() && !self.store_chain_walk(index) {
            return Ok(None);
        }
        // The common exactly-at-the-end append writes through the compiled
        // append's cursor (`elem_ptr`/`elem_len`/`elem_cap`) instead of taking
        // the `elements_mut` guard — a borrow plus `sync`/`refresh` round trip
        // through the `RefCell` for one element. The length cell is the only
        // dense length store: every reader consults the cell while dense
        // (`ordinary_get_own_property`, `has_own_index_property`,
        // `array_own_property_keys`, `array_length_dense`) and
        // `spill_dense_array` materializes the true length into the vector
        // when leaving dense mode.
        let len = slots.elem_len.get();
        if index as usize == len && len < slots.elem_cap.get() {
            crate::heap::write_barrier_element(&**slots, value, index);
            // SAFETY: the cursor is refreshed on every safe mutation of the
            // buffer, and `len < elem_cap` puts the slot inside the live
            // allocation. `Value` is `Copy`.
            unsafe { *slots.elem_ptr.get().add(len) = value };
            slots.elem_len.set(len + 1);
        } else {
            crate::heap::write_barrier_element(&**slots, value, index);
            let mut elements = slots.elements_mut();
            // The buffer can be shorter than `length` — a length grow past the
            // buffer (`a.length = N` on a short array) leaves trailing holes —
            // so the element lands at its real index (`length`), materializing
            // the intervening holes. A huge gap spills (mirrors the hole-fill
            // guard above).
            if index as usize > elements.len() + DENSE_HOLE_SPILL_CAP {
                return Ok(None);
            }
            if elements.len() < index as usize {
                elements.resize(index as usize, Value::hole());
            }
            elements.push(value);
        }
        slots.length.set(length + 1.0);
        self.bump_generation();
        Ok(Some(()))
    }

    /// Keep the non-dense `length` entry (always `properties[0]` after a
    /// spill, and for every generic Array) in sync with a length change. A
    /// dense Array has no `length` entry in its property vector — the
    /// `ArraySlots.length` cell is its only length store — so this is a
    /// no-op while dense and must never touch the first named property.
    fn write_length_mirror(&self, length: f64) {
        let ObjectKind::Array(slots) = &self.kind else {
            return;
        };
        if slots.dense.get() || self.property_vector_is_empty() {
            return;
        }
        self.with_property_vector_mut(|props| {
            if let Some((stored_key, length_prop)) = props.first_mut()
                && is_length_key(stored_key)
                && let PropertyKind::Data { value: slot, .. } = &mut length_prop.kind
            {
                *slot = Value::Number(length);
            }
        });
    }

    /// The current length of a dense Array as a `u64` — the cell, not a
    /// property read. `None` when the object is not a dense Array (a spilled
    /// Array or a non-Array reads its length through the generic property
    /// machinery).
    pub fn array_length_dense(&self) -> Option<u64> {
        match &self.kind {
            ObjectKind::Array(slots) if slots.dense.get() => Some(slots.length.get() as u64),
            _ => None,
        }
    }

    /// The dense element at `index`, when `self` is a dense Array whose
    /// materialized buffer holds it (`None` for a hole or a non-dense
    /// receiver — callers gate on [`JsObject::array_length_dense`] first).
    pub fn dense_element(&self, index: u64) -> Option<Value> {
        let ObjectKind::Array(slots) = &self.kind else {
            return None;
        };
        let elements = slots.elements();
        elements
            .get(index as usize)
            .copied()
            .filter(|value| !value.is_hole())
    }

    /// The dense `Array.prototype.pop` fast path: a dense Array whose last
    /// slot holds an own data element pops by truncation — read the element,
    /// truncate the buffer, and sync the length cell (the spec's
    /// [[Delete]] + Set(length) collapse to one truncate for an own dense
    /// element; an empty dense Array's Set(length, 0) is a no-op, so
    /// `undefined` returns directly). Returns `Ok(None)` when the receiver
    /// cannot be served densely — not a dense Array, or the last slot is a
    /// hole, whose [[Get]] must consult the prototype chain — and the caller
    /// runs the exact machinery. Never mutates on the `None` path.
    pub fn array_pop_dense(&self) -> Result<Option<Value>, JsError> {
        let ObjectKind::Array(slots) = &self.kind else {
            return Ok(None);
        };
        if !slots.dense.get() {
            return Ok(None);
        }
        let length = slots.length.get();
        if length <= 0.0 {
            return Ok(Some(Value::Undefined));
        }
        let index = (length - 1.0) as u64;
        let value = {
            let elements = slots.elements();
            match elements.get(index as usize) {
                Some(value) if !value.is_hole() => Some(*value),
                _ => None,
            }
        };
        let Some(value) = value else {
            return Ok(None);
        };
        slots.elements_mut().truncate(index as usize);
        slots.length.set(index as f64);
        self.write_length_mirror(index as f64);
        self.bump_generation();
        Ok(Some(value))
    }

    /// Reverse the elements of a fully-populated dense Array in place, or
    /// `None` when the exact `Array.prototype.reverse` machinery must run (a
    /// non-array or spilled receiver, a fractional/negative length, or any hole
    /// in the populated range — a hole makes the swap consult the prototype
    /// chain). Exposed for the compiled intrinsic.
    pub fn array_reverse_dense(&self) -> Option<()> {
        let ObjectKind::Array(slots) = &self.kind else {
            return None;
        };
        if !slots.dense.get() {
            return None;
        }
        let length = slots.length.get();
        if !length.is_finite() || length < 0.0 || length.fract() != 0.0 {
            return None;
        }
        let n = length as usize;
        {
            let elements = slots.elements();
            if elements.len() < n || elements[..n].iter().any(|value| value.is_hole()) {
                return None;
            }
        }
        slots.elements_mut()[..n].reverse();
        // The values moved: a minor's dirty bound must cover the whole buffer
        // (a young element can now sit below a previously recorded bound).
        slots.note_dirty_slot(0);
        self.bump_generation();
        Some(())
    }

    /// Materialize the dense buffer into `properties` and drop dense mode:
    /// the array then behaves exactly like the generic properties path, so
    /// the buffer is a fast path, never a second implementation. Spills are
    /// rare (a non-w/e/c element define, a non-writable length define) and
    /// O(n); while dense the element attributes are always the canonical
    /// w/e/c data, which is what the materialized entries restore.
    fn spill_dense_array(&self, slots: &Handle<ArraySlots>, reason: &'static str) {
        if !slots.dense.get() {
            return;
        }
        if *SPILL_TRACE.get_or_init(|| std::env::var_os("SLAG_JIT_SPILL_TRACE").is_some()) {
            eprintln!(
                "dense-spill obj={} reason={reason} elem_len={} elems={} length={}",
                self.id,
                slots.elem_len.get(),
                slots.elements().len(),
                slots.length.get()
            );
        }
        let length = slots.length.get();
        // While dense, `properties` holds only named (non-index) entries — no
        // `length` entry. Build the spilled vector with the canonical length
        // entry first, then the present buffer elements in ascending index
        // order, then the named entries in insertion order. The buffer stays
        // on the array while the rebuild allocates so its elements stay traced.
        self.with_property_vector_mut(|props| {
            let mut rebuilt = SmallProps::new();
            rebuilt.push((
                length_key(),
                Property::data(Value::Number(length), true, false, false),
            ));
            {
                let elements = slots.elements();
                for (i, element) in elements.iter().enumerate() {
                    if !element.is_hole() {
                        crate::heap::write_barrier(self, *element);
                        rebuilt.push((
                            PropertyKey::from_index(i as u64),
                            Property::data(*element, true, true, true),
                        ));
                    }
                }
            }
            for (name, property) in props.iter() {
                rebuilt.push((name.clone(), property.clone()));
            }
            *props = rebuilt;
        });
        slots.elements_mut().clear();
        slots.dense.set(false);
        self.array_dense.set(None);
        self.clear_property_index();
        self.bump_generation();
    }

    /// TypedArray element read by numeric index (no key-string parse): the
    /// runtime's computed fast path for a Number key. An invalid index
    /// (incl. a detached buffer) reads *undefined* without the chain (spec
    /// 10.4.7.5), so the fast path covers every Number key on a typed array.
    pub fn typed_array_element_get(
        &self,
        slots: &TypedArraySlots,
        index: u64,
    ) -> Result<Value, JsError> {
        if typed_array_element_in_bounds(slots, index) {
            let mut bytes = [0u8; crate::typed_array::MAX_ELEMENT_SIZE];
            let size = element_bytes_into(slots, index, &mut bytes)?;
            crate::typed_array::decode_element(slots.element_type, &bytes[..size], 0)
        } else {
            Ok(Value::Undefined)
        }
    }

    /// TypedArray element write by numeric index (no key-string parse); the
    /// receiver is the typed array itself (the runtime's computed fast
    /// path). IntegerIndexedElementSet semantics: the value coerces before
    /// the index check, and an invalid index on the live buffer reports
    /// success (spec 10.4.7.6).
    pub fn typed_array_element_set(
        &self,
        slots: &TypedArraySlots,
        index: u64,
        value: Value,
    ) -> Result<bool, JsError> {
        if slots.buffer.is_immutable() {
            return Err(JsError::new(
                ErrorKind::TypeError,
                "TypedArray buffer is immutable".into(),
            ));
        }
        let mut bytes = [0u8; crate::typed_array::MAX_ELEMENT_SIZE];
        let size = crate::typed_array::encode_element_into(slots.element_type, &value, &mut bytes)?;
        if typed_array_element_in_bounds(slots, index) {
            write_element_bytes(slots, index, &bytes[..size])?;
        }
        Ok(true)
    }

    /// The `fill` builtin's fast path (spec 25.2.3.9 step 14): write the
    /// pre-encoded element `bytes` to every element in `start..end`. The
    /// caller coerced the value once and validated the view (live, in
    /// bounds, writable) after the coercion, so the writes need no
    /// per-element re-encode, key-string conversion, or index check.
    pub fn typed_array_fill_encoded(
        &self,
        slots: &TypedArraySlots,
        start: u64,
        end: u64,
        bytes: &[u8],
    ) -> Result<(), JsError> {
        let element_size = slots.element_type.size();
        let base = slots.byte_offset;
        for index in start..end {
            slots
                .buffer
                .write(base + index as usize * element_size, bytes)?;
        }
        Ok(())
    }

    /// Parse-free own-property check for a canonical array index, used by
    /// `array_element_write`'s prototype-chain walk. The generic
    /// `get_own_property_key` re-parses the index string through the
    /// interner (`lookup` misses the thread-local memo on every distinct
    /// index), which dominated dense appends on chained arrays. For an
    /// Ordinary/Array link the check is the Array length shortcut (no own
    /// index property can exceed the length) plus an atom-compare store
    /// lookup — `from_index` returns the same memoized canonical atom the
    /// caller's key holds.
    fn has_own_index_property(&self, index: u64) -> bool {
        if let ObjectKind::Array(slots) = &self.kind {
            let length = if slots.dense.get() {
                slots.length.get()
            } else {
                self.with_property_vector(|props| {
                    if let Some((_, length_prop)) = props.first()
                        && let PropertyKind::Data { value, .. } = &length_prop.kind
                    {
                        value.as_number().unwrap_or(f64::NAN)
                    } else {
                        f64::NAN
                    }
                })
            };
            if (index as f64) >= length {
                return false;
            }
            if slots.dense.get() {
                return slots
                    .elements
                    .borrow()
                    .get(index as usize)
                    .is_some_and(|value| !value.is_hole());
            }
            return self
                .ordinary_property_lookup(&PropertyKey::from_index(index))
                .is_some();
        }
        self.ordinary_property_lookup(&PropertyKey::from_index(index))
            .is_some()
    }

    /// Whether `name` is an own property of this object: a plain scan of the
    /// property vector — no key-string parse, no lazy-index build. The
    /// typed-array `length` fast path uses this to detect an own `length`
    /// shadowing the %TypedArray%.prototype accessor (spec OrdinaryGet, a
    /// define-created own property must win over the slots length).
    #[inline]
    pub fn has_own_property_atom(&self, name: AtomId) -> bool {
        // A dense Array synthesizes `length` from its slots cell; the vector
        // holds named properties only, so the scan below would miss it.
        if let ObjectKind::Array(slots) = &self.kind
            && slots.dense.get()
            && name == length_atom()
        {
            return true;
        }
        // Shape-backed: the map describes exactly the own properties, so a
        // descriptor hit IS an own property (the vector scan below would
        // wrongly report none on the empty vector). Serve presence from the
        // map instead of converting to dictionary mode — the typed-array and
        // chain callers probe presence on hot read paths.
        if self.props_deferred.get() {
            let Some(map) = self.map.get() else {
                return false;
            };
            let Some(ord) = map.find_atom(name) else {
                return false;
            };
            // A descriptor is an own property only once its field is
            // written: a constructor-presize descriptor the body skipped is
            // a hole (absent), never an own property.
            return self.field_written(ord);
        }
        // The lock-free mirror is exact for the non-deferred vector, so an
        // empty vector (fresh objects, typed arrays) skips the `RefCell`
        // borrow and scan on the hot presence probes.
        if self.property_vector_is_empty() {
            return false;
        }
        self.with_property_vector(|props| {
            props
                .iter()
                .any(|(stored, _)| matches!(stored, PropertyKey::String(atom) if *atom == name))
        })
    }

    /// Re-validate the cached "chain is clean for index stores" verdict
    /// (see `store_chain_clean`): the recorded epoch is still the live
    /// elements-protector epoch, so no registered prototype gained an index
    /// property and no prototype link was reassigned since the walk. One
    /// load + compare, where the walk pays a property lookup per link.
    fn store_chain_clean_hit(&self) -> bool {
        let recorded = self.store_chain_clean.get();
        recorded != 0 && recorded == prototype_epoch()
    }

    /// The per-index chain walk for `array_element_write` (semantics
    /// unchanged): every link Ordinary/Array with no own index property at
    /// `index`; `false` (the store falls back) on an exotic link or an own
    /// index property. On a clean walk, caches the verdict when the chain
    /// is exactly two links holding no index-keyed own property at all —
    /// the verdict is then valid for every index, not just the one walked
    /// (a link with an index-keyed prop at a different index would
    /// otherwise slip past a later hit).
    fn store_chain_walk(&self, index: u64) -> bool {
        let mut links: [Option<Handle<JsObject>>; 2] = [None, None];
        let mut count = 0usize;
        let mut probe = self.prototype.get();
        while let Some(link) = probe {
            if !matches!(link.kind, ObjectKind::Ordinary | ObjectKind::Array(_)) {
                return false;
            }
            if link.has_own_index_property(index) {
                return false;
            }
            if count < links.len() {
                links[count] = Some(link);
            }
            count += 1;
            probe = link.prototype.get();
        }
        if count == links.len()
            && let [Some(first), Some(second)] = links
            && !first.has_index_keyed_own_property()
            && !second.has_index_keyed_own_property()
        {
            self.store_chain_clean.set(prototype_epoch());
        }
        true
    }

    /// Whether any own property is keyed by a canonical array-index string
    /// — `store_chain_walk`'s record gate, which extends the walk's
    /// single-index check to every index. `true` when the store is too
    /// large to scan cheaply: the caller then skips caching, and the walk
    /// stays the (correct) fallback.
    fn has_index_keyed_own_property(&self) -> bool {
        // A dense Array's index properties live in the buffer, not props
        // (the scan below would miss them and wrongly certify the chain).
        if let ObjectKind::Array(slots) = &self.kind
            && slots.dense.get()
        {
            return slots.elements().iter().any(|value| !value.is_hole());
        }
        // Shape-backed: the vector is empty while deferred, but the map
        // describes every own key — an index-keyed descriptor is an
        // index-keyed own property (a chain-clean verdict must not treat it
        // as absent just because the scan has nothing to scan).
        if self.props_deferred.get() {
            let Some(map) = self.map.get() else {
                return false;
            };
            for i in 0..map.descriptor_count() {
                if let Some((key, _, _)) = map.descriptor_at(i)
                    && matches!(
                        key,
                        PropertyKey::String(id)
                            if canonical_index(&PropertyKey::String(id)).is_some()
                    )
                {
                    return true;
                }
            }
            return false;
        }
        const SCAN_CAP: usize = 64;
        self.with_property_vector(|props| {
            if props.len() > SCAN_CAP {
                return true;
            }
            props.iter().any(|(name, _)| {
                matches!(
                    name,
                    PropertyKey::String(id) if canonical_index(&PropertyKey::String(*id)).is_some()
                )
            })
        })
    }

    /// spec 7.3.12 HasOwnProperty.
    pub fn has_own_property(&self, key: &JsString) -> Result<bool, JsError> {
        self.has_own_property_key(&PropertyKey::from_js_string(key))
    }

    pub fn has_own_property_key(&self, key: &PropertyKey) -> Result<bool, JsError> {
        // TypedArray and module namespace elements are virtual: HasOwnProperty
        // checks the index/export directly instead of going through
        // [[GetOwnProperty]] (whose element access is a Phase 12 concern).
        match &self.kind {
            ObjectKind::IntegerIndexed(slots) => {
                if let Some(index) = canonical_index(key) {
                    return Ok(typed_array_valid_index(slots, index));
                }
            }
            ObjectKind::ModuleNamespace(slots) => {
                return Ok(
                    slots.exports.contains(key) || key == &Self::namespace_to_string_tag_key()
                );
            }
            _ => {}
        }
        Ok(self.get_own_property_key(key)?.is_some())
    }

    /// spec 7.3.13 HasProperty: walks the prototype chain.
    pub fn has_property(&self, key: &JsString) -> Result<bool, JsError> {
        self.has_property_key(&PropertyKey::from_js_string(key))
    }

    pub fn has_property_key(&self, key: &PropertyKey) -> Result<bool, JsError> {
        // A proxy's [[HasProperty]] is the `has` trap, not an own-property
        // walk.
        if let ObjectKind::Proxy(slots) = &self.kind {
            return crate::proxy::has_property(slots, key);
        }
        if let ObjectKind::Host(ops) = &self.kind
            && let Some(result) = ops.has_property(self, key)
        {
            return result;
        }
        // The Integer-Indexed [[HasProperty]] intercepts canonical numeric
        // index strings: an invalid index reads *undefined*, so the property
        // is absent without consulting the prototype chain (spec 10.4.7.4).
        if let ObjectKind::IntegerIndexed(slots) = &self.kind
            && let Some(index) = canonical_index(key)
        {
            return Ok(typed_array_valid_index(slots, index));
        }
        if self.has_own_property_key(key)? {
            return Ok(true);
        }
        match self.get_prototype_of()? {
            Some(proto) => proto.has_property_key(key),
            None => Ok(false),
        }
    }

    /// OrdinaryGet (spec 10.1.8.3) with the object itself as receiver:
    /// data properties return their value; accessor properties invoke the
    /// getter with the real object handle.
    pub fn get(&self, key: &JsString) -> Result<Value, JsError> {
        self.get_key(&PropertyKey::from_js_string(key))
    }

    pub fn get_key(&self, key: &PropertyKey) -> Result<Value, JsError> {
        // Fast path: an own data property on a plain object — the receiver is
        // only meaningful to accessors and the arguments mapping, so skip
        // constructing it (and the exotic dispatch) entirely.
        if matches!(self.kind, ObjectKind::Ordinary | ObjectKind::Array(_))
            && let Some(property) = self.get_own_property_key(key)?
            && let PropertyKind::Data { value, .. } = property.kind
        {
            return Ok(value);
        }
        // The arguments exotic without a parameter map has no [[Get]] hook
        // beyond the ordinary own property; serve its data properties here
        // without constructing the receiver or running the exotic dispatch.
        if let ObjectKind::Arguments(slots) = &self.kind
            && slots.parameter_map.is_none()
            && let Some(property) = self.ordinary_get_own_property(key)?
            && let PropertyKind::Data { value, .. } = property.kind
        {
            return Ok(value);
        }
        self.get_with_receiver_key(key, self.self_value())
    }

    /// [[Get]] (P, Receiver) with the arguments-exotic mapping (spec 10.4.4.4).
    pub fn get_with_receiver_key(
        &self,
        key: &PropertyKey,
        receiver: Value,
    ) -> Result<Value, JsError> {
        match &self.kind {
            ObjectKind::Proxy(slots) => return crate::proxy::get(slots, key, receiver),
            ObjectKind::IntegerIndexed(slots) => {
                return typed_array_get(self, slots, key, receiver);
            }
            ObjectKind::ModuleNamespace(_) => {
                // Exported bindings read their live value through the runtime
                // (get_property_key dispatches direct namespace gets); a
                // namespace reached through a prototype chain returns the
                // stored placeholder (*undefined*).
                return Ok(Value::Undefined);
            }
            ObjectKind::Arguments(slots) => {
                if let Some(map) = slots.parameter_map.as_ref()
                    && map.has_own_property_key(key)?
                {
                    return map.get_key(key);
                }
            }
            ObjectKind::Host(ops) => {
                let phase = self.lookup_phase(&receiver);
                if let Some(result) = ops.get_with_phase(self, key, &receiver, phase) {
                    return result;
                }
            }
            _ => {}
        }
        ordinary_get(self, key, receiver)
    }

    /// OrdinarySet (spec 10.1.9.3) with the object itself as receiver.
    /// Non-writable properties and absent setters fail: silently when `throw`
    /// is false, with a TypeError when it is true.
    pub fn set(&self, key: &JsString, value: Value, throw: bool) -> Result<bool, JsError> {
        // Defining the property can allocate; `value` is a Rust local across it.
        let mut roots = crate::heap::RootScope::new();
        roots.root_value(value);
        self.set_key(&PropertyKey::from_js_string(key), value, throw)
    }

    pub fn set_key(&self, key: &PropertyKey, value: Value, throw: bool) -> Result<bool, JsError> {
        // Fast path: an existing writable data property on a plain object
        // writes in place — no receiver, no descriptor machinery (spec
        // 10.1.9.3 steps 3-4). Array `length` is excluded: its define
        // intercept validates the new value (a non-uint32 length throws).
        // Anything else falls through to the full path.
        if matches!(self.kind, ObjectKind::Ordinary | ObjectKind::Array(_))
            && !(matches!(self.kind, ObjectKind::Array(_)) && is_length_key(key))
        {
            if self.deferred_field_write(key, value) {
                self.bump_generation();
                return Ok(true);
            }
            let written = if self.property_vector_is_empty() {
                false
            } else {
                self.with_property_vector_mut(|props| {
                    let position = if props.len() >= 16 {
                        self.property_index_lookup(&*props, key)
                    } else {
                        props.iter().position(|(name, _)| name == key)
                    };
                    if let Some(position) = position
                        && let PropertyKind::Data {
                            value: slot,
                            writable,
                        } = &mut props[position].1.kind
                        && *writable
                    {
                        crate::heap::write_barrier(self, value);
                        *slot = value;
                        // Dictionary mode has no map, so there is no shape mirror to
                        // update; shape-backed writes took `deferred_field_write`
                        // above. Keep the call as a no-op guard for a map-carrying
                        // vector path.
                        let _ = self.map_set(key, value);
                        // An in-place value update is an own-property change: bump
                        // the generation so the read-side value cache (Cut 35
                        // slice 11) re-validates its cached value.
                        self.bump_generation();
                        return true;
                    }
                    false
                })
            };
            if written {
                return Ok(true);
            }
        }
        self.set_with_receiver_key(key, value, self.self_value(), throw)
    }

    /// The in-place data-property write behind the JIT's member-store fast
    /// path (Cut 40): find `key` in the property vector and, when it is a
    /// writable data property on a plain object/array (not array `length`),
    /// write `value` (vector + inline-field mirror) and return true — no
    /// receiver, no descriptor machinery, no generation bump. The caller
    /// validated the own data property through its own cache; the
    /// generation stays put because the compiled code refreshes its value
    /// cell on the fast path (mirrors the interpreter's global-store cell
    /// scheme — see `set_global_slot`). A false return means the caller
    /// falls back to the full [[Set]].
    pub fn write_data_property(&self, key: &PropertyKey, value: Value) -> bool {
        if !matches!(self.kind, ObjectKind::Ordinary | ObjectKind::Array(_))
            || (matches!(self.kind, ObjectKind::Array(_)) && is_length_key(key))
        {
            return false;
        }
        // A vector-free (deferred) receiver stores its own writable data
        // properties as written map fields — the vector scan below would
        // find nothing. The in-place update is the field write (the
        // compiled `set_member_slot` caller validated the own property
        // through its cache; a hole — an absent property — or a
        // non-writable descriptor declines so the full [[Set]] defines or
        // enforces the outcome). A materialized receiver pays one cell read
        // for the gate.
        if self.deferred_field_write(key, value) {
            return true;
        }
        if self.property_vector_is_empty() {
            return false;
        }
        self.with_property_vector_mut(|props| {
            let position = if props.len() >= 16 {
                self.property_index_lookup(&*props, key)
            } else {
                props.iter().position(|(name, _)| name == key)
            };
            if let Some(position) = position
                && let PropertyKind::Data {
                    value: cell,
                    writable,
                } = &mut props[position].1.kind
                && *writable
            {
                crate::heap::write_barrier(self, value);
                *cell = value;
                // Dictionary mode has no map (shape-backed writes took
                // `deferred_field_write` above); the vector is authoritative.
                let _ = self.map_set(key, value);
                return true;
            }
            false
        })
    }

    /// Replace the value of an existing own **data** property in place,
    /// whatever its attributes — the write `[[DefineOwnProperty]]` refuses on a
    /// non-configurable property (spec 10.1.6.4 step 4.d).
    ///
    /// This exists for a descriptor both sides already own: a snapshot restore
    /// re-installs a class's own `prototype`, which is non-configurable and
    /// non-writable, pointing it at the object the writing realm's class had
    /// rather than at the orphan the restore's own class evaluation made. The
    /// ordinary define cannot say that, and the caller owns both descriptors —
    /// so it writes the value here and leaves the attributes untouched.
    ///
    /// Answers false when `key` is not an own data property, or the object keeps
    /// its own properties somewhere other than the vector (an exotic); the
    /// caller then falls back to the ordinary define.
    pub fn overwrite_data_property_value(&self, key: &PropertyKey, value: Value) -> bool {
        if !matches!(self.kind, ObjectKind::Ordinary) {
            return false;
        }
        if self.props_deferred.get() {
            let Some(map) = self.map.get() else {
                return false;
            };
            let Some(ordinal) = map.find_ordinal(key) else {
                return false;
            };
            let Some((_, slot, attrs)) = map.descriptor_at(ordinal) else {
                return false;
            };
            // Only a present data descriptor is an own data property; an
            // accessor or unwritten presize hole declines.
            if attrs.is_accessor() || self.slot_value(slot).is_none() {
                return false;
            }
            let mut roots = crate::heap::RootScope::new();
            roots.root_box(self.rooted_self_handle());
            roots.root_value(value);
            self.set_slot_value(slot, value);
            self.bump_generation();
            return true;
        }
        if self.property_vector_is_empty() {
            return false;
        }
        self.with_property_vector_mut(|props| {
            let Some(position) = props.iter().position(|(name, _)| name == key) else {
                return false;
            };
            let PropertyKind::Data { value: cell, .. } = &mut props[position].1.kind else {
                return false;
            };
            crate::heap::write_barrier(self, value);
            *cell = value;
            // Dictionary mode has no map; the vector is authoritative.
            let _ = self.map_set(key, value);
            // An own-property value change invalidates the read-side caches that
            // key on the generation, exactly as the other in-place writers' callers
            // do.
            self.bump_generation();
            true
        })
    }

    /// The cached-slot in-place write behind the interpreter's warm-store
    /// fast path (L1a): write `value` into the own writable data property
    /// `key` at property-vector `slot` (or, on a shape-backed receiver, its
    /// map-described field). The
    /// L1c record discipline: an in-place VALUE write does NOT bump the
    /// generation — an own writable data property shadows the whole chain
    /// (spec 7.3.3 step 3 consults the chain only when the own property is
    /// absent), and the interpreter's warm-store caller refreshes the
    /// read-side value cell with the new value at the unchanged generation
    /// (the JIT's compiled store already follows this no-bump discipline).
    /// Structural changes (a define, a delete, an accessor conversion, a map
    /// transition) still bump through their own paths. The caller validated
    /// the own data property through its store cell; the slot checks here
    /// are the O(1) backstop against a stale cell. Restricted to Ordinary
    /// objects (an Array's `length`/index writes are exotic intercepts the
    /// store cell must never bypass). Returns false when `slot` does not
    /// hold `key` as a writable data property — the caller falls back to
    /// the full [[Set]].
    ///
    /// `pinned_field` carries the caller's store-cell record of the map
    /// pin — the (map id, descriptor offset) the object's map assigned `key`
    /// (see `map_store_field`). An offset below `INLINE_FIELDS` is the
    /// in-object mirror, written directly after re-checking the map id
    /// (skipping `map_set`'s descriptor scan; a mismatched or dropped map
    /// falls back to the scan). An offset at or above `INLINE_FIELDS` is the
    /// key's vector slot — the write above already stored it, so there is no
    /// separate mirror. `None` means no pin was recorded (dictionary mode or
    /// a vector-only key).
    pub fn write_data_property_slot(
        &self,
        key: &PropertyKey,
        slot: usize,
        value: Value,
        pinned_field: Option<(u64, usize)>,
    ) -> bool {
        if !matches!(self.kind, ObjectKind::Ordinary) {
            return false;
        }
        // A vector-free receiver has no vector slot: its own data properties
        // are written map fields, and the store cell records the descriptor
        // ordinal as the slot for exactly this case. Materializing here would
        // defeat the compiled deferred field store.
        if self.props_deferred.get() {
            return self.deferred_field_write(key, value);
        }
        if self.property_vector_is_empty() {
            return false;
        }
        self.with_property_vector_mut(|props| {
            let Some((stored, property)) = props.get_mut(slot) else {
                return false;
            };
            if stored != key {
                return false;
            }
            let PropertyKind::Data {
                value: cell,
                writable,
            } = &mut property.kind
            else {
                return false;
            };
            if !*writable {
                return false;
            }
            crate::heap::write_barrier(self, value);
            *cell = value;
            // Dictionary mode carries no map, so the vector is authoritative and
            // `map_set` is a no-op. A marked path writes the in-object field at
            // the recorded offset directly: the store cell recorded it under its
            // generation gate, and a map id pins the descriptor layout (maps are
            // immutable after creation). The id re-check is the backstop for a
            // stale cell.
            match pinned_field {
                // An in-object mirror: write the field after re-checking the
                // map id (a mismatched or dropped map falls back to the scan).
                Some((map_id, field)) if field < INLINE_FIELDS => {
                    if self.map.get().is_some_and(|m| m.id() == map_id) {
                        crate::heap::write_barrier(self, value);
                        self.in_fields[field].set(value);
                    } else {
                        let _ = self.map_set(key, value);
                    }
                }
                // A key the map describes at or above `INLINE_FIELDS`: its
                // storage IS the vector slot written above (the descriptor
                // ordinal equals the slot), so there is no separate mirror.
                Some(_) => {}
                // Dictionary mode / a key the map does not describe: the scan
                // finds nothing (the vector write above is the only store).
                None => {
                    let _ = self.map_set(key, value);
                }
            }
            true
        })
    }

    /// Write `value` into the dictionary-vector data slot at `slot` when it
    /// currently holds `key` as a writable data property. Applies the write
    /// barrier and leaves the generation unchanged (the no-bump in-place value
    /// update discipline). Unlike [`Self::write_data_property_slot`], this is
    /// restricted to the dictionary vector and works for any object kind whose
    /// vector is authoritative (the global object may be host-backed), with no
    /// map-field mirror. Returns false without writing when the slot is out of
    /// range, holds another key, or is an accessor/non-writable data property.
    pub fn write_dictionary_data_property_slot(
        &self,
        key: &PropertyKey,
        slot: usize,
        value: Value,
    ) -> bool {
        if self.property_vector_is_empty() {
            return false;
        }
        self.with_property_vector_mut(|props| {
            let Some((stored, property)) = props.get_mut(slot) else {
                return false;
            };
            if stored != key {
                return false;
            }
            let PropertyKind::Data {
                value: cell,
                writable,
            } = &mut property.kind
            else {
                return false;
            };
            if !*writable {
                return false;
            }
            crate::heap::write_barrier(self, value);
            *cell = value;
            true
        })
    }

    /// The (map id, descriptor offset) the object's map assigned `key`, when
    /// it describes the key. `None` for a dictionary-mode object (no map) or
    /// a vector-only property the map does not describe (non-transitionable
    /// attributes or a misaligned append). An offset below `INLINE_FIELDS`
    /// is the in-object mirror the warm write updates; an offset at or above
    /// it is the key's property-vector slot (equal for every object carrying
    /// the map — the L1c transition discipline), which the vector write
    /// above already stored. The L1c store cell records this pair with the
    /// cell so a warm write skips the descriptor scan.
    pub fn map_store_field(&self, key: &PropertyKey) -> Option<(u64, usize)> {
        let map = self.map.get()?;
        let ordinal = map.find_ordinal(key)?;
        let (_, offset, attrs) = map.descriptor_at(ordinal)?;
        if attrs.is_accessor() {
            return None;
        }
        Some((map.id(), offset))
    }

    /// The vector-free (deferred) in-place value update: when `key` is a
    /// map-described own data property — its field written, the descriptor
    /// writable — mirror `value` into the field and return true. A deferred
    /// object has no vector slot to record a store cell against, so the
    /// caller re-probes per store (no cell is returned). False for a hole
    /// (an absent property: the store is a fresh define, not an update), a
    /// non-writable descriptor (length/caller/arguments boilerplate — the
    /// full [[Set]] must enforce the writability outcome), or any
    /// non-deferred object (the vector-scan paths serve those).
    /// The (descriptor ordinal, live value) of a written, writable,
    /// map-described field on a vector-free object, or `None`. Read-only: it
    /// never materializes the property vector (unlike [`Self::property_slot`]),
    /// so the warm-store recorders can cache a deferred receiver's store
    /// without destroying the deferred state the compiled field store needs.
    pub fn deferred_field_value(&self, key: &PropertyKey) -> Option<(usize, Value)> {
        if !self.props_deferred.get() {
            return None;
        }
        let map = self.map.get()?;
        let ordinal = map.find_ordinal(key)?;
        let (_, offset, attrs) = map.descriptor_at(ordinal)?;
        if attrs.is_accessor() || offset >= INLINE_FIELDS || !attrs.writable() {
            return None;
        }
        let value = self.in_fields[offset].get();
        (!value.is_uninitialized()).then_some((offset, value))
    }

    pub fn deferred_field_write(&self, key: &PropertyKey, value: Value) -> bool {
        self.deferred_field_write_field(key, value).is_some()
    }

    /// [`Self::deferred_field_write`] plus the field offset it wrote. A caller
    /// that also RECORDS the store (the interpreter's warm-store cell needs the
    /// descriptor ordinal) would otherwise re-resolve through `map.find` the
    /// descriptor this call just resolved — two scans per store for a
    /// vector-free store loop (`objs[i].a = ...`).
    pub fn deferred_field_write_field(&self, key: &PropertyKey, value: Value) -> Option<usize> {
        if !self.props_deferred.get() {
            return None;
        }
        let map = self.map.get()?;
        let ordinal = map.find_ordinal(key)?;
        let (_, offset, attrs) = map.descriptor_at(ordinal)?;
        if attrs.is_accessor() || !attrs.writable() || self.slot_value(offset).is_none() {
            return None;
        }
        if offset < INLINE_FIELDS {
            crate::heap::write_barrier(self, value);
            self.in_fields[offset].set(value);
        } else {
            self.set_slot_value(offset, value);
        }
        Some(offset)
    }

    /// Write a value into a written inline field at a known descriptor
    /// ordinal, skipping the `map.find`/descriptor scan. The caller must have
    /// validated the map id that pins the ordinal and the descriptor's
    /// writable attribute (maps are immutable, so a matching id pins both);
    /// the runtime's shape cell carries exactly that record. This still
    /// re-checks the vector-free state, bounds the ordinal, and that THIS
    /// instance's field is written: a hole is an absent property, so the store
    /// is a define and must take the full [[Set]].
    pub fn deferred_field_write_at(&self, field: usize, value: Value) -> bool {
        if !self.props_deferred.get() {
            return false;
        }
        let Some(map) = self.map.get() else {
            return false;
        };
        let Some(ordinal) = map.ordinal_for_slot(field) else {
            return false;
        };
        let Some(attrs) = map.attrs_at(ordinal) else {
            return false;
        };
        if attrs.is_accessor() || !attrs.writable() || self.slot_value(field).is_none() {
            return false;
        }
        if field < INLINE_FIELDS {
            crate::heap::write_barrier(self, value);
            self.in_fields[field].set(value);
        } else {
            self.set_slot_value(field, value);
        }
        true
    }

    /// Convert a shape-backed object to dictionary mode: rebuild `properties`
    /// from the map descriptors and value slots, then clear the deferred
    /// state, drop the map, and invalidate the lazy property index. While
    /// `props_deferred` is set the vector is empty and NOT authoritative: every
    /// own property is a map descriptor whose value lives in
    /// `in_fields[ordinal]` below `INLINE_FIELDS` or in `slot_values` at or
    /// above it. Materializing reproduces exactly the vector the defines would
    /// have pushed — the written descriptors in order (the map forked down its
    /// transition chain in define order; a constructor-presize descriptor the
    /// body never wrote is a hole and contributes nothing) with the slot values
    /// — so every structural consumer that reads the vector (delete,
    /// redefinition, slot resolution) sees the same object a never-deferred
    /// build would have. Enumeration reads the descriptors directly and does
    /// not materialize. The result is dictionary-backed: no map, no deferred
    /// bit, no value-slot box, and the vector authoritative. A generation bump
    /// invalidates read/write cells keyed on the object's old shape, and the
    /// installed values and symbol keys take write barriers because the
    /// object may already be old. No-op when the bit is clear.
    fn materialize_properties(&self) {
        self.materialize_properties_inner(true);
    }

    /// [`Self::materialize_properties`] without the generation bump, for
    /// [`Self::property_slot`]: the conversion preserves the own-property
    /// shape, and its caller resolves a slot after snapshotting the object's
    /// generation. Map-keyed cells still invalidate through the dropped map.
    fn materialize_properties_preserving_generation(&self) {
        self.materialize_properties_inner(false);
    }

    fn materialize_properties_inner(&self, bump_generation: bool) {
        if !self.props_deferred.get() {
            return;
        }
        let mut roots = crate::heap::RootScope::new();
        roots.root_box(self.rooted_self_handle());
        self.props_deferred.set(false);
        let Some(map) = self.map.get() else {
            // A map-less deferred object cannot rebuild its vector; nothing
            // left to serve (the bit is cleared so the empty vector is
            // authoritative).
            self.slot_values.set(None);
            self.clear_property_index();
            if bump_generation {
                self.bump_generation();
            }
            return;
        };
        let mut rebuilt = SmallProps::new();
        for i in 0..map.descriptor_count() {
            let Some((key, slot, attrs)) = map.descriptor_at(i) else {
                break;
            };
            let property = if attrs.is_accessor() {
                let get = self.slot_value(slot);
                let set = self.slot_value(slot + 1);
                if get.is_none() && set.is_none() {
                    continue;
                }
                Property::accessor(
                    Some(get.unwrap_or(Value::Undefined)),
                    Some(set.unwrap_or(Value::Undefined)),
                    attrs.enumerable(),
                    attrs.configurable(),
                )
            } else {
                let Some(value) = self.slot_value(slot) else {
                    // A presize hole the body never wrote: not an own property,
                    // so the rebuild skips it (a fully-written deferred object
                    // has no holes — every descriptor was created by a define
                    // that also wrote the slot).
                    continue;
                };
                Property::data(
                    value,
                    attrs.writable(),
                    attrs.enumerable(),
                    attrs.configurable(),
                )
            };
            barrier_property(self, &property);
            barrier_key(self, &key);
            rebuilt.push((key, property));
        }
        self.with_property_vector_mut(|props| {
            debug_assert!(props.is_empty());
            *props = rebuilt;
        });
        self.slot_values.set(None);
        self.map.set(None);
        for field in &self.in_fields {
            field.set(Value::uninitialized());
        }
        self.clear_property_index();
        if bump_generation {
            self.bump_generation();
        }
    }

    /// Whether `receiver` is this object, which is the phase a host hook is
    /// told: Ladybird's own-property phase for the receiver itself and the
    /// prototype-chain phase for an object reached from it.
    fn lookup_phase(&self, receiver: &Value) -> LookupPhase {
        if same_value(receiver, &self.self_value()) {
            LookupPhase::OwnProperty
        } else {
            LookupPhase::PrototypeChain
        }
    }

    /// [[Set]] (P, V, Receiver): the arguments-exotic mapping (spec 10.4.4.6)
    /// followed by OrdinarySet.
    pub fn set_with_receiver_key(
        &self,
        key: &PropertyKey,
        value: Value,
        receiver: Value,
        throw: bool,
    ) -> Result<bool, JsError> {
        if let ObjectKind::Array(slots) = &self.kind
            && let Some(ops) = slots.host_ops()
            && let Some(result) = ops.set(self, key, &value, &receiver, throw)
        {
            let success = result?;
            return if success {
                Ok(true)
            } else if throw {
                Err(JsError::new(
                    ErrorKind::TypeError,
                    format!("Cannot set property {:?}", key.display_string()),
                ))
            } else {
                Ok(false)
            };
        }
        match &self.kind {
            ObjectKind::Proxy(slots) => {
                // spec 7.3.5 Set step 4: a false [[Set]] result with Throw
                // true becomes a TypeError. The proxy internal method itself
                // only reports success.
                let success = crate::proxy::set(slots, key, value, receiver)?;
                return if success {
                    Ok(true)
                } else if throw {
                    Err(JsError::new(
                        ErrorKind::TypeError,
                        format!("Cannot set property {:?}", key.display_string()),
                    ))
                } else {
                    Ok(false)
                };
            }
            ObjectKind::IntegerIndexed(slots) => {
                return typed_array_set(self, slots, key, value, receiver, throw);
            }
            ObjectKind::ModuleNamespace(_) => return Ok(false),
            ObjectKind::Arguments(slots) => {
                if same_value(&receiver, &self.self_value())
                    && let Some(map) = slots.parameter_map.as_ref()
                    && map.has_own_property_key(key)?
                {
                    map.set_key(key, value, false)?;
                }
            }
            ObjectKind::Host(ops) => {
                let phase = self.lookup_phase(&receiver);
                if let Some(result) = ops.set_with_phase(self, key, &value, &receiver, throw, phase)
                {
                    let success = result?;
                    return if success {
                        Ok(true)
                    } else if throw {
                        Err(JsError::new(
                            ErrorKind::TypeError,
                            format!("Cannot set property {:?}", key.display_string()),
                        ))
                    } else {
                        Ok(false)
                    };
                }
            }
            _ => {}
        }
        ordinary_set(self, key, value, receiver, throw)
    }

    /// OrdinaryDefineOwnProperty (spec 10.1.6.3) with exotic overrides:
    /// ArraySetLength/array-index sync for Arrays, the compatibility check
    /// for String index properties, and the mapped-arguments bookkeeping.
    pub fn define_property(
        &self,
        key: &JsString,
        desc: &PropertyDescriptor,
    ) -> Result<bool, JsError> {
        self.define_property_key(&PropertyKey::from_js_string(key), desc)
    }

    pub fn define_property_key(
        &self,
        key: &PropertyKey,
        desc: &PropertyDescriptor,
    ) -> Result<bool, JsError> {
        // Any own-property change invalidates the write-side chain cache
        // verdicts that include this object as a chain link (Cut 22). A
        // no-op define over-bumps — only cache hits are lost.
        self.bump_generation();
        // A host array answers its own structural defines; `None` from the
        // hook is the Array internal method in the match below.
        if let ObjectKind::Array(slots) = &self.kind
            && let Some(ops) = slots.host_ops()
            && let Some(result) = ops.define_property(self, key, desc)
        {
            return result;
        }
        match &self.kind {
            ObjectKind::Proxy(slots) => return crate::proxy::define_own_property(slots, key, desc),
            ObjectKind::IntegerIndexed(slots) => {
                return typed_array_define_own_property(self, slots, key, desc);
            }
            // A module namespace accepts only no-change defines of its
            // non-configurable exports/@@toStringTag; new keys are rejected
            // (non-extensible) (spec 10.4.6.5).
            ObjectKind::ModuleNamespace(slots) => {
                return Self::namespace_define_own_property(slots, key, desc);
            }
            ObjectKind::Array(_) => return array_define_own_property(self, key, desc),
            ObjectKind::String(string) => {
                if let Some(current) = string_get_own_property(string, key) {
                    return is_compatible_property_descriptor(
                        self.extensible.get(),
                        desc,
                        Some(&current),
                    );
                }
                return self.ordinary_define_own_property(key, desc);
            }
            ObjectKind::Arguments(slots) => {
                return arguments_define_own_property(self, slots, key, desc);
            }
            ObjectKind::Host(ops) => {
                if let Some(result) = ops.define_property(self, key, desc) {
                    return result;
                }
            }
            _ => {}
        }
        self.ordinary_define_own_property(key, desc)
    }

    /// Try to apply an accessor define on a shape-backed (vector-free or
    /// fresh vector-empty) ordinary object without materializing the property
    /// vector. Delegates to [`Self::try_define_shape_backed`] so descriptor
    /// validation has one implementation.
    fn try_define_accessor_shape_backed(
        &self,
        key: &PropertyKey,
        desc: &PropertyDescriptor,
    ) -> Option<Result<bool, JsError>> {
        if !matches!(self.kind, ObjectKind::Ordinary) {
            return None;
        }
        // Only a pure accessor descriptor is handled here: a generic or data
        // descriptor keeps the exhaustive validate-and-apply decision table.
        if desc.is_data_descriptor() || !desc.is_accessor_descriptor() {
            return None;
        }
        self.try_define_shape_backed(key, desc)
    }

    /// Whether a defined own property can be represented by a map descriptor
    /// with `attrs`: the kind must match and the descriptor attributes must
    /// match exactly (a data descriptor also carries writability).
    fn property_fits_map_descriptor(property: &Property, attrs: MapAttrs) -> bool {
        match &property.kind {
            PropertyKind::Data { writable, .. } => {
                !attrs.is_accessor()
                    && *writable == attrs.writable()
                    && property.enumerable == attrs.enumerable()
                    && property.configurable == attrs.configurable()
            }
            PropertyKind::Accessor { .. } => {
                attrs.is_accessor()
                    && property.enumerable == attrs.enumerable()
                    && property.configurable == attrs.configurable()
            }
        }
    }

    /// The map attributes for a stored property.
    fn property_map_attrs(property: &Property) -> MapAttrs {
        match &property.kind {
            PropertyKind::Data { writable, .. } => {
                MapAttrs::new(*writable, property.enumerable, property.configurable)
            }
            PropertyKind::Accessor { .. } => {
                MapAttrs::accessor(property.enumerable, property.configurable)
            }
        }
    }

    /// Write a shape-backed property's data value or accessor pair into the
    /// map-assigned slots. The caller roots the values across any allocation.
    fn write_shape_property_slots(&self, slot: usize, property: &Property) {
        match &property.kind {
            PropertyKind::Data { value, .. } => self.set_slot_value(slot, *value),
            PropertyKind::Accessor { get, set } => {
                self.set_slot_value(slot, *get);
                self.set_slot_value(slot + 1, *set);
            }
        }
    }

    /// The shape-backed descriptor-define fast path: keeps a shape-backed (or
    /// fresh vector-empty) ordinary object on its map whenever the completed
    /// property can be represented by the current or a transitioned map
    /// descriptor. Returns `None` when the define must convert to dictionary
    /// mode (an attribute or kind change that the map cannot express, an
    /// unaligned hole fill, or a map that cannot fork) so the caller falls
    /// through to `materialize_properties` + `validate_and_apply`.
    fn try_define_shape_backed(
        &self,
        key: &PropertyKey,
        desc: &PropertyDescriptor,
    ) -> Option<Result<bool, JsError>> {
        if !matches!(self.kind, ObjectKind::Ordinary) {
            return None;
        }
        let map = self.map.get()?;
        if !self.property_vector_is_empty() {
            return None;
        }
        let current = match self.ordinary_get_own_property(key) {
            Ok(current) => current,
            Err(error) => return Some(Err(error)),
        };
        if let Some(current) = current {
            return match decide_existing_property(desc, &current) {
                ExistingPropertyDecision::Reject => Some(Ok(false)),
                // An empty descriptor is a no-op and must not convert.
                ExistingPropertyDecision::Unchanged => Some(Ok(true)),
                ExistingPropertyDecision::Apply(next) => {
                    let ordinal = map.find_ordinal(key)?;
                    let (_, slot, attrs) = map.descriptor_at(ordinal)?;
                    if !Self::property_fits_map_descriptor(&next, attrs) {
                        return None;
                    }
                    let mut roots = crate::heap::RootScope::new();
                    roots.root_box(self.rooted_self_handle());
                    roots.root(&next);
                    roots.root(key);
                    self.props_deferred.set(true);
                    self.write_shape_property_slots(slot, &next);
                    // The descriptor-define path's structural convention: a
                    // direct host-ABI caller expects the generation to move.
                    self.bump_generation();
                    Some(Ok(true))
                }
            };
        }
        // A new property requires an extensible object; reject without
        // converting or mutating.
        if !self.extensible.get() {
            return Some(Ok(false));
        }
        let mut complete = desc.clone();
        complete.complete();
        let property = Property::from_descriptor(&complete)?;
        // A map descriptor for an absent own property is a presize hole: fill
        // it in place when its attrs match and no later field is written (so
        // creation order stays ordinal order); otherwise convert.
        if let Some(ordinal) = map.find_ordinal(key) {
            let (_, slot, attrs) = map.descriptor_at(ordinal)?;
            if !Self::property_fits_map_descriptor(&property, attrs)
                || self.higher_field_written(&map, ordinal)
            {
                return None;
            }
            let mut roots = crate::heap::RootScope::new();
            roots.root_box(self.rooted_self_handle());
            roots.root(&property);
            roots.root(key);
            self.props_deferred.set(true);
            self.write_shape_property_slots(slot, &property);
            barrier_key(self, key);
            self.bump_generation();
            if matches!(key, PropertyKey::String(_)) {
                self.bump_named_version();
            }
            return Some(Ok(true));
        }
        let attrs = Self::property_map_attrs(&property);
        // The map transition and value-slot growth allocate; root the object,
        // key, and property values across them.
        let mut roots = crate::heap::RootScope::new();
        roots.root_box(self.rooted_self_handle());
        roots.root(&property);
        roots.root(key);
        let (_, slot) = self.map_add_property_cell_at_ref(key, attrs)?;
        barrier_key(self, key);
        self.props_deferred.set(true);
        self.write_shape_property_slots(slot, &property);
        if matches!(key, PropertyKey::String(_)) {
            self.bump_named_version();
        }
        Some(Ok(true))
    }

    /// ValidateAndApplyPropertyDescriptor with the object's [[Extensible]]
    /// (spec 10.1.6.4): the full decision table including data↔accessor
    /// conversions. No class dispatch; a host class that defers to the ordinary
    /// method, and the embedding ABI's ordinary define, call this.
    pub fn ordinary_define_own_property(
        &self,
        key: &PropertyKey,
        desc: &PropertyDescriptor,
    ) -> Result<bool, JsError> {
        // Shape-backed descriptors are served by the map's descriptors and
        // slots without rebuilding the vector; everything else falls through
        // to the vector path below.
        if let Some(result) = self.try_define_accessor_shape_backed(key, desc) {
            return result;
        }
        if let Some(result) = self.try_define_shape_backed(key, desc) {
            return result;
        }
        // A redefinition that changes attributes or kind is a structural
        // consumer of the vector (ValidateAndApplyPropertyDescriptor positions
        // and mutates its entry): convert a shape-backed object to dictionary
        // mode first so the apply branch finds the current property in the
        // authoritative vector and the append branch lands at its end.
        self.materialize_properties();
        let current = self.ordinary_get_own_property(key)?;
        validate_and_apply(Some(self), key, self.extensible.get(), desc, current)
    }

    /// Advance the named-property version (see [`Self::named_version`]).
    /// Called by every path that adds or removes a string-keyed own property;
    /// over-bumping only costs a compiled chain-read cache hit.
    #[inline]
    pub fn bump_named_version(&self) {
        self.named_version
            .set(self.named_version.get().wrapping_add(1));
    }

    /// spec 7.3.4 CreateDataProperty.
    pub fn create_data_property(&self, key: &JsString, value: Value) -> Result<bool, JsError> {
        self.create_data_property_key(&PropertyKey::from_js_string(key), value)
    }

    pub fn create_data_property_key(
        &self,
        key: &PropertyKey,
        value: Value,
    ) -> Result<bool, JsError> {
        // Appending the property can allocate; `value` is a Rust local across it.
        let mut roots = crate::heap::RootScope::new();
        roots.root_value(value);
        // Fast path (object literals, spread, Object.assign, destructuring
        // defaults): an ordinary, extensible object with the key absent
        // appends a fresh w/e/c data property via `fresh_data_define`,
        // skipping the descriptor clone + ValidateAndApplyPropertyDescriptor
        // machinery. Exotic kinds keep the kind dispatch (proxy targets,
        // array length sync); a present key (a duplicate literal key) falls
        // back to the in-place update path; a non-extensible receiver falls
        // through to the spec path, which reports the rejection.
        if matches!(self.kind, ObjectKind::Ordinary)
            && !self.has_own_property_key(key)?
            && self.fresh_data_define(key, value)
        {
            return Ok(true);
        }
        self.define_property_key(key, &PropertyDescriptor::data(value))
    }

    /// spec 7.3.5 CreateDataPropertyOrThrow.
    pub fn create_data_property_or_throw(
        &self,
        key: &JsString,
        value: Value,
    ) -> Result<(), JsError> {
        if !self.create_data_property(key, value)? {
            return Err(JsError::new(
                ErrorKind::TypeError,
                "Cannot define property".into(),
            ));
        }
        Ok(())
    }

    /// spec 7.3.5 CreateDataPropertyOrThrow for any property key.
    pub fn create_data_property_or_throw_key(
        &self,
        key: &PropertyKey,
        value: Value,
    ) -> Result<(), JsError> {
        if !self.create_data_property_key(key, value)? {
            return Err(JsError::new(
                ErrorKind::TypeError,
                "Cannot define property".into(),
            ));
        }
        Ok(())
    }

    /// CreateDataProperty (spec 7.3.4) on the array-index `index` — the
    /// element shape of array literals, from-list arrays, spread, and the
    /// array builtins' result arrays. A dense array stores directly through
    /// [`dense_index_define`]; anything else falls back to the exact
    /// string-key define. Index-native callers (the VM's `ArrayElement`/
    /// `ArraySpread` steps, `array_from_values`) pay the string key +
    /// descriptor + dispatch round trip once per call instead of per element.
    pub fn create_data_property_index(&self, index: u64, value: Value) -> Result<bool, JsError> {
        if index <= 0xFFFF_FFFE
            && let Some(result) = dense_index_define(self, index, value)
        {
            return Ok(result);
        }
        let key = PropertyKey::String(crate::string::index_atom(index));
        self.create_data_property_key(&key, value)
    }

    /// Append `value` at `index` on a *fresh, unreachable* dense array that is
    /// still being filled, deferring the generation bump to
    /// [`JsObject::publish_dense_length`].
    ///
    /// The mirror (`properties[0]`) and the generation are per-element costs in
    /// [`dense_index_define`] because it must serve a live object. A builder
    /// that owns the array (a `split` result, a from-list array) has no cached
    /// reader to invalidate while it fills, and every boxing between appends can
    /// collect, so it cannot batch into a local `Vec` — the array itself has to
    /// root each element. This is that append: the authoritative
    /// `slots.length`, the write barrier and one `Vec::push` per element, with
    /// the publish done once at the end.
    ///
    /// Returns `false` (having written nothing) when the receiver is not a
    /// dense, extensible array or `index` is not the next element — the caller
    /// falls back to [`JsObject::create_data_property_index`].
    pub fn dense_append_fresh(&self, index: u64, value: Value) -> bool {
        let ObjectKind::Array(slots) = &self.kind else {
            return false;
        };
        if !slots.dense.get() || !self.extensible.get() {
            return false;
        }
        // The authoritative length is the next index of a builder-filled dense
        // array; a sparse tail or an out-of-order index means this is not the
        // shape the fast append can serve.
        if slots.length.get() != index as f64 || index > 0xFFFF_FFFE {
            return false;
        }
        crate::heap::write_barrier_element(&**slots, value, index);
        slots.elements_mut().push(value);
        slots.length.set(index as f64 + 1.0);
        true
    }

    /// Publish a fresh dense array filled with [`JsObject::dense_append_fresh`]:
    /// bump the generation, which the appends deliberately deferred.
    pub fn publish_dense_length(&self) {
        if let ObjectKind::Array(slots) = &self.kind {
            self.write_length_mirror(slots.length.get());
        }
        self.bump_generation();
    }

    /// The write-side chain-cache generation (Cut 22): bumped by any
    /// own-property or prototype change, so a cached "the chain holds no
    /// accessor/non-writable for this key" verdict can be re-validated
    /// against the chain links' generations.
    pub fn generation(&self) -> u32 {
        self.generation.get()
    }

    /// Bump the generation without an own-property change. The global object
    /// needs this: its environment's DECLARATIVE record (a top-level
    /// `let`/`const`/`class`) changes what a name resolves to while leaving
    /// the object untouched, and the JIT's global-value cell validates a
    /// cached read against this counter alone — so a declarative change must
    /// bump it or the cell would keep serving the pre-change value.
    pub fn bump_generation(&self) {
        self.generation.set(self.generation.get().wrapping_add(1));
        // A registered prototype gaining any own property can intercept a
        // store on a child that cached a clean-chain verdict, so advance the
        // elements protector. The child array's own appends do not bump the
        // epoch (it is not a prototype), which is what keeps the fast path
        // live.
        if self.is_prototype.get() {
            bump_epoch();
        }
    }

    /// CreateDataProperty (spec 7.3.4) fast path (Cut 22): the caller has
    /// verified the key is absent, the receiver is extensible, and the
    /// prototype chain holds no accessor/non-writable for it — append the
    /// writable data property directly, skipping the descriptor/validate
    /// machinery. Returns false when the receiver is not extensible (the
    /// caller then falls back to the full [[Set]]).
    pub fn fresh_data_define(&self, key: &PropertyKey, value: Value) -> bool {
        self.define_fresh(key, value, true, true, true, false)
            .is_some()
    }

    /// [`Self::fresh_data_define`] reporting where the key landed and whether
    /// its descriptor is writable, so the caller's (map id, name) → slot cell
    /// needs no descriptor re-scan. `None` when the define was refused; the
    /// pair's first element is `None` when the key stayed vector-only (the
    /// map does not describe it, so no shape-keyed cell may be recorded).
    pub fn fresh_data_define_at(
        &self,
        key: &PropertyKey,
        value: Value,
    ) -> Option<(Option<usize>, bool)> {
        self.define_fresh(key, value, true, true, true, false)
    }

    /// Append a fresh data property with EXPLICIT attributes on an ordinary,
    /// extensible object whose map does not yet describe the key (Cut 66:
    /// the fresh function/prototype boilerplate — `length`/`name`/`prototype`/
    /// `constructor` and the restricted `caller`/`arguments` carry non-default
    /// writable/configurable flags, unlike `fresh_data_define`'s all-true
    /// CreateDataProperty). The caller has verified the object is fresh and
    /// the key absent, so the descriptor + ValidateAndApplyPropertyDescriptor
    /// machinery is skipped exactly like the all-true form. Returns false when
    /// the receiver is not an ordinary, extensible object.
    pub fn fresh_data_define_attrs(
        &self,
        key: &PropertyKey,
        value: Value,
        writable: bool,
        enumerable: bool,
        configurable: bool,
    ) -> bool {
        self.define_fresh(key, value, writable, enumerable, configurable, false)
            .is_some()
    }

    /// Creation-time fresh data define for an Arguments exotic: only its
    /// constructor paths use it (the index, length and callee properties,
    /// while the parameter map has no entries yet) or the runtime's @@iterator
    /// join. It skips the Arguments [[DefineOwnProperty]] mapping hooks, so
    /// the caller must guarantee the key is absent and unmapped; `false` tells
    /// the caller to fall back to the full define.
    pub fn fresh_arguments_data_define(
        &self,
        key: &PropertyKey,
        value: Value,
        writable: bool,
        enumerable: bool,
        configurable: bool,
    ) -> bool {
        debug_assert!(
            self.ordinary_get_own_property(key)
                .expect("fresh arguments own lookup")
                .is_none(),
            "fresh_arguments_data_define requires an absent key"
        );
        if let ObjectKind::Arguments(slots) = &self.kind
            && let Some(map) = slots.parameter_map.as_ref()
        {
            debug_assert!(
                !map.has_own_property_key(key).unwrap_or(true),
                "fresh_arguments_data_define requires an unmapped key"
            );
        }
        self.define_fresh(key, value, writable, enumerable, configurable, true)
            .is_some()
    }

    /// Cut 67 batch entry: adopt a pre-forked vector-free shape in one step.
    /// `map` must describe exactly `values.len()` keys at ordinals 0..n (all
    /// below `INLINE_FIELDS`, each descriptor's offset equal to its ordinal —
    /// the shape a child-fork chain produces) and this object must be a fresh
    /// ordinary object (empty map AND empty vector), so no pre-described-but-
    /// unwritten hole can be fabricated and no existing property overwritten.
    /// Each value lands in its in-field and the deferred bit is set — the
    /// state is exactly what n sequential `define_fresh` calls would have
    /// left, minus the per-key transition walk, key interning, and generation
    /// bumps (a brand-new object has no cached readers to invalidate). Used by
    /// the runtime's function boilerplate (`length`/`name`[/`caller`/
    /// `arguments`]) which otherwise pays ~100-140ns per define on the fresh
    /// object. Returns false when a guard fails; the caller falls back to the
    /// sequential defines.
    pub fn adopt_vector_free_fields(&self, map: Handle<Map>, values: &[Value]) -> bool {
        if !matches!(self.kind, ObjectKind::Ordinary) {
            return false;
        }
        self.adopt_fresh_vector_free_fields(map, values)
    }

    /// The shared adoption body for fresh receivers whose kind the caller has
    /// already checked.
    fn adopt_fresh_vector_free_fields(&self, map: Handle<Map>, values: &[Value]) -> bool {
        if !self.extensible.get() {
            return false;
        }
        if map.descriptor_count() != values.len() || values.len() > INLINE_FIELDS {
            return false;
        }
        // Fresh-only guard: the current map must still be the canonical
        // empty map a new ordinary object starts on (a dictionary object has
        // no map and must never re-enter the shape-backed state), and the
        // vector must be empty.
        let Some(current) = self.map.get() else {
            return false;
        };
        if !current.is_empty() || !self.property_vector_is_empty() {
            return false;
        }
        // Write each value at its descriptor ordinal. Descriptors are always
        // ordinal-addressed, so the in-field slot matches the descriptor
        // position on every shape this method accepts.
        for (i, value) in values.iter().enumerate() {
            crate::heap::write_barrier(self, *value);
            self.in_fields[i].set(*value);
        }
        crate::heap::write_barrier_handle(self, map);
        self.map.set(Some(map));
        self.props_deferred.set(true);
        self.bump_named_version();
        true
    }

    /// Whether this object is the empty ordinary receiver
    /// [`Self::adopt_fresh_data_properties`] requires: an ordinary, extensible
    /// object still on its canonical empty map with an empty property vector.
    /// Cheap and allocation-free, so a copy path can test it before building
    /// the snapshot the batch would need.
    pub fn is_fresh_plain_object(&self) -> bool {
        matches!(self.kind, ObjectKind::Ordinary)
            && self.extensible.get()
            && self.map.get().is_some_and(|map| map.is_empty())
            && self.property_vector_is_empty()
    }

    /// Adopt a whole key list on a fresh ordinary receiver, exactly like a
    /// whole object literal: resolve (or fork and cache) the shape `names`
    /// from the receiver's empty map and write every value in one batch.
    /// `names.len()` must equal `values.len()`.
    ///
    /// This is what `Object.assign({}, o)` and `{...o}` use when the source's
    /// own keys are plain enumerable data properties: per-key defines on a
    /// fresh receiver pay a scan, a transition and a generation bump each,
    /// while the key list is constant across calls, so one composite shape
    /// lookup serves them all. False keeps the caller on its per-key loop.
    pub fn adopt_fresh_data_properties(&self, names: &[AtomId], values: &[Value]) -> bool {
        // The batch is vector-free, so a list longer than the in-field area
        // cannot be adopted here.
        if names.len() != values.len()
            || names.len() > INLINE_FIELDS
            || !self.is_fresh_plain_object()
        {
            return false;
        }
        let Some(mut base) = self.map.get() else {
            return false;
        };
        let shape = match base.composite_child(names) {
            Some(shape) => shape,
            _ => {
                let attrs = MapAttrs::new(true, true, true);
                let mut shape = base;
                for name in names {
                    match shape.get_or_create_child(PropertyKey::String(*name), attrs) {
                        Some(child) => shape = child,
                        None => return false,
                    }
                }
                // A duplicate key resolves to an existing descriptor, so the
                // shape then describes fewer keys than the list: neither cache
                // it nor adopt (the per-key path applies the redefinition).
                if shape.descriptor_count() == names.len() {
                    base.set_composite_child(names, shape);
                }
                shape
            }
        };
        self.adopt_vector_free_fields(shape, values)
    }

    /// Adopt the shared arguments shape for `args` plus `length` (and the
    /// mapped form's data `callee`) in one transition instead of one per key.
    /// The descriptor list itself separates the two forms: only the mapped
    /// shape carries `callee`, because the unmapped `callee` accessor is
    /// defined after adoption and never enters the map. The shape is cached in
    /// the Arguments empty map's direct-indexed `(mapped, count)` cache, so it
    /// stays isolated from ordinary shapes and is traced with the base map.
    /// Returns false when the shape does not fit the inline field area or a
    /// guard fails; the caller keeps its per-property loop then.
    fn adopt_arguments_fields(&self, args: &[Value], callee: Value) -> bool {
        let ObjectKind::Arguments(slots) = &self.kind else {
            return false;
        };
        if !self.extensible.get() {
            return false;
        }
        let mapped = slots.is_mapped();
        let count = args.len();
        let tail = if mapped { 2 } else { 1 };
        let Some(total) = count.checked_add(tail) else {
            return false;
        };
        if total > INLINE_FIELDS {
            return false;
        }
        let Some(mut base) = self.map.get() else {
            return false;
        };
        if !base.is_empty() || !self.property_vector_is_empty() {
            return false;
        }
        let shape = match base.arguments_shape(mapped, count) {
            Some(shape) => shape,
            None => {
                let mut shape = base;
                let index_attrs = MapAttrs::new(true, true, true);
                for index in 0..count {
                    let atom = crate::string::index_atom(index as u64);
                    match shape.get_or_create_child(PropertyKey::String(atom), index_attrs) {
                        Some(child) => shape = child,
                        None => return false,
                    }
                }
                let named_attrs = MapAttrs::new(true, false, true);
                match shape.get_or_create_child(PropertyKey::String(length_atom()), named_attrs) {
                    Some(child) => shape = child,
                    None => return false,
                }
                if mapped {
                    match shape.get_or_create_child(PropertyKey::String(callee_atom()), named_attrs)
                    {
                        Some(child) => shape = child,
                        None => return false,
                    }
                }
                if shape.descriptor_count() != total {
                    return false;
                }
                base.set_arguments_shape(mapped, count, shape);
                shape
            }
        };
        for (index, value) in args.iter().enumerate() {
            crate::heap::write_barrier(self, *value);
            self.in_fields[index].set(*value);
        }
        let length_value = Value::Number(count as f64);
        crate::heap::write_barrier(self, length_value);
        self.in_fields[count].set(length_value);
        if mapped {
            crate::heap::write_barrier(self, callee);
            self.in_fields[count + 1].set(callee);
        }
        crate::heap::write_barrier_handle(self, shape);
        self.map.set(Some(shape));
        self.props_deferred.set(true);
        self.bump_named_version();
        true
    }

    /// Whether a map-described key (whose descriptor storage slot
    /// `slot` was resolved through the map) is an own property in the
    /// vector-free state: its field must be written. A constructor-presize
    /// descriptor the body never wrote is a hole (absent), never an own
    /// property — the distinction the deferred presence probes enforce now
    /// that presize objects can enter the deferred state.
    #[inline]
    fn field_written(&self, slot: usize) -> bool {
        self.slot_value(slot).is_some()
    }

    /// Whether any descriptor above `ordinal` (in ordinal order) holds a
    /// written field. The deferred rebuild emits written descriptors in
    /// ordinal order, which equals creation order only while writes ascend the
    /// ordinals, so a hole fill below an already-written descriptor must
    /// leave the vector-free state first (see `define_fresh`).
    fn higher_field_written(&self, map: &Handle<Map>, ordinal: usize) -> bool {
        (ordinal + 1..map.descriptor_count()).any(|higher| {
            map.descriptor_at(higher)
                .is_some_and(|(_, slot, _)| self.field_written(slot))
        })
    }

    /// Enter the vector-free state on a freshly created receiver whose map
    /// pre-describes its keys as unwritten holes (the constructor-presize
    /// birth). The state's invariant — vector empty, every own property a
    /// map descriptor below `INLINE_FIELDS` whose value lives in
    /// `in_fields` — holds from creation (holes read absent through
    /// `field_written`), so marking it deferred at birth is what the
    /// ordinary first define would do anyway, one define earlier. The
    /// runtime's constructor path calls this so the COMPILED constructor
    /// store can serve even the first body-store fill inline (the JIT's
    /// machine fill gate requires the deferred state).
    pub fn enter_vector_free(&self) {
        if self.map.get().is_none() || !self.property_vector_is_empty() {
            return;
        }
        self.props_deferred.set(true);
    }

    /// The shared shape-backed fresh define (both the all-true
    /// CreateDataProperty form and the explicit-attrs boilerplate form): an
    /// ordinary object whose vector is empty and whose map describes its keys
    /// keeps its map + storage slots as the ONLY store while its own
    /// properties are map-described — each define transitions (or fills) a
    /// descriptor and writes the slot with NO authoritative-vector push. The
    /// map carries the explicit attrs, so the shape-backed state represents
    /// non-default attribute sets too (the function boilerplate —
    /// `length`/`name`/`caller`/`arguments`, exactly four keys now that
    /// `prototype` is lazy — stays shape-backed and never spills the property
    /// vector). Entry: the first define on a fresh ordinary object (empty map
    /// and empty vector, so no pre-described hole can be fabricated) or a
    /// constructor-presize map. A dictionary object (no map, non-empty vector)
    /// never re-enters the state. While shape-backed: a described key (a
    /// duplicate define) writes the slot only; a fresh key transitions and
    /// writes its slot; a hole fill out of order or a map that cannot fork
    /// converts to dictionary mode first and appends through the standard
    /// path below (its storage is the vector).
    ///
    /// Returns `None` when the define is refused, else the descriptor ordinal
    /// the key occupies and whether that descriptor is writable. The ordinal
    /// is `None` for a vector-only key (one the map does not describe).
    fn define_fresh(
        &self,
        key: &PropertyKey,
        value: Value,
        writable: bool,
        enumerable: bool,
        configurable: bool,
        allow_arguments: bool,
    ) -> Option<(Option<usize>, bool)> {
        let kind_ok = matches!(self.kind, ObjectKind::Ordinary)
            || (allow_arguments && matches!(self.kind, ObjectKind::Arguments(_)));
        if !kind_ok || !self.extensible.get() {
            return None;
        }
        if matches!(key, PropertyKey::String(_)) {
            self.bump_named_version();
        }
        let attrs = MapAttrs::new(writable, enumerable, configurable);
        // Deferred (vector-free) service: keep map + in_fields as the only
        // store while every own property is a field-addressed descriptor.
        // Entry is the first define on a vector-empty object — either the
        // canonical empty map (a fresh literal or boilerplate object) or a
        // constructor-boilerplate presize map (a non-empty map pre-
        // describing in-object holes, B5.4). While deferred a fill of a
        // described key or a fresh transition below `INLINE_FIELDS` writes
        // the field with NO authoritative-vector push; a hole fill that
        // would reorder creation or a map that cannot fork converts to
        // dictionary mode first and appends through the standard path below
        // (its storage is the vector).
        if let Some(map) = self.map.get()
            && (self.props_deferred.get() || self.property_vector_is_empty())
        {
            if let Some(ordinal) = map.find_ordinal(key) {
                let (_, slot, descriptor_attrs) = map.descriptor_at(ordinal)?;
                // A fresh data define never replaces an accessor descriptor in
                // place: fall back to the full define path, which handles the
                // data/accessor conversion (and its non-configurable checks).
                if descriptor_attrs.is_accessor() {
                    return None;
                }
                // A map-described key. On the presize entry path the
                // descriptor may still be an unwritten hole — filling it is
                // a fresh define, not a duplicate update. Rebuild exactness:
                // materializing emits written descriptors in ordinal order,
                // which equals creation order only while writes ascend the
                // descriptor ordinals, so a hole fill that lands BELOW an
                // already-written descriptor converts to dictionary mode
                // first (the rebuild preserves creation order so far) and
                // appends through the standard path in execution order.
                let written = self.field_written(slot);
                if written || !self.higher_field_written(&map, ordinal) {
                    self.props_deferred.set(true);
                    self.set_slot_value(slot, value);
                    self.bump_generation();
                    return Some((Some(slot), descriptor_attrs.writable()));
                }
                self.materialize_properties();
            } else if let Some((_, slot)) = self.map_add_property_cell_at_ref(key, attrs) {
                // The fork assigned the new descriptor its parent slot count;
                // write the value into that slot. `map_add_property_cell_at`
                // already bumped the generation.
                self.set_slot_value(slot, value);
                self.props_deferred.set(true);
                return Some((Some(slot), writable));
            } else {
                // The map could not fork (a shared-handle mutation limit):
                // fall through to the standard append with the flag clear.
                self.materialize_properties();
            }
        }
        // Part B, B5.3/B5.4: dictionary-mode appends (map None) fall through
        // to the authoritative vector below. If a map survived to this path
        // (a non-dictionary object on an aligned prefix), transition it for
        // the fresh data property and write the field it assigned; a key the
        // map already describes writes its field in place. A fresh key
        // transitions only when the append is aligned (the vector holds
        // exactly the map's described prefix), so the new descriptor's ordinal
        // equals the key's vector position; a misaligned append leaves the key
        // vector-only.
        let mapped = self.map.get().and_then(|m| {
            let ordinal = m.find_ordinal(key)?;
            let (_, slot, attrs) = m.descriptor_at(ordinal)?;
            Some((slot, attrs))
        });
        if mapped.is_some_and(|(_, attrs)| attrs.is_accessor()) {
            return None;
        }
        let field = match mapped {
            Some((slot, _)) => {
                let _ = self.map_set(key, value);
                Some(slot)
            }
            None => {
                let slot = self.map.get().map(|m| m.slot_count());
                if self.map_transition_aligned()
                    && self.map_add_property_cell(key.clone(), attrs).is_some()
                {
                    let _ = self.map_set(key, value);
                    slot
                } else {
                    None
                }
            }
        };
        let position = self.with_property_vector_mut(|props| {
            let position = props.len();
            crate::heap::write_barrier(self, value);
            barrier_key(self, key);
            props.push((
                key.clone(),
                Property::data(value, writable, enumerable, configurable),
            ));
            position
        });
        // The lazy index's incremental maintenance (an append shifts
        // nothing, so the new key maps to its pushed position). Only touch
        // the extension when the index already exists — for fresh objects the
        // extension is absent and the index is built lazily.
        self.property_index_insert(key, position);
        self.bump_generation();
        // A vector-only append is not described by the map, so its position
        // is not one a shape-keyed cell may pin — `field` is `None` then.
        Some((field, writable))
    }

    /// PrivateFieldAdd/PrivateMethodOrAccessorAdd storage (spec 10.2.10,
    /// 10.2.13): append a private element, rejecting a duplicate name.
    pub fn private_element_add(&self, element: PrivateElement) -> Result<(), JsError> {
        if let Some(ext) = self.ext.get()
            && ext
                .private_elements
                .borrow()
                .iter()
                .any(|existing| existing.name_id == element.name_id)
        {
            return Err(JsError::new(
                ErrorKind::TypeError,
                "Cannot add private member to an object that already has it".into(),
            ));
        }
        let mut roots = crate::heap::RootScope::new();
        roots.root_box(self.rooted_self_handle());
        roots.root(&element);
        let ext = self.ext_or_init();
        let mut elements = ext.private_elements.borrow_mut();
        if elements
            .iter()
            .any(|existing| existing.name_id == element.name_id)
        {
            return Err(JsError::new(
                ErrorKind::TypeError,
                "Cannot add private member to an object that already has it".into(),
            ));
        }
        // A private field/method value (or an accessor pair) is a heap edge
        // of the extension box that owns the vector.
        match &element.kind {
            PrivateElementKind::Field(value) | PrivateElementKind::Method(value) => {
                crate::heap::write_barrier(&*ext, *value);
            }
            PrivateElementKind::Accessor { get, set } => {
                for value in [get, set].into_iter().flatten() {
                    crate::heap::write_barrier(&*ext, *value);
                }
            }
        }
        elements.push(element);
        // The object now carries a private element, which script can use to
        // observe its identity, so a host must stop recreating it.
        self.preserve_identity();
        Ok(())
    }

    /// The private element for `name_id`, if the object has been initialized
    /// by the declaring class.
    pub fn private_element(&self, name_id: u64) -> Option<PrivateElement> {
        self.private_elements()?
            .iter()
            .find(|element| element.name_id == name_id)
            .cloned()
    }

    /// Whether `name_id` is in the object's [[PrivateElements]] — the `#x in
    /// obj` brand check (spec 13.11.1).
    pub fn has_private_element(&self, name_id: u64) -> bool {
        self.private_elements()
            .is_some_and(|elements| elements.iter().any(|element| element.name_id == name_id))
    }

    /// spec 7.3.6 DefinePropertyOrThrow.
    pub fn define_property_or_throw(
        &self,
        key: &JsString,
        desc: &PropertyDescriptor,
    ) -> Result<(), JsError> {
        self.define_property_key_or_throw(&PropertyKey::from_js_string(key), desc)
    }

    /// spec 7.3.6 DefinePropertyOrThrow, for a key that may be a symbol.
    pub fn define_property_key_or_throw(
        &self,
        key: &PropertyKey,
        desc: &PropertyDescriptor,
    ) -> Result<(), JsError> {
        if !self.define_property_key(key, desc)? {
            return Err(JsError::new(
                ErrorKind::TypeError,
                "Cannot redefine property".into(),
            ));
        }
        Ok(())
    }

    /// OrdinaryDelete (spec 10.1.10.2) with the arguments-exotic mapping
    /// cleanup (spec 10.4.4.7).
    pub fn delete(&self, key: &JsString) -> Result<bool, JsError> {
        self.delete_key(&PropertyKey::from_js_string(key))
    }

    pub fn delete_key(&self, key: &PropertyKey) -> Result<bool, JsError> {
        if let ObjectKind::Array(slots) = &self.kind
            && let Some(ops) = slots.host_ops()
            && let Some(result) = ops.delete(self, key)
        {
            return result;
        }
        match &self.kind {
            ObjectKind::Proxy(slots) => return crate::proxy::delete(slots, key),
            ObjectKind::IntegerIndexed(slots) => return typed_array_delete(self, slots, key),
            // A dense index element is configurable (w/e/c): delete becomes a
            // hole in the buffer. A non-index key is the generic removal.
            ObjectKind::Array(_) => return self.array_delete(key),
            // A module namespace never deletes an export or @@toStringTag
            // (non-configurable); deleting anything else succeeds (spec
            // 10.4.6.6).
            ObjectKind::ModuleNamespace(slots) => {
                return Ok(
                    !slots.exports.contains(key) && key != &Self::namespace_to_string_tag_key()
                );
            }
            ObjectKind::String(string) => {
                // spec 10.4.3.7: the virtual code-unit index properties are
                // non-configurable; deleting an in-range index fails, out of
                // range falls through to the ordinary delete.
                if let PropertyKey::String(id) = key {
                    let text = lookup(*id);
                    if let Some(index) = canonical_numeric_index_string(text.as_slice())
                        && !index.is_sign_negative()
                        && index.trunc() == index
                        && (index as usize) < string.len()
                    {
                        return Ok(false);
                    }
                }
            }
            ObjectKind::Arguments(slots) => {
                let mapped = slots
                    .parameter_map
                    .as_ref()
                    .map(|map| map.has_own_property_key(key))
                    .transpose()?
                    .unwrap_or(false);
                // A fresh mapped arguments object lives in the shape-backed
                // state (`properties` empty, values in the slots); deleting
                // from the empty vector would silently no-op. The ordinary
                // delete path converts to dictionary mode first for the same
                // reason.
                self.materialize_properties();
                let result = if self.property_vector_is_empty() {
                    true
                } else {
                    self.with_property_vector_mut(|props| {
                        if let Some(index) = props.iter().position(|(name, _)| name == key) {
                            if props[index].1.configurable {
                                props.remove(index);
                                self.clear_property_index();
                                self.drop_map_if_mapped(key);
                                self.bump_generation();
                                self.bump_named_version();
                                true
                            } else {
                                false
                            }
                        } else {
                            true
                        }
                    })
                };
                if result
                    && mapped
                    && let Some(map) = slots.parameter_map.as_ref()
                {
                    map.delete_key(key)?;
                }
                return Ok(result);
            }
            ObjectKind::Host(ops) => {
                if let Some(result) = ops.delete(self, key) {
                    return result;
                }
            }
            _ => {}
        }
        self.ordinary_delete_key(key)
    }

    /// The Array exotic's own [[Delete]] (spec 10.4.2.6): a dense index element
    /// becomes a hole; every other key is the generic own-property removal.
    fn array_delete(&self, key: &PropertyKey) -> Result<bool, JsError> {
        if let ObjectKind::Array(slots) = &self.kind
            && slots.dense.get()
        {
            // A dense array has no `length` entry in its vector, so the
            // generic removal would miss the non-configurable length property.
            if is_length_key(key) {
                return Ok(false);
            }
            if let Some(index) = array_index_of(key) {
                let mut elements = slots.elements_mut();
                if let Some(slot) = elements.get_mut(index as usize) {
                    *slot = Value::hole();
                    self.bump_generation();
                }
                return Ok(true);
            }
        }
        self.ordinary_delete_key(key)
    }

    /// The generic own-property removal every exotic [[Delete]] method ends in.
    fn ordinary_delete_key(&self, key: &PropertyKey) -> Result<bool, JsError> {
        // A shape-backed object converts to dictionary mode first (its own
        // properties exist as map descriptors, so deleting from the empty
        // vector would no-op and leave the map describing a deleted key).
        self.materialize_properties();
        if self.property_vector_is_empty() {
            return Ok(true);
        }
        self.with_property_vector_mut(|props| {
            if let Some(index) = props.iter().position(|(name, _)| name == key) {
                if props[index].1.configurable {
                    props.remove(index);
                    self.clear_property_index();
                    self.drop_map_if_mapped(key);
                    self.bump_generation();
                    self.bump_named_version();
                    Ok(true)
                } else {
                    Ok(false)
                }
            } else {
                Ok(true)
            }
        })
    }

    /// [[OwnPropertyKeys]] (spec 10.1.12.1): array indices ascending, then
    /// strings in insertion order, then symbols.
    pub fn own_property_keys(&self) -> Result<Vec<PropertyKey>, JsError> {
        match &self.kind {
            ObjectKind::Proxy(slots) => crate::proxy::own_property_keys(slots),
            ObjectKind::IntegerIndexed(slots) => Ok(typed_array_own_property_keys(slots, self)),
            ObjectKind::ModuleNamespace(slots) => {
                let mut keys = slots.exports.clone();
                keys.push(PropertyKey::Symbol(well_known("toStringTag")));
                Ok(keys)
            }
            ObjectKind::Array(_) => Ok(array_own_property_keys(self)),
            ObjectKind::String(string) => Ok(string_own_property_keys(string, self)),
            ObjectKind::Host(ops) => match ops.own_property_keys(self) {
                Some(result) => result,
                None => Ok(ordinary_own_property_keys(self)),
            },
            _ => Ok(ordinary_own_property_keys(self)),
        }
    }

    /// OrdinaryOwnPropertyKeys (spec 10.1.12.1) as *for-in* consumes it: the
    /// own string keys in key order, each with its enumerability.
    ///
    /// `own_property_keys` followed by a `get_own_property_key` per key walks
    /// the same property vector twice; this walks it once, which is what a
    /// for-in over an object with a plain property store pays per level.
    /// `None` for a kind whose keys are not the stored vector (an
    /// index-based kind, a proxy, a string, a host object) — those keep the
    /// exact per-kind enumeration.
    pub fn own_string_props(&self) -> Option<Vec<(PropertyKey, bool)>> {
        if !matches!(self.kind, ObjectKind::Ordinary) {
            return None;
        }
        let mut indices: Vec<(u64, PropertyKey, bool)> = Vec::new();
        let mut strings: Vec<(PropertyKey, bool)> = Vec::new();
        if self.props_deferred.get() {
            // Shape-backed: the map descriptors plus written slots are the
            // own-property store, so enumerate them directly without
            // rebuilding (or clearing) the property vector.
            let Some(map) = self.map.get() else {
                return Some(Vec::new());
            };
            for ordinal in 0..map.descriptor_count() {
                let Some((key, slot, attrs)) = map.descriptor_at(ordinal) else {
                    break;
                };
                if !self.deferred_descriptor_present(slot, attrs) {
                    continue;
                }
                if !matches!(key, PropertyKey::String(_)) {
                    continue;
                }
                let enumerable = attrs.enumerable();
                match array_index_of(&key) {
                    Some(index) => indices.push((index, key, enumerable)),
                    None => strings.push((key, enumerable)),
                }
            }
        } else {
            self.with_property_vector(|props| {
                for (key, property) in props.iter() {
                    if !matches!(key, PropertyKey::String(_)) {
                        continue;
                    }
                    let enumerable = property.enumerable;
                    match array_index_of(key) {
                        Some(index) => indices.push((index, key.clone(), enumerable)),
                        None => strings.push((key.clone(), enumerable)),
                    }
                }
            });
        }
        indices.sort_by_key(|(index, _, _)| *index);
        let mut keys = Vec::with_capacity(indices.len() + strings.len());
        keys.extend(
            indices
                .into_iter()
                .map(|(_, key, enumerable)| (key, enumerable)),
        );
        keys.extend(strings);
        Some(keys)
    }

    /// spec 7.3.11 GetMethod: `None` when the property is *undefined* or
    /// absent, a TypeError when it is present but not callable.
    pub fn get_method(&self, key: &JsString) -> Result<Option<Value>, JsError> {
        let value = self.get(key)?;
        if value.is_undefined() || value.is_null() {
            Ok(None)
        } else if is_callable(&value) {
            Ok(Some(value))
        } else {
            Err(JsError::new(
                ErrorKind::TypeError,
                format!("{:?} is not a function", key.to_string_lossy()),
            ))
        }
    }
}

/// OrdinaryOwnPropertyKeys (spec 10.1.12.1) over the stored properties.
fn ordinary_own_property_keys(obj: &JsObject) -> Vec<PropertyKey> {
    let mut indices: Vec<(u64, PropertyKey)> = Vec::new();
    let mut strings = Vec::new();
    let mut symbols = Vec::new();
    if obj.props_deferred.get() {
        // Shape-backed: the map descriptors plus written slots are the
        // own-property store, so enumerate them directly without rebuilding
        // (or clearing) the property vector. Holes (unwritten constructor-
        // presize descriptors) are absent and skipped.
        let Some(map) = obj.map.get() else {
            return Vec::new();
        };
        for ordinal in 0..map.descriptor_count() {
            let Some((key, slot, attrs)) = map.descriptor_at(ordinal) else {
                break;
            };
            if !obj.deferred_descriptor_present(slot, attrs) {
                continue;
            }
            if let Some(index) = array_index_of(&key) {
                indices.push((index, key));
            } else {
                match key {
                    PropertyKey::String(_) => strings.push(key),
                    PropertyKey::Symbol(_) => symbols.push(key),
                }
            }
        }
    } else {
        obj.with_property_vector(|props| {
            for (key, _) in props.iter() {
                if let Some(index) = array_index_of(key) {
                    indices.push((index, key.clone()));
                } else {
                    match key {
                        PropertyKey::String(_) => strings.push(key.clone()),
                        PropertyKey::Symbol(_) => symbols.push(key.clone()),
                    }
                }
            }
        });
    }
    indices.sort_by_key(|(index, _)| *index);
    let mut keys = Vec::with_capacity(indices.len() + strings.len() + symbols.len());
    keys.extend(indices.into_iter().map(|(_, key)| key));
    keys.extend(strings);
    keys.extend(symbols);
    keys
}

/// ArrayOwnPropertyKeys (spec 10.4.2.5): ordinary keys plus the missing
/// index names from `length - 1` down to 0, appended at the end.
/// ArrayExoticObject [[OwnPropertyKeys]] (spec 10.4.2.6): the ordinary keys
/// plus the array-index keys — only those actually present as own properties;
/// holes are not own keys.
fn array_own_property_keys(array: &JsObject) -> Vec<PropertyKey> {
    let ObjectKind::Array(slots) = &array.kind else {
        return ordinary_own_property_keys(array);
    };
    if !slots.dense.get() {
        return ordinary_own_property_keys(array);
    }
    // Dense: present buffer elements first (indices ascending, holes
    // absent), then `length` (synthesized from the cell — it precedes every
    // later named string), then named string props in insertion order, then
    // symbols — the ordinary [[OwnPropertyKeys]] order.
    let mut keys = Vec::new();
    let elements = slots.elements();
    for (i, element) in elements.iter().enumerate() {
        if !element.is_hole() {
            keys.push(PropertyKey::from_index(i as u64));
        }
    }
    drop(elements);
    keys.push(length_key());
    array.with_property_vector(|props| {
        let mut strings = Vec::new();
        let mut symbols = Vec::new();
        for (name, _) in props.iter() {
            match name {
                PropertyKey::String(_) if !is_length_key(name) => strings.push(name.clone()),
                PropertyKey::String(_) => {}
                PropertyKey::Symbol(_) => symbols.push(name.clone()),
            }
        }
        keys.extend(strings);
        keys.extend(symbols);
    });
    keys
}

/// StringOwnPropertyKeys (spec 10.4.3.4): code-unit indices first, then own
/// array-index keys at or beyond the length, then strings, then symbols.
fn string_own_property_keys(string: &JsString, obj: &JsObject) -> Vec<PropertyKey> {
    let mut keys = Vec::new();
    for i in 0..string.len() {
        keys.push(PropertyKey::from_index(i as u64));
    }
    obj.with_property_vector(|props| {
        let mut late_indices: Vec<(u64, PropertyKey)> = Vec::new();
        let mut strings = Vec::new();
        let mut symbols = Vec::new();
        for (key, _) in props.iter() {
            if let Some(index) = array_index_of(key) {
                if index >= string.len() as u64 {
                    late_indices.push((index, key.clone()));
                }
            } else {
                match key {
                    PropertyKey::String(_) => strings.push(key.clone()),
                    PropertyKey::Symbol(_) => symbols.push(key.clone()),
                }
            }
        }
        late_indices.sort_by_key(|(index, _)| *index);
        keys.extend(late_indices.into_iter().map(|(_, key)| key));
        keys.extend(strings);
        keys.extend(symbols);
    });
    keys
}

/// StringGetOwnProperty (spec 10.4.3.1): the virtual non-writable,
/// enumerable, non-configurable single-code-unit data property.
fn string_get_own_property(string: &JsString, key: &PropertyKey) -> Option<Property> {
    let PropertyKey::String(id) = key else {
        return None;
    };
    let text = lookup(*id);
    let index = canonical_numeric_index_string(text.as_slice())?;
    // spec 10.4.3.1: -0 and any negative index are not string elements.
    if index.is_sign_negative() || index.trunc() != index {
        return None;
    }
    let length = string.len() as f64;
    if index >= length {
        return None;
    }
    let unit = string.as_slice().get(index as usize)?;
    Some(Property::data(
        Value::String(Handle::new(JsString::from_utf16(&[*unit]))),
        false,
        true,
        false,
    ))
}

/// ValidateAndApplyPropertyDescriptor with no object to apply to
/// (spec 10.1.6.2 IsCompatiblePropertyDescriptor).
pub(crate) fn is_compatible_property_descriptor(
    extensible: bool,
    desc: &PropertyDescriptor,
    current: Option<&Property>,
) -> Result<bool, JsError> {
    validate_and_apply(
        None,
        &PropertyKey::from_utf8(""),
        extensible,
        desc,
        current.cloned(),
    )
}

/// ValidateAndApplyPropertyDescriptor (spec 10.1.6.4). When `obj` is
/// `Some`, the validated descriptor is applied to the stored property.
/// A2: record the write barrier for every heap reference the `property` being
/// stored into `target` holds — its data value, or an accessor pair.
pub(crate) fn barrier_property(target: &JsObject, property: &Property) {
    match &property.kind {
        PropertyKind::Data { value, .. } => crate::heap::write_barrier(target, *value),
        PropertyKind::Accessor { get, set } => {
            for value in [get, set] {
                if !value.is_undefined() {
                    crate::heap::write_barrier(target, *value);
                }
            }
        }
    }
}

/// A2: record the write barrier for a property *key* being added to `target`.
///
/// The key is a heap reference when it is a symbol — a string key is an atom id,
/// which the atom table roots — so growing a property table by a symbol-keyed
/// entry on an object the collector has already promoted is an `old -> young`
/// edge like any other. It has to be recorded here rather than in
/// [`barrier_property`], which sees only the value: the key lives in the table
/// entry beside the property, and a key no barrier recorded is a `Symbol` box a
/// minor sweep drops out of a live table.
pub(crate) fn barrier_key(target: &JsObject, key: &PropertyKey) {
    if let PropertyKey::Symbol(symbol) = key {
        crate::heap::write_barrier_handle(target, *symbol);
    }
}

/// The pure ValidateAndApplyPropertyDescriptor decision for an EXISTING own
/// property (spec 10.1.6.4 steps 3-5): the invariant checks and the resulting
/// stored property, computed without touching storage so both the dictionary
/// vector path and the shape-backed define path share one implementation.
enum ExistingPropertyDecision {
    Reject,
    Unchanged,
    Apply(Property),
}

fn decide_existing_property(
    desc: &PropertyDescriptor,
    current: &Property,
) -> ExistingPropertyDecision {
    // spec step 3: an empty descriptor leaves the property untouched.
    if desc.is_empty() {
        return ExistingPropertyDecision::Unchanged;
    }
    // spec step 4: invariant checks against a non-configurable current.
    if !current.configurable {
        if desc.configurable == Some(true) {
            return ExistingPropertyDecision::Reject;
        }
        if let Some(enumerable) = desc.enumerable
            && enumerable != current.enumerable
        {
            return ExistingPropertyDecision::Reject;
        }
        if !desc.is_generic_descriptor() && desc.is_accessor_descriptor() != current.is_accessor() {
            return ExistingPropertyDecision::Reject;
        }
        if current.is_accessor() {
            if let Some(get) = &desc.get
                && !same_value(get, &current.getter().unwrap_or(Value::Undefined))
            {
                return ExistingPropertyDecision::Reject;
            }
            if let Some(set) = &desc.set
                && !same_value(set, &current.setter().unwrap_or(Value::Undefined))
            {
                return ExistingPropertyDecision::Reject;
            }
        } else if current.writable() == Some(false) {
            if desc.writable == Some(true) {
                return ExistingPropertyDecision::Reject;
            }
            // A non-configurable, non-writable data property must keep its
            // value: the check applies whether Desc states `writable: false`
            // or omits it (spec 10.1.6.4 step 4.d).
            if let Some(value) = &desc.value
                && !same_value(value, &current.value().unwrap_or(Value::Undefined))
            {
                return ExistingPropertyDecision::Reject;
            }
        }
    }
    // spec step 5: apply — converting between data and accessor when the
    // descriptor changes kind.
    let mut next = current.clone();
    if next.is_data() && desc.is_accessor_descriptor() {
        next = Property::accessor(desc.get, desc.set, next.enumerable, next.configurable);
    } else if next.is_accessor() && desc.is_data_descriptor() {
        next = Property::data(
            desc.value.unwrap_or(Value::Undefined),
            desc.writable.unwrap_or(false),
            next.enumerable,
            next.configurable,
        );
    }
    if let (Some(value), PropertyKind::Data { value: slot, .. }) = (&desc.value, &mut next.kind) {
        *slot = *value;
    }
    if let (Some(writable), PropertyKind::Data { writable: slot, .. }) =
        (desc.writable, &mut next.kind)
    {
        *slot = writable;
    }
    if let Some(enumerable) = desc.enumerable {
        next.enumerable = enumerable;
    }
    if let Some(configurable) = desc.configurable {
        next.configurable = configurable;
    }
    if let (Some(get), PropertyKind::Accessor { get: slot, .. }) = (&desc.get, &mut next.kind) {
        *slot = *get;
    }
    if let (Some(set), PropertyKind::Accessor { set: slot, .. }) = (&desc.set, &mut next.kind) {
        *slot = *set;
    }
    ExistingPropertyDecision::Apply(next)
}

fn validate_and_apply(
    obj: Option<&JsObject>,
    key: &PropertyKey,
    extensible: bool,
    desc: &PropertyDescriptor,
    current: Option<Property>,
) -> Result<bool, JsError> {
    let Some(current) = current else {
        // spec steps 2a-2e: a new property requires an extensible object.
        if !extensible {
            return Ok(false);
        }
        let Some(obj) = obj else {
            return Ok(true);
        };
        let mut complete = desc.clone();
        complete.complete();
        let Some(property) = Property::from_descriptor(&complete) else {
            return Ok(false);
        };
        barrier_property(obj, &property);
        barrier_key(obj, key);
        let position = obj.with_property_vector_mut(|props| {
            let position = props.len();
            props.push((key.clone(), property.clone()));
            position
        });
        if matches!(key, PropertyKey::String(_)) {
            obj.bump_named_version();
        }
        // Part B, B5.3: a fresh data property defined through the full path
        // transitions the map when its attributes allow, so the map read
        // path serves it like a `fresh_data_define`.
        obj.sync_map_after_define(key, &property);
        // Maintain the lazy index incrementally: an append shifts nothing, so
        // the new key maps to its pushed position (a full rebuild would make
        // sequential fills O(n^2) — the property-escape fixtures build
        // 10k-element arrays).
        obj.property_index_insert(key, position);
        return Ok(true);
    };
    let next = match decide_existing_property(desc, &current) {
        ExistingPropertyDecision::Reject => return Ok(false),
        ExistingPropertyDecision::Unchanged => return Ok(true),
        ExistingPropertyDecision::Apply(next) => next,
    };
    let Some(obj) = obj else {
        return Ok(true);
    };
    let applied = next;
    let updated = if obj.property_vector_is_empty() {
        false
    } else {
        obj.with_property_vector_mut(|props| {
            let position = if props.len() >= 16 {
                obj.property_index_lookup(&*props, key)
            } else {
                props.iter().position(|(name, _)| name == key)
            };
            if let Some(position) = position {
                barrier_property(obj, &applied);
                props[position].1 = applied.clone();
                true
            } else {
                false
            }
        })
    };
    if updated {
        // A redefined string-keyed property on an Array is still a named
        // own-property change the compiled chain probes must observe.
        if matches!(obj.kind, ObjectKind::Array(_)) && matches!(key, PropertyKey::String(_)) {
            obj.bump_named_version();
        }
        // Part B, B5.3: a shape-backed object was converted to dictionary
        // mode before the apply; any map still present on an ordinary object
        // is dropped so the dictionary vector stays authoritative.
        obj.sync_map_after_define(key, &applied);
    }
    Ok(true)
}

/// OrdinaryGet (spec 10.1.8.3): walk the prototype chain, invoking accessor
/// getters with the receiver.
fn ordinary_get(obj: &JsObject, key: &PropertyKey, receiver: Value) -> Result<Value, JsError> {
    if let Some(desc) = obj.get_own_property_key(key)? {
        return match desc.kind {
            PropertyKind::Data { value, .. } => Ok(value),
            PropertyKind::Accessor { get, .. } => {
                if !get.is_undefined() && is_callable(&get) {
                    call(&get, receiver, &[])
                } else {
                    Ok(Value::Undefined)
                }
            }
        };
    }
    match obj.get_prototype_of()? {
        // spec 10.1.9.1 step 5: recurse through the parent's own [[Get]]
        // (a proxy parent runs its get trap, an Integer-Indexed exotic its
        // indexed read), not the ordinary walk.
        Some(parent) => parent.get_with_receiver_key(key, receiver),
        None => Ok(Value::Undefined),
    }
}

/// OrdinarySet (spec 10.1.9.3).
fn ordinary_set(
    obj: &JsObject,
    key: &PropertyKey,
    value: Value,
    receiver: Value,
    throw: bool,
) -> Result<bool, JsError> {
    let own_desc = obj.get_own_property_key(key)?;
    ordinary_set_with_own_descriptor(obj, key, value, receiver, own_desc, throw)
}

/// OrdinarySetWithOwnDescriptor (spec 10.1.9.4).
fn ordinary_set_with_own_descriptor(
    obj: &JsObject,
    key: &PropertyKey,
    value: Value,
    receiver: Value,
    own_desc: Option<Property>,
    throw: bool,
) -> Result<bool, JsError> {
    let Some(own_desc) = own_desc else {
        // spec steps 1a-1c: not an own property — recurse into the parent's
        // [[Set]], or a synthesized writable data descriptor at the end of
        // the chain whose write lands on the receiver.
        if let Some(parent) = obj.get_prototype_of()? {
            return parent.set_with_receiver_key(key, value, receiver, throw);
        }
        return receiver_data_write(&receiver, key, value, throw);
    };
    match own_desc.kind {
        // spec steps 2a-2e: a writable data property on the receiver.
        PropertyKind::Data { writable, .. } => {
            if !writable {
                return set_failure(throw, key);
            }
            receiver_data_write(&receiver, key, value, throw)
        }
        // spec steps 3a-3e: an accessor — invoke the setter.
        PropertyKind::Accessor { set, .. } => {
            if !set.is_undefined() && is_callable(&set) {
                call(&set, receiver, &[value])?;
                Ok(true)
            } else {
                if throw {
                    return Err(JsError::new(
                        ErrorKind::TypeError,
                        format!(
                            "Cannot set property {:?} which has only a getter",
                            key.display_string()
                        ),
                    ));
                }
                Ok(false)
            }
        }
    }
}

/// spec 10.1.3.3 steps 2b-2e: write a data value to the receiver, checking
/// the receiver's own descriptor first (a proxy receiver runs its
/// getOwnPropertyDescriptor and defineProperty traps).
fn receiver_data_write(
    receiver: &Value,
    key: &PropertyKey,
    value: Value,
    throw: bool,
) -> Result<bool, JsError> {
    if !receiver.is_object() && !receiver.is_function() {
        return Ok(false);
    }
    if let Some(existing) = receiver_get_own_property(receiver, key)? {
        if !existing.is_data() || existing.writable() != Some(true) {
            return Ok(false);
        }
        let value_desc = PropertyDescriptor {
            value: Some(value),
            writable: None,
            get: None,
            set: None,
            enumerable: None,
            configurable: None,
        };
        return receiver_define_property(receiver, key, &value_desc);
    }
    receiver_create_data_property(receiver, key, value, throw)
}

fn set_failure(throw: bool, key: &PropertyKey) -> Result<bool, JsError> {
    if throw {
        return Err(JsError::new(
            ErrorKind::TypeError,
            format!(
                "Cannot assign to read only property {:?}",
                key.display_string()
            ),
        ));
    }
    Ok(false)
}

/// spec 10.1.9.4 step 2e: CreateDataProperty on the receiver. The receiver
/// must be an object; primitives fail the [[Set]].
fn receiver_create_data_property(
    receiver: &Value,
    key: &PropertyKey,
    value: Value,
    throw: bool,
) -> Result<bool, JsError> {
    let created = if let Some(obj) = receiver.as_object() {
        obj.create_data_property_key(key, value)?
    } else if let Some(f) = receiver.as_function() {
        f.object.create_data_property_key(key, value)?
    } else {
        false
    };
    if created {
        Ok(true)
    } else if throw {
        // spec 10.1.9.3 step 3.e.ii: CreateDataProperty failing on a
        // non-extensible receiver with Throw true is a TypeError.
        Err(JsError::new(
            ErrorKind::TypeError,
            format!(
                "Cannot create property {:?} on a non-extensible object",
                key.display_string()
            ),
        ))
    } else {
        Ok(false)
    }
}

/// `Receiver.[[GetOwnProperty]]` through a language value.
fn receiver_get_own_property(
    receiver: &Value,
    key: &PropertyKey,
) -> Result<Option<Property>, JsError> {
    if let Some(obj) = receiver.as_object() {
        obj.get_own_property_key(key)
    } else if let Some(f) = receiver.as_function() {
        f.object.get_own_property_key(key)
    } else {
        Ok(None)
    }
}

/// `Receiver.[[DefineOwnProperty]]` through a language value.
fn receiver_define_property(
    receiver: &Value,
    key: &PropertyKey,
    desc: &PropertyDescriptor,
) -> Result<bool, JsError> {
    if let Some(obj) = receiver.as_object() {
        obj.define_property_key(key, desc)
    } else if let Some(f) = receiver.as_function() {
        f.object.define_property_key(key, desc)
    } else {
        Ok(false)
    }
}

/// Whether a dense array's buffer holds a materialized (non-hole) element at
/// `index` — the only state in which a value-only descriptor preserves the
/// canonical w/e/c attributes (see `array_define_own_property`).
fn dense_element_present(slots: &ArraySlots, index: u64) -> bool {
    let elements = slots.elements();
    matches!(elements.get(index as usize), Some(value) if !value.is_hole())
}

/// The shared dense index store: store `value` at `index` on a dense array
/// (an append, an in-place update, or a grow). `Some(true)` stored,
/// `Some(false)` rejected (a grow beyond `length` on a non-extensible
/// array), `None` not applicable (not dense, or the hole span is huge —
/// spill and run the generic path).
fn dense_index_define(array: &JsObject, index: u64, value: Value) -> Option<bool> {
    let ObjectKind::Array(slots) = &array.kind else {
        return None;
    };
    if !slots.dense.get() {
        return None;
    }
    let length = slots.length.get();
    if (index as f64) >= length && !array.extensible.get() {
        return Some(false);
    }
    // A huge hole span (e.g. `a[2^31] = v`) must not materialize billions
    // of slots: spill, and the generic index define grows the length
    // through the properties path.
    let elements_len = slots.elements().len();
    if index as usize > elements_len + DENSE_HOLE_SPILL_CAP {
        return None;
    }
    crate::heap::write_barrier_element(&**slots, value, index);
    let mut elements = slots.elements_mut();
    if elements.len() <= index as usize {
        elements.resize(index as usize + 1, Value::hole());
    }
    elements[index as usize] = value;
    if (index as f64) >= length {
        slots.length.set(index as f64 + 1.0);
        array.write_length_mirror(index as f64 + 1.0);
    }
    array.bump_generation();
    Some(true)
}

/// ArrayDefineOwnProperty (spec 10.4.2.1): `length` goes through
/// ArraySetLength; array-index definitions keep `length` one past the index.
fn array_define_own_property(
    array: &JsObject,
    key: &PropertyKey,
    desc: &PropertyDescriptor,
) -> Result<bool, JsError> {
    if is_length_key(key) {
        return array_set_length(array, desc);
    }
    let Some(index) = array_index_of(key) else {
        return array.ordinary_define_own_property(key, desc);
    };
    // Dense: a canonical w/e/c data descriptor writes the buffer — an
    // append, an in-place update, or a grow (a canonical define on a fresh
    // index is exactly CreateDataProperty). A value-only descriptor is a
    // plain element write only when the element already exists: the [[Set]]
    // re-define path (receiver_data_write, spec 10.1.3.3 — reached by every
    // compound assignment whose store lands on the generic member path)
    // writes `{value}` with the attributes absent, and the existing dense
    // element's canonical w/e/c attributes are preserved. On an absent index
    // (past `elem_len`, or a hole) spec 6.2.6 CompletePropertyDescriptor
    // completes the missing attributes to *false*, so that create is a
    // non-w/e/c property and must run the generic index define. Anything
    // else spills and runs the generic index define below, which then sees
    // the materialized elements.
    if let ObjectKind::Array(slots) = &array.kind
        && slots.dense.get()
        && desc.value.is_some()
        && !desc.is_accessor_descriptor()
        && let Some(value) = desc.value
        && ((desc.writable == Some(true)
            && desc.enumerable == Some(true)
            && desc.configurable == Some(true))
            || (desc.writable.is_none()
                && desc.enumerable.is_none()
                && desc.configurable.is_none()
                && dense_element_present(slots, index)))
    {
        // The shared dense store: `None` (a huge hole span) spills and runs
        // the generic index define below, which then sees the materialized
        // elements.
        if let Some(result) = dense_index_define(array, index, value) {
            return Ok(result);
        }
    }
    if let ObjectKind::Array(slots) = &array.kind
        && slots.dense.get()
    {
        if *SPILL_TRACE.get_or_init(|| std::env::var_os("SLAG_JIT_SPILL_TRACE").is_some()) {
            eprintln!(
                "define-spill obj={} index={} w={:?} e={:?} c={:?} accessor={}",
                array.id,
                index,
                desc.writable,
                desc.enumerable,
                desc.configurable,
                desc.is_accessor_descriptor()
            );
        }
        array.spill_dense_array(slots, "define");
    }
    {
        let length_desc = array
            .ordinary_get_own_property(&length_key())?
            .expect("arrays always have a length property");
        let PropertyKind::Data {
            value: length_value,
            writable,
        } = &length_desc.kind
        else {
            return Err(JsError::new(
                ErrorKind::TypeError,
                "array length is not a data property".into(),
            ));
        };
        let length = match length_value.kind() {
            ValueKind::Number(n) => n,
            _ => {
                return Err(JsError::new(
                    ErrorKind::TypeError,
                    "array length is not a Number".into(),
                ));
            }
        };
        if (index as f64) >= length && !writable {
            return Ok(false);
        }
        // Fast path: appending a new element at `length` (own index
        // properties never exceed the length, so the key cannot exist) pushes
        // the property and bumps `length` in place — the generic define
        // re-scans the linear property store, making sequential fills
        // quadratic (the property-escape fixtures build 10k-element arrays
        // via `codePoints[length++] = …`). The last-entry check verifies the
        // dense-append shape; any deviation falls back to the generic path.
        if (index as f64) >= length
            && array.extensible.get()
            && desc.value.is_some()
            && desc.writable.is_some()
            && desc.enumerable.is_some()
            && desc.configurable.is_some()
            && !desc.is_accessor_descriptor()
            && array.with_property_vector(|props| match props.last() {
                Some((last_key, last_prop)) => {
                    (length == 0.0 && array_index_of(last_key).is_none())
                        || (length > 0.0
                            && array_index_of(last_key) == Some(length as u64 - 1)
                            && last_prop.is_data())
                }
                None => false,
            })
            && let Some(value) = desc.value
        {
            return array.with_property_vector_mut(|props| {
                let position = props.len();
                props.push((
                    key.clone(),
                    Property {
                        kind: PropertyKind::Data {
                            value,
                            writable: desc.writable.unwrap_or(true),
                        },
                        enumerable: desc.enumerable.unwrap_or(true),
                        configurable: desc.configurable.unwrap_or(true),
                    },
                ));
                // Maintain the lazy index incrementally (an append shifts
                // nothing) instead of invalidating: the next member lookup on a
                // growing array would rebuild it from scratch, making sequential
                // fills O(n^2).
                array.property_index_insert(key, position);
                // `length` is always the first entry; update it in place.
                if let Some((_, length_prop)) = props.first_mut()
                    && let PropertyKind::Data { value: slot, .. } = &mut length_prop.kind
                {
                    *slot = Value::Number(index as f64 + 1.0);
                }
                array.bump_generation();
                Ok(true)
            });
        }
        if !array.ordinary_define_own_property(key, desc)? {
            return Ok(false);
        }
        if (index as f64) >= length {
            let mut new_length = length_desc.clone();
            if let PropertyKind::Data { value, .. } = &mut new_length.kind {
                *value = Value::Number(index as f64 + 1.0);
            }
            array.ordinary_define_own_property(&length_key(), &new_length.to_descriptor())?;
        }
        Ok(true)
    }
}

/// ArraySetLength (spec 10.4.2.4).
fn array_set_length(array: &JsObject, desc: &PropertyDescriptor) -> Result<bool, JsError> {
    let Some(value) = &desc.value else {
        // A length define without a value only changes attributes; a
        // non-writable request cannot be represented dense (dense length is
        // always writable), so spill before the generic define applies it.
        if let ObjectKind::Array(slots) = &array.kind
            && slots.dense.get()
            && desc.writable == Some(false)
        {
            array.spill_dense_array(slots, "len-nonwritable");
        }
        return array.ordinary_define_own_property(&length_key(), desc);
    };
    let new_length = crate::convert::to_uint32(crate::convert::to_number(value)?);
    let number_length = crate::convert::to_number(value)?;
    if !same_value_zero(
        &Value::Number(new_length as f64),
        &Value::Number(number_length),
    ) {
        return Err(JsError::new(
            ErrorKind::RangeError,
            "Invalid array length".into(),
        ));
    }
    let mut new_length_desc = desc.clone();
    new_length_desc.value = Some(Value::Number(new_length as f64));
    let old_length_desc = array
        .ordinary_get_own_property(&length_key())?
        .expect("arrays always have a length property");
    let old_length = old_length_desc
        .value()
        .and_then(|v| v.as_number())
        .unwrap_or(f64::NAN);
    if (new_length as f64) >= old_length {
        // Grow: for a dense array set the cell and mirror — the buffer
        // stays short (reads past it are holes). A non-writable request
        // spills so the generic define applies it. The fast path may only
        // skip validation for a descriptor that is compatible with the
        // canonical length (writable, non-enumerable, non-configurable) —
        // a `configurable: true` / `enumerable: true` / accessor request
        // must run the generic define, which throws (spec 10.4.2.4 step 8
        // is OrdinaryDefineOwnProperty, so the non-configurable length
        // invariant still applies).
        if let ObjectKind::Array(slots) = &array.kind
            && slots.dense.get()
            && new_length_desc.writable != Some(false)
            && new_length_desc.configurable != Some(true)
            && new_length_desc.enumerable != Some(true)
            && !new_length_desc.is_accessor_descriptor()
        {
            slots.length.set(new_length as f64);
            array.write_length_mirror(new_length as f64);
            array.bump_generation();
            return Ok(true);
        }
        if let ObjectKind::Array(slots) = &array.kind
            && slots.dense.get()
        {
            array.spill_dense_array(slots, "len-desc");
        }
        return array.ordinary_define_own_property(&length_key(), &new_length_desc);
    }
    if old_length_desc.writable() != Some(true) {
        return Ok(false);
    }
    let new_writable =
        if new_length_desc.writable.is_none() || new_length_desc.writable == Some(true) {
            true
        } else {
            new_length_desc.writable = Some(true);
            false
        };
    // Dense truncation: the buffer is authoritative, so truncate it, set
    // the cell, and mirror `length` (the generic per-element deletes below
    // would not see the buffer elements). A request that makes `length`
    // non-writable cannot be represented dense — spill first.
    if let ObjectKind::Array(slots) = &array.kind
        && slots.dense.get()
    {
        if !new_writable {
            array.spill_dense_array(slots, "len-attr");
        } else if new_length_desc.configurable != Some(true)
            && new_length_desc.enumerable != Some(true)
            && !new_length_desc.is_accessor_descriptor()
        {
            slots.elements_mut().truncate(new_length as usize);
            slots.length.set(new_length as f64);
            array.write_length_mirror(new_length as f64);
            array.bump_generation();
            return Ok(true);
        }
    }
    if !array.ordinary_define_own_property(&length_key(), &new_length_desc)? {
        return Ok(false);
    }
    // spec step 13: delete elements at or beyond the new length, descending;
    // on failure pin the length to the first undeletable index.
    let keys = array.own_property_keys()?;
    let mut to_delete: Vec<u64> = keys
        .iter()
        .filter_map(array_index_of)
        .filter(|index| *index >= new_length as u64)
        .collect();
    // Dense truncation fast path: when the own properties are exactly
    // `length` plus the dense range 0..old_length-1 (no holes, no extra
    // props), all configurable data elements, the deleted indices are the
    // store's tail — one truncate instead of per-element deletes (each an
    // O(n) scan + remove + index-map rebuild, which made the fixture
    // harness's repeated `arr.length = 0` resets quadratic).
    // `own_property_keys` returns indices ascending first, then strings, so
    // the dense shape is `["0".."old_length-1", "length"]`. The index keys
    // are compared by ATOM against the memoized canonical index atoms
    // (`PropertyKey::from_index`), not by re-parsing each key's string
    // through the interner (`array_index_of`'s `lookup` — ~4x slower and
    // lock-bound on the 10k-key resets).
    let spilled = !matches!(
        &array.kind,
        ObjectKind::Array(slots) if slots.dense.get()
    );
    let dense = spilled
        && keys.len() == old_length as usize + 1
        && (0..old_length as u64).all(|i| keys[i as usize] == PropertyKey::from_index(i))
        && keys.last().is_some_and(is_length_key);
    if dense {
        let truncated = array.with_property_vector_mut(|props| {
            if props
                .first()
                .is_some_and(|(stored, _)| is_length_key(stored))
                && props
                    .iter()
                    .skip(1)
                    .all(|(_, p)| p.configurable && matches!(p.kind, PropertyKind::Data { .. }))
            {
                props.truncate(new_length as usize + 1);
                if let Some((_, length_prop)) = props.first_mut()
                    && let PropertyKind::Data { value: slot, .. } = &mut length_prop.kind
                {
                    *slot = Value::Number(new_length as f64);
                }
                true
            } else {
                false
            }
        });
        if truncated {
            array.clear_property_index();
            array.bump_generation();
            if !new_writable {
                let writable_false = PropertyDescriptor {
                    value: None,
                    writable: Some(false),
                    get: None,
                    set: None,
                    enumerable: None,
                    configurable: None,
                };
                array.ordinary_define_own_property(&length_key(), &writable_false)?;
            }
            return Ok(true);
        }
        // The dense shape check passed but not all elements are configurable
        // data — fall through to the per-element deletes; the borrow was
        // released before this point (each delete re-enters the property store).
    }
    to_delete.sort_unstable_by(|a, b| b.cmp(a));
    for index in to_delete {
        let key = PropertyKey::from_index(index);
        if !array.delete_key(&key)? {
            new_length_desc.value = Some(Value::Number(index as f64 + 1.0));
            if !new_writable {
                new_length_desc.writable = Some(false);
            }
            array.ordinary_define_own_property(&length_key(), &new_length_desc)?;
            return Ok(false);
        }
    }
    if !new_writable {
        let writable_false = PropertyDescriptor {
            value: None,
            writable: Some(false),
            get: None,
            set: None,
            enumerable: None,
            configurable: None,
        };
        array.ordinary_define_own_property(&length_key(), &writable_false)?;
    }
    Ok(true)
}

/// Arguments [[DefineOwnProperty]] (spec 10.4.4.5): keep the parameter map
/// in sync — detach the mapping when a mapped property becomes
/// non-writable, an accessor, or gets a new value.
fn arguments_define_own_property(
    args: &JsObject,
    slots: &Handle<ArgumentsSlots>,
    key: &PropertyKey,
    desc: &PropertyDescriptor,
) -> Result<bool, JsError> {
    let Some(map) = slots.parameter_map.as_ref() else {
        return args.ordinary_define_own_property(key, desc);
    };
    let is_mapped = map.has_own_property_key(key)?;
    let mut new_arg_desc = desc.clone();
    if is_mapped
        && desc.is_data_descriptor()
        && desc.value.is_none()
        && desc.writable == Some(false)
    {
        new_arg_desc.value = Some(map.get_key(key)?);
    }
    if !args.ordinary_define_own_property(key, &new_arg_desc)? {
        return Ok(false);
    }
    if is_mapped {
        if desc.is_accessor_descriptor() {
            map.delete_key(key)?;
        } else {
            if let Some(value) = &desc.value {
                map.set_key(key, *value, false)?;
            }
            if desc.writable == Some(false) {
                map.delete_key(key)?;
            }
        }
    }
    Ok(true)
}

/// CanonicalNumericIndexString (spec 7.1.21) restricted to the canonical
/// decimal integers the engine needs: *"-0"* maps to -0, other strings must
/// round-trip ToNumber/ToString. Non-integers and huge magnitudes return
/// `None` (they are never valid string indices).
fn canonical_numeric_index_string(text: &[u16]) -> Option<f64> {
    // spec 7.1.21 CanonicalNumericIndexString: "-0" is its own case; any
    // other string must round-trip through ToNumber → ToString (so "-1" and
    // "1.1" are canonical while "01", "1e2", and "0x10" are not).
    if text == [b'-' as u16, b'0' as u16] {
        return Some(-0.0);
    }
    let value = crate::convert::string_numeric_literal(text);
    let roundtrip = crate::number::to_string(value);
    (roundtrip.as_slice() == text).then_some(value)
}

/// CanonicalNumericIndexString (spec 7.1.21) for a property key: `None` for
/// symbol keys.
fn canonical_index(key: &PropertyKey) -> Option<f64> {
    let PropertyKey::String(id) = key else {
        return None;
    };
    canonical_numeric_index_string(lookup(*id).as_slice())
}

/// spec 7.1.21: whether `key` is a canonical numeric index string. An
/// Integer-Indexed exotic intercepts every such key — valid or not — so a
/// generic resolution must not treat one as an ordinary name (`"1.5"` is
/// index-like and reads *undefined* without consulting the prototype).
pub fn is_canonical_numeric_index(key: &PropertyKey) -> bool {
    canonical_index(key).is_some()
}

/// Whether `key` is a canonical numeric index string (spec 7.1.21); the
/// Integer-Indexed exotic [[Get]]/[[Set]]/[[HasProperty]]/… intercept these,
/// so property reads on a TypedArray must not consult the prototype chain.
pub fn is_canonical_index_key(key: &PropertyKey) -> bool {
    canonical_index(key).is_some()
}

/// Parse a canonical non-negative decimal integer (no leading zeros).
fn parse_canonical_u64(text: &[u16]) -> Option<u64> {
    if text.is_empty() {
        return None;
    }
    if text[0] == b'0' as u16 && text.len() > 1 {
        return None;
    }
    let mut value = 0u64;
    for &unit in text {
        if !matches!(unit, 0x30..=0x39) {
            return None;
        }
        value = value
            .checked_mul(10)?
            .checked_add((unit - b'0' as u16) as u64)?;
    }
    Some(value)
}

/// spec 6.1.7.1: an array index is a canonical integer string with value in
/// [0, 2^32 - 2]. Returns the numeric value, or `None`.
pub fn array_index_of(key: &PropertyKey) -> Option<u64> {
    let PropertyKey::String(id) = key else {
        return None;
    };
    let value = parse_canonical_u64(lookup(*id).as_slice())?;
    if value <= 0xFFFF_FFFE {
        Some(value)
    } else {
        None
    }
}

/// The current number of elements a TypedArray view covers: for an auto-length
/// view (resizable buffer without an explicit length) this tracks the buffer's
/// current byte length; for a fixed-length view the elements are zero when the
/// buffer has shrunk below the view's byte range and restored when it grows
/// back (spec 25.2.2.1 steps 12-14 with resizable buffers). A detached view
/// covers zero elements (spec 25.2.3.1: the length getter returns 0 when the
/// buffer is detached).
pub fn typed_array_effective_length(slots: &TypedArraySlots) -> usize {
    if slots.buffer.is_detached() {
        return 0;
    }
    let element_size = slots.element_type.size();
    if slots.auto_length {
        slots.buffer.byte_length().saturating_sub(slots.byte_offset) / element_size
    } else if !slots.buffer.is_resizable()
        || slots.byte_offset + slots.byte_length <= slots.buffer.byte_length()
    {
        // A fixed view over a non-resizable buffer was validated at creation
        // and only detach can invalidate it, so its length is the stored
        // [[ArrayLength]] — no live byte-length read (which borrows the block)
        // per access. A fixed view over a resizable buffer keeps its length
        // only while the buffer has not shrunk below its byte range.
        slots.array_length
    } else {
        0
    }
}

/// Whether a canonical u64 index (a non-negative integral value, as the
/// runtime's numeric element fast paths produce) addresses an element of
/// `slots`. A detached buffer covers none (spec 10.4.7.4 IsValidIntegerIndex
/// is false).
fn typed_array_element_in_bounds(slots: &TypedArraySlots, index: u64) -> bool {
    // `usize` is 32-bit on wasm32: a bare cast would wrap a large index into
    // a small in-bounds one.
    usize::try_from(index).is_ok_and(|index| index < typed_array_effective_length(slots))
}

/// Whether a canonical numeric index is an in-bounds TypedArray element
/// (spec 10.4.7.4 IsValidIntegerIndex): a detached buffer, a non-integer, and
/// -0 are never valid.
fn typed_array_valid_index(slots: &TypedArraySlots, index: f64) -> bool {
    index >= 0.0
        && !index.is_sign_negative()
        && index.trunc() == index
        && typed_array_element_in_bounds(slots, index as u64)
}

/// Fill `out[..size]` with the element bytes at a valid canonical index;
/// returns the element size. The caller supplies a stack buffer so a hot
/// element read allocates nothing (the `read`-based predecessor returned a
/// fresh `Vec` per element).
fn element_bytes_into(
    slots: &TypedArraySlots,
    index: u64,
    out: &mut [u8],
) -> Result<usize, JsError> {
    let size = slots.element_type.size();
    let index = index as usize;
    let offset = slots.byte_offset + index * size;
    slots
        .buffer
        .read_into(offset, &mut out[..size])
        .map(|()| size)
        .map_err(|_| {
            JsError::new(
                ErrorKind::TypeError,
                "TypedArray element access out of bounds".into(),
            )
        })
}

/// TypedArray [[GetOwnProperty]] (spec 10.4.7.2): an in-bounds canonical
/// index produces a writable/enumerable/configurable data property backed
/// by the buffer; other canonical numeric strings (incl. a detached buffer,
/// which reads *undefined*) produce no property.
fn typed_array_get_own_property(
    obj: &JsObject,
    slots: &TypedArraySlots,
    key: &PropertyKey,
) -> Result<Option<Property>, JsError> {
    if let Some(index) = canonical_index(key) {
        if typed_array_valid_index(slots, index) {
            let mut bytes = [0u8; crate::typed_array::MAX_ELEMENT_SIZE];
            let size = element_bytes_into(slots, index as u64, &mut bytes)?;
            let value = crate::typed_array::decode_element(slots.element_type, &bytes[..size], 0)?;
            return Ok(Some(Property::data(value, true, true, true)));
        }
        return Ok(None);
    }
    obj.ordinary_get_own_property(key)
}

/// TypedArray [[DefineOwnProperty]] (spec 10.4.5.5): element descriptors must
/// be writable/enumerable/configurable data properties; the write goes to
/// the buffer (SetValueInBuffer).
fn typed_array_define_own_property(
    obj: &JsObject,
    slots: &TypedArraySlots,
    key: &PropertyKey,
    desc: &PropertyDescriptor,
) -> Result<bool, JsError> {
    if let Some(index) = canonical_index(key) {
        // IsValidIntegerIndex is false (a detached buffer, -0, or an
        // out-of-bounds index): the define fails, and DefinePropertyOrThrow
        // turns that into the TypeError the fixtures expect.
        if !typed_array_valid_index(slots, index) {
            return Ok(false);
        }
        if slots.buffer.is_immutable() {
            return Err(JsError::new(
                ErrorKind::TypeError,
                "TypedArray buffer is immutable".into(),
            ));
        }
        if desc.configurable == Some(false) {
            return Ok(false);
        }
        if desc.enumerable == Some(false) {
            return Ok(false);
        }
        if desc.is_accessor_descriptor() {
            return Ok(false);
        }
        if desc.writable == Some(false) {
            return Ok(false);
        }
        if let Some(value) = &desc.value {
            let mut bytes = [0u8; crate::typed_array::MAX_ELEMENT_SIZE];
            let size =
                crate::typed_array::encode_element_into(slots.element_type, value, &mut bytes)?;
            write_element_bytes(slots, index as u64, &bytes[..size])?;
        }
        return Ok(true);
    }
    // An own `length` shadows the prototype accessor (spec OrdinaryGet),
    // but the JIT's `typed_array` mirror drives the machine length read +
    // element-store gates under the accessor semantics — clear it when a
    // length define lands so those gates miss to the exact helpers (the
    // mirror is never restored, which is merely conservative).
    if is_length_key(key) {
        obj.typed_array.set(None);
    }
    obj.ordinary_define_own_property(key, desc)
}

/// Write `bytes` to the buffer at element `index`.
fn write_element_bytes(slots: &TypedArraySlots, index: u64, bytes: &[u8]) -> Result<(), JsError> {
    let offset = slots.byte_offset + index as usize * slots.element_type.size();
    slots.buffer.write(offset, bytes).map_err(|_| {
        JsError::new(
            ErrorKind::TypeError,
            "TypedArray element write out of bounds".into(),
        )
    })
}

/// TypedArray [[Get]] (spec 10.4.5.7): an in-bounds element read from the
/// buffer; out-of-bounds canonical indices read *undefined*.
fn typed_array_get(
    obj: &JsObject,
    slots: &TypedArraySlots,
    key: &PropertyKey,
    receiver: Value,
) -> Result<Value, JsError> {
    if let Some(index) = canonical_index(key) {
        if typed_array_valid_index(slots, index) {
            let mut bytes = [0u8; crate::typed_array::MAX_ELEMENT_SIZE];
            let size = element_bytes_into(slots, index as u64, &mut bytes)?;
            return crate::typed_array::decode_element(slots.element_type, &bytes[..size], 0);
        }
        // An invalid index (incl. a detached buffer) reads *undefined*
        // without consulting the prototype chain (spec 10.4.7.5).
        return Ok(Value::Undefined);
    }
    ordinary_get(obj, key, receiver)
}

/// TypedArray [[Set]] (spec 10.4.5.8): writing an element with the TypedArray
/// as receiver encodes into the buffer; a different receiver skips
/// out-of-bounds indices.
fn typed_array_set(
    obj: &JsObject,
    slots: &TypedArraySlots,
    key: &PropertyKey,
    value: Value,
    receiver: Value,
    throw: bool,
) -> Result<bool, JsError> {
    if let Some(index) = canonical_index(key) {
        // IntegerIndexedElementSet coerces the value before the index check:
        // a throwing ToNumber/ToBigInt propagates, and a write invalidated
        // by the coercion (detach or resize) is a no-op that reports
        // success; an invalid index on the live buffer also reports success
        // (spec 10.4.7.6 with web-reality semantics).
        if same_value(&receiver, &obj.self_value()) {
            if slots.buffer.is_immutable() {
                return Err(JsError::new(
                    ErrorKind::TypeError,
                    "TypedArray buffer is immutable".into(),
                ));
            }
            let mut bytes = [0u8; crate::typed_array::MAX_ELEMENT_SIZE];
            let size =
                crate::typed_array::encode_element_into(slots.element_type, &value, &mut bytes)?;
            if typed_array_valid_index(slots, index) {
                write_element_bytes(slots, index as u64, &bytes[..size])?;
            }
            return Ok(true);
        }
        if !typed_array_valid_index(slots, index) {
            return Ok(true);
        }
    }
    ordinary_set(obj, key, value, receiver, throw)
}

/// TypedArray [[Delete]] (spec 10.4.5.9): elements cannot be deleted;
/// out-of-bounds canonical indices report success.
fn typed_array_delete(
    obj: &JsObject,
    slots: &TypedArraySlots,
    key: &PropertyKey,
) -> Result<bool, JsError> {
    if let Some(index) = canonical_index(key) {
        return Ok(!typed_array_valid_index(slots, index));
    }
    // OrdinaryDelete over the stored properties (not the dispatching
    // [[Delete]], which would re-enter the TypedArray branch).
    if obj.property_vector_is_empty() {
        return Ok(true);
    }
    obj.with_property_vector_mut(|props| {
        if let Some(position) = props.iter().position(|(name, _)| name == key) {
            if props[position].1.configurable {
                props.remove(position);
                obj.clear_property_index();
                obj.bump_named_version();
                return Ok(true);
            }
            return Ok(false);
        }
        Ok(true)
    })
}

/// TypedArray [[OwnPropertyKeys]] (spec 10.4.5.11): element indices first,
/// then own non-index strings, then symbols (each in insertion order).
fn typed_array_own_property_keys(slots: &TypedArraySlots, obj: &JsObject) -> Vec<PropertyKey> {
    let mut keys = Vec::new();
    for index in 0..typed_array_effective_length(slots) {
        keys.push(PropertyKey::from_utf8(&index.to_string()));
    }
    let mut string_keys = Vec::new();
    let mut symbol_keys = Vec::new();
    obj.with_property_vector(|props| {
        for (stored_key, _) in props.iter() {
            match stored_key {
                PropertyKey::Symbol(_) => symbol_keys.push(stored_key.clone()),
                PropertyKey::String(_) if array_index_of(stored_key).is_none() => {
                    string_keys.push(stored_key.clone())
                }
                _ => {}
            }
        }
    });
    keys.extend(string_keys);
    keys.extend(symbol_keys);
    keys
}

/// The internal methods of a language value (an Object or Function), used by
/// the proxy traps to forward to the target and by the receiver operations of
/// [[Set]].
pub(crate) fn value_get_prototype_of(value: &Value) -> Result<Option<Handle<JsObject>>, JsError> {
    if let Some(obj) = value.as_object() {
        obj.get_prototype_of()
    } else if let Some(f) = value.as_function() {
        f.object.get_prototype_of()
    } else {
        Err(JsError::new(
            ErrorKind::TypeError,
            "value is not an object".into(),
        ))
    }
}

pub(crate) fn value_set_prototype_of(
    value: &Value,
    proto: Option<Handle<JsObject>>,
) -> Result<bool, JsError> {
    if let Some(obj) = value.as_object() {
        obj.set_prototype_of(proto)
    } else if let Some(f) = value.as_function() {
        f.object.set_prototype_of(proto)
    } else {
        Err(JsError::new(
            ErrorKind::TypeError,
            "value is not an object".into(),
        ))
    }
}

pub(crate) fn value_is_extensible(value: &Value) -> Result<bool, JsError> {
    if let Some(obj) = value.as_object() {
        obj.is_extensible()
    } else if let Some(f) = value.as_function() {
        f.object.is_extensible()
    } else {
        Err(JsError::new(
            ErrorKind::TypeError,
            "value is not an object".into(),
        ))
    }
}

pub(crate) fn value_prevent_extensions(value: &Value) -> Result<bool, JsError> {
    if let Some(obj) = value.as_object() {
        obj.prevent_extensions()
    } else if let Some(f) = value.as_function() {
        f.object.prevent_extensions()
    } else {
        Err(JsError::new(
            ErrorKind::TypeError,
            "value is not an object".into(),
        ))
    }
}

pub(crate) fn value_get_own_property(
    value: &Value,
    key: &PropertyKey,
) -> Result<Option<Property>, JsError> {
    if let Some(obj) = value.as_object() {
        obj.get_own_property_key(key)
    } else if let Some(f) = value.as_function() {
        f.object.get_own_property_key(key)
    } else {
        Err(JsError::new(
            ErrorKind::TypeError,
            "value is not an object".into(),
        ))
    }
}

pub(crate) fn value_define_property(
    value: &Value,
    key: &PropertyKey,
    desc: &PropertyDescriptor,
) -> Result<bool, JsError> {
    if let Some(obj) = value.as_object() {
        obj.define_property_key(key, desc)
    } else if let Some(f) = value.as_function() {
        f.object.define_property_key(key, desc)
    } else {
        Err(JsError::new(
            ErrorKind::TypeError,
            "value is not an object".into(),
        ))
    }
}

pub(crate) fn value_has_property(value: &Value, key: &PropertyKey) -> Result<bool, JsError> {
    if let Some(obj) = value.as_object() {
        obj.has_property_key(key)
    } else if let Some(f) = value.as_function() {
        f.object.has_property_key(key)
    } else {
        Err(JsError::new(
            ErrorKind::TypeError,
            "value is not an object".into(),
        ))
    }
}

pub(crate) fn value_get(
    value: &Value,
    key: &PropertyKey,
    receiver: Value,
) -> Result<Value, JsError> {
    if let Some(obj) = value.as_object() {
        obj.get_with_receiver_key(key, receiver)
    } else if let Some(f) = value.as_function() {
        f.object.get_with_receiver_key(key, receiver)
    } else {
        Err(JsError::new(
            ErrorKind::TypeError,
            "value is not an object".into(),
        ))
    }
}

pub(crate) fn value_set(
    value: &Value,
    key: &PropertyKey,
    v: Value,
    receiver: Value,
    throw: bool,
) -> Result<bool, JsError> {
    if let Some(obj) = value.as_object() {
        obj.set_with_receiver_key(key, v, receiver, throw)
    } else if let Some(f) = value.as_function() {
        f.object.set_with_receiver_key(key, v, receiver, throw)
    } else {
        Err(JsError::new(
            ErrorKind::TypeError,
            "value is not an object".into(),
        ))
    }
}

pub(crate) fn value_delete(value: &Value, key: &PropertyKey) -> Result<bool, JsError> {
    if let Some(obj) = value.as_object() {
        obj.delete_key(key)
    } else if let Some(f) = value.as_function() {
        f.object.delete_key(key)
    } else {
        Err(JsError::new(
            ErrorKind::TypeError,
            "value is not an object".into(),
        ))
    }
}

pub(crate) fn value_own_property_keys(value: &Value) -> Result<Vec<PropertyKey>, JsError> {
    if let Some(obj) = value.as_object() {
        obj.own_property_keys()
    } else if let Some(f) = value.as_function() {
        f.object.own_property_keys()
    } else {
        Err(JsError::new(
            ErrorKind::TypeError,
            "value is not an object".into(),
        ))
    }
}

pub(crate) fn value_get_method(value: &Value, key: &JsString) -> Result<Option<Value>, JsError> {
    if let Some(obj) = value.as_object() {
        obj.get_method(key)
    } else if let Some(f) = value.as_function() {
        f.object.get_method(key)
    } else {
        Err(JsError::new(
            ErrorKind::TypeError,
            "value is not an object".into(),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::symbol::Symbol;

    #[test]
    fn identity_hash_mixes_neighbouring_ids() {
        // Non-zero, stable, and neighbouring ids answer different hashes: the
        // fold a host keys a table by must not collide for consecutive objects.
        assert_ne!(identity_hash(0), 0);
        assert_eq!(identity_hash(11), identity_hash(11));
        for id in 0..32 {
            assert_ne!(identity_hash(id), identity_hash(id + 1));
        }
    }

    #[test]
    fn array_element_buffers_are_accounted_and_reclaimed_on_sweep() {
        // The dense element buffer is a `Vec<Value>` on the Rust heap, invisible
        // to the arena's byte counter. `ArraySlots` keeps it in the off-arena
        // payload account so a minor can be paced on it, and releases it on the
        // sweep that frees the array.
        let before = crate::heap::off_heap_payload();
        {
            let array = JsObject::array_create(None, 0.0).unwrap();
            for i in 0..10_000u64 {
                array
                    .array_element_write(i, Value::Number(i as f64))
                    .unwrap();
            }
            assert!(
                crate::heap::off_heap_payload() >= before + 10_000 * std::mem::size_of::<Value>(),
                "the dense element buffer is accounted"
            );
        }
        // The array is now unreachable; a full collection sweeps it and its
        // `Drop` releases the buffer back to the account.
        crate::heap::with_heap_mut(|heap| {
            heap.collect(&[]);
        });
        assert_eq!(
            crate::heap::off_heap_payload(),
            before,
            "sweeping the array released its element buffer"
        );
    }

    #[test]
    fn set_prototype_and_ordinary_get_prototype_of_round_trip_the_shape() {
        let prototype = JsObject::ordinary_object_create(None);
        let object = JsObject::ordinary_object_create(None);
        assert!(
            object.ordinary_get_prototype_of().unwrap().is_none(),
            "a fresh object has no prototype"
        );
        object.set_prototype(Some(prototype));
        let current = object
            .ordinary_get_prototype_of()
            .unwrap()
            .expect("a prototype");
        assert!(Handle::ptr_eq(current, prototype));
        object.set_prototype(None);
        assert!(
            object.ordinary_get_prototype_of().unwrap().is_none(),
            "a direct set did not clear the prototype"
        );
    }

    #[test]
    fn internal_fields_round_trip_and_stay_out_of_the_property_table() {
        let object = JsObject::ordinary_object_create(None);
        assert_eq!(object.internal_field_count(), 0);
        assert!(!object.is_api_wrapper());
        assert!(object.ext.get().is_none(), "cold reads never allocate");
        assert!(
            !object.set_internal_field(0, 0x1122),
            "an object with no fields rejects a write"
        );

        object.set_internal_fields(2, true);
        assert!(
            object.ext.get().is_some(),
            "the write allocates the extension"
        );
        assert_eq!(object.internal_field_count(), 2);
        assert!(object.is_api_wrapper());
        assert_eq!(object.internal_field(0), 0, "a fresh field reads null");
        assert!(object.set_internal_field(1, 0xdead_beef));
        assert_eq!(object.internal_field(1), 0xdead_beef);
        assert!(!object.set_internal_field(2, 0x33), "out of range");
        assert_eq!(object.internal_field(7), 0, "out of range reads null");

        // The fields are the host's, not the language's: no own properties.
        assert_eq!(object.property_vector_len(), 0);

        // A second set would drop the pointers the host already stored.
        object.set_internal_fields(4, false);
        assert_eq!(object.internal_field_count(), 2);
        assert!(object.is_api_wrapper());
    }

    fn extension_box_count() -> usize {
        let mut count = 0;
        crate::heap::with_heap(|heap| {
            heap.for_each_live_box(|_, name, _, _| {
                if name == std::any::type_name::<ObjectExt>() {
                    count += 1;
                }
            });
        });
        count
    }

    #[test]
    fn fresh_objects_keep_the_extension_unallocated() {
        let before = extension_box_count();
        let mut handles = Vec::new();
        for _ in 0..32 {
            let object = JsObject::ordinary_object_create(None);
            assert!(object.ext.get().is_none());
            // Every moved-field read answers empty without allocating.
            assert_eq!(object.internal_field_count(), 0);
            assert!(!object.is_api_wrapper());
            assert!(object.boxed_primitive().is_none());
            assert!(object.private_elements().is_none());
            assert!(!object.has_private_element(1));
            assert!(object.private_element(1).is_none());
            assert_eq!(object.internal_field(0), 0);
            // Small property lookups and deletes do not create the extension.
            object
                .create_data_property(&key("a"), Value::Number(1.0))
                .unwrap();
            assert_eq!(object.get(&key("a")).unwrap().as_number(), Some(1.0));
            assert!(object.delete(&key("a")).unwrap());
            assert!(object.ext.get().is_none());
            handles.push(object);
        }
        let arrays: Vec<_> = (0..8)
            .map(|_| JsObject::array_create(None, 0.0).unwrap())
            .collect();
        let buffer = crate::typed_array::SharedBuffer::new(4);
        let typed = JsObject::integer_indexed_object_create(
            TypedArraySlots {
                buffer_object: Value::Undefined,
                buffer,
                element_type: crate::typed_array::ElementType::Uint8,
                byte_length: 4,
                byte_offset: 0,
                auto_length: false,
                array_length: 4,
            },
            None,
        )
        .unwrap();
        assert!(typed.ext.get().is_none());
        assert!(arrays.iter().all(|array| array.ext.get().is_none()));
        assert_eq!(
            extension_box_count(),
            before,
            "creating fresh objects/arrays/TypedArrays allocated no extension box"
        );
        drop((handles, arrays, typed));
    }

    #[test]
    fn cold_fields_round_trip_through_the_extension() {
        // Private elements.
        let private = JsObject::ordinary_object_create(None);
        assert!(private.ext.get().is_none());
        private
            .private_element_add(PrivateElement {
                name_id: 7,
                kind: PrivateElementKind::Field(Value::Number(42.0)),
            })
            .unwrap();
        assert!(private.ext.get().is_some());
        assert!(private.has_private_element(7));
        assert_eq!(private.private_element(7).unwrap().name_id, 7);
        assert!(
            private
                .private_element_add(PrivateElement {
                    name_id: 7,
                    kind: PrivateElementKind::Field(Value::Number(0.0)),
                })
                .is_err(),
            "a duplicate private name is rejected"
        );
        assert!(private.replace_private_field(7, Value::Number(99.0)));
        match private.private_element(7).unwrap().kind {
            PrivateElementKind::Field(value) => assert_eq!(value.as_number(), Some(99.0)),
            other => panic!("expected a field, got {other:?}"),
        }
        assert!(!private.replace_private_field(99, Value::Number(0.0)));
        // Accessor merge updates the existing element's get/set halves.
        private
            .merge_private_accessor_element(PrivateElement {
                name_id: 8,
                kind: PrivateElementKind::Accessor {
                    get: Some(Value::Number(1.0)),
                    set: None,
                },
            })
            .unwrap();
        private
            .merge_private_accessor_element(PrivateElement {
                name_id: 8,
                kind: PrivateElementKind::Accessor {
                    get: None,
                    set: Some(Value::Number(2.0)),
                },
            })
            .unwrap();
        match private.private_element(8).unwrap().kind {
            PrivateElementKind::Accessor { get, set } => {
                assert_eq!(get.and_then(|v| v.as_number()), Some(1.0));
                assert_eq!(set.and_then(|v| v.as_number()), Some(2.0));
            }
            other => panic!("expected an accessor, got {other:?}"),
        }

        // Boxed primitive.
        let wrapper = JsObject::ordinary_object_create(None);
        assert!(wrapper.ext.get().is_none());
        wrapper.set_boxed_primitive(BoxedPrimitive::Boolean(true));
        assert!(wrapper.ext.get().is_some());
        assert!(matches!(
            wrapper.boxed_primitive(),
            Some(BoxedPrimitive::Boolean(true))
        ));
    }

    #[test]
    fn a_dead_boxed_wrapper_still_reaches_the_dead_wrapper_queue() {
        let _ = take_dead_wrapper_ids();
        let id;
        {
            let wrapper = JsObject::ordinary_object_create(None);
            wrapper.set_boxed_primitive(BoxedPrimitive::Number(1.5));
            assert!(
                (*wrapper).drop_releases_heap(),
                "the extension carrying `boxed` must run the JsObject drop"
            );
            id = wrapper.id();
        }
        crate::heap::with_heap_mut(|heap| {
            heap.collect(&[]);
        });
        assert!(
            take_dead_wrapper_ids().contains(&id),
            "the dead wrapper id is queued at sweep"
        );
    }

    #[test]
    fn property_index_is_a_derived_cache_in_the_lazy_extension() {
        // Below the threshold, structural changes and clears never allocate.
        let small = JsObject::ordinary_object_create(None);
        small
            .create_data_property(&key("a"), Value::Number(1.0))
            .unwrap();
        assert!(small.delete(&key("a")).unwrap());
        assert!(small.get(&key("a")).unwrap().is_undefined());
        assert!(small.ext.get().is_none(), "below threshold: no extension");
        assert!(!small.property_index_built());

        // Filling below the index threshold still does not build the index
        // (or allocate the extension).
        let indexed = JsObject::ordinary_object_create(None);
        for i in 0..15 {
            indexed
                .create_data_property(
                    &JsString::from_utf8(&format!("k{i}")),
                    Value::Number(i as f64),
                )
                .unwrap();
        }
        assert!(indexed.ext.get().is_none());
        assert!(!indexed.property_index_built());
        // Past the threshold the lazy index builds on a lookup, allocating the
        // extension box lazily for it.
        for i in 15..20 {
            indexed
                .create_data_property(
                    &JsString::from_utf8(&format!("k{i}")),
                    Value::Number(i as f64),
                )
                .unwrap();
        }
        indexed.materialize_properties();
        assert_eq!(indexed.get(&key("k7")).unwrap().as_number(), Some(7.0));
        assert!(indexed.property_index_built());
        assert!(
            indexed.ext.get().is_some(),
            "building the index allocates the extension"
        );
        // Structural changes: insert keeps it, delete clears it, next lookup
        // rebuilds it; the cleared extension stays installed.
        indexed
            .create_data_property(&key("k20"), Value::Number(20.0))
            .unwrap();
        assert!(indexed.property_index_built());
        assert!(indexed.delete(&key("k3")).unwrap());
        assert!(!indexed.property_index_built());
        assert!(indexed.ext.get().is_some(), "clearing keeps the extension");
        assert!(indexed.get(&key("k3")).unwrap().is_undefined());
        assert!(indexed.property_index_built());
        assert_eq!(indexed.get(&key("k4")).unwrap().as_number(), Some(4.0));
        assert!(indexed.ext.get().is_some());

        // A cold field that allocated the extension does not make the index
        // look built; the clear is a no-op until the index is built.
        let cold = JsObject::ordinary_object_create(None);
        cold.private_element_add(PrivateElement {
            name_id: 1,
            kind: PrivateElementKind::Field(Value::Number(1.0)),
        })
        .unwrap();
        assert!(cold.ext.get().is_some());
        assert!(!cold.property_index_built());
        cold.clear_property_index();
        assert!(!cold.property_index_built());
    }

    #[test]
    fn extension_heap_size_is_counted_once() {
        let mut roots = crate::heap::RootScope::new();
        let object = JsObject::ordinary_object_create(None);
        roots.root_box(object);
        // Drain unrelated dead boxes so payload_bytes measures this object.
        crate::heap::with_heap_mut(|heap| {
            heap.collect(&[]);
        });
        let before = crate::heap::with_heap(|heap| heap.payload_bytes());
        object
            .private_element_add(PrivateElement {
                name_id: 1,
                kind: PrivateElementKind::Field(Value::Number(1.0)),
            })
            .unwrap();
        let ext = object.ext.get().expect("extension box");
        let ext_heap = Trace::heap_size(&*ext);
        assert!(
            ext_heap >= std::mem::size_of::<PrivateElement>(),
            "the extension reports its private-element buffer"
        );
        assert_eq!(
            Trace::heap_size(&*object),
            object.cold_properties_heap_size(),
            "JsObject::heap_size does not add the extension"
        );
        let after = crate::heap::with_heap(|heap| heap.payload_bytes());
        assert_eq!(
            after - before,
            ext_heap,
            "payload_bytes counts the extension's storage once"
        );
        // The property index lives in the extension box, so building it adds
        // map storage to the extension's heap_size (counted once through
        // payload_bytes, never added by JsObject::heap_size).
        let before_index = crate::heap::with_heap(|heap| heap.payload_bytes());
        let object_heap_before = Trace::heap_size(&*object);
        for i in 0..20 {
            object
                .create_data_property(
                    &JsString::from_utf8(&format!("v{i}")),
                    Value::Number(i as f64),
                )
                .unwrap();
        }
        object.materialize_properties();
        object.get(&key("v19")).unwrap();
        assert!(object.property_index_built());
        let ext_heap_after = Trace::heap_size(&*object.ext.get().unwrap());
        let index_bytes = {
            let ext = object.ext.get().unwrap();
            let index = ext.property_index.borrow();
            index.as_ref().unwrap().capacity() * std::mem::size_of::<(PropertyKey, usize)>()
        };
        assert!(
            index_bytes > 0,
            "building the index gives the extension map storage"
        );
        assert_eq!(
            ext_heap_after,
            ext_heap + index_bytes,
            "index storage is reported by the extension"
        );
        assert_eq!(
            Trace::heap_size(&*object),
            object.cold_properties_heap_size()
        );
        let after_index = crate::heap::with_heap(|heap| heap.payload_bytes());
        assert_eq!(
            after_index - before_index,
            (Trace::heap_size(&*object) - object_heap_before) + (ext_heap_after - ext_heap),
            "payload_bytes counts the index storage once"
        );
    }

    struct StressGuard;

    impl StressGuard {
        fn enable() -> Self {
            crate::heap::enable_stress_collector(Box::new(|fresh| {
                crate::heap::with_heap_mut(|heap| {
                    heap.collect(&[fresh]);
                });
            }));
            Self
        }
    }

    impl Drop for StressGuard {
        fn drop(&mut self) {
            crate::heap::disable_stress_collector();
        }
    }

    #[test]
    fn extension_contents_survive_gc_stress_and_a_minor() {
        let mut roots = crate::heap::RootScope::new();
        let object = JsObject::ordinary_object_create(None);
        roots.root_box(object);
        let bigint = Handle::new(crate::BigInt::from(123456789u64));
        roots.root_box(bigint);
        {
            let _stress = StressGuard::enable();
            // Lazy extension allocation plus each cold store is exercised
            // with a major collection after every allocation.
            object.set_internal_fields(1, true);
            assert!(object.set_internal_field(0, 0xabcd));
            object.set_boxed_primitive(BoxedPrimitive::BigInt(bigint));
            object
                .private_element_add(PrivateElement {
                    name_id: 5,
                    kind: PrivateElementKind::Field(Value::String(Handle::new(
                        JsString::from_utf8("young"),
                    ))),
                })
                .unwrap();
            for i in 0..20 {
                object
                    .create_data_property(
                        &JsString::from_utf8(&format!("k{i}")),
                        Value::Number(i as f64),
                    )
                    .unwrap();
            }
            object.materialize_properties();
            assert_eq!(object.get(&key("k19")).unwrap().as_number(), Some(19.0));
            assert_eq!(object.internal_field(0), 0xabcd);
            assert!(object.is_api_wrapper());
            match object.boxed_primitive() {
                Some(BoxedPrimitive::BigInt(handle)) => {
                    assert_eq!(handle.as_ref(), bigint.as_ref())
                }
                other => panic!("expected a BigInt wrapper, got {other:?}"),
            }
            match object.private_element(5).unwrap().kind {
                PrivateElementKind::Field(value) => {
                    let text = value.as_string().expect("a private field string value");
                    assert_eq!(
                        text.as_slice().to_vec(),
                        JsString::from_utf8("young").as_slice().to_vec()
                    )
                }
                other => panic!("expected a private field, got {other:?}"),
            }
            assert!(object.property_index_built());
            // Dictionary mode under per-allocation stress: the cold `Props` box
            // and its spilled slot box stay traced across the collections the
            // defines trigger.
            let stress_symbol = PropertyKey::Symbol(Handle::new(Symbol::new(Some(
                JsString::from_utf8("stress key"),
            ))));
            let stress_value = Value::String(Handle::new(JsString::from_utf8("stress value")));
            assert!(
                object
                    .define_property_key(&stress_symbol, &PropertyDescriptor::data(stress_value))
                    .unwrap()
            );
            assert!(object.delete(&key("k0")).unwrap());
            assert_property_vector_mirror(&object);
            assert_eq!(
                object
                    .get_key(&stress_symbol)
                    .unwrap()
                    .as_string()
                    .unwrap()
                    .as_slice()
                    .to_vec(),
                JsString::from_utf8("stress value").as_slice().to_vec()
            );
        }
        // Barrier path: promote the object/extension, then store a young
        // private-element value and verify a minor keeps it.
        crate::heap::with_heap_mut(|heap| {
            heap.collect(&[]);
        });
        let young = Value::String(Handle::new(JsString::from_utf8("younger")));
        let mut minor_roots = crate::heap::RootScope::new();
        minor_roots.root_value(young);
        assert!(object.replace_private_field(5, young));
        assert!(
            crate::heap::remembered_count() >= 1,
            "storing a young value into the old extension remembers it"
        );
        crate::heap::with_heap_mut(|heap| {
            heap.collect_minor(&[]);
        });
        match object.private_element(5).unwrap().kind {
            PrivateElementKind::Field(value) => {
                let text = value.as_string().expect("a private field string value");
                assert_eq!(
                    text.as_slice().to_vec(),
                    JsString::from_utf8("younger").as_slice().to_vec()
                )
            }
            other => panic!("expected a surviving private field, got {other:?}"),
        }
    }

    #[test]
    fn deferred_value_slots_keep_young_values_alive_without_a_root() {
        let mut roots = crate::heap::RootScope::new();
        let object = JsObject::ordinary_object_create(None);
        roots.root_box(object);
        for i in 0..=INLINE_FIELDS {
            let key = PropertyKey::from_utf8(&format!("k{i}"));
            assert!(object.fresh_data_define(&key, Value::Number(i as f64)));
        }
        assert!(object.props_deferred.get());
        assert!(object.slot_values.get().is_some());
        crate::heap::with_heap_mut(|heap| {
            heap.collect(&[]);
        });
        let key = PropertyKey::from_utf8(&format!("k{INLINE_FIELDS}"));
        let young = {
            let mut local = crate::heap::RootScope::new();
            let value = Value::String(Handle::new(JsString::from_utf8("young slot")));
            local.root_value(value);
            assert!(object.set_key(&key, value, false).unwrap());
            value
        };
        assert!(object.props_deferred.get());
        assert!(object.slot_values.get().is_some());
        assert!(
            crate::heap::remembered_count() >= 1,
            "writing a young value into an old value-slot box takes the barrier"
        );
        crate::heap::with_heap_mut(|heap| {
            heap.collect_minor(&[]);
        });
        let stored = object.get_key(&key).unwrap();
        assert_eq!(
            stored.as_string().unwrap().as_slice().to_vec(),
            JsString::from_utf8("young slot").as_slice().to_vec()
        );
        let _ = young;
    }

    #[test]
    fn the_properties_length_mirror_tracks_the_vector() {
        // The compiled chain probe's "this receiver can own no `name`" gate reads
        // the mirrored length from machine code, so it has to follow every
        // structural mutation — including the spill (`INLINE_PROPS` exceeded) and
        // a materialize that rebuilds the vector.
        let object = JsObject::ordinary_object_create(None);
        assert_eq!(object.property_vector_len(), 0);
        for i in 0..5u32 {
            let key = JsString::from_utf8(&format!("k{i}"));
            assert!(
                object
                    .define_property(
                        &key,
                        &PropertyDescriptor {
                            value: Some(Value::Number(i as f64)),
                            writable: Some(true),
                            get: None,
                            set: None,
                            enumerable: Some(true),
                            configurable: Some(true),
                        },
                    )
                    .expect("defines")
            );
            assert_eq!(
                object.property_vector_len(),
                object.with_property_vector(|props| props.len()),
                "mirror after {i} defines"
            );
        }
        let gone = JsString::from_utf8("k1");
        assert!(
            object
                .delete_key(&PropertyKey::from_js_string(&gone))
                .expect("deletes")
        );
        assert_eq!(
            object.property_vector_len(),
            object.with_property_vector(|props| props.len()),
            "mirror after a delete"
        );
    }

    #[test]
    fn a_named_own_property_always_advances_the_named_version() {
        // The compiled member probes read `named_version == 0` as a
        // generation-free proof that the receiver owns no string-keyed property
        // (so an internal-slot mutation that bumps the generation cannot have
        // shadowed a chain read). Every path that gains or loses one has to
        // advance it, or a probe accepts a stale resolution.
        let key = JsString::from_utf8("x");
        let object = JsObject::ordinary_object_create(None);
        assert_eq!(object.named_version.get(), 0, "fresh: no names ever");

        let desc = PropertyDescriptor {
            value: Some(Value::Number(1.0)),
            writable: Some(true),
            get: None,
            set: None,
            enumerable: Some(true),
            configurable: Some(true),
        };
        assert!(object.define_property(&key, &desc).expect("defines"));
        let after_define = object.named_version.get();
        assert_ne!(after_define, 0, "a define advances it");

        assert!(
            object
                .delete_key(&PropertyKey::from_js_string(&key))
                .expect("deletes")
        );
        assert_ne!(
            object.named_version.get(),
            after_define,
            "a delete advances it"
        );

        // A symbol key can never shadow an atom (string) read, so it is not
        // counted.
        let before_symbol = object.named_version.get();
        let symbol = PropertyKey::Symbol(crate::symbol::well_known("iterator"));
        assert!(object.define_property_key(&symbol, &desc).expect("defines"));
        assert_eq!(
            object.named_version.get(),
            before_symbol,
            "a symbol key leaves it alone"
        );
    }

    #[test]
    #[cfg(target_pointer_width = "64")]
    fn the_internal_field_slot_costs_no_arena_bytes() {
        // Moving the cold fields (private_elements, boxed, internal_fields,
        // and the lazy property index) into a lazily allocated `ObjectExt`
        // box, canonicalizing absent accessor halves to `Value::Undefined`,
        // and trimming `INLINE_FIELDS` from 8 to 7 shrank the payload from
        // 416 to 304 B. Phase 3b replaced `SmallProps`' `Vec` with a GC slot
        // box handle and added the owner handle to `Props`, shrinking the
        // payload to 296 B (arena class 320). Moving the 136 B `Props`
        // dictionary off the `JsObject` payload into a lazily allocated
        // `RefCell<Option<Box<Props>>>` plus a `Cell<u32>` length mirror
        // shrank the payload to 192 B (192 + 16-byte GcHeader = 208 B, arena
        // class 208). `Props` itself stays 136 B on the Rust heap and exists
        // only once the object enters dictionary mode. `Function` carries an
        // 8-byte pad: 360 + pad = 368 payload, and 368 + 16-byte GcHeader =
        // 384 B (6 x 64). The extension itself is 96 B and only exists on
        // objects that use a cold field or build the property index.
        assert_eq!(std::mem::size_of::<JsObject>(), 192);
        assert_eq!(std::mem::size_of::<crate::function::Function>(), 368);
        assert_eq!(std::mem::size_of::<ObjectExt>(), 96);
        assert_eq!(std::mem::size_of::<Props>(), 136);
        assert_eq!(std::mem::size_of::<Property>(), 32);
        assert_eq!(std::mem::size_of::<(PropertyKey, Property)>(), 48);
        assert_eq!(PROPS_LEN_OFFSET, std::mem::offset_of!(JsObject, props_len));
    }

    #[test]
    fn an_object_takes_the_realm_of_the_shape_it_was_created_on() {
        // Realm bootstrap is the only time no prototype can answer: the
        // global object and %Object.prototype% are protoless. The ambient is
        // what stamps them, and every object built on those (or on a further
        // prototype) inherits the answer.
        let proto = with_realm(9, || JsObject::ordinary_object_create(None));
        assert_eq!(proto.realm(), 9, "the ambient stamps a protoless object");

        let object = JsObject::ordinary_object_create(Some(proto));
        assert_eq!(object.realm(), 9, "a prototype carries its realm");

        // The realm is a field, not a shape lookup: an object that drops to
        // dictionary mode (`drop_map`) keeps it, which is what an embedder
        // wrapper does as soon as a define converts a data property to an
        // accessor.
        object
            .define_property(
                &JsString::from_utf8("x"),
                &PropertyDescriptor::data(Value::Number(0.0)),
            )
            .unwrap();
        object
            .define_property(
                &JsString::from_utf8("x"),
                &PropertyDescriptor {
                    value: None,
                    writable: None,
                    enumerable: Some(false),
                    configurable: Some(true),
                    get: Some(Value::Number(1.0)),
                    set: None,
                },
            )
            .unwrap();
        assert!(object.map.get().is_none(), "the define dropped the map");
        assert_eq!(object.realm(), 9, "a dictionary-mode object keeps it");

        assert_eq!(
            JsObject::ordinary_object_create(None).realm(),
            0,
            "outside a realm, a protoless object has none"
        );
    }

    #[test]
    fn the_ambient_realm_is_scoped() {
        assert_eq!(current_realm(), 0);
        with_realm(3, || {
            assert_eq!(current_realm(), 3);
            // Realm bootstrap nests (a host can build a context while another
            // is being built), so the outer realm has to come back.
            with_realm(4, || assert_eq!(current_realm(), 4));
            assert_eq!(current_realm(), 3);
        });
        assert_eq!(current_realm(), 0);
    }

    #[test]
    fn map_described_inline_holes_read_absent_until_written() {
        // A map can describe inline keys a fresh object has not defined yet
        // (constructor-boilerplate presize): the `in_fields` slot holds the
        // `Value::uninitialized()` hole marker, so `map_field` reads the key
        // as absent (None) until a define mirrors a value into the slot.
        // Guards the Slice-1 frozen representation (one NaN-boxed `Value`
        // per slot; the hole is the reserved tag-9 pattern the JIT's inline
        // shape read compares exactly).
        let m0 = Map::new_empty(None);
        let mut m0 = m0;
        let m1 = m0
            .get_or_create_child(PropertyKey::from_utf8("a"), MapAttrs::new(true, true, true))
            .unwrap();
        let mut m1 = m1;
        let m2 = m1
            .get_or_create_child(PropertyKey::from_utf8("b"), MapAttrs::new(true, true, true))
            .unwrap();
        let object = JsObject::ordinary_object_create_with_map(None, m2);
        assert_eq!(object.map.get().unwrap().descriptor_count(), 2);
        // Presize holes: neither described key is an own property yet.
        assert_eq!(object.map_field(0), None);
        assert_eq!(object.map_field(1), None);
        // Defining the first key mirrors the value into its inline slot.
        assert!(object.map_set(&PropertyKey::from_utf8("a"), Value::Number(5.0)));
        assert_eq!(object.map_field(0), Some(Value::Number(5.0)));
        assert_eq!(object.map_field(1), None);
    }

    #[test]
    fn small_props_inline_spill_remove_order() {
        // The inline property vector: pushes stay inline up to the capacity,
        // spill to the heap past it, and removing back down shrinks into the
        // inline array — insertion order is preserved throughout (own-key
        // order).
        let mut props = SmallProps::new();
        let data = |n: f64| Property::data(Value::Number(n), true, true, true);
        let keys = |p: &SmallProps| {
            p.iter()
                .map(|(k, _)| k.display_string())
                .collect::<Vec<_>>()
        };
        // Inline path (capacity 2).
        props.push((PropertyKey::from_utf8("a"), data(1.0)));
        props.push((PropertyKey::from_utf8("b"), data(2.0)));
        assert_eq!(keys(&props), ["a", "b"]);
        // Spill path.
        props.push((PropertyKey::from_utf8("c"), data(3.0)));
        props.push((PropertyKey::from_utf8("d"), data(4.0)));
        assert_eq!(keys(&props), ["a", "b", "c", "d"]);
        assert_eq!(props.len(), 4);
        // Indexing through the deref.
        assert_eq!(props[1].0.display_string(), "b");
        assert_eq!(props.first().unwrap().0.display_string(), "a");
        assert_eq!(props.last().unwrap().0.display_string(), "d");
        // Remove from the spilled region.
        let removed = props.remove(1);
        assert_eq!(removed.0.display_string(), "b");
        assert_eq!(keys(&props), ["a", "c", "d"]);
        // Remove down into the inline region (len 3 -> 2 shrinks back).
        let removed = props.remove(1);
        assert_eq!(removed.0.display_string(), "c");
        assert_eq!(keys(&props), ["a", "d"]);
        assert_eq!(props.len(), 2);
        // Now inline: push again stays inline.
        props.push((PropertyKey::from_utf8("e"), data(5.0)));
        assert_eq!(keys(&props), ["a", "d", "e"]);
        // Remove from the inline region (shift).
        let removed = props.remove(0);
        assert_eq!(removed.0.display_string(), "a");
        assert_eq!(keys(&props), ["d", "e"]);
        // Clone preserves content and order (both inline and spilled).
        let cloned = props.clone();
        assert_eq!(
            cloned
                .iter()
                .map(|(k, _)| k.display_string())
                .collect::<Vec<_>>(),
            ["d", "e"]
        );
        for _ in 0..4 {
            props.push((PropertyKey::from_utf8("x"), data(9.0)));
        }
        let cloned_spilled = props.clone();
        assert_eq!(
            cloned_spilled
                .iter()
                .map(|(k, _)| k.display_string())
                .collect::<Vec<_>>(),
            ["d", "e", "x", "x", "x", "x"]
        );
    }

    #[test]
    fn small_props_truncate_keeps_prefix_and_refills() {
        // `SmallProps::truncate` (the `arr.length = N` dense shrink): the
        // prefix survives, the tail is dropped in every storage region, and
        // the retained heap capacity is reused by the spill on refill (the
        // chunked `buildString` fill-reset-fill shape).
        let mut props = SmallProps::new();
        let data = |n: f64| Property::data(Value::Number(n), true, true, true);
        let keys = |p: &SmallProps| {
            p.iter()
                .map(|(k, _)| k.display_string())
                .collect::<Vec<_>>()
        };
        // Non-spilled truncate: the inline tail must be dropped (the stale
        // slots are unreachable once `len` shrinks).
        props.push((PropertyKey::from_utf8("a"), data(1.0)));
        props.push((PropertyKey::from_utf8("b"), data(2.0)));
        props.truncate(1);
        assert_eq!(keys(&props), ["a"]);
        // Refill through the inline path.
        props.push((PropertyKey::from_utf8("c"), data(3.0)));
        assert_eq!(keys(&props), ["a", "c"]);
        // Spill, then truncate into the inline array (the buildString
        // `codePoints.length = 0` reset): the heap tail is dropped and the
        // prefix survives in `inline`.
        for i in 0..4 {
            props.push((PropertyKey::from_utf8(&format!("n{i}")), data(i as f64)));
        }
        assert_eq!(keys(&props), ["a", "c", "n0", "n1", "n2", "n3"]);
        props.truncate(1);
        assert_eq!(keys(&props), ["a"]);
        // Refill across the spill boundary, reusing the retained capacity.
        for i in 0..5 {
            props.push((PropertyKey::from_utf8(&format!("m{i}")), data(i as f64)));
        }
        assert_eq!(props.len(), 6);
        assert_eq!(props[0].0.display_string(), "a");
        // Heap-only truncate: keeps the prefix, drops the tail.
        props.truncate(3);
        assert_eq!(keys(&props), ["a", "m0", "m1"]);
    }

    fn key(text: &str) -> JsString {
        JsString::from_utf8(text)
    }

    fn descriptor(
        value: Option<Value>,
        writable: Option<bool>,
        enumerable: Option<bool>,
        configurable: Option<bool>,
    ) -> PropertyDescriptor {
        PropertyDescriptor {
            value,
            writable,
            get: None,
            set: None,
            enumerable,
            configurable,
        }
    }

    fn builtin(
        name: &str,
        f: impl Fn(&Value, &[Value]) -> Result<Value, JsError> + 'static,
    ) -> Value {
        Value::Function(
            crate::function::Function::create_builtin(
                Some(key(name)),
                0,
                Box::new(move |_, this, args| f(this, args)),
                None,
                None,
            )
            .unwrap(),
        )
    }

    /// The lazy property index must stay consistent across inserts, in-place
    /// value updates, and deletes.
    #[test]
    fn property_index_tracks_structural_changes() {
        let obj = JsObject::ordinary_object_create(None);
        // Fill past the index threshold (16).
        for i in 0..24 {
            obj.create_data_property(
                &JsString::from_utf8(&format!("k{i}")),
                Value::Number(i as f64),
            )
            .unwrap();
        }
        obj.materialize_properties();
        for i in 0..24 {
            let value = obj
                .get_key(&PropertyKey::from_utf8(&format!("k{i}")))
                .unwrap();
            assert_eq!(value.as_number(), Some(i as f64));
        }
        assert!(obj.property_index_built());
        // An in-place value update keeps the index valid.
        obj.set_key(&PropertyKey::from_utf8("k5"), Value::Number(500.0), false)
            .unwrap();
        assert!(obj.property_index_built());
        assert_eq!(
            obj.get_key(&PropertyKey::from_utf8("k5"))
                .unwrap()
                .as_number(),
            Some(500.0)
        );
        // An insert keeps the index valid (appends are maintained
        // incrementally, so a full rebuild — O(n) per insert — is avoided);
        // the new key resolves through it.
        obj.create_data_property(&JsString::from_utf8("k24"), Value::Number(24.0))
            .unwrap();
        assert!(obj.property_index_built());
        assert_eq!(
            obj.get_key(&PropertyKey::from_utf8("k24"))
                .unwrap()
                .as_number(),
            Some(24.0)
        );
        assert!(obj.property_index_built());
        // A delete invalidates; the removed key is gone, the rest remain.
        obj.delete(&JsString::from_utf8("k10")).unwrap();
        assert!(!obj.property_index_built());
        assert_eq!(
            obj.get_key(&PropertyKey::from_utf8("k10")).unwrap().kind(),
            ValueKind::Undefined
        );
        assert_eq!(
            obj.get_key(&PropertyKey::from_utf8("k11"))
                .unwrap()
                .as_number(),
            Some(11.0)
        );
        // The lookup rebuilt the derived index in the extension.
        assert!(obj.property_index_built());
        assert!(obj.ext.get().is_some());
    }

    #[test]
    fn objects_are_identity_equal() {
        let a = JsObject::ordinary_object_create(None);
        let b = JsObject::ordinary_object_create(None);
        assert_eq!(a, a);
        assert_ne!(a, b);
    }

    #[test]
    fn create_data_property_then_get() {
        let obj = JsObject::ordinary_object_create(None);
        obj.create_data_property(&key("x"), Value::Number(1.0))
            .unwrap();
        assert!(obj.has_own_property(&key("x")).unwrap());
        assert_eq!(obj.get(&key("x")).unwrap(), Value::Number(1.0));
        assert_eq!(obj.get(&key("missing")).unwrap(), Value::Undefined);
    }

    #[test]
    fn set_updates_value_keeping_attributes() {
        let obj = JsObject::ordinary_object_create(None);
        obj.define_property(
            &key("x"),
            &descriptor(
                Some(Value::Number(1.0)),
                Some(true),
                Some(false),
                Some(false),
            ),
        )
        .unwrap();
        assert!(obj.set(&key("x"), Value::Number(2.0), false).unwrap());
        let prop = obj.get_own_property(&key("x")).unwrap().unwrap();
        assert_eq!(prop.value(), Some(Value::Number(2.0)));
        assert!(!prop.enumerable);
    }

    #[test]
    fn non_writable_property_rejects_set() {
        let obj = JsObject::ordinary_object_create(None);
        obj.define_property(
            &key("x"),
            &descriptor(
                Some(Value::Number(1.0)),
                Some(false),
                Some(true),
                Some(true),
            ),
        )
        .unwrap();
        assert!(!obj.set(&key("x"), Value::Number(2.0), false).unwrap());
        assert!(obj.set(&key("x"), Value::Number(2.0), true).is_err());
        assert_eq!(obj.get(&key("x")).unwrap(), Value::Number(1.0));
    }

    #[test]
    fn prototype_walk_finds_inherited_properties() {
        let proto = JsObject::ordinary_object_create(None);
        proto
            .create_data_property(&key("p"), Value::Number(7.0))
            .unwrap();
        let obj = JsObject::ordinary_object_create(Some(proto));
        assert!(obj.has_property(&key("p")).unwrap());
        assert!(!obj.has_own_property(&key("p")).unwrap());
        assert_eq!(obj.get(&key("p")).unwrap(), Value::Number(7.0));
    }

    #[test]
    fn delete_requires_configurable() {
        let obj = JsObject::ordinary_object_create(None);
        obj.define_property(&key("fixed"), &PropertyDescriptor::none(Value::Number(1.0)))
            .unwrap();
        obj.create_data_property(&key("free"), Value::Number(2.0))
            .unwrap();
        assert!(!obj.delete(&key("fixed")).unwrap());
        assert!(obj.delete(&key("free")).unwrap());
        assert!(!obj.has_property(&key("free")).unwrap());
        assert!(obj.delete(&key("absent")).unwrap());
    }

    // ---- Part B, B5.3: map-based shape invariants ----

    #[test]
    fn fresh_define_transitions_map_and_writes_field() {
        let obj = JsObject::ordinary_object_create(None);
        assert!(obj.fresh_data_define(&PropertyKey::from_utf8("x"), Value::Number(1.0)));
        // The map transitioned and the field holds the value: the map read
        // path serves it, and the property vector agrees.
        assert_eq!(
            obj.map_get(&PropertyKey::from_utf8("x")),
            Some(Value::Number(1.0))
        );
        assert_eq!(obj.get(&key("x")).unwrap(), Value::Number(1.0));
        // Two fresh properties share one transitioned shape; each key reads
        // through its own field.
        assert!(obj.fresh_data_define(&PropertyKey::from_utf8("y"), Value::Number(2.0)));
        assert_eq!(
            obj.map_get(&PropertyKey::from_utf8("x")),
            Some(Value::Number(1.0))
        );
        assert_eq!(
            obj.map_get(&PropertyKey::from_utf8("y")),
            Some(Value::Number(2.0))
        );
    }

    #[test]
    fn fresh_define_attrs_respects_explicit_attributes() {
        // Cut 66: the explicit-attributes variant of `fresh_data_define` —
        // the fresh function/prototype boilerplate (`length`/`name`/
        // `prototype`/`constructor`) carries non-default writable/configurable
        // flags, so the append must encode them in BOTH the map descriptor and
        // the property vector, and the read paths must agree.
        let obj = JsObject::ordinary_object_create(None);
        assert!(obj.fresh_data_define_attrs(
            &PropertyKey::from_utf8("length"),
            Value::Number(1.0),
            false,
            false,
            true,
        ));
        assert_eq!(
            obj.map_get(&PropertyKey::from_utf8("length")),
            Some(Value::Number(1.0))
        );
        let prop = obj.get_own_property(&key("length")).unwrap().unwrap();
        assert_eq!(prop.writable(), Some(false));
        assert!(!prop.enumerable);
        assert!(prop.configurable);
        // A non-writable own property rejects writes (sloppy set fails, no
        // map-field desync: the map still serves the original value).
        assert!(
            !obj.set_key(&PropertyKey::from_utf8("length"), Value::Number(2.0), false)
                .unwrap()
        );
        assert_eq!(
            obj.map_get(&PropertyKey::from_utf8("length")),
            Some(Value::Number(1.0))
        );
        // A configurable property re-definable with the same attributes stays
        // shape-backed and updates its slot in place.
        let map_id = obj.map.get().unwrap().id();
        obj.define_property(
            &key("length"),
            &descriptor(
                Some(Value::Number(3.0)),
                Some(false),
                Some(false),
                Some(true),
            ),
        )
        .unwrap();
        assert!(obj.map.get().is_some());
        assert_eq!(obj.map.get().unwrap().id(), map_id);
        assert!(obj.props_deferred.get());
        assert!(obj.slot_values.get().is_none());
        assert!(obj.property_vector_is_empty());
        assert_eq!(
            obj.map_get(&PropertyKey::from_utf8("length")),
            Some(Value::Number(3.0))
        );
        assert_eq!(obj.get(&key("length")).unwrap(), Value::Number(3.0));
        let prop = obj.get_own_property(&key("length")).unwrap().unwrap();
        assert_eq!(prop.value(), Some(Value::Number(3.0)));
        assert_eq!(prop.writable(), Some(false));
        assert!(!prop.enumerable);
        assert!(prop.configurable);
    }

    #[test]
    fn in_place_value_update_mirrors_into_inline_field() {
        let obj = JsObject::ordinary_object_create(None);
        assert!(obj.fresh_data_define(&PropertyKey::from_utf8("x"), Value::Number(1.0)));
        // The second write goes through the in-place own-descriptor path: the
        // inline field must follow, or the map read serves a stale value.
        assert!(
            obj.set_key(&PropertyKey::from_utf8("x"), Value::Number(2.0), false)
                .unwrap()
        );
        assert_eq!(
            obj.map_get(&PropertyKey::from_utf8("x")),
            Some(Value::Number(2.0))
        );
        assert_eq!(obj.get(&key("x")).unwrap(), Value::Number(2.0));
    }

    #[test]
    fn define_value_update_stays_shape_backed() {
        let obj = JsObject::ordinary_object_create(None);
        assert!(obj.fresh_data_define(&PropertyKey::from_utf8("x"), Value::Number(1.0)));
        assert!(obj.props_deferred.get());
        let map_id = obj.map.get().unwrap().id();
        // A defineProperty value update on a mapped key with the same
        // attributes applies in place to the shape slot.
        obj.define_property(
            &key("x"),
            &descriptor(Some(Value::Number(3.0)), None, None, None),
        )
        .unwrap();
        assert_eq!(obj.map.get().unwrap().id(), map_id);
        assert!(obj.props_deferred.get());
        assert!(obj.slot_values.get().is_none());
        assert!(obj.property_vector_is_empty());
        assert_eq!(
            obj.map_get(&PropertyKey::from_utf8("x")),
            Some(Value::Number(3.0))
        );
        let prop = obj.get_own_property(&key("x")).unwrap().unwrap();
        assert_eq!(prop.value(), Some(Value::Number(3.0)));
        assert_eq!(prop.writable(), Some(true));
        assert!(prop.enumerable && prop.configurable);
        assert_eq!(obj.get(&key("x")).unwrap(), Value::Number(3.0));
    }

    #[test]
    fn delete_of_mapped_key_drops_to_dictionary() {
        let obj = JsObject::ordinary_object_create(None);
        assert!(obj.fresh_data_define(&PropertyKey::from_utf8("x"), Value::Number(1.0)));
        assert!(obj.delete(&key("x")).unwrap());
        // Conversion to dictionary mode dropped the map; the stale inline
        // field was cleared and the property is gone.
        assert!(obj.map.get().is_none());
        assert!(!obj.props_deferred.get());
        assert!(obj.slot_values.get().is_none());
        assert_eq!(obj.map_get(&PropertyKey::from_utf8("x")), None);
        assert_eq!(obj.get(&key("x")).unwrap(), Value::Undefined);
        assert_eq!(obj.property_vector_len(), 0);
    }

    // ---- shape-backed defines ----

    #[test]
    fn vector_free_defines_keep_the_vector_empty_while_serving_props() {
        // A fresh ordinary object's default-attrs defines enter the deferred
        // state: the vector stays empty (no authoritative push), the map
        // describes every key with its value live in the inline field, and
        // presence/read consumers serve from the map WITHOUT materializing
        // (the point of the state — hot literal/construct rows never rebuild
        // the vector).
        let obj = JsObject::ordinary_object_create(None);
        assert!(!obj.props_deferred.get());
        assert!(obj.fresh_data_define(&PropertyKey::from_utf8("a"), Value::Number(1.0)));
        assert!(obj.props_deferred.get(), "the first fresh define enters");
        assert!(obj.fresh_data_define(&PropertyKey::from_utf8("b"), Value::Number(2.0)));
        assert!(obj.fresh_data_define(&PropertyKey::from_utf8("c"), Value::Number(3.0)));
        assert!(obj.props_deferred.get());
        assert!(
            obj.property_vector_is_empty(),
            "no vector push while deferred"
        );
        let map = obj.map.get().unwrap();
        assert_eq!(map.descriptor_count(), 3);
        // Field reads serve every key.
        for (i, name) in ["a", "b", "c"].iter().enumerate() {
            let prop_key = PropertyKey::from_utf8(name);
            assert_eq!(
                obj.map_get(&prop_key),
                Some(Value::Number(i as f64 + 1.0)),
                "{name} map read"
            );
            assert_eq!(
                obj.get_key(&prop_key).unwrap(),
                Value::Number(i as f64 + 1.0),
                "{name} spec read"
            );
        }
        // Presence, descriptors, and chain reads work without materializing.
        assert!(
            obj.has_own_property_key(&PropertyKey::from_utf8("a"))
                .unwrap()
        );
        assert!(
            !obj.has_own_property_key(&PropertyKey::from_utf8("z"))
                .unwrap()
        );
        assert!(obj.has_own_property_atom(crate::string::intern_utf8("b")));
        let prop = obj
            .get_own_property_key(&PropertyKey::from_utf8("c"))
            .unwrap()
            .expect("own c");
        assert_eq!(prop.value(), Some(Value::Number(3.0)));
        assert_eq!(prop.writable(), Some(true));
        assert!(prop.enumerable);
        assert!(prop.configurable);
        assert!(
            obj.props_deferred.get(),
            "presence/read consumers must not materialize"
        );
    }

    #[test]
    fn explicit_attrs_defines_enter_vector_free_and_materialize_faithfully() {
        // The function/prototype boilerplate uses the explicit-attrs form
        // (length/name/caller/arguments with non-default writable/enumerable/
        // configurable). With the `prototype` now lazy there are exactly
        // four boilerplate keys, all below INLINE_FIELDS — so the attrs form
        // must enter the vector-free state too: the map carries the non-
        // default attrs, reads serve the descriptor attrs, and materializing
        // rebuilds the vector with those attrs intact.
        let obj = JsObject::ordinary_object_create(None);
        assert!(obj.fresh_data_define_attrs(
            &PropertyKey::from_utf8("length"),
            Value::Number(1.0),
            false,
            false,
            true,
        ));
        assert!(obj.props_deferred.get(), "the attrs define enters");
        assert!(obj.property_vector_is_empty());
        assert!(obj.fresh_data_define_attrs(
            &PropertyKey::from_utf8("name"),
            Value::String(Handle::new(JsString::from_utf8("f"))),
            false,
            false,
            true,
        ));
        // Descriptor reads serve the map's explicit attrs without
        // materializing.
        let length = obj
            .get_own_property_key(&PropertyKey::from_utf8("length"))
            .unwrap()
            .expect("own length");
        assert_eq!(length.value(), Some(Value::Number(1.0)));
        assert_eq!(length.writable(), Some(false));
        assert!(!length.enumerable);
        assert!(length.configurable);
        // A non-writable own property rejects writes through the map attrs.
        assert!(
            !obj.set_key(&PropertyKey::from_utf8("length"), Value::Number(9.0), false)
                .unwrap()
        );
        assert!(obj.props_deferred.get());
        // Enumeration stays shape-backed with the explicit attrs intact.
        assert_eq!(
            obj.own_property_keys().unwrap(),
            vec![
                PropertyKey::from_utf8("length"),
                PropertyKey::from_utf8("name"),
            ]
        );
        assert!(obj.props_deferred.get());
        assert!(obj.property_vector_is_empty());
        let length = obj
            .get_own_property_key(&PropertyKey::from_utf8("length"))
            .unwrap()
            .expect("own length");
        assert_eq!(length.value(), Some(Value::Number(1.0)));
        assert_eq!(length.writable(), Some(false));
        assert!(!length.enumerable);
        assert!(length.configurable);
        assert_eq!(
            obj.map_get(&PropertyKey::from_utf8("length")),
            Some(Value::Number(1.0))
        );
        // Conversion to dictionary mode preserves the explicit attrs in the
        // authoritative vector and drops the shape.
        obj.materialize_properties();
        assert!(obj.map.get().is_none());
        assert!(!obj.props_deferred.get());
        assert!(obj.slot_values.get().is_none());
        assert_eq!(
            obj.own_property_keys().unwrap(),
            vec![
                PropertyKey::from_utf8("length"),
                PropertyKey::from_utf8("name"),
            ]
        );
        for (name, writable, enumerable, configurable) in
            [("length", false, false, true), ("name", false, false, true)]
        {
            let prop = obj
                .get_own_property(&key(name))
                .unwrap()
                .expect("own property");
            assert_eq!(prop.writable(), Some(writable), "{name} writable");
            assert_eq!(prop.enumerable, enumerable, "{name} enumerable");
            assert_eq!(prop.configurable, configurable, "{name} configurable");
        }
    }

    #[test]
    fn same_key_different_attrs_keep_their_own_descriptors_across_objects() {
        // Two fresh objects share the canonical empty map. The first defines
        // `constructor` with default attrs (a `{ constructor: 1 }` literal);
        // the second defines it non-enumerable (a function prototype's
        // back-reference). The transition tree must fork a DIFFERENT child
        // map per (key, attrs) — a key-only transition cache would hand the
        // second object the first define's map, and its descriptor reads and
        // materialized vector would report `constructor` as enumerable (the
        // S13.2_A4 / 13.2-17 language fixtures).
        let literal = JsObject::ordinary_object_create(None);
        assert!(
            literal.fresh_data_define(&PropertyKey::from_utf8("constructor"), Value::Number(1.0))
        );
        let proto = JsObject::ordinary_object_create(None);
        assert!(proto.fresh_data_define_attrs(
            &PropertyKey::from_utf8("constructor"),
            Value::Number(2.0),
            true,
            false,
            true,
        ));
        // Distinct shapes: the non-default define must not reuse the
        // literal's child map.
        assert_ne!(
            literal.map.get().unwrap().id(),
            proto.map.get().unwrap().id()
        );
        // Each object's descriptors report its own attributes.
        let lit_desc = literal
            .get_own_property_key(&PropertyKey::from_utf8("constructor"))
            .unwrap()
            .expect("literal own constructor");
        assert!(lit_desc.enumerable);
        let proto_desc = proto
            .get_own_property_key(&PropertyKey::from_utf8("constructor"))
            .unwrap()
            .expect("proto own constructor");
        assert!(!proto_desc.enumerable);
        assert_eq!(proto_desc.writable(), Some(true));
        assert!(proto_desc.configurable);
        // Enumeration reads the same attrs from the shape without
        // materializing: the literal's keys include constructor, and the
        // prototype's descriptor still reports it non-enumerable.
        assert_eq!(
            literal.own_property_keys().unwrap(),
            vec![PropertyKey::from_utf8("constructor")]
        );
        let proto_keys = proto.own_property_keys().unwrap();
        assert_eq!(proto_keys, vec![PropertyKey::from_utf8("constructor")]);
        assert!(literal.props_deferred.get());
        assert!(proto.props_deferred.get());
        assert!(literal.property_vector_is_empty());
        assert!(proto.property_vector_is_empty());
        let enumed = proto
            .get_own_property_key(&PropertyKey::from_utf8("constructor"))
            .unwrap()
            .expect("post-enumeration own constructor");
        assert!(!enumed.enumerable);
    }

    #[test]
    fn drop_releases_heap_tracks_owned_storage() {
        // The sweep skips `drop_in_place::<JsObject>` when this says the
        // payload owns nothing. A false negative would leak the buffer, so
        // every owning field must trip the predicate.
        let object = JsObject::ordinary_object_create(None);
        assert!(
            !(*object).drop_releases_heap(),
            "a fresh object owns nothing"
        );

        object
            .create_data_property_key(&PropertyKey::from_utf8("a"), Value::Number(1.0))
            .expect("define");
        assert!(
            !(*object).drop_releases_heap(),
            "shape-backed properties live in the map/in_fields, not on the Rust heap"
        );
        assert!(
            object.dictionary.borrow().is_none(),
            "a shape-backed object carries no cold dictionary box"
        );

        for i in 0..INLINE_FIELDS + 1 {
            object
                .create_data_property_key(
                    &PropertyKey::from_utf8(&format!("k{i}")),
                    Value::Number(1.0),
                )
                .expect("define");
        }
        object.materialize_properties();
        assert!(
            object.with_property_vector(|props| props.slots.is_some()),
            "the spilled property vector lives in a slot box"
        );
        assert!(
            (*object).drop_releases_heap(),
            "the cold dictionary Box lives on the Rust heap and must be dropped"
        );

        let private = JsObject::ordinary_object_create(None);
        assert!(
            !(*private).drop_releases_heap(),
            "a fresh object owns nothing"
        );
        private
            .private_element_add(PrivateElement {
                name_id: 1,
                kind: PrivateElementKind::Field(Value::Number(1.0)),
            })
            .expect("private element");
        assert!(
            (*private).drop_releases_heap(),
            "an object with a private-element extension owns its buffer"
        );

        let indexed = JsObject::ordinary_object_create(None);
        for i in 0..20 {
            indexed
                .create_data_property(
                    &JsString::from_utf8(&format!("v{i}")),
                    Value::Number(i as f64),
                )
                .expect("define");
        }
        indexed.materialize_properties();
        // Building the lazy key index allocates the extension box, which owns
        // the index table; the extension presence makes the object drop.
        indexed.get(&key("v19")).expect("lookup");
        assert!(indexed.property_index_built());
        assert!(indexed.ext.get().is_some());
        assert!(
            (*indexed).drop_releases_heap(),
            "a built key index lives in the extension the object must drop"
        );
        // Clearing the index keeps the extension installed, so the object
        // still drops.
        indexed.delete(&key("v19")).expect("delete");
        assert!(!indexed.property_index_built());
        assert!(indexed.ext.get().is_some());
        assert!(
            (*indexed).drop_releases_heap(),
            "an installed extension still needs the drop"
        );
    }

    #[test]
    fn adopt_vector_free_fields_matches_sequential_defines() {
        // The Cut 67 function-boilerplate batch (length/name[/caller/
        // arguments] adopted as one pre-forked shape) must leave an object
        // in exactly the state the sequential defines would: the same shared
        // map (identical descriptor attrs), the same field values, the
        // deferred bit set, an identical materialized vector, and identical
        // behavior on later structural changes.
        let boilerplate = [
            (
                PropertyKey::from_utf8("length"),
                MapAttrs::new(false, false, true),
            ),
            (
                PropertyKey::from_utf8("name"),
                MapAttrs::new(false, false, true),
            ),
            (
                PropertyKey::from_utf8("caller"),
                MapAttrs::new(false, false, false),
            ),
            (
                PropertyKey::from_utf8("arguments"),
                MapAttrs::new(false, false, false),
            ),
        ];
        let mut shape = crate::map::canonical_empty_map(None);
        for (key, attrs) in &boilerplate {
            shape = shape.get_or_create_child(key.clone(), *attrs).unwrap();
        }
        let length = Value::Number(2.0);
        let name = Value::String(Handle::new(JsString::from_utf8("f")));

        let batched = JsObject::ordinary_object_create(None);
        assert!(
            batched.adopt_vector_free_fields(
                shape,
                &[length, name, Value::Undefined, Value::Undefined]
            )
        );
        assert!(batched.props_deferred.get());
        assert!(batched.property_vector_is_empty());

        let sequential = JsObject::ordinary_object_create(None);
        for (key, value, writable, enumerable, configurable) in [
            (PropertyKey::from_utf8("length"), length, false, false, true),
            (PropertyKey::from_utf8("name"), name, false, false, true),
            (
                PropertyKey::from_utf8("caller"),
                Value::Undefined,
                false,
                false,
                false,
            ),
            (
                PropertyKey::from_utf8("arguments"),
                Value::Undefined,
                false,
                false,
                false,
            ),
        ] {
            assert!(sequential.fresh_data_define_attrs(
                &key,
                value,
                writable,
                enumerable,
                configurable
            ));
        }
        assert!(sequential.props_deferred.get());
        // Identical shared shape and field values.
        assert_eq!(
            batched.map.get().unwrap().id(),
            sequential.map.get().unwrap().id()
        );
        for key in ["length", "name", "caller", "arguments"] {
            let prop_key = PropertyKey::from_utf8(key);
            let a = batched
                .get_own_property_key(&prop_key)
                .unwrap()
                .expect("batched own");
            let b = sequential
                .get_own_property_key(&prop_key)
                .unwrap()
                .expect("sequential own");
            assert_eq!(a.value(), b.value(), "{key} value");
            assert_eq!(a.writable(), b.writable(), "{key} writable");
            assert_eq!(a.enumerable, b.enumerable, "{key} enumerable");
            assert_eq!(a.configurable, b.configurable, "{key} configurable");
        }
        // Identical enumeration order and attrs, still shape-backed.
        assert_eq!(
            batched.own_property_keys().unwrap(),
            sequential.own_property_keys().unwrap()
        );
        assert!(batched.props_deferred.get());
        assert!(sequential.props_deferred.get());
        assert!(batched.property_vector_is_empty());
        assert!(sequential.property_vector_is_empty());
        // A later fresh define behaves identically on both (the batched
        // object shares the sequential defines' shape).
        for object in [&batched, &sequential] {
            assert!(object.fresh_data_define(&PropertyKey::from_utf8("extra"), Value::Number(1.0)));
        }
        assert_eq!(
            batched.map.get().unwrap().id(),
            sequential.map.get().unwrap().id()
        );
        assert_eq!(
            batched.get_key(&PropertyKey::from_utf8("extra")).unwrap(),
            sequential
                .get_key(&PropertyKey::from_utf8("extra"))
                .unwrap()
        );
    }

    #[test]
    fn adopt_vector_free_fields_guards() {
        // Rejects: a non-empty current map, a non-empty vector, and a count
        // that does not match the shape's descriptors.
        let mut shape = crate::map::canonical_empty_map(None);
        shape = shape
            .get_or_create_child(PropertyKey::from_utf8("a"), MapAttrs::new(true, true, true))
            .unwrap();
        // Count mismatch (map describes 1 key, 2 values offered).
        let obj = JsObject::ordinary_object_create(None);
        assert!(!obj.adopt_vector_free_fields(shape, &[Value::Number(1.0), Value::Number(2.0)]));
        // A non-empty current map (an object that already has a property).
        let used = JsObject::ordinary_object_create(None);
        assert!(used.fresh_data_define(&PropertyKey::from_utf8("x"), Value::Number(1.0)));
        assert!(!used.adopt_vector_free_fields(shape, &[Value::Number(9.0)]));
        // A non-empty vector (materialized then adoption attempted).
        let materialized = JsObject::ordinary_object_create(None);
        assert!(materialized.fresh_data_define(&PropertyKey::from_utf8("y"), Value::Number(2.0)));
        materialized.materialize_properties();
        assert!(!materialized.adopt_vector_free_fields(shape, &[Value::Number(3.0)]));
        // A fresh object with a matching shape adopts.
        let fresh = JsObject::ordinary_object_create(None);
        assert!(fresh.adopt_vector_free_fields(shape, &[Value::Number(7.0)]));
        assert!(fresh.props_deferred.get());
        assert_eq!(
            fresh.map_get(&PropertyKey::from_utf8("a")),
            Some(Value::Number(7.0))
        );
    }

    #[test]
    fn materialize_rebuilds_the_exact_vector() {
        // Enumeration reads the map descriptors in order without
        // materializing: strings then symbols in define order (indices first
        // via the ordinary key sort). Explicit materialization still rebuilds
        // the vector with the field values and default attributes.
        let symbol_key = PropertyKey::Symbol(well_known("toPrimitive"));
        let obj = JsObject::ordinary_object_create(None);
        assert!(obj.fresh_data_define(&PropertyKey::from_utf8("5"), Value::Number(50.0)));
        assert!(obj.fresh_data_define(&PropertyKey::from_utf8("a"), Value::Number(1.0)));
        assert!(obj.fresh_data_define(&symbol_key, Value::Number(7.0)));
        assert!(obj.fresh_data_define(&PropertyKey::from_utf8("b"), Value::Number(2.0)));
        assert!(obj.props_deferred.get());
        let keys = obj.own_property_keys().unwrap();
        assert!(obj.props_deferred.get(), "enumeration stays shape-backed");
        assert!(
            obj.property_vector_is_empty(),
            "enumeration does not materialize"
        );
        assert_eq!(keys.len(), 4);
        assert_eq!(keys[0], PropertyKey::from_utf8("5"));
        assert_eq!(keys[1], PropertyKey::from_utf8("a"));
        assert_eq!(keys[2], PropertyKey::from_utf8("b"));
        assert_eq!(keys[3], symbol_key);
        let generation = obj.generation();
        obj.materialize_properties();
        assert_ne!(obj.generation(), generation, "conversion bumps generation");
        assert!(!obj.props_deferred.get());
        assert!(obj.map.get().is_none(), "conversion drops the map");
        assert!(obj.slot_values.get().is_none());
        assert_eq!(obj.property_vector_len(), 4);
        // The rebuilt dictionary vector preserves descriptor order: every
        // key's vector slot is its descriptor ordinal, and reads agree.
        let entries: Vec<PropertyKey> = obj
            .with_property_vector(|props| props.iter().map(|(stored, _)| stored.clone()).collect());
        assert_eq!(
            entries,
            vec![
                PropertyKey::from_utf8("5"),
                PropertyKey::from_utf8("a"),
                symbol_key.clone(),
                PropertyKey::from_utf8("b"),
            ]
        );
        let symbol_slot = obj.property_slot(&symbol_key).unwrap();
        assert_eq!(symbol_slot, 2, "symbol vector slot");
        assert_eq!(obj.property_slot(&PropertyKey::from_utf8("b")), Some(3));
        assert_eq!(obj.property_slot(&PropertyKey::from_utf8("a")), Some(1));
        assert_eq!(
            obj.get_key(&PropertyKey::from_utf8("a")).unwrap(),
            Value::Number(1.0)
        );
        assert_eq!(
            obj.get_key(&PropertyKey::from_utf8("b")).unwrap(),
            Value::Number(2.0)
        );
        assert_eq!(obj.map_get(&PropertyKey::from_utf8("b")), None);
        assert_eq!(obj.map_field(0), None);
        // The materialized entries carry default attributes.
        let desc = obj
            .get_own_property_key(&PropertyKey::from_utf8("a"))
            .unwrap()
            .unwrap();
        assert_eq!(desc.writable(), Some(true));
        assert!(desc.enumerable && desc.configurable);
    }

    #[test]
    fn structural_ops_materialize_then_behave() {
        // Delete and redefinition on a vector-free object: materialize first,
        // then the ordinary machinery (which drops the map on a mapped
        // delete and applies attribute changes on a redefine).
        let obj = JsObject::ordinary_object_create(None);
        assert!(obj.fresh_data_define(&PropertyKey::from_utf8("x"), Value::Number(1.0)));
        assert!(obj.fresh_data_define(&PropertyKey::from_utf8("y"), Value::Number(2.0)));
        assert!(obj.props_deferred.get());
        // A delete materializes, removes, and drops the object to dictionary
        // mode (the map described the deleted key).
        assert!(obj.delete(&key("x")).unwrap());
        assert!(!obj.props_deferred.get());
        assert_eq!(obj.get(&key("x")).unwrap(), Value::Undefined);
        assert_eq!(obj.map.get(), None);
        assert!(
            obj.has_own_property_key(&PropertyKey::from_utf8("y"))
                .unwrap()
        );
        // A redefinition with explicit attributes materializes and sticks.
        let obj2 = JsObject::ordinary_object_create(None);
        assert!(obj2.fresh_data_define(&PropertyKey::from_utf8("a"), Value::Number(1.0)));
        assert!(obj2.props_deferred.get());
        obj2.define_property(
            &key("a"),
            &descriptor(Some(Value::Number(1.0)), Some(false), None, None),
        )
        .unwrap();
        assert!(!obj2.props_deferred.get());
        assert!(!obj2.set(&key("a"), Value::Number(9.0), false).unwrap());
        assert_eq!(obj2.get(&key("a")).unwrap(), Value::Number(1.0));
        // The writable:false redefinition drifted the mapped key's attrs, so
        // the object is in dictionary mode (a shared map cannot lie about
        // them). A later duplicate define setting writable back applies to
        // the vector and stays dictionary — no map re-acquisition — but the
        // value and subsequent writes behave.
        assert!(obj2.map.get().is_none());
        obj2.define_property(
            &key("a"),
            &descriptor(Some(Value::Number(2.0)), Some(true), None, None),
        )
        .unwrap();
        assert!(obj2.map.get().is_none());
        assert_eq!(obj2.get(&key("a")).unwrap(), Value::Number(2.0));
        assert!(obj2.set(&key("a"), Value::Number(3.0), false).unwrap());
        assert_eq!(obj2.get(&key("a")).unwrap(), Value::Number(3.0));
    }

    #[test]
    fn materialize_converts_mixed_shape_to_dictionary_and_keeps_behaving() {
        // A shape-backed object with inline data, accessor descriptors,
        // presize holes, non-default attributes, and spilled value slots:
        // materialization converts it to dictionary mode, preserves every
        // written key/value/attribute/order, skips the holes, and leaves the
        // authoritative vector serving every later operation.
        let hole0 = PropertyKey::from_utf8("hole0");
        let a = PropertyKey::from_utf8("a");
        let acc = PropertyKey::from_utf8("acc");
        let hole_acc = PropertyKey::from_utf8("hole_acc");
        let flag = PropertyKey::from_utf8("flag");
        let mut map = canonical_empty_map(None);
        map = map
            .get_or_create_child(hole0.clone(), MapAttrs::new(true, true, true))
            .unwrap();
        map = map
            .get_or_create_child(a.clone(), MapAttrs::new(true, true, true))
            .unwrap();
        map = map
            .get_or_create_child(acc.clone(), MapAttrs::accessor(true, false))
            .unwrap();
        map = map
            .get_or_create_child(hole_acc.clone(), MapAttrs::accessor(false, true))
            .unwrap();
        map = map
            .get_or_create_child(flag.clone(), MapAttrs::new(false, true, false))
            .unwrap();
        for i in 0..3 {
            let key = PropertyKey::from_utf8(&format!("k{i}"));
            map = map
                .get_or_create_child(key, MapAttrs::new(true, true, true))
                .unwrap();
        }
        let obj = JsObject::ordinary_object_create_with_map(None, map);
        obj.enter_vector_free();
        let slot = |key: &PropertyKey| {
            let map = obj.map.get().unwrap();
            let ordinal = map.find_ordinal(key).unwrap();
            map.descriptor_at(ordinal).unwrap().1
        };
        assert_eq!(slot(&hole0), 0);
        assert_eq!(slot(&a), 1);
        assert_eq!(slot(&acc), 2);
        assert_eq!(slot(&hole_acc), 4);
        assert_eq!(slot(&flag), 6);
        let getter = builtin("get acc", |_, _| Ok(Value::Number(42.0)));
        let setter = builtin("set acc", |_, _| Ok(Value::Undefined));
        obj.set_slot_value(slot(&a), Value::Number(1.0));
        obj.set_slot_value(slot(&acc), getter);
        obj.set_slot_value(slot(&acc) + 1, setter);
        obj.set_slot_value(slot(&flag), Value::Boolean(true));
        for i in 0..3 {
            let key = PropertyKey::from_utf8(&format!("k{i}"));
            let s = slot(&key);
            assert_eq!(s, INLINE_FIELDS + i, "spilled slot for k{i}");
            obj.set_slot_value(s, Value::Number((10 * (i + 1)) as f64));
        }
        assert!(obj.props_deferred.get());
        assert!(obj.property_vector_is_empty());
        assert!(obj.slot_values.get().is_some());
        assert!(!obj.has_own_property_key(&hole0).unwrap());
        assert!(!obj.has_own_property_key(&hole_acc).unwrap());
        assert!(obj.has_own_property_key(&a).unwrap());

        obj.materialize_properties();
        assert!(obj.map.get().is_none());
        assert!(!obj.props_deferred.get());
        assert!(obj.slot_values.get().is_none());
        assert!(
            obj.in_fields
                .iter()
                .all(|field| field.get().is_uninitialized())
        );
        let expected_keys = vec![
            a.clone(),
            acc.clone(),
            flag.clone(),
            PropertyKey::from_utf8("k0"),
            PropertyKey::from_utf8("k1"),
            PropertyKey::from_utf8("k2"),
        ];
        obj.with_property_vector(|props| {
            assert_eq!(props.len(), expected_keys.len());
            let keys: Vec<PropertyKey> = props.iter().map(|(stored, _)| stored.clone()).collect();
            assert_eq!(keys, expected_keys);
        });
        assert_eq!(obj.get_key(&a).unwrap(), Value::Number(1.0));
        let a_desc = obj.get_own_property_key(&a).unwrap().unwrap();
        assert_eq!(a_desc.value(), Some(Value::Number(1.0)));
        assert_eq!(a_desc.writable(), Some(true));
        assert!(a_desc.enumerable && a_desc.configurable);
        let acc_desc = obj.get_own_property_key(&acc).unwrap().unwrap();
        assert!(acc_desc.is_accessor());
        assert_eq!(acc_desc.getter(), Some(getter));
        assert_eq!(acc_desc.setter(), Some(setter));
        assert!(acc_desc.enumerable && !acc_desc.configurable);
        assert_eq!(obj.get_key(&acc).unwrap(), Value::Number(42.0));
        let flag_desc = obj.get_own_property_key(&flag).unwrap().unwrap();
        assert_eq!(flag_desc.value(), Some(Value::Boolean(true)));
        assert_eq!(flag_desc.writable(), Some(false));
        assert!(flag_desc.enumerable && !flag_desc.configurable);
        for i in 0..3 {
            let key = PropertyKey::from_utf8(&format!("k{i}"));
            let desc = obj.get_own_property_key(&key).unwrap().unwrap();
            assert_eq!(desc.value(), Some(Value::Number((10 * (i + 1)) as f64)));
            assert_eq!(desc.writable(), Some(true));
            assert!(desc.enumerable && desc.configurable);
        }
        assert!(obj.get_own_property_key(&hole0).unwrap().is_none());
        assert!(obj.get_own_property_key(&hole_acc).unwrap().is_none());

        // Reads, writes, defines, deletes, and enumeration all serve the
        // dictionary vector; new properties append at its end and no map is
        // re-attached.
        assert!(obj.set_key(&a, Value::Number(7.0), false).unwrap());
        assert_eq!(obj.get_key(&a).unwrap(), Value::Number(7.0));
        let k1 = PropertyKey::from_utf8("k1");
        assert!(obj.set_key(&k1, Value::Number(21.0), false).unwrap());
        assert_eq!(obj.get_key(&k1).unwrap(), Value::Number(21.0));
        assert!(obj.set_key(&acc, Value::Number(5.0), false).unwrap());
        let new_key = PropertyKey::from_utf8("new");
        assert!(obj.fresh_data_define(&new_key, Value::Number(99.0)));
        assert!(obj.map.get().is_none());
        assert_eq!(obj.property_vector_len(), 7);
        assert_eq!(
            obj.with_property_vector(|props| props.last().map(|(stored, _)| stored.clone())),
            Some(new_key.clone())
        );
        assert_eq!(obj.get_key(&new_key).unwrap(), Value::Number(99.0));
        obj.define_property(
            &key("a"),
            &descriptor(Some(Value::Number(8.0)), Some(false), None, None),
        )
        .unwrap();
        assert!(obj.map.get().is_none());
        assert!(!obj.props_deferred.get());
        let a_desc = obj.get_own_property_key(&a).unwrap().unwrap();
        assert_eq!(a_desc.value(), Some(Value::Number(8.0)));
        assert_eq!(a_desc.writable(), Some(false));
        assert!(a_desc.enumerable && a_desc.configurable);
        let k0 = PropertyKey::from_utf8("k0");
        assert!(obj.delete(&key("k0")).unwrap());
        assert!(obj.map.get().is_none());
        assert!(!obj.props_deferred.get());
        assert!(obj.get_own_property_key(&k0).unwrap().is_none());
        assert_eq!(obj.get_key(&k0).unwrap(), Value::Undefined);
        assert_eq!(
            obj.own_property_keys().unwrap(),
            vec![a, acc, flag, k1, PropertyKey::from_utf8("k2"), new_key]
        );
    }

    #[test]
    fn materialize_old_shape_object_barriers_young_values_and_symbol_key() {
        let mut roots = crate::heap::RootScope::new();
        let object = JsObject::ordinary_object_create(None);
        roots.root_box(object);
        for i in 0..=INLINE_FIELDS {
            let key = PropertyKey::from_utf8(&format!("k{i}"));
            assert!(object.fresh_data_define(&key, Value::Number(i as f64)));
        }
        assert!(object.props_deferred.get());
        assert!(object.slot_values.get().is_some());
        // Promote the object, its map, and the value-slot box.
        crate::heap::with_heap_mut(|heap| {
            heap.collect(&[]);
        });
        let inline_key = PropertyKey::from_utf8("k0");
        let slot_key = PropertyKey::from_utf8(&format!("k{INLINE_FIELDS}"));
        let symbol = Handle::new(Symbol::new(Some(JsString::from_utf8("young symbol key"))));
        let symbol_key = PropertyKey::Symbol(symbol);
        {
            let mut local = crate::heap::RootScope::new();
            let inline_value = Value::String(Handle::new(JsString::from_utf8("young inline")));
            local.root_value(inline_value);
            let slot_value = Value::String(Handle::new(JsString::from_utf8("young slot")));
            local.root_value(slot_value);
            local.root_box(symbol);
            assert!(object.set_key(&inline_key, inline_value, false).unwrap());
            assert!(object.set_key(&slot_key, slot_value, false).unwrap());
            assert!(object.fresh_data_define(&symbol_key, Value::Number(77.0)));
        }
        assert!(object.props_deferred.get());
        assert!(object.slot_values.get().is_some());
        assert!(
            object
                .map
                .get()
                .unwrap()
                .find_ordinal(&symbol_key)
                .is_some()
        );
        object.materialize_properties();
        assert!(object.map.get().is_none());
        assert!(!object.props_deferred.get());
        assert!(object.slot_values.get().is_none());
        assert!(crate::heap::remembered_count() >= 1);
        crate::heap::with_heap_mut(|heap| {
            heap.collect_minor(&[]);
        });
        // The young values and symbol key moved out of the shape into the
        // dictionary vector without external roots; the barriers kept them
        // alive across the minor.
        let stored = object.get_key(&inline_key).unwrap();
        assert_eq!(
            stored.as_string().unwrap().as_slice().to_vec(),
            JsString::from_utf8("young inline").as_slice().to_vec()
        );
        let stored = object.get_key(&slot_key).unwrap();
        assert_eq!(
            stored.as_string().unwrap().as_slice().to_vec(),
            JsString::from_utf8("young slot").as_slice().to_vec()
        );
        let stored = object.get_own_property_key(&symbol_key).unwrap().unwrap();
        assert_eq!(stored.value(), Some(Value::Number(77.0)));
        assert!(object.has_own_property_key(&symbol_key).unwrap());
        assert_eq!(object.property_vector_len(), INLINE_FIELDS + 2);
    }

    #[test]
    fn define_delete_and_attr_changes_convert_shape_backed_to_dictionary() {
        // A same-attribute value define on an existing shape-backed key stays
        // shape-backed and updates the slot; a delete or attribute change
        // converts to dictionary mode.
        let define = JsObject::ordinary_object_create(None);
        let x = PropertyKey::from_utf8("x");
        assert!(define.fresh_data_define(&x, Value::Number(1.0)));
        assert!(define.props_deferred.get());
        define
            .define_property(
                &key("x"),
                &descriptor(Some(Value::Number(3.0)), None, None, None),
            )
            .unwrap();
        assert!(define.map.get().is_some());
        assert!(define.props_deferred.get());
        assert!(define.property_vector_is_empty());
        assert_eq!(define.map_get(&x), Some(Value::Number(3.0)));
        assert_eq!(define.get_key(&x).unwrap(), Value::Number(3.0));
        // A writable change is not representable on the map: convert.
        define
            .define_property(
                &key("x"),
                &descriptor(Some(Value::Number(3.0)), Some(false), None, None),
            )
            .unwrap();
        assert!(define.map.get().is_none());
        assert!(!define.props_deferred.get());
        assert!(define.slot_values.get().is_none());
        assert_eq!(define.get_key(&x).unwrap(), Value::Number(3.0));
        assert_eq!(define.property_vector_len(), 1);
        // A delete of a spilled shape-backed key converts to dictionary mode
        // and leaves the remaining keys in order.
        let delete = JsObject::ordinary_object_create(None);
        for i in 0..=INLINE_FIELDS {
            let key = PropertyKey::from_utf8(&format!("k{i}"));
            assert!(delete.fresh_data_define(&key, Value::Number(i as f64)));
        }
        assert!(delete.slot_values.get().is_some());
        let victim = PropertyKey::from_utf8("k0");
        let last = PropertyKey::from_utf8(&format!("k{INLINE_FIELDS}"));
        assert!(delete.delete_key(&victim).unwrap());
        assert!(delete.map.get().is_none());
        assert!(!delete.props_deferred.get());
        assert!(delete.slot_values.get().is_none());
        assert_eq!(delete.get_key(&victim).unwrap(), Value::Undefined);
        assert_eq!(
            delete.get_key(&last).unwrap(),
            Value::Number(INLINE_FIELDS as f64)
        );
        assert_eq!(delete.property_vector_len(), INLINE_FIELDS);
        // An attribute change converts and sticks; a sibling keeps its shape.
        let attrs = JsObject::ordinary_object_create(None);
        let y = PropertyKey::from_utf8("y");
        assert!(attrs.fresh_data_define(&x, Value::Number(1.0)));
        assert!(attrs.fresh_data_define(&y, Value::Number(2.0)));
        attrs
            .define_property(
                &key("x"),
                &descriptor(
                    Some(Value::Number(1.0)),
                    Some(false),
                    Some(false),
                    Some(true),
                ),
            )
            .unwrap();
        assert!(attrs.map.get().is_none());
        assert!(!attrs.props_deferred.get());
        assert!(attrs.slot_values.get().is_none());
        let desc = attrs.get_own_property_key(&x).unwrap().unwrap();
        assert_eq!(desc.writable(), Some(false));
        assert!(!desc.enumerable);
        assert!(desc.configurable);
        assert!(!attrs.set_key(&x, Value::Number(9.0), false).unwrap());
        assert_eq!(attrs.get_key(&x).unwrap(), Value::Number(1.0));
        assert_eq!(attrs.get_key(&y).unwrap(), Value::Number(2.0));
        assert!(attrs.set_key(&y, Value::Number(9.0), false).unwrap());
        assert_eq!(attrs.get_key(&y).unwrap(), Value::Number(9.0));
    }

    #[test]
    fn fifth_fresh_key_uses_slot_values_while_deferred() {
        let obj = JsObject::ordinary_object_create(None);
        for i in 0..INLINE_FIELDS {
            assert!(obj.fresh_data_define(
                &PropertyKey::from_utf8(&format!("k{i}")),
                Value::Number(i as f64)
            ));
        }
        assert!(obj.props_deferred.get());
        assert!(obj.property_vector_is_empty());
        let fifth = PropertyKey::from_utf8(&format!("k{INLINE_FIELDS}"));
        assert!(obj.fresh_data_define(&fifth, Value::Number(INLINE_FIELDS as f64)));
        assert!(obj.props_deferred.get(), "the fifth key stays in the shape");
        assert!(obj.property_vector_is_empty());
        assert!(obj.has_own_property_key(&fifth).unwrap());
        assert_eq!(
            obj.map_get(&fifth),
            Some(Value::Number(INLINE_FIELDS as f64))
        );
        let slots = obj.slot_values.get().expect("value-slot box");
        assert_eq!(slots.get(0), Some(Value::Number(INLINE_FIELDS as f64)));
        for i in 0..=INLINE_FIELDS {
            let prop_key = PropertyKey::from_utf8(&format!("k{i}"));
            assert_eq!(obj.get_key(&prop_key).unwrap(), Value::Number(i as f64));
            assert_eq!(obj.map_get(&prop_key), Some(Value::Number(i as f64)));
        }
        let keys = obj.own_property_keys().unwrap();
        assert_eq!(keys.len(), INLINE_FIELDS + 1);
    }

    #[test]
    fn presized_object_enters_vector_free_state_on_first_define() {
        // Constructor-boilerplate presize starts the object on a map that
        // ALREADY describes the body's fields, with the vector empty and the
        // fields unwritten. The first body store enters the deferred state
        // (hole-aware: a described key is an own property only once its
        // field is written), so fills write fields with NO authoritative-
        // vector push — the presize store fast path.
        let map = canonical_empty_map(None);
        let mut map = map;
        let m1 = map
            .get_or_create_child(PropertyKey::from_utf8("a"), MapAttrs::new(true, true, true))
            .unwrap();
        let mut m1 = m1;
        let m2 = m1
            .get_or_create_child(PropertyKey::from_utf8("b"), MapAttrs::new(true, true, true))
            .unwrap();
        let obj = JsObject::ordinary_object_create_with_map(None, m2);
        assert!(!obj.props_deferred.get());
        assert!(obj.property_vector_is_empty());
        // Defining the pre-described key a enters the deferred state: the
        // fill writes the field, the vector stays empty, and the unwritten
        // pre-described b is still NOT an own property (a hole).
        assert!(obj.fresh_data_define(&PropertyKey::from_utf8("a"), Value::Number(1.0)));
        assert!(obj.props_deferred.get());
        assert_eq!(obj.property_vector_len(), 0);
        assert!(
            obj.has_own_property_key(&PropertyKey::from_utf8("a"))
                .unwrap()
        );
        assert!(
            !obj.has_own_property_key(&PropertyKey::from_utf8("b"))
                .unwrap(),
            "an unwritten presized field is a hole, not an own property"
        );
        // Filling b stays deferred (ascending descriptor order).
        assert!(obj.fresh_data_define(&PropertyKey::from_utf8("b"), Value::Number(2.0)));
        assert!(obj.props_deferred.get());
        assert_eq!(obj.property_vector_len(), 0);
        assert!(
            obj.has_own_property_key(&PropertyKey::from_utf8("b"))
                .unwrap()
        );
        // Enumeration reads the written descriptors in ordinal order
        // (== creation order for in-order fills), skips nothing here, and
        // stays shape-backed.
        assert_eq!(
            obj.own_property_keys().unwrap(),
            vec![PropertyKey::from_utf8("a"), PropertyKey::from_utf8("b")]
        );
        assert!(obj.props_deferred.get());
        assert!(obj.property_vector_is_empty());
    }

    #[test]
    fn presize_hole_stays_absent_and_materialize_skips_it() {
        // A presize body may skip a field conditionally: the hole reads
        // absent (falls through to the prototype / reads as no own
        // property), and materializing enumerates only the written keys.
        let map = canonical_empty_map(None);
        let mut map = map;
        let m1 = map
            .get_or_create_child(PropertyKey::from_utf8("x"), MapAttrs::new(true, true, true))
            .unwrap();
        let mut m1 = m1;
        let m2 = m1
            .get_or_create_child(PropertyKey::from_utf8("y"), MapAttrs::new(true, true, true))
            .unwrap();
        let obj = JsObject::ordinary_object_create_with_map(None, m2);
        // Only y is written: x stays a hole below it (still ascending — a
        // single write).
        assert!(obj.fresh_data_define(&PropertyKey::from_utf8("y"), Value::Number(9.0)));
        assert!(obj.props_deferred.get());
        assert!(
            !obj.has_own_property_key(&PropertyKey::from_utf8("x"))
                .unwrap()
        );
        assert!(
            obj.has_own_property_key(&PropertyKey::from_utf8("y"))
                .unwrap()
        );
        assert_eq!(
            obj.get_key(&PropertyKey::from_utf8("x")).unwrap(),
            Value::Undefined
        );
        assert_eq!(
            obj.own_property_keys().unwrap(),
            vec![PropertyKey::from_utf8("y")]
        );
        assert!(obj.props_deferred.get());
        assert!(obj.property_vector_is_empty());
        // Filling the earlier hole now (descending: y is already written)
        // materializes first and appends in execution order.
        assert!(obj.fresh_data_define(&PropertyKey::from_utf8("x"), Value::Number(1.0)));
        assert!(!obj.props_deferred.get());
        assert_eq!(
            obj.own_property_keys().unwrap(),
            vec![PropertyKey::from_utf8("y"), PropertyKey::from_utf8("x")]
        );
    }

    #[test]
    fn presize_fresh_keys_transition_then_overflow_materializes_and_appends() {
        // A body may write keys the pattern did not record: while the map
        // has room below INLINE_FIELDS they transition (still vector-free);
        // a fresh key on a full map materializes the written prefix
        // (skipping the unwritten presize holes) and appends through the
        // standard path (its storage is the vector).
        let map = canonical_empty_map(None);
        let mut map = map;
        for name in ["k0", "k1"] {
            map = map
                .get_or_create_child(
                    PropertyKey::from_utf8(name),
                    MapAttrs::new(true, true, true),
                )
                .unwrap();
        }
        let obj = JsObject::ordinary_object_create_with_map(None, map);
        assert!(obj.fresh_data_define(&PropertyKey::from_utf8("k0"), Value::Number(0.0)));
        // Fresh keys beyond the presize transition below the field cap.
        for i in 2..INLINE_FIELDS {
            let name = format!("k{i}");
            assert!(obj.fresh_data_define(&PropertyKey::from_utf8(&name), Value::Number(i as f64)));
        }
        assert!(obj.props_deferred.get());
        assert_eq!(obj.property_vector_len(), 0);
        assert!(
            obj.has_own_property_key(&PropertyKey::from_utf8("k2"))
                .unwrap()
        );
        assert!(
            !obj.has_own_property_key(&PropertyKey::from_utf8("k1"))
                .unwrap()
        );
        // The map is now full (k0..k{cap-1}); a fresh key at the cap
        // materializes the written prefix and appends vector-only.
        let overflow = format!("k{INLINE_FIELDS}");
        assert!(obj.fresh_data_define(&PropertyKey::from_utf8(&overflow), Value::Number(99.0)));
        assert!(obj.props_deferred.get());
        assert!(obj.property_vector_is_empty());
        assert_eq!(
            obj.slot_values.get().and_then(|slots| slots.get(0)),
            Some(Value::Number(99.0))
        );
        let mut expected = Vec::new();
        expected.push(PropertyKey::from_utf8("k0"));
        for i in 2..INLINE_FIELDS {
            expected.push(PropertyKey::from_utf8(&format!("k{i}")));
        }
        expected.push(PropertyKey::from_utf8(&overflow));
        assert_eq!(obj.own_property_keys().unwrap(), expected);
        assert!(
            obj.has_own_property_key(&PropertyKey::from_utf8(&format!("k{INLINE_FIELDS}")))
                .unwrap()
        );
        assert!(
            !obj.has_own_property_key(&PropertyKey::from_utf8("k1"))
                .unwrap()
        );
    }

    #[test]
    fn deferred_field_write_updates_only_written_writable_described_fields() {
        // The runtime's warm-store fallback on a vector-free receiver uses
        // this: an in-place value update on a written, writable,
        // map-described field. A hole (absent property), a non-writable
        // descriptor, and a non-deferred object all decline so the full
        // [[Set]] runs.
        let map = canonical_empty_map(None);
        let mut map = map;
        let m1 = map
            .get_or_create_child(PropertyKey::from_utf8("w"), MapAttrs::new(true, true, true))
            .unwrap();
        let mut m1 = m1;
        // rw: writable; ro: non-writable (a length-style boilerplate key).
        let m2 = m1
            .get_or_create_child(
                PropertyKey::from_utf8("ro"),
                MapAttrs::new(false, true, true),
            )
            .unwrap();
        let obj = JsObject::ordinary_object_create_with_map(None, m2);
        let w = PropertyKey::from_utf8("w");
        let ro = PropertyKey::from_utf8("ro");
        // Before any fill the fields are holes: an update must decline (the
        // store is a define).
        assert!(!obj.deferred_field_write(&w, Value::Number(1.0)));
        // Fill both fields through defines (w writable, ro not).
        assert!(obj.fresh_data_define(&w, Value::Number(1.0)));
        assert!(obj.fresh_data_define(&ro, Value::Number(2.0)));
        // In-place update on the writable field writes the field, keeps the
        // deferred state (no vector materializes), and does not bump.
        let generation = obj.generation();
        assert!(obj.deferred_field_write(&w, Value::Number(7.0)));
        assert_eq!(obj.map_get(&w), Some(Value::Number(7.0)));
        assert!(obj.props_deferred.get());
        assert_eq!(obj.property_vector_len(), 0);
        assert_eq!(obj.generation(), generation, "no bump on a value write");
        // A non-writable described field declines.
        assert!(!obj.deferred_field_write(&ro, Value::Number(9.0)));
        assert_eq!(obj.map_get(&ro), Some(Value::Number(2.0)));
        // An undescribed key declines.
        assert!(!obj.deferred_field_write(&PropertyKey::from_utf8("other"), Value::Number(1.0)));
        // A dictionary (materialized) object declines: the vector-scan
        // paths serve it.
        obj.materialize_properties();
        assert!(!obj.props_deferred.get());
        assert!(obj.map.get().is_none());
        assert!(obj.slot_values.get().is_none());
        assert!(!obj.deferred_field_write(&w, Value::Number(8.0)));
        assert_eq!(obj.map_get(&w), None);
        assert_eq!(obj.get_key(&w).unwrap(), Value::Number(7.0));
    }

    #[test]
    fn shape_backed_own_property_keys_order_without_materializing() {
        let sym1 = PropertyKey::Symbol(well_known("toStringTag"));
        let sym2 = PropertyKey::Symbol(well_known("toPrimitive"));
        let obj = JsObject::ordinary_object_create(None);
        assert!(obj.fresh_data_define(&PropertyKey::from_utf8("10"), Value::Number(10.0)));
        assert!(obj.fresh_data_define(&PropertyKey::from_utf8("b"), Value::Number(1.0)));
        assert!(obj.fresh_data_define(&sym1, Value::Number(2.0)));
        assert!(obj.fresh_data_define(&PropertyKey::from_utf8("2"), Value::Number(2.0)));
        assert!(obj.fresh_data_define(&PropertyKey::from_utf8("a"), Value::Number(3.0)));
        assert!(obj.fresh_data_define(&sym2, Value::Number(4.0)));
        assert!(obj.props_deferred.get());
        assert!(obj.property_vector_is_empty());
        assert_eq!(
            obj.own_property_keys().unwrap(),
            vec![
                PropertyKey::from_utf8("2"),
                PropertyKey::from_utf8("10"),
                PropertyKey::from_utf8("b"),
                PropertyKey::from_utf8("a"),
                sym1.clone(),
                sym2.clone(),
            ]
        );
        assert!(obj.props_deferred.get());
        assert!(obj.property_vector_is_empty());
    }

    #[test]
    fn shape_backed_own_string_props_preserves_enumerability_without_materializing() {
        let obj = JsObject::ordinary_object_create(None);
        assert!(obj.fresh_data_define_attrs(
            &PropertyKey::from_utf8("b"),
            Value::Number(1.0),
            true,
            false,
            true,
        ));
        assert!(obj.fresh_data_define_attrs(
            &PropertyKey::from_utf8("10"),
            Value::Number(2.0),
            true,
            true,
            true,
        ));
        assert!(obj.fresh_data_define_attrs(
            &PropertyKey::from_utf8("a"),
            Value::Number(3.0),
            true,
            true,
            true,
        ));
        assert!(obj.fresh_data_define_attrs(
            &PropertyKey::from_utf8("2"),
            Value::Number(4.0),
            true,
            false,
            true,
        ));
        let sym = PropertyKey::Symbol(well_known("toPrimitive"));
        assert!(obj.fresh_data_define_attrs(&sym, Value::Number(5.0), true, true, true));
        assert!(obj.props_deferred.get());
        assert!(obj.property_vector_is_empty());
        assert_eq!(
            obj.own_string_props().unwrap(),
            vec![
                (PropertyKey::from_utf8("2"), false),
                (PropertyKey::from_utf8("10"), true),
                (PropertyKey::from_utf8("b"), false),
                (PropertyKey::from_utf8("a"), true),
            ]
        );
        assert!(obj.props_deferred.get());
        assert!(obj.property_vector_is_empty());
    }

    #[test]
    fn shape_backed_enumeration_skips_presize_holes_without_materializing() {
        let mut map = canonical_empty_map(None);
        for name in ["a", "b", "c"] {
            map = map
                .get_or_create_child(
                    PropertyKey::from_utf8(name),
                    MapAttrs::new(true, true, true),
                )
                .unwrap();
        }
        let obj = JsObject::ordinary_object_create_with_map(None, map);
        obj.enter_vector_free();
        assert!(obj.props_deferred.get());
        assert!(obj.property_vector_is_empty());
        // All three presize slots are holes: absent and not enumerated.
        assert!(obj.own_property_keys().unwrap().is_empty());
        assert!(obj.own_string_props().unwrap().is_empty());
        assert!(obj.props_deferred.get());
        assert!(obj.property_vector_is_empty());
        // Write the middle key: only it is present in the enumeration.
        assert!(obj.fresh_data_define(&PropertyKey::from_utf8("b"), Value::Number(2.0)));
        assert_eq!(
            obj.own_property_keys().unwrap(),
            vec![PropertyKey::from_utf8("b")]
        );
        assert_eq!(
            obj.own_string_props().unwrap(),
            vec![(PropertyKey::from_utf8("b"), true)]
        );
        assert!(obj.props_deferred.get());
        assert!(obj.property_vector_is_empty());
    }

    #[test]
    fn shape_backed_accessor_enumeration_reads_shape_without_materializing() {
        let obj = JsObject::ordinary_object_create(None);
        let getter = builtin("get e", |_, _| Ok(Value::Number(1.0)));
        let setter = builtin("set s", |_, _| Ok(Value::Undefined));
        let e = PropertyKey::from_utf8("e");
        let s = PropertyKey::from_utf8("s");
        assert!(obj.fresh_data_define(&PropertyKey::from_utf8("d"), Value::Number(2.0)));
        assert!(
            obj.define_property_key(
                &e,
                &PropertyDescriptor {
                    value: None,
                    writable: None,
                    get: Some(getter),
                    set: None,
                    enumerable: Some(true),
                    configurable: Some(true),
                }
            )
            .unwrap()
        );
        assert!(
            obj.define_property_key(
                &s,
                &PropertyDescriptor {
                    value: None,
                    writable: None,
                    get: None,
                    set: Some(setter),
                    enumerable: Some(false),
                    configurable: Some(true),
                }
            )
            .unwrap()
        );
        assert!(obj.props_deferred.get());
        assert!(obj.property_vector_is_empty());
        assert_eq!(
            obj.own_property_keys().unwrap(),
            vec![PropertyKey::from_utf8("d"), e.clone(), s.clone()]
        );
        assert_eq!(
            obj.own_string_props().unwrap(),
            vec![
                (PropertyKey::from_utf8("d"), true),
                (e.clone(), true),
                (s.clone(), false),
            ]
        );
        assert!(obj.props_deferred.get());
        assert!(obj.property_vector_is_empty());
        let own_e = obj.get_own_property_key(&e).unwrap().unwrap();
        assert!(own_e.is_accessor());
        assert_eq!(own_e.getter(), Some(getter));
        assert_eq!(own_e.setter(), None);
        let own_s = obj.get_own_property_key(&s).unwrap().unwrap();
        assert!(own_s.is_accessor());
        assert_eq!(own_s.getter(), None);
        assert_eq!(own_s.setter(), Some(setter));
        assert!(!own_s.enumerable);
    }

    #[test]
    fn shape_backed_enumeration_spans_value_slots_without_materializing() {
        let obj = JsObject::ordinary_object_create(None);
        let count = INLINE_FIELDS + 3;
        for i in 0..count {
            let name = format!("k{i}");
            assert!(obj.fresh_data_define(&PropertyKey::from_utf8(&name), Value::Number(i as f64)));
        }
        assert!(obj.props_deferred.get());
        assert!(obj.property_vector_is_empty());
        assert!(obj.slot_values.get().is_some(), "spilled slots");
        let expected: Vec<PropertyKey> = (0..count)
            .map(|i| PropertyKey::from_utf8(&format!("k{i}")))
            .collect();
        assert_eq!(obj.own_property_keys().unwrap(), expected);
        let expected_props: Vec<(PropertyKey, bool)> = (0..count)
            .map(|i| (PropertyKey::from_utf8(&format!("k{i}")), true))
            .collect();
        assert_eq!(obj.own_string_props().unwrap(), expected_props);
        assert!(obj.props_deferred.get());
        assert!(obj.property_vector_is_empty());
        // Every spilled key remains readable from the shape.
        for i in 0..count {
            let key = PropertyKey::from_utf8(&format!("k{i}"));
            assert_eq!(obj.get_key(&key).unwrap(), Value::Number(i as f64));
        }
        assert!(obj.props_deferred.get());
    }

    #[test]
    fn shape_backed_enumeration_keeps_fields_writable() {
        let obj = JsObject::ordinary_object_create(None);
        let a = PropertyKey::from_utf8("a");
        let b = PropertyKey::from_utf8("b");
        assert!(obj.fresh_data_define(&a, Value::Number(1.0)));
        assert!(obj.fresh_data_define(&b, Value::Number(2.0)));
        assert_eq!(obj.own_property_keys().unwrap(), vec![a.clone(), b.clone()]);
        assert!(obj.props_deferred.get());
        assert!(obj.property_vector_is_empty());
        assert!(obj.map_set(&a, Value::Number(11.0)));
        assert_eq!(obj.map_get(&a), Some(Value::Number(11.0)));
        assert_eq!(obj.get_key(&a).unwrap(), Value::Number(11.0));
        assert!(obj.set_key(&b, Value::Number(22.0), false).unwrap());
        assert_eq!(obj.map_get(&b), Some(Value::Number(22.0)));
        assert_eq!(obj.get_key(&b).unwrap(), Value::Number(22.0));
        assert!(obj.props_deferred.get());
        assert!(obj.property_vector_is_empty());
    }

    #[test]
    fn map_store_field_pins_mapped_inline_properties() {
        let obj = JsObject::ordinary_object_create(None);
        // INLINE_FIELDS + 1 fresh w/e/c defines transition the map: every
        // key below the cap is an in-object field at its descriptor ordinal,
        // and the key AT the cap is vector-pinned at the same ordinal.
        let count = INLINE_FIELDS + 1;
        for i in 0..count {
            let name = format!("k{i}");
            assert!(obj.fresh_data_define(&PropertyKey::from_utf8(&name), Value::Number(i as f64)));
        }
        for i in 0..count {
            let prop_key = PropertyKey::from_utf8(&format!("k{i}"));
            let (map_id, field) = obj.map_store_field(&prop_key).expect("mapped key");
            assert_eq!(field, i, "k{i} offset");
            assert!(map_id > 0);
            assert_eq!(
                obj.map_get(&prop_key),
                Some(Value::Number(i as f64)),
                "k{i} map read"
            );
            assert_eq!(
                obj.get(&JsString::from_utf8(&format!("k{i}"))).unwrap(),
                Value::Number(i as f64),
                "k{i} vector read"
            );
        }
        // The key at the cap is vector-addressed: its property-vector slot
        // equals the descriptor ordinal.
        let overflow = PropertyKey::from_utf8(&format!("k{INLINE_FIELDS}"));
        let (map_id, field) = obj.map_store_field(&overflow).expect("mapped key");
        assert_eq!(field, INLINE_FIELDS);
        assert!(map_id > 0);
        assert_eq!(obj.property_slot(&overflow), Some(INLINE_FIELDS));
    }

    #[test]
    fn map_describes_keys_past_inline_capacity_at_vector_slots() {
        // Six default defines: the map describes every key, and each key
        // with a descriptor at or above INLINE_FIELDS sits at the vector
        // position equal to its descriptor ordinal — the map genuinely pins
        // the per-object storage address, so two objects sharing the shape
        // never cross their values.
        let obj_a = JsObject::ordinary_object_create(None);
        let obj_b = JsObject::ordinary_object_create(None);
        let names: Vec<String> = (0..INLINE_FIELDS + 3).map(|i| format!("k{i}")).collect();
        for (i, name) in names.iter().enumerate() {
            assert!(
                obj_a.fresh_data_define(&PropertyKey::from_utf8(name), Value::Number(i as f64))
            );
            assert!(
                obj_b.fresh_data_define(&PropertyKey::from_utf8(name), Value::Number(i as f64))
            );
        }
        // The two objects share one map (same transition chain), so their
        // maps' ids match — and each mapped key's descriptor offset equals
        // its property-vector slot on both.
        let map_id_a = obj_a.map.get().map(|m| m.id()).unwrap();
        let map_id_b = obj_b.map.get().map(|m| m.id()).unwrap();
        assert_eq!(map_id_a, map_id_b);
        let late = PropertyKey::from_utf8(&format!("k{}", INLINE_FIELDS + 1));
        let (late_map_id, late_field) = obj_a.map_store_field(&late).unwrap();
        for (i, name) in names.iter().enumerate() {
            let prop_key = PropertyKey::from_utf8(name);
            let (map_id, field) = obj_a.map_store_field(&prop_key).expect("mapped key");
            assert_eq!(map_id, map_id_a);
            assert_eq!(field, i, "{name} descriptor offset");
            assert_eq!(
                obj_a.map_get(&prop_key),
                Some(Value::Number(i as f64)),
                "{name} map read"
            );
            assert_eq!(
                obj_b.map_get(&prop_key),
                Some(Value::Number(i as f64)),
                "{name} sibling map read"
            );
        }
        // Converting obj_a to dictionary mode preserves the vector order at
        // the descriptor offsets and drops the map; the sibling keeps its
        // shape-backed storage.
        for (i, name) in names.iter().enumerate() {
            let prop_key = PropertyKey::from_utf8(name);
            assert_eq!(obj_a.property_slot(&prop_key), Some(i));
        }
        assert!(obj_a.map.get().is_none());
        assert!(!obj_a.props_deferred.get());
        assert!(obj_a.slot_values.get().is_none());
        assert!(obj_b.map.get().is_some());
        assert!(obj_b.props_deferred.get());
        // A stale pinned write on the dictionary object lands in the
        // authoritative vector slot; the sibling on the same shape is
        // untouched.
        let slot = obj_a.property_slot(&late).unwrap();
        assert_eq!(slot, INLINE_FIELDS + 1);
        assert!(obj_a.write_data_property_slot(
            &late,
            slot,
            Value::Number(100.0),
            Some((late_map_id, late_field))
        ));
        assert_eq!(obj_a.get_key(&late).unwrap(), Value::Number(100.0));
        assert_eq!(
            obj_b.get_key(&late).unwrap(),
            Value::Number((INLINE_FIELDS + 1) as f64)
        );
        assert_eq!(
            obj_b.map_get(&late),
            Some(Value::Number((INLINE_FIELDS + 1) as f64))
        );
    }

    #[test]
    fn define_property_converts_then_fresh_defines_append_vector_only() {
        // An attribute-changing define on a shape-backed object converts it to
        // dictionary mode; subsequent fresh defines append to the authoritative
        // vector and never re-attach a map.
        let obj = JsObject::ordinary_object_create(None);
        assert!(obj.fresh_data_define(&PropertyKey::from_utf8("a"), Value::Number(1.0)));
        assert!(obj.props_deferred.get());
        // Attribute change on an existing key forces the dictionary
        // conversion (a fresh key with non-default attrs would stay mapped).
        obj.define_property(
            &key("a"),
            &descriptor(Some(Value::Number(1.0)), Some(false), None, None),
        )
        .unwrap();
        assert!(obj.map.get().is_none());
        assert!(!obj.props_deferred.get());
        assert!(obj.slot_values.get().is_none());
        assert_eq!(obj.map_store_field(&PropertyKey::from_utf8("a")), None);
        // A default define appends to the dictionary vector.
        assert!(obj.fresh_data_define(&PropertyKey::from_utf8("c"), Value::Number(3.0)));
        assert!(obj.map.get().is_none());
        assert!(!obj.props_deferred.get());
        assert_eq!(obj.map_store_field(&PropertyKey::from_utf8("c")), None);
        let entries: Vec<PropertyKey> = obj
            .with_property_vector(|props| props.iter().map(|(stored, _)| stored.clone()).collect());
        assert_eq!(
            entries,
            vec![PropertyKey::from_utf8("a"), PropertyKey::from_utf8("c")]
        );
        assert_eq!(obj.get(&key("a")).unwrap(), Value::Number(1.0));
        assert_eq!(obj.get(&key("c")).unwrap(), Value::Number(3.0));
        let a = obj.get_own_property(&key("a")).unwrap().unwrap();
        assert_eq!(a.writable(), Some(false));
        assert!(a.enumerable && a.configurable);
        // In-place writes still land on both.
        assert!(
            obj.set_key(&PropertyKey::from_utf8("c"), Value::Number(30.0), false)
                .unwrap()
        );
        assert_eq!(obj.get(&key("c")).unwrap(), Value::Number(30.0));
    }

    #[test]
    fn pinned_field_write_updates_shape_or_dictionary_storage() {
        let obj = JsObject::ordinary_object_create(None);
        for name in ["a", "b", "c", "d"] {
            assert!(obj.fresh_data_define(&PropertyKey::from_utf8(name), Value::Number(0.0)));
        }
        let key = PropertyKey::from_utf8("d");
        let (map_id, field) = obj.map_store_field(&key).unwrap();
        // Shape-backed: the warm-store path takes the deferred field arm,
        // writing the field without materializing the vector.
        assert!(obj.write_data_property_slot(&key, 0, Value::Number(5.0), Some((map_id, field))));
        assert!(obj.props_deferred.get());
        assert!(obj.property_vector_is_empty());
        assert_eq!(obj.map_get(&key), Some(Value::Number(5.0)));
        assert_eq!(obj.get_key(&key).unwrap(), Value::Number(5.0));
        assert_eq!(obj.map_store_field(&key), Some((map_id, field)));
        // Resolving a vector slot converts to dictionary mode; the pinned
        // write then lands in the authoritative vector (the stale map id
        // falls back to the no-op map_set after the vector write).
        let slot = obj.property_slot(&key).unwrap();
        assert_eq!(slot, 3);
        assert!(obj.map.get().is_none());
        assert!(!obj.props_deferred.get());
        assert!(obj.slot_values.get().is_none());
        assert!(obj.write_data_property_slot(
            &key,
            slot,
            Value::Number(9.0),
            Some((map_id, field))
        ));
        assert_eq!(obj.get_key(&key).unwrap(), Value::Number(9.0));
        assert_eq!(obj.map_get(&key), None);
        assert_eq!(obj.map_store_field(&key), None);
    }

    #[test]
    fn pinned_field_write_falls_back_on_map_change() {
        let obj = JsObject::ordinary_object_create(None);
        assert!(obj.fresh_data_define(&PropertyKey::from_utf8("a"), Value::Number(1.0)));
        assert!(obj.fresh_data_define(&PropertyKey::from_utf8("b"), Value::Number(2.0)));
        let prop_key = PropertyKey::from_utf8("b");
        let (map_id, field) = obj.map_store_field(&prop_key).unwrap();
        // A delete of a mapped key drops the object to dictionary mode (the
        // runtime would also have bumped the generation, so the pinned cell
        // would miss; here we force the stale-pin path directly).
        assert!(obj.delete(&key("a")).unwrap());
        assert_eq!(obj.map_store_field(&prop_key), None);
        let slot = obj.property_slot(&prop_key).unwrap();
        // The stale pinned field (old map id) falls back to the descriptor
        // scan — the vector write still lands and no stale field is served.
        assert!(obj.write_data_property_slot(
            &prop_key,
            slot,
            Value::Number(7.0),
            Some((map_id, field))
        ));
        assert_eq!(obj.map_get(&prop_key), None);
        assert_eq!(obj.get_key(&prop_key).unwrap(), Value::Number(7.0));
    }

    #[test]
    fn pinned_field_write_rejects_stale_slot() {
        let obj = JsObject::ordinary_object_create(None);
        assert!(obj.fresh_data_define(&PropertyKey::from_utf8("a"), Value::Number(1.0)));
        assert!(obj.fresh_data_define(&PropertyKey::from_utf8("b"), Value::Number(2.0)));
        let prop_key = PropertyKey::from_utf8("a");
        let (map_id, field) = obj.map_store_field(&prop_key).unwrap();
        // A wrong slot (what a stale cell after a delete would hold) is
        // rejected by the stored-key re-check: no write, no field change.
        let wrong_slot = obj.property_slot(&PropertyKey::from_utf8("b")).unwrap();
        assert!(obj.map.get().is_none());
        assert!(!obj.write_data_property_slot(
            &prop_key,
            wrong_slot,
            Value::Number(3.0),
            Some((map_id, field))
        ));
        assert_eq!(obj.get_key(&prop_key).unwrap(), Value::Number(1.0));
        assert_eq!(obj.map_get(&prop_key), None);
    }

    #[test]
    fn full_define_path_keeps_explicit_attributes_shape_backed() {
        let obj = JsObject::ordinary_object_create(None);
        // A full w/e/c data descriptor through the define path transitions
        // the map and writes the slot, staying shape-backed.
        obj.define_property(
            &key("x"),
            &descriptor(Some(Value::Number(1.0)), Some(true), Some(true), Some(true)),
        )
        .unwrap();
        assert!(obj.map.get().is_some());
        assert!(obj.props_deferred.get());
        assert!(obj.property_vector_is_empty());
        let x_key = PropertyKey::from_utf8("x");
        let map = obj.map.get().unwrap();
        assert_eq!(map.attrs_at(0), Some(MapAttrs::new(true, true, true)));
        assert_eq!(obj.map_get(&x_key), Some(Value::Number(1.0)));
        assert_eq!(obj.get(&key("x")).unwrap(), Value::Number(1.0));
        let x = obj.get_own_property(&key("x")).unwrap().unwrap();
        assert_eq!(x.value(), Some(Value::Number(1.0)));
        assert_eq!(x.writable(), Some(true));
        assert!(x.enumerable && x.configurable);
        // A default-attribute define (all false) also stays shape-backed on a
        // forked map describing its own attributes.
        obj.define_property(
            &key("y"),
            &descriptor(Some(Value::Number(2.0)), None, None, None),
        )
        .unwrap();
        assert!(obj.map.get().is_some());
        assert!(obj.props_deferred.get());
        assert!(obj.property_vector_is_empty());
        let y_key = PropertyKey::from_utf8("y");
        assert_eq!(obj.map_get(&y_key), Some(Value::Number(2.0)));
        assert_eq!(obj.get(&key("y")).unwrap(), Value::Number(2.0));
        let y = obj.get_own_property(&key("y")).unwrap().unwrap();
        assert_eq!(y.writable(), Some(false));
        assert!(!y.enumerable && !y.configurable);
        let map = obj.map.get().unwrap();
        assert_eq!(
            map.descriptor_at(1),
            Some((y_key, 1, MapAttrs::new(false, false, false)))
        );
    }

    #[test]
    fn accessor_conversion_drops_to_dictionary() {
        let obj = JsObject::ordinary_object_create(None);
        assert!(obj.fresh_data_define(&PropertyKey::from_utf8("x"), Value::Number(1.0)));
        let getter = builtin("get", |_, _| Ok(Value::Number(42.0)));
        obj.define_property(
            &key("x"),
            &PropertyDescriptor {
                get: Some(getter),
                set: None,
                value: None,
                writable: None,
                enumerable: Some(true),
                configurable: Some(true),
            },
        )
        .unwrap();
        // The map's data descriptor is stale after the conversion: the
        // object dropped to dictionary mode and the accessor serves the read.
        assert_eq!(obj.map_get(&PropertyKey::from_utf8("x")), None);
        assert_eq!(obj.get(&key("x")).unwrap(), Value::Number(42.0));
    }

    #[test]
    fn define_property_on_a_mapped_key_converts_to_dictionary() {
        // A same-attribute value redefine on a shape-backed key stays mapped;
        // an attribute change converts the object to dictionary mode while a
        // same-shape sibling keeps the map.
        let a = JsObject::ordinary_object_create(None);
        let b = JsObject::ordinary_object_create(None);
        for obj in [&a, &b] {
            assert!(obj.fresh_data_define(&PropertyKey::from_utf8("x"), Value::Number(1.0)));
            assert!(obj.fresh_data_define(&PropertyKey::from_utf8("y"), Value::Number(2.0)));
        }
        let shared = a.map.get().unwrap().id();
        assert_eq!(b.map.get().unwrap().id(), shared);
        // A value-only redefine stays shape-backed and updates the slot.
        a.define_property(
            &key("x"),
            &descriptor(Some(Value::Number(3.0)), None, None, None),
        )
        .unwrap();
        assert_eq!(a.map.get().unwrap().id(), shared);
        assert!(a.props_deferred.get());
        assert!(a.slot_values.get().is_none());
        assert!(a.property_vector_is_empty());
        assert_eq!(a.get(&key("x")).unwrap(), Value::Number(3.0));
        let x = a.get_own_property(&key("x")).unwrap().unwrap();
        assert_eq!(x.writable(), Some(true));
        assert!(x.enumerable && x.configurable);
        // writable:false drifts the attrs, converting to dictionary mode.
        a.define_property(
            &key("x"),
            &descriptor(
                Some(Value::Number(3.0)),
                Some(false),
                Some(true),
                Some(true),
            ),
        )
        .unwrap();
        assert!(a.map.get().is_none());
        assert!(!a.props_deferred.get());
        assert!(a.slot_values.get().is_none());
        assert_eq!(a.get(&key("x")).unwrap(), Value::Number(3.0));
        let x = a.get_own_property(&key("x")).unwrap().unwrap();
        assert_eq!(x.writable(), Some(false));
        // The sibling still shares the original map with its shape-pinned
        // reads.
        assert_eq!(b.map.get().unwrap().id(), shared);
        assert!(b.props_deferred.get());
        assert_eq!(
            b.map_get(&PropertyKey::from_utf8("x")),
            Some(Value::Number(1.0))
        );
        // A later value-only redefine on the dictionary object stays
        // dictionary and applies.
        a.define_property(
            &key("x"),
            &descriptor(Some(Value::Number(4.0)), None, None, None),
        )
        .unwrap();
        assert!(a.map.get().is_none());
        assert_eq!(a.get(&key("x")).unwrap(), Value::Number(4.0));
    }

    #[test]
    fn defines_past_inline_capacity_keep_transitioning() {
        let obj = JsObject::ordinary_object_create(None);
        for i in 0..INLINE_FIELDS + 3 {
            let name = format!("k{i}");
            assert!(obj.fresh_data_define(&PropertyKey::from_utf8(&name), Value::Number(i as f64)));
        }
        // Every key is mapped now (there is no descriptor cap), including
        // the ones at or past the in-object capacity.
        let map = obj.map.get().unwrap();
        assert_eq!(map.descriptor_count(), INLINE_FIELDS + 3);
        for i in 0..INLINE_FIELDS + 3 {
            let name = format!("k{i}");
            assert_eq!(
                obj.map_get(&PropertyKey::from_utf8(&name)),
                Some(Value::Number(i as f64)),
                "map read of k{i}"
            );
            assert_eq!(
                obj.get(&JsString::from_utf8(&name)).unwrap(),
                Value::Number(i as f64),
                "vector read of k{i}"
            );
        }
    }

    #[test]
    fn delete_of_past_capacity_mapped_key_drops_to_dictionary() {
        // A mapped key past the in-object capacity is vector-addressed; its
        // delete must drop the map exactly like a delete of an in-object
        // mapped key (the vector shift would otherwise desync the ordinals).
        let obj = JsObject::ordinary_object_create(None);
        for i in 0..INLINE_FIELDS + 2 {
            let name = format!("k{i}");
            assert!(obj.fresh_data_define(&PropertyKey::from_utf8(&name), Value::Number(i as f64)));
        }
        let late = PropertyKey::from_utf8(&format!("k{}", INLINE_FIELDS + 1));
        assert!(obj.map_store_field(&late).is_some());
        assert!(obj.delete_key(&late).unwrap());
        // Dictionary mode: no mapped key survives, the property is gone,
        // and re-defining appends a fresh vector-only property.
        assert!(obj.map.get().is_none());
        assert_eq!(obj.get_key(&late).unwrap(), Value::Undefined);
        assert!(obj.fresh_data_define(&late, Value::Number(9.0)));
        assert_eq!(obj.get_key(&late).unwrap(), Value::Number(9.0));
        // The earlier keys still read back.
        assert_eq!(
            obj.get_key(&PropertyKey::from_utf8("k0")).unwrap(),
            Value::Number(0.0)
        );
    }

    #[test]
    fn unset_field_reads_as_absent() {
        // A boilerplate pre-sized object: the map describes the field but
        // the body never wrote it — the map read must report absent (so the
        // caller falls through to the property vector / prototype chain),
        // not undefined.
        let mut map = Map::new_empty(None);
        let child = map
            .get_or_create_child(PropertyKey::from_utf8("x"), MapAttrs::new(true, true, true))
            .unwrap();
        let obj = JsObject::ordinary_object_create_with_map(None, child);
        assert_eq!(obj.map_get(&PropertyKey::from_utf8("x")), None);
        // Once the body writes the field it reads through the map.
        assert!(obj.map_set(&PropertyKey::from_utf8("x"), Value::Number(1.0)));
        assert_eq!(
            obj.map_get(&PropertyKey::from_utf8("x")),
            Some(Value::Number(1.0))
        );
    }

    #[test]
    fn fresh_define_in_place_on_pre_sized_field() {
        // A boilerplate object's store writes the pre-sized field in place
        // (no transition) and still pushes the own property.
        let mut map = Map::new_empty(None);
        let child = map
            .get_or_create_child(PropertyKey::from_utf8("x"), MapAttrs::new(true, true, true))
            .unwrap();
        let obj = JsObject::ordinary_object_create_with_map(None, child);
        assert!(obj.fresh_data_define(&PropertyKey::from_utf8("x"), Value::Number(7.0)));
        assert_eq!(
            obj.map_get(&PropertyKey::from_utf8("x")),
            Some(Value::Number(7.0))
        );
        assert_eq!(obj.get(&key("x")).unwrap(), Value::Number(7.0));
        // The shape is unchanged (no transition): the map still describes
        // exactly one key at offset 0.
        let map = obj.map.get().unwrap();
        assert_eq!(map.field_offset(&PropertyKey::from_utf8("x")), Some(0));
        assert_eq!(map.descriptor_count(), 1);
    }

    #[test]
    fn dictionary_object_keeps_working_after_shape_divergence() {
        let obj = JsObject::ordinary_object_create(None);
        // x and y transition the map (data properties); converting y to an
        // accessor drops it to dictionary mode. Everything stays consistent
        // afterwards.
        assert!(obj.fresh_data_define(&PropertyKey::from_utf8("x"), Value::Number(1.0)));
        assert!(obj.fresh_data_define(&PropertyKey::from_utf8("y"), Value::Number(2.0)));
        let getter = builtin("get", |_, _| Ok(Value::Number(9.0)));
        obj.define_property(
            &key("y"),
            &PropertyDescriptor {
                get: Some(getter),
                set: None,
                value: None,
                writable: None,
                enumerable: Some(true),
                configurable: Some(true),
            },
        )
        .unwrap();
        assert_eq!(obj.map_get(&PropertyKey::from_utf8("x")), None);
        assert_eq!(obj.get(&key("x")).unwrap(), Value::Number(1.0));
        assert_eq!(obj.get(&key("y")).unwrap(), Value::Number(9.0));
        // A subsequent fresh define stays dictionary-only (no map to
        // transition), but the property is served correctly.
        assert!(obj.fresh_data_define(&PropertyKey::from_utf8("z"), Value::Number(3.0)));
        assert_eq!(obj.map_get(&PropertyKey::from_utf8("z")), None);
        assert_eq!(obj.get(&key("z")).unwrap(), Value::Number(3.0));
    }

    #[test]
    fn non_extensible_rejects_new_properties() {
        let obj = JsObject::ordinary_object_create(None);
        assert!(obj.prevent_extensions().unwrap());
        assert!(
            !obj.create_data_property(&key("x"), Value::Undefined)
                .unwrap()
        );
        assert!(
            obj.create_data_property_or_throw(&key("x"), Value::Undefined)
                .is_err()
        );
    }

    #[test]
    fn set_prototype_of_blocks_cycles_and_non_extensible_change() {
        let a = JsObject::ordinary_object_create(None);
        let b = JsObject::ordinary_object_create(Some(a));
        // a -> b -> a is a cycle: rejected.
        assert!(!a.set_prototype_of(Some(b)).unwrap());
        assert!(a.set_prototype_of(None).unwrap());
        // Once non-extensible the prototype is fixed.
        assert!(b.set_prototype_of(None).unwrap());
        assert!(b.prevent_extensions().unwrap());
        assert!(!b.set_prototype_of(Some(a)).unwrap());
        // Setting the same prototype is a no-op success.
        assert!(b.set_prototype_of(None).unwrap());
    }

    #[test]
    fn symbol_keyed_properties_are_supported() {
        let obj = JsObject::ordinary_object_create(None);
        let sym = crate::symbol::unscopables();
        let key = PropertyKey::Symbol(sym);
        obj.create_data_property_key(&key, Value::Number(9.0))
            .unwrap();
        assert!(obj.has_own_property_key(&key).unwrap());
        assert_eq!(obj.get_key(&key).unwrap(), Value::Number(9.0));
        assert_eq!(
            obj.get(&JsString::from_utf8("x")).unwrap(),
            Value::Undefined
        );
        let other = Symbol::new(Some(JsString::from_utf8("Symbol.unscopables")));
        assert!(
            !obj.has_own_property_key(&PropertyKey::Symbol(Handle::new(other)))
                .unwrap()
        );
    }

    #[test]
    fn accessor_properties_invoke_getters_and_setters() {
        let storage = std::rc::Rc::new(std::cell::RefCell::new(Value::Number(1.0)));
        let obj = JsObject::ordinary_object_create(None);
        let getter_storage = storage.clone();
        let getter = crate::function::Function::create_builtin(
            Some(key("get x")),
            0,
            Box::new(move |_, _, _| Ok(*getter_storage.borrow())),
            None,
            None,
        )
        .unwrap();
        let setter_storage = storage.clone();
        let setter = crate::function::Function::create_builtin(
            Some(key("set x")),
            1,
            Box::new(move |_, _, args| {
                let value = args.first().cloned().unwrap_or(Value::Undefined);
                *setter_storage.borrow_mut() = value;
                Ok(Value::Undefined)
            }),
            None,
            None,
        )
        .unwrap();
        obj.define_property(
            &key("x"),
            &PropertyDescriptor {
                value: None,
                writable: None,
                get: Some(Value::Function(getter)),
                set: Some(Value::Function(setter)),
                enumerable: Some(true),
                configurable: Some(true),
            },
        )
        .unwrap();
        assert_eq!(obj.get(&key("x")).unwrap(), Value::Number(1.0));
        assert!(obj.set(&key("x"), Value::Number(5.0), false).unwrap());
        assert_eq!(obj.get(&key("x")).unwrap(), Value::Number(5.0));
        assert_eq!(storage.borrow().clone(), Value::Number(5.0));
    }

    #[test]
    fn accessor_halves_canonicalize_absent_to_undefined() {
        // An absent half is stored as `Value::Undefined`, while the public
        // accessors and descriptors still report absence exactly as before.
        let bare = Property::accessor(Some(Value::Undefined), None, true, true);
        assert!(bare.is_accessor());
        assert_eq!(bare.getter(), None);
        assert_eq!(bare.setter(), None);
        let desc = bare.to_descriptor();
        assert_eq!(desc.get, Some(Value::Undefined));
        assert_eq!(desc.set, Some(Value::Undefined));

        let getter = builtin("get x", |_, _| Ok(Value::Number(1.0)));
        let one_sided = Property::accessor(Some(getter), Some(Value::Undefined), true, true);
        assert_eq!(one_sided.getter(), Some(getter));
        assert_eq!(one_sided.setter(), None);
        let round_trip = Property::from_descriptor(&one_sided.to_descriptor()).unwrap();
        assert_eq!(round_trip, one_sided);

        // A define that supplies `get: undefined` clears the stored getter and
        // leaves the setter-side presence semantics unchanged.
        let obj = JsObject::ordinary_object_create(None);
        let setter = builtin("set x", |_, _| Ok(Value::Undefined));
        obj.define_property(
            &key("x"),
            &PropertyDescriptor {
                value: None,
                writable: None,
                get: Some(getter),
                set: Some(setter),
                enumerable: Some(true),
                configurable: Some(true),
            },
        )
        .unwrap();
        obj.define_property(
            &key("x"),
            &PropertyDescriptor {
                value: None,
                writable: None,
                get: Some(Value::Undefined),
                set: None,
                enumerable: None,
                configurable: None,
            },
        )
        .unwrap();
        let stored = obj.get_own_property(&key("x")).unwrap().unwrap();
        assert_eq!(stored.getter(), None);
        assert_eq!(stored.setter(), Some(setter));
        assert_eq!(stored.to_descriptor().get, Some(Value::Undefined));
    }

    #[test]
    fn getter_without_setter_rejects_set() {
        let obj = JsObject::ordinary_object_create(None);
        obj.define_property(
            &key("x"),
            &PropertyDescriptor::accessor(
                Some(builtin("get x", |_, _| Ok(Value::Number(3.0)))),
                None,
            ),
        )
        .unwrap();
        assert!(!obj.set(&key("x"), Value::Number(9.0), false).unwrap());
        assert!(obj.set(&key("x"), Value::Number(9.0), true).is_err());
    }

    #[test]
    fn inherited_accessor_uses_receiver() {
        let getter = crate::function::Function::create_builtin(
            Some(key("get r")),
            0,
            Box::new(|_, this, _| {
                // `this` is the real receiver object, not a copy: the getter
                // must see the receiver's own "_data".
                match this.kind() {
                    ValueKind::Object(obj) => obj.get(&key("_data")),
                    _ => Ok(Value::Undefined),
                }
            }),
            None,
            None,
        )
        .unwrap();
        let proto = JsObject::ordinary_object_create(None);
        proto
            .define_property(
                &key("r"),
                &PropertyDescriptor::accessor(Some(Value::Function(getter)), None),
            )
            .unwrap();
        let obj = JsObject::ordinary_object_create(Some(proto));
        obj.create_data_property(&key("_data"), Value::Number(42.0))
            .unwrap();
        // obj.r — the inherited getter sees the receiver's own "_data".
        assert_eq!(obj.get(&key("r")).unwrap(), Value::Number(42.0));
    }

    #[test]
    fn inherited_setter_writes_through_to_receiver() {
        let proto = JsObject::ordinary_object_create(None);
        let setter = crate::function::Function::create_builtin(
            Some(key("set r")),
            1,
            Box::new(|_, this, args| {
                let value = args.first().cloned().unwrap_or(Value::Undefined);
                match this.kind() {
                    ValueKind::Object(obj) => {
                        // Writing a different property proves `this` is the
                        // receiver: the write lands on the receiver.
                        obj.set_key(&PropertyKey::from_utf8("_store"), value, true)?;
                        Ok(Value::Undefined)
                    }
                    _ => Ok(Value::Undefined),
                }
            }),
            None,
            None,
        )
        .unwrap();
        proto
            .define_property(
                &key("r"),
                &PropertyDescriptor::accessor(None, Some(Value::Function(setter))),
            )
            .unwrap();
        let obj = JsObject::ordinary_object_create(Some(proto));
        // Setting through the prototype invokes the setter with the receiver.
        assert!(obj.set(&key("r"), Value::Number(7.0), false).unwrap());
        assert_eq!(obj.get(&key("_store")).unwrap(), Value::Number(7.0));
    }

    #[test]
    fn define_rejects_incompatible_descriptors_on_non_configurable() {
        let obj = JsObject::ordinary_object_create(None);
        obj.define_property(&key("x"), &PropertyDescriptor::none(Value::Number(1.0)))
            .unwrap();
        assert!(
            !obj.define_property(&key("x"), &PropertyDescriptor::data(Value::Number(2.0)))
                .unwrap()
        );
        assert_eq!(obj.get(&key("x")).unwrap(), Value::Number(1.0));
        // Same value with a generic descriptor is allowed.
        assert!(
            obj.define_property(&key("x"), &descriptor(None, None, None, Some(false)))
                .unwrap()
        );
        // Non-configurable data -> accessor conversion fails.
        let accessor = PropertyDescriptor::accessor(Some(Value::Undefined), Some(Value::Undefined));
        assert!(!obj.define_property(&key("x"), &accessor).unwrap());
    }

    #[test]
    fn data_to_accessor_conversion_preserves_attributes() {
        let obj = JsObject::ordinary_object_create(None);
        obj.define_property(
            &key("x"),
            &descriptor(Some(Value::Number(1.0)), Some(true), Some(true), Some(true)),
        )
        .unwrap();
        obj.define_property(
            &key("x"),
            &PropertyDescriptor::accessor(Some(builtin("g", |_, _| Ok(Value::Number(2.0)))), None),
        )
        .unwrap();
        let prop = obj.get_own_property(&key("x")).unwrap().unwrap();
        assert!(prop.is_accessor());
        assert!(prop.enumerable);
        assert!(prop.configurable);
        assert_eq!(obj.get(&key("x")).unwrap(), Value::Number(2.0));
    }

    #[test]
    fn accessor_to_data_conversion_preserves_attributes() {
        let obj = JsObject::ordinary_object_create(None);
        obj.define_property(
            &key("x"),
            &PropertyDescriptor::accessor(Some(builtin("g", |_, _| Ok(Value::Undefined))), None),
        )
        .unwrap();
        assert!(
            obj.define_property(
                &key("x"),
                &descriptor(Some(Value::Number(9.0)), Some(true), None, None)
            )
            .unwrap()
        );
        let prop = obj.get_own_property(&key("x")).unwrap().unwrap();
        assert!(prop.is_data());
        assert_eq!(prop.value(), Some(Value::Number(9.0)));
        assert_eq!(prop.writable(), Some(true));
    }

    #[test]
    fn own_property_keys_order_integer_indices_first() {
        let obj = JsObject::ordinary_object_create(None);
        obj.create_data_property(&key("b"), Value::Undefined)
            .unwrap();
        obj.create_data_property(&key("10"), Value::Undefined)
            .unwrap();
        obj.create_data_property(&key("a"), Value::Undefined)
            .unwrap();
        obj.create_data_property(&key("2"), Value::Undefined)
            .unwrap();
        let names: Vec<String> = obj
            .own_property_keys()
            .unwrap()
            .iter()
            .map(|k| k.display_string())
            .collect();
        assert_eq!(names, ["2", "10", "b", "a"]);
    }

    #[test]
    fn array_create_sets_length_and_grows_on_index_define() {
        let array = JsObject::array_create(None, 0.0).unwrap();
        assert_eq!(array.get(&key("length")).unwrap(), Value::Number(0.0));
        array
            .create_data_property(&key("3"), Value::Number(1.0))
            .unwrap();
        assert_eq!(array.get(&key("length")).unwrap(), Value::Number(4.0));
        let length_desc = array.get_own_property(&key("length")).unwrap().unwrap();
        assert!(!length_desc.configurable);
        assert!(!length_desc.enumerable);
        assert_eq!(length_desc.writable(), Some(true));
    }

    #[test]
    fn array_length_truncation_deletes_elements() {
        let array = JsObject::array_create(None, 0.0).unwrap();
        for i in 0..5 {
            array
                .create_data_property(&key(&i.to_string()), Value::Number(i as f64))
                .unwrap();
        }
        assert!(
            array
                .set(&key("length"), Value::Number(3.0), false)
                .unwrap()
        );
        assert_eq!(array.get(&key("length")).unwrap(), Value::Number(3.0));
        assert!(!array.has_own_property(&key("3")).unwrap());
        assert!(!array.has_own_property(&key("4")).unwrap());
        assert_eq!(array.get(&key("2")).unwrap(), Value::Number(2.0));
    }

    #[test]
    fn dense_buffer_hole_semantics_and_length_interplay() {
        // The dense buffer (Item 2 Phase A): appends fill it, updates write
        // in place, holes read undefined and are not own properties, a
        // define at an index past the length grows it, and a length
        // truncation drops the tail.
        let array = JsObject::array_create(None, 0.0).unwrap();
        for i in 0..5u64 {
            assert!(
                array
                    .array_element_write(i, Value::Number(i as f64))
                    .unwrap()
                    .is_some(),
                "a dense append must store the element"
            );
        }
        assert_eq!(array.get(&key("length")).unwrap(), Value::Number(5.0));
        // Update in place.
        assert!(
            array
                .array_element_write(2, Value::Number(99.0))
                .unwrap()
                .is_some()
        );
        assert_eq!(array.get(&key("2")).unwrap(), Value::Number(99.0));
        // A hole and an out-of-range index read undefined, not own props.
        assert_eq!(array.get(&key("5")).unwrap(), Value::Undefined);
        assert!(!array.has_own_property(&key("5")).unwrap());
        // Grow via a define (`a[7] = v` on length 5): length 8, hole at 6.
        array
            .create_data_property(&key("7"), Value::Number(7.0))
            .unwrap();
        assert_eq!(array.get(&key("length")).unwrap(), Value::Number(8.0));
        assert_eq!(array.get(&key("6")).unwrap(), Value::Undefined);
        assert_eq!(array.get(&key("7")).unwrap(), Value::Number(7.0));
        // Truncation drops the tail.
        assert!(
            array
                .set(&key("length"), Value::Number(3.0), false)
                .unwrap()
        );
        assert_eq!(array.get(&key("length")).unwrap(), Value::Number(3.0));
        assert_eq!(array.get(&key("2")).unwrap(), Value::Number(99.0));
        assert_eq!(array.get(&key("7")).unwrap(), Value::Undefined);
        assert!(!array.has_own_property(&key("7")).unwrap());
    }

    #[test]
    fn dense_buffer_delete_is_a_hole_and_keys_omit_holes() {
        let array = JsObject::array_create(None, 0.0).unwrap();
        for i in 0..4u64 {
            array
                .array_element_write(i, Value::Number(i as f64))
                .unwrap();
        }
        array.delete(&key("1")).unwrap();
        assert!(!array.has_own_property(&key("1")).unwrap());
        assert_eq!(array.get(&key("1")).unwrap(), Value::Undefined);
        // [[OwnPropertyKeys]]: present indices ascending, then strings.
        let names: Vec<String> = array
            .own_property_keys()
            .unwrap()
            .iter()
            .map(|k| k.display_string())
            .collect();
        assert_eq!(names, ["0", "2", "3", "length"]);
        assert_eq!(array.get(&key("length")).unwrap(), Value::Number(4.0));
    }

    #[test]
    fn dense_buffer_spills_on_non_canonical_element_define() {
        // A non-writable element define cannot be represented dense: the
        // buffer materializes into properties and the generic path applies
        // the descriptor (the element is then non-writable).
        let array = JsObject::array_create(None, 0.0).unwrap();
        array.array_element_write(0, Value::Number(1.0)).unwrap();
        let desc = PropertyDescriptor {
            value: Some(Value::Number(1.0)),
            writable: Some(false),
            get: None,
            set: None,
            enumerable: Some(true),
            configurable: Some(true),
        };
        assert!(array.define_property(&key("0"), &desc).unwrap());
        assert!(
            !array.set(&key("0"), Value::Number(9.0), false).unwrap(),
            "a non-writable element must reject the in-place write"
        );
        assert_eq!(array.get(&key("0")).unwrap(), Value::Number(1.0));
    }

    #[test]
    fn dense_buffer_value_only_define_stays_dense() {
        // The [[Set]] re-define path (receiver_data_write, spec 10.1.3.3 —
        // every compound assignment whose store lands on the generic member
        // path, e.g. `a[i] -= dt`) writes a value-only descriptor: the
        // attributes are absent because the existing element's canonical
        // w/e/c attributes are preserved. That define must not spill the
        // buffer — on a dense array it is exactly a plain element write.
        let array = JsObject::array_create(None, 0.0).unwrap();
        for i in 0..4u64 {
            array
                .array_element_write(i, Value::Number(i as f64))
                .unwrap();
        }
        let value_only = PropertyDescriptor {
            value: Some(Value::Number(99.0)),
            writable: None,
            get: None,
            set: None,
            enumerable: None,
            configurable: None,
        };
        assert!(array.define_property(&key("2"), &value_only).unwrap());
        assert_eq!(array.get(&key("2")).unwrap(), Value::Number(99.0));
        assert_eq!(array.get(&key("length")).unwrap(), Value::Number(4.0));
        let ObjectKind::Array(slots) = &array.kind else {
            panic!("the array lost its Array kind");
        };
        assert!(
            slots.dense.get(),
            "a value-only define on a dense element must not spill"
        );
        // A value-only define past the end is a *create*, not an element
        // write: spec 6.2.6 CompletePropertyDescriptor completes the absent
        // attributes to false, so the new index is non-w/e/c and the buffer
        // spills.
        let grow = PropertyDescriptor {
            value: Some(Value::Number(55.0)),
            writable: None,
            get: None,
            set: None,
            enumerable: None,
            configurable: None,
        };
        assert!(array.define_property(&key("5"), &grow).unwrap());
        assert_eq!(array.get(&key("length")).unwrap(), Value::Number(6.0));
        assert_eq!(array.get(&key("5")).unwrap(), Value::Number(55.0));
        let prop = array.get_own_property(&key("5")).unwrap().unwrap();
        assert_eq!(prop.writable(), Some(false));
        assert!(!prop.enumerable);
        assert!(!prop.configurable);
        let ObjectKind::Array(slots) = &array.kind else {
            panic!("the array lost its Array kind");
        };
        assert!(
            !slots.dense.get(),
            "a value-only create must spill (its attributes are not w/e/c)"
        );
    }

    #[test]
    fn dense_buffer_value_only_define_on_hole_spills() {
        // A hole is an absent element: the value-only define there completes
        // the attributes to false, so it takes the generic define and spills.
        let array = JsObject::array_create(None, 0.0).unwrap();
        array.array_element_write(0, Value::Number(1.0)).unwrap();
        array.array_element_write(2, Value::Number(3.0)).unwrap();
        let value_only = PropertyDescriptor {
            value: Some(Value::Number(42.0)),
            writable: None,
            get: None,
            set: None,
            enumerable: None,
            configurable: None,
        };
        assert!(array.define_property(&key("1"), &value_only).unwrap());
        assert_eq!(array.get(&key("1")).unwrap(), Value::Number(42.0));
        let prop = array.get_own_property(&key("1")).unwrap().unwrap();
        assert_eq!(prop.writable(), Some(false));
        assert!(!prop.enumerable);
        assert!(!prop.configurable);
    }

    #[test]
    fn dense_buffer_grows_on_out_of_range_write() {
        let array = JsObject::array_create(None, 2.0).unwrap();
        assert_eq!(array.get(&key("length")).unwrap(), Value::Number(2.0));
        assert!(array.set(&key("5"), Value::Number(5.0), false).unwrap());
        assert_eq!(array.get(&key("length")).unwrap(), Value::Number(6.0));
        assert_eq!(array.get(&key("5")).unwrap(), Value::Number(5.0));
        assert_eq!(array.get(&key("3")).unwrap(), Value::Undefined);
    }

    #[test]
    fn dense_buffer_freezing_array_spills() {
        // Object.freeze defines every own property non-writable and
        // non-configurable: the first element define spills, and the array
        // stays frozen after.
        let array = JsObject::array_create(None, 0.0).unwrap();
        for i in 0..3u64 {
            array
                .array_element_write(i, Value::Number(i as f64))
                .unwrap();
        }
        let keys = array.own_property_keys().unwrap();
        for key in keys {
            let desc = PropertyDescriptor {
                value: None,
                writable: Some(false),
                get: None,
                set: None,
                enumerable: None,
                configurable: Some(false),
            };
            array.define_property_key(&key, &desc).unwrap();
        }
        array.prevent_extensions().unwrap();
        assert!(!array.set(&key("1"), Value::Number(9.0), false).unwrap());
        assert_eq!(array.get(&key("1")).unwrap(), Value::Number(1.0));
        assert!(!array.extensible.get());
    }

    #[test]
    fn dense_append_after_length_growth_places_element_at_index() {
        // `a.length = N` grows the length past the (short) dense buffer; the
        // next append at index == length must store the element at its real
        // index (materializing the intervening holes), not at the buffer's
        // end.
        let array = JsObject::array_create(None, 0.0).unwrap();
        assert!(
            array
                .set(&key("length"), Value::Number(10.0), false)
                .unwrap()
        );
        assert_eq!(array.get(&key("length")).unwrap(), Value::Number(10.0));
        assert!(
            array
                .array_element_write(10, Value::Number(7.0))
                .unwrap()
                .is_some()
        );
        assert_eq!(array.get(&key("10")).unwrap(), Value::Number(7.0));
        assert_eq!(array.get(&key("5")).unwrap(), Value::Undefined);
        assert_eq!(array.get(&key("length")).unwrap(), Value::Number(11.0));
    }

    #[test]
    fn dense_cursor_append_leaves_the_length_cell_authoritative() {
        // The append's cursor fast path writes through `elem_ptr`/`elem_len`
        // and leaves the `properties[0]` length mirror stale (the compiled
        // append's contract). The cell is authoritative, so `length`, the
        // own keys, and a subsequent spill must all report the true length,
        // never the stale mirror. A fresh `[]` also crosses the Vec's
        // capacity growth, exercising the fallback branch.
        let array = JsObject::array_create(None, 0.0).unwrap();
        for i in 0..40u64 {
            assert!(
                array
                    .array_element_write(i, Value::Number(i as f64))
                    .unwrap()
                    .is_some(),
                "a dense append must store the element"
            );
        }
        assert_eq!(array.array_length_dense(), Some(40));
        assert_eq!(array.get(&key("length")).unwrap(), Value::Number(40.0));
        let names: Vec<String> = array
            .own_property_keys()
            .unwrap()
            .iter()
            .map(|k| k.display_string())
            .collect();
        assert_eq!(names.len(), 41, "40 indices + length");
        assert_eq!(names[39], "39");
        assert_eq!(names[40], "length");
        // A non-canonical element define spills the buffer, materializing the
        // true length from the cell rather than copying the stale mirror.
        let desc = PropertyDescriptor {
            value: Some(Value::Number(0.0)),
            writable: Some(false),
            get: None,
            set: None,
            enumerable: Some(true),
            configurable: Some(true),
        };
        assert!(array.define_property(&key("0"), &desc).unwrap());
        assert_eq!(array.array_length_dense(), None);
        assert_eq!(array.get(&key("length")).unwrap(), Value::Number(40.0));
        assert_eq!(array.get(&key("39")).unwrap(), Value::Number(39.0));
        assert_eq!(array.get(&key("0")).unwrap(), Value::Number(0.0));
    }

    #[test]
    fn dense_length_reset_frees_elements_and_preserves_them() {
        // The dense truncation fast path: `arr.length = 0` on a fully dense
        // array drops every element (the fixture harness's chunked
        // `buildString` reuses one array this way), and a refill sees a
        // clean array.
        let array = JsObject::array_create(None, 0.0).unwrap();
        for i in 0..30u64 {
            array
                .array_element_write(i, Value::Number(i as f64))
                .unwrap();
        }
        assert_eq!(array.get(&key("length")).unwrap(), Value::Number(30.0));
        assert!(
            array
                .set(&key("length"), Value::Number(0.0), false)
                .unwrap()
        );
        assert_eq!(array.get(&key("length")).unwrap(), Value::Number(0.0));
        assert!(!array.has_own_property(&key("0")).unwrap());
        assert!(!array.has_own_property(&key("29")).unwrap());
        // Refill after the reset.
        for i in 0..5u64 {
            array
                .array_element_write(i, Value::Number(i as f64))
                .unwrap();
        }
        assert_eq!(array.get(&key("length")).unwrap(), Value::Number(5.0));
        assert_eq!(array.get(&key("4")).unwrap(), Value::Number(4.0));
        assert!(!array.has_own_property(&key("5")).unwrap());
    }

    #[test]
    fn array_element_write_chain_walk_skips_clean_prototypes() {
        // The parse-free chain walk: appending to an array whose prototype
        // chain is clean (Array.prototype-like Array + Object.prototype-like
        // Ordinary with own string props, no index props) stores every
        // element, and a chain link WITH an own index property forces the
        // fallback (Ok(None)) so the caller's [[Set]] machinery handles it.
        let object_proto = JsObject::ordinary_object_create(None);
        for i in 0..20u64 {
            object_proto
                .create_data_property(&key(&format!("p{i}")), Value::Number(i as f64))
                .unwrap();
        }
        let array_proto = JsObject::array_create(Some(object_proto), 0.0).unwrap();
        for i in 0..16u64 {
            array_proto
                .create_data_property(&key(&format!("m{i}")), Value::Undefined)
                .unwrap();
        }
        let chained = JsObject::array_create(Some(array_proto), 0.0).unwrap();
        for i in 0..5u64 {
            assert!(
                chained
                    .array_element_write(i, Value::Number(i as f64))
                    .unwrap()
                    .is_some(),
                "a clean chain must accept the dense append"
            );
        }
        assert_eq!(chained.get(&key("length")).unwrap(), Value::Number(5.0));
        assert_eq!(chained.get(&key("4")).unwrap(), Value::Number(4.0));
        // A chain link with an own index property at `index` must fall back.
        array_proto
            .create_data_property(&key("0"), Value::Number(99.0))
            .unwrap();
        let fresh = JsObject::array_create(Some(array_proto), 0.0).unwrap();
        assert_eq!(
            fresh.array_element_write(0, Value::Number(1.0)).unwrap(),
            None,
            "an own index property on a chain link must fall back to [[Set]]"
        );
    }

    #[test]
    fn store_chain_clean_verdict_survives_the_arrays_own_appends() {
        // The verdict cache (Slice 1b): a clean two-link chain (Array-like
        // prototype → Ordinary prototype) records on the first store, and
        // the array's own dense appends — which bump the array's generation
        // — must not invalidate it, or the cache would miss on the exact
        // pattern it exists for.
        let object_proto = JsObject::ordinary_object_create(None);
        object_proto
            .create_data_property(&key("toString"), Value::Undefined)
            .unwrap();
        let array_proto = JsObject::array_create(Some(object_proto), 0.0).unwrap();
        let array = JsObject::array_create(Some(array_proto), 0.0).unwrap();
        assert!(
            array
                .array_element_write(0, Value::Number(1.0))
                .unwrap()
                .is_some(),
            "a clean chain must accept the first append"
        );
        assert!(
            array.store_chain_clean.get() != 0,
            "the clean two-link chain must be cached on the first store"
        );
        for i in 1..5u64 {
            assert!(
                array
                    .array_element_write(i, Value::Number(i as f64))
                    .unwrap()
                    .is_some()
            );
        }
        assert!(
            array.store_chain_clean_hit(),
            "the verdict must survive the array's own appends"
        );
        assert_eq!(array.get(&key("length")).unwrap(), Value::Number(5.0));
    }

    #[test]
    fn store_chain_clean_string_prop_on_chain_revalidates() {
        // A string prop on a chain link bumps its generation: the verdict
        // misses once, the walk re-verifies (string keys are not indices),
        // and the cache is repopulated — stores keep taking the fast path.
        let object_proto = JsObject::ordinary_object_create(None);
        let array_proto = JsObject::array_create(Some(object_proto), 0.0).unwrap();
        let array = JsObject::array_create(Some(array_proto), 0.0).unwrap();
        assert!(
            array
                .array_element_write(0, Value::Number(1.0))
                .unwrap()
                .is_some()
        );
        assert!(array.store_chain_clean.get() != 0);
        array_proto
            .create_data_property(&key("custom"), Value::Undefined)
            .unwrap();
        assert!(
            !array.store_chain_clean_hit(),
            "a chain mutation must invalidate the cached verdict"
        );
        assert!(
            array
                .array_element_write(1, Value::Number(2.0))
                .unwrap()
                .is_some(),
            "a string prop on the chain must not fall the store back"
        );
        assert!(
            array.store_chain_clean.get() != 0,
            "the clean verdict must re-record after the string prop"
        );
        assert!(array.store_chain_clean_hit());
        assert!(
            array
                .array_element_write(2, Value::Number(3.0))
                .unwrap()
                .is_some()
        );
        assert_eq!(array.get(&key("length")).unwrap(), Value::Number(3.0));
    }

    #[test]
    fn store_chain_clean_index_prop_on_chain_link_falls_back() {
        // An own index property on a chain link bumps the link's
        // generation: the verdict misses, and the store at an index the
        // link now owns falls back to [[Set]].
        let object_proto = JsObject::ordinary_object_create(None);
        let array_proto = JsObject::array_create(Some(object_proto), 0.0).unwrap();
        let array = JsObject::array_create(Some(array_proto), 0.0).unwrap();
        assert!(
            array
                .array_element_write(0, Value::Number(1.0))
                .unwrap()
                .is_some()
        );
        assert!(array.store_chain_clean.get() != 0);
        array_proto
            .create_data_property(&key("0"), Value::Number(99.0))
            .unwrap();
        assert!(!array.store_chain_clean_hit());
        // Index 1 is past the polluted link's length (1), so the Array
        // shortcut keeps the walk clean — the store succeeds, but the
        // stale verdict can never hit again (the link's generation moved)
        // and the walk re-runs (and declines to re-record) on every store.
        assert!(
            array
                .array_element_write(1, Value::Number(2.0))
                .unwrap()
                .is_some()
        );
        assert!(
            !array.store_chain_clean_hit(),
            "the stale verdict must never hit while the chain holds an index-keyed prop"
        );
        // A fresh array appending at the polluted index falls back.
        let fresh = JsObject::array_create(Some(array_proto), 0.0).unwrap();
        assert_eq!(
            fresh.array_element_write(0, Value::Number(1.0)).unwrap(),
            None,
            "an own index property on a chain link at the store index must fall back"
        );
    }

    #[test]
    fn store_chain_clean_index_keyed_prop_elsewhere_on_chain_disables_verdict() {
        // The soundness gate: an index-keyed own prop on the Ordinary link
        // at an index OTHER than the one walked must disable the verdict —
        // a record at index 0 would otherwise wrongly cover the polluted
        // index 5 on a later store (skipping the walk that must see it).
        let object_proto = JsObject::ordinary_object_create(None);
        object_proto
            .create_data_property(&key("5"), Value::Number(99.0))
            .unwrap();
        let array_proto = JsObject::array_create(Some(object_proto), 0.0).unwrap();
        let array = JsObject::array_create(Some(array_proto), 0.0).unwrap();
        for i in 0..5u64 {
            assert!(
                array
                    .array_element_write(i, Value::Number(i as f64))
                    .unwrap()
                    .is_some()
            );
        }
        assert_eq!(array.get(&key("length")).unwrap(), Value::Number(5.0));
        assert!(
            array.store_chain_clean.get() == 0,
            "an index-keyed prop anywhere on the chain must disable the verdict"
        );
        assert_eq!(
            array.array_element_write(5, Value::Number(1.0)).unwrap(),
            None,
            "a chain link's own index property at the store index must fall back"
        );
    }

    #[test]
    fn store_chain_clean_longer_chain_and_exotic_link_never_cache() {
        // A three-link chain is walked per store (the fixed-size verdict
        // covers exactly two links); an exotic link (a String exotic here)
        // falls back and never caches.
        let object_proto = JsObject::ordinary_object_create(None);
        let mid2 = JsObject::ordinary_object_create(Some(object_proto));
        let mid1 = JsObject::ordinary_object_create(Some(mid2));
        let array = JsObject::array_create(Some(mid1), 0.0).unwrap();
        assert!(
            array
                .array_element_write(0, Value::Number(1.0))
                .unwrap()
                .is_some()
        );
        assert!(
            array.store_chain_clean.get() == 0,
            "a three-link chain is not cacheable"
        );
        let string_link =
            JsObject::string_create(JsString::from_utf8("ab"), Some(object_proto)).unwrap();
        let array2 = JsObject::array_create(Some(string_link), 0.0).unwrap();
        assert_eq!(
            array2.array_element_write(0, Value::Number(1.0)).unwrap(),
            None,
            "an exotic chain link must fall back to [[Set]]"
        );
        assert!(array2.store_chain_clean.get() == 0);
    }

    #[test]
    fn dense_length_truncation_with_non_writable_descriptor() {
        // The dense truncation fast path with an explicit `writable: false`
        // in the length descriptor: the fast path's `!new_writable` branch
        // re-enters OrdinaryDefineOwnProperty for `length` while the
        // property-store guard is still held — a regression test for the
        // double-borrow panic this used to cause (the guard must be
        // released before the re-entry).
        let array = JsObject::array_create(None, 0.0).unwrap();
        for i in 0..30u64 {
            array
                .array_element_write(i, Value::Number(i as f64))
                .unwrap();
        }
        let desc = PropertyDescriptor {
            value: Some(Value::Number(0.0)),
            writable: Some(false),
            get: None,
            set: None,
            enumerable: None,
            configurable: None,
        };
        let result = array
            .define_property_key(&PropertyKey::from_utf8("length"), &desc)
            .unwrap();
        assert!(result);
        assert_eq!(array.get(&key("length")).unwrap(), Value::Number(0.0));
        assert!(!array.has_own_property(&key("0")).unwrap());
        let length_desc = array.get_own_property(&key("length")).unwrap().unwrap();
        assert_eq!(length_desc.writable(), Some(false));
    }

    #[test]
    fn array_non_writable_length_blocks_index_growth() {
        let array = JsObject::array_create(None, 0.0).unwrap();
        array
            .define_property(
                &key("length"),
                &descriptor(Some(Value::Number(2.0)), Some(false), None, None),
            )
            .unwrap();
        assert!(
            !array
                .create_data_property(&key("2"), Value::Number(1.0))
                .unwrap()
        );
        assert!(
            array
                .create_data_property(&key("1"), Value::Number(5.0))
                .unwrap()
        );
        assert_eq!(array.get(&key("1")).unwrap(), Value::Number(5.0));
    }

    #[test]
    fn array_prevent_extensions_blocks_index_append() {
        // The dense-append fast path must not bypass the extensibility check:
        // a new index on a non-extensible array fails silently ([[Set]])
        // instead of being written (15.2.3.10-3-4, Proxy set null-target).
        let array = JsObject::array_create(None, 0.0).unwrap();
        array.prevent_extensions().unwrap();
        assert!(
            !array
                .create_data_property(&key("0"), Value::Number(1.0))
                .unwrap()
        );
        assert_eq!(array.get(&key("length")).unwrap(), Value::Number(0.0));
        assert!(!array.has_own_property(&key("0")).unwrap());
    }

    #[test]
    fn array_length_range_error_on_non_uint32() {
        let array = JsObject::array_create(None, 0.0).unwrap();
        assert!(
            array
                .set(&key("length"), Value::Number(4294967296.0), false)
                .is_err()
        );
        assert!(
            array
                .set(&key("length"), Value::Number(-1.0), false)
                .is_err()
        );
        // -0 is an acceptable length (SameValueZero with +0).
        assert!(
            array
                .set(&key("length"), Value::Number(-0.0), false)
                .unwrap()
        );
    }

    #[test]
    fn array_own_property_keys_omits_holes() {
        let array = JsObject::array_create(None, 2.0).unwrap();
        array
            .create_data_property(&key("1"), Value::Number(1.0))
            .unwrap();
        let names: Vec<String> = array
            .own_property_keys()
            .unwrap()
            .iter()
            .map(|k| k.display_string())
            .collect();
        // Spec 10.4.2.6: only the stored array-index keys appear; the hole
        // at "0" is not an own property key (ES5-era behavior appended it).
        assert_eq!(names, ["1", "length"]);
    }

    #[test]
    fn dense_array_length_is_synthesized_without_a_property_entry() {
        let array = JsObject::array_create(None, 0.0).unwrap();
        assert!(
            array.property_vector_is_empty(),
            "a dense array must not store a length property entry"
        );
        let length_desc = array.get_own_property(&key("length")).unwrap().unwrap();
        assert_eq!(length_desc.value(), Some(Value::Number(0.0)));
        assert_eq!(length_desc.writable(), Some(true));
        assert!(!length_desc.enumerable);
        assert!(!length_desc.configurable);
        let names: Vec<String> = array
            .own_property_keys()
            .unwrap()
            .iter()
            .map(|k| k.display_string())
            .collect();
        assert_eq!(names, ["length"]);

        for i in 0..4u64 {
            array
                .array_element_write(i, Value::Number(i as f64))
                .unwrap();
        }
        assert!(array.property_vector_is_empty());
        assert_eq!(array.get(&key("length")).unwrap(), Value::Number(4.0));
        assert!(!array.delete(&key("length")).unwrap());
        assert_eq!(array.array_reverse_dense(), Some(()));
        assert_eq!(array.get(&key("0")).unwrap(), Value::Number(3.0));
        assert_eq!(array.array_pop_dense().unwrap(), Some(Value::Number(0.0)));
        assert_eq!(array.get(&key("length")).unwrap(), Value::Number(3.0));
        array.delete(&key("1")).unwrap();
        assert!(!array.has_own_property(&key("1")).unwrap());
        assert!(
            array
                .set(&key("length"), Value::Number(6.0), false)
                .unwrap()
        );
        assert_eq!(array.get(&key("length")).unwrap(), Value::Number(6.0));
        assert!(array.has_own_property(&key("0")).unwrap());
        assert!(
            array
                .set(&key("length"), Value::Number(1.0), false)
                .unwrap()
        );
        assert_eq!(array.get(&key("length")).unwrap(), Value::Number(1.0));
        assert!(!array.has_own_property(&key("2")).unwrap());
        assert_eq!(array.get(&key("0")).unwrap(), Value::Number(3.0));
        assert!(array.property_vector_is_empty());
    }

    #[test]
    fn dense_named_properties_order_and_spill_layout() {
        let sym1 = PropertyKey::Symbol(Handle::new(Symbol::new(Some(key("s1")))));
        let sym2 = PropertyKey::Symbol(Handle::new(Symbol::new(Some(key("s2")))));
        let array = JsObject::array_create(None, 0.0).unwrap();
        for i in 0..5u64 {
            array
                .array_element_write(i, Value::Number((i * 10) as f64))
                .unwrap();
        }
        array.delete(&key("1")).unwrap();
        array
            .create_data_property(&key("z"), Value::Number(1.0))
            .unwrap();
        array
            .create_data_property(&key("a"), Value::Number(2.0))
            .unwrap();
        array
            .create_data_property_key(&sym1, Value::Number(3.0))
            .unwrap();
        array
            .create_data_property_key(&sym2, Value::Number(4.0))
            .unwrap();
        array.with_property_vector(|props| {
            let names: Vec<String> = props.iter().map(|(k, _)| k.display_string()).collect();
            assert_eq!(
                names,
                ["z", "a", "Symbol(s1)", "Symbol(s2)"],
                "a dense array stores only its named properties"
            );
        });

        assert!(
            array
                .set(&key("length"), Value::Number(7.0), false)
                .unwrap()
        );
        assert_eq!(array.get(&key("length")).unwrap(), Value::Number(7.0));
        let names: Vec<String> = array
            .own_property_keys()
            .unwrap()
            .iter()
            .map(|k| k.display_string())
            .collect();
        assert_eq!(
            names,
            [
                "0",
                "2",
                "3",
                "4",
                "length",
                "z",
                "a",
                "Symbol(s1)",
                "Symbol(s2)"
            ]
        );

        assert!(
            array
                .set(&key("length"), Value::Number(3.0), false)
                .unwrap()
        );
        assert_eq!(array.get(&key("length")).unwrap(), Value::Number(3.0));
        let names: Vec<String> = array
            .own_property_keys()
            .unwrap()
            .iter()
            .map(|k| k.display_string())
            .collect();
        assert_eq!(
            names,
            ["0", "2", "length", "z", "a", "Symbol(s1)", "Symbol(s2)"]
        );

        let desc = descriptor(
            Some(Value::Number(99.0)),
            Some(false),
            Some(true),
            Some(true),
        );
        assert!(array.define_property(&key("0"), &desc).unwrap());
        let ObjectKind::Array(slots) = &array.kind else {
            panic!("the array lost its Array kind");
        };
        assert!(!slots.dense.get(), "the non-canonical define spills");
        array.with_property_vector(|props| {
            let names: Vec<String> = props.iter().map(|(k, _)| k.display_string()).collect();
            assert_eq!(
                names,
                ["length", "0", "2", "z", "a", "Symbol(s1)", "Symbol(s2)"]
            );
            assert!(is_length_key(&props[0].0));
            let length_prop = &props[0].1;
            assert_eq!(length_prop.value(), Some(Value::Number(3.0)));
            assert_eq!(length_prop.writable(), Some(true));
            assert!(!length_prop.enumerable);
            assert!(!length_prop.configurable);
            let element0 = &props[1].1;
            assert_eq!(element0.value(), Some(Value::Number(99.0)));
            assert_eq!(element0.writable(), Some(false));
            assert!(element0.enumerable);
            assert!(element0.configurable);
            let element2 = &props[2].1;
            assert_eq!(element2.value(), Some(Value::Number(20.0)));
            assert_eq!(element2.writable(), Some(true));
            assert!(element2.enumerable);
            assert!(element2.configurable);
            assert_eq!(props[3].1.value(), Some(Value::Number(1.0)));
            assert_eq!(props[4].1.value(), Some(Value::Number(2.0)));
            assert_eq!(props[5].0, sym1);
            assert_eq!(props[5].1.value(), Some(Value::Number(3.0)));
            assert_eq!(props[6].0, sym2);
            assert_eq!(props[6].1.value(), Some(Value::Number(4.0)));
        });
    }

    #[test]
    fn dense_length_writes_do_not_clobber_the_first_named_property() {
        let array = JsObject::array_create(None, 0.0).unwrap();
        array
            .create_data_property(&key("first"), Value::Number(42.0))
            .unwrap();
        assert_eq!(array.property_vector_len(), 1);
        assert!(
            array
                .create_data_property_index(2, Value::Number(2.0))
                .unwrap()
        );
        assert_eq!(array.get(&key("length")).unwrap(), Value::Number(3.0));
        assert_eq!(array.get(&key("first")).unwrap(), Value::Number(42.0));
        assert_eq!(array.array_pop_dense().unwrap(), Some(Value::Number(2.0)));
        assert_eq!(array.get(&key("length")).unwrap(), Value::Number(2.0));
        assert!(
            array
                .set(&key("length"), Value::Number(8.0), false)
                .unwrap()
        );
        assert_eq!(array.get(&key("length")).unwrap(), Value::Number(8.0));
        assert_eq!(array.get(&key("first")).unwrap(), Value::Number(42.0));
        assert!(
            array
                .set(&key("length"), Value::Number(1.0), false)
                .unwrap()
        );
        assert_eq!(array.get(&key("length")).unwrap(), Value::Number(1.0));
        assert_eq!(array.get(&key("first")).unwrap(), Value::Number(42.0));
        array.with_property_vector(|props| {
            assert_eq!(props.len(), 1);
            assert_eq!(props[0].0.display_string(), "first");
            assert_eq!(props[0].1.value(), Some(Value::Number(42.0)));
        });
    }

    #[derive(Debug)]
    struct NoopHostArrayOps;

    impl HostArrayOps for NoopHostArrayOps {}

    #[test]
    fn host_array_keeps_the_canonical_length_entry_in_generic_form() {
        let array = JsObject::host_array_create(None, std::rc::Rc::new(NoopHostArrayOps));
        assert_eq!(array.array_length_dense(), None);
        array.with_property_vector(|props| {
            assert_eq!(props.len(), 1);
            assert!(is_length_key(&props[0].0));
            let length_prop = &props[0].1;
            assert_eq!(length_prop.value(), Some(Value::Number(0.0)));
            assert_eq!(length_prop.writable(), Some(true));
            assert!(!length_prop.enumerable);
            assert!(!length_prop.configurable);
        });
        assert!(
            array
                .set(&key("length"), Value::Number(2.0), false)
                .unwrap()
        );
        assert!(array.set(&key("0"), Value::Number(5.0), false).unwrap());
        assert_eq!(array.get(&key("0")).unwrap(), Value::Number(5.0));
        assert_eq!(array.get(&key("length")).unwrap(), Value::Number(2.0));
        array.with_property_vector(|props| {
            assert!(is_length_key(&props[0].0));
            assert_eq!(props[0].1.value(), Some(Value::Number(2.0)));
        });
    }

    #[test]
    fn dense_bulk_paths_leave_clean_dense_state_and_spill_canonically() {
        let extended = JsObject::array_create(None, 0.0).unwrap();
        extended
            .array_extend_dense(&[Value::Number(1.0), Value::Number(2.0), Value::Number(3.0)])
            .unwrap();
        assert!(extended.property_vector_is_empty());
        assert_eq!(extended.get(&key("length")).unwrap(), Value::Number(3.0));
        assert_eq!(extended.get(&key("2")).unwrap(), Value::Number(3.0));
        let ObjectKind::Array(slots) = &extended.kind else {
            panic!("the array lost its Array kind");
        };
        assert!(slots.dense.get());
        assert!(
            extended
                .define_property(&key("length"), &descriptor(None, Some(false), None, None),)
                .unwrap()
        );
        let ObjectKind::Array(slots) = &extended.kind else {
            panic!("the array lost its Array kind");
        };
        assert!(!slots.dense.get());
        extended.with_property_vector(|props| {
            let names: Vec<String> = props.iter().map(|(k, _)| k.display_string()).collect();
            assert_eq!(names, ["length", "0", "1", "2"]);
            let length_prop = &props[0].1;
            assert_eq!(length_prop.value(), Some(Value::Number(3.0)));
            assert_eq!(length_prop.writable(), Some(false));
            assert!(!length_prop.enumerable);
            assert!(!length_prop.configurable);
            assert_eq!(props[3].1.value(), Some(Value::Number(3.0)));
        });

        let source = JsObject::array_create(None, 0.0).unwrap();
        source.array_element_write(0, Value::Number(9.0)).unwrap();
        source.array_element_write(1, Value::Number(8.0)).unwrap();
        let copied = JsObject::array_create(None, 2.0).unwrap();
        copied.array_copy_dense_from(&source, 0, 2).unwrap();
        assert!(copied.property_vector_is_empty());
        assert_eq!(copied.get(&key("0")).unwrap(), Value::Number(9.0));
        assert_eq!(copied.get(&key("1")).unwrap(), Value::Number(8.0));
        assert_eq!(copied.get(&key("length")).unwrap(), Value::Number(2.0));
        let ObjectKind::Array(slots) = &copied.kind else {
            panic!("the array lost its Array kind");
        };
        assert!(slots.dense.get());
        assert!(
            copied
                .define_property(
                    &key("0"),
                    &descriptor(
                        Some(Value::Number(9.0)),
                        Some(false),
                        Some(true),
                        Some(true)
                    ),
                )
                .unwrap()
        );
        let ObjectKind::Array(slots) = &copied.kind else {
            panic!("the array lost its Array kind");
        };
        assert!(!slots.dense.get());
        copied.with_property_vector(|props| {
            let names: Vec<String> = props.iter().map(|(k, _)| k.display_string()).collect();
            assert_eq!(names, ["length", "0", "1"]);
            assert!(is_length_key(&props[0].0));
            assert_eq!(props[0].1.value(), Some(Value::Number(2.0)));
            assert_eq!(props[1].1.writable(), Some(false));
            assert_eq!(props[2].1.value(), Some(Value::Number(8.0)));
        });
    }

    #[test]
    fn string_exotic_exposes_virtual_code_units() {
        let string = JsObject::string_create(JsString::from_utf8("abc"), None).unwrap();
        assert_eq!(
            string.get(&key("0")).unwrap(),
            Value::String(Handle::new(JsString::from_utf8("a")))
        );
        assert_eq!(
            string.get(&key("2")).unwrap(),
            Value::String(Handle::new(JsString::from_utf8("c")))
        );
        assert_eq!(string.get(&key("3")).unwrap(), Value::Undefined);
        assert_eq!(string.get(&key("length")).unwrap(), Value::Number(3.0));
        let prop = string.get_own_property(&key("1")).unwrap().unwrap();
        assert_eq!(prop.writable(), Some(false));
        assert!(prop.enumerable);
        assert!(!prop.configurable);
        assert_eq!(string.get(&key("01")).unwrap(), Value::Undefined);
        let sym = PropertyKey::Symbol(Handle::new(Symbol::new(None)));
        assert_eq!(string.get_key(&sym).unwrap(), Value::Undefined);
    }

    #[test]
    fn string_exotic_define_on_virtual_index_checks_compatibility() {
        let string = JsObject::string_create(JsString::from_utf8("abc"), None).unwrap();
        // IsCompatiblePropertyDescriptor runs the full validate-and-apply
        // decision table: the same value passes, a different one fails.
        assert!(
            string
                .define_property(
                    &key("0"),
                    &descriptor(
                        Some(Value::String(Handle::new(JsString::from_utf8("a")))),
                        None,
                        None,
                        None
                    ),
                )
                .unwrap()
        );
        assert!(
            !string
                .define_property(
                    &key("0"),
                    &descriptor(
                        Some(Value::String(Handle::new(JsString::from_utf8("z")))),
                        None,
                        None,
                        None
                    ),
                )
                .unwrap()
        );
        assert_eq!(
            string.get(&key("0")).unwrap(),
            Value::String(Handle::new(JsString::from_utf8("a")))
        );
        // An accessor descriptor is incompatible with the data property.
        let accessor = PropertyDescriptor::accessor(Some(Value::Undefined), Some(Value::Undefined));
        assert!(!string.define_property(&key("1"), &accessor).unwrap());
        // Non-index keys define normally.
        assert!(
            string
                .define_property(
                    &key("x"),
                    &descriptor(Some(Value::Number(1.0)), Some(true), Some(true), Some(true)),
                )
                .unwrap()
        );
    }

    #[test]
    fn string_exotic_own_property_keys_emits_indices_first() {
        let string = JsObject::string_create(JsString::from_utf8("ab"), None).unwrap();
        string
            .define_property(
                &key("x"),
                &descriptor(Some(Value::Number(1.0)), Some(true), Some(true), Some(true)),
            )
            .unwrap();
        let names: Vec<String> = string
            .own_property_keys()
            .unwrap()
            .iter()
            .map(|k| k.display_string())
            .collect();
        assert_eq!(names, ["0", "1", "length", "x"]);
    }

    #[test]
    fn string_exotic_set_on_virtual_index_is_rejected() {
        let string = JsObject::string_create(JsString::from_utf8("abc"), None).unwrap();
        assert!(
            !string
                .set(
                    &key("0"),
                    Value::String(Handle::new(JsString::from_utf8("z"))),
                    false
                )
                .unwrap()
        );
        assert!(
            string
                .set(
                    &key("0"),
                    Value::String(Handle::new(JsString::from_utf8("z"))),
                    true
                )
                .is_err()
        );
    }

    #[test]
    fn mapped_arguments_reflect_parameter_bindings() {
        let binding = std::rc::Rc::new(std::cell::RefCell::new(Value::Number(1.0)));
        let binding_for_getter = binding.clone();
        let binding_for_setter = binding.clone();
        let args = JsObject::mapped_arguments_object_create(
            None,
            Value::Undefined,
            &[JsString::from_utf8("a"), JsString::from_utf8("b")],
            &[Value::Number(1.0), Value::Number(2.0)],
            move |_name| {
                let binding = binding_for_getter.clone();
                builtin("get a", move |_, _| Ok(*binding.borrow()))
            },
            move |_name| {
                let binding = binding_for_setter.clone();
                builtin("set a", move |_, args| {
                    let value = args.first().cloned().unwrap_or(Value::Undefined);
                    *binding.borrow_mut() = value;
                    Ok(Value::Undefined)
                })
            },
        )
        .unwrap();
        assert_eq!(args.get(&key("0")).unwrap(), Value::Number(1.0));
        assert_eq!(args.get(&key("length")).unwrap(), Value::Number(2.0));
        // Writing the mapped property updates the binding.
        assert!(args.set(&key("0"), Value::Number(10.0), false).unwrap());
        assert_eq!(binding.borrow().clone(), Value::Number(10.0));
        // Reading reflects the binding.
        *binding.borrow_mut() = Value::Number(20.0);
        assert_eq!(args.get(&key("0")).unwrap(), Value::Number(20.0));
        // Deleting the mapped property detaches the mapping.
        assert!(args.delete(&key("0")).unwrap());
        *binding.borrow_mut() = Value::Number(30.0);
        assert_eq!(args.get(&key("0")).unwrap(), Value::Undefined);
    }

    #[test]
    fn mapped_arguments_without_formals_skip_the_parameter_map() {
        let args = JsObject::mapped_arguments_object_create(
            None,
            Value::Number(9.0),
            &[],
            &[Value::Number(1.0), Value::Number(2.0)],
            |_| builtin("get", |_, _| Ok(Value::Undefined)),
            |_| builtin("set", |_, _| Ok(Value::Undefined)),
        )
        .unwrap();
        let ObjectKind::Arguments(slots) = &args.kind else {
            panic!("an arguments exotic");
        };
        assert!(slots.is_mapped());
        assert!(slots.parameter_map.is_none());
        assert_eq!(args.get(&key("0")).unwrap(), Value::Number(1.0));
        assert_eq!(args.get(&key("length")).unwrap(), Value::Number(2.0));
        assert_eq!(args.get(&key("callee")).unwrap(), Value::Number(9.0));
        let list = args.arguments_fast_list().expect("plain index data");
        assert_eq!(list, vec![Value::Number(1.0), Value::Number(2.0)]);
    }

    #[test]
    fn mapped_arguments_delete_before_any_define_without_formals() {
        let args = JsObject::mapped_arguments_object_create(
            None,
            Value::Number(9.0),
            &[],
            &[Value::Number(1.0), Value::Number(2.0)],
            |_| builtin("get", |_, _| Ok(Value::Undefined)),
            |_| builtin("set", |_, _| Ok(Value::Undefined)),
        )
        .unwrap();
        for name in ["0", "length", "callee"] {
            let property = key(name);
            let property_key = PropertyKey::from_js_string(&property);
            assert!(
                args.delete(&property).unwrap(),
                "deleting a fresh deferred arguments property succeeds"
            );
            assert!(
                args.ordinary_get_own_property(&property_key)
                    .unwrap()
                    .is_none(),
                "the deleted property is gone"
            );
            assert!(!args.has_own_property_key(&property_key).unwrap());
        }
    }

    #[test]
    fn mapped_arguments_delete_before_any_define_with_formals_detaches_mapping() {
        let args = JsObject::mapped_arguments_object_create(
            None,
            Value::Number(9.0),
            &[key("a")],
            &[Value::Number(1.0), Value::Number(2.0)],
            |_| builtin("get", |_, _| Ok(Value::Undefined)),
            |_| builtin("set", |_, _| Ok(Value::Undefined)),
        )
        .unwrap();
        let index_key = PropertyKey::from_index(0);
        let ObjectKind::Arguments(slots) = &args.kind else {
            panic!("an arguments exotic");
        };
        let parameter_map = slots.parameter_map.as_ref().expect("a parameter map");
        assert!(parameter_map.has_own_property_key(&index_key).unwrap());
        for name in ["0", "length", "callee"] {
            let property = key(name);
            let property_key = PropertyKey::from_js_string(&property);
            assert!(args.delete(&property).unwrap());
            assert!(
                args.ordinary_get_own_property(&property_key)
                    .unwrap()
                    .is_none()
            );
            assert!(!args.has_own_property_key(&property_key).unwrap());
        }
        assert!(
            !parameter_map.has_own_property_key(&index_key).unwrap(),
            "deleting a mapped index detaches it from the parameter map"
        );
    }

    #[test]
    fn arguments_share_an_isolated_map_shape() {
        let ordinary = JsObject::ordinary_object_create(None);
        let ordinary_map = ordinary.map.get().expect("ordinary map").id();
        let arguments_map = crate::map::canonical_arguments_empty_map(None);
        assert_ne!(
            arguments_map.id(),
            ordinary_map,
            "an Arguments object's base map must not be an ordinary object's map"
        );
        let make = || {
            JsObject::mapped_arguments_object_create(
                None,
                Value::Undefined,
                &[],
                &[Value::Number(1.0)],
                |_| builtin("get", |_, _| Ok(Value::Undefined)),
                |_| builtin("set", |_, _| Ok(Value::Undefined)),
            )
            .unwrap()
        };
        let first = make();
        let second = make();
        assert_eq!(
            first.map.get().expect("arguments map").id(),
            second.map.get().expect("arguments map").id(),
            "two Arguments objects with the same keys share their shape"
        );
    }

    #[test]
    fn arguments_fast_list_declines_mapped_and_deleted_indices() {
        let mapped = JsObject::mapped_arguments_object_create(
            None,
            Value::Undefined,
            &[JsString::from_utf8("a")],
            &[Value::Number(1.0)],
            |_| builtin("get", |_, _| Ok(Value::Undefined)),
            |_| builtin("set", |_, _| Ok(Value::Undefined)),
        )
        .unwrap();
        assert!(mapped.arguments_fast_list().is_none());
        let unmapped = JsObject::unmapped_arguments_object_create(
            None,
            &[Value::Number(1.0), Value::Number(2.0)],
            Value::Undefined,
        )
        .unwrap();
        assert_eq!(
            unmapped.arguments_fast_list().unwrap(),
            vec![Value::Number(1.0), Value::Number(2.0)]
        );
        unmapped.delete(&key("1")).unwrap();
        assert!(unmapped.arguments_fast_list().is_none());
    }

    #[test]
    fn arguments_fast_path_reads_deferred_mapped_zero_formal_and_attach_iterator() {
        let args = JsObject::mapped_arguments_object_create(
            None,
            Value::Number(9.0),
            &[],
            &[Value::Number(1.0), Value::Number(2.0)],
            |_| builtin("get", |_, _| Ok(Value::Undefined)),
            |_| builtin("set", |_, _| Ok(Value::Undefined)),
        )
        .unwrap();
        let ObjectKind::Arguments(slots) = &args.kind else {
            panic!("an arguments exotic");
        };
        assert!(slots.is_mapped());
        assert!(slots.parameter_map.is_none());
        assert!(args.props_deferred.get());
        assert!(args.property_vector_is_empty());
        assert_eq!(args.map.get().unwrap().descriptor_count(), 4);
        assert_eq!(
            args.arguments_fast_list(),
            Some(vec![Value::Number(1.0), Value::Number(2.0)])
        );
        let mut out = vec![Value::Number(9.0)];
        assert_eq!(args.arguments_fast_extend(&mut out), Some(2));
        assert_eq!(
            out,
            vec![Value::Number(9.0), Value::Number(1.0), Value::Number(2.0)]
        );
        let iterator = PropertyKey::Symbol(crate::symbol::well_known("iterator"));
        assert!(args.fresh_arguments_data_define(&iterator, Value::Number(5.0), true, false, true));
        assert!(args.props_deferred.get());
        assert_eq!(args.map.get().unwrap().descriptor_count(), 5);
        assert_eq!(
            args.arguments_fast_list(),
            Some(vec![Value::Number(1.0), Value::Number(2.0)])
        );
    }

    #[test]
    fn arguments_fast_path_declines_mapped_zero_formal_mutations() {
        let make = || {
            JsObject::mapped_arguments_object_create(
                None,
                Value::Number(9.0),
                &[],
                &[Value::Number(1.0), Value::Number(2.0)],
                |_| builtin("get", |_, _| Ok(Value::Undefined)),
                |_| builtin("set", |_, _| Ok(Value::Undefined)),
            )
            .unwrap()
        };
        let changed = make();
        assert!(changed.set(&key("0"), Value::Number(7.0), false).unwrap());
        assert!(!changed.props_deferred.get());
        assert_eq!(
            changed.arguments_fast_list(),
            Some(vec![Value::Number(7.0), Value::Number(2.0)])
        );
        assert_eq!(changed.get(&key("0")).unwrap(), Value::Number(7.0));

        let shrunk = make();
        assert!(
            shrunk
                .set(&key("length"), Value::Number(1.0), false)
                .unwrap()
        );
        assert!(shrunk.arguments_fast_list().is_none());
        assert_eq!(shrunk.get(&key("length")).unwrap(), Value::Number(1.0));

        let added = make();
        assert!(
            added
                .define_property_key(
                    &PropertyKey::from_utf8("extra"),
                    &PropertyDescriptor::data(Value::Number(3.0)),
                )
                .unwrap()
        );
        assert!(added.arguments_fast_list().is_none());

        let fresh_added = make();
        assert!(fresh_added.fresh_arguments_data_define(
            &PropertyKey::from_utf8("extra"),
            Value::Number(3.0),
            true,
            true,
            true,
        ));
        assert!(fresh_added.props_deferred.get());
        assert!(fresh_added.arguments_fast_list().is_none());

        let deleted = make();
        assert!(deleted.delete(&key("1")).unwrap());
        assert!(deleted.arguments_fast_list().is_none());
    }

    #[test]
    fn arguments_fast_path_mapped_zero_formal_counts_across_inline_fields() {
        let make = |count: usize| {
            let args: Vec<Value> = (0..count)
                .map(|index| Value::Number(index as f64 + 1.0))
                .collect();
            JsObject::mapped_arguments_object_create(
                None,
                Value::Number(9.0),
                &[],
                &args,
                |_| builtin("get", |_, _| Ok(Value::Undefined)),
                |_| builtin("set", |_, _| Ok(Value::Undefined)),
            )
            .unwrap()
        };
        let expected = |count: usize| -> Vec<Value> {
            (0..count)
                .map(|index| Value::Number(index as f64 + 1.0))
                .collect()
        };
        let iterator = PropertyKey::Symbol(crate::symbol::well_known("iterator"));
        for count in 4..=7 {
            let args = make(count);
            assert_eq!(args.arguments_fast_list(), Some(expected(count)));
            assert!(args.fresh_arguments_data_define(
                &iterator,
                Value::Number(5.0),
                true,
                false,
                true
            ));
            let map_count = args.map.get().unwrap().descriptor_count();
            match count {
                4 => {
                    assert!(args.props_deferred.get());
                    assert!(args.property_vector_is_empty());
                    assert_eq!(map_count, 7);
                }
                5 => {
                    assert!(args.props_deferred.get());
                    assert!(args.property_vector_is_empty());
                    assert_eq!(map_count, 8);
                }
                6 => {
                    assert!(args.props_deferred.get());
                    assert!(args.property_vector_is_empty());
                    assert_eq!(map_count, 9);
                }
                7 => {
                    assert!(args.props_deferred.get());
                    assert!(args.property_vector_is_empty());
                    assert_eq!(map_count, 10);
                }
                _ => unreachable!(),
            }
            assert_eq!(args.arguments_fast_list(), Some(expected(count)));
        }
    }

    #[test]
    fn arguments_fast_path_declines_noncanonical_mapped_vector_and_symbols() {
        let make = |count: usize| {
            let args: Vec<Value> = (0..count)
                .map(|index| Value::Number(index as f64 + 1.0))
                .collect();
            JsObject::mapped_arguments_object_create(
                None,
                Value::Number(9.0),
                &[],
                &args,
                |_| builtin("get", |_, _| Ok(Value::Undefined)),
                |_| builtin("set", |_, _| Ok(Value::Undefined)),
            )
            .unwrap()
        };
        let iterator = PropertyKey::Symbol(crate::symbol::well_known("iterator"));
        let materialized = || {
            let args = make(5);
            assert!(args.fresh_arguments_data_define(
                &iterator,
                Value::Number(5.0),
                true,
                false,
                true
            ));
            assert!(args.props_deferred.get());
            assert!(args.property_vector_is_empty());
            args
        };
        let changed = materialized();
        assert!(changed.set(&key("0"), Value::Number(7.0), false).unwrap());
        let mut expected = vec![Value::Number(7.0)];
        expected.extend((1..5).map(|index| Value::Number(index as f64 + 1.0)));
        assert_eq!(changed.arguments_fast_list(), Some(expected));

        let accessor = materialized();
        assert!(
            accessor
                .define_property_key(
                    &PropertyKey::from_js_string(&key("1")),
                    &PropertyDescriptor::accessor(Some(Value::Undefined), Some(Value::Undefined)),
                )
                .unwrap()
        );
        assert!(accessor.arguments_fast_list().is_none());

        let non_writable = materialized();
        assert!(
            non_writable
                .define_property_key(
                    &PropertyKey::from_js_string(&key("length")),
                    &PropertyDescriptor {
                        value: None,
                        writable: Some(false),
                        get: None,
                        set: None,
                        enumerable: None,
                        configurable: None,
                    },
                )
                .unwrap()
        );
        assert!(non_writable.arguments_fast_list().is_none());

        let added = materialized();
        assert!(
            added
                .define_property_key(
                    &PropertyKey::from_utf8("extra"),
                    &PropertyDescriptor::data(Value::Number(3.0)),
                )
                .unwrap()
        );
        assert!(added.arguments_fast_list().is_none());

        let deleted = materialized();
        assert!(deleted.delete(&key("1")).unwrap());
        assert!(deleted.arguments_fast_list().is_none());

        let bad_symbol = make(2);
        let bad = PropertyKey::Symbol(Handle::new(Symbol::new(Some(JsString::from_utf8("extra")))));
        assert!(bad_symbol.fresh_arguments_data_define(
            &bad,
            Value::Number(5.0),
            true,
            false,
            true
        ));
        assert!(bad_symbol.props_deferred.get());
        assert!(bad_symbol.arguments_fast_list().is_none());

        let spoofed_symbol = make(2);
        let spoof = PropertyKey::Symbol(Handle::new(Symbol::new(Some(JsString::from_utf8(
            "Symbol.iterator",
        )))));
        assert!(spoofed_symbol.fresh_arguments_data_define(
            &spoof,
            Value::Number(5.0),
            true,
            false,
            true
        ));
        assert!(spoofed_symbol.arguments_fast_list().is_none());
    }

    #[test]
    fn arguments_fast_path_reads_canonical_unmapped_vector_and_declines_changes() {
        let make = || {
            JsObject::unmapped_arguments_object_create(
                None,
                &[Value::Number(1.0), Value::Number(2.0)],
                Value::Undefined,
            )
            .unwrap()
        };
        let args = make();
        assert!(!args.props_deferred.get());
        assert!(args.map.get().is_none());
        assert!(args.slot_values.get().is_none());
        assert_eq!(args.property_vector_len(), 4);
        assert_eq!(
            args.arguments_fast_list(),
            Some(vec![Value::Number(1.0), Value::Number(2.0)])
        );
        let iterator = PropertyKey::Symbol(crate::symbol::well_known("iterator"));
        assert!(args.fresh_arguments_data_define(&iterator, Value::Number(5.0), true, false, true));
        assert_eq!(args.property_vector_len(), 5);
        assert_eq!(
            args.arguments_fast_list(),
            Some(vec![Value::Number(1.0), Value::Number(2.0)])
        );
        let mut out = vec![Value::Number(9.0)];
        assert_eq!(args.arguments_fast_extend(&mut out), Some(2));
        assert_eq!(
            out,
            vec![Value::Number(9.0), Value::Number(1.0), Value::Number(2.0)]
        );

        let changed = make();
        assert!(changed.set(&key("0"), Value::Number(7.0), false).unwrap());
        assert_eq!(
            changed.arguments_fast_list(),
            Some(vec![Value::Number(7.0), Value::Number(2.0)])
        );

        let shrunk = make();
        assert!(
            shrunk
                .set(&key("length"), Value::Number(1.0), false)
                .unwrap()
        );
        assert!(shrunk.arguments_fast_list().is_none());
        assert_eq!(shrunk.get(&key("length")).unwrap(), Value::Number(1.0));

        let non_writable = make();
        assert!(
            non_writable
                .define_property_key(
                    &PropertyKey::from_js_string(&key("length")),
                    &PropertyDescriptor {
                        value: None,
                        writable: Some(false),
                        get: None,
                        set: None,
                        enumerable: None,
                        configurable: None,
                    },
                )
                .unwrap()
        );
        assert!(non_writable.arguments_fast_list().is_none());

        let non_number = make();
        assert!(
            non_number
                .set(&key("length"), Value::Boolean(true), false)
                .unwrap()
        );
        assert!(non_number.arguments_fast_list().is_none());

        let accessor = make();
        assert!(
            accessor
                .define_property_key(
                    &PropertyKey::from_js_string(&key("0")),
                    &PropertyDescriptor::accessor(Some(Value::Undefined), Some(Value::Undefined)),
                )
                .unwrap()
        );
        assert!(accessor.arguments_fast_list().is_none());

        let added = make();
        assert!(
            added
                .define_property_key(
                    &PropertyKey::from_utf8("extra"),
                    &PropertyDescriptor::data(Value::Number(3.0)),
                )
                .unwrap()
        );
        assert!(added.arguments_fast_list().is_none());

        let deleted = make();
        assert!(deleted.delete(&key("1")).unwrap());
        let mut out = vec![Value::Number(9.0)];
        assert_eq!(deleted.arguments_fast_extend(&mut out), None);
        assert_eq!(out, vec![Value::Number(9.0)]);
    }

    #[test]
    fn mapped_arguments_callee_and_duplicate_names() {
        let args = JsObject::mapped_arguments_object_create(
            None,
            Value::Number(7.0),
            &[JsString::from_utf8("a"), JsString::from_utf8("a")],
            &[Value::Number(1.0), Value::Number(2.0)],
            |_name| builtin("get a", |_, _| Ok(Value::Undefined)),
            |_name| builtin("set a", |_, _| Ok(Value::Undefined)),
        )
        .unwrap();
        assert_eq!(args.get(&key("callee")).unwrap(), Value::Number(7.0));
        assert!(args.has_own_property(&key("0")).unwrap());
        assert!(args.has_own_property(&key("1")).unwrap());
    }

    #[test]
    fn unmapped_arguments_have_throwing_callee() {
        let thrower = Value::Function(crate::function::throw_type_error(None).unwrap());
        let args = JsObject::unmapped_arguments_object_create(None, &[Value::Number(1.0)], thrower)
            .unwrap();
        assert_eq!(args.get(&key("0")).unwrap(), Value::Number(1.0));
        assert!(args.get(&key("callee")).is_err());
        assert!(args.set(&key("callee"), Value::Undefined, false).is_err());
    }

    #[test]
    fn arguments_shapes_are_shared_and_keep_mappedness_distinct() {
        let make_mapped = |formals: &[&str], args: &[Value]| {
            let formals: Vec<JsString> = formals.iter().map(|s| JsString::from_utf8(s)).collect();
            JsObject::mapped_arguments_object_create(
                None,
                Value::Number(7.0),
                &formals,
                args,
                |_| builtin("get", |_, _| Ok(Value::Undefined)),
                |_| builtin("set", |_, _| Ok(Value::Undefined)),
            )
            .unwrap()
        };
        let args = [Value::Number(1.0), Value::Number(2.0)];
        let mapped_a = make_mapped(&["a", "b"], &args);
        let mapped_b = make_mapped(&["x", "y"], &args);
        let mapped_no_formals = make_mapped(&[], &args);
        let mapped_id = mapped_a.map.get().expect("mapped map").id();
        assert_eq!(mapped_b.map.get().expect("mapped map").id(), mapped_id);
        assert_eq!(
            mapped_no_formals.map.get().expect("mapped map").id(),
            mapped_id,
            "the shared shape depends on count and mappedness, not formals"
        );
        let unmapped_a =
            JsObject::unmapped_arguments_object_create(None, &args, Value::Undefined).unwrap();
        let unmapped_b =
            JsObject::unmapped_arguments_object_create(None, &args, Value::Undefined).unwrap();
        // The unmapped form's throwing callee accessor converts it to
        // dictionary mode; both siblings carry the same authoritative layout.
        assert!(unmapped_a.map.get().is_none());
        assert!(unmapped_b.map.get().is_none());
        assert!(!unmapped_a.props_deferred.get());
        assert!(!unmapped_b.props_deferred.get());
        for name in ["0", "1", "length", "callee"] {
            let prop_key = PropertyKey::from_utf8(name);
            let a = unmapped_a
                .get_own_property_key(&prop_key)
                .unwrap()
                .expect("unmapped own");
            let b = unmapped_b
                .get_own_property_key(&prop_key)
                .unwrap()
                .expect("unmapped own");
            assert_eq!(a.value(), b.value(), "{name} value");
            assert_eq!(a.writable(), b.writable(), "{name} writable");
            assert_eq!(a.enumerable, b.enumerable, "{name} enumerable");
            assert_eq!(a.configurable, b.configurable, "{name} configurable");
        }
        let ordinary = JsObject::ordinary_object_create(None);
        for name in ["0", "1", "length", "callee"] {
            ordinary
                .create_data_property(&key(name), Value::Number(0.0))
                .unwrap();
        }
        let ordinary_id = ordinary.map.get().expect("ordinary map").id();
        assert_ne!(ordinary_id, mapped_id);
    }

    #[test]
    fn arguments_shapes_hit_the_direct_cache_after_the_transition_walk() {
        let proto = JsObject::ordinary_object_create(None);
        let base = crate::map::canonical_arguments_empty_map(Some(proto));
        assert!(
            base.arguments_shape(false, 0).is_none(),
            "a fresh prototype's Arguments map starts cold"
        );
        let unmapped = |count: usize| {
            let args: Vec<Value> = (0..count).map(|i| Value::Number(i as f64)).collect();
            JsObject::unmapped_arguments_object_create(Some(proto), &args, Value::Undefined)
                .unwrap()
        };
        let mapped = |count: usize| {
            let args: Vec<Value> = (0..count).map(|i| Value::Number(i as f64)).collect();
            JsObject::mapped_arguments_object_create(
                Some(proto),
                Value::Number(9.0),
                &[],
                &args,
                |_| builtin("get", |_, _| Ok(Value::Undefined)),
                |_| builtin("set", |_, _| Ok(Value::Undefined)),
            )
            .unwrap()
        };
        for count in [0usize, 1, 2] {
            let first = unmapped(count);
            // The unmapped arguments object is converted to dictionary mode by
            // its callee accessor define; the construction still resolved and
            // cached the canonical shape in the base map.
            assert!(first.map.get().is_none());
            assert!(!first.props_deferred.get());
            assert_eq!(first.property_vector_len(), count + 2);
            let shape = base
                .arguments_shape(false, count)
                .expect("a cold miss walks the transitions and records the direct slot");
            let again = unmapped(count);
            assert!(again.map.get().is_none());
            assert_eq!(
                base.arguments_shape(false, count).map(|m| m.id()),
                Some(shape.id()),
                "the direct cache reuses the shape"
            );
            assert_eq!(again.property_vector_len(), count + 2);
            let mapped_first = mapped(count);
            let mapped_id = mapped_first.map.get().expect("mapped map").id();
            assert_eq!(
                base.arguments_shape(true, count).map(|m| m.id()),
                Some(mapped_id)
            );
            assert_ne!(mapped_id, shape.id(), "mapped and unmapped never alias");
            assert_eq!(mapped(count).map.get().expect("mapped map").id(), mapped_id);
        }
        let shape = base.arguments_shape(false, 2).expect("unmapped shape");
        assert_eq!(
            (0..shape.descriptor_count())
                .map(|i| shape.descriptor_at(i).unwrap().0.display_string())
                .collect::<Vec<_>>(),
            ["0", "1", "length"]
        );
        assert_eq!(shape.attrs_at(0).unwrap(), MapAttrs::new(true, true, true));
        assert_eq!(shape.attrs_at(2).unwrap(), MapAttrs::new(true, false, true));
        let unmapped_names = [
            crate::string::index_atom(0),
            crate::string::index_atom(1),
            crate::string::length_atom(),
        ];
        let mapped_names = [
            crate::string::index_atom(0),
            crate::string::index_atom(1),
            crate::string::length_atom(),
            crate::string::callee_atom(),
        ];
        assert!(
            base.composite_child(&unmapped_names).is_none(),
            "arguments shapes are not mirrored into the literal composite cache"
        );
        assert!(
            base.composite_child(&mapped_names).is_none(),
            "mapped arguments shapes are not mirrored into the literal composite cache"
        );

        let args: Vec<Value> = (0..6).map(|i| Value::Number(i as f64)).collect();
        let over = JsObject::mapped_arguments_object_create(
            Some(proto),
            Value::Number(9.0),
            &[],
            &args,
            |_| builtin("get", |_, _| Ok(Value::Undefined)),
            |_| builtin("set", |_, _| Ok(Value::Undefined)),
        )
        .unwrap();
        assert_eq!(over.get(&key("5")).unwrap(), Value::Number(5.0));
        assert!(
            base.arguments_shape(true, 6).is_none(),
            "a mapped count past the inline field area has no direct slot"
        );

        let unmapped_args: Vec<Value> = (0..INLINE_FIELDS)
            .map(|i| Value::Number(i as f64))
            .collect();
        let unmapped_over = JsObject::unmapped_arguments_object_create(
            Some(proto),
            &unmapped_args,
            Value::Undefined,
        )
        .unwrap();
        for (index, value) in unmapped_args.iter().enumerate() {
            assert_eq!(unmapped_over.get(&key(&index.to_string())).unwrap(), *value);
        }
        assert_eq!(
            unmapped_over.get(&key("length")).unwrap(),
            Value::Number(INLINE_FIELDS as f64)
        );
        assert!(unmapped_over.map.get().is_none());
        assert!(!unmapped_over.props_deferred.get());
        assert!(unmapped_over.slot_values.get().is_none());
        assert_eq!(unmapped_over.property_vector_len(), INLINE_FIELDS + 2);
        assert_eq!(unmapped_over.arguments_fast_list().unwrap(), unmapped_args);
        assert!(
            base.arguments_shape(false, INLINE_FIELDS).is_none(),
            "an unmapped count at INLINE_FIELDS keeps the per-property fallback"
        );
    }

    #[test]
    fn adopt_fresh_data_properties_still_uses_the_literal_composite_cache() {
        let names = [
            crate::string::intern_utf8("a"),
            crate::string::intern_utf8("b"),
        ];
        let values = [Value::Number(1.0), Value::Number(2.0)];
        let make = || {
            let object = JsObject::ordinary_object_create(None);
            assert!(object.adopt_fresh_data_properties(&names, &values));
            object
        };
        let first = make();
        let first_shape = first.map.get().expect("literal map");
        let base = crate::map::canonical_empty_map(None);
        assert_eq!(
            base.composite_child(&names).map(|m| m.id()),
            Some(first_shape.id()),
            "adopting a fresh literal records its composite shape"
        );
        let second = make();
        assert_eq!(
            second.map.get().expect("literal map").id(),
            first_shape.id()
        );
        assert_eq!(first.get(&key("a")).unwrap(), Value::Number(1.0));
        assert_eq!(second.get(&key("b")).unwrap(), Value::Number(2.0));
    }

    #[test]
    fn arguments_batch_preserves_descriptors_and_order() {
        let thrower = Value::Function(crate::function::throw_type_error(None).unwrap());
        let mapped = JsObject::mapped_arguments_object_create(
            None,
            Value::Number(7.0),
            &[JsString::from_utf8("a"), JsString::from_utf8("b")],
            &[Value::Number(1.0), Value::Number(2.0)],
            |_| builtin("get", |_, _| Ok(Value::Undefined)),
            |_| builtin("set", |_, _| Ok(Value::Undefined)),
        )
        .unwrap();
        assert_eq!(
            mapped
                .own_property_keys()
                .unwrap()
                .iter()
                .map(|prop| prop.display_string())
                .collect::<Vec<_>>(),
            ["0", "1", "length", "callee"]
        );
        for (name, value) in [("0", 1.0), ("1", 2.0)] {
            let prop = mapped
                .ordinary_get_own_property(&PropertyKey::from_utf8(name))
                .unwrap()
                .expect("index property");
            assert_eq!(prop.value(), Some(Value::Number(value)));
            assert_eq!(prop.writable(), Some(true));
            assert!(prop.enumerable);
            assert!(prop.configurable);
        }
        let length = mapped
            .ordinary_get_own_property(&PropertyKey::from_utf8("length"))
            .unwrap()
            .expect("length property");
        assert_eq!(length.value(), Some(Value::Number(2.0)));
        assert_eq!(length.writable(), Some(true));
        assert!(!length.enumerable);
        assert!(length.configurable);
        let callee = mapped
            .ordinary_get_own_property(&PropertyKey::from_utf8("callee"))
            .unwrap()
            .expect("callee property");
        assert_eq!(callee.value(), Some(Value::Number(7.0)));
        assert_eq!(callee.writable(), Some(true));
        assert!(!callee.enumerable);
        assert!(callee.configurable);

        let unmapped = JsObject::unmapped_arguments_object_create(
            None,
            &[Value::Number(1.0), Value::Number(2.0)],
            thrower,
        )
        .unwrap();
        assert_eq!(
            unmapped
                .own_property_keys()
                .unwrap()
                .iter()
                .map(|prop| prop.display_string())
                .collect::<Vec<_>>(),
            ["0", "1", "length", "callee"]
        );
        let callee = unmapped
            .ordinary_get_own_property(&PropertyKey::from_utf8("callee"))
            .unwrap()
            .expect("callee property");
        assert!(callee.is_accessor());
        assert_eq!(callee.getter(), Some(thrower));
        assert_eq!(callee.setter(), Some(thrower));
        assert!(!callee.enumerable);
        assert!(!callee.configurable);
    }

    #[test]
    fn arguments_cached_shape_is_not_mutated_by_later_properties() {
        let make = || {
            JsObject::mapped_arguments_object_create(
                None,
                Value::Number(7.0),
                &[JsString::from_utf8("a")],
                &[Value::Number(1.0)],
                |_| builtin("get", |_, _| Ok(Value::Number(1.0))),
                |_| builtin("set", |_, _| Ok(Value::Undefined)),
            )
            .unwrap()
        };
        let first = make();
        let shape = first.map.get().expect("arguments map");
        let shape_id = shape.id();
        assert_eq!(shape.descriptor_count(), 3);
        assert!(first.fresh_arguments_data_define(
            &PropertyKey::from_utf8("extra"),
            Value::Number(9.0),
            true,
            true,
            true
        ));
        assert_ne!(first.map.get().expect("first map").id(), shape_id);
        assert_eq!(first.map.get().expect("first map").descriptor_count(), 4);
        assert_eq!(shape.descriptor_count(), 3);
        let second = make();
        assert_eq!(second.map.get().expect("second map").id(), shape_id);
        assert_eq!(second.get(&key("0")).unwrap(), Value::Number(1.0));
        assert_eq!(second.get(&key("length")).unwrap(), Value::Number(1.0));
        assert_eq!(second.get(&key("callee")).unwrap(), Value::Number(7.0));
    }

    #[test]
    fn mapped_arguments_duplicate_formal_maps_last_occurrence() {
        let args = JsObject::mapped_arguments_object_create(
            None,
            Value::Number(7.0),
            &[JsString::from_utf8("a"), JsString::from_utf8("a")],
            &[Value::Number(1.0), Value::Number(2.0)],
            |_| builtin("get", |_, _| Ok(Value::Number(10.0))),
            |_| builtin("set", |_, _| Ok(Value::Undefined)),
        )
        .unwrap();
        let ObjectKind::Arguments(slots) = &args.kind else {
            panic!("an arguments exotic");
        };
        let parameter_map = slots.parameter_map.as_ref().expect("a parameter map");
        assert!(!parameter_map.has_own_property(&key("0")).unwrap());
        assert!(parameter_map.has_own_property(&key("1")).unwrap());
        assert_eq!(args.get(&key("0")).unwrap(), Value::Number(1.0));
        assert_eq!(args.get(&key("1")).unwrap(), Value::Number(10.0));
    }

    #[test]
    fn integer_indexed_shell_routes_index_keys() {
        let buffer = crate::typed_array::SharedBuffer::new(4);
        let typed = JsObject::integer_indexed_object_create(
            TypedArraySlots {
                buffer_object: Value::Undefined,
                buffer: buffer.clone(),
                element_type: crate::typed_array::ElementType::Uint8,
                byte_length: 4,
                byte_offset: 0,
                auto_length: false,
                array_length: 3,
            },
            None,
        )
        .unwrap();
        // Element indices are virtual: own keys lists them ascending, and
        // ordinary keys still work.
        typed
            .create_data_property(&key("name"), Value::String(Handle::new(key("u8"))))
            .unwrap();
        let names: Vec<String> = typed
            .own_property_keys()
            .unwrap()
            .iter()
            .map(|k| k.display_string())
            .collect();
        assert_eq!(names, ["0", "1", "2", "name"]);
        // HasProperty / Delete behave correctly without a buffer.
        assert!(typed.has_own_property(&key("0")).unwrap());
        assert!(!typed.has_own_property(&key("3")).unwrap());
        assert!(!typed.delete(&key("0")).unwrap());
        assert!(typed.delete(&key("3")).unwrap());
        assert!(typed.delete(&key("name")).unwrap());
        // Out-of-bounds canonical index reads are *undefined*.
        assert_eq!(typed.get(&key("3")).unwrap(), Value::Undefined);
        // Descriptor checks reject incompatible defines.
        assert!(
            !typed
                .define_property(
                    &key("0"),
                    &PropertyDescriptor::accessor(Some(Value::Undefined), None),
                )
                .unwrap()
        );
        assert!(
            !typed
                .define_property(
                    &key("0"),
                    &descriptor(Some(Value::Undefined), Some(false), None, None),
                )
                .unwrap()
        );
        // In-bounds element access reads and writes the shared buffer.
        typed.set(&key("0"), Value::Number(200.0), false).unwrap();
        assert_eq!(typed.get(&key("0")).unwrap(), Value::Number(200.0));
        assert_eq!(typed.get(&key("1")).unwrap(), Value::Number(0.0));
        typed
            .define_property(
                &key("1"),
                &descriptor(
                    Some(Value::Number(255.0)),
                    Some(true),
                    Some(true),
                    Some(true),
                ),
            )
            .unwrap();
        assert_eq!(typed.get(&key("1")).unwrap(), Value::Number(255.0));
        // Element writes overflow into the byte type.
        typed.set(&key("2"), Value::Number(300.0), false).unwrap();
        assert_eq!(typed.get(&key("2")).unwrap(), Value::Number(44.0));
        // Non-canonical keys are ordinary.
        typed
            .create_data_property(&key("01"), Value::Number(9.0))
            .unwrap();
        assert_eq!(typed.get(&key("01")).unwrap(), Value::Number(9.0));
    }

    #[test]
    fn module_namespace_shell_is_frozen_with_null_prototype() {
        let ns = JsObject::module_namespace_object_create(Vec::new(), false).unwrap();
        assert!(ns.get_prototype_of().unwrap().is_none());
        assert!(!ns.is_extensible().unwrap());
        assert!(ns.prevent_extensions().unwrap());
        // SetImmutablePrototype (spec 9.4.7.1): a same-value null assignment
        // succeeds, any other prototype is rejected.
        assert!(ns.set_prototype_of(None).unwrap());
        assert!(
            !ns.set_prototype_of(Some(JsObject::ordinary_object_create(None)))
                .unwrap()
        );
        // The only own key is @@toStringTag (spec 26.3.1), which reads
        // "Module" and cannot be changed.
        assert_eq!(
            ns.own_property_keys().unwrap(),
            vec![PropertyKey::Symbol(well_known("toStringTag"))]
        );
        let tag_key = PropertyKey::Symbol(well_known("toStringTag"));
        let tag = ns.get_own_property_key(&tag_key).unwrap().unwrap();
        assert_eq!(
            tag.value(),
            Some(Value::String(Handle::new(JsString::from_utf8("Module"))))
        );
        assert!(ns.has_own_property_key(&tag_key).unwrap());
        assert!(
            !ns.define_property_key(&tag_key, &PropertyDescriptor::data(Value::Undefined))
                .unwrap()
        );
        assert_eq!(ns.get(&key("x")).unwrap(), Value::Undefined);
        assert!(!ns.has_property(&key("x")).unwrap());
        assert!(
            !ns.define_property(&key("x"), &PropertyDescriptor::data(Value::Undefined))
                .unwrap()
        );
        assert!(!ns.set(&key("x"), Value::Undefined, false).unwrap());
        // spec 10.4.6.6: deleting a non-exported key succeeds (nothing to
        // delete).
        assert!(ns.delete(&key("x")).unwrap());
    }

    #[test]
    fn dense_trace_aborts_while_a_guard_is_live() {
        // A guard held across an allocation invalidates the cached `elem_ptr`,
        // so the trace must read the buffer through the cell (and abort when
        // it cannot) instead of dereferencing the freed cursor.
        let element = Value::Object(JsObject::array_create(None, 0.0).unwrap());
        let array = JsObject::array_create(None, 0.0).unwrap();
        array.array_element_write(0, element).unwrap();
        let ObjectKind::Array(slots) = &array.kind else {
            unreachable!("array_create builds an Array");
        };
        let guard = slots.elements_mut();
        assert!(
            slots.elements.try_borrow().is_err(),
            "guard should hold the element cell"
        );
        let mut traced = 0;
        Trace::trace(&**slots, &mut |_| traced += 1);
        Trace::trace_dirty(&**slots, &mut |_| traced += 1);
        assert_eq!(traced, 0, "a live mutable guard must abort the trace");
        drop(guard);
        Trace::trace(&**slots, &mut |_| traced += 1);
        assert_eq!(traced, 1, "the element is visited once the guard is gone");
        slots
            .dirty_from
            .set((crate::heap::collection_generation(), 0));
        Trace::trace_dirty(&**slots, &mut |_| traced += 1);
        assert_eq!(traced, 2, "the dirty trace visits the same element");
    }

    #[test]
    fn array_index_of_recognizes_canonical_strings() {
        let cases = [
            ("0", Some(0)),
            ("5", Some(5)),
            ("4294967294", Some(0xFFFF_FFFE)),
            ("4294967295", None),
            ("01", None),
            ("-1", None),
            ("1.5", None),
            ("", None),
            ("abc", None),
        ];
        for (text, expected) in cases {
            assert_eq!(
                array_index_of(&PropertyKey::from_utf8(text)),
                expected,
                "array_index_of({text:?})"
            );
        }
        assert_eq!(
            array_index_of(&PropertyKey::Symbol(Handle::new(Symbol::new(None)))),
            None
        );
    }

    #[test]
    fn shape_backed_accessor_defines_and_reads_without_materializing() {
        let accessor = |get: Option<Value>,
                        set: Option<Value>,
                        enumerable: Option<bool>,
                        configurable: Option<bool>| PropertyDescriptor {
            value: None,
            writable: None,
            get,
            set,
            enumerable,
            configurable,
        };
        let obj = JsObject::ordinary_object_create(None);
        obj.create_data_property(&key("_v"), Value::Number(1.0))
            .unwrap();
        assert!(obj.props_deferred.get());
        let getter = builtin("get x", |this, _| match this.kind() {
            ValueKind::Object(receiver) => receiver.get_key(&PropertyKey::from_utf8("_v")),
            _ => Ok(Value::Undefined),
        });
        let setter = builtin("set x", |this, args| {
            let value = args.first().copied().unwrap_or(Value::Undefined);
            if let ValueKind::Object(receiver) = this.kind() {
                receiver.set_key(&PropertyKey::from_utf8("_v"), value, true)?;
            }
            Ok(Value::Undefined)
        });
        let x = PropertyKey::from_utf8("x");
        assert!(
            obj.define_property_key(
                &x,
                &accessor(Some(getter), Some(setter), Some(true), Some(true))
            )
            .unwrap()
        );
        // The accessor lives in the shape (getter slot 1, setter slot 2 after
        // the data slot 0); the vector stays empty.
        assert!(obj.props_deferred.get());
        assert!(obj.property_vector_is_empty());
        let map = obj.map.get().expect("shape retained");
        assert_eq!(map.find_ordinal(&x), Some(1));
        assert_eq!(map.find(&x), Some(1));
        assert!(map.attrs_at(1).unwrap().is_accessor());
        assert_eq!(map.slot_count(), 3);
        assert_eq!(obj.get_key(&x).unwrap(), Value::Number(1.0));
        assert_eq!(obj.get(&key("x")).unwrap(), Value::Number(1.0));
        assert!(obj.set_key(&x, Value::Number(9.0), false).unwrap());
        assert_eq!(
            obj.get_key(&PropertyKey::from_utf8("_v")).unwrap(),
            Value::Number(9.0)
        );
        assert_eq!(obj.get_key(&x).unwrap(), Value::Number(9.0));
        assert!(obj.has_own_property_key(&x).unwrap());
        assert!(obj.has_property_key(&x).unwrap());
        assert!(obj.has_own_property_atom(crate::string::intern_utf8("x")));
        let own = obj.get_own_property_key(&x).unwrap().unwrap();
        assert!(own.is_accessor());
        assert_eq!(own.getter(), Some(getter));
        assert_eq!(own.setter(), Some(setter));
        assert!(own.enumerable);
        assert!(own.configurable);
        let desc = own.to_descriptor();
        assert_eq!(desc.get, Some(getter));
        assert_eq!(desc.set, Some(setter));
        assert_eq!(desc.enumerable, Some(true));
        assert_eq!(desc.configurable, Some(true));
        assert_eq!(desc.value, None);
        assert_eq!(desc.writable, None);

        // Getter-only / setter-only shapes also default their omitted
        // attributes to false per CompletePropertyDescriptor.
        let get_only = JsObject::ordinary_object_create(None);
        let g = builtin("get only", |_, _| Ok(Value::Number(5.0)));
        let gk = PropertyKey::from_utf8("g");
        assert!(
            get_only
                .define_property_key(&gk, &accessor(Some(g), None, None, None))
                .unwrap()
        );
        assert!(get_only.props_deferred.get());
        let own = get_only.get_own_property_key(&gk).unwrap().unwrap();
        assert!(own.is_accessor());
        assert_eq!(own.getter(), Some(g));
        assert_eq!(own.setter(), None);
        assert!(!own.enumerable);
        assert!(!own.configurable);
        let map = get_only.map.get().unwrap();
        assert_eq!(map.attrs_at(0), Some(MapAttrs::accessor(false, false)));
        assert_eq!(get_only.get_key(&gk).unwrap(), Value::Number(5.0));
        assert!(!get_only.set_key(&gk, Value::Number(1.0), false).unwrap());
        assert!(get_only.has_own_property_key(&gk).unwrap());

        let set_only = JsObject::ordinary_object_create(None);
        let received = builtin("set only", |this, args| {
            let value = args.first().copied().unwrap_or(Value::Undefined);
            if let ValueKind::Object(receiver) = this.kind() {
                receiver.set_key(&PropertyKey::from_utf8("_s"), value, true)?;
            }
            Ok(Value::Undefined)
        });
        let sk = PropertyKey::from_utf8("s");
        assert!(
            set_only
                .define_property_key(&sk, &accessor(None, Some(received), Some(true), Some(true)))
                .unwrap()
        );
        assert!(set_only.props_deferred.get());
        let own = set_only.get_own_property_key(&sk).unwrap().unwrap();
        assert!(own.is_accessor());
        assert_eq!(own.getter(), None);
        assert_eq!(own.setter(), Some(received));
        assert_eq!(set_only.get_key(&sk).unwrap(), Value::Undefined);
        assert!(set_only.set_key(&sk, Value::Number(4.0), false).unwrap());
        assert_eq!(
            set_only.get_key(&PropertyKey::from_utf8("_s")).unwrap(),
            Value::Number(4.0)
        );
        // A setter-only property still owns the key even with no getter.
        assert!(set_only.has_own_property_key(&sk).unwrap());

        // Prototype-chain accessors: the inherited getter/setter see the
        // receiver, and the prototype's accessor stays shape-backed.
        let proto = JsObject::ordinary_object_create(None);
        let pget = builtin("get p", |this, _| match this.kind() {
            ValueKind::Object(receiver) => receiver.get_key(&PropertyKey::from_utf8("_data")),
            _ => Ok(Value::Undefined),
        });
        let pk = PropertyKey::from_utf8("p");
        assert!(
            proto
                .define_property_key(&pk, &accessor(Some(pget), None, Some(true), Some(true)))
                .unwrap()
        );
        assert!(proto.props_deferred.get());
        let child = JsObject::ordinary_object_create(Some(proto));
        child
            .create_data_property(&key("_data"), Value::Number(42.0))
            .unwrap();
        assert_eq!(child.get(&key("p")).unwrap(), Value::Number(42.0));
    }

    #[test]
    fn shape_backed_accessor_slot_shift_spills_and_enumerates_correctly() {
        let obj = JsObject::ordinary_object_create(None);
        let getter = builtin("get acc", |_, _| Ok(Value::Number(77.0)));
        let acc = PropertyKey::from_utf8("acc");
        assert!(
            obj.define_property_key(&acc, &PropertyDescriptor::accessor(Some(getter), None))
                .unwrap()
        );
        assert!(obj.props_deferred.get());
        // The accessor takes slots 0 and 1, shifting every following data key
        // by one slot. Eight data properties cross the INLINE_FIELDS
        // boundary and spill into the ValueSlots box.
        for i in 0..8 {
            let name = format!("k{i}");
            assert!(obj.fresh_data_define(
                &PropertyKey::from_utf8(&name),
                Value::Number((100 + i) as f64)
            ));
        }
        assert!(obj.props_deferred.get());
        assert!(obj.property_vector_is_empty());
        assert!(obj.slot_values.get().is_some());
        let map = obj.map.get().unwrap();
        assert_eq!(map.descriptor_count(), 9);
        assert_eq!(map.slot_count(), 10);
        assert_eq!(
            map.descriptor_at(0),
            Some((acc.clone(), 0, MapAttrs::accessor(true, true)))
        );
        assert_eq!(map.find(&PropertyKey::from_utf8("k0")), Some(2));
        assert_eq!(map.find(&PropertyKey::from_utf8("k7")), Some(9));
        assert_eq!(obj.get_key(&acc).unwrap(), Value::Number(77.0));
        for i in 0..8 {
            let name = format!("k{i}");
            let k = PropertyKey::from_utf8(&name);
            assert_eq!(obj.get_key(&k).unwrap(), Value::Number((100 + i) as f64));
            assert_eq!(obj.map_get(&k), Some(Value::Number((100 + i) as f64)));
        }
        assert_eq!(obj.map_get(&acc), None);
        // A data write on a shifted spilled slot still updates the box.
        let k5 = PropertyKey::from_utf8("k5");
        assert!(obj.set_key(&k5, Value::Number(555.0), false).unwrap());
        assert_eq!(obj.map_get(&k5), Some(Value::Number(555.0)));
        assert!(obj.props_deferred.get());
        // Enumeration reads accessor and data entries from the shape without
        // materializing; every value still reads back from the shape.
        let names: Vec<String> = obj
            .own_property_keys()
            .unwrap()
            .iter()
            .map(|k| k.display_string())
            .collect();
        let mut expected = vec!["acc".to_string()];
        expected.extend((0..8).map(|i| format!("k{i}")));
        assert_eq!(names, expected);
        assert!(obj.props_deferred.get());
        assert!(obj.property_vector_is_empty());
        assert_eq!(obj.get_key(&acc).unwrap(), Value::Number(77.0));
        let stored = obj.get_own_property_key(&acc).unwrap().unwrap();
        assert!(stored.is_accessor());
        assert_eq!(stored.getter(), Some(getter));
        for i in 0..8 {
            let name = format!("k{i}");
            let k = PropertyKey::from_utf8(&name);
            let expected = if i == 5 {
                Value::Number(555.0)
            } else {
                Value::Number((100 + i) as f64)
            };
            assert_eq!(obj.get_key(&k).unwrap(), expected, "{name}");
            assert_eq!(obj.map_get(&k), Some(expected), "map read {name}");
        }
        assert_eq!(obj.map_get(&acc), None);
        // Slot-addressed reads resolve through the descriptor ordinal in the
        // shape-backed state (slot 2 is k0's slot, ordinal 1).
        assert_eq!(obj.map_field(2), Some(Value::Number(100.0)));
        assert_eq!(obj.map_field(9), Some(Value::Number(107.0)));
        assert_eq!(obj.map_field(0), None);
        assert_eq!(obj.map_field(1), None);
        assert_eq!(obj.map_get(&acc), None);
    }

    #[test]
    fn shape_backed_accessor_enumeration_and_delete() {
        let obj = JsObject::ordinary_object_create(None);
        let get_e = builtin("get e", |_, _| Ok(Value::Number(1.0)));
        let get_n = builtin("get n", |_, _| Ok(Value::Number(2.0)));
        let e = PropertyKey::from_utf8("e");
        let n = PropertyKey::from_utf8("n");
        assert!(
            obj.define_property_key(
                &e,
                &PropertyDescriptor {
                    value: None,
                    writable: None,
                    get: Some(get_e),
                    set: None,
                    enumerable: Some(true),
                    configurable: Some(true),
                }
            )
            .unwrap()
        );
        assert!(
            obj.define_property_key(
                &n,
                &PropertyDescriptor {
                    value: None,
                    writable: None,
                    get: Some(get_n),
                    set: None,
                    enumerable: Some(false),
                    configurable: Some(true),
                }
            )
            .unwrap()
        );
        assert!(obj.props_deferred.get());
        let own_e = obj.get_own_property_key(&e).unwrap().unwrap();
        assert!(own_e.is_accessor());
        assert_eq!(own_e.getter(), Some(get_e));
        assert!(own_e.enumerable && own_e.configurable);
        let own_n = obj.get_own_property_key(&n).unwrap().unwrap();
        assert!(!own_n.enumerable && own_n.configurable);
        // for-in / Object.keys consume own_string_props: enumerable accessor
        // included, non-enumerable excluded.
        let keys = obj.own_string_props().unwrap();
        assert_eq!(keys.len(), 2);
        assert_eq!(keys[0], (e.clone(), true));
        assert_eq!(keys[1], (n.clone(), false));
        assert!(obj.props_deferred.get());
        assert!(obj.property_vector_is_empty());
        assert_eq!(obj.get_key(&e).unwrap(), Value::Number(1.0));
        assert_eq!(obj.get_key(&n).unwrap(), Value::Number(2.0));
        let own_e = obj.get_own_property_key(&e).unwrap().unwrap();
        assert!(own_e.is_accessor());
        assert_eq!(own_e.getter(), Some(get_e));

        // Deleting a configurable accessor removes it (and drops the map);
        // deleting a non-configurable one is refused.
        assert!(obj.delete_key(&n).unwrap());
        assert!(obj.map.get().is_none(), "delete drops the mapped shape");
        assert!(obj.get_own_property_key(&n).unwrap().is_none());

        let fixed = JsObject::ordinary_object_create(None);
        let f = PropertyKey::from_utf8("f");
        let fixed_getp = builtin("get f", |_, _| Ok(Value::Number(3.0)));
        assert!(
            fixed
                .define_property_key(
                    &f,
                    &PropertyDescriptor {
                        value: None,
                        writable: None,
                        get: Some(fixed_getp),
                        set: None,
                        enumerable: Some(false),
                        configurable: Some(false),
                    }
                )
                .unwrap()
        );
        assert!(fixed.props_deferred.get());
        assert!(!fixed.delete_key(&f).unwrap());
        assert!(fixed.has_own_property_key(&f).unwrap());
        assert_eq!(fixed.get_key(&f).unwrap(), Value::Number(3.0));

        let removable = JsObject::ordinary_object_create(None);
        let r = PropertyKey::from_utf8("r");
        assert!(
            removable
                .define_property_key(&r, &PropertyDescriptor::accessor(Some(get_e), None))
                .unwrap()
        );
        assert!(removable.props_deferred.get());
        assert!(removable.delete_key(&r).unwrap());
        assert!(!removable.has_own_property_key(&r).unwrap());
        assert!(removable.map.get().is_none());
    }

    #[test]
    fn data_accessor_data_conversion_drops_the_map_and_behaves() {
        let obj = JsObject::ordinary_object_create(None);
        let x = PropertyKey::from_utf8("x");
        assert!(obj.fresh_data_define(&x, Value::Number(1.0)));
        let map_id = obj.map.get().unwrap().id();
        let getter = builtin("get conv", |_, _| Ok(Value::Number(2.0)));
        assert!(
            obj.define_property_key(&x, &PropertyDescriptor::accessor(Some(getter), None))
                .unwrap()
        );
        assert!(obj.map.get().is_none(), "data to accessor drops the map");
        assert_ne!(map_id, 0);
        assert!(obj.get_own_property_key(&x).unwrap().unwrap().is_accessor());
        assert_eq!(obj.get_key(&x).unwrap(), Value::Number(2.0));
        assert_eq!(obj.map_get(&x), None);
        // Converting back to a data property keeps dictionary mode and the
        // accessor's enumerable/configurable attributes.
        assert!(
            obj.define_property_key(
                &x,
                &PropertyDescriptor {
                    value: Some(Value::Number(3.0)),
                    writable: Some(true),
                    get: None,
                    set: None,
                    enumerable: None,
                    configurable: None,
                }
            )
            .unwrap()
        );
        assert!(obj.map.get().is_none());
        let own = obj.get_own_property_key(&x).unwrap().unwrap();
        assert!(own.is_data());
        assert_eq!(own.value(), Some(Value::Number(3.0)));
        assert_eq!(own.writable(), Some(true));
        assert_eq!(obj.get_key(&x).unwrap(), Value::Number(3.0));
        // Fresh defines after divergence stay dictionary-only and work.
        let y = PropertyKey::from_utf8("y");
        assert!(obj.fresh_data_define(&y, Value::Number(4.0)));
        assert!(obj.map.get().is_none());
        assert_eq!(obj.get_key(&y).unwrap(), Value::Number(4.0));
    }

    #[test]
    fn non_configurable_accessor_enforces_spec_invariants() {
        let obj = JsObject::ordinary_object_create(None);
        let getter = builtin("get fixed", |_, _| Ok(Value::Number(6.0)));
        let setter = builtin("set fixed", |_, _| Ok(Value::Undefined));
        let x = PropertyKey::from_utf8("x");
        assert!(
            obj.define_property_key(
                &x,
                &PropertyDescriptor {
                    value: None,
                    writable: None,
                    get: Some(getter),
                    set: Some(setter),
                    enumerable: Some(false),
                    configurable: Some(false),
                }
            )
            .unwrap()
        );
        assert!(obj.props_deferred.get());
        // Same getter and setter with no attribute change is accepted in place.
        assert!(
            obj.define_property_key(
                &x,
                &PropertyDescriptor {
                    value: None,
                    writable: None,
                    get: Some(getter),
                    set: Some(setter),
                    enumerable: None,
                    configurable: None,
                }
            )
            .unwrap()
        );
        assert!(obj.props_deferred.get());
        assert_eq!(obj.get_key(&x).unwrap(), Value::Number(6.0));
        assert!(obj.set_key(&x, Value::Number(1.0), false).unwrap());
        let other = builtin("other get", |_, _| Ok(Value::Number(7.0)));
        // Different getter is rejected.
        assert!(
            !obj.define_property_key(
                &x,
                &PropertyDescriptor {
                    value: None,
                    writable: None,
                    get: Some(other),
                    set: None,
                    enumerable: None,
                    configurable: None,
                }
            )
            .unwrap()
        );
        // Attribute changes are rejected.
        assert!(
            !obj.define_property_key(
                &x,
                &PropertyDescriptor {
                    value: None,
                    writable: None,
                    get: Some(getter),
                    set: None,
                    enumerable: Some(true),
                    configurable: None,
                }
            )
            .unwrap()
        );
        assert!(
            !obj.define_property_key(
                &x,
                &PropertyDescriptor {
                    value: None,
                    writable: None,
                    get: Some(getter),
                    set: None,
                    enumerable: None,
                    configurable: Some(true),
                }
            )
            .unwrap()
        );
        // A data descriptor conversion is rejected.
        assert!(
            !obj.define_property_key(&x, &PropertyDescriptor::data(Value::Number(1.0)))
                .unwrap()
        );
        // The accessor survives every rejected define.
        let own = obj.get_own_property_key(&x).unwrap().unwrap();
        assert!(own.is_accessor());
        assert_eq!(own.getter(), Some(getter));
        assert_eq!(own.setter(), Some(setter));
        assert!(!own.enumerable && !own.configurable);
        assert_eq!(obj.get_key(&x).unwrap(), Value::Number(6.0));
        assert!(obj.set_key(&x, Value::Number(1.0), false).unwrap());
    }

    #[test]
    fn deferred_accessor_is_not_served_by_data_fast_paths() {
        let obj = JsObject::ordinary_object_create(None);
        let d = PropertyKey::from_utf8("d");
        assert!(obj.fresh_data_define(&d, Value::Number(1.0)));
        let getter = builtin("get a", |_, _| Ok(Value::Number(2.0)));
        let a = PropertyKey::from_utf8("a");
        assert!(
            obj.define_property_key(&a, &PropertyDescriptor::accessor(Some(getter), None))
                .unwrap()
        );
        assert!(obj.props_deferred.get());
        let map = obj.map.get().unwrap();
        assert_eq!(map.find(&d), Some(0));
        assert_eq!(map.find(&a), Some(1));
        assert!(map.attrs_at(1).unwrap().is_accessor());
        // Data key fast paths still work.
        assert_eq!(obj.deferred_field_value(&d), Some((0, Value::Number(1.0))));
        assert_eq!(
            obj.deferred_field_write_field(&d, Value::Number(3.0)),
            Some(0)
        );
        assert!(obj.deferred_field_write_at(0, Value::Number(4.0)));
        assert_eq!(obj.map_get(&d), Some(Value::Number(4.0)));
        assert!(obj.map_set(&d, Value::Number(5.0)));
        assert_eq!(obj.map_get(&d), Some(Value::Number(5.0)));
        // Accessor slots (getter = 1, setter = 2) are never data fields.
        assert_eq!(obj.deferred_field_value(&a), None);
        assert_eq!(obj.deferred_field_write_field(&a, Value::Number(9.0)), None);
        assert!(!obj.deferred_field_write(&a, Value::Number(9.0)));
        assert!(!obj.deferred_field_write_at(1, Value::Number(9.0)));
        assert!(!obj.deferred_field_write_at(2, Value::Number(9.0)));
        assert_eq!(obj.map_get(&a), None);
        assert!(!obj.map_set(&a, Value::Number(9.0)));
        assert_eq!(obj.map_store_field(&a), None);
        assert_eq!(obj.map_field(1), None);
        assert_eq!(obj.map_field(2), None);
        assert_eq!(obj.get_key(&a).unwrap(), Value::Number(2.0));
        assert_eq!(obj.get_key(&d).unwrap(), Value::Number(5.0));
        // The shape stays intact after the rejected data writes.
        assert!(obj.props_deferred.get());
        assert_eq!(obj.map_field(0), Some(Value::Number(5.0)));
        assert_eq!(obj.get_key(&a).unwrap(), Value::Number(2.0));
    }

    #[test]
    fn shape_backed_accessor_values_survive_a_minor_without_roots() {
        let mut roots = crate::heap::RootScope::new();
        // Inline slots: accessor at slots 0/1 of an old object.
        let inline_obj = JsObject::ordinary_object_create(None);
        roots.root_box(inline_obj);
        let inline_key = PropertyKey::from_utf8("inline");
        {
            let mut local = crate::heap::RootScope::new();
            let get = builtin("inline get", |_, _| Ok(Value::Number(11.0)));
            local.root_value(get);
            let set = builtin("inline set", |_, _| Ok(Value::Undefined));
            local.root_value(set);
            assert!(
                inline_obj
                    .define_property_key(
                        &inline_key,
                        &PropertyDescriptor::accessor(Some(get), Some(set))
                    )
                    .unwrap()
            );
        }
        // Spilled slots: seven data keys occupy slots 0..6, then an accessor
        // pair at slots 7 and 8 (indices 0 and 1 of the ValueSlots box).
        let spilled_obj = JsObject::ordinary_object_create(None);
        roots.root_box(spilled_obj);
        for i in 0..INLINE_FIELDS {
            let name = format!("s{i}");
            assert!(
                spilled_obj
                    .fresh_data_define(&PropertyKey::from_utf8(&name), Value::Number(i as f64))
            );
        }
        let spilled_key = PropertyKey::from_utf8("spilled");
        {
            let mut local = crate::heap::RootScope::new();
            let get = builtin("spilled get", |_, _| Ok(Value::Number(22.0)));
            local.root_value(get);
            let set = builtin("spilled set", |_, _| Ok(Value::Undefined));
            local.root_value(set);
            assert!(
                spilled_obj
                    .define_property_key(
                        &spilled_key,
                        &PropertyDescriptor::accessor(Some(get), Some(set))
                    )
                    .unwrap()
            );
        }
        assert!(spilled_obj.slot_values.get().is_some());
        crate::heap::with_heap_mut(|heap| {
            heap.collect(&[]);
        });
        // Store fresh young getter/setter functions into the now-old objects
        // (existing accessor slots), then drop the local roots and minor.
        {
            let mut local = crate::heap::RootScope::new();
            let get = builtin("young inline get", |_, _| Ok(Value::Number(33.0)));
            local.root_value(get);
            let set = builtin("young inline set", |_, _| Ok(Value::Undefined));
            local.root_value(set);
            assert!(
                inline_obj
                    .define_property_key(
                        &inline_key,
                        &PropertyDescriptor {
                            value: None,
                            writable: None,
                            get: Some(get),
                            set: Some(set),
                            enumerable: Some(true),
                            configurable: Some(true),
                        }
                    )
                    .unwrap()
            );
        }
        {
            let mut local = crate::heap::RootScope::new();
            let get = builtin("young spilled get", |_, _| Ok(Value::Number(44.0)));
            local.root_value(get);
            let set = builtin("young spilled set", |_, _| Ok(Value::Undefined));
            local.root_value(set);
            assert!(
                spilled_obj
                    .define_property_key(
                        &spilled_key,
                        &PropertyDescriptor {
                            value: None,
                            writable: None,
                            get: Some(get),
                            set: Some(set),
                            enumerable: Some(true),
                            configurable: Some(true),
                        }
                    )
                    .unwrap()
            );
        }
        assert!(inline_obj.props_deferred.get());
        assert!(spilled_obj.props_deferred.get());
        assert!(crate::heap::remembered_count() >= 1);
        crate::heap::with_heap_mut(|heap| {
            heap.collect_minor(&[]);
        });
        assert_eq!(
            inline_obj.get_key(&inline_key).unwrap(),
            Value::Number(33.0)
        );
        assert!(
            inline_obj
                .set_key(&inline_key, Value::Number(1.0), false)
                .unwrap()
        );
        assert_eq!(
            spilled_obj.get_key(&spilled_key).unwrap(),
            Value::Number(44.0)
        );
        assert!(
            spilled_obj
                .set_key(&spilled_key, Value::Number(2.0), false)
                .unwrap()
        );
        // Neighbor data fields survived the minor too.
        for i in 0..INLINE_FIELDS {
            let name = format!("s{i}");
            assert_eq!(
                spilled_obj.get_key(&PropertyKey::from_utf8(&name)).unwrap(),
                Value::Number(i as f64)
            );
        }
    }

    #[test]
    fn define_property_new_data_property_stays_shape_backed_and_updates_in_place() {
        let obj = JsObject::ordinary_object_create(None);
        let x = PropertyKey::from_utf8("x");
        assert!(
            obj.define_property_key(
                &x,
                &descriptor(
                    Some(Value::Number(1.0)),
                    Some(true),
                    Some(false),
                    Some(true)
                ),
            )
            .unwrap()
        );
        assert!(
            obj.map.get().is_some(),
            "the new data property stays mapped"
        );
        assert!(obj.props_deferred.get());
        assert!(obj.property_vector_is_empty());
        let map_id = obj.map.get().unwrap().id();
        let map = obj.map.get().unwrap();
        assert_eq!(
            map.descriptor_at(0),
            Some((x.clone(), 0, MapAttrs::new(true, false, true)))
        );
        let own = obj.get_own_property_key(&x).unwrap().unwrap();
        assert_eq!(own.value(), Some(Value::Number(1.0)));
        assert_eq!(own.writable(), Some(true));
        assert!(!own.enumerable);
        assert!(own.configurable);
        assert_eq!(obj.get_key(&x).unwrap(), Value::Number(1.0));
        assert!(obj.set_key(&x, Value::Number(2.0), false).unwrap());
        assert_eq!(obj.map_get(&x), Some(Value::Number(2.0)));
        assert_eq!(obj.get_key(&x).unwrap(), Value::Number(2.0));
        // A repeated defineProperty value update keeps the map and slot.
        assert!(
            obj.define_property_key(&x, &descriptor(Some(Value::Number(3.0)), None, None, None),)
                .unwrap()
        );
        assert_eq!(obj.map.get().unwrap().id(), map_id);
        assert!(obj.props_deferred.get());
        assert!(obj.property_vector_is_empty());
        assert_eq!(obj.map_get(&x), Some(Value::Number(3.0)));
        assert_eq!(obj.get_key(&x).unwrap(), Value::Number(3.0));
        let own = obj.get_own_property_key(&x).unwrap().unwrap();
        assert_eq!(own.value(), Some(Value::Number(3.0)));
        assert_eq!(own.writable(), Some(true));
        assert!(!own.enumerable);
        assert!(own.configurable);
        assert_eq!(obj.own_property_keys().unwrap(), vec![x.clone()]);
        assert_eq!(obj.own_string_props().unwrap(), vec![(x, false)]);
    }

    #[test]
    fn define_property_accessor_stays_shape_backed_and_updates_in_place() {
        let obj = JsObject::ordinary_object_create(None);
        let x = PropertyKey::from_utf8("x");
        let getter1 = builtin("get x1", |_, _| Ok(Value::Number(1.0)));
        let getter2 = builtin("get x2", |_, _| Ok(Value::Number(2.0)));
        let setter = builtin("set x", |_, _| Ok(Value::Undefined));
        let accessor = |get: Option<Value>,
                        set: Option<Value>,
                        enumerable: Option<bool>,
                        configurable: Option<bool>| PropertyDescriptor {
            value: None,
            writable: None,
            get,
            set,
            enumerable,
            configurable,
        };
        assert!(
            obj.define_property_key(&x, &accessor(Some(getter1), None, Some(true), Some(true)))
                .unwrap()
        );
        assert!(obj.map.get().is_some());
        assert!(obj.props_deferred.get());
        assert!(obj.property_vector_is_empty());
        let map_id = obj.map.get().unwrap().id();
        let map = obj.map.get().unwrap();
        assert_eq!(
            map.descriptor_at(0),
            Some((x.clone(), 0, MapAttrs::accessor(true, true)))
        );
        assert_eq!(obj.slot_value(0), Some(getter1));
        assert_eq!(obj.slot_value(1), Some(Value::Undefined));
        let own = obj.get_own_property_key(&x).unwrap().unwrap();
        assert!(own.is_accessor());
        assert_eq!(own.getter(), Some(getter1));
        assert_eq!(own.setter(), None);
        assert_eq!(obj.get_key(&x).unwrap(), Value::Number(1.0));
        // Adding a setter keeps the accessor shape and slots.
        assert!(
            obj.define_property_key(&x, &accessor(None, Some(setter), None, None))
                .unwrap()
        );
        assert_eq!(obj.map.get().unwrap().id(), map_id);
        assert!(obj.props_deferred.get());
        assert!(obj.property_vector_is_empty());
        assert_eq!(obj.slot_value(0), Some(getter1));
        assert_eq!(obj.slot_value(1), Some(setter));
        let own = obj.get_own_property_key(&x).unwrap().unwrap();
        assert_eq!(own.getter(), Some(getter1));
        assert_eq!(own.setter(), Some(setter));
        assert!(obj.set_key(&x, Value::Number(9.0), false).unwrap());
        // Updating the getter in place keeps the same map and updates the read.
        assert!(
            obj.define_property_key(&x, &accessor(Some(getter2), None, None, None))
                .unwrap()
        );
        assert_eq!(obj.map.get().unwrap().id(), map_id);
        assert_eq!(obj.slot_value(0), Some(getter2));
        assert_eq!(obj.slot_value(1), Some(setter));
        let own = obj.get_own_property_key(&x).unwrap().unwrap();
        assert_eq!(own.getter(), Some(getter2));
        assert_eq!(own.setter(), Some(setter));
        assert_eq!(obj.get_key(&x).unwrap(), Value::Number(2.0));
    }

    #[test]
    fn define_property_spills_value_slots_while_staying_shape_backed() {
        let obj = JsObject::ordinary_object_create(None);
        let count = INLINE_FIELDS + 3;
        for i in 0..count {
            let k = PropertyKey::from_utf8(&format!("k{i}"));
            assert!(
                obj.define_property_key(
                    &k,
                    &descriptor(
                        Some(Value::Number(i as f64)),
                        Some(true),
                        Some(true),
                        Some(true)
                    ),
                )
                .unwrap()
            );
        }
        assert!(obj.map.get().is_some());
        assert!(obj.props_deferred.get());
        assert!(obj.property_vector_is_empty());
        let map = obj.map.get().unwrap();
        assert_eq!(map.descriptor_count(), count);
        let slots = obj.slot_values.get().expect("spilled value slots");
        for i in 0..count {
            let k = PropertyKey::from_utf8(&format!("k{i}"));
            assert_eq!(obj.map_get(&k), Some(Value::Number(i as f64)), "map k{i}");
            assert_eq!(
                obj.get_key(&k).unwrap(),
                Value::Number(i as f64),
                "get k{i}"
            );
            let own = obj.get_own_property_key(&k).unwrap().unwrap();
            assert_eq!(own.value(), Some(Value::Number(i as f64)));
            if i >= INLINE_FIELDS {
                assert_eq!(slots.get(i - INLINE_FIELDS), Some(Value::Number(i as f64)));
            }
        }
        let spill_key = PropertyKey::from_utf8(&format!("k{INLINE_FIELDS}"));
        let map_id = obj.map.get().unwrap().id();
        assert!(
            obj.define_property_key(
                &spill_key,
                &descriptor(Some(Value::Number(99.0)), None, None, None),
            )
            .unwrap()
        );
        assert_eq!(obj.map.get().unwrap().id(), map_id);
        assert!(obj.props_deferred.get());
        assert!(obj.property_vector_is_empty());
        assert_eq!(obj.map_get(&spill_key), Some(Value::Number(99.0)));
        assert_eq!(obj.get_key(&spill_key).unwrap(), Value::Number(99.0));
        let slots = obj.slot_values.get().unwrap();
        assert_eq!(slots.get(0), Some(Value::Number(99.0)));
        assert!(
            obj.set_key(&spill_key, Value::Number(100.0), false)
                .unwrap()
        );
        assert_eq!(obj.get_key(&spill_key).unwrap(), Value::Number(100.0));
    }

    #[test]
    fn attribute_changes_convert_shape_backed_define_to_dictionary() {
        let x = PropertyKey::from_utf8("x");
        let define_default = || {
            let obj = JsObject::ordinary_object_create(None);
            assert!(
                obj.define_property_key(
                    &x,
                    &descriptor(Some(Value::Number(1.0)), Some(true), Some(true), Some(true))
                )
                .unwrap()
            );
            assert!(obj.props_deferred.get());
            obj
        };
        // Enumerable flip.
        let obj = define_default();
        assert!(
            obj.define_property_key(&x, &descriptor(None, None, Some(false), None))
                .unwrap()
        );
        assert!(obj.map.get().is_none());
        assert!(!obj.props_deferred.get());
        let own = obj.get_own_property_key(&x).unwrap().unwrap();
        assert_eq!(own.value(), Some(Value::Number(1.0)));
        assert!(!own.enumerable && own.configurable);
        // writable true -> false.
        let obj = define_default();
        assert!(
            obj.define_property_key(
                &x,
                &descriptor(Some(Value::Number(2.0)), Some(false), None, None)
            )
            .unwrap()
        );
        assert!(obj.map.get().is_none());
        assert!(!obj.props_deferred.get());
        let own = obj.get_own_property_key(&x).unwrap().unwrap();
        assert_eq!(own.value(), Some(Value::Number(2.0)));
        assert_eq!(own.writable(), Some(false));
        assert!(own.enumerable && own.configurable);
        assert!(!obj.set_key(&x, Value::Number(9.0), false).unwrap());
        // Configurable flip.
        let obj = define_default();
        assert!(
            obj.define_property_key(
                &x,
                &descriptor(Some(Value::Number(3.0)), None, None, Some(false))
            )
            .unwrap()
        );
        assert!(obj.map.get().is_none());
        assert!(!obj.props_deferred.get());
        let own = obj.get_own_property_key(&x).unwrap().unwrap();
        assert_eq!(own.value(), Some(Value::Number(3.0)));
        assert!(!own.configurable && own.enumerable);
        // Data -> accessor conversion.
        let obj = define_default();
        let getter = builtin("get conv", |_, _| Ok(Value::Number(5.0)));
        assert!(
            obj.define_property_key(
                &x,
                &PropertyDescriptor {
                    value: None,
                    writable: None,
                    get: Some(getter),
                    set: None,
                    enumerable: None,
                    configurable: None,
                },
            )
            .unwrap()
        );
        assert!(obj.map.get().is_none());
        assert!(!obj.props_deferred.get());
        let own = obj.get_own_property_key(&x).unwrap().unwrap();
        assert!(own.is_accessor());
        assert_eq!(own.getter(), Some(getter));
        assert!(own.enumerable && own.configurable);
        assert_eq!(obj.get_key(&x).unwrap(), Value::Number(5.0));
        // Accessor -> data conversion.
        let obj = JsObject::ordinary_object_create(None);
        assert!(
            obj.define_property_key(&x, &PropertyDescriptor::accessor(Some(getter), None))
                .unwrap()
        );
        assert!(obj.map.get().is_some());
        assert!(
            obj.define_property_key(
                &x,
                &descriptor(Some(Value::Number(9.0)), Some(true), None, None)
            )
            .unwrap()
        );
        assert!(obj.map.get().is_none());
        assert!(!obj.props_deferred.get());
        let own = obj.get_own_property_key(&x).unwrap().unwrap();
        assert!(own.is_data());
        assert_eq!(own.value(), Some(Value::Number(9.0)));
        assert_eq!(own.writable(), Some(true));
        assert!(own.enumerable && own.configurable);
        assert_eq!(obj.get_key(&x).unwrap(), Value::Number(9.0));
    }

    #[test]
    fn non_configurable_shape_backed_define_invariants_do_not_convert() {
        let obj = JsObject::ordinary_object_create(None);
        let x = PropertyKey::from_utf8("x");
        assert!(
            obj.define_property_key(
                &x,
                &descriptor(
                    Some(Value::Number(1.0)),
                    Some(false),
                    Some(false),
                    Some(false)
                )
            )
            .unwrap()
        );
        assert!(obj.props_deferred.get());
        let map_id = obj.map.get().unwrap().id();
        // Same-value define is accepted in place.
        assert!(
            obj.define_property_key(&x, &descriptor(Some(Value::Number(1.0)), None, None, None))
                .unwrap()
        );
        // Invalid changes are rejected without converting or mutating.
        assert!(
            !obj.define_property_key(
                &x,
                &descriptor(Some(Value::Number(1.0)), None, None, Some(true))
            )
            .unwrap()
        );
        assert!(
            !obj.define_property_key(
                &x,
                &descriptor(Some(Value::Number(1.0)), None, Some(true), None)
            )
            .unwrap()
        );
        assert!(
            !obj.define_property_key(&x, &descriptor(Some(Value::Number(2.0)), None, None, None))
                .unwrap()
        );
        assert!(
            !obj.define_property_key(&x, &descriptor(None, Some(true), None, None))
                .unwrap()
        );
        assert_eq!(obj.map.get().unwrap().id(), map_id);
        assert!(obj.props_deferred.get());
        assert!(obj.property_vector_is_empty());
        assert_eq!(obj.map_get(&x), Some(Value::Number(1.0)));
        let own = obj.get_own_property_key(&x).unwrap().unwrap();
        assert_eq!(own.value(), Some(Value::Number(1.0)));
        assert_eq!(own.writable(), Some(false));
        assert!(!own.enumerable && !own.configurable);

        // Non-configurable accessor invariants.
        let getter = builtin("get fixed", |_, _| Ok(Value::Number(6.0)));
        let setter = builtin("set fixed", |_, _| Ok(Value::Undefined));
        let other = builtin("other fixed", |_, _| Ok(Value::Number(7.0)));
        let acc_obj = JsObject::ordinary_object_create(None);
        let a = PropertyKey::from_utf8("a");
        assert!(
            acc_obj
                .define_property_key(
                    &a,
                    &PropertyDescriptor {
                        value: None,
                        writable: None,
                        get: Some(getter),
                        set: Some(setter),
                        enumerable: Some(false),
                        configurable: Some(false),
                    },
                )
                .unwrap()
        );
        assert!(acc_obj.props_deferred.get());
        let acc_map = acc_obj.map.get().unwrap().id();
        // Same getter and setter accepted in place.
        assert!(
            acc_obj
                .define_property_key(
                    &a,
                    &PropertyDescriptor {
                        value: None,
                        writable: None,
                        get: Some(getter),
                        set: Some(setter),
                        enumerable: None,
                        configurable: None,
                    },
                )
                .unwrap()
        );
        // Invalid changes rejected without converting or mutating.
        assert!(
            !acc_obj
                .define_property_key(
                    &a,
                    &PropertyDescriptor {
                        value: None,
                        writable: None,
                        get: None,
                        set: None,
                        enumerable: None,
                        configurable: Some(true),
                    },
                )
                .unwrap()
        );
        assert!(
            !acc_obj
                .define_property_key(
                    &a,
                    &PropertyDescriptor {
                        value: None,
                        writable: None,
                        get: None,
                        set: None,
                        enumerable: Some(true),
                        configurable: None,
                    },
                )
                .unwrap()
        );
        assert!(
            !acc_obj
                .define_property_key(
                    &a,
                    &PropertyDescriptor {
                        value: None,
                        writable: None,
                        get: Some(other),
                        set: None,
                        enumerable: None,
                        configurable: None,
                    },
                )
                .unwrap()
        );
        assert!(
            !acc_obj
                .define_property_key(
                    &a,
                    &PropertyDescriptor {
                        value: None,
                        writable: None,
                        get: None,
                        set: Some(other),
                        enumerable: None,
                        configurable: None,
                    },
                )
                .unwrap()
        );
        assert!(
            !acc_obj
                .define_property_key(&a, &PropertyDescriptor::data(Value::Number(1.0)))
                .unwrap()
        );
        assert_eq!(acc_obj.map.get().unwrap().id(), acc_map);
        assert!(acc_obj.props_deferred.get());
        assert!(acc_obj.property_vector_is_empty());
        let own = acc_obj.get_own_property_key(&a).unwrap().unwrap();
        assert!(own.is_accessor());
        assert_eq!(own.getter(), Some(getter));
        assert_eq!(own.setter(), Some(setter));
        assert!(!own.enumerable && !own.configurable);

        // Spilled non-configurable property: a rejected define leaves the
        // ValueSlots box and shape untouched.
        let spilled = JsObject::ordinary_object_create(None);
        for i in 0..=INLINE_FIELDS {
            let k = PropertyKey::from_utf8(&format!("k{i}"));
            let attrs = if i == INLINE_FIELDS {
                descriptor(
                    Some(Value::Number(i as f64)),
                    Some(false),
                    Some(false),
                    Some(false),
                )
            } else {
                PropertyDescriptor::data(Value::Number(i as f64))
            };
            assert!(spilled.define_property_key(&k, &attrs).unwrap());
        }
        assert!(spilled.slot_values.get().is_some());
        let last = PropertyKey::from_utf8(&format!("k{INLINE_FIELDS}"));
        let spill_map = spilled.map.get().unwrap().id();
        assert!(
            !spilled
                .define_property_key(
                    &last,
                    &descriptor(Some(Value::Number(77.0)), None, None, None)
                )
                .unwrap()
        );
        assert_eq!(spilled.map.get().unwrap().id(), spill_map);
        assert!(spilled.props_deferred.get());
        assert!(spilled.property_vector_is_empty());
        assert_eq!(
            spilled.slot_values.get().unwrap().get(0),
            Some(Value::Number(INLINE_FIELDS as f64))
        );
        assert_eq!(
            spilled.get_key(&last).unwrap(),
            Value::Number(INLINE_FIELDS as f64)
        );
    }

    #[test]
    fn empty_descriptor_on_shape_backed_property_is_a_noop() {
        let obj = JsObject::ordinary_object_create(None);
        let x = PropertyKey::from_utf8("x");
        assert!(
            obj.define_property_key(&x, &PropertyDescriptor::data(Value::Number(1.0)))
                .unwrap()
        );
        assert!(obj.props_deferred.get());
        let map_id = obj.map.get().unwrap().id();
        let generation = obj.generation();
        let empty = PropertyDescriptor {
            value: None,
            writable: None,
            get: None,
            set: None,
            enumerable: None,
            configurable: None,
        };
        assert!(obj.ordinary_define_own_property(&x, &empty).unwrap());
        assert_eq!(obj.generation(), generation, "an empty define does no work");
        assert_eq!(obj.map.get().unwrap().id(), map_id);
        assert!(obj.props_deferred.get());
        assert!(obj.property_vector_is_empty());
        assert_eq!(obj.map_get(&x), Some(Value::Number(1.0)));
        assert_eq!(obj.get_key(&x).unwrap(), Value::Number(1.0));
    }

    #[test]
    fn non_extensible_define_rejects_new_key_without_mutation() {
        let obj = JsObject::ordinary_object_create(None);
        assert!(obj.prevent_extensions().unwrap());
        let map_id = obj.map.get().unwrap().id();
        let generation = obj.generation();
        let x = PropertyKey::from_utf8("x");
        assert!(
            !obj.ordinary_define_own_property(&x, &PropertyDescriptor::data(Value::Number(1.0)))
                .unwrap()
        );
        assert_eq!(obj.generation(), generation);
        assert_eq!(obj.map.get().unwrap().id(), map_id);
        assert!(!obj.props_deferred.get());
        assert!(obj.property_vector_is_empty());
        assert!(!obj.has_own_property_key(&x).unwrap());
        assert_eq!(obj.map.get().unwrap().find_ordinal(&x), None);
        assert!(
            obj.in_fields
                .iter()
                .all(|field| field.get().is_uninitialized())
        );
        // The public define path also rejects without converting.
        assert!(
            !obj.define_property_key(&x, &PropertyDescriptor::data(Value::Number(2.0)))
                .unwrap()
        );
        assert_eq!(obj.map.get().unwrap().id(), map_id);
        assert!(!obj.props_deferred.get());
        assert!(obj.property_vector_is_empty());
        assert!(!obj.has_own_property_key(&x).unwrap());
    }

    #[test]
    fn old_shape_backed_define_new_key_survives_a_minor() {
        let mut roots = crate::heap::RootScope::new();
        let object = JsObject::ordinary_object_create(None);
        roots.root_box(object);
        for i in 0..INLINE_FIELDS {
            let k = PropertyKey::from_utf8(&format!("k{i}"));
            assert!(
                object
                    .define_property_key(&k, &PropertyDescriptor::data(Value::Number(i as f64)))
                    .unwrap()
            );
        }
        assert!(object.props_deferred.get());
        assert!(object.property_vector_is_empty());
        crate::heap::with_heap_mut(|heap| {
            heap.collect(&[]);
        });
        let symbol_key;
        {
            let mut local = crate::heap::RootScope::new();
            let young_symbol_value =
                Value::String(Handle::new(JsString::from_utf8("young symbol define")));
            local.root_value(young_symbol_value);
            let young_string_value =
                Value::String(Handle::new(JsString::from_utf8("young string define")));
            local.root_value(young_string_value);
            let symbol = Handle::new(Symbol::new(Some(JsString::from_utf8("young define key"))));
            local.root_box(symbol);
            symbol_key = PropertyKey::Symbol(symbol);
            assert!(
                object
                    .define_property_key(&symbol_key, &PropertyDescriptor::data(young_symbol_value))
                    .unwrap()
            );
            let string_key = PropertyKey::from_utf8("young-string");
            assert!(
                object
                    .define_property_key(&string_key, &PropertyDescriptor::data(young_string_value))
                    .unwrap()
            );
        }
        assert!(object.props_deferred.get());
        assert!(object.property_vector_is_empty());
        assert!(object.slot_values.get().is_some());
        assert!(
            object
                .map
                .get()
                .unwrap()
                .find_ordinal(&symbol_key)
                .is_some()
        );
        assert!(crate::heap::remembered_count() >= 1);
        crate::heap::with_heap_mut(|heap| {
            heap.collect_minor(&[]);
        });
        let stored = object.get_key(&symbol_key).unwrap();
        assert_eq!(
            stored.as_string().unwrap().as_slice().to_vec(),
            JsString::from_utf8("young symbol define")
                .as_slice()
                .to_vec()
        );
        let stored = object
            .get_key(&PropertyKey::from_utf8("young-string"))
            .unwrap();
        assert_eq!(
            stored.as_string().unwrap().as_slice().to_vec(),
            JsString::from_utf8("young string define")
                .as_slice()
                .to_vec()
        );
        assert!(object.has_own_property_key(&symbol_key).unwrap());
    }

    #[test]
    fn old_shape_backed_define_existing_key_value_survives_a_minor() {
        let mut roots = crate::heap::RootScope::new();
        let object = JsObject::ordinary_object_create(None);
        roots.root_box(object);
        let count = INLINE_FIELDS + 1;
        for i in 0..count {
            let k = PropertyKey::from_utf8(&format!("k{i}"));
            assert!(
                object
                    .define_property_key(&k, &PropertyDescriptor::data(Value::Number(i as f64)))
                    .unwrap()
            );
        }
        assert!(object.props_deferred.get());
        assert!(object.slot_values.get().is_some());
        crate::heap::with_heap_mut(|heap| {
            heap.collect(&[]);
        });
        let last = PropertyKey::from_utf8(&format!("k{INLINE_FIELDS}"));
        let map_id = object.map.get().unwrap().id();
        {
            let mut local = crate::heap::RootScope::new();
            let young_value =
                Value::String(Handle::new(JsString::from_utf8("young existing update")));
            local.root_value(young_value);
            assert!(
                object
                    .define_property_key(&last, &descriptor(Some(young_value), None, None, None))
                    .unwrap()
            );
        }
        assert_eq!(object.map.get().unwrap().id(), map_id);
        assert!(object.props_deferred.get());
        assert!(object.property_vector_is_empty());
        assert!(crate::heap::remembered_count() >= 1);
        crate::heap::with_heap_mut(|heap| {
            heap.collect_minor(&[]);
        });
        let stored = object.get_key(&last).unwrap();
        assert_eq!(
            stored.as_string().unwrap().as_slice().to_vec(),
            JsString::from_utf8("young existing update")
                .as_slice()
                .to_vec()
        );
        for i in 0..INLINE_FIELDS {
            let k = PropertyKey::from_utf8(&format!("k{i}"));
            assert_eq!(object.get_key(&k).unwrap(), Value::Number(i as f64));
        }
        assert_eq!(
            object
                .slot_values
                .get()
                .unwrap()
                .get(0)
                .and_then(|v| v.as_string().map(|s| s.as_slice().to_vec())),
            Some(
                JsString::from_utf8("young existing update")
                    .as_slice()
                    .to_vec()
            )
        );
        assert_eq!(object.map_get(&last), Some(stored));
    }

    #[test]
    fn property_views_report_shape_and_dictionary_storage() {
        let obj = JsObject::ordinary_object_create(None);
        let x = PropertyKey::from_utf8("x");
        let y = PropertyKey::from_utf8("y");
        assert_eq!(obj.own_property_count(), 0);
        assert!(obj.with_property_at(0, |_, _| ()).is_none());
        assert!(obj.with_own_properties(|props| props.is_empty()));
        assert!(obj.data_property_at(0, &x).is_none());
        assert!(obj.fresh_data_define(&x, Value::Number(1.0)));
        assert!(obj.props_deferred.get());
        assert_eq!(obj.own_property_count(), 0);
        assert!(obj.data_property_at(0, &x).is_none());
        obj.ensure_dictionary_storage();
        assert_eq!(obj.own_property_count(), 1);
        assert_eq!(
            obj.data_property_at(0, &x),
            Some((Value::Number(1.0), true))
        );
        assert_eq!(obj.data_property_at(0, &y), None);
        assert_eq!(obj.data_property_at(1, &x), None);
        assert_eq!(
            obj.with_property_at(0, |key, property| {
                *key == x && matches!(property.kind, PropertyKind::Data { .. })
            }),
            Some(true)
        );
        assert_eq!(
            obj.with_own_properties(|props| {
                props
                    .iter()
                    .map(|(key, _)| key.display_string())
                    .collect::<Vec<_>>()
            }),
            vec!["x".to_string()]
        );
    }

    #[test]
    fn write_dictionary_data_property_slot_is_an_in_place_no_bump_write() {
        let obj = JsObject::ordinary_object_create(None);
        let x = PropertyKey::from_utf8("x");
        assert!(obj.fresh_data_define(&x, Value::Number(1.0)));
        assert!(!obj.write_dictionary_data_property_slot(&x, 0, Value::Number(2.0)));
        obj.ensure_dictionary_storage();
        let generation = obj.generation();
        assert!(obj.write_dictionary_data_property_slot(&x, 0, Value::Number(7.0)));
        assert_eq!(obj.generation(), generation);
        assert_eq!(
            obj.data_property_at(0, &x),
            Some((Value::Number(7.0), true))
        );
        assert!(!obj.write_dictionary_data_property_slot(
            &PropertyKey::from_utf8("y"),
            0,
            Value::Number(9.0)
        ));
        assert!(!obj.write_dictionary_data_property_slot(&x, 1, Value::Number(9.0)));

        let ro = PropertyKey::from_utf8("ro");
        obj.define_property(
            &key("ro"),
            &descriptor(
                Some(Value::Number(1.0)),
                Some(false),
                Some(true),
                Some(true),
            ),
        )
        .unwrap();
        let slot = obj.property_slot(&ro).unwrap();
        assert!(!obj.write_dictionary_data_property_slot(&ro, slot, Value::Number(2.0)));
        assert_eq!(
            obj.data_property_at(slot, &ro),
            Some((Value::Number(1.0), false))
        );
    }

    #[test]
    fn property_vector_helpers_agree_with_the_field() {
        let object = JsObject::ordinary_object_create(None);
        assert_eq!(object.property_vector_len(), 0);
        assert!(object.property_vector_is_empty());
        assert_eq!(object.with_property_vector(|props| props.len()), 0);
        for i in 0..INLINE_PROPS + 2 {
            assert!(object.fresh_data_define(
                &PropertyKey::from_utf8(&format!("k{i}")),
                Value::Number(i as f64)
            ));
        }
        object.materialize_properties();
        let len = INLINE_PROPS + 2;
        assert_eq!(object.property_vector_len(), len);
        assert_eq!(object.with_property_vector(|props| props.len()), len);
        assert!(!object.property_vector_is_empty());
        let seen: Vec<PropertyKey> =
            object.with_property_vector(|props| props.iter().map(|(key, _)| key.clone()).collect());
        assert_eq!(seen.first(), Some(&PropertyKey::from_utf8("k0")));
        object.with_property_vector_mut(|props| {
            assert_eq!(props.len(), len);
            props.truncate(1);
        });
        assert_eq!(object.property_vector_len(), 1);
        assert_eq!(object.with_property_vector(|props| props.len()), 1);
        assert_eq!(
            object.dictionary.borrow().as_ref().map(|props| props.len()),
            Some(1)
        );
    }

    fn assert_property_vector_mirror(object: &JsObject) {
        let vector_len = object.with_property_vector(|props| props.len());
        assert_eq!(object.property_vector_len(), vector_len);
        if let Some(props) = object.dictionary.borrow().as_ref() {
            assert_eq!(props.len() as usize, vector_len);
        }
    }

    #[test]
    fn fresh_object_and_dense_array_carry_no_dictionary_allocation() {
        let object = JsObject::ordinary_object_create(None);
        let x_key = PropertyKey::from_utf8("x");
        assert!(object.dictionary.borrow().is_none());
        assert_eq!(object.property_vector_len(), 0);
        assert!(object.property_vector_is_empty());
        assert_eq!(object.with_property_vector(|props| props.len()), 0);
        assert!(object.with_property_vector(|props| props.is_empty()));
        assert_eq!(object.own_property_count(), 0);
        assert!(object.with_property_at(0, |_, _| ()).is_none());
        assert!(object.with_own_properties(|props| props.is_empty()));
        assert!(object.data_property_at(0, &x_key).is_none());
        assert_eq!(object.get_key(&x_key).unwrap(), Value::Undefined);
        assert!(object.own_property_keys().unwrap().is_empty());
        assert!(
            object.dictionary.borrow().is_none(),
            "reads must not allocate dictionary storage"
        );
        assert!(!(*object).drop_releases_heap());
        assert_eq!(Trace::heap_size(&*object), 0);

        let array = JsObject::array_create(None, 0.0).unwrap();
        assert!(array.dictionary.borrow().is_none());
        assert_eq!(array.property_vector_len(), 0);
        assert!(array.property_vector_is_empty());
        assert!(array.with_property_vector(|props| props.is_empty()));
        assert_eq!(array.own_property_count(), 0);
        assert!(array.with_own_properties(|props| props.is_empty()));
        assert_eq!(array.get(&key("length")).unwrap(), Value::Number(0.0));
        assert!(array.dictionary.borrow().is_none());
        array.array_element_write(0, Value::Number(1.0)).unwrap();
        array.array_element_write(1, Value::Number(2.0)).unwrap();
        array
            .set(&key("length"), Value::Number(5.0), false)
            .unwrap();
        assert!(array.delete(&key("0")).unwrap());
        assert_eq!(array.get(&key("length")).unwrap(), Value::Number(5.0));
        assert!(
            array.dictionary.borrow().is_none(),
            "dense element and length writes must not allocate dictionary storage"
        );
        assert_eq!(array.property_vector_len(), 0);
    }

    #[test]
    fn first_dictionary_mutation_allocates_cold_storage() {
        let object = JsObject::ordinary_object_create(None);
        let x = PropertyKey::from_utf8("x");
        let y = PropertyKey::from_utf8("y");
        assert!(object.fresh_data_define(&x, Value::Number(1.0)));
        assert!(object.fresh_data_define(&y, Value::Number(2.0)));
        assert!(object.props_deferred.get());
        assert!(object.dictionary.borrow().is_none());
        assert_eq!(object.property_vector_len(), 0);
        assert!(object.with_property_vector(|props| props.is_empty()));
        // Vector-free writes and reads stay allocation-free.
        assert!(object.set_key(&x, Value::Number(3.0), false).unwrap());
        assert_eq!(object.get_key(&x).unwrap(), Value::Number(3.0));
        assert!(object.dictionary.borrow().is_none());

        // An attribute change converts the shape-backed object to dictionary
        // mode through the existing materialize path, allocating the cold box.
        object
            .define_property(
                &key("x"),
                &descriptor(Some(Value::Number(3.0)), Some(false), None, None),
            )
            .unwrap();
        assert!(!object.props_deferred.get());
        assert!(object.map.get().is_none());
        assert!(object.dictionary.borrow().is_some());
        assert_eq!(object.property_vector_len(), 2);
        assert_eq!(object.with_property_vector(|props| props.len()), 2);
        assert!(object.with_property_vector(|props| props.slots.is_none()));
        assert!(!object.property_vector_is_empty());
        assert!((*object).drop_releases_heap());
        assert_property_vector_mirror(&object);
    }

    #[test]
    fn old_dictionary_storage_traces_young_values_and_symbol_keys() {
        let mut roots = crate::heap::RootScope::new();
        let object = JsObject::ordinary_object_create(None);
        roots.root_box(object);
        assert!(object.fresh_data_define(&PropertyKey::from_utf8("base"), Value::Number(1.0)));
        object.materialize_properties();
        assert!(object.dictionary.borrow().is_some());
        assert_eq!(object.property_vector_len(), 1);
        // Promote the object and its dictionary storage to old.
        crate::heap::with_heap_mut(|heap| {
            heap.collect(&[]);
        });
        let symbol = Handle::new(Symbol::new(Some(JsString::from_utf8("dict symbol key"))));
        let symbol_key = PropertyKey::Symbol(symbol);
        let string_key = PropertyKey::from_utf8("young-string");
        {
            let mut local = crate::heap::RootScope::new();
            let young_symbol_value =
                Value::String(Handle::new(JsString::from_utf8("young symbol value")));
            local.root_value(young_symbol_value);
            let young_string_value =
                Value::String(Handle::new(JsString::from_utf8("young string value")));
            local.root_value(young_string_value);
            local.root_box(symbol);
            assert!(
                object
                    .define_property_key(&symbol_key, &PropertyDescriptor::data(young_symbol_value))
                    .unwrap()
            );
            assert!(
                object
                    .define_property_key(&string_key, &PropertyDescriptor::data(young_string_value))
                    .unwrap()
            );
        }
        // Three entries exceed INLINE_PROPS: the dictionary spills to PropSlots
        // while in old-object dictionary mode.
        assert!(object.with_property_vector(|props| props.slots.is_some()));
        assert_eq!(object.property_vector_len(), 3);
        assert_property_vector_mirror(&object);
        assert!(
            crate::heap::remembered_count() >= 1,
            "young dictionary entries take the old-object write barrier"
        );
        crate::heap::with_heap_mut(|heap| {
            heap.collect_minor(&[]);
        });
        let stored = object.get_key(&symbol_key).unwrap();
        assert_eq!(
            stored.as_string().unwrap().as_slice().to_vec(),
            JsString::from_utf8("young symbol value")
                .as_slice()
                .to_vec()
        );
        let stored = object.get_key(&string_key).unwrap();
        assert_eq!(
            stored.as_string().unwrap().as_slice().to_vec(),
            JsString::from_utf8("young string value")
                .as_slice()
                .to_vec()
        );
        assert!(object.has_own_property_key(&symbol_key).unwrap());
        assert_eq!(
            object.get_key(&PropertyKey::from_utf8("base")).unwrap(),
            Value::Number(1.0)
        );
        assert_property_vector_mirror(&object);
    }

    #[test]
    fn dictionary_length_mirror_tracks_every_mutation() {
        let object = JsObject::ordinary_object_create(None);
        assert_property_vector_mirror(&object);
        assert!(object.fresh_data_define(&PropertyKey::from_utf8("k0"), Value::Number(0.0)));
        object.materialize_properties();
        assert_property_vector_mirror(&object);
        for i in 1..5 {
            let k = PropertyKey::from_utf8(&format!("k{i}"));
            assert!(
                object
                    .define_property_key(&k, &PropertyDescriptor::data(Value::Number(i as f64)))
                    .unwrap()
            );
            assert_property_vector_mirror(&object);
            assert_eq!(object.property_vector_len(), i + 1);
        }
        assert!(
            object.with_property_vector(|props| props.slots.is_some()),
            "five entries spill past INLINE_PROPS"
        );
        // Delete removes an entry and refreshes both mirrors.
        assert!(object.delete_key(&PropertyKey::from_utf8("k1")).unwrap());
        assert_property_vector_mirror(&object);
        assert_eq!(object.property_vector_len(), 4);
        // Truncation shrinks the live prefix while retaining the slot box.
        object.with_property_vector_mut(|props| {
            props.truncate(2);
        });
        assert_property_vector_mirror(&object);
        assert_eq!(object.property_vector_len(), 2);
        assert!(object.with_property_vector(|props| props.slots.is_some()));
        // Pushing past the inline capacity spills again and stays in sync.
        object.with_property_vector_mut(|props| {
            for i in 0..4 {
                props.push((
                    PropertyKey::from_utf8(&format!("t{i}")),
                    Property::data(Value::Number(i as f64), true, true, true),
                ));
            }
        });
        assert_property_vector_mirror(&object);
        assert_eq!(object.property_vector_len(), 6);
        // Direct removal shifts the tail and still refreshes the mirror.
        object.with_property_vector_mut(|props| {
            props.remove(0);
        });
        assert_property_vector_mirror(&object);
        assert_eq!(object.property_vector_len(), 5);
    }

    /// A heap can be entered from any thread, and the per-object tables are
    /// keyed by these ids, so a second thread must not hand out an id the first
    /// one already used.
    #[test]
    fn object_ids_are_unique_across_threads() {
        let ids: Vec<u64> = (0..8)
            .map(|_| {
                std::thread::spawn(|| JsObject::ordinary_object_create(None).id())
                    .join()
                    .expect("thread")
            })
            .collect();
        let unique: std::collections::HashSet<u64> = ids.iter().copied().collect();
        assert_eq!(
            unique.len(),
            ids.len(),
            "an id was handed out on two threads: {ids:?}"
        );
    }

    /// A prototype-method read on a fresh instance asks `property_slot` about
    /// a key the instance does not own. That lookup must not materialize the
    /// shape-backed receiver (the conversion drops the map the chain cache
    /// shares across instances of the shape); a written own key still
    /// resolves to its dictionary vector slot.
    #[test]
    fn property_slot_leaves_shape_backed_objects_unmaterialized_for_absent_keys() {
        let obj = JsObject::ordinary_object_create(None);
        assert!(obj.fresh_data_define(&PropertyKey::from_utf8("x"), Value::Number(1.0)));
        assert!(obj.props_deferred.get());
        let map_id = obj.map.get().expect("shape-backed map").id();
        assert_eq!(obj.property_slot(&PropertyKey::from_utf8("missing")), None);
        assert!(
            obj.props_deferred.get(),
            "an absent key must not materialize"
        );
        assert_eq!(obj.map.get().expect("map kept").id(), map_id);
        assert_eq!(obj.property_slot(&PropertyKey::from_utf8("x")), Some(0));
        assert!(!obj.props_deferred.get());
    }
}
