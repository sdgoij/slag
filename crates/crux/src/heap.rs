//! The GC heap (.notes/gc-plan.md, GC-1): `Gc<T>` handles into a thread-local
//! mark-sweep heap.
//!
//! Modeled on the `gc` crate: each traced object lives in a `GcBox<T>` that
//! is individually heap-allocated. `Gc<T>` derefs directly to its box's
//! payload (no arena lookup), so existing `handle.field` call sites survive
//! the migration from `Handle<T> = Rc<T>`.
//!
//! A0 (.notes/nursery-gc-plan.md) removed the per-allocation `live` registry:
//! the collector now enumerates boxes by walking the chunked bump arena, and
//! `Gc::new` no longer pays a registry push. Every slot keeps a valid `size`
//! (a swept slot's live bit is cleared, so the walk steps over it exactly),
//! and every box header carries a per-type vtable, so the erased walk can
//! trace and drop a box it only knows by address.
//!
//! Soundness invariant: **every live `Gc<T>` must be reachable from the precise
//! roots** — a traced structure, a [`RootScope`], or a registered root source.
//! The conservative native-stack scan is gone (`.notes/gc-redesign.md`), so a
//! `Gc<T>` that is unmarked at sweep time is dropped while the handle still
//! exists — a use-after-free. The `--gc-stress` mode (collect on every
//! allocation) is the test net for this.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::ops::{Deref, DerefMut};
use std::ptr::NonNull;
use std::rc::Rc;

use crate::inline_array::InlineArray;

/// A value whose object graph the collector can trace. Fields holding `Gc<T>`
/// must visit them in `trace`.
pub trait Trace: 'static {
    fn trace(&self, visit: &mut dyn FnMut(GcAny));

    /// Report that a young value was stored at slot `index` of this box (a
    /// dense array's element buffer). The write barrier calls this on its
    /// old-target path only, so a type whose slots are addressable can lower a
    /// low-water mark and let [`Trace::trace_dirty`] visit just the slots
    /// written since the last collection. The default does nothing: for a box
    /// whose children are a handful of fields, tracing the box is already the
    /// bound.
    fn note_dirty_slot(&self, _index: u32) {}

    /// Visit the children a *minor* collection must see. The default is the
    /// full trace, which is always sound; a type that can bound its dirty slots
    /// overrides it. A collector calls this instead of `trace` on an **old** box
    /// — never on a young one, whose children may have been stored before it was
    /// old (the barrier does not note a young target).
    ///
    /// A bound must be a superset of the box's young children, or a young value
    /// goes unmarked and the minor sweeps it (`--gc-verify` is the net for
    /// that).
    fn trace_dirty(&self, visit: &mut dyn FnMut(GcAny)) {
        self.trace(visit);
    }

    /// Out-of-line payload bytes this value owns (an `Arc<[u16]>` string
    /// buffer, a `Vec`'s capacity, …). The arena knows the box's footprint but
    /// not the Rust-heap storage behind it; [`crate::heap::Heap::heap_bytes`]
    /// sums this over every live box so a host's heap limit is enforced against
    /// what the process actually holds. The default is zero: a payload with no
    /// out-of-line storage pays nothing. A shared buffer is counted once per
    /// owner (conservative: it may over-report, never under-report).
    fn heap_size(&self) -> usize {
        0
    }

    /// Whether `drop` of this payload can release Rust-heap storage (a `Vec`,
    /// `HashMap`, `Box`, `Rc`, …) in some state the type can reach. The sweep
    /// calls the type-erased drop for every dead box; a payload that can cheaply
    /// prove it owns nothing (a plain `JsObject`) sets this to `false` and
    /// implements [`Trace::drop_releases_heap`], so the sweep skips the drop
    /// glue instead of paying it per box. The default `true` always drops.
    const DROP_MAY_RELEASE: bool = true;

    /// The runtime half of [`Trace::DROP_MAY_RELEASE`]: whether this payload
    /// *currently* owns Rust-heap storage. Consulted only for a type whose
    /// constant is `false`. A false negative leaks; a false positive only
    /// costs the drop it was trying to avoid.
    fn drop_releases_heap(&self) -> bool {
        true
    }

    /// Report that the collector is about to drop this box's payload — the last
    /// moment the payload can say anything for itself (the default does
    /// nothing).
    ///
    /// Called once per swept box, from the vtable's `drop` slot, after the
    /// header's live bit is cleared and **before** `drop_in_place`. The heap is
    /// borrowed and a collection is in progress, so an implementation must not
    /// run host code, allocate in the arena, or touch the heap: it records what
    /// it needs and a deferred queue acts on it afterwards. `crux::host`'s
    /// finalizers are exactly that; a type with nothing to report keeps the
    /// default, which compiles away.
    fn request_finalize(&self) {}
}

/// An erased GC reference: the header address of any `Gc<T>`. Produced by
/// `Gc<T>`'s `Trace` impl and consumed as a [`Heap::collect`] root. Thin —
/// the per-type vtable lives in the box header, so the arena walk can trace a
/// box it only knows by address.
#[derive(Clone, Copy)]
pub struct GcAny(*mut GcHeader);

impl GcAny {
    /// The box base address (the identity used by the weak-table compaction
    /// after a collection).
    pub fn addr(self) -> usize {
        self.0 as usize
    }

    /// Rebuild an erased reference from a box base address. The `Function`
    /// box's [[Environment]] edge stores its address as a plain word so the
    /// compiled env lane can load it directly; tracing turns it back.
    pub fn from_addr(addr: usize) -> GcAny {
        GcAny(addr as *mut GcHeader)
    }

    /// Whether this box's payload is exactly `T`, decided by the payload's
    /// `TypeId`. A sound test because a `TypeId` is one per type, whereas the
    /// vtable's own address is not: a `const VTABLE` promoted to `'static` at two
    /// use sites need not have one address.
    pub fn is<T: Trace>(self) -> bool {
        // SAFETY: a `GcAny` is only built from a live box (the walk's yield or a
        // rooted handle), so its header and the vtable it names are valid.
        unsafe { ((*self.0).vtable.type_id)() == std::any::TypeId::of::<T>() }
    }

    /// The box as `Gc<T>` when its payload is exactly `T`; `None` otherwise.
    /// The companion a caller needs when a [`Heap::for_each_live_box`] hands it
    /// a box whose payload type it can read but the walk did not name.
    ///
    /// # Safety
    ///
    /// The box must be live. `for_each_live_box` yields live boxes and a rooted
    /// `GcAny` is live while its root holds it, which covers the intended
    /// callers; casting a box whose slot has been swept and reused would name the
    /// wrong object.
    pub unsafe fn cast<T: Trace>(self) -> Option<Gc<T>> {
        if !self.is::<T>() {
            return None;
        }
        // SAFETY: the vtable is `T`'s, so this box's payload is a `T`, and the
        // caller guarantees the box is live.
        Some(unsafe { Gc::from_box_ptr(self.0 as usize) })
    }

    /// Whether the box's mark bit is set: reachable from the roots of the
    /// collection whose mark phase just finished. Read only between the mark
    /// and the sweep (unmarked boxes are dropped right after).
    pub(crate) fn is_marked(self) -> bool {
        // SAFETY: `self` comes from a live box (`Gc<T>`'s `Trace`); the header
        // is valid from the mark phase until the sweep resets it.
        unsafe { (*self.0).is_marked() }
    }

    pub(crate) fn set_marked(self, marked: bool) {
        // SAFETY: as `is_marked`.
        unsafe { (*self.0).set_marked(marked) };
    }

    /// Whether the box is young (allocated since the last collection).
    pub(crate) fn is_young(self) -> bool {
        // SAFETY: `self` comes from a live box.
        unsafe { (*self.0).is_young() }
    }

    /// Whether the box's slot is live. Read by the cache-prune regression test
    /// (`map.rs`), which asserts a pruned entry yields a live map.
    #[cfg(test)]
    pub(crate) fn is_live(self) -> bool {
        // SAFETY: `self` comes from a live box; the header outlives the payload
        // as a free-list slot.
        unsafe { (*self.0).is_live() }
    }

    /// Trace the box's outgoing edges.
    ///
    /// # Safety
    ///
    /// The box must be live (the rooting discipline). A host collector that
    /// owns a box built by `Gc::new_at` calls this from its own trace phase.
    pub unsafe fn trace(self, visit: &mut dyn FnMut(GcAny)) {
        // SAFETY: the caller guarantees `self.0` is a live box header.
        unsafe {
            let header = &*self.0;
            (header.vtable.trace)(header.data_ptr(self.0), visit);
        }
    }

    /// The box's out-of-line payload bytes (`Trace::heap_size`).
    ///
    /// # Safety
    ///
    /// The box must be live.
    pub unsafe fn payload_bytes(self) -> usize {
        // SAFETY: the caller guarantees a live box header.
        unsafe {
            let header = &*self.0;
            (header.vtable.heap_size)(header.data_ptr(self.0))
        }
    }

    /// Drop the box's payload, the step the engine's sweep runs when it frees a
    /// cell: the payload records its death, and its destructor runs when it
    /// owns anything. A host collector that owns a `Gc::new_at` box calls this
    /// before it reuses or releases the memory.
    ///
    /// # Safety
    ///
    /// The box must be live, and it must not be used again afterwards: the
    /// payload is dropped in place and the header is not cleared, so a second
    /// call (or any trace after this one) reads a dropped value.
    pub unsafe fn drop_payload(self) {
        // SAFETY: the caller guarantees `self.0` is a live box header, and that
        // nothing reads the payload once it is dropped.
        unsafe {
            let header = &*self.0;
            (header.vtable.drop)(header.data_ptr(self.0));
        }
    }

    /// Trace the children a minor collection must see (A5.1): the full set for
    /// a type that does not bound its dirty slots, the slots written since the
    /// last collection for one that does.
    ///
    /// SAFETY: as `trace`; additionally the box must be **old**, since a young
    /// box's children may predate its promotion and its dirty mark would then
    /// be empty.
    pub(crate) unsafe fn trace_dirty(self, visit: &mut dyn FnMut(GcAny)) {
        // SAFETY: as `trace`.
        unsafe {
            let header = &*self.0;
            (header.vtable.trace_dirty)(header.data_ptr(self.0), visit);
        }
    }
}

/// A box's liveness: whether this arena slot currently holds a live box (the
/// arena walk skips the cleared slots).
const FLAG_LIVE: u32 = 1 << 0;
/// The collector's mark.
const FLAG_MARK: u32 = 1 << 1;
/// The box's generation (A1): set at allocation, cleared when the box survives
/// a collection. "Young" means allocated since the last collection; the young
/// bit is authoritative (promotion is in place, so an address range cannot
/// stand in for it).
const FLAG_YOUNG: u32 = 1 << 2;
/// The box is in the remembered set (A2): it is old and a young value was
/// stored into it, so a minor collection must trace it. The bit is the
/// set's dedup index (the barrier cannot afford a hash lookup per store).
const FLAG_REMEMBERED: u32 = 1 << 3;
/// The minor's seeding dedup: an OLD box already walked from this collection's
/// roots or remembered set. Cleared on every distinct box the collection
/// touched before it returns. A hash set here cost one insert per traced root
/// (thousands per minor, mostly duplicates of a few boxes) and measured as the
/// dominant fixed cost of a minor on an allocation loop.
const FLAG_MINOR_SEEN: u32 = 1 << 4;
/// Incremental marking (stage C): the box is grey — reachable but its children
/// have not been traced yet. Cleared when it is popped and marked black.
const FLAG_GREY: u32 = 1 << 5;

/// The per-type entry points stored in every box header, so the arena walk
/// can trace and drop a box it only knows by address.
pub(crate) struct VTable {
    trace: fn(*const u8, &mut dyn FnMut(GcAny)),
    /// A5.1: [`Trace::trace_dirty`] — the minor's bounded trace for an old box.
    trace_dirty: fn(*const u8, &mut dyn FnMut(GcAny)),
    /// A5.1: [`Trace::note_dirty_slot`] — the barrier's slot report on the
    /// old-target path.
    note_dirty: fn(*const u8, u32),
    /// [`Trace::heap_size`] — the payload's out-of-line bytes.
    heap_size: fn(*const u8) -> usize,
    drop: fn(*mut u8),
    /// The payload's offset within its box — fixed by the header layout (see
    /// [`GcHeader`]), so the walk reads it rather than assuming.
    data_offset: u32,
    /// The payload's type name, for diagnostics (the A2 barrier verifier names
    /// the containers it finds an unrecorded young reference in). A function
    /// pointer because `type_name` is not const-stable.
    name: fn() -> &'static str,
    /// The payload's `TypeId`, for the erased walk's "is this box a `T`?" test.
    /// A type *id* rather than the vtable's own address because two uses of the
    /// `const VTABLE` below need not name one promoted static, so `&VTABLE` is
    /// not a sound identity; `TypeId::of` is.
    type_id: fn() -> std::any::TypeId,
}

/// [`VTable::name`]: the payload's type name.
fn type_name_of<T>() -> &'static str {
    std::any::type_name::<T>()
}

/// [`VTable::type_id`]: the payload's `TypeId`.
fn type_id_of<T: 'static>() -> std::any::TypeId {
    std::any::TypeId::of::<T>()
}

/// The header every box begins with. `repr(C)` and first in [`GcBox`], so a
/// box address is also a header address.
#[repr(C)]
struct GcHeader {
    flags: Cell<u32>,
    /// The box's total arena footprint (header + data, rounded to
    /// [`ARENA_GRANULARITY`]), written once at allocation. The arena walk
    /// steps by it — including across swept slots.
    size: u32,
    vtable: &'static VTable,
}

impl GcHeader {
    #[inline]
    fn is_live(&self) -> bool {
        self.flags.get() & FLAG_LIVE != 0
    }

    #[inline]
    fn set_live(&self, live: bool) {
        let flags = self.flags.get();
        self.flags.set(if live {
            flags | FLAG_LIVE
        } else {
            flags & !FLAG_LIVE
        });
    }

    #[inline]
    fn is_marked(&self) -> bool {
        self.flags.get() & FLAG_MARK != 0
    }

    #[inline]
    fn set_marked(&self, marked: bool) {
        let flags = self.flags.get();
        self.flags.set(if marked {
            flags | FLAG_MARK
        } else {
            flags & !FLAG_MARK
        });
    }

    #[inline]
    fn is_grey(&self) -> bool {
        self.flags.get() & FLAG_GREY != 0
    }

    #[inline]
    fn set_grey(&self, grey: bool) {
        let flags = self.flags.get();
        self.flags.set(if grey {
            flags | FLAG_GREY
        } else {
            flags & !FLAG_GREY
        });
    }

    /// Whether the box is young (allocated since the last collection).
    ///
    /// Read by the write barrier (A2), the debug young-drain check, and tests.
    #[inline]
    fn is_young(&self) -> bool {
        self.flags.get() & FLAG_YOUNG != 0
    }

    #[inline]
    fn is_remembered(&self) -> bool {
        self.flags.get() & FLAG_REMEMBERED != 0
    }

    #[inline]
    fn is_minor_seen(&self) -> bool {
        self.flags.get() & FLAG_MINOR_SEEN != 0
    }

    #[inline]
    fn set_minor_seen(&self, seen: bool) {
        let flags = self.flags.get();
        self.flags.set(if seen {
            flags | FLAG_MINOR_SEEN
        } else {
            flags & !FLAG_MINOR_SEEN
        });
    }

    #[inline]
    fn set_remembered(&self, remembered: bool) {
        let flags = self.flags.get();
        self.flags.set(if remembered {
            flags | FLAG_REMEMBERED
        } else {
            flags & !FLAG_REMEMBERED
        });
    }

    #[inline]
    fn set_young(&self, young: bool) {
        let flags = self.flags.get();
        self.flags.set(if young {
            flags | FLAG_YOUNG
        } else {
            flags & !FLAG_YOUNG
        });
    }

    /// The address of the payload this header belongs to.
    #[inline]
    fn data_ptr(&self, base: *mut GcHeader) -> *mut u8 {
        (base as *mut u8).wrapping_add(self.vtable.data_offset as usize)
    }
}

/// A cell in the GC heap. `T` is unsized only through `dyn Trace`; for a
/// typed `Gc<T>` the box is sized. The header (liveness flags, the box's
/// rounded arena size, the type's vtable) precedes the payload the handle
/// derefs to.
#[repr(C)]
struct GcBox<T: ?Sized + Trace> {
    header: GcHeader,
    data: T,
}

impl<T: Trace> GcBox<T> {
    /// The type's vtable: how the erased walk traces and drops this box.
    const VTABLE: &'static VTable = &VTable {
        trace: |data, visit| {
            // SAFETY: `data` points at this box's `T` payload.
            unsafe { (*data.cast::<T>()).trace(visit) }
        },
        trace_dirty: |data, visit| {
            // SAFETY: as above.
            unsafe { (*data.cast::<T>()).trace_dirty(visit) }
        },
        note_dirty: |data, index| {
            // SAFETY: as above.
            unsafe { (*data.cast::<T>()).note_dirty_slot(index) }
        },
        heap_size: |data| {
            // SAFETY: as above.
            unsafe { (*data.cast::<T>()).heap_size() }
        },
        drop: |data| {
            // SAFETY: `data` points at this box's `T` payload, dropped once
            // by the sweep before the slot is reused.
            unsafe {
                let payload = data.cast::<T>();
                // The payload's own account of its death, taken while it is
                // still whole. Both sweep paths (`collect_minor_inner` and
                // `collect_from_work`) call this slot, so a per-dead-box step
                // cannot be added to one generation and forgotten in the other.
                (*payload).request_finalize();
                if T::DROP_MAY_RELEASE || (*payload).drop_releases_heap() {
                    std::ptr::drop_in_place(payload);
                }
            }
        },
        data_offset: std::mem::offset_of!(GcBox<T>, data) as u32,
        name: type_name_of::<T>,
        type_id: type_id_of::<T>,
    };
}

/// The offset of a boxed value's data within its `GcBox` (the box header
/// precedes the value): the compiled member-cell probe adds this to the
/// NaN-boxing payload's box base to reach the `JsObject`. The header fields
/// are fixed, so the offset is a stable ABI constant.
pub const GCBOX_DATA_OFFSET: usize = std::mem::offset_of!(GcBox<crate::Value>, data);

/// The payload offset of a `JsObject` box and of a `Function` box: they must
/// agree, because a function's payload begins with its `JsObject` and
/// [`Function::object_handle`](crate::function::Function::object_handle) builds
/// an object handle naming the same box.
pub(crate) const JSOBJECT_BOX_DATA_OFFSET: usize =
    std::mem::offset_of!(GcBox<crate::object::JsObject>, data);
pub(crate) const FUNCTION_BOX_DATA_OFFSET: usize =
    std::mem::offset_of!(GcBox<crate::function::Function>, data);

/// The `flags` bit meaning "allocated since the last collection" (A1), at the
/// box's offset 0. The JIT reads it to decide whether an inline heap store
/// needs the A2 write barrier: a young container cannot hold an old->young
/// edge, so it stores inline; an old one bails to the helper, which runs the
/// barrier.
pub const GC_FLAG_YOUNG: u32 = FLAG_YOUNG;

/// A heap handle: a `Copy` pointer into the GC heap. `!Send`/`!Sync` by the
/// raw-pointer marker — a heap is agent-local (workers use separate agents).
/// `T` may be unsized (`dyn HostOps` for host-defined exotics); `Gc::new`
/// requires a sized `T`.
///
/// Equality forwards to the pointee (like `Rc`), so `ValueKind`'s derived
/// `PartialEq` keeps its old semantics: strings compare by content, objects
/// by identity (their `PartialEq` is id-based).
/// The byte offset from a `Gc` box base to the payload the handle derefs to.
///
/// A `Gc<T>` value stores the `GcBox` address; `deref` reaches `T` at
/// `box + gc_payload_offset`. Compiled code that reads a `Gc`-typed field as a
/// raw pointer must add this to reach the `T` the Rust side sees.
pub fn gc_payload_offset<T: Trace>() -> usize {
    std::mem::offset_of!(GcBox<T>, data)
}

pub struct Gc<T: ?Sized + Trace> {
    ptr: NonNull<GcBox<T>>,
    _not_send_sync: std::marker::PhantomData<*mut ()>,
}

impl<T: ?Sized + Trace + PartialEq> PartialEq for Gc<T> {
    fn eq(&self, other: &Gc<T>) -> bool {
        **self == **other
    }
}
impl<T: ?Sized + Trace + Eq> Eq for Gc<T> {}
impl<T: ?Sized + Trace + std::hash::Hash> std::hash::Hash for Gc<T> {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        // Hash the pointee, not the pointer: a handle to an equal value must
        // hash like the value (PropertyKey's derived Hash relies on this).
        (**self).hash(state);
    }
}

impl<T: ?Sized + Trace> Copy for Gc<T> {}
impl<T: ?Sized + Trace> Clone for Gc<T> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<T: ?Sized + Trace> AsRef<T> for Gc<T> {
    fn as_ref(&self) -> &T {
        self
    }
}

impl<T: Trace> Gc<T> {
    /// The erased form, usable as a [`Heap::collect`] root.
    pub fn as_any(self) -> GcAny {
        GcAny(self.ptr.as_ptr() as *mut GcHeader)
    }

    /// Pointer identity, replacing `Rc::ptr_eq` for the migration.
    pub fn ptr_eq(self, other: Gc<T>) -> bool {
        self.ptr == other.ptr
    }
}

impl<T: Trace> Gc<T> {
    /// Allocate a new box in the bump arena. A5.1: replaces the per-box
    /// `Box::new` malloc with a bump + size-classed free-list reuse inside
    /// one heap borrow.
    pub fn new(value: T) -> Gc<T> {
        let size = class_size(size_of::<GcBox<T>>());
        let (gc, stress) = with_alloc_state(|heap, state| {
            let raw = heap.alloc(size, align_of::<GcBox<T>>()) as *mut GcBox<T>;
            // SAFETY: `raw` is a fresh arena slot (bumped or reused) of at
            // least `size` bytes; writing the header + payload initializes
            // the box before any handle can see it.
            unsafe {
                raw.write(GcBox {
                    header: GcHeader {
                        flags: Cell::new(FLAG_LIVE | FLAG_YOUNG),
                        size: size as u32,
                        vtable: GcBox::<T>::VTABLE,
                    },
                    data: value,
                });
            }
            heap.note_alloc(raw as usize, size);
            let stress = note_alloc_in_state(state, size);
            (
                Gc {
                    ptr: unsafe { NonNull::new_unchecked(raw) },
                    _not_send_sync: std::marker::PhantomData,
                },
                stress,
            )
        });
        // GC-2 `--gc-stress`: the fresh box is not yet reachable from any
        // handle the caller holds, so it is passed through as an extra root.
        if stress {
            maybe_stress_collect(gc.as_any());
        }
        // Stage C: a box allocated during an incremental major is grey, so it is
        // traced even if the store that makes it reachable skips the barrier.
        shade(gc.as_any());
        gc
    }

    /// Construct a box at `place` instead of allocating one in the arena.
    ///
    /// This is the seam a foreign collector needs: a `GcInterface`-style
    /// allocator (Ladybird's LibGC, one heap) hands the engine the memory for a
    /// cell and expects it filled. The header written here is this engine's own,
    /// so `GCBOX_DATA_OFFSET` (16 bytes) must equal the host collector's cell
    /// header size for one heap to work without moving every payload.
    ///
    /// A box built this way is *not* part of the arena, which is the whole
    /// point: the engine's sweep never sees it, its minor collection never
    /// traces it, and the host decides when it dies. What the engine still owes
    /// the host is the payload's outgoing edges ([`GcAny::trace`]) and its drop
    /// ([`GcAny::drop_payload`]), both of which run through the box's vtable.
    ///
    /// # Safety
    ///
    /// `place` must point at `size_of::<GcBox<T>>()` writable bytes aligned to
    /// `align_of::<GcBox<T>>()`. The memory must outlive every `Gc` derived from
    /// it, and it must not also be reachable as an arena slot: the host
    /// allocator owns its lifetime, and nothing here records it for collection.
    /// `value` must not reveal the handle before this returns (it cannot: no
    /// handle exists until then).
    pub unsafe fn new_at(place: NonNull<u8>, value: T) -> Gc<T> {
        let size = size_of::<GcBox<T>>();
        let raw = place.as_ptr() as *mut GcBox<T>;
        // SAFETY: the caller guarantees the writable, aligned, owned memory;
        // the header is written before the payload, and no handle can see the
        // box until this returns.
        unsafe {
            raw.write(GcBox {
                header: GcHeader {
                    flags: Cell::new(FLAG_LIVE),
                    size: size as u32,
                    vtable: GcBox::<T>::VTABLE,
                },
                data: value,
            });
            Gc {
                ptr: NonNull::new_unchecked(raw),
                _not_send_sync: std::marker::PhantomData,
            }
        }
    }

    /// Allocate a box and initialize its payload in place. `init` writes the
    /// value directly into the arena slot, so a large payload (the 528B
    /// `JsObject`) skips the stack-temp build + memcpy that `Gc::new` pays —
    /// the hot allocation paths (object literals, construct churn) measured
    /// ~80ns of that copy per allocation. `init` MUST write every field of
    /// `*T` before returning (the slot starts uninitialized); it must not
    /// allocate through the heap (the heap is mutably borrowed here).
    pub fn new_in_place(init: impl FnOnce(*mut T)) -> Gc<T> {
        let size = class_size(size_of::<GcBox<T>>());
        let (gc, stress) = with_alloc_state(|heap, state| {
            let raw = heap.alloc(size, align_of::<GcBox<T>>()) as *mut GcBox<T>;
            // SAFETY: `raw` is a fresh arena slot (bumped or reused) of at
            // least `size` bytes; the header fields are written through raw
            // pointers (no reference over uninitialized memory) and `init`
            // initializes the payload before any handle can see it.
            unsafe {
                let header = std::ptr::addr_of_mut!((*raw).header);
                std::ptr::addr_of_mut!((*header).flags).write(Cell::new(FLAG_LIVE | FLAG_YOUNG));
                std::ptr::addr_of_mut!((*header).size).write(size as u32);
                std::ptr::addr_of_mut!((*header).vtable).write(GcBox::<T>::VTABLE);
                init(std::ptr::addr_of_mut!((*raw).data));
            }
            heap.note_alloc(raw as usize, size);
            let stress = note_alloc_in_state(state, size);
            (
                Gc {
                    ptr: unsafe { NonNull::new_unchecked(raw) },
                    _not_send_sync: std::marker::PhantomData,
                },
                stress,
            )
        });
        if stress {
            maybe_stress_collect(gc.as_any());
        }
        shade(gc.as_any());
        gc
    }

    /// Allocate a box holding `T` plus `tail_bytes` of trailing storage in the
    /// same arena slot: the escape hatch for a payload whose size is a runtime
    /// value (array elements, environment slots, a property run).
    ///
    /// The tail starts at the first `tail_align`-aligned offset after `T`.
    /// `init` writes the payload and receives the tail's address; it runs with
    /// the heap borrowed, so it must not allocate.
    ///
    /// # Safety
    ///
    /// `init` must write every field of `*payload` (the slot starts
    /// uninitialized) and initialize every tail byte that `T::trace` or a
    /// later reader will touch. The header records the slot's total size, so
    /// nothing else knows how much of the tail is live: `T` must decide that
    /// from its own fields, and `trace` must visit exactly those.
    pub unsafe fn with_tail(
        tail_bytes: usize,
        tail_align: usize,
        init: impl FnOnce(*mut T, *mut u8),
    ) -> Self {
        assert!(
            tail_align.is_power_of_two() && tail_align <= ARENA_GRANULARITY,
            "a tail must be aligned within the arena's granularity"
        );
        let payload_offset = std::mem::offset_of!(GcBox<T>, data);
        let tail_offset = align_up(payload_offset + std::mem::size_of::<T>(), tail_align);
        let size = class_size(tail_offset.saturating_add(tail_bytes));
        debug_assert!(
            size <= u32::MAX as usize,
            "a tailed box must fit its header's size field"
        );
        let (gc, stress) = with_alloc_state(|heap, state| {
            let raw = heap.alloc(size, std::mem::align_of::<GcBox<T>>()) as *mut GcBox<T>;
            // SAFETY: `raw` is a fresh arena slot of at least `size` bytes; the
            // header and the caller's `init` write the payload and the tail
            // through raw pointers before any handle can see the box.
            unsafe {
                let header = std::ptr::addr_of_mut!((*raw).header);
                std::ptr::addr_of_mut!((*header).flags).write(Cell::new(FLAG_LIVE | FLAG_YOUNG));
                std::ptr::addr_of_mut!((*header).size).write(size as u32);
                std::ptr::addr_of_mut!((*header).vtable).write(GcBox::<T>::VTABLE);
                init(
                    std::ptr::addr_of_mut!((*raw).data),
                    (raw as *mut u8).add(tail_offset),
                );
            }
            heap.note_alloc(raw as usize, size);
            let stress = note_alloc_in_state(state, size);
            (
                Gc {
                    ptr: unsafe { NonNull::new_unchecked(raw) },
                    _not_send_sync: std::marker::PhantomData,
                },
                stress,
            )
        });
        if stress {
            maybe_stress_collect(gc.as_any());
        }
        shade(gc.as_any());
        gc
    }

    /// The box base address, for NaN-boxing into `Value`'s 44-bit payload.
    pub(crate) fn box_ptr(self) -> usize {
        self.ptr.as_ptr() as usize
    }

    /// A raw pointer to the boxed value, replacing `Rc::as_ptr` (used as an
    /// identity key). Valid while the box is live.
    pub fn as_ptr(self) -> *const T {
        &*self as *const T
    }

    /// Reconstruct a handle from a box base address produced by `box_ptr`.
    ///
    /// SAFETY: `ptr` must be a live `GcBox<T>` in the current thread's heap
    /// (the rooting discipline guarantees this for every encoded value).
    pub(crate) unsafe fn from_box_ptr(ptr: usize) -> Gc<T> {
        // SAFETY (caller): `ptr` is a live `GcBox<T>`; `new_unchecked` trusts
        // the non-null invariant the rooting discipline guarantees.
        unsafe {
            Gc {
                ptr: NonNull::new_unchecked(ptr as *mut GcBox<T>),
                _not_send_sync: std::marker::PhantomData,
            }
        }
    }

    /// The handle to the box that owns `payload` — a reference into a box's
    /// payload, used to build a handle to `self` inside a method (e.g. a
    /// `Map`'s back-pointer to its parent). The offset comes from *this*
    /// type's layout, so it cannot drift when the header changes; never
    /// hardcode it.
    ///
    /// SAFETY: `payload` must be the payload of a live box (a reference
    /// obtained by dereferencing a live handle, not a stack or free value).
    pub(crate) unsafe fn from_payload(payload: &T) -> Gc<T> {
        let base =
            (payload as *const T as usize).wrapping_sub(std::mem::offset_of!(GcBox<T>, data));
        // SAFETY (caller): `payload` lives in a live box, so `base` is that
        // box's address.
        unsafe { Gc::from_box_ptr(base) }
    }
}

impl<T: Trace> Gc<InlineArray<T>> {
    /// Allocate a box whose payload is an [`InlineArray`] with `len` elements
    /// in trailing storage: one arena slot holds the header and the elements
    /// together, so a consumer pays one allocation where a `Vec` (or a
    /// separate element box) would pay two.
    ///
    /// `init` writes each element in place, in index order. It must not
    /// allocate through the heap — the heap is mutably borrowed here — so an
    /// element it returns must be built without one.
    pub fn with_len(len: usize, mut init: impl FnMut(usize) -> T) -> Self {
        assert!(
            std::mem::align_of::<T>() <= std::mem::align_of::<usize>(),
            "an inline element must not out-align a word"
        );
        let element_bytes = len.saturating_mul(std::mem::size_of::<T>());
        // SAFETY: the tail is `len` elements at `ELEMENTS_OFFSET` from the
        // payload (the alignment keeps them there), and `InlineArray`'s own
        // `len` field plus `trace` describe exactly that run.
        unsafe {
            Self::with_tail(
                element_bytes,
                std::mem::align_of::<T>().max(InlineArray::<T>::ELEMENTS_OFFSET),
                |payload, tail| {
                    InlineArray::<T>::write_len(payload, len);
                    for index in 0..len {
                        (tail as *mut T).add(index).write(init(index));
                    }
                },
            )
        }
    }

    /// Allocate an inline array holding a copy of `values`.
    pub fn from_slice(values: &[T]) -> Self
    where
        T: Clone,
    {
        Self::with_len(values.len(), |index| values[index].clone())
    }
}

impl<T: ?Sized + Trace> Deref for Gc<T> {
    type Target = T;
    fn deref(&self) -> &T {
        // The box is kept alive by the rooting discipline (see the module
        // docs): a live handle must be marked at sweep time.
        unsafe { &self.ptr.as_ref().data }
    }
}

impl<T: ?Sized + Trace> DerefMut for Gc<T> {
    fn deref_mut(&mut self) -> &mut T {
        unsafe { &mut self.ptr.as_mut().data }
    }
}

impl<T: Trace> Trace for Gc<T> {
    fn trace(&self, visit: &mut dyn FnMut(GcAny)) {
        visit(self.as_any());
    }
}

impl<T: ?Sized + Trace> fmt::Debug for Gc<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Debug on handles must not require `T: Debug` (derived Debug impls on
        // structs containing handles — Realm, EnvRecord, ... — would break).
        write!(f, "Gc({:p})", self.ptr.as_ptr())
    }
}

impl<T: ?Sized + Trace + fmt::Display> fmt::Display for Gc<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&**self, f)
    }
}

/// Interior mutability for fields inside GC objects. The `RefCell` borrow is
/// only read during tracing (the collector marks; it never mutates payloads).
pub struct GcCell<T> {
    inner: RefCell<T>,
}

impl<T> GcCell<T> {
    pub fn new(value: T) -> GcCell<T> {
        GcCell {
            inner: RefCell::new(value),
        }
    }
}

impl<T: Trace> Trace for GcCell<T> {
    fn trace(&self, visit: &mut dyn FnMut(GcAny)) {
        // `RefCell<T>`'s own trace skips the cell and aborts the sweep when
        // it is mutably borrowed mid-collection (per-allocation
        // `--gc-stress`), instead of panicking.
        self.inner.trace(visit);
    }
}

impl<T> Deref for GcCell<T> {
    type Target = RefCell<T>;
    fn deref(&self) -> &RefCell<T> {
        &self.inner
    }
}

impl<T> DerefMut for GcCell<T> {
    fn deref_mut(&mut self) -> &mut RefCell<T> {
        &mut self.inner
    }
}

impl<T: Trace> Trace for Option<T> {
    fn trace(&self, visit: &mut dyn FnMut(GcAny)) {
        if let Some(value) = self {
            value.trace(visit);
        }
    }

    fn heap_size(&self) -> usize {
        self.as_ref().map_or(0, Trace::heap_size)
    }
}

impl<T: Trace> Trace for Vec<T> {
    fn trace(&self, visit: &mut dyn FnMut(GcAny)) {
        for value in self {
            value.trace(visit);
        }
    }

    fn heap_size(&self) -> usize {
        self.capacity() * std::mem::size_of::<T>()
            + self.iter().map(Trace::heap_size).sum::<usize>()
    }
}

impl<T: Trace> Trace for VecDeque<T> {
    fn trace(&self, visit: &mut dyn FnMut(GcAny)) {
        for value in self {
            value.trace(visit);
        }
    }

    fn heap_size(&self) -> usize {
        self.capacity() * std::mem::size_of::<T>()
            + self.iter().map(Trace::heap_size).sum::<usize>()
    }
}

impl<K: Eq + std::hash::Hash + 'static, V: Trace, S: std::hash::BuildHasher + 'static> Trace
    for HashMap<K, V, S>
{
    fn trace(&self, visit: &mut dyn FnMut(GcAny)) {
        for value in self.values() {
            value.trace(visit);
        }
    }

    fn heap_size(&self) -> usize {
        self.capacity() * (std::mem::size_of::<K>() + std::mem::size_of::<V>())
            + self.values().map(Trace::heap_size).sum::<usize>()
    }
}

impl<T: Trace> Trace for RefCell<T> {
    fn trace(&self, visit: &mut dyn FnMut(GcAny)) {
        // A collection can run mid-mutation (per-allocation `--gc-stress`):
        // a borrowed cell cannot be read without panicking. Skipping it and
        // aborting the sweep (retain everything) is safe — imprecise, never
        // a use-after-free; the collector retries at the next safe point.
        match self.try_borrow() {
            Ok(guard) => guard.trace(visit),
            Err(_) => note_aborted_trace(),
        }
    }

    fn heap_size(&self) -> usize {
        // A borrowed cell reports nothing this instant; the next collection
        // sees it unborrowed.
        self.try_borrow().map_or(0, |value| value.heap_size())
    }
}

impl<T: Trace + Copy> Trace for Cell<T> {
    fn trace(&self, visit: &mut dyn FnMut(GcAny)) {
        // `Cell` carries no borrow state, so the value is always readable
        // mid-collection (unlike `RefCell`, no abort path needed).
        self.get().trace(visit);
    }

    fn heap_size(&self) -> usize {
        self.get().heap_size()
    }
}

impl<T: Trace> Trace for Rc<T> {
    fn trace(&self, visit: &mut dyn FnMut(GcAny)) {
        self.as_ref().trace(visit);
    }

    fn heap_size(&self) -> usize {
        self.as_ref().heap_size()
    }
}

impl Trace for String {
    fn trace(&self, _visit: &mut dyn FnMut(GcAny)) {}

    fn heap_size(&self) -> usize {
        self.capacity()
    }
}

impl<A: Trace, B: Trace> Trace for (A, B) {
    fn trace(&self, visit: &mut dyn FnMut(GcAny)) {
        self.0.trace(visit);
        self.1.trace(visit);
    }
}

impl<A: Trace, B: Trace, C: Trace> Trace for (A, B, C) {
    fn trace(&self, visit: &mut dyn FnMut(GcAny)) {
        self.0.trace(visit);
        self.1.trace(visit);
        self.2.trace(visit);
    }
}

impl<A: Trace, B: Trace, C: Trace, D: Trace> Trace for (A, B, C, D) {
    fn trace(&self, visit: &mut dyn FnMut(GcAny)) {
        self.0.trace(visit);
        self.1.trace(visit);
        self.2.trace(visit);
        self.3.trace(visit);
    }
}

impl<T: Default> Default for GcCell<T> {
    fn default() -> Self {
        GcCell {
            inner: RefCell::new(T::default()),
        }
    }
}

/// The fixed size of an arena chunk (1 MiB). Chunks are appended as the
/// bump grows; each chunk's buffer is a `Box<[u8]>` whose address never
/// moves, so box addresses stay stable across chunk growth.
const ARENA_CHUNK_SIZE: usize = 1 << 20;

/// Stage C: how many arena bytes one incremental sweep slice visits. A slice
/// walks whole chunks (a chunk is 1 MiB by default, larger for a huge box), so
/// the pause is a fixed number of chunk walks rather than the whole arena.
/// Minors are disabled for the whole slice sequence, so a larger slice also
/// shortens the window in which the nursery accrues uncollected; 16 MiB keeps
/// the pause near 10 ms on splay while halving the arena's high-water growth.
const SWEEP_SLICE_BYTES: usize = 16 << 20;

/// The granularity every box's arena footprint is rounded up to. A fixed
/// multiple keeps the bump pointer aligned for any box whose alignment is
/// ≤ this value and makes the arena walk (step by `size`) exact.
const ARENA_GRANULARITY: usize = 16;

/// A contiguous arena chunk: an uninitialized buffer plus a bump pointer.
struct ArenaChunk {
    /// Owns the chunk's memory (never read — boxes are addressed directly).
    #[allow(dead_code)]
    data: Box<[u8]>,
    /// The first box slot (the buffer start, rounded to
    /// [`ARENA_GRANULARITY`]); the arena walk starts here.
    start: usize,
    /// The next allocation offset within the chunk.
    bump: usize,
    /// The last usable address (exclusive).
    end: usize,
}

/// The number of free-list size classes. The first 256 are one per 16-byte
/// rounded size from 16 to 4096 (`size >> 4` indexes them directly). Past
/// 4096 the ladder is geometric — 8192, 16384, … — so a large-box churn (a
/// compiler's emitted buffers, a repeated `ArrayBuffer`) reuses its slots
/// instead of bumping a new chunk per box.
const FREE_CLASSES: usize = 256 + 20;

/// The arena footprint a box of `size` bytes occupies: a 16-byte multiple up
/// to 4096, then the next geometric class. The header records this class size,
/// not the request, because the arena walk steps by it and a free-list slot may
/// only be handed to a request of the same class.
#[inline]
fn class_size(size: usize) -> usize {
    if size <= ARENA_GRANULARITY << 8 {
        return round_up(size, ARENA_GRANULARITY);
    }
    let mut class = ARENA_GRANULARITY << 9;
    while class < size {
        class = class.saturating_mul(2);
    }
    class
}

/// The free-list slot index for a class size, or `None` when the size exceeds
/// the ladder (those boxes' slots are not reclaimed).
#[inline]
fn free_index(size: usize) -> Option<usize> {
    if size <= ARENA_GRANULARITY << 8 {
        return (size >= ARENA_GRANULARITY).then(|| size / ARENA_GRANULARITY - 1);
    }
    let mut class = ARENA_GRANULARITY << 9;
    let mut index = 1 << 8;
    while class < size {
        class <<= 1;
        index += 1;
        if index >= FREE_CLASSES {
            return None;
        }
    }
    (size == class).then_some(index)
}

/// The mark-sweep heap. One per isolate, in a [`HeapState`]; a thread with no
/// isolate entered owns one of its own.
pub struct Heap {
    /// The bump arena backing every box. Boxes live at stable addresses
    /// inside these chunks. A chunk is appended by the bump and released by
    /// [`Heap::release_dead_chunks`] once a sweep leaves it with no live box.
    chunks: Vec<ArenaChunk>,
    /// Chunk indices sorted by `start`, so the arena walk visits boxes in
    /// ascending address order without sorting them per collection (the region
    /// scan's address list must be sorted). Refreshed by `push_chunk` and
    /// rebuilt by `release_dead_chunks` (removing a chunk shifts the indices).
    order: Vec<usize>,
    /// Reclaimed slots by rounded size class (see [`FREE_CLASSES`]): swept
    /// (dead) boxes are reused by `Gc::new` before the bump advances. A box's
    /// slot is never freed individually — the arena keeps the memory, and the
    /// slot cycles through the free list — but a chunk whose every slot is
    /// dead is released whole (and its slots purged from here).
    free: [Vec<usize>; FREE_CLASSES],
    /// Live boxes, maintained by allocation and the sweep. The growth
    /// trigger (`Agent::maybe_collect`) and the leak harness read it.
    live_boxes: usize,
    /// The bytes those live boxes occupy, as the allocator accounts them: a
    /// box's rounded footprint added at allocation and subtracted at the
    /// sweep. [`Heap::live_bytes`] answers the same number by walking the
    /// arena; this is the O(1) form the heap-limit check reads, which cannot
    /// afford the walk.
    live_bytes: usize,
    /// The young cohort (A1): the boxes allocated since the last collection,
    /// in allocation order. A minor collection (A3) enumerates young boxes
    /// from here, so it costs O(young) rather than O(live); a box that
    /// survives a collection is promoted in place and the list is drained.
    young: Vec<usize>,
    /// The young cohort's footprint in bytes, maintained beside it. Pacing on
    /// the cohort's size rather than its length is what keeps a workload of a
    /// few large boxes (a compiler's strings, an array buffer) collectable:
    /// a count-based trigger cannot see them. Reset with the list.
    young_bytes: usize,
    /// `[low, high)` spanning every chunk's allocated slots. A chunk push
    /// widens them; releasing dead chunks recomputes them over the survivors.
    /// Used as the region scan's pre-filter and as the write barrier's
    /// debug-only "is this a box address" check.
    arena_low: usize,
    arena_high: usize,
}

/// Round `n` up to the next multiple of `m` (a power of two).
const fn round_up(n: usize, m: usize) -> usize {
    n.div_ceil(m) * m
}

/// The open-addressed slot for a cohort address in the young cohort's
/// membership table (the region scan's resolver). Box addresses are arena slot
/// addresses (16-byte granularity), so the slot index is the cohort's natural
/// key; the odd multiplier spreads it.
/// The multiplier is the golden-ratio odd constant for the pointer width,
/// because the address is already a `usize`: the 64-bit literal does not fit
/// on wasm32.
#[inline]
fn young_slot(addr: usize, mask: usize) -> usize {
    #[cfg(target_pointer_width = "64")]
    const MUL: usize = 0x9E37_79B9_7F4A_7C15;
    #[cfg(target_pointer_width = "32")]
    const MUL: usize = 0x9E37_79B9;
    (addr >> 4).wrapping_mul(MUL) & mask
}

/// Align `n` up to the next multiple of `m` (a power of two).
const fn align_up(n: usize, m: usize) -> usize {
    (n + m - 1) & !(m - 1)
}

/// A fast non-cryptographic hasher for the box-address maps (GC-5): the
/// addresses are word-aligned and not attacker-controlled, so SipHash's
/// collision resistance is wasted cost on every collection's `by_addr`
/// build and the precise dead set. Cut 66: also the shape-transition maps
/// (`Map::transitions`) and the agent's `ecma_functions` table — their keys
/// (atom ids, function ids) are not attacker-controlled either, and the
/// closure-creation path hashes them per property append / per insert.
/// `ObjectExt`'s lazy property index and the realm's intrinsic registry use it for
/// the same reason: the keys are the engine's own names, hashed per lookup.
#[derive(Default)]
pub struct FxHasher(u64);

impl std::hash::Hasher for FxHasher {
    fn write(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            self.mix(u64::from(byte));
        }
    }
    fn write_u8(&mut self, n: u8) {
        self.mix(u64::from(n));
    }
    fn write_u16(&mut self, n: u16) {
        self.mix(u64::from(n));
    }
    fn write_u32(&mut self, n: u32) {
        self.mix(u64::from(n));
    }
    fn write_u64(&mut self, n: u64) {
        self.mix(n);
    }
    fn write_usize(&mut self, n: usize) {
        self.mix(n as u64);
    }
    fn finish(&self) -> u64 {
        self.0
    }
}

impl FxHasher {
    /// The FxHash round for one whole word. The `Hasher` trait's primitive
    /// methods default to `self.write(&n.to_ne_bytes())` (a byte-at-a-time
    /// loop), which made every derived integer hash — an atom-keyed
    /// `Map::transitions` lookup, a GC address — pay 4-8 rounds for one
    /// integer; the whole-word round is one.
    #[inline]
    fn mix(&mut self, n: u64) {
        self.0 = (self.0.rotate_left(5) ^ n).wrapping_mul(0x51_7c_c1_b7_27_22_0a_95);
    }
}

type AddrMap = std::collections::HashMap<usize, GcAny, std::hash::BuildHasherDefault<FxHasher>>;

type AddrSet = std::collections::HashSet<usize, std::hash::BuildHasherDefault<FxHasher>>;

/// One heap's collector state: the arena and every table the collector needs
/// while it runs.
///
/// The state belongs to the isolate that runs on the heap, not to the thread:
/// an isolate entered on another thread keeps its boxes, its roots and its
/// generation marks with it. [`enter`] installs it for a scope's life; a thread
/// with no isolate entered — the C surfaces and this crate's own tests — uses
/// [`OWN`].
pub struct HeapState {
    heap: RefCell<Heap>,
    alloc_since_collect: Cell<u64>,
    major_growth: Cell<usize>,
    minor_growth: Cell<usize>,
    last_minor_payload: Cell<usize>,
    swept_since_check: Cell<usize>,
    gc_trace: Cell<bool>,
    gc_trace_records: RefCell<Vec<GcTraceRecord>>,
    stress: Cell<bool>,
    stress_collector: RefCell<Option<StressCollector>>,
    collecting: Cell<bool>,
    abort_sweep: Cell<bool>,
    ephemerons: RefCell<Vec<(GcAny, GcAny)>>,
    remembered: RefCell<Vec<usize>>,
    verify_barrier: Cell<bool>,
    verify_minor: Cell<bool>,
    region_scan_young: Cell<bool>,
    collection_gen: Cell<u32>,
    pinned: std::sync::Arc<std::sync::Mutex<Vec<usize>>>,
    root_sources: RefCell<Vec<&'static dyn RootSource>>,
    weak_handles: RefCell<Vec<WeakEntry>>,
    pending_weak_callbacks: RefCell<Vec<Box<dyn FnOnce()>>>,
    pending_weak_second_pass: RefCell<Vec<Box<dyn FnOnce()>>>,
    pending_late_second_pass: RefCell<Vec<Box<dyn FnOnce()>>>,
    next_weak_id: Cell<u64>,
    traced_handles: RefCell<Vec<TracedEntry>>,
    next_traced_id: Cell<u64>,
    traced_root_policy: RefCell<Option<&'static dyn TracedRootPolicy>>,
    pending_traced_resets: RefCell<Vec<Box<dyn FnOnce()>>>,
    /// The heap's side tables by type (see [`with_heap_cell`]). A `Vec` rather
    /// than a map so the state stays `const`-constructible, and because a heap
    /// has only a handful.
    side: RefCell<Vec<(std::any::TypeId, Box<dyn std::any::Any>)>>,
}

impl HeapState {
    /// Whether this heap holds a weak handle. A `WeakHandle` is `!Send` by
    /// construction, so one here means a host still holds a handle bound to
    /// the thread that made it — and the isolate cannot move.
    pub fn has_weak_handles(&self) -> bool {
        !self.weak_handles.borrow().is_empty()
    }

    /// A fresh collector state: an empty arena, every table at its default.
    pub fn new() -> Self {
        // A fresh heap has no boxes for a previous thread-local marking cycle to
        // refer to; drop any stale worklist (an isolate can be entered on a
        // different thread, where this thread-local says nothing about it).
        MARK_ACTIVE.with(|active| active.set(false));
        MARK_WORK.with(|work| work.borrow_mut().clear());
        reset_sweep_state();
        Self {
            heap: RefCell::new(Heap::new()),
            alloc_since_collect: Cell::new(0),
            major_growth: Cell::new(MAJOR_GROWTH_BASE),
            minor_growth: Cell::new(MINOR_GROWTH_BASE),
            last_minor_payload: Cell::new(0),
            swept_since_check: Cell::new(0),
            gc_trace: Cell::new(false),
            gc_trace_records: RefCell::new(Vec::new()),
            stress: Cell::new(false),
            stress_collector: RefCell::new(None),
            collecting: Cell::new(false),
            abort_sweep: Cell::new(false),
            ephemerons: RefCell::new(Vec::new()),
            remembered: RefCell::new(Vec::new()),
            verify_barrier: Cell::new(cfg!(debug_assertions)),
            verify_minor: Cell::new(false),
            region_scan_young: Cell::new(false),
            collection_gen: Cell::new(1),
            pinned: std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
            root_sources: RefCell::new(Vec::new()),
            weak_handles: RefCell::new(Vec::new()),
            pending_weak_callbacks: RefCell::new(Vec::new()),
            pending_weak_second_pass: RefCell::new(Vec::new()),
            pending_late_second_pass: RefCell::new(Vec::new()),
            next_weak_id: Cell::new(1),
            traced_handles: RefCell::new(Vec::new()),
            next_traced_id: Cell::new(1),
            traced_root_policy: RefCell::new(None),
            pending_traced_resets: RefCell::new(Vec::new()),
            side: RefCell::new(Vec::new()),
        }
    }
}

/// Run `body` with this heap's own instance of `T`, creating it with `init` on
/// first use.
///
/// A cache of handles has to live with the heap it caches for: a `Handle` names
/// a box in one arena and means nothing in another, so a thread-local cache that
/// outlived its arena would hand a later isolate a box the sweep already freed.
/// `init` runs while the table is borrowed, so it must not allocate in the arena
/// or re-enter this function.
#[inline]
pub fn with_heap_cell<T: 'static, R>(init: impl FnOnce() -> T, body: impl FnOnce(&T) -> R) -> R {
    with_state(|state| {
        let cell = heap_cell(state, init);
        // SAFETY: the box lives in the state's side table, which outlives this
        // call, and its entries are never removed; a `Box` keeps its pointee's
        // address when the table reallocates.
        body(unsafe { &*cell })
    })
}

/// [`with_heap_cell`] against **this thread's own** state, whatever isolate is
/// entered — the address a drop path uses to release something it registered
/// outside any isolate. `None` once the thread has destroyed that state.
pub fn with_own_heap_cell<T: 'static, R>(
    init: impl FnOnce() -> T,
    body: impl FnOnce(&T) -> R,
) -> Option<R> {
    OWN.try_with(|own| {
        let cell = heap_cell(&own.borrow(), init);
        // SAFETY: as in `with_heap_cell`.
        body(unsafe { &*cell })
    })
    .ok()
}

/// The address of `state`'s cell for `T`, creating it on first use.
fn heap_cell<T: 'static>(state: &HeapState, init: impl FnOnce() -> T) -> *const T {
    let mut side = state.side.borrow_mut();
    let id = std::any::TypeId::of::<T>();
    let index = match side.iter().position(|(cached, _)| *cached == id) {
        Some(index) => index,
        None => {
            side.push((id, Box::new(init())));
            side.len() - 1
        }
    };
    side[index]
        .1
        .downcast_ref::<T>()
        .expect("a heap cell keeps the type it was created with") as *const T
}

/// Whether an isolate's heap is entered on this thread, rather than this
/// thread's own state.
#[inline]
pub fn isolate_entered() -> bool {
    !CURRENT.with(|slot| slot.get()).is_null()
}

impl Default for HeapState {
    fn default() -> Self {
        Self::new()
    }
}

thread_local! {
    /// The state of the heap entered on this thread, or null for none. A
    /// pointer rather than the arena itself: the arena belongs to the isolate,
    /// so a box allocated under it stays valid wherever that isolate is
    /// entered.
    static CURRENT: Cell<*const HeapState> = const { Cell::new(std::ptr::null()) };
    /// What `CURRENT` held before each entry, so a scope's drop restores it —
    /// scopes nest, and one isolate can be entered inside another's.
    static PREVIOUS: RefCell<Vec<*const HeapState>> = const { RefCell::new(Vec::new()) };
    /// The state for a thread with no isolate entered: the C surfaces and this
    /// crate's own tests.
    static OWN: RefCell<HeapState> = RefCell::new(HeapState::new());
}

/// Install `state` as this thread's collector state, remembering what was
/// there.
///
/// # Safety
///
/// `state` must outlive the matching [`leave`] — the caller is a scope that
/// owns the isolate the state belongs to.
pub fn enter(state: *const HeapState) {
    let previous = CURRENT.with(|current| current.replace(state));
    PREVIOUS.with(|stack| stack.borrow_mut().push(previous));
}

/// Undo the innermost [`enter`].
///
/// A scope dropped during thread teardown reaches this after the stack itself
/// has been destroyed; there is nothing left to restore then, and panicking in
/// a drop would abort the process.
pub fn leave() {
    let previous = PREVIOUS
        .try_with(|stack| stack.borrow_mut().pop())
        .ok()
        .flatten()
        .unwrap_or(std::ptr::null());
    CURRENT.with(|current| current.set(previous));
}

thread_local! {
    /// Set while a heap tears its live boxes down (see [`Heap::drop_live_boxes`]).
    /// A payload's `Drop` runs there with `&mut Heap` outstanding and the arena
    /// already moved out of it, so a destructor that read or allocated in the
    /// heap would alias it; [`with_state`] asserts the rule in debug builds.
    static DROPPING: Cell<bool> = const { Cell::new(false) };
}

/// Clears [`DROPPING`] when the teardown walk ends, including on an unwind.
struct DroppingGuard;

impl Drop for DroppingGuard {
    fn drop(&mut self) {
        let _ = DROPPING.try_with(|flag| flag.set(false));
    }
}

impl Drop for Heap {
    fn drop(&mut self) {
        self.drop_live_boxes();
    }
}

impl Heap {
    /// Run every live payload's destructor before the arena is freed.
    ///
    /// Dropping the chunks alone frees the memory regardless: `ArenaChunk::data`
    /// is a `Box<[u8]>`, so a box inside it never runs its `Drop`. Until this
    /// existed, a box still live when its heap went released nothing — the host
    /// memory behind a `BorrowedBlock`-backed `ArrayBuffer` (the v8 facade's
    /// host-memory buffer is the case that found this), a primitive wrapper's
    /// id-keyed table entry, a function's captured chain — unless a *sweep*
    /// happened to run first, which made
    /// `array_buffer::tests::a_buffer_over_host_memory_releases_it_when_the_isolate_goes`
    /// pass or fail on collection timing.
    ///
    /// A destructor must not allocate, collect, or read the heap: the contract
    /// is [`Trace::request_finalize`]'s, and it holds today — `Function` and
    /// `JsObject` push to a thread-local id queue and `BorrowedBlock` calls the
    /// host's deleter, which owns memory and nothing else.
    fn drop_live_boxes(&mut self) {
        if self.chunks.is_empty() {
            return;
        }
        DROPPING.try_with(|flag| flag.set(true)).ok();
        let _guard = DroppingGuard;
        let chunks = std::mem::take(&mut self.chunks);
        for chunk in &chunks {
            let mut addr = chunk.start;
            while addr + std::mem::size_of::<GcHeader>() <= chunk.bump {
                // SAFETY: `[chunk.start, chunk.bump)` is the chunk's allocated
                // range, every slot start in it keeps its rounded size (written
                // at allocation and never cleared by a sweep), and a live
                // slot's payload is initialized.
                unsafe {
                    let header = addr as *mut GcHeader;
                    let size = (*header).size as usize;
                    if size == 0 {
                        debug_assert!(false, "a slot start must keep its size");
                        break;
                    }
                    if (*header).is_live() {
                        (*header).set_live(false);
                        ((*header).vtable.drop)((*header).data_ptr(header));
                    }
                    addr += size;
                }
            }
        }
        // `chunks` frees their memory here, after every payload has been dropped.
    }
}

/// Run `body` against the entered heap's state, or this thread's own when no
/// isolate is entered.
///
/// Takes no borrow of the state itself, so a body that re-enters the collector
/// — a trace callback, a finalizer, a nested scope — is fine: the borrow rules
/// are the individual `RefCell` fields'.
#[inline]
fn with_state<R>(body: impl FnOnce(&HeapState) -> R) -> R {
    debug_assert!(
        !DROPPING.try_with(|flag| flag.get()).unwrap_or(false),
        "a payload's Drop ran while its heap was tearing down: a destructor must \
         not allocate, collect, or read the heap (see `Trace::request_finalize`)"
    );
    let current = CURRENT.with(|slot| slot.get());
    if current.is_null() {
        OWN.with(|own| body(&own.borrow()))
    } else {
        // SAFETY: `enter` installed a pointer to state owned by the isolate
        // whose scope called it, and `leave` removes it before that isolate can
        // be dropped.
        body(unsafe { &*current })
    }
}

/// A per-heap table, named like the `thread_local!` it replaced so the
/// collector's code reads the same.
///
/// `with` hands the body the field itself, so `RefCell`/`Cell` borrows behave
/// exactly as they did against a thread-local — but the table travels with its
/// heap instead of staying on the thread.
macro_rules! per_heap {
    ($(#[$doc:meta])* $name:ident = $accessor:ident => $field:ident: $ty:ty;) => {
        $(#[$doc])*
        static $name: $accessor = $accessor;

        struct $accessor;

        impl $accessor {
            #[inline]
            fn with<R>(&self, body: impl FnOnce(&$ty) -> R) -> R {
                with_state(|state| body(&state.$field))
            }
        }
    };
}

per_heap!(
    /// GC-5: allocations since the last safe-point check — the cheap
    /// mid-script collection trigger. Loop back-edges cannot afford a
    /// live-count read (TLS + RefCell borrow per iteration), so `Gc::new`
    /// bumps this and the back-edge check compares it against
    /// [`ALLOC_BUDGET`] (one TLS read).
    ALLOC_SINCE_COLLECT = AllocSinceCollect => alloc_since_collect: Cell<u64>;
);

/// The old generation may grow to this multiple of the live count a major last
/// saw before the next major runs. `2` is the normal doubling.
const MAJOR_GROWTH_BASE: usize = 2;

/// The multiple used after a major swept nothing: no garbage existed at that
/// instant, so the next one is deferred further out. This is a *factor*, not a
/// latch — an empty sweep still leaves a bound, and a later sweep that reclaims
/// resets it to [`MAJOR_GROWTH_BASE`].
///
/// A latch here is what let a single-script suite grow without bound: Octane
/// `v8-v7` runs every benchmark inside one script, its first safe-point major
/// found an 8.7k-box heap with nothing to free, and the level then stayed off
/// for the rest of the run while every benchmark's promoted garbage piled up
/// (`live` 8.7k -> millions, RSS -> the machine's swap). A growing live set
/// still avoids a mark per doubling, but the heap can never exceed four times
/// the post-major live count.
const MAJOR_GROWTH_AFTER_EMPTY: usize = 4;

per_heap!(
    /// GC-5/A5: the growth factor the major level applies to the live count its
    /// last collection saw. [`MAJOR_GROWTH_BASE`] normally,
    /// [`MAJOR_GROWTH_AFTER_EMPTY`] after a sweep that freed nothing — a major
    /// that swept nothing is pure overhead for a growing live set (a concat
    /// rope keeps every node reachable), but it must stay *bounded* overhead.
    ///
    /// The minor level is gated by its own factor, never by this one: a minor
    /// costs O(young + remembered + the roots' fan-out) rather than O(live), and
    /// its job is to keep the young cohort bounded, so the two levels back off
    /// independently (see [`MINOR_GROWTH`]).
    MAJOR_GROWTH = MajorGrowth => major_growth: Cell<usize>;
);

/// The minor level's base cohort multiple: 1 means "collect at the configured
/// nursery".
const MINOR_GROWTH_BASE: usize = 1;

/// The largest multiple an empty minor may widen the cohort to. A collection
/// whose cohort was entirely live reclaimed nothing, so the next attempt waits
/// for more growth — bounded, because a latch is what lets a growing-live-set
/// loop grow without limit (the same defect the major level had).
const MINOR_GROWTH_MAX: usize = 8;

per_heap!(
    /// A5: the multiple of the nursery a minor waits for before running. It
    /// doubles after a minor that reclaimed nothing, up to [`MINOR_GROWTH_MAX`],
    /// and resets on one that reclaimed. This is what keeps the `string concat`
    /// row (a 100k-node rope, every node reachable) from paying a root walk
    /// every nursery's allocations — but unlike a boolean latch it leaves a
    /// bound. The levels are independent: a backing-off minor does not stall
    /// majors, and a backing-off major does not stall minors.
    MINOR_GROWTH = MinorGrowth => minor_growth: Cell<usize>;
);

per_heap!(
    /// The off-arena payload account (see [`off_heap_payload`]) as it stood at
    /// the last collection. The minor trigger paces on the *growth* since this
    /// value, so a large but stable live payload does not re-arm a minor every
    /// check while a loop that discards large buffers still raises the delta.
    LAST_MINOR_PAYLOAD = LastMinorPayload => last_minor_payload: Cell<usize>;
);

thread_local! {
    /// An O(1) running account of off-arena payload bytes that a collection
    /// trigger paces on. [`Heap::allocated_bytes`] counts only boxes in the
    /// arena; the payload behind a box (notably a dense array's `Vec<Value>`
    /// element buffer) is Rust-heap memory the arena's byte trigger cannot see.
    /// A loop that allocates and discards large element buffers keeps its box
    /// count low, so nothing of the existing triggers fires and the buffers
    /// accumulate (Octane `typescript` was the string analogue; a synthetic
    /// 2 000 x 100 000-element array loop held 1.6 GB of dead buffers).
    ///
    /// `ArraySlots` maintains it (delta on a capacity change, subtract on drop).
    /// It is a pacing signal, not a statistic, and deliberately off the
    /// `with_state` path so a payload's `Drop` — which runs during a sweep with
    /// the heap borrowed — can adjust it.
    static OFF_HEAP_PAYLOAD: Cell<usize> = const { Cell::new(0) };
}

/// Adjust the off-arena payload account by `delta` signed bytes. Saturating and
/// best-effort: a drop during thread teardown leaves nothing to update.
pub fn note_off_heap_payload(delta: isize) {
    if delta == 0 {
        return;
    }
    let _ = OFF_HEAP_PAYLOAD.try_with(|cell| {
        cell.set(cell.get().saturating_add_signed(delta));
    });
}

/// The current off-arena payload account (see [`note_off_heap_payload`]).
pub fn off_heap_payload() -> usize {
    OFF_HEAP_PAYLOAD.try_with(|cell| cell.get()).unwrap_or(0)
}

/// The payload account as of the last collection (see
/// [`LAST_MINOR_PAYLOAD`]).
pub fn last_minor_payload() -> usize {
    LAST_MINOR_PAYLOAD.with(|cell| cell.get())
}

/// Record the current payload account as the baseline for the next minor's
/// growth comparison.
pub fn set_last_minor_payload() {
    LAST_MINOR_PAYLOAD.with(|cell| cell.set(off_heap_payload()));
}

per_heap!(
    /// A6: boxes the sweeps freed since the compiled safe point last asked (see
    /// [`take_swept_since_check`]). Accumulated by both levels' bookkeeping, so
    /// a sweep from any collection path — a compiled safe point, an interpreter
    /// back edge, a job boundary, or a helper's nested call — is seen.
    SWEPT_SINCE_CHECK = SweptSinceCheck => swept_since_check: Cell<usize>;
);

/// The allocation budget that paces safe-point collections (GC-5): after this
/// many **bytes** have been allocated since the last check, the runtime runs its
/// real collection trigger (`Agent::maybe_collect`, which still gates on the
/// live count).
///
/// Bytes, not boxes, because a box's payload is unbounded: a workload that
/// allocates a few 1 MiB strings (or array buffers) would never cross a
/// box-count budget, so the collector would never be asked and the arena would
/// grow unstopped. Octane `typescript` is that shape. What counts is the box's
/// whole arena footprint (header included), so the large boxes pay their way.
///
/// 128 KiB sits inside the range the old 1024-box budget covered (about 69 KiB
/// for a small string box, 440 KiB for a 432-byte `JsObject`), so a small-object
/// loop's check cadence is close to what it was while a large box is caught
/// after one or two allocations. 512 KiB halved the minor count on the compiled
/// safe-point probe; 128 KiB keeps it.
///
/// Compiled loop headers compare the heap's allocation counter against this same
/// value ([`alloc_counter_ptr`]) before calling their safe point, so the two
/// tiers pace collections on one quantity and one budget.
pub const ALLOC_BUDGET: u64 = 128 * 1024;

/// The address of this heap's allocation counter — the value [`Gc::new`] bumps
/// and [`allocation_budget_exceeded`] compares against [`ALLOC_BUDGET`].
///
/// A compiled loop header cannot reach the counter through a thread-local, so
/// it loads the counter's address from the JIT call context once and reads the
/// counter inline. Handing out the interior address is why the counter is a
/// `Cell` field of the heap state rather than a thread-local of its own: the
/// address is stable for as long as the heap is installed.
pub fn alloc_counter_ptr() -> *const u64 {
    ALLOC_SINCE_COLLECT.with(|count| count.as_ptr() as *const u64)
}

/// GC-5/A5: the cheap safe-point check for loop back-edges. Returns true when
/// enough allocations have happened since the last check (the caller then runs
/// its per-level trigger). The counter is reset either way. `#[inline]` so the
/// back-edge check is a TLS read + compare (cross-crate calls are not inlined
/// otherwise). The interval is a plain pacing counter: the *levels* decide what
/// to do with the safe point (see [`major_growth`]), so a backed-off major
/// cannot starve a minor, and vice versa.
#[inline]
pub fn allocation_budget_exceeded() -> bool {
    // Fast path: below the base budget — one TLS read and out (the machinery
    // rows never allocate, so this is the hot shape: counter is 0).
    if ALLOC_SINCE_COLLECT.with(|count| count.get()) < ALLOC_BUDGET {
        return false;
    }
    ALLOC_SINCE_COLLECT.with(|count| count.set(0));
    true
}

/// GC-5/A5: reset the safe-point allocation budget (a script/job boundary —
/// the budget counts allocations since the last trigger or collection, so it
/// must not leak across scripts). Also restores the major level's growth factor
/// after an empty sweep backed it off.
pub fn reset_allocation_budget() {
    ALLOC_SINCE_COLLECT.with(|count| count.set(0));
    MAJOR_GROWTH.with(|growth| growth.set(MAJOR_GROWTH_BASE));
    MINOR_GROWTH.with(|growth| growth.set(MINOR_GROWTH_BASE));
}

/// Restart only the safe-point allocation clock, leaving the growth backoff
/// untouched. An incremental marking slice is a collection step, so the slot
/// between safe points must not stay exhausted; it is not a completed major, so
/// it must not reset the growth factors either.
pub fn reset_allocation_clock() {
    ALLOC_SINCE_COLLECT.with(|count| count.set(0));
}

/// GC-5: record a collection that ran (any path — a script/job boundary, a
/// safe point, or `--gc-stress`): the allocation budget restarts from zero
/// (so it counts allocations since the last collection, never drifting). A
/// collection that swept nothing is pure overhead for a growing live set (a
/// concat rope keeps every node reachable), so the next major waits for more
/// growth; one that reclaimed resets the ordinary doubling.
pub fn note_collection(swept: usize) {
    ALLOC_SINCE_COLLECT.with(|count| count.set(0));
    MAJOR_GROWTH.with(|growth| {
        growth.set(if swept == 0 {
            MAJOR_GROWTH_AFTER_EMPTY
        } else {
            MAJOR_GROWTH_BASE
        })
    });
    SWEPT_SINCE_CHECK.with(|count| count.set(count.get() + swept));
    set_last_minor_payload();
}

/// A5: the multiple of the last major's live count the old generation must grow
/// past before the next major runs (see [`note_collection`]). The caller must
/// consult this before running a major; the minor level never does.
pub fn major_growth() -> usize {
    MAJOR_GROWTH.with(|growth| growth.get())
}

/// A5: the multiple of the nursery the young cohort must reach before a minor
/// runs (see [`note_minor_collection`]).
pub fn minor_growth() -> usize {
    MINOR_GROWTH.with(|growth| growth.get())
}

/// A5.1: the current collection interval's stamp (see [`COLLECTION_GEN`]). A type
/// bounding its dirty slots stores it beside the bound; the collector reads it to
/// tell a live mark from a stale one.
pub fn collection_generation() -> u32 {
    COLLECTION_GEN.with(|stamp| stamp.get())
}

/// A5.1: close the current interval. Called at the end of every collection
/// (including the aborts, which promote every live box, so no box can hold a young
/// child afterwards either).
fn bump_collection_generation() {
    COLLECTION_GEN.with(|stamp| stamp.set(stamp.get().wrapping_add(1)));
}

/// A3: record a minor collection. The pacing restarts so the next trigger is
/// measured from here; the major level is left exactly as it was (a minor that
/// reclaims nothing must not suppress a major). A minor that reclaimed nothing
/// widens the minor level's cohort multiple (bounded by [`MINOR_GROWTH_MAX`])
/// instead of latching the level off, which is what keeps a growing-live-set
/// loop (a concat rope) off the minor path without an unbounded heap.
pub fn note_minor_collection(swept: usize) {
    ALLOC_SINCE_COLLECT.with(|count| count.set(0));
    MINOR_GROWTH.with(|growth| {
        growth.set(if swept == 0 {
            growth.get().saturating_mul(2).min(MINOR_GROWTH_MAX)
        } else {
            MINOR_GROWTH_BASE
        })
    });
    SWEPT_SINCE_CHECK.with(|count| count.set(count.get() + swept));
    set_last_minor_payload();
}

/// A6: the boxes the sweeps freed since the last call, resetting the counter.
/// The compiled safe point flushes its cached call-site records only when this
/// is non-zero — a record caches its callee by payload, so a freed box whose
/// address a later allocation recycles could match it and apply a stale verdict.
/// A collection that freed nothing cannot, and with the nursery pacing minors
/// most budget crossings collect nothing, so the unconditional flush cost a
/// re-probe per crossing for no reason.
pub fn take_swept_since_check() -> usize {
    SWEPT_SINCE_CHECK.with(|count| count.take())
}

/// A5 `--gc-trace`: one collection's counters, printed per collection and
/// accumulated for the CLI's exit summary.
#[derive(Clone, Copy, Debug)]
pub struct GcTraceRecord {
    /// `"minor"` or `"major"`.
    pub level: &'static str,
    pub pause_us: u64,
    pub live_before: usize,
    pub live_after: usize,
    pub swept: usize,
    /// The young cohort when the collection started.
    pub young: usize,
    /// The remembered set when the collection started — the barrier's recorded
    /// old->young edges since the last collection.
    pub remembered: usize,
    /// Stack words the conservative scan examined. Retained in the trace
    /// format for compatibility; the scan is gone, so this is always `0`.
    pub stack_words: usize,
    /// Bytes the live boxes occupy, from the allocator's counter
    /// ([`Heap::allocated_bytes`] — not the O(live) [`Heap::live_bytes`] walk).
    ///
    /// `live_after` counts *boxes*; one box can carry an arbitrarily large
    /// payload (a flat string, an array's element storage), so a heap of a few
    /// thousand boxes can still hold gigabytes. This and [`Self::arena_bytes`]
    /// separate "many boxes" from "big payloads" from "swept slots the arena
    /// never reused".
    pub allocated_bytes: usize,
    /// Bytes the arena has committed (every chunk), including swept slots
    /// waiting on a size-classed free list.
    pub arena_bytes: usize,
}

per_heap!(
    /// A5 `--gc-trace`: one read per collection when off.
    GC_TRACE = GcTrace => gc_trace: Cell<bool>;
);

per_heap!(
    GC_TRACE_RECORDS = GcTraceRecords => gc_trace_records: RefCell<Vec<GcTraceRecord>>;
);

/// A5 `--gc-trace`: enable per-collection telemetry. Zero cost when off (the
/// collectors read one TLS flag and exit).
pub fn set_gc_trace(enabled: bool) {
    GC_TRACE.with(|flag| flag.set(enabled));
}

/// A5: whether collection telemetry is enabled.
pub fn gc_trace_enabled() -> bool {
    GC_TRACE.with(|flag| flag.get())
}

/// A5 `--gc-trace`: take the accumulated records (the CLI's exit summary).
pub fn take_gc_trace_records() -> Vec<GcTraceRecord> {
    GC_TRACE_RECORDS.with(|records| std::mem::take(&mut *records.borrow_mut()))
}

/// A5 `--gc-trace`: print `record` and keep it for the exit summary.
fn record_gc_trace(record: GcTraceRecord) {
    eprintln!(
        "gc-trace\t{}\tpause_us={}\tlive={}->{}\tswept={}\tyoung={}\tremembered={}\tstack_words={}\tbytes={}\tarena={}",
        record.level,
        record.pause_us,
        record.live_before,
        record.live_after,
        record.swept,
        record.young,
        record.remembered,
        record.stack_words,
        record.allocated_bytes,
        record.arena_bytes,
    );
    GC_TRACE_RECORDS.with(|records| records.borrow_mut().push(record));
}

/// The per-collection state A5's telemetry reports, captured before a
/// collection so the record can be emitted after it.
struct GcTraceStart {
    started: std::time::Instant,
    live_before: usize,
    young: usize,
    remembered: usize,
}

impl Heap {
    /// A5: capture the pre-collection state, or `None` when tracing is off (the
    /// only cost on the hot path is one TLS read).
    fn trace_start(&self) -> Option<GcTraceStart> {
        gc_trace_enabled().then(|| GcTraceStart {
            started: std::time::Instant::now(),
            live_before: self.live_boxes,
            young: self.young.len(),
            remembered: REMEMBERED.with(|set| set.borrow().len()),
        })
    }

    /// A5: emit one collection's record.
    fn trace_end(&self, level: &'static str, start: Option<GcTraceStart>, swept: usize) {
        let Some(start) = start else {
            return;
        };
        record_gc_trace(GcTraceRecord {
            level,
            pause_us: start.started.elapsed().as_micros() as u64,
            live_before: start.live_before,
            live_after: self.live_boxes,
            swept,
            young: start.young,
            remembered: start.remembered,
            stack_words: 0,
            allocated_bytes: self.live_bytes,
            arena_bytes: self.committed_bytes(),
        });
    }
}

/// GC-2 `--gc-stress`: collect after every allocation. The collector runs
// from `Gc::new` with the just-created box as an extra root (it is not yet
// reachable from any handle the caller holds). The runtime registers a
// thread-local collector that finds the current agent and collects from its
// roots; outside an agent window (bootstrap) the collector is a no-op.
type StressCollector = Box<dyn Fn(GcAny)>;
per_heap!(
    STRESS = Stress => stress: Cell<bool>;
);

per_heap!(
    STRESS_COLLECTOR = StressSlot => stress_collector: RefCell<Option<StressCollector>>;
);

per_heap!(
    COLLECTING = Collecting => collecting: Cell<bool>;
);

per_heap!(
    /// A traced `RefCell` was mutably borrowed during marking: the sweep
    /// would free boxes the mark could not see, so it is aborted (retain
    /// everything) instead.
    ABORT_SWEEP = AbortSweep => abort_sweep: Cell<bool>;
);

per_heap!(
    /// GC-3: the ephemeron edges (WeakMap key→value, WeakSet element→itself)
    /// registered while tracing the weak tables. A value is only reachable
    /// while its key is reachable from other roots, so the edges are
    /// deferred: the mark phase promotes a value once its key is marked,
    /// iterating to a fixpoint. Valid only during one collection.
    EPHEMERONS = Ephemerons => ephemerons: RefCell<Vec<(GcAny, GcAny)>>;
);

per_heap!(
    /// A2: the remembered set — the addresses of old boxes that may hold a
    /// young reference. Deduplicated by the box's `FLAG_REMEMBERED` bit, so
    /// the barrier needs no hash lookup; drained by every collection.
    REMEMBERED = Remembered => remembered: RefCell<Vec<usize>>;
);

per_heap!(
    /// A2: whether the collector verifies the write barrier's exactness on
    /// every collection (the barrier is only testable while the young bits
    /// are still meaningful, so it runs before the sweep). On by default in
    /// debug builds; the release sweep enables it explicitly.
    VERIFY_BARRIER = VerifyBarrier => verify_barrier: Cell<bool>;
);

per_heap!(
    /// A3: whether a minor collection verifies its own mark with a full
    /// precise mark before sweeping (`--gc-verify`). Off by default: the
    /// verification is O(live) per minor. On, a barrier or generation-rule gap
    /// fails loudly instead of freeing a reachable box.
    VERIFY_MINOR = VerifyMinor => verify_minor: Cell<bool>;
);

per_heap!(
    /// The membership set the enclosing collection's imprecise region scan
    /// needs (see [`scan_regions`]).
    REGION_SCAN_YOUNG = RegionScanYoung => region_scan_young: Cell<bool>;
);

/// Scope marker: the collection driving the current trace is a minor, so
/// [`scan_regions`] resolves words against the young cohort only.
pub struct RegionScanScope {
    previous: bool,
}

impl Drop for RegionScanScope {
    fn drop(&mut self) {
        REGION_SCAN_YOUNG.with(|flag| flag.set(self.previous));
    }
}

/// Declare the current collection a minor for [`scan_regions`]'s benefit; the
/// previous setting is restored when the returned scope drops.
pub fn region_scan_young_only() -> RegionScanScope {
    let previous = REGION_SCAN_YOUNG.with(|flag| flag.replace(true));
    RegionScanScope { previous }
}

/// Precise roots are now the only mode: the conservative native-stack scan
/// has been removed, so every collection traces explicit [`RootScope`] slots,
/// the throw-root table, and the registration tables. This setter is retained
/// so `--precise-roots` and the test262 harness keep their existing command
/// lines; it is a no-op.
pub fn set_precise_roots(_enabled: bool) {}

per_heap!(
    /// A5.1: the current collection interval's stamp. A type that bounds its
    /// dirty slots stamps a mark with it, so a mark from a previous interval
    /// reads as stale — and stale correctly means "no dirty slots", because
    /// every box that survived the last collection had its young children
    /// promoted. Bumped at the end of every collection, including the aborts.
    COLLECTION_GEN = CollectionGen => collection_gen: Cell<u32>;
);

/// Record that a traced `RefCell` was borrowed during marking; the sweep
/// must be aborted.
pub fn note_aborted_trace() {
    ABORT_SWEEP.with(|abort| abort.set(true));
}

/// GC-3: register an ephemeron edge — `value` is reachable only while
/// `key` is reachable from other roots (WeakMap: the value lives while its
/// key does; WeakSet: the element is its own key). The collector marks the
/// value once the key is marked, so a weak table never retains its key.
pub fn note_ephemeron(key: GcAny, value: GcAny) {
    EPHEMERONS.with(|slot| slot.borrow_mut().push((key, value)));
}

/// The registered ephemeron edges, copied out for a fixpoint.
///
/// Copied rather than taken: the minor's weak dead set resolves the edges
/// against its own mark set while a major resolves the same edges against the
/// mark bits, so a fixpoint must leave the registrations in place. Each caller
/// clears the list once no later fixpoint can read it.
fn ephemeron_edges() -> Vec<(GcAny, GcAny)> {
    EPHEMERONS.with(|slot| slot.borrow().clone())
}

/// The edges grouped by their key's box address. A key is one box, so its
/// address is the identity the mark bit (or a mark set) is read through.
fn group_ephemerons(
    edges: Vec<(GcAny, GcAny)>,
) -> std::collections::HashMap<usize, (GcAny, Vec<GcAny>)> {
    let mut by_key = std::collections::HashMap::with_capacity(edges.len());
    for (key, value) in edges {
        by_key
            .entry(key.addr())
            .or_insert_with(|| (key, Vec::new()))
            .1
            .push(value);
    }
    by_key
}

/// Mark the ephemeron values whose key is reachable, to a fixpoint.
///
/// The promotion is a worklist, not a pass per level: an edge is examined when
/// — and only when — its key becomes marked, so the cost is O(edges + boxes
/// promoted). A pass-per-level is O(edges × depth), which is what a
/// 100 000-deep chain (each entry's value holding the next entry's key — a
/// `WeakMap` used as a linked list) turned into minutes: every pass marked one
/// more level and re-scanned every edge.
fn resolve_ephemerons() {
    let mut seen = 0usize;
    loop {
        let edges = ephemeron_edges();
        if edges.len() == seen {
            return;
        }
        seen = edges.len();
        let by_key = group_ephemerons(edges);
        let (mut stack, mut newly) = (Vec::new(), Vec::new());
        // Every box marked so far is a candidate key, and `by_key` holds every
        // key there is, so one pass over it finds each already-marked one.
        for (key, values) in by_key.values() {
            if key.is_marked() {
                stack.extend_from_slice(values);
                drain_marks(&mut stack, &mut newly);
            }
        }
        // A promoted value's children can be other keys, so every box the
        // promotion marked is checked against the same map.
        while let Some(any) = newly.pop() {
            if let Some((_, values)) = by_key.get(&any.addr()) {
                stack.extend_from_slice(values);
                drain_marks(&mut stack, &mut newly);
            }
        }
    }
}

/// [`resolve_ephemerons`] over an explicit mark set instead of the mark bits.
/// The minor's compaction dead set is decided from true heap reachability, so
/// it must not read the mark bits.
fn resolve_precise_ephemerons(marked: &mut AddrSet) {
    let mut seen = 0usize;
    loop {
        let edges = ephemeron_edges();
        if edges.len() == seen {
            return;
        }
        seen = edges.len();
        let by_key = group_ephemerons(edges);
        let (mut stack, mut newly) = (Vec::new(), Vec::new());
        for (key, values) in by_key.values() {
            if marked.contains(&key.addr()) {
                stack.extend_from_slice(values);
                drain_into_set(&mut stack, marked, &mut newly);
            }
        }
        while let Some(any) = newly.pop() {
            if let Some((_, values)) = by_key.get(&any.addr()) {
                stack.extend_from_slice(values);
                drain_into_set(&mut stack, marked, &mut newly);
            }
        }
    }
}

/// Whether a minor counts `any` as reachable: a minor never sweeps an old box,
/// so an old one counts as marked.
fn minor_reachable(any: GcAny) -> bool {
    // SAFETY: an ephemeron end is a live box (the edge was registered while
    // tracing one).
    unsafe { (*any.0).is_marked() || !(*any.0).is_young() }
}

/// Mark and trace everything reachable from `stack`, recording every box newly
/// marked in `newly` so an edge keyed by one of them is examined next.
fn drain_marks(stack: &mut Vec<GcAny>, newly: &mut Vec<GcAny>) {
    while let Some(any) = stack.pop() {
        // SAFETY: an ephemeron value is a live box (the edge was registered
        // while tracing one), and every child a trace yields is live too.
        unsafe {
            if any.is_marked() {
                continue;
            }
            any.set_marked(true);
            newly.push(any);
            any.trace(&mut |child| stack.push(child));
        }
    }
}

/// [`drain_marks`] into the precise mark set.
fn drain_into_set(stack: &mut Vec<GcAny>, marked: &mut AddrSet, newly: &mut Vec<GcAny>) {
    while let Some(any) = stack.pop() {
        if !marked.insert(any.addr()) {
            continue;
        }
        newly.push(any);
        // SAFETY: as in `drain_marks`.
        unsafe {
            any.trace(&mut |child| stack.push(child));
        }
    }
}

/// [`drain_young_work`] recording what it marked, for the minor's ephemeron
/// fixpoint.
fn drain_young_promoted(stack: &mut Vec<GcAny>, newly: &mut Vec<GcAny>) {
    while let Some(any) = stack.pop() {
        // SAFETY: every box here is a live ephemeron value or a child of one.
        unsafe {
            if (*any.0).is_marked() || !(*any.0).is_young() {
                continue;
            }
            (*any.0).set_marked(true);
            newly.push(any);
            any.trace(&mut |child| {
                if (*child.0).is_young() {
                    stack.push(child);
                }
            });
        }
    }
}

/// Enable or disable the A2 write-barrier verifier (see [`VERIFY_BARRIER`]).
/// The release sweep turns it on by flag; debug builds default it on.
pub fn set_verify_barrier(enabled: bool) {
    VERIFY_BARRIER.with(|flag| flag.set(enabled));
}

/// A2: whether the barrier verifier is enabled.
pub fn verify_barrier_enabled() -> bool {
    VERIFY_BARRIER.with(|flag| flag.get())
}

/// A3 `--gc-verify`: enable the minor collection's self-check (see
/// [`VERIFY_MINOR`]).
pub fn set_verify_minor(enabled: bool) {
    VERIFY_MINOR.with(|flag| flag.set(enabled));
}

/// A3: whether the minor collection's self-check is enabled.
pub fn verify_minor_enabled() -> bool {
    VERIFY_MINOR.with(|flag| flag.get())
}

/// The write barrier (A2). Call after storing `value` into a field of the box
/// that owns `target`.
///
/// It records the target when a young value is stored into an *old* box — the
/// only kind of edge a young collection cannot recover on its own — so the
/// collector can trace a handful of old boxes instead of the whole old
/// generation. It imposes no ordering: a store into a young box (the common
/// constructor case) exits on one load.
///
/// Precondition (the caller's rooting discipline): `target` is a reference
/// into a live box's payload, never a stack temporary.
pub fn write_barrier<T: Trace>(target: &T, value: crate::value::Value) {
    let Some(child) = crate::value::Value::encoded_box_address(value.bits()) else {
        return;
    };
    // `encoded_box_address` returns the box of a live heap value.
    remember_if_young(barrier_target(target), GcAny(child as *mut GcHeader), None);
}

/// [`write_barrier`] for a store into a dense array's element `index` (A5.1).
/// It does everything [`write_barrier`] does, and on the old-target path it also
/// reports the slot to the box's type, so a minor can trace just the elements
/// written since the last collection instead of the whole buffer. The slot
/// report rides the branch that already has the box old — a young target cannot
/// hold an old->young edge and exits before either.
pub fn write_barrier_element<T: Trace>(target: &T, value: crate::value::Value, index: u64) {
    let Some(child) = crate::value::Value::encoded_box_address(value.bits()) else {
        return;
    };
    // A slot beyond `u32` would saturate the low-water mark upward and lose
    // elements below it, so it degrades to 0 (trace the whole buffer) — sound,
    // and unreachable for a dense buffer whose indices are bounded by its own
    // length.
    let index = if index > u32::MAX as u64 {
        0
    } else {
        index as u32
    };
    remember_if_young(
        barrier_target(target),
        GcAny(child as *mut GcHeader),
        Some(index),
    );
}

/// [`write_barrier`] for a store whose children are several values or not
/// easily enumerated — a promise record's reaction list, say. Remembering the
/// box is all a minor needs (it traces the whole payload), and the young target
/// path is the same single load.
pub fn write_barrier_box<T: Trace>(target: &T) {
    let addr = barrier_target(target);
    // SAFETY: `barrier_target` names a live box's header.
    unsafe {
        let header = addr.0;
        if (*header).is_young() || (*header).is_remembered() {
            return;
        }
        (*header).set_remembered(true);
        REMEMBERED.with(|slot| slot.borrow_mut().push(addr.addr()));
    }
}

/// [`write_barrier`] for a store of a GC handle — a `Gc<T>`/`Handle<T>` field
/// (`Map::transitions`, `JsObject::prototype`, a captured environment) rather
/// than a `Value`.
pub fn write_barrier_handle<T: Trace, U: Trace>(target: &T, child: Gc<U>) {
    remember_if_young(barrier_target(target), child.as_any(), None);
}

/// The type-erased form of [`write_barrier_handle`], for an edge stored as a
/// raw box address or inside a `Cell` (a closure's [[Environment]] and
/// [[HomeObject]]). An old box receiving a young child must join the
/// remembered set or a minor will not walk the edge and will sweep the child.
pub fn write_barrier_any<T: Trace>(target: &T, child: GcAny) {
    remember_if_young(barrier_target(target), child, None);
}

/// [`write_barrier_any`] when the target box is already named by its
/// type-erased address — a payload that keeps a self-reference to its owning
/// box for the barrier (a field cannot name the box's concrete `T`).
pub fn write_barrier_owner(target: GcAny, child: GcAny) {
    remember_if_young(target, child, None);
}

/// The box that owns `target`. The caller's rooting discipline guarantees
/// `target` is a live box payload.
#[inline]
fn barrier_target<T: Trace>(target: &T) -> GcAny {
    let addr = (target as *const T as usize).wrapping_sub(std::mem::offset_of!(GcBox<T>, data));
    // A misused call site (a stack temporary) would compute a bogus box and
    // read unrelated flags. Catch it in the test suite; the check is two
    // compares and only in debug builds.
    #[cfg(debug_assertions)]
    debug_assert!(
        with_heap(|heap| heap.owns(addr)),
        "the write barrier target must reference a live box payload"
    );
    // `addr` is a live box's header, per the precondition.
    GcAny(addr as *mut GcHeader)
}

// The incremental major's mark state (stage C). The worklist holds grey box
// base addresses; the write barrier shades a white value stored while a cycle
// is active. Per thread, like the remembered set it complements.
thread_local! {
    static MARK_ACTIVE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static MARK_WORK: RefCell<Vec<usize>> = const { RefCell::new(Vec::new()) };
}

/// Whether an incremental major marking cycle is in progress. A minor must not
/// run while one is: it would sweep a white young box the major has not reached
/// yet.
pub fn marking_active() -> bool {
    MARK_ACTIVE.with(|active| active.get())
}

// The incremental major's *sweep* phase: after the mark drains, the arena is
// swept over successive safe points instead of in one O(live) pause. The
// accumulated swept addresses are kept here until the last slice, which is when
// weak handles, the young cohort and the free chunks are finalized.
thread_local! {
    static SWEEP_ACTIVE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static SWEEP_CURSOR: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static SWEEP_SWEPT: RefCell<Vec<usize>> = const { RefCell::new(Vec::new()) };
}

/// Whether an incremental major's sweep phase is in progress.
pub fn sweeping_active() -> bool {
    SWEEP_ACTIVE.with(|active| active.get())
}

fn reset_sweep_state() {
    SWEEP_ACTIVE.with(|active| active.set(false));
    SWEEP_CURSOR.with(|cursor| cursor.set(0));
    SWEEP_SWEPT.with(|swept| swept.borrow_mut().clear());
}

/// Grey `any` for the incremental major, unless it is already marked or grey.
#[inline]
fn shade(any: GcAny) {
    if !MARK_ACTIVE.with(|active| active.get()) {
        return;
    }
    // SAFETY: every shaded box is a live box (a root or a traced child).
    unsafe {
        let header = any.0;
        if !(*header).is_live() || (*header).is_marked() || (*header).is_grey() {
            return;
        }
        (*header).set_grey(true);
        MARK_WORK.with(|work| work.borrow_mut().push(any.addr()));
    }
}

/// A5.1: whether `value` is a heap reference whose box is young. Read by the
/// dirty-bound assertion (verify mode only).
pub fn value_box_is_young(value: crate::value::Value) -> bool {
    let Some(addr) = crate::value::Value::encoded_box_address(value.bits()) else {
        return false;
    };
    // SAFETY: `encoded_box_address` yields the box of a live heap value.
    unsafe { (*(addr as *mut GcHeader)).is_young() }
}

/// Record `target` when `child` is young and `target` is old, and report the
/// dirty slot (A5.1) on that same path when the caller supplies one.
#[inline]
fn remember_if_young(target: GcAny, child: GcAny, dirty: Option<u32>) {
    // Stage C: a store during an incremental major must shade a white child
    // even when the target is young — the tricolor invariant is about the
    // mark, not the generation. `shade` is a single thread-local check when no
    // cycle is running.
    shade(child);
    // SAFETY: both are live boxes (the rooting discipline).
    unsafe {
        let header = target.0;
        // Fast path: a young target cannot hold an old->young edge, and the
        // hot shape is a constructor populating `this` — one load and a
        // not-taken branch.
        if (*header).is_young() {
            return;
        }
        if !(*child.0).is_young() {
            return;
        }
        // A5.1: the low-water mark is noted here rather than at the call site so
        // the hot young-target path above never pays for it, and so a site
        // cannot report a slot without also recording the edge (the two are what
        // a minor needs together).
        if let Some(index) = dirty {
            ((*header).vtable.note_dirty)((*header).data_ptr(target.0), index);
        }
        // The header bit is the dedup: an already-remembered box needs no
        // second entry, and no collector state is touched here.
        if !(*header).is_remembered() {
            (*header).set_remembered(true);
            REMEMBERED.with(|slot| slot.borrow_mut().push(target.addr()));
        }
    }
}

/// A2: whether any box is currently remembered (nothing is, immediately after
/// a collection — the whole heap is old then).
pub fn remembered_count() -> usize {
    REMEMBERED.with(|slot| slot.borrow().len())
}

/// Enable the per-allocation stress collector. `collect` receives the fresh
/// box of every allocation so it can be rooted through the collection.
pub fn enable_stress_collector(collect: StressCollector) {
    STRESS.with(|stress| stress.set(true));
    STRESS_COLLECTOR.with(|slot| *slot.borrow_mut() = Some(collect));
}

/// Disable the per-allocation stress collector.
pub fn disable_stress_collector() {
    STRESS.with(|stress| stress.set(false));
    STRESS_COLLECTOR.with(|slot| *slot.borrow_mut() = None);
}

/// Run the stress collector after an allocation (GC-2). No-op when stress is
/// off, when no collector is registered (outside an agent window), or when a
/// collection is already running (the mark/sweep must not re-enter itself).
fn maybe_stress_collect(fresh: GcAny) {
    if !STRESS.with(|stress| stress.get()) || COLLECTING.with(|collecting| collecting.get()) {
        return;
    }
    COLLECTING.with(|collecting| collecting.set(true));
    STRESS_COLLECTOR.with(|slot| {
        if let Some(collect) = &*slot.borrow() {
            collect(fresh);
        }
    });
    COLLECTING.with(|collecting| collecting.set(false));
}

/// Drain a young mark work list (A3): mark each young box once and push its
/// young children. An old box in the list is skipped untouched — its young
/// children are the remembered set's job, and the minor never sets an old mark
/// bit.
fn drain_young_work(work: &mut Vec<GcAny>) {
    while let Some(any) = work.pop() {
        // SAFETY: every `GcAny` in `work` is a live box (a root, a
        // remembered-set entry, or a traced child); the mark bit breaks
        // cycles.
        unsafe {
            if (*any.0).is_marked() || !(*any.0).is_young() {
                continue;
            }
            (*any.0).set_marked(true);
            any.trace(&mut |child| {
                if (*child.0).is_young() {
                    work.push(child);
                }
            });
        }
    }
}

/// Conservatively scan heap regions (the opaque job-closure boxes) for box
/// addresses and encoded `Value` payloads, visiting every live box found
/// (GC-2). A `Box<dyn FnOnce>` job closure holds its captured `Value`s as
/// raw bytes that no precise `Trace` can reach; scanning the closure's
/// allocation roots those captures. Imprecise by design: it may retain
/// garbage, never frees a live box.
///
/// The membership set is the one the enclosing collection needs, not the whole
/// heap. A minor needs the young cohort alone: an old box named here is not
/// swept, and a young child stored into it was recorded by the write barrier
/// (the remembered set) at the store, so the minor's own seeding covers it. A
/// major sweeps both generations and needs every live box. Building the young
/// set is O(young) from the cohort list; the major's is the arena walk.
///
/// This used to build a hash map over every live box for both generations.
/// On the promise-churn row (a job queue that retains everything it names) that
/// map was 56% of every minor's pause, rebuilt 441 times for a cohort of 1035
/// against 275k live boxes.
pub fn scan_regions(regions: &[(*const u8, usize)], visit: &mut dyn FnMut(GcAny)) {
    with_state(|state| {
        let heap = state.heap.borrow();
        if state.region_scan_young.get() {
            heap.scan_regions_young(regions, visit);
        } else {
            heap.scan_regions_all(regions, visit);
        }
    });
}

/// Run `f` with the entered heap, or this thread's own when no isolate is
/// entered.
pub fn with_heap<R>(f: impl FnOnce(&Heap) -> R) -> R {
    with_state(|state| f(&state.heap.borrow()))
}

/// Run `f` with mutable access to the entered heap.
pub fn with_heap_mut<R>(f: impl FnOnce(&mut Heap) -> R) -> R {
    with_state(|state| f(&mut state.heap.borrow_mut()))
}

/// The per-allocation bookkeeping, done on the state the allocation already
/// borrowed: bump the safe-point pacing counter by the box's footprint and
/// report whether this box has to go through the `--gc-stress` collector
/// (GC-2). Both used to be separate thread-local round trips — `Gc::new` is the
/// hottest function in the engine, and the stress check was a whole round trip
/// per box to learn "off".
fn note_alloc_in_state(state: &HeapState, size: usize) -> bool {
    state
        .alloc_since_collect
        .set(state.alloc_since_collect.get() + size as u64);
    state.stress.get() && !state.collecting.get()
}

/// [`with_heap_mut`] plus the heap's collector state, for the allocation path.
///
/// A box's creation has to bump the pacing counter and consult the
/// `--gc-stress` flag, which live on the state next to the arena. Reaching them
/// through their own accessors cost two more thread-local round trips per box —
/// `Gc::new` is the hottest function in the engine, so the allocation paths take
/// the arena and the state from one lookup instead.
fn with_alloc_state<R>(f: impl FnOnce(&mut Heap, &HeapState) -> R) -> R {
    with_state(|state| f(&mut state.heap.borrow_mut(), state))
}

per_heap!(
    /// The boxes a host pinned in this heap, shared with the pins that hold
    /// them (a [`Pin`] keeps the list itself alive, so releasing a pin whose
    /// heap is already gone touches nothing freed).
    ///
    /// Addresses rather than `GcAny`, and a mutex rather than a `RefCell`: a
    /// `Global` is `Send`, so its pin may be dropped on a thread that is not
    /// running the isolate while the isolate's own thread marks. Nothing here
    /// dereferences a box — the list is a set of addresses both sides only
    /// compare and copy.
    PINNED = Pinned => pinned: std::sync::Arc<std::sync::Mutex<Vec<usize>>>;
);

/// A pin: the value it names is a root of every collection until it is dropped.
///
/// This is what makes a handle stored outside every traced root table safe. A
/// [`RootScope`] covers a Rust local for a lexical window, and a [`RootSource`]
/// covers a registered table; a handle in an unregistered host structure has
/// neither, so without a pin a collection can free the box and let its address
/// be reused, and the handle then silently aliases whatever took the slot.
pub struct Pin {
    any: Option<GcAny>,
    /// The pinned list this pin joined, held strongly.
    ///
    /// The pin is released through the list it was pushed into, not through
    /// whichever heap is entered when it drops: a host's persistent handle
    /// outlives the entry it was taken under, and releasing through a different
    /// heap would leave the box rooted while its own heap never hears about the
    /// drop. Holding the list (rather than the heap that owns it) also means a
    /// pin that outlives its isolate touches nothing freed.
    pinned: std::sync::Arc<std::sync::Mutex<Vec<usize>>>,
}

impl std::fmt::Debug for Pin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.any {
            Some(any) => write!(f, "Pin({:#x})", any.addr()),
            None => f.write_str("Pin(none)"),
        }
    }
}

impl Drop for Pin {
    fn drop(&mut self) {
        let Some(any) = self.any else {
            return;
        };
        let mut pinned = lock_pins(&self.pinned);
        if let Some(index) = pinned.iter().position(|&held| held == any.addr()) {
            pinned.remove(index);
        }
    }
}

/// Keep `value`, and everything it reaches, alive until the returned pin is
/// dropped.
///
/// Pinning a value that holds no heap box (a number, `undefined`, a boolean)
/// roots nothing and still returns a pin, so a caller never has to test first.
pub fn pin(value: crate::value::Value) -> Pin {
    let any = crate::value::Value::encoded_box_address(value.bits())
        .map(|addr| GcAny(addr as *mut GcHeader));
    let pinned = with_state(|state| std::sync::Arc::clone(&state.pinned));
    if let Some(any) = any {
        lock_pins(&pinned).push(any.addr());
    }
    Pin { any, pinned }
}

/// The pinned list's guard. A panic while it is held poisons it, and a pin
/// still has to be released: the list holds addresses, so recovering the data
/// is always sound.
fn lock_pins(pinned: &std::sync::Mutex<Vec<usize>>) -> std::sync::MutexGuard<'_, Vec<usize>> {
    pinned
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Keep the box `handle` names, and everything it reaches, alive until the
/// returned pin is dropped — the handle form of [`pin`], for a rooted object
/// that no language value names (a module record).
pub fn pin_handle<T: Trace>(handle: crate::handle::Handle<T>) -> Pin {
    let any = handle.as_any();
    let pinned = with_state(|state| std::sync::Arc::clone(&state.pinned));
    lock_pins(&pinned).push(any.addr());
    Pin {
        any: Some(any),
        pinned,
    }
}

/// A source of precise roots the collector consults at every collection.
///
/// A handle table that lives outside the heap — a C surface's thread-local
/// tables, most of all — keeps its boxes alive through this, without the engine
/// having to own the table: the source reports the boxes it holds and the mark
/// starts from them like from any other root. A source must not call back into
/// the registry, and must not allocate in the arena, because it runs while a
/// collection is starting.
pub trait RootSource {
    /// Report the boxes this source holds, as roots.
    fn roots(&self, visit: &mut dyn FnMut(GcAny));
}

per_heap!(
    /// The root sources registered for this heap, in registration order. A
    /// `Value` is neither `Send` nor `Sync`, so a source's data belongs to the
    /// heap it roots, and the registry travels with that heap: a worker's
    /// tables root the isolate they were entered under, and nothing else.
    ROOT_SOURCES = RootSources => root_sources: RefCell<Vec<&'static dyn RootSource>>;
);

/// Register `source` as a source of precise roots for the entered heap.
///
/// Registering the same source twice is a no-op, so a table can register at
/// first use without having to remember whether it already did.
pub fn register_root_source(source: &'static dyn RootSource) {
    ROOT_SOURCES.with(|sources| {
        let mut sources = sources.borrow_mut();
        if sources
            .iter()
            .any(|registered| std::ptr::eq(*registered, source))
        {
            return;
        }
        sources.push(source);
    });
}

/// The generation a collection collected.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum GcGeneration {
    /// A young-only collection ([`Heap::collect_minor`] and its
    /// weak-compaction sibling).
    Minor,
    /// A whole-heap collection ([`Heap::collect`] and its siblings).
    Major,
}

/// Host code that observes a collection around it.
///
/// A [`RootSource`] is *read* while a collection starts and may not allocate
/// there; an observer is *run* at the collection's boundaries, so it may
/// allocate and run host code — which is what a host timing a pause does.
/// Registered per agent (the runtime's `Agent::add_collection_observer`), not per
/// thread: the agent that collected runs its own observations, in registration
/// order, with the generation. The list is taken out for the duration of a
/// collection, so a nested one (or an observer that collects) runs none.
pub trait GcObserver: 'static {
    /// Before the collection's mark starts.
    fn prologue(&self, generation: GcGeneration);

    /// After the collection's sweep.
    fn epilogue(&self, generation: GcGeneration);
}

// Addresses swept while the barrier verifier is on, so a miss can distinguish
// a genuinely young child from a dangling slot whose address was reused. Debug
// instrumentation only: empty and untouched with the verifier off.
thread_local! {
    static FREED_ADDRS: RefCell<Vec<usize>> = const { RefCell::new(Vec::new()) };
}

fn note_freed(addr: usize) {
    if verify_barrier_enabled() {
        FREED_ADDRS.with(|freed| {
            let mut freed = freed.borrow_mut();
            // A probe, not a ledger: keep it bounded.
            if freed.len() >= 16384 {
                freed.clear();
            }
            freed.push(addr);
        });
    }
}

fn was_freed(addr: usize) -> bool {
    FREED_ADDRS.with(|freed| freed.borrow().contains(&addr))
}

/// The precise roots for a collection: the caller's, plus every pin, plus
/// everything a registered [`RootSource`] holds, plus every live
/// [`RootScope`]'s slots.
///
/// Every collection entry point seeds its mark through this, so neither a pin
/// nor a registered table nor a scope root can be lost by taking a path that
/// collects.
fn pinned_roots(roots: &[GcAny]) -> Vec<GcAny> {
    // The host may disown a traced reference between collections. Ask before
    // marking, so a disowned reference cannot root its value in this one.
    prune_unrooted_traced_handles();
    let mut all = roots.to_vec();
    PINNED.with(|pinned| {
        all.extend(
            lock_pins(pinned)
                .iter()
                .map(|&addr| GcAny(addr as *mut GcHeader)),
        )
    });
    ROOT_SOURCES.with(|sources| {
        for source in sources.borrow().iter() {
            source.roots(&mut |any| all.push(any));
        }
    });
    ROOT_SCOPE_SLOTS.with(|slots| all.extend(slots.borrow().iter().copied()));
    // A thrown value a `JsError` carries lives in a Rust local across
    // allocating frames, so trace the throw-root table like any other root.
    THROW_ROOTS.with(|roots| {
        for &(bits, _) in roots.borrow().iter() {
            crate::value::Value::from_bits(bits).trace(&mut |any| all.push(any));
        }
    });
    all
}

// The explicit roots a `RootScope` holds are stored per thread: a scope is
// stack-scoped, and the collector traces the slots rather than a pointer to
// the scope (which could move with the Rust stack frame).
thread_local! {
    static ROOT_SCOPE_SLOTS: RefCell<Vec<GcAny>> = const { RefCell::new(Vec::new()) };
}

/// An explicit root for a box a runtime function holds across an allocation.
///
/// The collector traces these slots on every collection; with the conservative
/// native-stack scan gone, a `RootScope` (or a registered root source) is the
/// only thing that keeps a Rust-local handle alive.
///
/// A scope is a stack of slots: dropping it truncates back to its start, so
/// nested scopes restore the previous depth exactly. It is thread-local and
/// `!Send`, matching the collector's thread affinity.
pub struct RootScope {
    base: usize,
    _not_send: std::marker::PhantomData<*const ()>,
}

impl RootScope {
    pub fn new() -> Self {
        Self {
            base: ROOT_SCOPE_SLOTS.with(|slots| slots.borrow().len()),
            _not_send: std::marker::PhantomData,
        }
    }

    /// Root every box `value` traces — a `Value`, a `Gc<T>`/`Handle<T>`, an
    /// iterator record, anything the collector follows. The value itself stays
    /// a plain `Copy`/borrowed value: the heap does not move boxes, so only
    /// reachability needs registering.
    pub fn root<T: Trace + ?Sized>(&mut self, value: &T) {
        ROOT_SCOPE_SLOTS.with(|slots| {
            let mut slots = slots.borrow_mut();
            value.trace(&mut |any| slots.push(any));
        });
    }

    /// Root every box a `Value` points at until the scope drops.
    pub fn root_value(&mut self, value: crate::value::Value) {
        self.root(&value);
    }

    /// Root every box each value in `values` points at, in one slots borrow.
    /// Use this for a slice a call site holds across an allocating call (a
    /// freshly built `Vec<Value>` handed to a constructor).
    pub fn root_slice(&mut self, values: &[crate::value::Value]) {
        ROOT_SCOPE_SLOTS.with(|slots| {
            let mut slots = slots.borrow_mut();
            for value in values {
                value.trace(&mut |any| slots.push(any));
            }
        });
    }

    /// Root a box handle directly (a `Gc<T>`/`Handle<T>`).
    pub fn root_box<T: Trace>(&mut self, value: Gc<T>) {
        self.root(&value);
    }
}

impl Default for RootScope {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for RootScope {
    fn drop(&mut self) {
        ROOT_SCOPE_SLOTS.with(|slots| slots.borrow_mut().truncate(self.base));
    }
}

/// The precise roots a [`RootScope`] holds, for the collector (called from
/// [`pinned_roots`]).
pub fn trace_root_scopes(visit: &mut dyn FnMut(GcAny)) {
    ROOT_SCOPE_SLOTS.with(|slots| {
        for &any in slots.borrow().iter() {
            visit(any);
        }
    });
}

// Thrown values a `JsError` carries across a Rust `Result` boundary, keyed by
// encoded bits with a reference count (an error is `Clone`). Unlike a
// `RootScope`, an error's lifetime is not a lexical scope, so the collector
// traces these until the last clone is dropped. Only heap values are entries;
// a `throw 42` needs no root.
thread_local! {
    static THROW_ROOTS: RefCell<Vec<(u64, usize)>> = const { RefCell::new(Vec::new()) };
}

/// Root a thrown value carried by a [`crate::error::JsError`] until the error
/// (and every clone of it) is dropped. A `JsError` crosses allocating Rust
/// frames before a host reads it, so the value must be collector-visible.
pub fn root_throw_value(value: crate::value::Value) {
    let bits = value.bits();
    if crate::value::Value::encoded_box_address(bits).is_none() {
        return;
    }
    THROW_ROOTS.with(|roots| {
        if let Ok(mut roots) = roots.try_borrow_mut() {
            if let Some(entry) = roots.iter_mut().find(|(existing, _)| *existing == bits) {
                entry.1 += 1;
            } else {
                roots.push((bits, 1));
            }
        }
    });
}

/// Drop one reference to a thrown value rooted by [`root_throw_value`].
///
/// The matching release must run unconditionally: a value rooted by an error
/// that is still alive has to leave the table when its last clone drops.
pub fn unroot_throw_value(value: crate::value::Value) {
    let bits = value.bits();
    if crate::value::Value::encoded_box_address(bits).is_none() {
        return;
    }
    THROW_ROOTS.with(|roots| {
        if let Ok(mut roots) = roots.try_borrow_mut()
            && let Some(index) = roots.iter().position(|(existing, _)| *existing == bits)
        {
            if roots[index].1 <= 1 {
                roots.swap_remove(index);
            } else {
                roots[index].1 -= 1;
            }
        }
    });
}

/// The refcounted, non-lexical sibling of [`RootScope`]: keep a value that lives
/// only in a Rust heap buffer alive across an allocation until the matching
/// [`unroot_keep_alive`]. It shares the table with [`root_throw_value`]; use it
/// where a `RootScope` cannot (a buffer whose lifetime is not a stack scope, so
/// LIFO slot release would be wrong).
pub fn root_keep_alive(value: crate::value::Value) {
    root_throw_value(value);
}

/// Release one reference taken by [`root_keep_alive`].
pub fn unroot_keep_alive(value: crate::value::Value) {
    unroot_throw_value(value);
}

impl Default for Heap {
    fn default() -> Self {
        Heap::new()
    }
}

per_heap!(
    /// The weak handles this heap holds.
    ///
    /// Deliberately **not** a root source and not traced: a weak handle is the
    /// one thing that must not keep its value alive, so the table holds a `Value`
    /// the collector cannot see (nothing traces the heap's side tables), and the
    /// sweep is what tells the entry its value is gone.
    WEAK_HANDLES = WeakHandles => weak_handles: RefCell<Vec<WeakEntry>>;
);

per_heap!(
    /// The death callbacks the sweeps since the last drain queued.
    PENDING_WEAK_CALLBACKS = PendingWeakCallbacks =>
        pending_weak_callbacks: RefCell<Vec<Box<dyn FnOnce()>>>;
);

per_heap!(
    NEXT_WEAK_ID = NextWeakId => next_weak_id: Cell<u64>;
);

struct WeakEntry {
    id: u64,
    /// The softly-held value; `None` once a sweep has taken its box.
    value: Option<crate::value::Value>,
    callback: Option<Box<dyn FnOnce()>>,
    /// The guaranteed pass: V8's `SetSecondPassCallback`, queued by the same
    /// sweep and drained after every first pass. It runs even if the first pass
    /// cleared the handle, which is the whole point of a guaranteed finalizer.
    second_pass: Option<Box<dyn FnOnce()>>,
}

/// A weak handle: it does not keep its value alive, and the collector decides
/// when it is empty.
///
/// The value is held out of every trace and every root, so the only thing that
/// can make the entry empty is the sweep that freed the value's box — which is
/// the conservative verdict on "this slot is reclaimed", and is why a handle
/// never reports a *live* value as gone. (The `WeakRef` machinery additionally
/// uses the precise mark so a stale stack word cannot *keep a target alive*;
/// for a handle that question is the other way round — being conservative there
/// keeps a real value reportable, which is sound, and the eager answer buys
/// nothing a caller can observe.)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WeakHandle {
    id: u64,
    /// `!Send`/`!Sync`: the registry lives in the heap's state, which a handle
    /// belongs to, so a handle is valid only while that state is entered.
    _thread: std::marker::PhantomData<*const ()>,
}

impl WeakHandle {
    /// The handle's identity, stable for its lifetime.
    pub fn id(self) -> u64 {
        self.id
    }
}

/// Hold `value` weakly: the value stays alive only if something else keeps it,
/// and the handle answers `None` once a sweep has taken its box.
pub fn weak_new(value: crate::value::Value) -> WeakHandle {
    let id = NEXT_WEAK_ID.with(|next| {
        let id = next.get();
        next.set(id.wrapping_add(1));
        id
    });
    WEAK_HANDLES.with(|handles| {
        handles.borrow_mut().push(WeakEntry {
            id,
            value: Some(value),
            callback: None,
            second_pass: None,
        });
    });
    WeakHandle {
        id,
        _thread: std::marker::PhantomData,
    }
}

/// The value `handle` names, or `None` once a sweep has taken it.
pub fn weak_get(handle: WeakHandle) -> Option<crate::value::Value> {
    WEAK_HANDLES.with(|handles| {
        handles
            .borrow()
            .iter()
            .find(|entry| entry.id == handle.id)
            .and_then(|entry| entry.value)
    })
}

/// Release `handle` and drop its entry: the value is not touched, and a handle
/// that was already empty stays empty. What a host does when it is done watching.
pub fn weak_clear(handle: WeakHandle) {
    WEAK_HANDLES.with(|handles| {
        handles.borrow_mut().retain(|entry| entry.id != handle.id);
    });
}

/// Ask to be told, once, when `handle` becomes empty — after the collection that
/// took the value, outside it, and with the handle already empty (so a callback
/// cannot resurrect what it is told about). Registering twice replaces the first.
pub fn weak_set_callback(handle: WeakHandle, callback: Box<dyn FnOnce()>) {
    WEAK_HANDLES.with(|handles| {
        for entry in handles.borrow_mut().iter_mut() {
            if entry.id == handle.id {
                entry.callback = Some(callback);
                return;
            }
        }
    });
}

/// Be told once, after the first pass and after the collection that took the
/// value, even if the first pass cleared the handle
/// (`v8::WeakCallbackInfo::SetSecondPassCallback`). Registering twice replaces
/// the first, as the first pass does.
pub fn weak_set_second_pass_callback(handle: WeakHandle, callback: Box<dyn FnOnce()>) {
    WEAK_HANDLES.with(|handles| {
        for entry in handles.borrow_mut().iter_mut() {
            if entry.id == handle.id {
                entry.second_pass = Some(callback);
                return;
            }
        }
    });
}

/// Whether any handle on this thread still holds a value — read by the entry
/// points the way the weak-structure flags are, so an eager answer is not paid
/// for by every collection of a program that holds no handles.
pub fn has_weak_handles() -> bool {
    WEAK_HANDLES.with(|handles| handles.borrow().iter().any(|entry| entry.value.is_some()))
}

/// Empty every handle naming a box this sweep freed, and queue the callbacks.
///
/// Called once per sweep, from both droppable-dead-set sites
/// (`collect_minor_inner` and `collect_from_work`), with the set the sweep
/// actually took: a box the compaction hook *retained* is not in it, so a
/// retained value keeps its handle (a retained heldValue is still reachable, and
/// only the sweep's own verdict can tell the two apart).
pub(crate) fn sweep_weak_handles(swept: &[usize]) {
    if !has_weak_handles() {
        return;
    }
    WEAK_HANDLES.with(|handles| {
        let mut handles = handles.borrow_mut();
        for entry in handles.iter_mut() {
            let Some(value) = entry.value else {
                continue;
            };
            let Some(addr) = crate::value::Value::encoded_box_address(value.bits()) else {
                // A primitive cannot be swept, so it never dies.
                continue;
            };
            if !swept.contains(&addr) {
                continue;
            }
            entry.value = None;
            if let Some(callback) = entry.callback.take() {
                PENDING_WEAK_CALLBACKS.with(|pending| pending.borrow_mut().push(callback));
            }
            if let Some(callback) = entry.second_pass.take() {
                PENDING_WEAK_SECOND_PASS.with(|pending| pending.borrow_mut().push(callback));
            }
        }
    });
}

/// Take the death callbacks the sweeps since the last drain queued, in the order
/// the boxes were swept. Called outside a collection.
pub fn take_pending_weak_callbacks() -> Vec<Box<dyn FnOnce()>> {
    PENDING_WEAK_CALLBACKS.with(|pending| std::mem::take(&mut *pending.borrow_mut()))
}

per_heap!(
    /// The guaranteed second-pass callbacks the sweeps since the last drain queued.
    /// Drained after every first pass.
    PENDING_WEAK_SECOND_PASS = PendingWeakSecondPass =>
        pending_weak_second_pass: RefCell<Vec<Box<dyn FnOnce()>>>;
);

per_heap!(
    /// The second-pass callbacks a *first pass* registered while it ran
    /// (`v8::WeakCallbackInfo::SetSecondPassCallback`). The sweep queued only the
    /// ones it saw, so one registered later lands here and the same drain runs it
    /// after every first pass, whatever the handle's state is by then.
    PENDING_LATE_SECOND_PASS = PendingLateSecondPass =>
        pending_late_second_pass: RefCell<Vec<Box<dyn FnOnce()>>>;
);

/// Queue a guaranteed finalizer registered from inside a first pass. It runs
/// after every first pass of the same drain, even if the first pass cleared the
/// handle that carried it.
pub fn queue_late_second_pass(callback: Box<dyn FnOnce()>) {
    PENDING_LATE_SECOND_PASS.with(|pending| pending.borrow_mut().push(callback));
}

/// Take the guaranteed finalizers a first pass registered.
pub fn take_late_second_pass_callbacks() -> Vec<Box<dyn FnOnce()>> {
    PENDING_LATE_SECOND_PASS.with(|pending| std::mem::take(&mut *pending.borrow_mut()))
}

/// Take the guaranteed second-pass callbacks, in the order their boxes were
/// swept. The isolate drains [`take_pending_weak_callbacks`] first, so a second
/// pass never runs before the first pass of the same death.
pub fn take_pending_weak_second_pass_callbacks() -> Vec<Box<dyn FnOnce()>> {
    PENDING_WEAK_SECOND_PASS.with(|pending| std::mem::take(&mut *pending.borrow_mut()))
}

struct TracedEntry {
    id: u64,
    /// The value this host reference keeps reachable; `None` once the host reset
    /// the handle, which is the host's "my C++ object is gone" signal.
    value: Option<crate::value::Value>,
}

per_heap!(
    /// The host's traced references, each a conditional root. An entry roots its
    /// value while `value` is `Some`; the host clears it through [`traced_reset`]
    /// when its own collector frees the C++ object that owns the reference. This
    /// is the registry a tracing collector asks about, and the set an
    /// `EmbedderGraph` would walk.
    TRACED_HANDLES = TracedHandles => traced_handles: RefCell<Vec<TracedEntry>>;
);

per_heap!(
    NEXT_TRACED_ID = NextTracedId => next_traced_id: Cell<u64>;
);

/// A strong reference from a host's own heap into this one, clearable by the
/// host (`v8::TracedReference<T>`).
///
/// The difference from a [`Pin`] is who owns the lifetime. A pin is the engine's
/// own RAII root: it lives exactly as long as the Rust value. A traced handle is
/// what a *foreign* collector uses: the C++ object holding it is traced by that
/// collector, and when the collector decides the object is dead, the host calls
/// [`traced_reset`]. Until then the value is a root here, which is the strong
/// half V8's `TracedReference` has and the bridge's current weak shape does not.
///
/// A clone is a second reference to the same value, not a copy of the identity:
/// dropping or resetting one does not clear the other, which is the crate we
/// stand in for's copy semantics.
pub struct TracedHandle {
    id: u64,
    /// `!Send`/`!Sync`: the registry belongs to one heap, entered on one thread.
    _thread: std::marker::PhantomData<*const ()>,
}

impl TracedHandle {
    /// The handle's identity, stable for its lifetime. Zero is the empty handle
    /// a clone of a reset reference produces.
    pub fn id(&self) -> u64 {
        self.id
    }
}

impl std::fmt::Debug for TracedHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TracedHandle")
            .field("id", &self.id)
            .field("empty", &traced_get(self).is_none())
            .finish()
    }
}

/// The roots the host's traced references contribute while they are live.
struct TracedRoots;

impl RootSource for TracedRoots {
    fn roots(&self, visit: &mut dyn FnMut(GcAny)) {
        TRACED_HANDLES.with(|handles| {
            for entry in handles.borrow().iter() {
                let Some(value) = entry.value else {
                    continue;
                };
                if let Some(addr) = crate::value::Value::encoded_box_address(value.bits()) {
                    visit(GcAny(addr as *mut GcHeader));
                }
            }
        });
    }
}

static TRACED_ROOTS: TracedRoots = TracedRoots;

/// Make `value` reachable from the host's own heap
/// (`v8::TracedReference<T>::new`). The root lasts until [`traced_reset`] or the
/// handle's drop, whichever comes first.
pub fn traced_new(value: crate::value::Value) -> TracedHandle {
    register_root_source(&TRACED_ROOTS);
    let id = NEXT_TRACED_ID.with(|next| {
        let id = next.get();
        next.set(id.wrapping_add(1));
        id
    });
    TRACED_HANDLES.with(|handles| {
        handles.borrow_mut().push(TracedEntry {
            id,
            value: Some(value),
        });
    });
    TracedHandle {
        id,
        _thread: std::marker::PhantomData,
    }
}

/// The value this reference keeps reachable, or `None` after the host reset it
/// (`v8::TracedReference<T>::Get`).
pub fn traced_get(handle: &TracedHandle) -> Option<crate::value::Value> {
    if handle.id == 0 {
        return None;
    }
    TRACED_HANDLES.with(|handles| {
        handles
            .borrow()
            .iter()
            .find(|entry| entry.id == handle.id)
            .and_then(|entry| entry.value)
    })
}

/// The host's collector says the C++ object that owned this reference is gone
/// (`v8::internal::DisposeTracedReference`, `EmbedderRootsHandler::ResetRoot`).
/// The value stops being a root at the next collection; the handle is empty from
/// here on, and resetting twice is a no-op.
pub fn traced_reset(handle: &TracedHandle) {
    if handle.id == 0 {
        return;
    }
    TRACED_HANDLES.with(|handles| {
        handles.borrow_mut().retain(|entry| entry.id != handle.id);
    });
}

impl Clone for TracedHandle {
    /// A new reference to the same value, not another handle to the same entry:
    /// the crate we stand in for's `TracedReference` copy is a second reference,
    /// so resetting one must not clear the other.
    fn clone(&self) -> Self {
        match traced_get(self) {
            Some(value) => traced_new(value),
            None => Self {
                id: 0,
                _thread: std::marker::PhantomData,
            },
        }
    }
}

impl Drop for TracedHandle {
    /// Dropping the handle is the host releasing its reference, so the value
    /// stops being rooted. A `Clone` is independent, so this cannot clear a
    /// sibling reference.
    fn drop(&mut self) {
        if self.id == 0 {
            return;
        }
        let id = self.id;
        TRACED_HANDLES.with(|handles| {
            handles.borrow_mut().retain(|entry| entry.id != id);
        });
    }
}

/// The host's answer to "is this traced reference still a root?"
/// (`v8::EmbedderRootsHandler`).
///
/// The engine asks once per traced reference on every collection, before
/// marking, and drops the root of every reference the host says it no longer
/// holds. Dropping the root is the engine's side of `ResetRoot`; the host's
/// side arrives as a deferred [`reset_root`](Self::reset_root) call, after the
/// collection, so it can clear the C++ handle safely.
///
/// The predicate runs while a collection is starting, with the heap borrowed.
/// It must not allocate in the arena, run JavaScript, or call back into the
/// collector (`traced_new`, `traced_reset`, and a nested collection are all
/// re-entrant and will panic). Read-only host state is the intended use.
pub trait TracedRootPolicy {
    /// Whether the host still considers reference `id` a root
    /// (`v8::EmbedderRootsHandler::IsRoot`).
    fn is_root(&self, id: u64) -> bool;

    /// The engine dropped reference `id`'s root status; clear the host side
    /// (`v8::EmbedderRootsHandler::ResetRoot`). Deferred like every other host
    /// callback, and called once per dropped reference.
    fn reset_root(&self, _id: u64) {}
}

per_heap!(
    /// The host policy consulted for traced references, if one was installed.
    TRACED_ROOT_POLICY = TracedRootPolicySlot =>
        traced_root_policy: RefCell<Option<&'static dyn TracedRootPolicy>>;
);

per_heap!(
    /// The `ResetRoot` calls the collections since the last drain queued.
    PENDING_TRACED_RESETS = PendingTracedResets =>
        pending_traced_resets: RefCell<Vec<Box<dyn FnOnce()>>>;
);

/// Install the host's traced-reference policy (`EmbedderRootsHandler`).
/// Registering twice replaces the first; an existing traced reference is asked
/// about at the next collection.
pub fn set_traced_root_policy(policy: &'static dyn TracedRootPolicy) {
    TRACED_ROOT_POLICY.with(|slot| *slot.borrow_mut() = Some(policy));
}

/// Ask the host about every traced reference and drop the roots it disowns.
/// Called by [`pinned_roots`] before marking, so a reference the host no longer
/// holds cannot keep its value alive in this collection.
fn prune_unrooted_traced_handles() {
    let Some(policy) = TRACED_ROOT_POLICY.with(|slot| *slot.borrow()) else {
        return;
    };
    let dropped: Vec<u64> = TRACED_HANDLES.with(|handles| {
        handles
            .borrow()
            .iter()
            .filter(|entry| !policy.is_root(entry.id))
            .map(|entry| entry.id)
            .collect()
    });
    if dropped.is_empty() {
        return;
    }
    TRACED_HANDLES.with(|handles| {
        handles
            .borrow_mut()
            .retain(|entry| !dropped.contains(&entry.id));
    });
    PENDING_TRACED_RESETS.with(|pending| {
        for id in dropped {
            pending
                .borrow_mut()
                .push(Box::new(move || policy.reset_root(id)));
        }
    });
}

/// Take the `ResetRoot` calls the collections since the last drain queued, in
/// the order the references were dropped. Called outside a collection, before
/// the weak callbacks.
pub fn take_pending_traced_resets() -> Vec<Box<dyn FnOnce()>> {
    PENDING_TRACED_RESETS.with(|pending| std::mem::take(&mut *pending.borrow_mut()))
}

impl Heap {
    pub const fn new() -> Heap {
        Heap {
            chunks: Vec::new(),
            order: Vec::new(),
            free: [const { Vec::new() }; FREE_CLASSES],
            live_boxes: 0,
            live_bytes: 0,
            young_bytes: 0,
            young: Vec::new(),
            arena_low: usize::MAX,
            arena_high: 0,
        }
    }

    /// Number of live boxes (the growth trigger and the leak harness).
    pub fn live_count(&self) -> usize {
        self.live_boxes
    }

    /// The live boxes' footprint in bytes, O(1): the counter the allocator and
    /// the sweeps maintain, not [`Heap::live_bytes`]'s walk. A host's heap
    /// limit is measured against this.
    pub fn allocated_bytes(&self) -> usize {
        self.live_bytes
    }

    /// The out-of-line payload bytes every live box reports through
    /// [`Trace::heap_size`] (string buffers, spilled property vectors, dense
    /// array element buffers). O(live): read after a collection by the heap
    /// limit check, not on the hot path.
    pub fn payload_bytes(&self) -> usize {
        let mut payload = 0usize;
        self.for_each_live(|header| {
            // SAFETY: `header` is a live box for the duration of the walk.
            payload += unsafe { GcAny(header).payload_bytes() };
        });
        payload
    }

    /// Diagnostic (`SLAG_MEM_STATS`): live out-of-line payload bytes bucketed by
    /// the payload's type name, heaviest first. O(live).
    pub fn payload_breakdown(&self) -> Vec<(&'static str, usize, usize)> {
        let mut by_name: std::collections::HashMap<&'static str, (usize, usize)> =
            std::collections::HashMap::new();
        self.for_each_live(|header| {
            // SAFETY: `header` is a live box for the duration of the walk.
            let header_ref = unsafe { &*header };
            let name = (header_ref.vtable.name)();
            let bytes = unsafe { GcAny(header).payload_bytes() };
            let entry = by_name.entry(name).or_insert((0, 0));
            entry.0 += bytes;
            entry.1 += 1;
        });
        let mut out: Vec<(&'static str, usize, usize)> = by_name
            .into_iter()
            .map(|(name, (bytes, count))| (name, bytes, count))
            .collect();
        out.sort_by_key(|entry| std::cmp::Reverse(entry.1));
        out
    }

    /// Diagnostic (`SLAG_MEM_STATS`): live `JsString` buffers by variant and size
    /// bucket — many medium flat strings (a real live set) versus a few huge
    /// parents over-counted through `Sliced` windows. O(live).
    pub fn string_histogram(&self) -> Vec<(String, usize, usize, usize)> {
        use std::collections::HashMap;
        let mut buckets: HashMap<String, (usize, usize, usize)> = HashMap::new();
        self.for_each_live(|header| {
            // SAFETY: `header` is a live box for the duration of the walk.
            let header_ref = unsafe { &*header };
            if (header_ref.vtable.name)() != "crux::string::JsString" {
                return;
            }
            let string =
                unsafe { &*(header_ref.data_ptr(header) as *const crate::string::JsString) };
            let (variant, bytes) = match string {
                crate::string::JsString::Flat(units) => {
                    ("Flat", units.len() * std::mem::size_of::<u16>())
                }
                crate::string::JsString::Small { .. } => ("Small", 0),
                crate::string::JsString::ConsString { flat, .. } => (
                    "Cons",
                    flat.get()
                        .map_or(0, |units| units.len() * std::mem::size_of::<u16>()),
                ),
                crate::string::JsString::Rope { flat, .. } => (
                    "Rope",
                    flat.get()
                        .map_or(0, |units| units.len() * std::mem::size_of::<u16>()),
                ),
                crate::string::JsString::Sliced { flat, .. } => (
                    "Sliced",
                    flat.get()
                        .map_or(0, |units| units.len() * std::mem::size_of::<u16>()),
                ),
            };
            let size_bucket = match bytes {
                0..=1024 => "<=1K",
                1025..=65536 => "<=64K",
                65537..=1_048_576 => "<=1M",
                _ => ">1M",
            };
            let entry = buckets
                .entry(format!("{variant} {size_bucket}"))
                .or_insert((0, 0, 0));
            entry.0 += 1;
            entry.1 += bytes;
            entry.2 = entry.2.max(bytes);
        });
        let mut out: Vec<(String, usize, usize, usize)> = buckets
            .into_iter()
            .map(|(name, (count, bytes, max))| (name, count, bytes, max))
            .collect();
        out.sort_by_key(|entry| std::cmp::Reverse(entry.2));
        out
    }

    /// The truthfully accounted heap: arena box bytes plus out-of-line payload
    /// bytes. This is the quantity a host's heap limit is enforced against.
    pub fn heap_bytes(&self) -> usize {
        self.live_bytes + self.payload_bytes()
    }

    /// The young cohort's footprint in bytes: the quantity a minor is paced by,
    /// because a few large boxes are invisible to a count of boxes. Reset when
    /// the cohort is emptied.
    pub fn young_bytes(&self) -> usize {
        self.young_bytes
    }

    /// Number of boxes allocated since the last collection (A1's cohort).
    pub fn young_count(&self) -> usize {
        self.young.len()
    }

    /// The number of arena chunks (A5.1): under size-classed churn the
    /// free list reuses swept slots, so the arena must not grow with the
    /// allocation count.
    pub fn chunk_count(&self) -> usize {
        self.chunks.len()
    }

    /// The total number of swept slots waiting for reuse (A5.1).
    pub fn free_count(&self) -> usize {
        self.free.iter().map(|slots| slots.len()).sum()
    }

    /// The bytes the arena has committed: every chunk's buffer.
    ///
    /// The arena grows a chunk at a time and never reserves beyond what it
    /// commits, so this is both the size a host sees as the heap's and the
    /// physical memory the chunks hold — which is why `HeapStatistics` reports
    /// the two as the same number (see `crate::api::HeapStatistics`).
    ///
    /// This is the *current* commitment, not the high-water: a sweep that
    /// leaves a chunk with no live box releases it (see
    /// [`Heap::release_dead_chunks`]), so a transient burst's growth does not
    /// stay committed for the process's life.
    pub fn committed_bytes(&self) -> usize {
        self.chunks
            .iter()
            .map(|chunk| chunk.end - chunk.start)
            .sum()
    }

    /// The bytes the live boxes occupy, as the arena walk counts them: each
    /// box's own footprint (its header included, rounded as the allocator
    /// rounded it), not the bytes of anything it points at.
    ///
    /// A walk rather than a counter because a counter would be one more write on
    /// the allocation path, and a host asks this for a diagnostic. Swept slots
    /// are not counted: the walk filters on the box's live bit.
    ///
    /// The heap limit needed that write anyway, so the counter exists
    /// ([`Heap::allocated_bytes`], `live_bytes`) and this walk is now the slow
    /// path a test can check the counter against.
    pub fn live_bytes(&self) -> usize {
        let mut total = 0;
        self.for_each_live(|header| {
            // SAFETY: `for_each_live` hands out the header of a live box inside a
            // chunk's allocated range, and every slot's size is written at
            // allocation and survives the sweep.
            total += unsafe { (*header).size as usize };
        });
        total
    }

    /// Release every arena chunk that holds no live box, returning its memory
    /// to the allocator.
    ///
    /// The bump arena is append-only, so without this a transient burst's
    /// high-water stays committed for the process's life even after the sweep
    /// has emptied every one of its slots. Measured: an async workload churned
    /// a 341 MB arena (341 chunks, 1.2 M swept slots) around a 0.7 MB live set,
    /// and the stale commitment both was the process's RSS and made every later
    /// sweep's arena walk pay for it (`.notes/perf.md`, 2026-11-30).
    ///
    /// Called at the end of a major collection, when the whole heap has just
    /// been classified, so every chunk's live bit is final. A live box keeps
    /// its chunk, so its address is stable and a JIT-baked pointer is
    /// unaffected. Slot reuse already recycles swept addresses, so a released
    /// chunk adds no new hazard: a stale address names no live box either way.
    ///
    /// The gate keeps the chunk walk off the common path: releasing only pays
    /// when the committed arena is far above the live set, which is the
    /// post-burst shape and never the steady state (a small churn loop reuses
    /// its free slots and stays within a chunk or two).
    fn release_dead_chunks(&mut self) {
        if self.chunks.is_empty()
            || self.committed_bytes() <= self.live_bytes.saturating_mul(2) + (4 << 20)
        {
            return;
        }
        let mut released: Vec<(usize, usize)> = Vec::new();
        let mut kept = Vec::with_capacity(self.chunks.len());
        for chunk in self.chunks.drain(..) {
            let mut dead = true;
            let mut addr = chunk.start;
            while addr + size_of::<GcHeader>() <= chunk.bump {
                // SAFETY: `addr` is a slot start in this chunk's allocated
                // range, and every slot's header was written at allocation
                // and survives the sweep.
                let header = addr as *mut GcHeader;
                let size = unsafe { (*header).size as usize };
                debug_assert!(size >= size_of::<GcHeader>());
                if unsafe { (*header).is_live() } {
                    dead = false;
                    break;
                }
                addr += size;
            }
            if dead {
                // The whole `[start, end)` goes back to the allocator, so no
                // free-list entry inside it may survive.
                released.push((chunk.start, chunk.end));
            } else {
                kept.push(chunk);
            }
        }
        self.chunks = kept;
        if released.is_empty() {
            return;
        }
        // Purge the released slots from the free lists. Ranges are disjoint and
        // are sorted so each lookup is a binary search: only the last range
        // starting at or below the address can contain it.
        released.sort_unstable_by_key(|&(start, _)| start);
        for slots in &mut self.free {
            slots.retain(|&addr| {
                let after = released.partition_point(|&(start, _)| start <= addr);
                after == 0 || addr >= released[after - 1].1
            });
        }
        // `order` indexes `chunks`, which just shrank. Rebuild it sorted by
        // base so the arena walk still yields ascending addresses, and
        // recompute the range the region scan pre-filters on.
        self.order.clear();
        self.order.extend(0..self.chunks.len());
        let chunks = &self.chunks;
        self.order
            .sort_unstable_by_key(|&index| chunks[index].start);
        self.arena_low = usize::MAX;
        self.arena_high = 0;
        for chunk in &self.chunks {
            self.arena_low = self.arena_low.min(chunk.start);
            self.arena_high = self.arena_high.max(chunk.end);
        }
    }

    /// Allocate `size` bytes aligned to `align` in the arena, reusing a
    /// swept slot of the same rounded size when one is free, else bumping
    /// into the current chunk (growing the arena by a chunk when full).
    /// `size` must already be rounded to [`ARENA_GRANULARITY`] (the `Gc`
    /// constructors round it once).
    fn alloc(&mut self, size: usize, align: usize) -> *mut u8 {
        debug_assert_eq!(size % ARENA_GRANULARITY, 0, "callers round the size");
        // The arena walk recovers slots by stepping `size` from the chunk
        // start, so an allocation may not insert padding. Every `GcBox<T>`
        // alignment is at most 8, so `align_up` is a no-op on the granular-
        // aligned bump pointer.
        debug_assert!(
            align <= ARENA_GRANULARITY,
            "the arena walk assumes granularity-bounded alignment"
        );
        // Size-classed free-list reuse first: a swept box of this exact
        // rounded size is the common hot shape — direct-indexed, no hash.
        if let Some(index) = free_index(size)
            && let Some(slot) = self.free[index].pop()
        {
            return slot as *mut u8;
        }
        let bump = self.chunks.last().map_or(0, |chunk| chunk.bump);
        let aligned = align_up(bump, align);
        if let Some(chunk) = self.chunks.last_mut()
            && aligned + size <= chunk.end
        {
            chunk.bump = aligned + size;
            return aligned as *mut u8;
        }
        self.push_chunk(size);
        let chunk = self.chunks.last_mut().expect("a chunk was just pushed");
        let aligned = align_up(chunk.bump, align);
        chunk.bump = aligned + size;
        aligned as *mut u8
    }

    /// Append a fresh arena chunk. The buffer is uninitialized (no zeroing
    /// cost per chunk); the allocator writes every slot before use.
    ///
    /// `at_least` sizes the chunk to hold one payload larger than
    /// [`ARENA_CHUNK_SIZE`]; a bump past the chunk's `end` would hand out a
    /// pointer outside the allocation.
    fn push_chunk(&mut self, at_least: usize) {
        let size = ARENA_CHUNK_SIZE.max(at_least.saturating_add(ARENA_GRANULARITY));
        let mut buffer: Vec<std::mem::MaybeUninit<u8>> = Vec::with_capacity(size);
        // SAFETY: the capacity is exactly the chunk size and the memory is
        // never read before a box is written into it.
        unsafe {
            buffer.set_len(size);
        }
        let data = buffer.into_boxed_slice();
        // SAFETY: `MaybeUninit<u8>` and `u8` have identical layout, so the
        // boxed slice erases the `MaybeUninit` wrapper without changing the
        // allocation's deallocation layout.
        let data: Box<[u8]> = unsafe { Box::from_raw(Box::into_raw(data) as *mut [u8]) };
        let raw = data.as_ptr() as usize;
        let start = align_up(raw, ARENA_GRANULARITY);
        let end = raw + size;
        let index = self.chunks.len();
        self.chunks.push(ArenaChunk {
            data,
            start,
            bump: start,
            end,
        });
        self.arena_low = self.arena_low.min(start);
        self.arena_high = self.arena_high.max(end);
        // Keep `order` sorted by chunk base so the arena walk yields an
        // ascending box list (the region scan binary-searches it). Chunk
        // pushes are rare (one per MiB), so the insert is not hot.
        let position = self
            .order
            .binary_search_by_key(&start, |&i| self.chunks[i].start)
            .unwrap_or_else(|position| position);
        self.order.insert(position, index);
    }

    /// Record a freshly allocated (young) box, which the collector cannot see
    /// until it is rooted. A box born while an incremental sweep is running is
    /// tagged with the grey bit: the mark phase is over, so the sweep would
    /// otherwise see it as white and free a live allocation. The mark clears
    /// every grey bit before the sweep starts, so the bit is free to mean
    /// "born after the mark" there.
    fn note_alloc(&mut self, addr: usize, size: usize) {
        self.live_boxes += 1;
        self.live_bytes += size;
        self.young_bytes += size;
        self.young.push(addr);
        if sweeping_active() {
            // SAFETY: `addr` is this box's header, fully written by the
            // constructor before it records the allocation.
            unsafe { (*(addr as *mut GcHeader)).set_grey(true) };
        }
    }

    /// Empty the young cohort, resetting its byte total with it. Called by each
    /// collection once every young box is promoted or dead. A collection must
    /// clear the young bit on every cohort box itself (the box may not have been
    /// visited by an incremental sweep's cursor); this only drops the list.
    fn clear_young(&mut self) {
        self.young.clear();
        self.young_bytes = 0;
    }

    /// Visit every live box in ascending address order. The arena walk
    /// replaces the `live` registry (A0): every slot — live or swept — keeps
    /// a valid `size`, so the walk steps exactly and the live bit filters.
    fn for_each_live(&self, mut f: impl FnMut(*mut GcHeader)) {
        for &index in &self.order {
            let chunk = &self.chunks[index];
            let mut addr = chunk.start;
            while addr + size_of::<GcHeader>() <= chunk.bump {
                // SAFETY: `addr` is a slot start inside this chunk's
                // allocated range (`[start, bump)`), and every slot's header
                // was written at allocation and survives the sweep.
                let header = addr as *mut GcHeader;
                let size = unsafe { (*header).size as usize };
                debug_assert!(size >= size_of::<GcHeader>());
                if unsafe { (*header).is_live() } {
                    f(header);
                }
                addr += size;
            }
        }
    }

    /// The live boxes in ascending address order, for the region scan's binary
    /// search. Built by the arena walk (already sorted), so no per-collection
    /// sort is needed.
    fn live_sorted(&self) -> Vec<usize> {
        let mut live = Vec::with_capacity(self.live_boxes);
        self.for_each_live(|header| live.push(header as usize));
        live
    }

    /// Visit every live box as the collector's own graph: the box, its payload's
    /// Rust type name, its arena footprint in bytes, and the live boxes its
    /// payload points at.
    ///
    /// The edges are the ones the mark phase follows — the box header's vtable
    /// `trace` — so a caller sees exactly the graph a collection would traverse,
    /// internal objects included, and nothing invented. The callback runs with
    /// the heap borrowed and mid-walk: it must not collect and must not allocate
    /// in the arena (either would re-enter the borrow the collector's own trace
    /// already forbids).
    ///
    /// A payload parked in a mutably-borrowed `RefCell` cannot be read; its
    /// references are skipped, exactly as the collector skips them (and aborts
    /// the sweep). The abort flag this reports is a collection's to consume, not
    /// a read-only walk's, so it is saved and restored around the walk.
    pub fn for_each_live_box(&self, mut f: impl FnMut(GcAny, &'static str, usize, &[GcAny])) {
        let saved_abort = ABORT_SWEEP.with(|abort| abort.get());
        let mut edges: Vec<GcAny> = Vec::new();
        self.for_each_live(|header| {
            // SAFETY: `for_each_live` yields the header of a live box.
            unsafe {
                let any = GcAny(header);
                edges.clear();
                {
                    let mut visit = |child: GcAny| edges.push(child);
                    any.trace(&mut visit);
                }
                f(
                    any,
                    ((*header).vtable.name)(),
                    (*header).size as usize,
                    &edges,
                );
            }
        });
        ABORT_SWEEP.with(|abort| abort.set(saved_abort));
    }

    /// The address range spanned by the arena's allocated slots. A pre-filter
    /// for the region scan: most words are not box addresses, and two compares
    /// beat a membership probe per word. It may include dead slots and
    /// inter-chunk gaps, so it never excludes a live box.
    fn live_range(&self) -> (usize, usize) {
        if self.arena_low == usize::MAX {
            (0, 0)
        } else {
            (self.arena_low, self.arena_high)
        }
    }

    /// Whether `addr` could be a box address in this heap (a superset: it may
    /// also contain free slots and inter-chunk gaps). The write barrier's
    /// debug-only misuse check.
    #[cfg(debug_assertions)]
    fn owns(&self, addr: usize) -> bool {
        (self.arena_low..self.arena_high).contains(&addr)
    }

    /// Mark-sweep from `roots`. Reachable boxes are kept (and unmarked for the
    /// next cycle); everything else is dropped and its memory freed. Marking
    /// is iterative (an explicit worklist), so a deeply nested object graph
    /// (a long rope, a deep prototype chain) cannot overflow the native
    /// stack.
    pub fn collect(&mut self, roots: &[GcAny]) -> Vec<usize> {
        let roots = pinned_roots(roots);
        let trace = self.trace_start();
        let swept = self.collect_from_work(&roots, &mut |_, _| {});
        self.trace_end("major", trace, swept.len());
        swept
    }
}

/// GC-4: the collector's compaction hook — `dead` lists the addresses of
/// the boxes that would be swept (still allocated, so their values are
/// readable), and `retain` marks a box the hook needs to keep alive through
/// the sweep (a captured FinalizationRegistry heldValue).
pub type CompactHook<'a> = dyn FnMut(&[usize], &mut dyn FnMut(GcAny)) + 'a;

impl Heap {
    /// Mark-sweep with a GC-4 compaction hook: `compact` runs between the mark
    /// and the sweep with the addresses of the boxes that would be swept
    /// (still allocated, so the weak tables can capture values into cleanup
    /// jobs) and a `retain` closure that marks boxes the hook needs to keep
    /// alive (a captured heldValue). The retained boxes are traced and the
    /// ephemeron fixpoint re-runs before the sweep.
    pub fn collect_compacting(
        &mut self,
        roots: &[GcAny],
        compact: &mut CompactHook<'_>,
    ) -> Vec<usize> {
        let roots = pinned_roots(roots);
        let trace = self.trace_start();
        let swept = self.collect_from_work(&roots, compact);
        self.trace_end("major", trace, swept.len());
        swept
    }

    /// A3: a minor (young-generation) collection.
    ///
    /// Only the boxes allocated since the last collection are at risk, so only
    /// they are swept; the old generation's mark bits are never touched. The
    /// mark is seeded from the precise roots and the remembered set — the old
    /// boxes the write barrier recorded. A traced child that is old is not
    /// followed: its young children are exactly what the remembered set holds.
    /// That rule is what keeps the cost O(young + remembered + the roots'
    /// fan-out) rather than O(live).
    ///
    /// An old box counts as marked for the ephemeron fixpoint (a minor never
    /// sweeps it, so its weakly held value must survive). The boxes the mark did
    /// not reach drive the weak compaction through `compact`, exactly like the
    /// major's dead set — except that the set holds young boxes only, so a
    /// `is_dead` test can never misfire on an old key or target.
    ///
    /// `weak_present` says whether the caller's `compact` hook has any weak
    /// structure to compact; when it does not (and no verifier is on) the dead
    /// set has no reader and is not built.
    pub fn collect_minor_compacting(
        &mut self,
        roots: &[GcAny],
        weak_present: bool,
        compact: &mut CompactHook<'_>,
    ) -> Vec<usize> {
        self.collect_minor_inner(roots, weak_present, compact)
    }

    /// The deterministic minor entry point ([`Heap::collect`]'s counterpart
    /// for A3), without a weak-compaction hook.
    pub fn collect_minor(&mut self, roots: &[GcAny]) -> Vec<usize> {
        self.collect_minor_inner(roots, false, &mut |_, _| {})
    }

    fn collect_minor_inner(
        &mut self,
        roots: &[GcAny],
        weak_present: bool,
        compact: &mut CompactHook<'_>,
    ) -> Vec<usize> {
        // The A2 invariant is exactly what a minor's correctness rests on, so
        // it is audited here too (the verifier is O(live) and therefore only on
        // in debug builds and `--gc-stress`).
        self.verify_barrier(roots);
        let trace = self.trace_start();
        let roots = pinned_roots(roots);
        let mut work: Vec<GcAny> = Vec::new();
        // A precise root that is young is marked; one that is old is only
        // stepped through to reach its direct young children.
        //
        // Seeding is idempotent for a YOUNG root — the mark bit dedups it —
        // but not for an old one, because a minor may never set an old mark
        // bit. The root list is one push per traced field per agent cache, so
        // a box shared by many records (the realm, a shared environment)
        // appears once per record, and every duplicate re-walks that box's
        // whole child list. Measured 2026-09-19 on the closure shape: 6207
        // roots over just 34 distinct addresses, with one old box carrying
        // 980 children seeded 3087 times, i.e. ~3.0M child visits per minor.
        // Old roots are therefore deduped by `FLAG_MINOR_SEEN`; a young root is
        // deduped by its mark bit in the work drain. `seeded_old` is the
        // clearing list, one entry per distinct old box the collection walked.
        let mut seeded_old: Vec<usize> = Vec::new();
        for &any in &roots {
            // SAFETY: every root is a live box.
            unsafe {
                let header = &*any.0;
                if header.is_minor_seen() {
                    continue;
                }
                if !header.is_young() {
                    header.set_minor_seen(true);
                    seeded_old.push(any.addr());
                }
                self.seed_minor(any, &mut work);
            }
        }
        // The remembered set: the old boxes a young store reached. They are old,
        // so they are stepped through but never marked — a young box's mark bit
        // is the only kind this collection sets.
        let remembered: Vec<usize> = REMEMBERED.with(|slot| slot.borrow().clone());
        for addr in remembered {
            // A remembered box is usually also a root, and the flag already
            // holds it; only a genuinely new one is worth walking. A remembered
            // box is old by construction.
            // SAFETY: the remembered set holds live old boxes (the barrier
            // recorded them, and every collection drains the set before one of
            // its boxes can be freed).
            unsafe {
                let header = addr as *mut GcHeader;
                if (*header).is_minor_seen() {
                    continue;
                }
                (*header).set_minor_seen(true);
                seeded_old.push(addr);
                self.seed_minor(GcAny(header), &mut work);
            }
        }
        self.mark_young(&mut work);
        // A traced `RefCell` was mutably borrowed mid-mark: the mark is
        // incomplete, so nothing is swept. Retain every live box and promote
        // it, exactly as a major abort does: the generation advance below
        // assumes the aborted collection promoted every box, and leaving an
        // old box's `dirty_from` bound stale beside its live remembered-set
        // entry would make the next minor trace no slots for it and sweep its
        // young children.
        if ABORT_SWEEP.with(|abort| abort.replace(false)) {
            for &addr in &seeded_old {
                // SAFETY: a seeded old box stayed live through the collection.
                unsafe { (*(addr as *mut GcHeader)).set_minor_seen(false) };
            }
            EPHEMERONS.with(|slot| slot.borrow_mut().clear());
            self.retain_everything(compact);
            return Vec::new();
        }
        // The young boxes the mark did not reach, collected while they are
        // still allocated: the compaction hook needs the would-be-swept
        // addresses to drop the weak entries that name them. With no weak
        // structure to compact the set has no reader (the verifier re-marks
        // independently), so it is skipped: gathering and sorting the whole
        // cohort measured ~31% of a minor's pause on an allocation loop.
        //
        // With a weak structure present the set comes from a mark over the
        // precise roots alone: a weakly held target must not be kept alive by
        // anything but a real edge, or a dead `WeakRef`/`FinalizationRegistry`
        // target survives every minor while a major reclaims it. Reproduced on
        // `finalization_registry_cleanup_job_runs_under_minor`: a target the
        // minor's mark promoted had only the major's precise dead set capture
        // its held value into a cleanup job. The set holds young boxes only,
        // because that is all this collection may sweep.
        let mut dead = if weak_present || verify_minor_enabled() {
            let mut dead = if weak_present {
                let mut marked = AddrSet::default();
                let mut pwork: Vec<GcAny> = roots.to_vec();
                while let Some(any) = pwork.pop() {
                    if !marked.insert(any.addr()) {
                        continue;
                    }
                    // SAFETY: `any` is a live box (a precise root); the mark
                    // set breaks cycles.
                    unsafe { any.trace(&mut |child| pwork.push(child)) };
                }
                resolve_precise_ephemerons(&mut marked);
                self.young
                    .iter()
                    .copied()
                    .filter(|&addr| !marked.contains(&addr))
                    .collect()
            } else {
                self.dead_young()
            };
            dead.sort_unstable();
            dead
        } else {
            Vec::new()
        };
        let mut retained: Vec<GcAny> = Vec::new();
        compact(&dead, &mut |any| retained.push(any));
        if !retained.is_empty() {
            // A retained held value is reachable only from a pending cleanup
            // job, so the sweep must keep it. A young one is marked; an old one
            // needs nothing (it is not swept, and any later young store into it
            // was barriered). An old box is never marked here: the minor sweep
            // clears only young mark bits, so a stray old mark bit would survive
            // into the next major and hide that box's children.
            for any in retained {
                // SAFETY: a retained box is live (the sweep has not run).
                unsafe { self.seed_minor(any, &mut work) };
            }
            self.mark_young(&mut work);
            dead = self.dead_young();
            dead.sort_unstable();
        }
        // `--gc-verify`: a full precise mark from the same roots, asserting that
        // nothing about to be swept is reachable. The ephemerons are still
        // registered (they are cleared only below).
        if verify_minor_enabled()
            && let Some((container, child)) = self.minor_reachable_offender(&roots, &dead)
        {
            EPHEMERONS.with(|slot| slot.borrow_mut().clear());
            self.drain_remembered();
            panic!(
                "minor collection would sweep a reachable box: {container} -> {child} \
                 ({} dead young box(es) of {} young)",
                dead.len(),
                self.young.len()
            );
        }
        EPHEMERONS.with(|slot| slot.borrow_mut().clear());
        // The caches that own GC handles the collector does not trace must be
        // pruned while the mark bits are final: the major does it in
        // `collect_from_work`, and a minor needs the young-only counterpart
        // (an old cache entry is alive by definition here).
        crate::map::drop_unmarked_young_empty_maps();
        let mut swept = Vec::new();
        for &addr in &self.young {
            let header = addr as *mut GcHeader;
            // SAFETY: the young list holds live boxes throughout the sweep; the
            // walk clears the live bit before the payload is dropped. An
            // unmarked young box has no live handle (the rooting discipline),
            // so dropping its payload cannot dangle one.
            unsafe {
                if (*header).is_marked() {
                    // A survivor: promote it in place.
                    (*header).set_marked(false);
                    (*header).set_young(false);
                } else {
                    (*header).set_live(false);
                    (*header).set_marked(false);
                    (*header).set_young(false);
                    let size = (*header).size as usize;
                    ((*header).vtable.drop)((*header).data_ptr(header));
                    if let Some(class) = free_index(size) {
                        note_freed(addr);
                        self.free[class].push(addr);
                    }
                    swept.push(addr);
                    self.live_boxes -= 1;
                    self.live_bytes -= size;
                }
            }
        }
        // The minor's own sweep: a young weak target's box is in this set, and a
        // handle naming it has to learn here (the major's site is the other).
        sweep_weak_handles(&swept);
        // Every young box is now promoted or dead, so every recorded old->young
        // edge has become old->old and the set is stale.
        self.clear_young();
        self.drain_remembered();
        for &addr in &seeded_old {
            // SAFETY: a seeded old box stayed live through the collection.
            unsafe { (*(addr as *mut GcHeader)).set_minor_seen(false) };
        }
        self.debug_assert_young_drained();
        self.verify_no_marks_left();
        bump_collection_generation();
        self.trace_end("minor", trace, swept.len());
        swept
    }

    /// Push `any` when it is young; otherwise step through its direct children
    /// and push the young ones, without marking `any`. An old box is never
    /// marked by a minor collection (see [`Heap::collect_minor_compacting`]).
    ///
    /// SAFETY: `any` must be a live box.
    unsafe fn seed_minor(&self, any: GcAny, work: &mut Vec<GcAny>) {
        // SAFETY: the caller guarantees `any` is a live box.
        unsafe {
            if (*any.0).is_young() {
                work.push(any);
            } else {
                // A5.1: an old box's *young* children can only have come from a
                // store the barrier saw (a store while it was young would have
                // been traced when it was traced as a young box, and its child
                // promoted with it), so the type may bound the scan to the slots
                // written since the last collection.
                any.trace_dirty(&mut |child| {
                    if (*child.0).is_young() {
                        work.push(child);
                    }
                });
            }
        }
    }

    /// Mark the young boxes in `work` and follow their young children, then
    /// resolve the ephemeron edges to a fixpoint. An old box counts as marked:
    /// a minor never sweeps it, so a value it weakly holds must survive.
    fn mark_young(&self, work: &mut Vec<GcAny>) {
        drain_young_work(work);
        let mut seen = 0usize;
        loop {
            let edges = ephemeron_edges();
            if edges.len() == seen {
                return;
            }
            seen = edges.len();
            let by_key = group_ephemerons(edges);
            let (mut stack, mut newly) = (Vec::new(), Vec::new());
            for (key, values) in by_key.values() {
                if minor_reachable(*key) {
                    stack.extend_from_slice(values);
                    drain_young_promoted(&mut stack, &mut newly);
                }
            }
            while let Some(any) = newly.pop() {
                if let Some((_, values)) = by_key.get(&any.addr()) {
                    stack.extend_from_slice(values);
                    drain_young_promoted(&mut stack, &mut newly);
                }
            }
        }
    }

    /// The young boxes the current minor mark did not reach.
    fn dead_young(&self) -> Vec<usize> {
        let mut dead = Vec::new();
        for &addr in &self.young {
            // SAFETY: the young list holds live boxes.
            if !unsafe { (*(addr as *mut GcHeader)).is_marked() } {
                dead.push(addr);
            }
        }
        dead
    }

    /// A3 `--gc-verify`: a full precise mark (young and old alike) from
    /// `roots`, reporting the first box in `dead` that the mark reaches. `dead`
    /// must have been built while those boxes are still allocated, so their
    /// type names are readable.
    ///
    /// This is the net that turns a barrier or generation-rule gap into a loud
    /// failure instead of a use-after-free at the next access.
    fn minor_reachable_offender(
        &self,
        roots: &[GcAny],
        dead: &[usize],
    ) -> Option<(&'static str, &'static str)> {
        if dead.is_empty() {
            return None;
        }
        // Tracing a mutably-borrowed `RefCell` calls `note_aborted_trace`, so
        // the verifier's own traversal must not abort the real collection.
        let saved_abort = ABORT_SWEEP.with(|abort| abort.get());
        let mut marked = AddrSet::default();
        let mut parent_of: AddrMap = AddrMap::default();
        let mut work: Vec<GcAny> = roots.to_vec();
        loop {
            while let Some(any) = work.pop() {
                let addr = any.addr();
                if !marked.insert(addr) {
                    continue;
                }
                // SAFETY: `any` is a live box (a root or a traced child); the
                // mark set breaks cycles.
                unsafe {
                    any.trace(&mut |child| {
                        parent_of.entry(child.addr()).or_insert(any);
                        work.push(child);
                    });
                }
            }
            let mut promoted = false;
            let edges = EPHEMERONS.with(|slot| std::mem::take(&mut *slot.borrow_mut()));
            for (key, value) in edges {
                if marked.contains(&key.addr()) && !marked.contains(&value.addr()) {
                    work.push(value);
                    promoted = true;
                }
                EPHEMERONS.with(|slot| slot.borrow_mut().push((key, value)));
            }
            if !promoted {
                break;
            }
        }
        // An incomplete verifier mark would report false positives, so it is
        // skipped: the aborted trace already forced the real sweep's abort.
        let aborted = ABORT_SWEEP.with(|abort| abort.replace(saved_abort));
        if aborted && !saved_abort {
            return None;
        }
        for &addr in dead {
            if marked.contains(&addr) {
                // SAFETY: `addr` is a live box (the sweep has not run yet).
                let child = unsafe { ((*(addr as *mut GcHeader)).vtable.name)() };
                let container = parent_of
                    .get(&addr)
                    // SAFETY: the recorded parent is a live box.
                    .map(|any| unsafe { ((*any.0).vtable.name)() })
                    .unwrap_or("<root>");
                return Some((container, child));
            }
        }
        None
    }

    /// The major mark phase shared by [`Heap::collect`] and
    /// [`Heap::collect_compacting`]: drain the roots iteratively, run the GC-4
    /// compaction hook, then sweep. Returns the addresses of the swept boxes.
    fn collect_from_work(&mut self, roots: &[GcAny], compact: &mut CompactHook<'_>) -> Vec<usize> {
        // A full collection supersedes any incremental cycle in flight. The
        // abandoned cycle may have left mark and grey bits on boxes, and the
        // mark loop below skips a set bit without tracing that box's children —
        // so clearing them is required, not cosmetic (a grey child would be
        // swept while reachable).
        let stale_marks = marking_active();
        MARK_ACTIVE.with(|active| active.set(false));
        MARK_WORK.with(|work| work.borrow_mut().clear());
        reset_sweep_state();
        if stale_marks {
            self.for_each_live(|header| {
                // SAFETY: `header` belongs to a live box.
                unsafe {
                    (*header).set_marked(false);
                    (*header).set_grey(false);
                }
            });
        }
        // A2: the barrier's exactness is only testable while the young bits
        // still describe the pre-collection heap, so it runs first.
        self.verify_barrier(roots);
        let mut work: Vec<GcAny> = roots.to_vec();
        // SAFETY: every `GcAny` in `work` is a live box (a root from a live
        // `Gc<T>`'s `Trace` impl); the mark bit breaks cycles.
        while let Some(any) = work.pop() {
            unsafe {
                if any.is_marked() {
                    continue;
                }
                any.set_marked(true);
                any.trace(&mut |child| work.push(child));
            }
        }
        // GC-3 ephemeron fixpoint: a weak-table value is reachable only
        // while its key is reachable from other roots. Each pass promotes
        // the values whose keys are now marked (their trace can register
        // further edges — e.g. a WeakMap value that is itself a WeakMap key
        // — so the passes repeat until nothing new is promoted).
        resolve_ephemerons();
        EPHEMERONS.with(|slot| slot.borrow_mut().clear());
        // A traced `RefCell` was mutably borrowed mid-mark (per-allocation
        // `--gc-stress`): the mark is incomplete, so retain everything —
        // imprecise but safe. The next collection retries.
        let aborted = ABORT_SWEEP.with(|abort| abort.replace(false));
        if aborted {
            self.retain_everything(compact);
            return Vec::new();
        }
        self.sweep_marked(compact)
    }

    /// Abandon a collection before its sweep: reset every mark and promote
    /// every live box, because the sweep is skipped and nothing else
    /// reclassifies them. Retaining everything is imprecise but safe; the next
    /// collection retries.
    fn retain_everything(&mut self, compact: &mut CompactHook<'_>) {
        self.for_each_live(|header| {
            // SAFETY: `header` belongs to a live box.
            unsafe {
                (*header).set_marked(false);
                (*header).set_grey(false);
                (*header).set_young(false);
            }
        });
        self.clear_young();
        self.debug_assert_young_drained();
        self.drain_remembered();
        bump_collection_generation();
        compact(&[], &mut |_| {});
    }

    /// Stage C: advance the incremental major's marking by up to `budget`
    /// boxes, starting a cycle when none is active. `None` means the cycle is
    /// still marking; `Some(swept)` means it finished (and swept) in this
    /// slice.
    ///
    /// The roots are re-seeded every slice: a `RootScope`, pin or throw root
    /// registered after the cycle began must still be reached, and re-seeding a
    /// marked box is one flag test. A store into an already-marked box between
    /// slices is covered by the write barrier's `shade`.
    pub fn collect_incremental(
        &mut self,
        roots: &[GcAny],
        budget: usize,
        weak_present: bool,
        compact: &mut CompactHook<'_>,
    ) -> Option<Vec<usize>> {
        let trace = self.trace_start();
        // Include the scope, pin, root-source and throw roots — the same set the
        // full and minor paths reach through `pinned_roots`. Without this an
        // incremental major would trace only the agent's own roots and sweep a
        // value the runtime held in a `RootScope` (the completion value at a
        // script boundary is exactly that), which the full collector never did.
        // A sweep slice consumes no roots, so this (and the agent-side root-set
        // build) is skipped once the mark has finished.
        let roots = (!sweeping_active()).then(|| pinned_roots(roots));
        if !marking_active() && !sweeping_active() {
            // A2 first, while the pre-cycle young bits still describe the heap.
            self.verify_barrier(roots.as_deref().unwrap_or(&[]));
            MARK_ACTIVE.with(|active| active.set(true));
            MARK_WORK.with(|work| work.borrow_mut().clear());
            reset_sweep_state();
        }
        if marking_active() {
            for &root in roots.as_deref().unwrap_or(&[]) {
                shade(root);
            }
            let mut drained = 0usize;
            loop {
                if drained >= budget {
                    break;
                }
                let Some(addr) = MARK_WORK.with(|work| work.borrow_mut().pop()) else {
                    break;
                };
                // SAFETY: a shaded address names a live box; the mark bit breaks
                // cycles.
                unsafe {
                    let any = GcAny(addr as *mut GcHeader);
                    (*any.0).set_grey(false);
                    if (*any.0).is_marked() {
                        continue;
                    }
                    (*any.0).set_marked(true);
                    any.trace(&mut |child| shade(child));
                }
                drained += 1;
            }
            if ABORT_SWEEP.with(|abort| abort.get()) {
                ABORT_SWEEP.with(|abort| abort.set(false));
                EPHEMERONS.with(|slot| slot.borrow_mut().clear());
                MARK_ACTIVE.with(|active| active.set(false));
                MARK_WORK.with(|work| work.borrow_mut().clear());
                self.retain_everything(compact);
                self.trace_end("major-mark", trace, 0);
                return Some(Vec::new());
            }
            let mut mark_done = false;
            if MARK_WORK.with(|work| work.borrow().is_empty()) {
                resolve_ephemerons();
                EPHEMERONS.with(|slot| slot.borrow_mut().clear());
                mark_done = MARK_WORK.with(|work| work.borrow().is_empty());
            }
            if !mark_done {
                reset_allocation_clock();
                self.trace_end("major-mark", trace, 0);
                return None;
            }
            MARK_ACTIVE.with(|active| active.set(false));
            self.begin_incremental_sweep(weak_present, compact);
        }
        debug_assert!(sweeping_active());
        match self.sweep_incremental_slice(SWEEP_SLICE_BYTES) {
            Some(swept) => {
                self.trace_end("major", trace, swept.len());
                Some(swept)
            }
            None => {
                // A slice is a collection step: restart the safe-point
                // allocation clock so the next slice waits for a fresh budget
                // of allocations instead of running at every loop back edge.
                // It is not a completed major, so the growth backoff is left
                // alone.
                reset_allocation_clock();
                self.trace_end("major-sweep", trace, 0);
                None
            }
        }
    }

    /// Start the incremental sweep: prune the untraced caches while the marks
    /// are final, run the weak-compaction hook (which needs the whole dead set,
    /// so it is the one full O(live) step and only runs when a weak structure
    /// exists), then leave the arena walk to [`Heap::sweep_incremental_slice`].
    fn begin_incremental_sweep(&mut self, weak_present: bool, compact: &mut CompactHook<'_>) {
        crate::map::drop_unmarked_empty_maps();
        if weak_present {
            let mut dead: Vec<usize> = Vec::new();
            self.for_each_live(|header| {
                // SAFETY: `header` belongs to a live box.
                if !unsafe { (*header).is_marked() } {
                    dead.push(header as usize);
                }
            });
            dead.sort_unstable();
            let mut retained: Vec<GcAny> = Vec::new();
            compact(&dead, &mut |any| retained.push(any));
            while let Some(any) = retained.pop() {
                let mut work = vec![any];
                while let Some(any) = work.pop() {
                    unsafe {
                        if any.is_marked() {
                            continue;
                        }
                        any.set_marked(true);
                        any.trace(&mut |child| work.push(child));
                    }
                }
                resolve_ephemerons();
                EPHEMERONS.with(|slot| slot.borrow_mut().clear());
            }
        }
        SWEEP_ACTIVE.with(|active| active.set(true));
        SWEEP_CURSOR.with(|cursor| cursor.set(0));
        SWEEP_SWEPT.with(|swept| swept.borrow_mut().clear());
    }

    /// Sweep arena chunks until `budget` bytes have been visited, or the arena
    /// ends. `Some(swept)` on the final slice (after the weak-handle, young and
    /// chunk finalization); `None` while more chunks remain.
    fn sweep_incremental_slice(&mut self, budget: usize) -> Option<Vec<usize>> {
        let mut visited = 0usize;
        loop {
            let index = SWEEP_CURSOR.with(|cursor| cursor.get());
            if index >= self.chunks.len() {
                break;
            }
            let (start, bump) = (self.chunks[index].start, self.chunks[index].bump);
            let mut freshly = Vec::new();
            let mut addr = start;
            while addr + size_of::<GcHeader>() <= bump {
                // SAFETY: `addr` is a slot start inside this chunk's allocated
                // range; its header is valid.
                let header = addr as *mut GcHeader;
                unsafe {
                    let size = (*header).size as usize;
                    debug_assert!(size >= size_of::<GcHeader>());
                    if (*header).is_live() {
                        // `is_grey()` is the sweep's "born after the mark"
                        // marker; a box the mark classified is otherwise either
                        // marked (survivor) or white (dead). Testing
                        // `is_young()` instead would also retain the pre-cycle
                        // cohort the mark already judged, pinning chunks it
                        // could release.
                        if (*header).is_marked() || (*header).is_grey() {
                            (*header).set_marked(false);
                            (*header).set_grey(false);
                            (*header).set_young(false);
                        } else {
                            (*header).set_live(false);
                            ((*header).vtable.drop)((*header).data_ptr(header));
                            if let Some(class) = free_index(size) {
                                note_freed(addr);
                                self.free[class].push(addr);
                            }
                            freshly.push(addr);
                            self.live_boxes -= 1;
                            self.live_bytes -= size;
                        }
                    }
                    addr += size;
                }
            }
            if !freshly.is_empty() {
                SWEEP_SWEPT.with(|swept| swept.borrow_mut().extend(freshly));
            }
            SWEEP_CURSOR.with(|cursor| cursor.set(index + 1));
            visited += bump.saturating_sub(start);
            if visited >= budget {
                break;
            }
        }
        if SWEEP_CURSOR.with(|cursor| cursor.get()) < self.chunks.len() {
            return None;
        }
        let swept = SWEEP_SWEPT.with(|swept| std::mem::take(&mut *swept.borrow_mut()));
        sweep_weak_handles(&swept);
        // No sweep-born box was freed (the grey marker keeps it), but one
        // allocated into a chunk the cursor already passed was never visited,
        // so its grey bit is still set. Promote the whole live cohort here: a
        // later minor marks a young child through a remembered edge yet only
        // sweeps `self.young`, so a leftover young box would strand its mark
        // bit and make the next major skip tracing its children.
        for &addr in &self.young {
            // SAFETY: the cohort may name a pre-cycle young box the sweep just
            // freed; its header survives (the arena walk steps through it), so
            // the live-bit test is valid.
            unsafe {
                let header = addr as *mut GcHeader;
                if (*header).is_live() {
                    (*header).set_marked(false);
                    (*header).set_grey(false);
                    (*header).set_young(false);
                }
            }
        }
        self.clear_young();
        self.debug_assert_young_drained();
        self.drain_remembered();
        self.verify_no_marks_left();
        bump_collection_generation();
        self.release_dead_chunks();
        SWEEP_ACTIVE.with(|active| active.set(false));
        Some(swept)
    }

    /// The EC-4 retention and the arena sweep after a completed mark. Shared by
    /// the full collector and the incremental cycle's finishing slice.
    fn sweep_marked(&mut self, compact: &mut CompactHook<'_>) -> Vec<usize> {
        // GC-4: the compaction hook sees the would-be-swept addresses while
        // the boxes are still allocated. Retained boxes are marked and
        // re-traced, and the ephemeron fixpoint re-runs (a retained
        // heldValue may itself be a weak key).
        let mut dead: Vec<usize> = Vec::new();
        self.for_each_live(|header| {
            // SAFETY: `header` belongs to a live box.
            if !unsafe { (*header).is_marked() } {
                dead.push(header as usize);
            }
        });
        dead.sort_unstable();
        let mut retained: Vec<GcAny> = Vec::new();
        compact(&dead, &mut |any| retained.push(any));
        while let Some(any) = retained.pop() {
            let mut work = vec![any];
            while let Some(any) = work.pop() {
                unsafe {
                    if any.is_marked() {
                        continue;
                    }
                    any.set_marked(true);
                    any.trace(&mut |child| work.push(child));
                }
            }
            // Re-run the fixpoint for edges reachable from the retained box.
            resolve_ephemerons();
            EPHEMERONS.with(|slot| slot.borrow_mut().clear());
        }
        // GC-6: the sweep frees the unmarked boxes below. Prune the caches
        // that own GC handles the collector does not trace (the canonical
        // empty maps) while the mark bits are still final, so a box this
        // sweep drops is never handed out again.
        crate::map::drop_unmarked_empty_maps();
        // A0: sweep by walking the arena. Every slot — live or swept — keeps
        // its rounded size, so the walk steps exactly; the live bit filters.
        let mut swept = Vec::new();
        for index in 0..self.chunks.len() {
            let (start, bump) = (self.chunks[index].start, self.chunks[index].bump);
            let mut addr = start;
            while addr + size_of::<GcHeader>() <= bump {
                // SAFETY: `addr` is a slot start inside this chunk's allocated
                // range; its header is valid. An unmarked live box has no live
                // handle (the rooting discipline), so dropping its payload
                // cannot dangle one.
                let header = addr as *mut GcHeader;
                unsafe {
                    let size = (*header).size as usize;
                    debug_assert!(size >= size_of::<GcHeader>());
                    if (*header).is_live() {
                        if (*header).is_marked() {
                            // A survivor: clear the mark and promote it in
                            // place (A1) — the young bit is what a minor
                            // collection partitions on.
                            (*header).set_marked(false);
                            (*header).set_grey(false);
                            (*header).set_young(false);
                        } else {
                            // Dead: clear the live bit (the walk then skips the
                            // slot) before the payload is dropped.
                            (*header).set_live(false);
                            ((*header).vtable.drop)((*header).data_ptr(header));
                            // Reclaim the slot on the size-classed free list
                            // (reused by a later `Gc::new` of the same size),
                            // never freed to the allocator. Sizes beyond the
                            // classes bump forever (rare; the arena grows).
                            if let Some(class) = free_index(size) {
                                note_freed(addr);
                                self.free[class].push(addr);
                            }
                            swept.push(addr);
                            self.live_boxes -= 1;
                            self.live_bytes -= size;
                        }
                    }
                    addr += size;
                }
            }
        }
        // A weak handle's value is held out of every trace, so the sweep is the
        // only thing that can tell it its value is gone — and this is one of the
        // two places a sweep into a dead set exists.
        sweep_weak_handles(&swept);
        // A1: the collection reclassified every survivor, so the cohort is
        // empty until the next allocation.
        self.clear_young();
        self.debug_assert_young_drained();
        self.drain_remembered();
        self.verify_no_marks_left();
        bump_collection_generation();
        // Every box is classified now, so a chunk the sweep left with no live
        // box can go back to the allocator instead of staying committed as a
        // burst's high-water. `young` is already drained, and the swept
        // addresses the caller reaps by are keys only (never dereferenced).
        self.release_dead_chunks();
        swept
    }

    /// A2: clear the remembered set. A full collection reclassifies the whole
    /// heap — every surviving box is promoted to old and the young cohort is
    /// drained — so no old->young edge survives it and the recorded addresses
    /// are stale. The header bits are cleared too, so a slot later reused for
    /// a young box never carries a stale entry (`Gc::new` rewrites the whole
    /// flags word regardless).
    fn drain_remembered(&self) {
        REMEMBERED.with(|slot| {
            let mut list = slot.borrow_mut();
            for &addr in list.iter() {
                // SAFETY: the address came from a live box; boxes are only
                // freed inside a collection and the header outlives the
                // payload as a free-list slot, so the flags write is in
                // bounds.
                unsafe { (*(addr as *mut GcHeader)).set_remembered(false) };
            }
            list.clear();
        });
    }

    /// A2: verify the write barrier's completeness — every live *old* box that
    /// holds a young reference must be in the remembered set. Runs before the
    /// sweep, while the young bits still describe the pre-collection heap.
    ///
    /// Only a miss is fatal (A3 would sweep a reachable box). A remembered box
    /// with no young child is imprecise — it costs one extra trace, never
    /// correctness — and is counted, not asserted: unwinding a store that
    /// overwrote a young value with a primitive would need a delete barrier.
    fn verify_barrier(&self, roots: &[GcAny]) {
        if !verify_barrier_enabled() {
            return;
        }
        // Tracing a mutably-borrowed `RefCell` calls `note_aborted_trace`, so
        // the verifier's own traversal must not abort the real collection.
        let saved_abort = ABORT_SWEEP.with(|abort| abort.get());
        // An old box that is itself unreachable may legitimately still hold a
        // young (or a recycled) address: it is dead garbage the next major will
        // sweep, not a missing barrier. Compute reachability from the precise
        // roots once, and only judge boxes in it. Debug-only and O(live), like
        // the rest of this verifier.
        let reachable: std::collections::HashSet<usize> = {
            let mut reachable = std::collections::HashSet::new();
            let mut work = pinned_roots(roots);
            while let Some(any) = work.pop() {
                if !reachable.insert(any.addr()) {
                    continue;
                }
                // SAFETY: `any` is a live box — a pinned root or a child of one
                // — and the verifier runs at a quiescent point.
                unsafe { any.trace(&mut |child| work.push(child)) };
            }
            reachable
        };
        let mut misses = 0usize;
        let mut imprecise = 0usize;
        let mut offenders: Vec<(&'static str, &'static str, bool)> = Vec::new();
        self.for_each_live(|header| {
            // SAFETY: `header` is a live box for the duration of the walk.
            unsafe {
                if (*header).is_young() {
                    return;
                }
                if !reachable.contains(&(header as usize)) {
                    return;
                }
                let mut has_young_child = false;
                let mut young_child = "";
                let mut recycled = false;
                GcAny(header).trace(&mut |child| {
                    if (*child.0).is_young() {
                        has_young_child = true;
                        if was_freed(child.addr()) {
                            recycled = true;
                        }
                        if young_child.is_empty() {
                            young_child = ((*child.0).vtable.name)();
                        }
                    }
                });
                match ((*header).is_remembered(), has_young_child) {
                    (false, true) => {
                        misses += 1;
                        if offenders.len() < 4 {
                            offenders.push((((*header).vtable.name)(), young_child, recycled));
                        }
                    }
                    (true, false) => imprecise += 1,
                    _ => {}
                }
            }
        });
        ABORT_SWEEP.with(|abort| abort.set(saved_abort));
        assert!(
            misses == 0,
            "write-barrier miss: {misses} old box(es) hold a young reference the barrier never \
             recorded ({imprecise} imprecise entries; third field = the child's address was \
             swept earlier and reused); offenders: {offenders:?}"
        );
    }

    /// A3: after a collection, no live box may carry a mark bit. A minor leaves
    /// the old generation's mark bits alone, so a stray one would make the next
    /// major skip that box — its children would then be swept while reachable,
    /// which is invisible to the minor's own reachability check (that reads no
    /// flags). Runs only when a verifier is enabled (it walks the arena).
    fn verify_no_marks_left(&self) {
        if !verify_minor_enabled() && !verify_barrier_enabled() {
            return;
        }
        let mut stray: Option<(&'static str, bool)> = None;
        self.for_each_live(|header| {
            // SAFETY: `header` belongs to a live box.
            unsafe {
                if (*header).is_marked() && stray.is_none() {
                    stray = Some((((*header).vtable.name)(), (*header).is_young()));
                }
            }
        });
        assert!(
            stray.is_none(),
            "a collection left a mark bit set: {stray:?} (type, is_young)"
        );
    }

    /// A1 invariant: after a collection no live box is young and the cohort
    /// list is empty. Debug-only (the check walks the arena); release relies
    /// on the sweep's per-survivor promotion.
    fn debug_assert_young_drained(&self) {
        #[cfg(debug_assertions)]
        {
            debug_assert!(
                self.young.is_empty(),
                "the young cohort must be drained by every collection"
            );
            self.for_each_live(|header| {
                // SAFETY: `header` belongs to a live box.
                debug_assert!(
                    !unsafe { (*header).is_young() },
                    "a box that survived a collection must be promoted"
                );
            });
        }
    }

    /// Visit every box the given heap-buffered regions name, from the young
    /// cohort's membership table (a minor collection, which sweeps young boxes
    /// alone).
    fn scan_regions_young(&self, regions: &[(*const u8, usize)], visit: &mut dyn FnMut(GcAny)) {
        if self.young.is_empty() {
            return;
        }
        let cap = (self.young.len() * 2).next_power_of_two().max(16);
        let mask = cap - 1;
        let mut table = vec![0usize; cap];
        for &addr in &self.young {
            let mut index = young_slot(addr, mask);
            while table[index] != 0 {
                index = (index + 1) & mask;
            }
            table[index] = addr;
        }
        let find = |addr: usize| {
            let mut index = young_slot(addr, mask);
            loop {
                let slot = table[index];
                if slot == 0 {
                    return None;
                }
                if slot == addr {
                    return Some(GcAny(addr as *mut GcHeader));
                }
                index = (index + 1) & mask;
            }
        };
        self.scan_region_words(regions, &find, visit);
    }

    /// Visit every box the given heap-buffered regions name, from the live
    /// arena (a major collection, which sweeps both generations).
    fn scan_regions_all(&self, regions: &[(*const u8, usize)], visit: &mut dyn FnMut(GcAny)) {
        let live = self.live_sorted();
        if live.is_empty() {
            return;
        }
        let find = |addr: usize| {
            live.binary_search(&addr)
                .ok()
                .map(|index| GcAny(live[index] as *mut GcHeader))
        };
        self.scan_region_words(regions, &find, visit);
    }

    /// The word walk [`scan_regions`] shares between generations; `find`
    /// resolves a word to the box the enclosing collection cares about.
    fn scan_region_words(
        &self,
        regions: &[(*const u8, usize)],
        find: &dyn Fn(usize) -> Option<GcAny>,
        visit: &mut dyn FnMut(GcAny),
    ) {
        // GC-5: most words are not box addresses — two compares beat the
        // membership probe for the rest.
        let (live_low, live_high) = self.live_range();
        for (base, len) in regions {
            let mut addr = *base as usize;
            let end = addr + *len;
            while addr + std::mem::size_of::<usize>() <= end {
                // SAFETY: the region is the live allocation of a queued or
                // running job closure; reads are unaligned.
                let word = unsafe { std::ptr::read_unaligned::<usize>(addr as *const usize) };
                if (live_low..=live_high).contains(&word)
                    && let Some(any) = find(word)
                {
                    visit(any);
                } else if let Some(box_addr) = crate::value::Value::encoded_box_address(word as u64)
                    && (live_low..=live_high).contains(&box_addr)
                    && let Some(any) = find(box_addr)
                {
                    visit(any);
                }
                addr += std::mem::size_of::<usize>();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct Node {
        next: GcCell<Option<Gc<Node>>>,
    }

    impl Trace for Node {
        fn trace(&self, visit: &mut dyn FnMut(GcAny)) {
            self.next.trace(visit);
        }
    }

    #[test]
    fn handles_deref_to_the_payload() {
        let gc = Gc::new(Node::default());
        gc.next.borrow_mut().replace(Gc::new(Node::default()));
        assert!(gc.next.borrow().is_some());
    }

    #[test]
    fn a_400_x_1_mib_string_probe_stays_bounded() {
        let text = "x".repeat(1 << 20);
        for _ in 0..400 {
            let _string = Gc::new(crate::string::JsString::from_utf8(&text));
            with_heap_mut(|heap| {
                heap.collect(&[]);
            });
            let bytes = with_heap(|heap| heap.heap_bytes());
            assert!(
                bytes <= 32 << 20,
                "the accounted heap stayed at {bytes} bytes, over the 32 MiB probe budget"
            );
        }
    }

    #[test]
    fn heap_bytes_counts_out_of_line_string_data() {
        let text = "x".repeat(512);
        let _units = Gc::new(crate::string::JsString::from_utf8(&text));
        let box_bytes = with_heap(|heap| heap.allocated_bytes());
        let total = with_heap(|heap| heap.heap_bytes());
        assert!(
            total >= box_bytes + text.len() * 2,
            "heap_bytes {total} must include the 1024-byte string buffer over {box_bytes} box bytes"
        );
    }

    #[test]
    fn an_incremental_slice_stops_at_its_budget() {
        let root = Gc::new(Node::default());
        {
            let mut current = root;
            for _ in 0..200 {
                let next = Gc::new(Node::default());
                current.next.borrow_mut().replace(next);
                current = next;
            }
        }
        let roots = [root.as_any()];
        let mut no_hook = |_dead: &[usize], _retain: &mut dyn FnMut(GcAny)| {};
        // A budget of 8 cannot mark a 201-node chain: the cycle must stay
        // active rather than drain the graph in one pause.
        assert!(
            with_heap_mut(|heap| heap.collect_incremental(&roots, 8, false, &mut no_hook))
                .is_none(),
            "a budgeted slice must not finish a graph larger than the budget"
        );
        let mut slices = 0;
        loop {
            if with_heap_mut(|heap| heap.collect_incremental(&roots, 64, false, &mut no_hook))
                .is_some()
            {
                break;
            }
            slices += 1;
            assert!(slices < 64, "the slice loop must make progress");
        }
    }

    #[test]
    fn a_box_born_during_the_sweep_survives_and_is_promoted() {
        // A rooted box gives the mark a root other than the mid-sweep box, and
        // the large unreachable cohort makes the arena span several 1 MiB
        // chunks so the first sweep slice cannot finish it.
        let root = Gc::new(Node::default());
        let roots = [root.as_any()];
        {
            let mut garbage = Vec::new();
            for _ in 0..800_000 {
                garbage.push(Gc::new(Node::default()));
            }
        }
        let live_before = with_heap(|heap| heap.live_count());
        let mut no_hook = |_dead: &[usize], _retain: &mut dyn FnMut(GcAny)| {};
        // One call with an unbounded mark budget finishes the mark, then walks
        // only the first sweep slice's bytes.
        assert!(
            with_heap_mut(|heap| heap.collect_incremental(&roots, usize::MAX, false, &mut no_hook))
                .is_none(),
            "the arena must span more than one sweep slice"
        );
        assert!(sweeping_active(), "the cycle must be in its sweep phase");

        // Born after the mark: the sweep would treat it as white unless the
        // allocation tags it. The free list is LIFO, so this reuses a slot in a
        // chunk the cursor already passed and no later slice visits it.
        let probe = Gc::new(Node::default());
        let roots = [root.as_any(), probe.as_any()];
        let mut slices = 0;
        loop {
            if with_heap_mut(|heap| {
                heap.collect_incremental(&roots, usize::MAX, false, &mut no_hook)
            })
            .is_some()
            {
                break;
            }
            slices += 1;
            assert!(slices < 64, "the sweep loop must make progress");
        }
        assert!(!sweeping_active(), "the cycle must have completed");

        let any = probe.as_any();
        // SAFETY: `probe` names a box the cycle just kept alive.
        unsafe {
            assert!((*any.0).is_live(), "a box born during the sweep was freed");
            assert!(!(*any.0).is_young(), "a survivor must be promoted");
            assert!(!(*any.0).is_marked(), "a box must not leave a mark bit set");
            assert!(!(*any.0).is_grey(), "the sweep-born marker must be cleared");
        }
        // The pre-cycle young cohort was classified by the mark, so it is the
        // sweep's to reclaim; only the born box is floating garbage.
        let live_after = with_heap(|heap| heap.live_count());
        assert!(
            live_after < live_before - 600_000,
            "the pre-cycle young garbage must be swept, not promoted ({live_after} of {live_before})"
        );
    }

    #[test]
    fn an_incremental_major_traces_root_scope_slots() {
        // The full and minor paths reach the scope/pin/root-source roots through
        // `pinned_roots`; the incremental path must too. A value held only in a
        // `RootScope` (the shape of a script's completion value) has to survive.
        let kept = Gc::new(Node::default());
        let mut scope = RootScope::new();
        scope.root_box(kept);
        let mut no_hook = |_dead: &[usize], _retain: &mut dyn FnMut(GcAny)| {};
        let mut slices = 0;
        loop {
            if with_heap_mut(|heap| heap.collect_incremental(&[], usize::MAX, false, &mut no_hook))
                .is_some()
            {
                break;
            }
            slices += 1;
            assert!(slices < 64, "the slice loop must make progress");
        }
        // SAFETY: `kept` is the box the scope named for the whole cycle.
        unsafe {
            assert!(
                (*(kept.as_any().0)).is_live(),
                "an incremental major swept a RootScope value"
            );
        }
        drop(scope);
    }

    #[test]
    fn the_size_ladder_rounds_large_boxes_geometrically() {
        assert_eq!(class_size(16), 16);
        assert_eq!(class_size(4000), 4000);
        assert_eq!(class_size(4096), 4096);
        assert_eq!(class_size(4097), 8192);
        assert_eq!(class_size(8192), 8192);
        assert_eq!(class_size(9001), 16384);
        assert_eq!(free_index(8192), Some(256));
        assert_eq!(free_index(16384), Some(257));
        assert_eq!(free_index(9000), None);
    }

    #[test]
    fn a_large_box_churn_reuses_its_class_slot() {
        struct Marker;
        impl Trace for Marker {
            fn trace(&self, _visit: &mut dyn FnMut(GcAny)) {}
        }
        let collect = || with_heap_mut(|heap: &mut Heap| heap.collect(&[]));
        let churn = || {
            let _ = unsafe {
                Gc::<Marker>::with_tail(900_000, 16, |payload, _tail| payload.write(Marker))
            };
            collect();
        };
        churn();
        let committed_after_first = with_heap(|heap| heap.committed_bytes());
        for _ in 0..16 {
            churn();
        }
        let committed = with_heap(|heap| heap.committed_bytes());
        assert!(
            committed <= committed_after_first + (2 << 20),
            "large-box churn grew the arena: {committed} vs {committed_after_first}"
        );
    }

    #[test]
    fn ptr_eq_compares_box_identity() {
        let a = Gc::new(Node::default());
        let b = Gc::new(Node::default());
        assert!(Gc::ptr_eq(a, a));
        assert!(!Gc::ptr_eq(a, b));
        let copied = a;
        assert!(Gc::ptr_eq(copied, a));
    }

    /// A payload that reads a run of handles stored outside itself, in the tail
    /// of its own box: the shape a variable-sized object takes.
    struct Tailed {
        len: usize,
        run: Cell<*mut Gc<Node>>,
    }

    impl Trace for Tailed {
        fn trace(&self, visit: &mut dyn FnMut(GcAny)) {
            for index in 0..self.len {
                // SAFETY: `run` was set by `with_tail`'s initializer to this
                // box's own tail, and `len` is how many handles it wrote there.
                unsafe { (*self.run.get().add(index)).trace(visit) }
            }
        }
    }

    #[test]
    fn a_tail_lives_in_its_own_box_and_is_traced() {
        let start = with_heap(|heap| heap.live_count());
        let child = Gc::new(Node::default());
        let before = with_heap(|heap| heap.allocated_bytes());
        // `Tailed` is two words and the run is two handles: 16 + 16 + 16 = 48
        // bytes, one arena slot for the payload and the run together.
        let tailed: Gc<Tailed> = unsafe {
            Gc::with_tail(
                2 * std::mem::size_of::<Gc<Node>>(),
                std::mem::align_of::<Gc<Node>>(),
                |payload: *mut Tailed, tail| {
                    let run = tail as *mut Gc<Node>;
                    run.write(child);
                    run.add(1).write(child);
                    std::ptr::addr_of_mut!((*payload).len).write(2);
                    std::ptr::addr_of_mut!((*payload).run).write(Cell::new(run));
                },
            )
        };
        assert_eq!(
            with_heap(|heap| heap.allocated_bytes()) - before,
            48,
            "the run is paid for by the box that owns it"
        );
        let live = with_heap(|heap| heap.live_count());
        assert_eq!(live, start + 2, "the payload and its child");
        with_heap_mut(|heap| heap.collect(&[tailed.as_any()]));
        assert_eq!(
            with_heap(|heap| heap.live_count()),
            live,
            "the child is reachable through the payload's tail"
        );
        with_heap_mut(|heap| heap.collect(&[]));
        assert_eq!(with_heap(|heap| heap.live_count()), start);
    }

    #[test]
    fn unreachable_boxes_are_swept() {
        let start = with_heap(|heap| heap.live_count());
        // Create a self-cycle with no external handle.
        {
            let a = Gc::new(Node::default());
            let b = Gc::new(Node::default());
            a.next.borrow_mut().replace(b);
            b.next.borrow_mut().replace(a);
        }
        assert_eq!(with_heap(|heap| heap.live_count()), start + 2);
        with_heap_mut(|heap| heap.collect(&[]));
        assert_eq!(
            with_heap(|heap| heap.live_count()),
            start,
            "cycle is unreachable and swept"
        );
    }

    /// The O(1) byte counter the heap limit reads must agree with the arena walk
    /// a diagnostic asks for: at the start, while boxes are live, after each of
    /// the two sweeps, and after a collection that keeps a survivor.
    #[test]
    fn allocated_bytes_matches_the_arena_walk() {
        let base = with_heap(|heap| (heap.allocated_bytes(), heap.live_bytes()));
        assert_eq!(base.0, base.1, "the counter starts where the walk does");
        let both_counted = |what: &str| {
            assert_eq!(
                with_heap(|heap| heap.allocated_bytes()),
                with_heap(|heap| heap.live_bytes()),
                "{what}: both allocated boxes are counted"
            );
        };
        let back_to_base = |what: &str| {
            assert_eq!(
                with_heap(|heap| (heap.allocated_bytes(), heap.live_bytes())),
                base,
                "{what}: the sweep subtracts what it frees"
            );
        };
        let unreachable_pair = || {
            let a = Gc::new(Node::default());
            let b = Gc::new(Node::default());
            a.next.borrow_mut().replace(b);
            b.next.borrow_mut().replace(a);
        };
        unreachable_pair();
        both_counted("young");
        with_heap_mut(|heap| heap.collect_minor(&[]));
        back_to_base("minor");
        unreachable_pair();
        with_heap_mut(|heap| heap.collect(&[]));
        back_to_base("major");
        let root = Gc::new(Node::default());
        with_heap_mut(|heap| heap.collect(&[root.as_any()]));
        both_counted("survivor");
        assert!(with_heap(|heap| heap.allocated_bytes()) > base.0);
    }

    #[test]
    fn reachable_boxes_survive_collection() {
        let a = Gc::new(Node::default());
        let b = Gc::new(Node::default());
        a.next.borrow_mut().replace(b);
        b.next.borrow_mut().replace(a);
        let start = with_heap(|heap| heap.live_count());
        with_heap_mut(|heap| heap.collect(&[a.as_any()]));
        assert_eq!(
            with_heap(|heap| heap.live_count()),
            start,
            "rooted cycle is kept"
        );
        // Both nodes remain usable through the root.
        assert!(a.next.borrow().is_some());
        assert!(b.next.borrow().is_some());
    }

    #[test]
    fn sweeping_frees_acyclic_graphs_and_reuses_nothing_twice() {
        let start = with_heap(|heap| heap.live_count());
        for _ in 0..100 {
            let head = Gc::new(Node::default());
            head.next.borrow_mut().replace(Gc::new(Node::default()));
        }
        with_heap_mut(|heap| heap.collect(&[]));
        assert_eq!(with_heap(|heap| heap.live_count()), start);
    }

    #[test]
    fn arena_reuses_swept_slots_under_churn() {
        // A5.1: churning same-size boxes with a collection between batches
        // must reuse the swept slots — the arena chunk count stays bounded
        // instead of growing with the allocation count.
        for batch in 0..4 {
            for _ in 0..256 {
                let node = Gc::new(Node::default());
                node.next.borrow_mut().replace(Gc::new(Node::default()));
            }
            with_heap_mut(|heap| heap.collect(&[]));
            assert!(
                with_heap(|heap| heap.chunk_count()) <= 2,
                "batch {batch}: arena grew to {} chunks",
                with_heap(|heap| heap.chunk_count())
            );
            assert!(
                with_heap(|heap| heap.free_count()) >= 128,
                "batch {batch}: free list has {} slots",
                with_heap(|heap| heap.free_count())
            );
        }
    }

    #[test]
    fn a_major_collection_releases_fully_dead_arena_chunks() {
        // The bump arena is append-only unless a sweep releases what it
        // emptied: a burst whose boxes all die must hand its chunks back to
        // the allocator rather than keep the high-water committed (the
        // post-burst shape that retained ~340 MB around a ~0.7 MB live set).
        let (start_live, start_chunks, start_committed) = with_heap(|heap| {
            (
                heap.live_count(),
                heap.chunk_count(),
                heap.committed_bytes(),
            )
        });
        for _ in 0..300_000 {
            std::hint::black_box(Gc::new(Node::default()));
        }
        let (burst_chunks, burst_committed) =
            with_heap(|heap| (heap.chunk_count(), heap.committed_bytes()));
        assert!(
            burst_chunks >= start_chunks + 4,
            "the burst should span several chunks ({start_chunks} -> {burst_chunks})"
        );
        assert!(burst_committed > start_committed + (4 << 20));
        with_heap_mut(|heap| heap.collect(&[]));
        assert_eq!(with_heap(|heap| heap.live_count()), start_live);
        assert_eq!(
            with_heap(|heap| heap.chunk_count()),
            start_chunks,
            "every chunk the burst filled held no live box and should be released"
        );
        assert_eq!(with_heap(|heap| heap.committed_bytes()), start_committed);
        // A fresh allocation after the release takes a new chunk and survives
        // the next collection: the heap is usable, not just smaller.
        let live = Gc::new(Node::default());
        with_heap_mut(|heap| heap.collect(&[live.as_any()]));
        assert_eq!(with_heap(|heap| heap.live_count()), start_live + 1);
        assert!(with_heap(|heap| heap.chunk_count()) <= start_chunks + 1);
    }

    #[test]
    fn repeated_collection_is_idempotent() {
        let a = Gc::new(Node::default());
        let start = with_heap(|heap| heap.live_count());
        with_heap_mut(|heap| heap.collect(&[a.as_any()]));
        with_heap_mut(|heap| heap.collect(&[a.as_any()]));
        with_heap_mut(|heap| heap.collect(&[a.as_any()]));
        assert_eq!(with_heap(|heap| heap.live_count()), start);
        let child = Gc::new(Node::default());
        write_barrier_handle(&*a, child);
        a.next.borrow_mut().replace(child);
        with_heap_mut(|heap| heap.collect(&[]));
        assert_eq!(
            with_heap(|heap| heap.live_count()),
            start - 1,
            "only the root survives"
        );
        let _ = std::hint::black_box(a);
    }

    #[test]
    fn barrier_records_an_old_to_young_edge() {
        set_verify_barrier(true);
        let a = Gc::new(Node::default());
        // Promote `a` with it as the only root.
        with_heap_mut(|heap| heap.collect(&[a.as_any()]));
        // A young child stored into the now-old `a` must be recorded...
        let child = Gc::new(Node::default());
        write_barrier_handle(&*a, child);
        assert_eq!(remembered_count(), 1);
        // ...which satisfies the collection's own verifier, and the set is
        // drained afterwards (a full collection leaves no young boxes).
        with_heap_mut(|heap| heap.collect(&[a.as_any()]));
        assert_eq!(remembered_count(), 0);
        // SAFETY: `a` survived the collection.
        unsafe { assert!(!(*a.as_any().0).is_remembered()) };
        let _ = std::hint::black_box((a, child));
    }

    #[test]
    #[should_panic(expected = "write-barrier miss")]
    fn a_missing_barrier_is_detected() {
        set_verify_barrier(true);
        let a = Gc::new(Node::default());
        with_heap_mut(|heap| heap.collect(&[a.as_any()]));
        // A young child stored WITHOUT the barrier: the collector must catch
        // it rather than sweep the child at the next collection.
        let child = Gc::new(Node::default());
        a.next.borrow_mut().replace(child);
        with_heap_mut(|heap| heap.collect(&[a.as_any()]));
    }

    #[test]
    fn boxes_are_born_young_and_promoted_in_place() {
        let a = Gc::new(Node::default());
        let doomed = Gc::new(Node::default());
        // SAFETY: both handles are live boxes.
        unsafe {
            assert!((*a.as_any().0).is_young(), "a fresh box is young");
            assert!((*doomed.as_any().0).is_young(), "a fresh box is young");
        }
        assert!(with_heap(|heap| heap.young_count()) >= 2);
        // The collection promotes the rooted survivor in place, sweeps the
        // unrooted box, and drains the cohort.
        with_heap_mut(|heap| heap.collect(&[a.as_any()]));
        // SAFETY: `a` survived the collection.
        unsafe {
            assert!(
                !(*a.as_any().0).is_young(),
                "a survivor is promoted in place"
            );
        }
        assert_eq!(with_heap(|heap| heap.young_count()), 0);
        // A fresh allocation starts the next cohort.
        let fresh = Gc::new(Node::default());
        // SAFETY: `fresh` is live.
        unsafe { assert!((*fresh.as_any().0).is_young()) };
        assert_eq!(with_heap(|heap| heap.young_count()), 1);
        let _ = std::hint::black_box((a, fresh));
    }

    #[test]
    fn minor_keeps_a_young_box_reached_through_the_remembered_set() {
        let old = Gc::new(Node::default());
        // Promote `old` (it is the only root).
        with_heap_mut(|heap| heap.collect(&[old.as_any()]));
        // A young child stored into the now-old box: the barrier records the
        // edge, which is the only thing that can reach the child (the minor is
        // given no precise root).
        let child = Gc::new(Node::default());
        write_barrier_handle(&*old, child);
        old.next.borrow_mut().replace(child);
        let swept = with_heap_mut(|heap| heap.collect_minor(&[]));
        assert!(swept.is_empty(), "the recorded edge kept the child alive");
        assert_eq!(with_heap(|heap| heap.young_count()), 0);
        assert!(old.next.borrow().is_some());
        let _ = std::hint::black_box((old, child, swept));
    }

    #[test]
    fn minor_sweeps_an_unreachable_young_box() {
        let live = Gc::new(Node::default());
        with_heap_mut(|heap| heap.collect(&[live.as_any()]));
        let doomed = Gc::new(Node::default());
        let swept = with_heap_mut(|heap| heap.collect_minor(&[live.as_any()]));
        assert_eq!(
            swept,
            vec![doomed.as_any().addr()],
            "the unrooted young box is swept"
        );
        // The old generation is untouched.
        assert_eq!(with_heap(|heap| heap.young_count()), 0);
        let _ = std::hint::black_box((live, doomed));
    }

    #[test]
    fn a_major_after_a_minor_still_traces_the_old_generation() {
        let old = Gc::new(Node::default());
        with_heap_mut(|heap| heap.collect(&[old.as_any()]));
        let child = Gc::new(Node::default());
        write_barrier_handle(&*old, child);
        old.next.borrow_mut().replace(child);
        // The minor promotes `child`. It must leave no old mark bit behind: the
        // minor sweep clears only young marks, so a stray one would make the
        // next major skip that box's children.
        let swept = with_heap_mut(|heap| heap.collect_minor(&[]));
        assert!(swept.is_empty());
        let grandchild = Gc::new(Node::default());
        write_barrier_handle(&*child, grandchild);
        child.next.borrow_mut().replace(grandchild);
        let swept = with_heap_mut(|heap| heap.collect(&[old.as_any()]));
        assert!(
            !swept.contains(&grandchild.as_any().addr()),
            "the major must reach through the minor-promoted child"
        );
        let _ = std::hint::black_box((old, child, grandchild, swept));
    }

    #[test]
    #[should_panic(expected = "minor collection would sweep a reachable box")]
    fn minor_verify_detects_a_missing_barrier() {
        // The A2 verifier catches the missing barrier first, and this test is
        // about the minor's own net, so it is switched off.
        set_verify_barrier(false);
        set_verify_minor(true);
        let root = Gc::new(Node::default());
        with_heap_mut(|heap| heap.collect(&[root.as_any()]));
        // An old->old edge: no barrier needed, and the major below reaches it.
        let mid = Gc::new(Node::default());
        root.next.borrow_mut().replace(mid);
        with_heap_mut(|heap| heap.collect(&[root.as_any()]));
        // The bug: an old->young store with no barrier, two hops from the root,
        // so the minor's own mark cannot reach it (it stops at the old `mid`)
        // while a full mark can.
        let leaf = Gc::new(Node::default());
        mid.next.borrow_mut().replace(leaf);
        with_heap_mut(|heap| heap.collect_minor(&[root.as_any()]));
    }

    #[test]
    fn a_minor_traces_only_an_old_arrays_dirty_slots() {
        use crate::object::ArraySlots;
        // A5.1: the low-water mark bounds what a minor scans. Fill the buffer so
        // a full trace has plenty to visit, promote it, then append one young
        // element and check both that the scan is bounded and that the young
        // element survives it.
        let undef = crate::value::Value::Undefined;
        let mut elements = vec![undef; 8];
        let old: Vec<Gc<crate::object::JsObject>> = (0..6)
            .map(|_| crate::object::JsObject::ordinary_object_create(None))
            .collect();
        for (index, object) in old.iter().enumerate() {
            elements[index] = crate::value::Value::Object(*object);
        }
        let slots = Gc::new(ArraySlots::new(elements, 8.0));
        // Promote the array and its six elements.
        with_heap_mut(|heap| heap.collect(&[slots.as_any()]));
        let child = crate::object::JsObject::ordinary_object_create(None);
        slots.elements_mut()[6] = crate::value::Value::Object(child);
        write_barrier_element(&*slots, crate::value::Value::Object(child), 6);
        // The bound is real: the dirty trace visits slot 6 onwards (slot 7 is a
        // hole, so only the child), while the full trace visits every element.
        let mut dirty_visits = 0;
        // SAFETY: `slots` is a live old box.
        unsafe { slots.as_any().trace_dirty(&mut |_| dirty_visits += 1) };
        assert_eq!(
            dirty_visits, 1,
            "only the slots at or after the mark are visited"
        );
        let mut full_visits = 0;
        // SAFETY: as above.
        unsafe { slots.as_any().trace(&mut |_| full_visits += 1) };
        assert_eq!(
            full_visits, 7,
            "the full trace visits every live element (six old + the young child)"
        );
        // And the bound is sound: the young element is reachable only through
        // the old array, so the minor must mark (and promote) it.
        let swept = with_heap_mut(|heap| heap.collect_minor(&[]));
        assert!(swept.is_empty(), "the young element survived: {swept:?}");
        assert!(child.as_any().is_live());
    }

    #[test]
    fn arena_walk_multi_chunk_varied_sizes() {
        #[derive(Default)]
        struct Wide {
            next: GcCell<Option<Gc<Node>>>,
            /// Padding only: it widens the box so the loop spans several
            /// arena chunks.
            #[allow(dead_code)]
            pad: [u64; 32],
        }

        impl Trace for Wide {
            fn trace(&self, visit: &mut dyn FnMut(GcAny)) {
                self.next.trace(visit);
            }
        }

        for round in 0..8 {
            let mut keep: Vec<Gc<Wide>> = Vec::new();
            for i in 0..8000 {
                let wide = Gc::new(Wide::default());
                wide.next.borrow_mut().replace(Gc::new(Node::default()));
                if i % 7 == 0 {
                    keep.push(wide);
                }
            }
            let roots: Vec<GcAny> = keep.iter().map(|wide| wide.as_any()).collect();
            with_heap_mut(|heap| heap.collect(&roots));
            for wide in &keep {
                assert!(
                    wide.next.borrow().is_some(),
                    "round {round}: dropped a root"
                );
            }
        }
    }

    /// The collector's tables travel with the heap: a box allocated under one
    /// state is invisible to a collection of another, and is still there when
    /// its own state is entered again.
    #[test]
    fn an_entered_heap_is_the_one_the_collector_uses() {
        let first = HeapState::new();
        let second = HeapState::new();

        enter(&first);
        let kept = Gc::new(Node::default());
        assert_eq!(with_heap(|heap| heap.live_count()), 1);

        enter(&second);
        assert_eq!(
            with_heap(|heap| heap.live_count()),
            0,
            "a different heap must not see the first one's boxes"
        );
        with_heap_mut(|heap| heap.collect(&[]));
        assert_eq!(with_heap(|heap| heap.live_count()), 0);
        leave();

        assert_eq!(
            with_heap(|heap| heap.live_count()),
            1,
            "leaving restores the enclosing heap"
        );
        with_heap_mut(|heap| heap.collect(&[kept.as_any()]));
        assert_eq!(
            with_heap(|heap| heap.live_count()),
            1,
            "the rooted box survives"
        );
        leave();

        let _ = std::hint::black_box((first, second, kept));
    }

    /// The safe-point pacing counter belongs to the heap: a second heap does
    /// not inherit the first one's spent budget.
    #[test]
    fn a_live_payloads_destructor_runs_when_the_heap_goes() {
        // A payload's `Drop` is what releases a resource the box owns: the host
        // memory behind a borrowed block, a wrapper's table entry. The arena is
        // raw bytes, so a box still live when its heap goes used to release
        // nothing — the destructor ran only if a sweep happened first.
        use std::cell::Cell as StdCell;
        use std::rc::Rc;

        struct Counted(Rc<StdCell<usize>>);
        impl Trace for Counted {
            fn trace(&self, _visit: &mut dyn FnMut(GcAny)) {}
        }
        impl Drop for Counted {
            fn drop(&mut self) {
                self.0.set(self.0.get() + 1);
            }
        }

        let drops = Rc::new(StdCell::new(0));
        {
            let state = HeapState::new();
            enter(&state);
            // The box stays live and rooted (no collection runs), so nothing but
            // the heap's teardown can run its destructor.
            let _ = Gc::new(Counted(Rc::clone(&drops)));
            leave();
        }
        assert_eq!(
            drops.get(),
            1,
            "a box live at teardown must still run its Drop"
        );
    }

    #[test]
    fn the_allocation_budget_is_per_heap() {
        let first = HeapState::new();
        let second = HeapState::new();
        // The budget is bytes, so this many small boxes spend it; the loop is
        // not `0..ALLOC_BUDGET` repetitions.
        let boxes = boxes_to_spend_the_budget();

        enter(&first);
        for _ in 0..boxes {
            let _ = Gc::new(Node::default());
        }
        assert!(
            allocation_budget_exceeded(),
            "the first heap spent its budget"
        );

        enter(&second);
        assert!(
            !allocation_budget_exceeded(),
            "a fresh heap starts its own budget"
        );
        leave();
        leave();
    }

    /// How many `Node` boxes spend [`ALLOC_BUDGET`]. The budget counts bytes, so
    /// this is the floor-division count plus one, not the budget itself.
    fn boxes_to_spend_the_budget() -> usize {
        let per_box = round_up(std::mem::size_of::<GcBox<Node>>(), ARENA_GRANULARITY);
        (ALLOC_BUDGET as usize / per_box) + 1
    }

    /// The safe-point budget is bytes, not boxes: a few large boxes must spend
    /// it, because a count-based budget is blind to them (that is how Octane
    /// `typescript` grew the arena with the collector never asked).
    #[test]
    fn the_allocation_budget_counts_bytes_not_boxes() {
        let state = HeapState::new();
        enter(&state);
        let per_box = round_up(std::mem::size_of::<GcBox<Node>>(), ARENA_GRANULARITY);
        let boxes = boxes_to_spend_the_budget();
        for _ in 0..boxes {
            let _ = Gc::new(Node::default());
        }
        assert!(
            allocation_budget_exceeded(),
            "a modest number of boxes spends the byte budget"
        );
        assert!(
            (boxes as u64) * (per_box as u64) >= ALLOC_BUDGET,
            "the allocations' byte total crossed the budget"
        );
        assert!(
            boxes < ALLOC_BUDGET as usize,
            "the budget is bytes: {boxes} boxes is far fewer than {ALLOC_BUDGET}"
        );
        leave();
    }

    /// A minor is paced by the cohort's bytes as well as its length, so a few
    /// large boxes still arm one.
    #[test]
    fn the_young_cohort_tracks_bytes_not_only_boxes() {
        let state = HeapState::new();
        enter(&state);
        let before = with_heap(|heap| heap.young_bytes());
        let box_ = Gc::new(Node::default());
        let per_box = round_up(std::mem::size_of::<GcBox<Node>>(), ARENA_GRANULARITY);
        assert_eq!(
            with_heap(|heap| heap.young_bytes()),
            before + per_box,
            "the cohort's byte total grows with each allocation"
        );
        let _ = std::hint::black_box(box_);
        leave();
    }

    /// The precise-root instrument: a box reachable only from a Rust local is
    /// swept by a collection, and a [`RootScope`] is what keeps it. This is the
    /// shape every builtin must convert to (see `.notes/gc-redesign.md`).
    #[test]
    fn a_root_scope_keeps_a_box_alive_without_the_stack_scan() {
        use crate::handle::Handle;
        use crate::string::JsString;
        use crate::value::Value;

        let state = HeapState::new();
        enter(&state);
        let value = Value::String(Handle::new(JsString::from_utf8("kept")));

        {
            let mut scope = RootScope::new();
            scope.root_value(value);
            let swept = with_heap_mut(|heap| heap.collect(&[]));
            assert!(swept.is_empty(), "the scoped value survives a collection");
        }

        // Same local, scope gone: it is not a root, so the collection is
        // entitled to sweep it.
        let swept = with_heap_mut(|heap| heap.collect(&[]));
        assert_eq!(swept.len(), 1, "an unrooted Rust local is collectible");
        leave();
    }

    #[test]
    fn an_empty_major_widens_the_growth_factor_without_disabling_it() {
        let state = HeapState::new();
        enter(&state);
        assert_eq!(major_growth(), MAJOR_GROWTH_BASE);
        note_collection(0);
        assert_eq!(
            major_growth(),
            MAJOR_GROWTH_AFTER_EMPTY,
            "a sweep that freed nothing defers the next major"
        );
        assert!(
            major_growth() < usize::MAX,
            "the deferral is a bounded factor, not a latch: the heap must still be collectable"
        );
        note_collection(7);
        assert_eq!(
            major_growth(),
            MAJOR_GROWTH_BASE,
            "a sweep that reclaimed resets the ordinary doubling"
        );
        note_collection(0);
        reset_allocation_budget();
        assert_eq!(
            major_growth(),
            MAJOR_GROWTH_BASE,
            "a script boundary restores the base factor"
        );
        leave();
    }

    #[test]
    fn an_empty_minor_widens_the_cohort_multiple_without_latching() {
        let state = HeapState::new();
        enter(&state);
        assert_eq!(minor_growth(), MINOR_GROWTH_BASE);
        note_minor_collection(0);
        assert_eq!(minor_growth(), 2, "an empty cohort defers the next minor");
        note_minor_collection(0);
        assert_eq!(minor_growth(), 4);
        for _ in 0..10 {
            note_minor_collection(0);
        }
        assert_eq!(
            minor_growth(),
            MINOR_GROWTH_MAX,
            "the deferral is capped, so the cohort stays bounded"
        );
        assert!(
            minor_growth() < usize::MAX,
            "a bounded multiple, not a latch"
        );
        note_minor_collection(3);
        assert_eq!(
            minor_growth(),
            MINOR_GROWTH_BASE,
            "a reclaiming minor resets the multiple"
        );
        note_minor_collection(0);
        reset_allocation_budget();
        assert_eq!(minor_growth(), MINOR_GROWTH_BASE);
        leave();
    }

    /// A pin is released through the heap it was taken in, not through the one
    /// entered when it drops: a host's handle can outlive that entry, and the
    /// box would stay rooted in its own heap forever.
    #[test]
    fn a_pin_is_released_through_its_own_heap() {
        use crate::handle::Handle;
        use crate::string::JsString;
        use crate::value::Value;

        let first = HeapState::new();
        let second = HeapState::new();

        enter(&first);
        let value = Value::String(Handle::new(JsString::from_utf8("pinned in the first")));
        let held = pin(value);
        leave();

        enter(&second);
        drop(held);
        leave();

        enter(&first);
        let swept = with_heap_mut(|heap| heap.collect(&[]));
        assert_eq!(
            swept,
            vec![string_box_addr(value)],
            "the released pin no longer roots its value"
        );
        leave();
    }

    /// A weak handle belongs to the heap that registered it: a collection of
    /// another heap neither sees nor drains it.
    #[test]
    fn weak_handles_belong_to_the_heap_that_registered_them() {
        use crate::handle::Handle;
        use crate::string::JsString;
        use crate::value::Value;

        let first = HeapState::new();
        let second = HeapState::new();

        enter(&first);
        let value = Value::String(Handle::new(JsString::from_utf8("weak in the first heap")));
        let weak = weak_new(value);
        leave();

        enter(&second);
        with_heap_mut(|heap| heap.collect(&[]));
        leave();

        enter(&first);
        assert_eq!(
            weak_get(weak),
            Some(value),
            "another heap's collection must not drain it"
        );
        let swept = with_heap_mut(|heap| heap.collect(&[]));
        assert!(
            swept.contains(&string_box_addr(value)),
            "the unrooted value is swept with its own heap: {swept:?}"
        );
        assert_eq!(weak_get(weak), None);
        leave();
    }
    /// A heap cell belongs to the heap that created it — the property a cache
    /// of handles needs, since a `Handle` from one arena means nothing in
    /// another.
    #[test]
    fn a_heap_cell_belongs_to_its_heap() {
        let first = HeapState::new();
        let second = HeapState::new();

        enter(&first);
        let first_value = with_heap_cell(
            || Cell::new(0u64),
            |cell| {
                cell.set(cell.get() + 1);
                cell.get()
            },
        );
        assert_eq!(first_value, 1);
        leave();

        enter(&second);
        let second_value = with_heap_cell(
            || Cell::new(0u64),
            |cell| {
                cell.set(cell.get() + 1);
                cell.get()
            },
        );
        assert_eq!(second_value, 1, "a second heap starts its own cell");
        leave();

        enter(&first);
        let kept = with_heap_cell(|| Cell::new(0u64), |cell| cell.get());
        assert_eq!(kept, 1, "the first heap kept its own cell");
        leave();
    }

    /// The box address a string value points at.
    fn string_box_addr(value: crate::value::Value) -> usize {
        match value.kind() {
            crate::value::ValueKind::String(handle) => handle.as_any().addr(),
            other => panic!("expected a string value, got {other:?}"),
        }
    }

    thread_local! {
        /// What each weak callback firing saw: whether the handle was already
        /// empty when the callback ran.
        static CALLBACK_SAW: RefCell<Vec<bool>> = const { RefCell::new(Vec::new()) };
    }

    /// A weak handle holds its value *out* of the roots — the collector is free to
    /// sweep it, and the handle then answers `None` — while a value something else
    /// roots survives with its handle answering.
    #[test]
    fn a_weak_handle_does_not_root_its_value() {
        use crate::handle::Handle;
        use crate::string::JsString;
        use crate::value::Value;

        let weak_only = Value::String(Handle::new(JsString::from_utf8("weak only")));
        let also_rooted = Value::String(Handle::new(JsString::from_utf8("also rooted")));
        let weak_only_handle = weak_new(weak_only);
        let also_rooted_handle = weak_new(also_rooted);
        let _root = pin(also_rooted);

        let swept = with_heap_mut(|heap| heap.collect(&[]));
        assert!(
            swept.contains(&string_box_addr(weak_only)),
            "a weakly-held value was kept alive: {swept:?}"
        );
        assert_eq!(
            weak_get(weak_only_handle),
            None,
            "the handle still answers for a swept value"
        );
        let still_there = weak_get(also_rooted_handle).expect("a rooted value stays reachable");
        assert_eq!(string_box_addr(still_there), string_box_addr(also_rooted));

        weak_clear(weak_only_handle);
        weak_clear(also_rooted_handle);
    }

    /// The death callback runs once, after the collection, and the handle is
    /// already empty when it does — which is what stops it resurrecting what it is
    /// told about.
    #[test]
    fn a_weak_callback_fires_once_with_the_handle_already_empty() {
        use crate::handle::Handle;
        use crate::string::JsString;
        use crate::value::Value;

        CALLBACK_SAW.with(|saw| saw.borrow_mut().clear());
        let value = Value::String(Handle::new(JsString::from_utf8("doomed")));
        let handle = weak_new(value);
        weak_set_callback(
            handle,
            Box::new(move || {
                let empty = weak_get(handle).is_none();
                CALLBACK_SAW.with(|saw| saw.borrow_mut().push(empty));
            }),
        );

        let swept = with_heap_mut(|heap| heap.collect(&[]));
        assert!(swept.contains(&string_box_addr(value)), "{swept:?}");
        // Queued, not run: the sweep cannot run host code.
        assert!(CALLBACK_SAW.with(|saw| saw.borrow().is_empty()));
        for callback in take_pending_weak_callbacks() {
            callback();
        }
        assert_eq!(CALLBACK_SAW.with(|saw| saw.borrow().clone()), vec![true]);

        // A second collection queues nothing: the entry is spent.
        with_heap_mut(|heap| {
            heap.collect(&[]);
        });
        assert!(take_pending_weak_callbacks().is_empty());
        assert!(weak_get(handle).is_none());
        weak_clear(handle);
    }

    /// The other sweep site: a *young* weak target dies in a minor collection and
    /// the handle learns there. Hooking only the major is the mistake
    /// `.notes/host-object-gc.md` §6 names, so this is the test that catches it.
    #[test]
    fn a_minor_sweep_empties_a_weak_handle() {
        use crate::handle::Handle;
        use crate::string::JsString;
        use crate::value::Value;

        let value = Value::String(Handle::new(JsString::from_utf8("young")));
        let handle = weak_new(value);
        let swept = with_heap_mut(|heap| heap.collect_minor(&[]));
        assert!(swept.contains(&string_box_addr(value)), "{swept:?}");
        assert!(
            weak_get(handle).is_none(),
            "the minor sweep did not tell the handle"
        );
        weak_clear(handle);
    }

    /// A traced reference is the strong half of the host bridge: the value it
    /// names survives a collection with no other root, and the host's reset is
    /// what lets it die (`v8::TracedReference<T>` plus `ResetRoot`).
    #[test]
    fn a_traced_reference_roots_until_the_host_resets_it() {
        use crate::handle::Handle;
        use crate::string::JsString;
        use crate::value::Value;

        let value = Value::String(Handle::new(JsString::from_utf8("traced")));
        let addr = string_box_addr(value);
        let traced = traced_new(value);

        let swept = with_heap_mut(|heap| heap.collect(&[]));
        assert!(
            !swept.contains(&addr),
            "the traced value was swept: {swept:?}"
        );
        assert_eq!(traced_get(&traced), Some(value));

        // The host's collector frees the C++ object that owned the reference.
        traced_reset(&traced);
        assert_eq!(traced_get(&traced), None);
        let swept = with_heap_mut(|heap| heap.collect(&[]));
        assert!(
            swept.contains(&addr),
            "the reset reference still rooted its value: {swept:?}"
        );
    }

    thread_local! {
        /// Whether the test policy is installed (so other tests on this thread
        /// see an inactive policy that says "still a root").
        static POLICY_ACTIVE: Cell<bool> = const { Cell::new(false) };
        /// The host's answer to `IsRoot`.
        static POLICY_ROOTED: Cell<bool> = const { Cell::new(true) };
        /// The ids the deferred `ResetRoot` drain reported.
        static POLICY_RESETS: RefCell<Vec<u64>> = const { RefCell::new(Vec::new()) };
    }

    struct TestPolicy;

    impl TracedRootPolicy for TestPolicy {
        fn is_root(&self, _id: u64) -> bool {
            if !POLICY_ACTIVE.with(Cell::get) {
                return true;
            }
            POLICY_ROOTED.with(Cell::get)
        }

        fn reset_root(&self, id: u64) {
            POLICY_RESETS.with(|resets| resets.borrow_mut().push(id));
        }
    }

    static TEST_POLICY: TestPolicy = TestPolicy;

    /// E1's reverse direction, engine-driven: the host says a traced reference
    /// is no longer a root, the engine drops it before marking, and the host is
    /// told through the deferred `ResetRoot` drain.
    #[test]
    fn the_engine_asks_the_host_whether_a_traced_reference_is_still_a_root() {
        use crate::handle::Handle;
        use crate::string::JsString;
        use crate::value::Value;

        struct ActiveGuard;
        impl Drop for ActiveGuard {
            fn drop(&mut self) {
                POLICY_ACTIVE.with(|active| active.set(false));
            }
        }

        POLICY_ACTIVE.with(|active| active.set(true));
        POLICY_ROOTED.with(|rooted| rooted.set(true));
        POLICY_RESETS.with(|resets| resets.borrow_mut().clear());
        let _guard = ActiveGuard;
        set_traced_root_policy(&TEST_POLICY);

        let value = Value::String(Handle::new(JsString::from_utf8("disowned")));
        let addr = string_box_addr(value);
        let traced = traced_new(value);

        // The host still holds it: it roots.
        let swept = with_heap_mut(|heap| heap.collect(&[]));
        assert!(
            !swept.contains(&addr),
            "the rooted value was swept: {swept:?}"
        );
        assert!(POLICY_RESETS.with(|resets| resets.borrow().is_empty()));

        // The host's collector frees the owning object and says so.
        POLICY_ROOTED.with(|rooted| rooted.set(false));
        let swept = with_heap_mut(|heap| heap.collect(&[]));
        assert!(
            swept.contains(&addr),
            "the disowned value survived: {swept:?}"
        );
        assert_eq!(traced_get(&traced), None, "the disowned root still reads");
        assert!(
            POLICY_RESETS.with(|resets| resets.borrow().is_empty()),
            "the sweep ran the host's ResetRoot itself"
        );
        for callback in take_pending_traced_resets() {
            callback();
        }
        assert_eq!(
            POLICY_RESETS.with(|resets| resets.borrow().clone()),
            vec![traced.id()]
        );
    }

    /// The guaranteed pass: it runs after the first pass, and even when the
    /// first pass clears the handle (`SetSecondPassCallback`).
    #[test]
    fn a_second_pass_runs_after_the_first_and_even_if_the_handle_is_cleared() {
        thread_local! {
            static ORDER: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
        }

        use crate::handle::Handle;
        use crate::string::JsString;
        use crate::value::Value;

        ORDER.with(|order| order.borrow_mut().clear());
        let value = Value::String(Handle::new(JsString::from_utf8("doomed")));
        let handle = weak_new(value);
        weak_set_callback(
            handle,
            Box::new(move || {
                ORDER.with(|order| order.borrow_mut().push(1));
                weak_clear(handle);
            }),
        );
        weak_set_second_pass_callback(
            handle,
            Box::new(|| ORDER.with(|order| order.borrow_mut().push(2))),
        );

        with_heap_mut(|heap| heap.collect(&[]));
        assert!(
            ORDER.with(|order| order.borrow().is_empty()),
            "the sweep ran host code"
        );

        for callback in take_pending_weak_callbacks() {
            callback();
        }
        assert_eq!(ORDER.with(|order| order.borrow().clone()), vec![1]);

        for callback in take_pending_weak_second_pass_callbacks() {
            callback();
        }
        assert_eq!(ORDER.with(|order| order.borrow().clone()), vec![1, 2]);

        // Spent: a second collection queues neither pass.
        with_heap_mut(|heap| heap.collect(&[]));
        assert!(take_pending_weak_callbacks().is_empty());
        assert!(take_pending_weak_second_pass_callbacks().is_empty());
    }

    /// A registered root source keeps its boxes alive exactly as a pin does.
    /// is the mechanism a handle table outside the heap uses — the `ffi` tables a
    /// `JSValueRef` is an id into — and it is pinned precisely: `Heap::collect`
    /// does not scan, so the only questions are membership in the swept set, and
    /// the registry is consulted rather than remembered.
    #[test]
    fn a_registered_root_source_keeps_its_boxes_alive() {
        use crate::handle::Handle;
        use crate::string::JsString;
        use crate::value::Value;

        thread_local! {
            static SOURCE_ROOTS: RefCell<Vec<Value>> = const { RefCell::new(Vec::new()) };
        }
        struct TestSource;
        impl RootSource for TestSource {
            fn roots(&self, visit: &mut dyn FnMut(GcAny)) {
                SOURCE_ROOTS.with(|roots| {
                    for value in roots.borrow().iter() {
                        value.trace(visit);
                    }
                });
            }
        }
        static TEST_SOURCE: TestSource = TestSource;
        register_root_source(&TEST_SOURCE);

        let sourced = Value::String(Handle::new(JsString::from_utf8("sourced")));
        let peer = Value::String(Handle::new(JsString::from_utf8("peer")));
        let sourced_box = string_box_addr(sourced);
        let peer_box = string_box_addr(peer);
        SOURCE_ROOTS.with(|roots| roots.borrow_mut().push(sourced));

        let swept = with_heap_mut(|heap| heap.collect(&[]));
        assert!(
            !swept.contains(&sourced_box),
            "a registered source's box was swept: {swept:?}"
        );
        assert!(
            swept.contains(&peer_box),
            "a box no source holds survived: {swept:?}"
        );

        // Emptying the source puts the box back where an unsourced collection
        // can reach it: what the collector consults is the source's *answer*.
        SOURCE_ROOTS.with(|roots| roots.borrow_mut().clear());
        let swept = with_heap_mut(|heap| heap.collect(&[]));
        assert!(
            swept.contains(&sourced_box),
            "an emptied source still rooted the box: {swept:?}"
        );
    }

    /// The live-box walk is the collector's own graph: every live box, its
    /// payload's type name, its footprint, and the boxes its vtable `trace`
    /// reports. The type test is the load-bearing part — it is what lets a caller
    /// read a box it only knows by address — so it is pinned against two distinct
    /// types whose boxes coexist, which is what a vtable-address test would get
    /// wrong (two uses of a `const` vtable need not share an address; the
    /// payload's `TypeId` is what makes it right).
    #[test]
    fn the_live_box_walk_reports_each_box_its_type_and_its_edges() {
        use crate::handle::Handle;

        struct Leaf(u32);
        impl Trace for Leaf {
            fn trace(&self, _visit: &mut dyn FnMut(GcAny)) {}
        }
        struct Root(Handle<Leaf>);
        impl Trace for Root {
            fn trace(&self, visit: &mut dyn FnMut(GcAny)) {
                self.0.trace(visit);
            }
        }

        let leaf: Handle<Leaf> = Handle::new(Leaf(7));
        assert_eq!(leaf.0, 7);
        let root: Handle<Root> = Handle::new(Root(leaf));
        let leaf_addr = leaf.as_any().addr();
        let root_addr = root.as_any().addr();

        let mut root_seen = None;
        let mut leaf_seen = None;
        with_heap(|heap| {
            heap.for_each_live_box(|any, name, size, edges| {
                if any.addr() == root_addr {
                    let edges: Vec<usize> = edges.iter().map(|edge| edge.addr()).collect();
                    root_seen = Some((any.is::<Root>(), any.is::<Leaf>(), name, size, edges));
                }
                if any.addr() == leaf_addr {
                    leaf_seen = Some((any.is::<Leaf>(), any.is::<Root>(), name, size));
                }
            });
        });

        let (root_is_root, root_is_leaf, name, size, edges) = root_seen.expect("the root box");
        assert!(
            root_is_root && !root_is_leaf,
            "the type test confused two boxes"
        );
        assert!(name.contains("Root"), "{name}");
        assert!(size >= std::mem::size_of::<Root>(), "{size}");
        assert!(
            edges.contains(&leaf_addr),
            "the root's edge reaches the leaf: {edges:?}"
        );

        let (leaf_is_leaf, leaf_is_root, _, leaf_size) = leaf_seen.expect("the leaf box");
        assert!(
            leaf_is_leaf && !leaf_is_root,
            "the type test confused two boxes"
        );
        assert!(leaf_size >= std::mem::size_of::<Leaf>(), "{leaf_size}");
    }

    /// A handle a host keeps in its own memory is invisible to the conservative
    /// stack scan, so a pin is the only thing that can keep it alive.
    #[test]
    fn a_pin_roots_a_value_the_stack_scan_cannot_see() {
        use crate::handle::Handle;
        use crate::string::JsString;
        use crate::value::Value;

        let pinned = Value::String(Handle::new(JsString::from_utf8("pinned")));
        let peer = Value::String(Handle::new(JsString::from_utf8("peer")));
        let pinned_box = string_box_addr(pinned);
        let peer_box = string_box_addr(peer);

        let pin = pin(pinned);

        // `Heap::collect` is the deterministic entry point — no stack scan — so
        // neither value is a root unless it was pinned.
        let swept = with_heap_mut(|heap| heap.collect(&[]));
        assert!(
            !swept.contains(&pinned_box),
            "the pinned box was swept: {swept:?}"
        );
        assert!(
            swept.contains(&peer_box),
            "the unpinned peer survived: {swept:?}"
        );

        // Releasing the pin puts the box back where an unpinned collection can
        // reach it.
        drop(pin);
        let swept = with_heap_mut(|heap| heap.collect(&[]));
        assert!(
            swept.contains(&pinned_box),
            "a released pin still rooted the box: {swept:?}"
        );
    }

    /// A minor collection sees the pins too: it is the common one.
    #[test]
    fn a_pin_survives_a_minor_collection() {
        use crate::handle::Handle;
        use crate::string::JsString;
        use crate::value::Value;

        let value = Value::String(Handle::new(JsString::from_utf8("pinned")));
        let boxed = string_box_addr(value);

        let pin = pin(value);
        let swept = with_heap_mut(|heap| heap.collect_minor(&[]));
        assert!(
            !swept.contains(&boxed),
            "a minor swept the pinned box: {swept:?}"
        );
        drop(pin);
    }

    /// Pinning a value with no heap box is a no-op, so a caller never has to
    /// test for one first.
    #[test]
    fn pinning_a_non_heap_value_roots_nothing() {
        use crate::value::Value;

        let pin = pin(Value::Undefined);
        with_heap_mut(|heap| heap.collect(&[]));
        drop(pin);
    }
}
