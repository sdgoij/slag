//! Agents (spec 9.7) and the surrounding-agent operations.
//!
//! The agent owns the execution context stack and the job queues; its
//! record fields ([[]] names below) are the Agent Record fields of the
//! spec 9.7 table. Single-threaded: [[CanBlock]] is false, so
//! AgentCanSuspend() is false.

use std::cell::{Cell, Ref, RefCell, RefMut};
use std::collections::VecDeque;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use crux::error::{ErrorKind, JsError};
use crux::handle::Handle;
use crux::heap::{GcAny, Trace};
use crux::string::JsString;
use crux::symbol::Symbol;
use crux::value::Value;
use crux::value::ValueKind;

use crate::context::{ArgumentsState, ExecutionContext};
use crate::host::HostHooks;
use crate::job::Job;
use crate::realm::{Realm, initialize_host_defined_realm_with_global};

static NEXT_AGENT_ID: AtomicU64 = AtomicU64::new(1);

// The closure region of the job currently running (GC-2): its opaque
// captures must be conservatively scanned alongside the queued jobs'.
thread_local! {
    static RUNNING_JOB_REGION: std::cell::RefCell<Option<(*const u8, usize)>> =
        const { std::cell::RefCell::new(None) };
}

/// `SLAG_PAYLOAD_PACING` seam (default on): whether the safe-point trigger also
/// paces a minor on net off-arena payload growth. Read once per process — a
/// `std::env::var` at the safe point would take the environment lock on the hot
/// path.
fn payload_pacing_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("SLAG_PAYLOAD_PACING").map_or(true, |value| value != "0"))
}

/// One entry of a Map/WeakMap `[[*Data]]` List: `None` is the ~empty~
/// (deleted) slot, `Some((key, value))` a live entry.
pub type MapEntry = Option<(Value, Value)>;

/// One element of a Set/WeakSet `[[*Data]]` List.
pub type SetEntry = Option<Value>;

/// The key index of a Map/Set collection: the SameValue-consistent hash
/// word of each LIVE key -> the slot of its entry in `entries`. The words
/// never reference a GC box (numbers fold to bits, strings hash content,
/// object keys use their stable id), so the index needs no tracing; every
/// mutation (set/add/delete/clear) keeps it exactly over the live slots, and
/// a deleted slot drops its rows so a row can never dangle. A word collision
/// between distinct keys is resolved by the caller's exact SameValue check
/// on the slot (with a linear-scan fallback), so the index is a pure
/// accelerator over the tombstoned `entries` List.
pub type KeyedIndex =
    std::collections::HashMap<u64, usize, std::hash::BuildHasherDefault<MixHasher>>;

/// splitmix64's finalizer: a handful of instructions that spread both ends of
/// the word. hashbrown takes its bucket index from the low bits and its 7-bit
/// SIMD control-byte fingerprint from the top 7 bits, so a key that is
/// sequential in the low bits (small ids) or has zero low bits (an f64's bit
/// pattern) must have its *high* bits mixed too — otherwise every occupied
/// bucket in a probe group carries the same fingerprint and the SIMD filter
/// matches everything.
#[inline]
fn mix64(i: u64) -> u64 {
    let mut z = i.wrapping_add(0x9e37_79b9_7f4a_7c15);
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
}

/// Fold an arbitrary byte string into a running hash, deterministically and
/// order-sensitively: 8-byte chunks go through [`mix64`] in sequence, then any
/// tail is zero-padded to a word and mixed the same way. Used by the byte-
/// oriented `Hasher::write` path; `Hash` for the u64/usize/u32 keys calls the
/// typed writers directly.
#[inline]
fn fold_bytes(mut acc: u64, bytes: &[u8]) -> u64 {
    let (chunks, rem) = bytes.as_chunks::<8>();
    for chunk in chunks {
        acc = mix64(acc ^ u64::from_ne_bytes(*chunk));
    }
    if !rem.is_empty() {
        let mut buf = [0u8; 8];
        buf[..rem.len()].copy_from_slice(rem);
        acc = mix64(acc ^ u64::from_ne_bytes(buf));
    }
    acc
}

/// A cheap avalanche hasher for the already-64-bit key words of
/// [`KeyedIndex`] and the identity ids of [`IdMap`]. Std's SipHash costs ~20ns
/// per Map/Set operation for no extra distribution benefit, but the raw word
/// cannot be used directly: a small integer's f64 bit pattern has all-zero low
/// bits, and a small sequential id has all-zero high bits (hashbrown's 7-bit
/// fingerprint), so identity hashing would cluster keys or defeat the probe
/// filter. splitmix64's finalizer is a handful of instructions and spreads
/// both. Not cryptographic, and not a DoS barrier for untrusted keys.
#[derive(Default)]
pub struct MixHasher(u64);

impl std::hash::Hasher for MixHasher {
    fn finish(&self) -> u64 {
        self.0
    }
    fn write(&mut self, bytes: &[u8]) {
        self.0 = fold_bytes(self.0, bytes);
    }
    fn write_u64(&mut self, i: u64) {
        self.0 = mix64(self.0 ^ i);
    }
    fn write_u32(&mut self, i: u32) {
        self.write_u64(i as u64);
    }
    fn write_usize(&mut self, i: usize) {
        self.write_u64(i as u64);
    }
}

/// The [[MapData]] List of a Map instance (spec 24.1.1; `None` is a deleted
/// ~empty~ slot kept so suspended iterators keep working) plus its key
/// index. The index maps the SameValue-consistent hash word of each live key
/// to its slot; because every live key owns a row (except under a genuine
/// 64-bit word collision, tracked by `collided`), a word with no row is an
/// authoritative miss and a delete drops its row in O(1).
#[derive(Default)]
pub struct MapCollection {
    pub entries: Vec<MapEntry>,
    pub index: KeyedIndex,
    /// Whether two live keys ever shared a hash word (a 64-bit collision):
    /// while set, the single-slot index cannot shadow one of them, so the
    /// ops fall back to the exact scan instead of trusting the row.
    pub collided: bool,
}

/// The `Array.fromAsync` continuation state (spec 23.1.2.4.1): the handler's
/// state and whether the handler is the rejection one.
pub(crate) type FromAsyncContinuation = (
    std::rc::Rc<RefCell<crate::builtins::array::FromAsyncState>>,
    bool,
);

/// The record of a Map or Set iterator: the iterated collection (or `None`
/// once iteration finished), the next index, and the iteration kind's code
/// (spec 24.1.6.1).
pub type IterRecord = (Option<Value>, usize, u8);

/// The record of a `%RegExpStringIterator%`: the RegExp, the string, the
/// `global` and `fullUnicode` flags, and the done flag (spec 22.2.8).
pub type RegexpStringIterRecord = (Value, crux::string::JsString, bool, bool, bool);

/// The [[SetData]] of a Set instance (spec 24.2.1) plus its element index.
#[derive(Default)]
pub struct SetCollection {
    pub entries: Vec<SetEntry>,
    pub index: KeyedIndex,
    pub collided: bool,
}

impl Trace for MapCollection {
    fn trace(&self, visit: &mut dyn FnMut(GcAny)) {
        self.entries.trace(visit);
    }
}

impl Trace for SetCollection {
    fn trace(&self, visit: &mut dyn FnMut(GcAny)) {
        self.entries.trace(visit);
    }
}

/// The GC box address of a heap value, `None` for doubles and the non-heap
/// tags (GC-3: the weak-table compaction and ephemeron registration identify
/// entries by their key's box).
pub fn value_box_addr(value: &Value) -> Option<crux::heap::GcAny> {
    match value.kind() {
        ValueKind::Object(object) => Some(object.as_any()),
        ValueKind::Function(function) => Some(function.as_any()),
        ValueKind::String(text) => Some(text.as_any()),
        ValueKind::Symbol(symbol) => Some(symbol.as_any()),
        ValueKind::BigInt(bigint) => Some(bigint.as_any()),
        _ => None,
    }
}

/// Tell a value that script is about to hold it weakly (a `WeakRef`, a weak
/// collection key, or a `FinalizationRegistry` target). A host object's
/// behaviour hears it through `HostOps::preserve_identity`; every other value
/// is a no-op.
pub(crate) fn preserve_weak_target(value: &Value) {
    if let ValueKind::Object(object) = value.kind() {
        object.preserve_identity();
    }
}

/// The surrounding agent: the execution context stack, the job queues, and
/// the Agent Record fields of spec 9.7.
#[derive(Debug)]
/// The hasher of the identity-keyed tables: the keys are already-unique u64
/// ids (function/object identity) from a sequential counter, so std's SipHash
/// costs ~20ns per `Call` for no distribution benefit. The raw id cannot be
/// used as the hash either: hashbrown's bucket index uses the low bits and its
/// 7-bit SIMD control-byte fingerprint uses the top bits, which are all zero
/// for small sequential ids, so every occupied slot in a probe group would
/// share a fingerprint and a lookup would compare keys across the whole group
/// (an `IdMap` value for `RegExpState` is ~100 bytes, so that is a lot of
/// stride). This hasher applies splitmix64's finalizer (see [`MixHasher`]) so
/// both ends spread; equal inputs still hash equal, and keys are still
/// compared exactly on match.
///
/// This is a non-cryptographic mix for engine-assigned keys, not a DoS barrier
/// for attacker-controlled input.
#[derive(Default)]
pub struct IdentityHasher(u64);

impl std::hash::Hasher for IdentityHasher {
    fn finish(&self) -> u64 {
        self.0
    }
    fn write(&mut self, bytes: &[u8]) {
        self.0 = fold_bytes(self.0, bytes);
    }
    fn write_u64(&mut self, i: u64) {
        self.0 = mix64(self.0 ^ i);
    }
    fn write_u32(&mut self, i: u32) {
        self.write_u64(i as u64);
    }
    fn write_usize(&mut self, i: usize) {
        self.write_u64(i as u64);
    }
}

/// An id-keyed state map: the key is an object's or a function's identity — a
/// sequential `u64` from the id counter — so the default SipHash is pure
/// overhead on every lookup. [`IdentityHasher`] adds a cheap splitmix64 mix
/// so small sequential ids spread across hashbrown's bucket index and 7-bit
/// probe fingerprint (see [`MixHasher`] for why the raw id is not enough).
///
/// The mix is non-cryptographic: do not use this map for a key derived from
/// untrusted input (a collision-finding DoS would be cheap).
///
/// The function-record table (`ecma_functions`) is NOT one of these: it is a
/// dense slab indexed by the id (`crate::function::FunctionTable`), because
/// every closure creation inserts into it.
pub type IdMap<V> =
    std::collections::HashMap<u64, V, std::hash::BuildHasherDefault<IdentityHasher>>;

/// The cached "the Array-iteration infrastructure is stock" verdict (Cut
/// 24): %Array.prototype%'s own @@iterator is the intrinsic,
/// %ArrayIteratorPrototype% has the stock `next`, and no `return` on the
/// AIP → %Object.prototype% chain. The handles are kept so a probe can
/// re-read the generations; a structural mutation bumps one and re-resolves
/// the full check. A VALUE write to AIP's own `next` (a warm store that
/// does not bump under the L1c record discipline) is caught by the probe's
/// oracle check: `aip_next_vindex` is the (AIP id, "next") member value
/// cell slot, which resolve warms with the stock `aip_next` and every warm
/// store to AIP.next fronts, so a probe compares the live cell value to the
/// recorded stock value.
#[derive(Clone, Copy)]
pub(crate) struct ForOfFastVerdict {
    pub array_proto: (u64, u32),
    pub aip: (u64, u32),
    pub aip_handle: Handle<crux::object::JsObject>,
    pub object_proto: (u64, u32),
    pub object_proto_handle: Handle<crux::object::JsObject>,
    /// The stock `next` function the verdict verified on AIP.
    pub aip_next: Value,
    /// The member-value-cell slot the probe re-reads AIP's `next` through.
    pub aip_next_vindex: usize,
}

impl Trace for ForOfFastVerdict {
    fn trace(&self, visit: &mut dyn FnMut(GcAny)) {
        self.aip_handle.trace(visit);
        self.object_proto_handle.trace(visit);
        self.aip_next.trace(visit);
    }
}

/// The cached "the Array species machinery is stock" verdict: this realm's
/// %Array.prototype% has an own data `constructor` equal to this realm's
/// %Array%, and %Array% carries the stock @@species accessor (whose getter is
/// the SPECIES intrinsic, returning `this`). A stock-Array species create
/// therefore resolves `constructor` -> %Array% and @@species -> %Array%, i.e.
/// exactly an ArrayCreate with that %Array.prototype%. Re-validated by
/// generation: a structural mutation of either shared object (constructor
/// redefined/deleted/replaced, @@species redefined, %Array% re-frozen) bumps
/// one and re-resolves. A VALUE write to %Array.prototype%.constructor that
/// does not bump (the compiled member-store path) is caught by the value
/// oracle: `ctor_vindex` is the (%Array.prototype% id, "constructor") member
/// value cell slot, warmed at resolve with the %Array% value and refreshed by
/// every warm store, so a probe compares the live cell value to the recorded
/// %Array% value.
#[derive(Clone, Copy)]
pub(crate) struct ArraySpeciesVerdict {
    pub array_proto: (u64, u32),
    /// The %Array% function's own data: (object-part id, generation). A
    /// structural change to %Array%'s @@species property bumps the object
    /// part's generation; an in-place VALUE write cannot touch an accessor.
    pub array_ctor_object: (u64, u32),
    /// The %Array% function value the oracle cell must still hold (also what
    /// the species resolution constructs).
    pub array_ctor_value: Value,
    /// The member-value-cell slot the probe re-reads
    /// (%Array.prototype%, "constructor") through.
    pub ctor_vindex: usize,
}

impl Trace for ArraySpeciesVerdict {
    fn trace(&self, visit: &mut dyn FnMut(GcAny)) {
        self.array_ctor_value.trace(visit);
    }
}

/// The cached "the %Array.prototype% -> %Object.prototype% chain carries no
/// own @@isConcatSpreadable" verdict: a plain Array on that chain spreads in
/// `concat` without the per-element @@isConcatSpreadable symbol read. The two
/// shared objects' generations gate later defines/deletes (an absent own
/// property can only appear by a define, which bumps; symbol-keyed stores
/// never take the compiled no-bump member-store path, which is name-keyed).
#[derive(Clone, Copy)]
pub(crate) struct ConcatSpreadVerdict {
    pub array_proto: (u64, u32),
    pub object_proto: (u64, u32),
    pub object_proto_handle: Handle<crux::object::JsObject>,
}

impl Trace for ConcatSpreadVerdict {
    fn trace(&self, visit: &mut dyn FnMut(GcAny)) {
        self.object_proto_handle.trace(visit);
    }
}

// Every live `Agent` on this thread that has run JavaScript, as
// `(signifier, agent, roots)` triples. The crux heap is thread-local and shared
// by every agent on the thread, but a collection roots only the collecting
// agent's own tables, so a nested or sibling agent's boxes — reachable only
// through its Rust-heap tables, which the conservative stack scan cannot
// see — would be swept. An agent is registered the first time it enters a
// `with_agent` window and removed in `Drop`; an agent that moves between
// runs re-registers its new address under the same signifier.
//
// `roots` is the agent's [`AgentRoots`] allocation, and it is the only thing a
// collection reaches: every traced container and every collection-time reaper
// lives there, so the collector never forms a `&Agent` — the tag an
// interpreter frame's `&mut Agent` carries is never invalidated by a
// collection, which is what M-1 was about.
/// The live agents registered for the entered heap, as `(signifier, roots)`.
///
/// The registry belongs to the heap, not the thread: a collection roots the
/// agents of the heap it collects, so an isolate that moves threads takes its
/// agents' roots with it and leaves no stale entry behind on the old one. A
/// heap shared by several agents — this thread's own, which a bare `Agent`
/// uses — still roots all of them, which is the whole point: an agent's state
/// is reachable only from its own Rust-heap tables, and the conservative stack
/// scan cannot see those.
fn with_live_agents<R>(body: impl FnOnce(&RefCell<Vec<(u64, *const AgentRoots)>>) -> R) -> R {
    crux::heap::with_heap_cell(|| RefCell::new(Vec::new()), body)
}

/// The `with_agent` enter notifier (installed by [`crate::function::ensure_ecma_hook`]):
/// register the agent as a GC root. Fires only on genuine window transitions.
pub(crate) fn live_agent_entered(agent: *mut ()) {
    let agent = agent as *const Agent;
    // SAFETY: the notifier runs while `with_agent` has just recorded `agent`
    // as current, so it is a live `Agent` for the whole window.
    let (signifier, roots) = unsafe { ((*agent).signifier, Rc::as_ptr(&(*agent).roots)) };
    let entered = crux::heap::isolate_entered();
    let registry = with_live_agents(|cell| {
        let mut live = cell.borrow_mut();
        // An agent entered again re-registers; the entry left behind names the
        // address it had before, which is not where it runs now.
        live.retain(|&(id, _)| id != signifier);
        live.push((signifier, roots));
        cell as *const _
    });
    // An isolate's heap owns the registry and outlives the agent
    // (`IsolateInner` drops its engine before its heap), so `Drop` can release
    // through this pointer with no heap entered. This thread's own registry
    // dies with the thread, so that case is resolved at drop time instead.
    // SAFETY: the agent is live for the window, and the field is a `Cell`.
    unsafe {
        let roots = &(*agent).roots;
        roots
            .live_registry
            .set(if entered { registry } else { std::ptr::null() })
    };
}

/// The registered live agents' root containers (see [`with_live_agents`]).
pub(crate) fn live_agent_roots() -> Vec<*const AgentRoots> {
    with_live_agents(|live| live.borrow().iter().map(|&(_, roots)| roots).collect())
}

/// Whether `agent`'s roots are registered as a live agent's (tests).
#[cfg(test)]
pub(crate) fn is_live_agent(agent: *const Agent) -> bool {
    // SAFETY: the caller passes a live agent (the embed tests check a pointer
    // they still own).
    let roots = unsafe { Rc::as_ptr(&(*agent).roots) };
    with_live_agents(|live| {
        live.borrow()
            .iter()
            .any(|&(_, registered)| registered == roots)
    })
}

/// Unregister a dropped agent (by its unique, never-reused signifier).
fn unregister_live_agent(roots: &Rc<AgentRoots>, signifier: u64) {
    let registry = roots.live_registry.get();
    if !registry.is_null() {
        // SAFETY: the isolate's heap owns the registry and outlives the agent.
        let live = unsafe { &*registry };
        if let Ok(mut live) = live.try_borrow_mut() {
            live.retain(|&(id, _)| id != signifier);
        }
    }
    // An agent that ran once with no isolate entered registered in this
    // thread's own registry first, and that entry is a raw pointer: it must not
    // outlive the agent even though the isolate's registry is the recorded one.
    // The registry is gone only when the thread is, and a drop during teardown
    // must not panic.
    let _ = crux::heap::with_own_heap_cell::<RefCell<Vec<(u64, *const AgentRoots)>>, _>(
        || RefCell::new(Vec::new()),
        |live| live.borrow_mut().retain(|&(id, _)| id != signifier),
    );
}

/// The host's near-heap-limit callback
/// (v8::Isolate::AddNearHeapLimitCallback): the limit that was reached and the
/// one the host first asked for go in, the limit to continue with comes out.
/// Boxed because the agent owns it; the host's own `data` pointer lives inside
/// the closure the bridge builds around it.
pub type NearHeapLimitCallback = Box<dyn FnMut(usize, usize) -> usize>;

/// The captured stack of an Error instance: the string the
/// `%Error.prototype.stack%` accessor answers with, and the frames it was
/// rendered from.
///
/// The frames are kept as well as the string because a host may want to format
/// the trace itself (`Isolate::SetPrepareStackTraceCallback`, which is how V8
/// hands a host's formatter the error and its call sites): the engine captures
/// the frames either way, so keeping them costs the capture nothing and is the
/// only way the accessor can answer the hook on a read that happens long after
/// the stack has moved on.
#[derive(Clone)]
pub struct ErrorStack {
    /// The rendered V8-style trace — the header plus one line per frame — which
    /// is what a host with no formatter reads.
    pub rendered: crux::string::JsString,
    /// The frames the trace was rendered from, innermost first.
    pub frames: Vec<crate::api::StackFrame>,
}

impl crux::heap::Trace for ErrorStack {
    fn trace(&self, visit: &mut dyn FnMut(crux::heap::GcAny)) {
        self.rendered.trace(visit);
        // The frames carry text, numbers and flags rather than values (a frame
        // has no handle to anything), so they hold no edge to trace.
    }
}

/// The key of a cached SCRIPT/EVAL body: the exact source text plus
/// (strict, fast_script, jsx) — see [`AgentRoots::script_bodies`].
/// Per-source compiled SCRIPT/EVAL bodies, keyed by the exact source text
/// plus (strict, fast_script, jsx) and the script identity the text carries:
/// `run_script`/`perform_eval` re-parse the same source into a fresh AST each
/// call, so without this an eval-in-a-loop recompiled the IR per iteration.
pub(crate) type ScriptBodyKey = (
    Option<u64>,
    crux::JsString,
    bool,
    bool,
    Option<parser::JsxConfig>,
);

/// One leaf-inline cache cell: the function id it was filled for, then the
/// verdict — `Some` is the entry the inline call path needs, `None` is a
/// known *not-a-leaf* body.
///
/// The negative is cached because a miss here costs an `ecma_functions` probe,
/// and every non-leaf call reaches this probe before it withdraws (the inline
/// lane is tried first, and it cannot know the callee is not a leaf without
/// asking). `leaf_inline` is final for an id: `set_compiled` sets it before
/// `register_ecma_function` publishes the record, and ids are never reused.
pub(crate) type LeafCacheCell = Option<(u64, Option<crate::ir::LeafEntry>)>;

/// One same-stack record cell: the function id it was filled for plus the
/// record the lane's frame push needs.
pub(crate) type SameStackCell = Option<(u64, crate::ir::SameStackEntry)>;

/// One enumerable-key cache cell; see [`crate::ir::EnumKeyCell`].
pub(crate) type EnumKeyCacheCell = Option<crate::ir::EnumKeyCell>;

/// The agent's execution-context stack (spec 9.4).
///
/// It lives in [`AgentRoots`] with the other containers the collector reads, so
/// every operation takes `&self`: the interpreter pushes and pops contexts from
/// frames that hold a `&mut Agent`, and a `&mut` receiver would make the
/// collector's read the second exclusive access the M-1 note describes.
///
/// [`last`](Self::last) and [`last_mut`](Self::last_mut) hand out a guard rather
/// than a reference, because a pushed or popped context cannot be pointed at
/// from outside the cell. Holding one across a push or pop panics, so a guard's
/// life has to stay inside one operation.
pub(crate) struct ContextStack(RefCell<Vec<ExecutionContext>>, RefCell<Vec<u32>>);

impl ContextStack {
    fn new() -> ContextStack {
        ContextStack(RefCell::new(Vec::new()), RefCell::new(Vec::new()))
    }

    pub(crate) fn push(&self, context: ExecutionContext) {
        self.push_in_place(|slot| {
            slot.write(context);
        });
    }

    /// Push a context written directly into the stack's spare slot.
    ///
    /// `init` must initialize the slot (with [`std::mem::MaybeUninit::write`])
    /// and must not panic after writing: if it panics, nothing is committed and
    /// the slot is never dropped.
    pub(crate) fn push_in_place(
        &self,
        init: impl FnOnce(&mut std::mem::MaybeUninit<ExecutionContext>),
    ) {
        // Objects created by the code this context runs belong to its realm, so
        // the realm the engine stamps them with follows the stack. The previous
        // value is saved rather than derived from the new top: the stack can be
        // empty underneath (a job), and `run_job` sets the ambient for that.
        let mut stack = self.0.borrow_mut();
        let mut realms = self.1.borrow_mut();
        stack.reserve(1);
        let len = stack.len();
        let slot = &mut stack.spare_capacity_mut()[0];
        init(slot);
        // SAFETY: `init` wrote the context into the spare slot above. Nothing
        // between the write and `set_len` can panic (the realm stack push is
        // the only fallible step, and a `Vec<u32>` push does not panic once the
        // borrows are held), so an unwinding `init` leaves the slot
        // uninitialized and uncommitted.
        let signifier = unsafe { slot.assume_init_ref().realm.signifier };
        let previous = crux::object::set_current_realm(signifier);
        realms.push(previous);
        // SAFETY: the slot at `len` was initialized by `init` and is within the
        // capacity reserved above.
        unsafe { stack.set_len(len + 1) };
    }

    pub(crate) fn pop(&self) -> Option<ExecutionContext> {
        let popped = self.0.borrow_mut().pop();
        if popped.is_some() {
            let previous = self.1.borrow_mut().pop().unwrap_or(0);
            crux::object::set_current_realm(previous);
        }
        popped
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.0.borrow().len()
    }

    /// The running context: the top of the stack.
    pub(crate) fn last(&self) -> Option<Ref<'_, ExecutionContext>> {
        Ref::filter_map(self.0.borrow(), |stack| stack.last()).ok()
    }

    pub(crate) fn last_mut(&self) -> Option<RefMut<'_, ExecutionContext>> {
        RefMut::filter_map(self.0.borrow_mut(), |stack| stack.last_mut()).ok()
    }

    /// Read the whole stack under its guard. For the walks that need every
    /// context (a stack trace, the active script), which cannot hold a guard's
    /// lifetime across their own work.
    pub(crate) fn with<T>(&self, read: impl FnOnce(&[ExecutionContext]) -> T) -> T {
        read(&self.0.borrow())
    }

    /// Update one context in place after a walk located it by index. The
    /// caller must not hold a guard across any allocation; this method takes
    /// its own borrow, so it is safe to call once the work that could collect
    /// has finished.
    pub(crate) fn update_context(&self, index: usize, update: impl FnOnce(&mut ExecutionContext)) {
        if let Some(context) = self.0.borrow_mut().get_mut(index) {
            update(context);
        }
    }
}

impl Trace for ContextStack {
    fn trace(&self, visit: &mut dyn FnMut(GcAny)) {
        self.0.trace(visit);
    }
}

/// The containers the collector reads.
///
/// They live in their own allocation, reached through `Rc`, and every field is
/// interior-mutable, because both the interpreter and the collector reach them
/// through `&self`: a collection can run inside any allocation — including one
/// made by a host callback the interpreter entered through `&mut Agent` — and
/// the collector must read these tables without that `&mut Agent` asserting
/// exclusive access to their memory. Keeping them in `Agent` would make every
/// collection a second access to memory a live `&mut Agent` already covers (see
/// the M-1 note in `.notes/security-audit.md`).
///
/// This is slice 1 of that conversion: the job queues, the promise tables and
/// the generator tables. The rest of `Agent::trace_roots`'s fields follow in
/// later slices.
/// How a parked activation's completion becomes a value, which is what the
/// resume has to reproduce (`.notes/chromium-facade.md` section 14.4).
///
/// A call and a `new` differ only in the last step: a constructor's completion is
/// mapped to the constructed object (spec 10.2.1 steps 15-21), falling back to
/// the `this` the engine bound before the body ran.
pub(crate) enum LevelKind {
    /// The script's own activation, finished by `finish_script_run`.
    Script,
    /// An ordinary call.
    Call,
    /// A `new`. `this_env` is the constructor's FunctionEnv, which only a
    /// *derived* constructor needs, because `super()` is what binds `this`.
    Construct {
        this: Value,
        this_env: Option<crate::env::EnvRef>,
    },
}

impl Trace for LevelKind {
    fn trace(&self, visit: &mut dyn FnMut(GcAny)) {
        match self {
            LevelKind::Script | LevelKind::Call => {}
            LevelKind::Construct { this, this_env } => {
                this.trace(visit);
                this_env.trace(visit);
            }
        }
    }
}
/// One activation a debug session stopped (`.notes/chromium-facade.md` section
/// 14.4).
///
/// A stop below the outermost activation unwinds the Rust frames above it, so
/// every activation on the way out parks itself in one of these: the `Vm` with
/// its `ip` and stacks, the body it was running, the context it pushed, and the
/// call site its own result goes to when the level above it resumes.
pub(crate) struct PausedLevel {
    pub(crate) vm: Box<crate::ir::Vm>,
    pub(crate) body: Rc<crate::ir::CompiledBody>,
    /// The context this activation pushed. The unwinding owner pops it, so a
    /// resume has to push it back.
    pub(crate) context: ExecutionContext,
    /// The call site in *this* activation that was performing the level below
    /// it: where that level's result (or throw) lands when this one resumes.
    /// `None` for the innermost level, whose result is the run's.
    pub(crate) site: Option<crate::ir::PauseSite>,
    /// How this activation's completion becomes a value.
    pub(crate) kind: LevelKind,
}

impl Trace for PausedLevel {
    fn trace(&self, visit: &mut dyn FnMut(GcAny)) {
        self.vm.trace(visit);
        self.body.trace(visit);
        // The context's environments are heap values (and the only reference to
        // them once the caller that pushed it has popped it).
        self.context.trace(visit);
        self.kind.trace(visit);
    }
}

/// A run a debug session stopped (`VmOutcome::Paused`).
///
/// `levels` is the parked activation stack, innermost first: a breakpoint
/// inside a called function parks the callee's activation and then every
/// caller's on the way out, and a resume walks them back in the same order,
/// delivering each level's result into the call site the level above it was
/// performing. It lives on [`AgentRoots`] so a collection can trace it and so
/// the state outlives the host call that hit the stop.
pub struct PausedRun {
    pub(crate) levels: Vec<PausedLevel>,
    pub(crate) info: crate::ir::PauseInfo,
}

impl Trace for PausedRun {
    fn trace(&self, visit: &mut dyn FnMut(GcAny)) {
        self.levels.trace(visit);
    }
}

/// A dynamic import whose module a host is loading asynchronously. Kept until
/// [`crate::agent::Agent::finish_dynamic_import`] settles it, so the `import()`
/// promise and phase survive across turns. Rooted through [`AgentRoots`].
pub struct PendingDynamicImport {
    pub capability: crux::promise::PromiseCapability,
    pub phase: syntax::ast::ImportPhase,
    pub realm: Handle<Realm>,
}

impl Trace for PendingDynamicImport {
    fn trace(&self, visit: &mut dyn FnMut(GcAny)) {
        self.capability.trace(visit);
        self.realm.trace(visit);
    }
}

pub(crate) struct AgentRoots {
    /// The registry this agent registered in, for `Drop` to release the entry
    /// when no heap is entered. Null when it registered in this thread's own
    /// registry (see [`live_agent_entered`]).
    live_registry: std::cell::Cell<*const RefCell<Vec<(u64, *const AgentRoots)>>>,
    /// The execution-context stack (spec 9.4); see [`ContextStack`].
    pub(crate) execution_context_stack: ContextStack,
    pub(crate) promise_jobs: RefCell<VecDeque<Job>>,
    /// Dynamic imports a host is loading asynchronously, by the token it will
    /// finish them with (see `finish_dynamic_import`).
    pub(crate) pending_dynamic_imports:
        RefCell<std::collections::HashMap<u64, PendingDynamicImport>>,
    /// Jobs a host took ownership of through `HostEnqueuePromiseJob`. The
    /// engine keeps each slot's job — and so its captured values — alive until
    /// the host runs it by token; a slot is reused once its job has run, so a
    /// long-lived host queue does not accumulate slots.
    pub(crate) host_jobs: RefCell<Vec<Option<Job>>>,
    /// Free slots in `host_jobs`, so a run job's slot is reused.
    pub(crate) host_job_free: RefCell<Vec<usize>>,
    pub(crate) generic_jobs: RefCell<VecDeque<Job>>,
    pub(crate) timeout_jobs: RefCell<VecDeque<(u64, Job)>>,
    /// The host's own microtask queues, one per queue it made
    /// (`Agent::new_microtask_queue`). An entry is `None` once the host released
    /// the queue, and the id stays valid so a stale one is a no-op rather than
    /// somebody else's queue.
    pub(crate) microtask_queues: RefCell<Vec<Option<MicrotaskQueue>>>,
    /// [[KeptAlive]]: objects/symbols kept alive until the end of the current
    /// Job (WeakRef, Phase 13).
    pub(crate) kept_alive: RefCell<Vec<Value>>,
    /// Per-element handlers created by the Promise combinators (all/
    /// allSettled/any), keyed by function identity.
    pub(crate) promise_compound:
        RefCell<IdMap<Rc<RefCell<crate::builtins::promise::CompoundState>>>>,
    /// The closures created by `Promise.prototype.finally`, keyed by function
    /// identity.
    pub(crate) promise_finally: RefCell<IdMap<Rc<RefCell<crate::builtins::promise::FinallyState>>>>,
    /// The await-resume handlers of running async functions, keyed by function
    /// identity. The record is stored by value: each handler already owns one
    /// reference to the state, and an `Rc` around it would be a second
    /// allocation per handler (two per async call).
    pub(crate) async_resume: RefCell<IdMap<crate::async_await::ResumeHandler>>,
    /// The suspended async states whose resumption was queued by
    /// `attach_await`'s hook-free primitive shortcut. That job's closure holds
    /// the state as a Rust `Rc`, which the conservative closure-region scan
    /// cannot follow into the state's `Value`s, so this table is the tracing
    /// edge that keeps them alive from the attach to the completion. Keyed by
    /// the state's `Rc` address, which is unique while it is suspended.
    pub(crate) await_states: RefCell<IdMap<Rc<RefCell<crate::async_await::AsyncFunctionState>>>>,
    /// The generator objects' states, keyed by object identity (spec 27.4.3).
    pub(crate) generators: RefCell<IdMap<Rc<RefCell<crate::generator::GeneratorState>>>>,
    /// The async generator objects' states, keyed by object identity (spec
    /// 27.6.1).
    pub(crate) async_generators:
        RefCell<IdMap<Rc<RefCell<crate::async_generator::AsyncGeneratorState>>>>,
    /// The pooled Vms (idle ones; a running Vm is on the native stack and
    /// reached by [`crate::ir::trace_active_vms`]). Their heap-buffered value
    /// stacks are roots the conservative scan cannot see. Boxed so taking and
    /// returning a Vm moves only the pointer: `Vm` is ~1.1KB, and by-value
    /// pool copies dominated the non-leaf call path's profile.
    #[allow(clippy::vec_box)]
    pub(crate) vm_pool: RefCell<Vec<Box<crate::ir::Vm>>>,
    /// Cut 43: per-site compiled bodies, keyed by the shared body `Rc<Block>`
    /// pointer (the canonical site identity `shared_function_body` returns).
    /// Closures from one declaration site share a single `Rc<CompiledBody>`,
    /// so instantiating the site in a loop does not recompile the IR (or, via
    /// the per-body `jit_info` fast pointer, the machine code) per closure.
    /// Traced so the compiled bodies' literal `Value`s stay rooted between
    /// instantiations; entries live for the agent's life.
    pub(crate) compiled_bodies: RefCell<
        std::collections::HashMap<
            usize,
            crate::function::CompiledBodyCacheEntry,
            std::hash::BuildHasherDefault<MixHasher>,
        >,
    >,
    /// Per-source compiled SCRIPT/EVAL bodies, keyed by the exact source text
    /// plus (strict, fast_script, jsx): `run_script`/`perform_eval` re-parse
    /// the same source into a fresh AST each call, so without this an
    /// eval-in-a-loop recompiled the IR per iteration. The key is a heap edge
    /// too, so it is traced here rather than by the map's values-only `Trace`.
    pub(crate) script_bodies:
        RefCell<std::collections::HashMap<ScriptBodyKey, std::rc::Rc<crate::ir::CompiledBody>>>,
    /// The run a debug session stopped, kept so it can be inspected and
    /// resumed instead of being returned to the pool with its frames. Traced:
    /// a parked `Vm` holds frame slots and stack entries like a running one.
    pub(crate) paused: RefCell<Option<PausedRun>>,
    /// Every realm created in this agent (the bootstrap realm plus any the
    /// host creates via `$262.createRealm`), so a realm's builtin called from
    /// another realm can dispatch with its own realm current.
    pub(crate) realms: RefCell<Vec<Handle<Realm>>>,
    /// Memoized owning-realm lookup: function id → the realm whose intrinsic
    /// table holds it (`None` for non-intrinsic functions).
    pub(crate) function_realms: RefCell<std::collections::HashMap<u64, Option<Handle<Realm>>>>,
    /// The [[ShadowRealm]] internal slot of each ShadowRealm instance:
    /// object id → the inner realm it evaluates in.
    pub(crate) shadow_realms: RefCell<IdMap<Handle<Realm>>>,
    /// The wrapped functions the ShadowRealm callable boundary produced:
    /// function id → the target function and the wrapper's [[Realm]].
    pub(crate) shadow_wrapped: RefCell<IdMap<crate::builtins::shadow_realm::ShadowWrapped>>,
    /// The `ShadowRealm.prototype.importValue` continuations, keyed by
    /// function identity.
    pub(crate) shadow_handlers: RefCell<IdMap<crate::builtins::shadow_realm::ShadowHandler>>,
    /// The [[MapData]] of Map instances, keyed by object identity (spec
    /// 24.1.1: a List of entries; `None` marks a deleted ~empty~ slot that
    /// suspended Map iterators skip). The parallel key index makes the
    /// get/has/set/delete probes O(1) on the live entries.
    ///
    /// The entries are `Rc`-shared cells: a Map operation holds the
    /// collection across a user callback (`forEach`, the key's `ToPropertyKey`
    /// conversion), so the entry has to be a cell of its own — and reading it
    /// out of the table must not keep the table borrowed, because another Map
    /// can be created inside that callback.
    pub(crate) map_data: RefCell<IdMap<Rc<RefCell<MapCollection>>>>,
    /// The [[SetData]] of Set instances (spec 24.2.1; `None` is a deleted
    /// ~empty~ slot) plus the element index; see `map_data` for the shape.
    pub(crate) set_data: RefCell<IdMap<Rc<RefCell<SetCollection>>>>,
    /// The [[WeakMapData]] of WeakMap instances, keyed by object identity
    /// (spec 26.3.1). The entry list is a cell for the same reason, and its
    /// keys are traced as ephemerons rather than strong edges.
    pub(crate) weak_map_data: RefCell<IdMap<Rc<RefCell<MapCollection>>>>,
    /// The [[WeakSetData]] of WeakSet instances (spec 26.4.1).
    pub(crate) weak_set_data: RefCell<IdMap<Rc<RefCell<SetCollection>>>>,
    /// The [[IteratedMap]], [[MapNextIndex]], and [[MapIterationKind]] of Map
    /// iterators, keyed by iterator-object identity (spec 24.1.6). The map
    /// value is `None` once iteration is done.
    pub(crate) map_iter_data: RefCell<IdMap<Rc<RefCell<IterRecord>>>>,
    /// The [[IteratedSet]], [[SetNextIndex]], and [[SetIterationKind]] of Set
    /// iterators (spec 24.2.6).
    pub(crate) set_iter_data: RefCell<IdMap<Rc<RefCell<IterRecord>>>>,
    /// The AsyncFromSyncIterator methods, keyed by function identity.
    pub(crate) async_from_sync: RefCell<
        std::collections::HashMap<u64, std::rc::Rc<crate::async_await::AsyncFromSyncEntry>>,
    >,
    /// The await-resume handlers of async generator bodies, keyed by function
    /// identity.
    pub(crate) async_generator_awaits: RefCell<
        std::collections::HashMap<
            u64,
            std::rc::Rc<crate::async_generator::AsyncGeneratorAwaitEntry>,
        >,
    >,
    /// The iterator-helper objects' states, keyed by object identity (spec
    /// 27.1.3).
    pub(crate) iterator_helpers: RefCell<
        std::collections::HashMap<
            u64,
            std::rc::Rc<RefCell<crate::builtins::iterator::HelperState>>,
        >,
    >,
    /// The wrapped iterators created by `Iterator.from`, keyed by object
    /// identity (spec 27.1.3.2).
    pub(crate) wrapped_iterators: RefCell<
        std::collections::HashMap<
            u64,
            std::rc::Rc<RefCell<crate::builtins::iterator::WrappedIteratorState>>,
        >,
    >,
    /// The async-iterator-helper objects' states, keyed by object identity
    /// (spec 27.1.4).
    pub(crate) async_iterator_helpers: RefCell<
        std::collections::HashMap<
            u64,
            std::rc::Rc<RefCell<crate::builtins::async_iterator::HelperState>>,
        >,
    >,
    /// The await continuations of async-iterator helper drivers, keyed by
    /// function identity.
    pub(crate) async_iterator_awaits: RefCell<
        std::collections::HashMap<u64, std::rc::Rc<crate::builtins::async_iterator::AwaitEntry>>,
    >,
    /// The drivers of eager async-iterator helpers, keyed by driver-object
    /// identity.
    pub(crate) async_iterator_eager: RefCell<
        std::collections::HashMap<
            u64,
            std::rc::Rc<RefCell<crate::builtins::async_iterator::EagerState>>,
        >,
    >,
    /// The capability of the in-flight `next()` of each lazy async-iterator
    /// helper, keyed by helper-object identity.
    pub(crate) async_iterator_pending:
        RefCell<std::collections::HashMap<u64, crate::promise::PromiseCapability>>,
    /// The [[DisposableStackData]] of DisposableStack/AsyncDisposableStack
    /// instances, keyed by object identity (spec 27.4.2).
    pub(crate) disposable_stacks:
        RefCell<IdMap<std::rc::Rc<RefCell<crate::builtins::disposable::DisposableStackData>>>>,
    /// The in-flight `disposeAsync` drivers, keyed by driver-object identity.
    pub(crate) disposable_async_drivers: RefCell<
        std::collections::HashMap<
            u64,
            std::rc::Rc<RefCell<crate::builtins::disposable::AsyncDisposalDriver>>,
        >,
    >,
    /// The capability of each in-flight `disposeAsync`, keyed by driver
    /// identity.
    pub(crate) disposable_async_caps:
        RefCell<std::collections::HashMap<u64, crate::promise::PromiseCapability>>,
    /// The in-flight disposal drivers of async bodies (`using` resources
    /// drained at body completion), keyed by driver-object identity.
    pub(crate) async_body_disposal: RefCell<
        std::collections::HashMap<
            u64,
            std::rc::Rc<RefCell<crate::builtins::disposable::AsyncBodyDisposalDriver>>,
        >,
    >,
    /// The `Array.fromAsync` continuation states, keyed by handler-function
    /// identity (spec 23.1.2.4.1); the bool selects the reject handler.
    pub(crate) array_from_async: RefCell<IdMap<FromAsyncContinuation>>,
    /// The resolve functions of pending `Atomics.waitAsync` waits, keyed by
    /// the registered waiter-event id, with the (block id, byte offset) the
    /// event sits at in the global wait registry. A same-agent `Atomics.notify`
    /// resolves the promise directly with *"ok"* (spec 26.4.15 DoWait step
    /// 20); a cross-thread notify only marks the event, and the owning agent
    /// resolves it from its own thread (`service_wait_async` or the timeout
    /// job, whichever fires first).
    pub(crate) wait_async: RefCell<std::collections::HashMap<u64, (Value, usize, usize)>>,
    /// [[IteratedObject]], [[ArrayIteratorNextIndex]], [[ArrayIterationKind]],
    /// and the iterator box's address (for dead-entry reaping) of Array
    /// iterators, keyed by object identity (spec 23.1.5). A `RefCell` so the
    /// collection's dead-set compaction can drop entries for swept iterators;
    /// otherwise every entry's iterated array stays a root forever.
    pub(crate) array_iter_data:
        RefCell<std::collections::HashMap<u64, (Value, usize, u32, crux::heap::GcAny)>>,
    /// [[GlobalSymbolRegistry]]: `Symbol.for` entries (Phase 8). Each entry
    /// holds the one box the registry hands out, so every `Symbol.for` of a
    /// key yields bit-identical values (a Symbol's identity is its id, but
    /// the JIT and the value caches compare bits).
    pub(crate) global_symbol_registry: RefCell<Vec<(JsString, Handle<Symbol>)>>,
    /// The AsyncFromSyncIterator value-unwrap continuations, keyed by
    /// function identity (spec 27.1.5.4).
    pub(crate) async_from_sync_continuations:
        RefCell<IdMap<std::rc::Rc<crate::async_await::AsyncFromSyncContinuationEntry>>>,
    /// The captured V8-style stack trace of Error instances, keyed by object
    /// identity (read by the `%Error.prototype.stack%` accessor; the property
    /// itself is not an own data property, spec 20.5.3.4).
    pub(crate) error_stack: RefCell<IdMap<ErrorStack>>,
    /// The promise the running reaction job's task belongs to — V8's
    /// `current_microtask` as far as an async chain needs it
    /// (`TryGetCurrentTaskPromise`): an await chain is walked from here, so a
    /// stack captured inside a job can report the bodies waiting on it. Set for
    /// the duration of a reaction job and restored after it.
    pub(crate) current_task_promise: Cell<Option<Value>>,
    /// The KeepDuringJob set (spec 26.1.1): WeakRef targets returned by
    /// `deref` in the current job stay alive until the job ends (the
    /// conservative stack scan covers the common case; this covers a deref
    /// result that is discarded immediately). Cleared at each job boundary.
    pub(crate) kept_during_job: RefCell<Vec<Value>>,
    /// GC-4: FinalizationRegistry cleanup jobs enqueued by the collector's
    /// compaction hook (it cannot touch the job queues — the collector runs
    /// with `&self`). Moved into `generic_jobs` by the next job drain; the
    /// job closures' regions are scanned alongside the queued jobs.
    pub(crate) pending_cleanup_jobs: RefCell<Vec<crate::job::Job>>,
    /// [[Cells]] and [[CleanupCallback]] of FinalizationRegistry instances,
    /// keyed by object identity (spec 26.2.1).
    pub(crate) finalization_registries:
        RefCell<IdMap<std::rc::Rc<std::cell::RefCell<crate::builtins::weakref::FinalizationData>>>>,
    /// CreateIterResultObject's cached `{value, done}` shape and the realm it
    /// was forked in (a realm switch refork). The two sequential
    /// `create_data_property` calls it replaces cost ~100-140 ns each on a
    /// fresh object; a generator `next()` spent ~160 ns there. Both handles
    /// are traced below.
    pub(crate) iter_result_realm: std::cell::Cell<Option<Handle<Realm>>>,
    pub(crate) iter_result_map: std::cell::Cell<Option<crux::Handle<crux::Map>>>,
    /// The base the cached `{value, done}` shape was forked from (the
    /// canonical empty map for `%Object.prototype%`), so an iteration-result
    /// object is created directly on it.
    pub(crate) iter_result_empty: std::cell::Cell<Option<crux::Handle<crux::Map>>>,
    /// The `%Generator.prototype%` methods `dispatch_call` compares a callee
    /// against, resolved once per prototype generation: every `g.next()`
    /// otherwise paid an intrinsic-table hash, three property lookups and
    /// three string conversions before dispatching. See
    /// [`crate::generator::GeneratorMethods`].
    pub(crate) generator_methods: std::cell::Cell<Option<crate::generator::GeneratorMethods>>,
    /// The for-of fast-verdict cache (Cut 24): "the Array-iteration
    /// infrastructure is stock" — %Array.prototype%'s own @@iterator is the
    /// intrinsic, %ArrayIteratorPrototype% has the stock `next`, and no
    /// `return` on the AIP chain. Re-validated against the three shared
    /// objects' generations.
    pub(crate) for_of_fast_cells: [Cell<Option<ForOfFastVerdict>>; crate::ir::MEMBER_CELLS],
    /// The Array-species fast verdict (this landing): "the species machinery
    /// of this %Array.prototype% is stock" — see [`ArraySpeciesVerdict`].
    /// Direct-mapped on the %Array.prototype% id (different realms' protos
    /// collide on an index only under the id check).
    pub(crate) species_fast_cells: [Cell<Option<ArraySpeciesVerdict>>; crate::ir::MEMBER_CELLS],
    /// The concat-spread verdict (this landing): "the %Array.prototype% ->
    /// %Object.prototype% chain of this %Array.prototype% carries no own
    /// @@isConcatSpreadable" — see [`ConcatSpreadVerdict`]. Direct-mapped on
    /// the %Array.prototype% id.
    pub(crate) spread_cells: [Cell<Option<ConcatSpreadVerdict>>; crate::ir::MEMBER_CELLS],
    /// The fronting array-element value cache (Cut 35 slice 13): (id, index,
    /// generation, value) — a hit returns the element with no
    /// property-vector borrow. Boxed per the Cut 27 lesson.
    pub(crate) array_element_value_cells:
        Box<[Cell<Option<crate::ir::ArrayElementValueCell>>; crate::ir::MEMBER_CELLS]>,
    /// The global call-site leaf cache (Cut 35 slice 12): name → the
    /// resolved leaf entry for a stable global callee, valid while the
    /// global object's identity and generation are unchanged. Boxed so the
    /// Agent's hot-field cache footprint stays small (the Cut 27 lesson).
    pub(crate) global_leaf_cells:
        RefCell<Box<[Option<crate::ir::GlobalLeafCell>; crate::ir::GLOBAL_CELLS]>>,
    /// The slot-callee leaf cache (Cut 35 slice 12): frame-slot index → the
    /// resolved leaf entry for the closure held there, validated by the
    /// callee's heap payload (the held `callee` keeps it alive). Boxed per
    /// the Cut 27 lesson.
    pub(crate) slot_leaf_cells:
        RefCell<Box<[Option<crate::ir::SlotLeafCell>; crate::ir::SLOT_LEAF_CELLS]>>,
    /// The call sites' negative leaf verdicts (see
    /// [`crate::ir::NotLeafCell`]): same index space as
    /// `slot_leaf_cells`, but a separate table so the positive cell's hot
    /// path stays one payload compare.
    pub(crate) not_leaf_cells:
        Box<[Cell<Option<crate::ir::NotLeafCell>>; crate::ir::SLOT_LEAF_CELLS]>,
    /// Part B, B5.4: cached constructor boilerplate maps — (function id,
    /// prototype id, generation) → the final shape its body's `this.*`
    /// stores transition to, so every construct after the first starts the
    /// object on the final map (see [`crate::ir::ConstructMapCell`]).
    pub(crate) construct_maps:
        Box<[Cell<Option<crate::ir::ConstructMapCell>>; crate::ir::CONSTRUCT_PROTO_CELLS]>,
    /// Cut 73: the pre-forked ordinary-function boilerplate shape — the
    /// 2-key `length`/`name` map — forked ONCE per agent and reused by every
    /// `register_function` (the (key, attrs) inputs are process constants, so
    /// the cache never invalidates). Traced below so a collection between
    /// creates cannot free the shape (`function.rs` `function_boilerplate_map`).
    pub(crate) function_boilerplate_map: Cell<Option<crux::Handle<crux::Map>>>,
    /// The for-in enumeration cache (this landing): base id -> the
    /// enumerated (level, key) list + the full chain snapshot for a base
    /// whose whole prototype chain is generation-tracked (see
    /// [`crate::ir::ForInEnumCache`]). Direct-mapped on the base id and
    /// traced (each entry retains its base — and through it the chain —
    /// plus the key Values). A ForInBegin probe re-walks the LIVE chain
    /// comparing (id, generation); an unchanged chain reuses the cached
    /// list instead of re-enumerating (own_property_keys + per-key
    /// descriptor reads + key boxing) on every re-entry. Boxed per the Cut
    /// 27 lesson.
    pub(crate) for_in_cells:
        RefCell<Box<[Option<crate::ir::ForInEnumCache>; crate::ir::FOR_IN_CELLS]>>,
    /// The same (level, key) lists keyed by the base's SHAPE (live map id)
    /// instead of its identity — see [`crate::ir::ForInShapeCache`]. A fresh
    /// object in a loop shares the shape of the last one, so this is what
    /// makes a per-iteration `for (k in {...})` re-enumerating free.
    pub(crate) for_in_shape_cells:
        RefCell<Box<[Option<crate::ir::ForInShapeCache>; crate::ir::FOR_IN_CELLS]>>,
    /// `OrdinaryOwnPropertyKeys` per base SHAPE (live map id), for the
    /// `CopyDataProperties` consumers (spread, `Object.assign`, object rest)
    /// that enumerate a fresh source every iteration — see
    /// [`crate::ir::OwnKeysShapeCache`].
    pub(crate) own_keys_shape_cells:
        RefCell<Box<[Option<crate::ir::OwnKeysShapeCache>; crate::ir::OWN_KEYS_SHAPE_CELLS]>>,
    /// The eight `typeof` result strings, boxed once per agent (see
    /// `crux::value::type_of_kind`). `typeof x === "…"` is everywhere, and
    /// every evaluation of the step used to box the same five-to-nine
    /// character constant into the arena: one allocation per `typeof`.
    pub(crate) type_strings: RefCell<[Option<Value>; 8]>,
    /// The boxed empty string. Every anonymous function's `name` property is
    /// `""`, and a closure used to box a fresh one per creation.
    pub(crate) empty_string: std::cell::Cell<Option<Value>>,
    /// The boxed value of an atom's string, direct-mapped (see
    /// `Agent::atom_string_value`): naming a closure after its binding or its
    /// object-literal key occurs once per evaluation, and the name is the same
    /// atom every time.
    pub(crate) atom_string_cells: Box<[crate::ir::AtomStringCell; crate::ir::ATOM_STRING_CELLS]>,
    /// The boxed string for a literal's text (`Agent::literal_string_value`): a
    /// literal evaluates to the same string every time, but its text is plain
    /// data owned by the AST, so there is no atom to key a box by — the key is a
    /// fingerprint of the text plus a content compare.
    pub(crate) literal_string_cells: Box<[crate::expr::LiteralStringCell]>,
    /// The unit count the literal-string cells currently hold, so an entry is
    /// only cached while the cache's total stays within its budget.
    pub(crate) literal_string_units: Cell<usize>,
    /// The leaf-inline cache (Cut 34): function id → the record data
    /// `do_call_fast` needs (compiled ir, strictness, closure env), so a hot
    /// leaf call skips the `ecma_functions` table lookup. Boxed per the
    /// Cut 27 lesson.
    pub(crate) leaf_cache: RefCell<Box<[LeafCacheCell; crate::ir::LEAF_CACHE]>>,
    /// The same-stack record cache: function id → what `try_push_inline_call`
    /// reads out of the `ecma_functions` record, so a hot recursive or plain
    /// call skips the table lookup. Boxed per the Cut 27 lesson.
    pub(crate) same_stack_cache: RefCell<Box<[SameStackCell; crate::ir::SAME_STACK_CACHE]>>,
    /// The enumerable-key cache: object id → its enumerable own string keys as
    /// ready-made values, so `Object.keys` on a stable object allocates only
    /// the result array. Boxed per the Cut 27 lesson.
    pub(crate) enum_key_cells: RefCell<Box<[EnumKeyCacheCell; crate::ir::ENUM_KEY_CELLS]>>,
    /// The same enumerable-key values keyed by base SHAPE (live map id):
    /// `Object.keys` on a fresh object inside a loop — see
    /// [`crate::ir::EnumKeyShapeCell`].
    pub(crate) enum_key_shape_cells:
        RefCell<Box<[Option<crate::ir::EnumKeyShapeCell>; crate::ir::ENUM_KEY_CELLS]>>,
    /// The IC value cells, in the roots like the rest of the traced state.
    /// They are `Cell`s (not `RefCell`s): the payloads are `Copy`, so a read
    /// is a load and a write a store, with no borrow flag on the hot path.
    /// `Cell` is `#[repr(transparent)]`, which is also what keeps the compiled
    /// lanes' addressing intact — see [`AgentRoots::member_value_cell_base`].
    ///
    /// `member_value_cells` is the fronting read-side cache (Cut 35 slice 11):
    /// (id, name, generation, value), a plain `#[repr(C)]` array so the
    /// compiled `GetMemberName` probe reads the cells at fixed offsets;
    /// `MemberValueCell::empty()`'s impossible id never validates.
    pub(crate) member_value_cells:
        Box<[Cell<crate::ir::MemberValueCell>; crate::ir::MEMBER_VALUE_CELLS]>,
    /// The computed-read value cache (G8): (key Value, interned atom) for
    /// `o[k]`, keyed by the key's identity rather than an interned atom so the
    /// compiled probe can run before the key is converted; traced, because the
    /// key box must outlive the cell, which is what makes the identity match
    /// sound.
    pub(crate) computed_read_cells:
        [Cell<crate::ir::ComputedReadCell>; crate::ir::COMPUTED_READ_CELLS],
    /// The JIT's direct-mapped global-VALUE cells (Cut 36): `name` + the
    /// capturing `(global_id, generation)` validate the cached value against
    /// the global object's LIVE identity and generation (the generation bumps
    /// on any own-property change), so the compiled `LoadGlobal` fast path
    /// reads the value in place and only calls `get_global` on a miss.
    /// `load_global_value` repopulates the cell on every successful read.
    pub(crate) global_value_cells: [Cell<crate::jit::GlobalValueCell>; crate::ir::GLOBAL_CELLS],
    /// The frames of each host stack-trace capture (v8::StackTrace), keyed by
    /// the *box address* of the object the capture handed back — that object
    /// exists so the entry has a liveness, and [`AgentRoots::compact_weak_tables`]
    /// drops entries whose object is dead. A leak-free version of what
    /// `error_stack` does with an identity key, and the reason the key is an
    /// address rather than an id.
    pub(crate) stack_traces: RefCell<std::collections::HashMap<usize, Vec<crate::api::StackFrame>>>,
    /// [[WeakRefTarget]] of WeakRef instances, keyed by object identity
    /// (spec 26.1.1: the target is held weakly — `deref` returns it while it
    /// is reachable, `undefined` once a collection clears it; GC-4).
    pub(crate) weak_ref_targets: RefCell<std::collections::HashMap<u64, Value>>,
    /// The wasm JS-API wrapper tables (Cut 10). Their values are heap edges,
    /// so they are roots: an untraced `Value` here is freed, its object id
    /// reused, and a later lookup returns the wrong object (e.g.
    /// `Instance.exports` yielding a Promise). The index-only wasm tables
    /// (`wasm_exports`, `wasm_memories`, `wasm_tables`, `wasm_globals`,
    /// `wasm_tags`, and the engine store) stay on the agent: they hold object
    /// ids and store cells, which the collector never reads.
    #[cfg(feature = "wasm")]
    pub(crate) wasm_streaming_handlers: RefCell<
        std::collections::HashMap<u64, std::rc::Rc<crate::builtins::wasm::StreamingHandler>>,
    >,
    #[cfg(feature = "wasm")]
    pub(crate) wasm_instance_exports: RefCell<std::collections::HashMap<u64, Value>>,
    #[cfg(feature = "wasm")]
    pub(crate) wasm_func_objects: RefCell<std::collections::HashMap<wasm::FuncKey, Value>>,
    #[cfg(feature = "wasm")]
    pub(crate) wasm_memory_objects: RefCell<std::collections::HashMap<usize, Value>>,
    #[cfg(feature = "wasm")]
    pub(crate) wasm_memory_buffers: RefCell<std::collections::HashMap<usize, Value>>,
    #[cfg(feature = "wasm")]
    pub(crate) wasm_table_objects: RefCell<std::collections::HashMap<usize, Value>>,
    #[cfg(feature = "wasm")]
    pub(crate) wasm_global_objects: RefCell<std::collections::HashMap<usize, Value>>,
    #[cfg(feature = "wasm")]
    pub(crate) wasm_host_functions:
        RefCell<std::collections::HashMap<u64, (Value, wasm::types::FuncType)>>,
    #[cfg(feature = "wasm")]
    pub(crate) wasm_tag_objects: RefCell<std::collections::HashMap<usize, Value>>,
    #[cfg(feature = "wasm")]
    pub(crate) wasm_js_exceptions: RefCell<std::collections::HashMap<usize, Value>>,
    #[cfg(feature = "wasm")]
    pub(crate) wasm_extern_values: RefCell<std::collections::HashMap<u32, Value>>,
    /// The internal state of ArrayBuffer/SharedArrayBuffer objects, keyed by
    /// object identity (spec 25.1.1: [[ArrayBufferData]],
    /// [[ArrayBufferByteLength]], [[ArrayBufferMaxByteLength]], and the
    /// resizable/growable + shared flags).
    ///
    /// The entry is not a cell of its own: every reader takes a `Ref` into the
    /// table and drops it before anything that can allocate (a coercion, the
    /// species constructor), which is the discipline the buffer builtins
    /// already followed for the per-entry cell. Inserting while one is held
    /// therefore *panics*, so a new buffer must be allocated before the state
    /// of an existing one is read — never in the middle of the read.
    pub(crate) buffer_data: RefCell<IdMap<crate::builtins::array_buffer::BufferState>>,
    /// The [[ViewedArrayBuffer]], [[ByteLength]], and [[ByteOffset]] of
    /// DataView instances, keyed by object identity (spec 25.4.2).
    pub(crate) dataview_data: RefCell<IdMap<crate::builtins::dataview::DataViewState>>,
    /// Host-provided module sources, keyed by specifier (HostResolveImportedModule).
    pub(crate) host_modules:
        RefCell<std::collections::HashMap<crux::string::JsString, crate::module::HostModuleSource>>,
    /// Host-provided Module Source Objects for a source-phase import
    /// (`v8::Module::ResolveSourceCallback`), keyed by the module record's
    /// address. A record the host did not name gets the standard
    /// `%AbstractModuleSource%` the engine builds.
    pub(crate) host_module_sources: RefCell<std::collections::HashMap<usize, Value>>,
    /// The module behind each namespace object, keyed by object identity.
    pub(crate) module_namespaces:
        RefCell<std::collections::HashMap<u64, Handle<crate::module::SourceTextModule>>>,
    /// The module behind each deferred namespace object ([[Deferred]] =
    /// true), keyed by object identity.
    pub(crate) deferred_namespaces:
        RefCell<std::collections::HashMap<u64, Handle<crate::module::SourceTextModule>>>,
    /// The module behind each `%AbstractModuleSource%` instance, keyed by
    /// object identity.
    pub(crate) module_sources:
        RefCell<std::collections::HashMap<u64, Handle<crate::module::SourceTextModule>>>,
    /// The dynamic-import namespace resolvers, keyed by function identity.
    pub(crate) import_namespace_resolvers: RefCell<std::collections::HashMap<u64, (Value, Value)>>,
    /// The wait state of an `import.defer(...).then(...)` promise: (remaining,
    /// capability resolve, capability reject, module).
    pub(crate) deferred_module_waits:
        RefCell<std::collections::HashMap<u64, crate::module::DeferredWait>>,
    /// The module behind each DeferredModule `.then` method (import-defer),
    /// keyed by function identity.
    pub(crate) deferred_module_thens:
        RefCell<std::collections::HashMap<u64, Handle<crate::module::SourceTextModule>>>,
    /// The in-flight module evaluations (spec 16.2.2.5 InnerModuleEvaluation
    /// stack): used to detect dependency cycles and find the cycle root.
    pub(crate) module_eval_stack:
        RefCell<Vec<crux::handle::Handle<crate::module::SourceTextModule>>>,
    /// The staged module records of a development hot replacement in progress.
    pub(crate) module_staging: RefCell<Option<crate::module::ModuleStaging>>,
    /// Cut 43: per-site compiled bodies, keyed by the shared body `Rc<Block>`
    /// pointer (the canonical site identity `shared_function_body` returns) —
    /// now in [`AgentRoots`], with the rationale.
    /// The realm a job is running in, set by the drain for the job's own realm
    /// and nothing else (spec 9.5.4 hands the host a realm to run a job in).
    ///
    /// It is V8's `isolate->context()`: [`current_realm`](Self::current_realm)
    /// prefers a running execution context and falls back to this, which before
    /// was an error — a job runs with no execution context of its own, so the
    /// realm carried by the queue is the only one an engine hook fired from a
    /// job can answer.
    pub(crate) entered_realm: Cell<Option<Handle<Realm>>>,
    /// The [[InitializedCollator]] records of Intl.Collator instances,
    /// keyed by object identity (ECMA-402 §10).
    pub(crate) intl_collator_data: RefCell<IdMap<crate::builtins::intl::collator::CollatorRecord>>,
    /// The [[InitializedDateTimeFormat]] records of Intl.DateTimeFormat
    /// instances, keyed by object identity (ECMA-402 §11).
    pub(crate) intl_date_time_format_data:
        RefCell<IdMap<crate::builtins::intl::date_time_format::DateTimeFormatRecord>>,
    /// The [[InitializedNumberFormat]] records of Intl.NumberFormat
    /// instances, keyed by object identity (ECMA-402 §16: the resolved
    /// options).
    pub(crate) intl_number_format_data:
        RefCell<IdMap<crate::builtins::intl::number_format::NumberFormatRecord>>,
    /// The [[InitializedPluralRules]] records of Intl.PluralRules
    /// instances, keyed by object identity (ECMA-402 §17: the plural type
    /// and the digit/notation options).
    pub(crate) intl_plural_rules_data:
        RefCell<IdMap<crate::builtins::intl::plural_rules::PluralRulesRecord>>,
    /// The [[SegmentsSegmenter]]/[[SegmentsString]] slots of Intl.Segmenter
    /// `segment()` results (ECMA-402 §19.5).
    pub(crate) intl_segments_data: RefCell<IdMap<crate::builtins::intl::segmenter::SegmentsRecord>>,
    /// The [[IteratingSegmenter]]/[[IteratedString]]/
    /// [[IteratedStringNextSegmentCodeUnitIndex]] slots of segment
    /// iterators (ECMA-402 §19.6).
    pub(crate) intl_segment_iterator_data:
        RefCell<IdMap<crate::builtins::intl::segmenter::SegmentIteratorRecord>>,
    /// The [[InitializedTemporal*]] records of Temporal instances, keyed by
    /// object identity (the proposal-temporal internal slots).
    pub(crate) temporal_data: RefCell<IdMap<crate::builtins::temporal::TemporalRecord>>,
    /// The [[Calendar]] internal slot of Temporal instances, keyed by object
    /// identity (the proposal-temporal calendar field; default "iso8601").
    pub(crate) temporal_calendars: RefCell<IdMap<crux::string::JsString>>,
    /// [[IteratedString]] and [[StringIteratorNextIndex]] of String iterators,
    /// keyed by object identity (spec 22.1.5: the iterator's internal slots).
    pub(crate) string_iter_data: RefCell<IdMap<(Option<crux::string::JsString>, u64)>>,
    /// [[IteratingRegExp]], [[IteratedString]], [[Global]], [[Unicode]], and
    /// [[Done]] of RegExp String iterators (spec 22.2.6).
    pub(crate) regexp_string_iter_data: RefCell<IdMap<RegexpStringIterRecord>>,
    /// [[SymbolData]] of Symbol wrapper objects, keyed by object identity
    /// (spec 20.4.1: `Object(sym)` boxes the symbol).
    pub(crate) symbol_data: RefCell<IdMap<crux::symbol::Symbol>>,
    /// [[BigIntData]] of BigInt wrapper objects, keyed by object identity
    /// (spec 21.2.1: `Object(5n)` boxes the BigInt).
    pub(crate) bigint_data: RefCell<IdMap<crux::BigInt>>,
    /// The RegExp internal state ([[OriginalSource]], [[OriginalFlags]],
    /// [[RegExpRecord]], [[RegExpMatcher]]) of RegExp instances, keyed by
    /// object identity (spec 22.2.5). The state is handed out as a clone: its
    /// compiled program is shared through an `Rc`, so the copy is one refcount
    /// bump, and no reader can hold a guard across an exec.
    pub(crate) regexp_data: RefCell<IdMap<crate::builtins::regexp::RegExpState>>,
    /// The [[RawJSON]] text of JSON.rawJSON objects, keyed by object identity
    /// (spec 26.6.3).
    pub(crate) raw_json_data: RefCell<IdMap<JsString>>,
    /// The ECMAScript-function records, keyed by function identity: the spec
    /// 10.2.1 slots [[Environment]], [[FormalParameters]], [[ECMAScriptCode]],
    /// [[ThisMode]], [[HomeObject]].
    ///
    /// A record is read on every call and written when a class, a method's
    /// home object or a lazy `prototype` is set up, so both sides reach it
    /// through [`Agent::ecma_function`]/[`Agent::ecma_function_mut`], which
    /// hand out a guard. Hold one only while fields are copied out: a guard
    /// held across an allocation aborts that collection, and one held across
    /// an insert into the same table panics.
    pub(crate) ecma_functions: RefCell<crate::function::FunctionTable>,
}

impl AgentRoots {
    /// The `JitCallContext` base of the member value cells.
    ///
    /// The compiled lanes index it as `*mut MemberValueCell` at
    /// `index * size_of::<MemberValueCell>()`; `Cell<T>` is
    /// `#[repr(transparent)]` over `T`, so the `Cell` array's element-0 address
    /// and stride are the payload's, and the box's allocation is fixed for the
    /// agent's life, so the address never moves.
    pub(crate) fn member_value_cell_base(&self) -> *mut std::os::raw::c_void {
        self.member_value_cells
            .as_slice()
            .as_ptr()
            .cast_mut()
            .cast()
    }

    /// The `JitCallContext` base of the computed-read cells (see
    /// [`AgentRoots::member_value_cell_base`]).
    pub(crate) fn computed_read_cell_base(&self) -> *mut std::os::raw::c_void {
        self.computed_read_cells
            .as_slice()
            .as_ptr()
            .cast_mut()
            .cast()
    }

    /// The `JitCallContext` base of the global value cells (see
    /// [`AgentRoots::member_value_cell_base`]).
    pub(crate) fn global_value_cell_base(&self) -> *mut std::os::raw::c_void {
        self.global_value_cells
            .as_slice()
            .as_ptr()
            .cast_mut()
            .cast()
    }

    /// GC-2: the thread-scoped roots of a collection — the Vms currently
    /// running bodies (their heap-buffered value stacks are invisible to the
    /// conservative stack scan) and the opaque job closures' captured regions.
    /// Nothing here is addressed through an `Agent`: the containers are the
    /// roots' own and the rest belongs to the thread.
    pub(crate) fn trace_active_run_state(&self, visit: &mut dyn FnMut(GcAny)) {
        // GC-2: the Vms currently running bodies (their heap-buffered value
        // stacks are invisible to the conservative stack scan). Pooled and
        // suspended Vms are covered by `vm_pool` and the generator/async
        // tables above.
        crate::ir::trace_active_vms(visit);
        // GC-2: the opaque job closures hold captured Values; scan their
        // boxes conservatively (queued jobs plus the job currently running).
        let mut regions: Vec<(*const u8, usize)> = Vec::new();
        if !self.collect_job_regions(&mut regions) {
            crux::heap::note_aborted_trace();
            return;
        }
        RUNNING_JOB_REGION.with(|region| {
            if let Some(region) = &*region.borrow() {
                regions.push(*region);
            }
        });
        if !regions.is_empty() {
            crux::heap::scan_regions(&regions, visit);
        }
    }

    /// The realm a collection-time reaction (a FinalizationRegistry cleanup
    /// job) belongs to: the running execution context's, else the realm the
    /// last job was entered for. `None` before any context has run.
    fn collection_realm(&self) -> Option<Handle<Realm>> {
        if let Some(context) = self.execution_context_stack.last() {
            return Some(context.realm);
        }
        self.entered_realm.get()
    }

    /// GC-4: whether any weak structure exists — the collector then runs a
    /// scan-free mark so the weak tables compact against true heap
    /// reachability instead of stale stack words. A `RefCell` mid-borrow
    /// (the tables are read-only here) defaults to `true`: the precise pass
    /// is harmless when the tables are empty.
    fn has_weak_structures(&self) -> bool {
        !self.weak_map_data.borrow().is_empty()
            || !self.weak_set_data.borrow().is_empty()
            || !self.finalization_registries.borrow().is_empty()
            || self
                .stack_traces
                .try_borrow()
                .is_ok_and(|traces| !traces.is_empty())
            || self
                .weak_ref_targets
                .try_borrow()
                .is_ok_and(|targets| !targets.is_empty())
    }

    /// GC-3/GC-4: the pre-sweep compaction — drop the WeakMap/WeakSet
    /// entries and WeakRef targets whose key (or element, or target) box is
    /// dead, and process the FinalizationRegistry cells: a dead target's
    /// cell is removed and its held value captured into a cleanup job
    /// (retained so the sweep does not free it); a live cell's dead
    /// unregister token is cleared. Runs while the dead boxes are still
    /// allocated, so the entry values are readable.
    fn compact_weak_tables(&self, dead: &[usize], retain: &mut dyn FnMut(crux::heap::GcAny)) {
        if dead.is_empty() {
            return;
        }
        // The collector sorts the dead set before the hook runs, so a
        // membership test is a binary search — the SipHash HashSet of every
        // dead address was measurable per collection.
        let is_dead = |addr: usize| dead.binary_search(&addr).is_ok();
        // A stack-trace capture is held under the box address of the object it
        // hands back, so a capture the host stopped holding is dropped here —
        // the hook runs between the mark and the sweep, while the dead boxes are
        // still allocated and their addresses cannot yet have been reused.
        self.stack_traces
            .borrow_mut()
            .retain(|address, _| !is_dead(*address));
        for cell in self.weak_map_data.borrow().values() {
            let mut data = cell.borrow_mut();
            data.entries.retain(|entry| match entry {
                Some((key, _)) => match value_box_addr(key) {
                    Some(key) => !is_dead(key.addr()),
                    // A non-heap key cannot have been swept.
                    None => true,
                },
                None => false,
            });
            // Compaction renumbered the slots, so the accelerator's rows are
            // stale (and a dropped entry's rows would dangle).
            data.rebuild_index();
        }
        for cell in self.weak_set_data.borrow().values() {
            let mut data = cell.borrow_mut();
            data.entries.retain(|entry| match entry {
                Some(element) => match value_box_addr(element) {
                    Some(element) => !is_dead(element.addr()),
                    None => true,
                },
                None => false,
            });
            // Compaction renumbered the slots, so the accelerator's rows are
            // stale (and a dropped element's rows would dangle).
            data.rebuild_index();
        }
        // GC-4 WeakRef: a dead target clears the entry (deref → undefined).
        for target in self.weak_ref_targets.borrow_mut().values_mut() {
            if let Some(target_box) = value_box_addr(target)
                && is_dead(target_box.addr())
            {
                *target = Value::Undefined;
            }
        }
        // GC-4 FinalizationRegistry: dead-target cells are removed and
        // their held values captured into a cleanup job (retained so the
        // sweep keeps them); dead unregister tokens on live cells clear.
        let Some(realm) = self.collection_realm() else {
            return;
        };
        for data in self.finalization_registries.borrow().values() {
            let mut data = data.borrow_mut();
            let mut cells = std::mem::take(&mut data.cells);
            let mut i = 0;
            while i < cells.len() {
                let cell = &cells[i];
                let target_dead =
                    value_box_addr(&cell.target).is_some_and(|target| is_dead(target.addr()));
                if target_dead {
                    let cell = cells.swap_remove(i);
                    let callback = data.callback;
                    let held_value = cell.held_value;
                    if let Some(held) = value_box_addr(&held_value) {
                        retain(held);
                    }
                    let cleanup_closure = move |agent: &mut crate::agent::Agent| {
                        crate::function::call(agent, &callback, Value::Undefined, &[held_value])
                    };
                    let job = crate::job::Job::new(Some(realm), cleanup_closure);
                    self.pending_cleanup_jobs.borrow_mut().push(job);
                } else {
                    // Live cell: clear a dead unregister token so the
                    // dangling handle is never compared.
                    if let Some(token) = &mut cells[i].unregister_token
                        && let Some(token_box) = value_box_addr(token)
                        && is_dead(token_box.addr())
                    {
                        cells[i].unregister_token = None;
                    }
                    i += 1;
                }
            }
            data.cells = cells;
        }
    }

    /// Drop the `array_iter_data` entries of Array iterators the sweep
    /// reclaimed. `dead` is the sweep's address list (the conservative mark's
    /// result, while no allocation can have reused a slot). Without this, every
    /// dead iterator's entry keeps its iterated array a root forever, and the
    /// map's trace grows with the number of iterators ever created.
    fn reap_dead_iterators(&self, dead: &[usize]) {
        if dead.is_empty() {
            return;
        }
        let Ok(mut map) = self.array_iter_data.try_borrow_mut() else {
            return;
        };
        if map.is_empty() {
            return;
        }
        map.retain(|_, (_, _, _, iterator)| dead.binary_search(&iterator.addr()).is_err());
    }

    /// Drop the states of generators whose object the sweep reclaimed. Without
    /// this every generator ever created leaves a rooted state in the table —
    /// its environment, execution context, suspended VM and arguments stay
    /// reachable — so the traced root set grows with the number of generators
    /// the program has created and every collection scans them. The sweep's
    /// address list is the conservative mark's result, so a generator object
    /// held only in a Rust stack local is never pruned.
    fn reap_dead_generators(&self, dead: &[usize]) {
        if dead.is_empty() {
            return;
        }
        let Ok(mut map) = self.generators.try_borrow_mut() else {
            return;
        };
        if map.is_empty() {
            return;
        }
        map.retain(|_, state| match state.try_borrow() {
            Ok(state) => dead.binary_search(&state.object_addr).is_err(),
            // A state borrowed here is a generator body executing across the
            // collection: alive by definition.
            Err(_) => true,
        });
        drop(map);
        let Ok(mut map) = self.async_generators.try_borrow_mut() else {
            return;
        };
        map.retain(|_, state| match state.try_borrow() {
            Ok(state) => dead.binary_search(&state.object_addr).is_err(),
            Err(_) => true,
        });
    }

    /// Drop the states of RegExp instances whose object the sweep reclaimed.
    /// Without this every `new RegExp` (and every `split`'s sticky splitter)
    /// leaves an entry behind forever — its source string and constructor stay
    /// rooted by the table's trace — so both the map and the traced root set
    /// grow with the number of RegExp objects ever created. The sweep's
    /// address list is the mark's result, so a RegExp still reachable from the
    /// traced roots (including a `RootScope` around a Rust local) is never
    /// pruned, and an entry with no recorded object address stays (no box
    /// lives at address 0).
    fn reap_dead_regexps(&self, dead: &[usize], dead_sorted: bool) {
        if dead.is_empty() {
            return;
        }
        let Ok(mut map) = self.regexp_data.try_borrow_mut() else {
            return;
        };
        if map.is_empty() {
            return;
        }
        if dead_sorted {
            map.retain(|_, state| {
                state.object_addr == 0 || dead.binary_search(&state.object_addr).is_err()
            });
            return;
        }
        // The swept list is unsorted when only regexp states exist. Sorting
        // the (smaller) state-address list and probing it for each swept
        // address avoids sorting the whole sweep for a modest table.
        let mut targets: Vec<usize> = map
            .values()
            .map(|state| state.object_addr)
            .filter(|&addr| addr != 0)
            .collect();
        targets.sort_unstable();
        targets.dedup();
        let mut dead_targets: Vec<usize> = dead
            .iter()
            .copied()
            .filter(|addr| targets.binary_search(addr).is_ok())
            .collect();
        if dead_targets.is_empty() {
            return;
        }
        dead_targets.sort_unstable();
        dead_targets.dedup();
        map.retain(|_, state| {
            state.object_addr == 0 || dead_targets.binary_search(&state.object_addr).is_err()
        });
    }

    fn new() -> AgentRoots {
        AgentRoots {
            live_registry: std::cell::Cell::new(std::ptr::null()),
            execution_context_stack: ContextStack::new(),
            promise_jobs: RefCell::new(VecDeque::new()),
            pending_dynamic_imports: RefCell::new(std::collections::HashMap::new()),
            host_jobs: RefCell::new(Vec::new()),
            host_job_free: RefCell::new(Vec::new()),
            generic_jobs: RefCell::new(VecDeque::new()),
            timeout_jobs: RefCell::new(VecDeque::new()),
            microtask_queues: RefCell::new(Vec::new()),
            kept_alive: RefCell::new(Vec::new()),
            promise_compound: RefCell::new(IdMap::default()),
            promise_finally: RefCell::new(IdMap::default()),
            async_resume: RefCell::new(IdMap::default()),
            await_states: RefCell::new(IdMap::default()),
            generators: RefCell::new(IdMap::default()),
            async_generators: RefCell::new(IdMap::default()),
            vm_pool: RefCell::new(Vec::new()),
            compiled_bodies: RefCell::new(std::collections::HashMap::default()),
            script_bodies: RefCell::new(std::collections::HashMap::new()),
            paused: RefCell::new(None),
            realms: RefCell::new(Vec::new()),
            function_realms: RefCell::new(std::collections::HashMap::new()),
            shadow_realms: RefCell::new(std::collections::HashMap::default()),
            shadow_wrapped: RefCell::new(std::collections::HashMap::default()),
            shadow_handlers: RefCell::new(std::collections::HashMap::default()),
            ecma_functions: RefCell::new(crate::function::FunctionTable::default()),
            map_data: RefCell::new(IdMap::default()),
            set_data: RefCell::new(IdMap::default()),
            weak_map_data: RefCell::new(IdMap::default()),
            weak_set_data: RefCell::new(IdMap::default()),
            map_iter_data: RefCell::new(IdMap::default()),
            set_iter_data: RefCell::new(IdMap::default()),
            async_from_sync: RefCell::new(std::collections::HashMap::new()),
            async_generator_awaits: RefCell::new(std::collections::HashMap::new()),
            iterator_helpers: RefCell::new(std::collections::HashMap::new()),
            wrapped_iterators: RefCell::new(std::collections::HashMap::new()),
            async_iterator_helpers: RefCell::new(std::collections::HashMap::new()),
            async_iterator_awaits: RefCell::new(std::collections::HashMap::new()),
            async_iterator_eager: RefCell::new(std::collections::HashMap::new()),
            async_iterator_pending: RefCell::new(std::collections::HashMap::new()),
            async_from_sync_continuations: RefCell::new(IdMap::default()),
            error_stack: RefCell::new(IdMap::default()),
            global_symbol_registry: RefCell::new(Vec::new()),
            current_task_promise: Cell::new(None),
            kept_during_job: RefCell::new(Vec::new()),
            pending_cleanup_jobs: RefCell::new(Vec::new()),
            finalization_registries: RefCell::new(IdMap::default()),
            iter_result_realm: Cell::new(None),
            iter_result_map: Cell::new(None),
            iter_result_empty: Cell::new(None),
            generator_methods: Cell::new(None),
            for_of_fast_cells: std::array::from_fn(|_| Cell::new(None)),
            species_fast_cells: std::array::from_fn(|_| Cell::new(None)),
            spread_cells: std::array::from_fn(|_| Cell::new(None)),
            for_in_cells: RefCell::new(Box::new(std::array::from_fn(|_| None))),
            for_in_shape_cells: RefCell::new(Box::new(std::array::from_fn(|_| None))),
            own_keys_shape_cells: RefCell::new(Box::new(std::array::from_fn(|_| None))),
            type_strings: RefCell::new(std::array::from_fn(|_| None)),
            empty_string: std::cell::Cell::new(None),
            atom_string_cells: Box::new(std::array::from_fn(|_| std::cell::Cell::new(None))),
            literal_string_cells: (0..crate::expr::LITERAL_STRING_CELLS)
                .map(|_| std::cell::RefCell::new(None))
                .collect::<Vec<_>>()
                .into_boxed_slice(),
            literal_string_units: Cell::new(0),
            array_element_value_cells: Box::new(std::array::from_fn(|_| Cell::new(None))),
            global_leaf_cells: RefCell::new(Box::new(std::array::from_fn(|_| None))),
            slot_leaf_cells: RefCell::new(Box::new(std::array::from_fn(|_| None))),
            not_leaf_cells: Box::new(std::array::from_fn(|_| Cell::new(None))),
            leaf_cache: RefCell::new(Box::new(std::array::from_fn(|_| None))),
            same_stack_cache: RefCell::new(Box::new(std::array::from_fn(|_| None))),
            enum_key_cells: RefCell::new(Box::new(std::array::from_fn(|_| None))),
            enum_key_shape_cells: RefCell::new(Box::new(std::array::from_fn(|_| None))),
            member_value_cells: {
                // Heap-direct: the 4096-slot table must not sit on a small
                // native stack.
                let mut cells: Vec<Cell<crate::ir::MemberValueCell>> =
                    Vec::with_capacity(crate::ir::MEMBER_VALUE_CELLS);
                cells.resize_with(crate::ir::MEMBER_VALUE_CELLS, || {
                    Cell::new(crate::ir::MemberValueCell::empty())
                });
                cells
                    .into_boxed_slice()
                    .try_into()
                    .unwrap_or_else(|_| unreachable!("sized exactly MEMBER_VALUE_CELLS"))
            },
            computed_read_cells: std::array::from_fn(|_| {
                Cell::new(crate::ir::ComputedReadCell::empty())
            }),
            global_value_cells: std::array::from_fn(|_| {
                Cell::new(crate::jit::GlobalValueCell::empty())
            }),
            stack_traces: RefCell::new(std::collections::HashMap::new()),
            weak_ref_targets: RefCell::new(std::collections::HashMap::new()),
            #[cfg(feature = "wasm")]
            wasm_streaming_handlers: RefCell::new(std::collections::HashMap::new()),
            #[cfg(feature = "wasm")]
            wasm_instance_exports: RefCell::new(std::collections::HashMap::new()),
            #[cfg(feature = "wasm")]
            wasm_func_objects: RefCell::new(std::collections::HashMap::new()),
            #[cfg(feature = "wasm")]
            wasm_memory_objects: RefCell::new(std::collections::HashMap::new()),
            #[cfg(feature = "wasm")]
            wasm_memory_buffers: RefCell::new(std::collections::HashMap::new()),
            #[cfg(feature = "wasm")]
            wasm_table_objects: RefCell::new(std::collections::HashMap::new()),
            #[cfg(feature = "wasm")]
            wasm_global_objects: RefCell::new(std::collections::HashMap::new()),
            #[cfg(feature = "wasm")]
            wasm_host_functions: RefCell::new(std::collections::HashMap::new()),
            #[cfg(feature = "wasm")]
            wasm_tag_objects: RefCell::new(std::collections::HashMap::new()),
            #[cfg(feature = "wasm")]
            wasm_js_exceptions: RefCell::new(std::collections::HashMap::new()),
            #[cfg(feature = "wasm")]
            wasm_extern_values: RefCell::new(std::collections::HashMap::new()),
            construct_maps: Box::new(std::array::from_fn(|_| Cell::new(None))),
            function_boilerplate_map: Cell::new(None),
            intl_number_format_data: RefCell::new(IdMap::default()),
            intl_plural_rules_data: RefCell::new(IdMap::default()),
            intl_date_time_format_data: RefCell::new(IdMap::default()),
            intl_collator_data: RefCell::new(IdMap::default()),
            intl_segments_data: RefCell::new(IdMap::default()),
            intl_segment_iterator_data: RefCell::new(IdMap::default()),
            temporal_data: RefCell::new(IdMap::default()),
            temporal_calendars: RefCell::new(IdMap::default()),
            string_iter_data: RefCell::new(IdMap::default()),
            regexp_string_iter_data: RefCell::new(IdMap::default()),
            host_modules: RefCell::new(std::collections::HashMap::new()),
            host_module_sources: RefCell::new(std::collections::HashMap::new()),
            module_namespaces: RefCell::new(std::collections::HashMap::new()),
            deferred_namespaces: RefCell::new(std::collections::HashMap::new()),
            module_sources: RefCell::new(std::collections::HashMap::new()),
            import_namespace_resolvers: RefCell::new(std::collections::HashMap::new()),
            deferred_module_waits: RefCell::new(std::collections::HashMap::new()),
            deferred_module_thens: RefCell::new(std::collections::HashMap::new()),
            module_eval_stack: RefCell::new(Vec::new()),
            module_staging: RefCell::new(None),
            entered_realm: Cell::new(None),
            disposable_stacks: RefCell::new(IdMap::default()),
            disposable_async_drivers: RefCell::new(std::collections::HashMap::new()),
            disposable_async_caps: RefCell::new(std::collections::HashMap::new()),
            async_body_disposal: RefCell::new(std::collections::HashMap::new()),
            array_from_async: RefCell::new(IdMap::default()),
            wait_async: RefCell::new(std::collections::HashMap::new()),
            array_iter_data: RefCell::new(std::collections::HashMap::new()),
            buffer_data: RefCell::new(IdMap::default()),
            dataview_data: RefCell::new(IdMap::default()),
            symbol_data: RefCell::new(IdMap::default()),
            bigint_data: RefCell::new(IdMap::default()),
            regexp_data: RefCell::new(IdMap::default()),
            raw_json_data: RefCell::new(IdMap::default()),
        }
    }

    /// GC-2: the closure regions of every queued job. The opaque closures hold
    /// captured `Value`s the conservative stack scan cannot see, so the caller
    /// scans them. `false` means a queue was borrowed mid-collection: the
    /// caller aborts the sweep instead of tracing an incomplete root set.
    fn collect_job_regions(&self, regions: &mut Vec<(*const u8, usize)>) -> bool {
        let Ok(promise_jobs) = self.promise_jobs.try_borrow() else {
            return false;
        };
        let Ok(generic_jobs) = self.generic_jobs.try_borrow() else {
            return false;
        };
        let Ok(timeout_jobs) = self.timeout_jobs.try_borrow() else {
            return false;
        };
        let Ok(queues) = self.microtask_queues.try_borrow() else {
            return false;
        };
        for job in promise_jobs.iter().chain(generic_jobs.iter()) {
            regions.push(job.closure_region());
        }
        // A host that owns the promise queue holds the same opaque closures; the
        // engine keeps their slots traced so a job the host holds across a
        // collection is not swept.
        let Ok(host_jobs) = self.host_jobs.try_borrow() else {
            return false;
        };
        for job in host_jobs.iter().flatten() {
            regions.push(job.closure_region());
        }
        for (_, job) in timeout_jobs.iter() {
            regions.push(job.closure_region());
        }
        // GC-4: the pending FinalizationRegistry cleanup jobs (captured held
        // values and callbacks) ride alongside the queued jobs.
        let Ok(cleanup) = self.pending_cleanup_jobs.try_borrow() else {
            return false;
        };
        for job in cleanup.iter() {
            regions.push(job.closure_region());
        }
        // A host's own queue holds the same opaque closures, and its jobs are
        // as invisible to the stack scan as the default queue's — a handler
        // queued here and waited on across an eval was swept without this, and
        // the job then failed with "Function body is not registered".
        for queue in queues.iter().flatten() {
            for job in &queue.jobs {
                regions.push(job.closure_region());
            }
        }
        true
    }
}

impl Trace for AgentRoots {
    fn trace(&self, visit: &mut dyn FnMut(GcAny)) {
        self.execution_context_stack.trace(visit);
        self.promise_jobs.trace(visit);
        self.pending_dynamic_imports.trace(visit);
        self.host_jobs.trace(visit);
        if let Ok(queues) = self.microtask_queues.try_borrow() {
            for queue in queues.iter().flatten() {
                queue.jobs.trace(visit);
            }
        } else {
            crux::heap::note_aborted_trace();
        }
        self.generic_jobs.trace(visit);
        if let Ok(jobs) = self.timeout_jobs.try_borrow() {
            for (_, job) in jobs.iter() {
                job.trace(visit);
            }
        } else {
            crux::heap::note_aborted_trace();
        }
        self.kept_alive.trace(visit);
        self.promise_compound.trace(visit);
        self.promise_finally.trace(visit);
        self.async_resume.trace(visit);
        self.await_states.trace(visit);
        self.generators.trace(visit);
        self.async_generators.trace(visit);
        if let Ok(pool) = self.vm_pool.try_borrow() {
            for vm in pool.iter() {
                vm.trace(visit);
            }
        } else {
            crux::heap::note_aborted_trace();
        }
        // Every closure record from one declaration site and the per-site
        // body cache share one `Rc<CompiledBody>`; tracing a shared body once
        // per root walk emits the same edge set as tracing it per reference
        // (root multiplicity is irrelevant to marking). Mutable body edges
        // (`scope`'s lazy names table, feedback, spec) are still emitted on
        // that call.
        let mut seen_bodies = crate::ir::TracedBodies::default();
        if let Ok(bodies) = self.compiled_bodies.try_borrow() {
            for entry in bodies.values() {
                crate::ir::trace_body_once(&entry.compiled, &mut seen_bodies, visit);
            }
        } else {
            crux::heap::note_aborted_trace();
        }
        if let Ok(bodies) = self.script_bodies.try_borrow() {
            for (key, body) in bodies.iter() {
                // The key's first slot is the source identity, which holds no
                // edge; the text after it does.
                key.1.trace(visit);
                crate::ir::trace_body_once(body, &mut seen_bodies, visit);
            }
        } else {
            crux::heap::note_aborted_trace();
        }
        if let Ok(paused) = self.paused.try_borrow() {
            if let Some(run) = paused.as_ref() {
                run.trace(visit);
            }
        } else {
            crux::heap::note_aborted_trace();
        }
        self.realms.trace(visit);
        self.function_realms.trace(visit);
        self.shadow_realms.trace(visit);
        self.shadow_wrapped.trace(visit);
        self.shadow_handlers.trace(visit);
        if let Ok(functions) = self.ecma_functions.try_borrow() {
            functions.trace_with_body_dedup(visit, &mut seen_bodies);
        } else {
            crux::heap::note_aborted_trace();
        }
        self.dataview_data.trace(visit);
        for cell in self.array_element_value_cells.iter() {
            if let Some(cell) = cell.get() {
                cell.trace(visit);
            }
        }
        for cell in self.for_of_fast_cells.iter() {
            if let Some(cell) = cell.get() {
                cell.trace(visit);
            }
        }
        for cell in self.species_fast_cells.iter() {
            if let Some(cell) = cell.get() {
                cell.trace(visit);
            }
        }
        for cell in self.spread_cells.iter() {
            if let Some(cell) = cell.get() {
                cell.trace(visit);
            }
        }
        for cell in self.for_in_cells.borrow().iter().flatten() {
            cell.trace(visit);
        }
        for cell in self.for_in_shape_cells.borrow().iter().flatten() {
            cell.trace(visit);
        }
        for cell in self.own_keys_shape_cells.borrow().iter().flatten() {
            cell.trace(visit);
        }
        for cell in self.enum_key_shape_cells.borrow().iter().flatten() {
            cell.trace(visit);
        }
        for value in self.type_strings.borrow().iter().flatten() {
            value.trace(visit);
        }
        if let Some(value) = self.empty_string.get() {
            value.trace(visit);
        }
        for cell in self.atom_string_cells.iter() {
            if let Some((_, value)) = cell.get() {
                value.trace(visit);
            }
        }
        for cell in self.literal_string_cells.iter() {
            if let Some((_, _, value)) = cell.borrow().as_ref() {
                value.trace(visit);
            }
        }
        for cell in self.global_leaf_cells.borrow().iter().flatten() {
            cell.trace(visit);
        }
        for cell in self.slot_leaf_cells.borrow().iter().flatten() {
            cell.trace(visit);
        }
        for cell in self.not_leaf_cells.iter() {
            if let Some(cell) = cell.get() {
                cell.trace(visit);
            }
        }
        for (_, entry) in self.leaf_cache.borrow().iter().flatten() {
            if let Some(entry) = entry {
                entry.trace(visit);
            }
        }
        for (_, entry) in self.same_stack_cache.borrow().iter().flatten() {
            entry.trace(visit);
        }
        for cell in self.enum_key_cells.borrow().iter().flatten() {
            cell.trace(visit);
        }
        for cell in self.enum_key_shape_cells.borrow().iter().flatten() {
            cell.trace(visit);
        }
        // The IC value caches hold Values; the index-only caches re-resolve
        // from the (traced) objects and need no tracing.
        for cell in self.member_value_cells.iter() {
            cell.get().trace(visit);
        }
        for cell in self.computed_read_cells.iter() {
            cell.get().trace(visit);
        }
        for cell in self.global_value_cells.iter() {
            cell.get().trace(visit);
        }
        #[cfg(feature = "wasm")]
        {
            self.wasm_streaming_handlers.borrow().trace(visit);
            for value in self.wasm_instance_exports.borrow().values() {
                value.trace(visit);
            }
            for value in self.wasm_func_objects.borrow().values() {
                value.trace(visit);
            }
            for value in self.wasm_memory_objects.borrow().values() {
                value.trace(visit);
            }
            for value in self.wasm_memory_buffers.borrow().values() {
                value.trace(visit);
            }
            for value in self.wasm_table_objects.borrow().values() {
                value.trace(visit);
            }
            for value in self.wasm_global_objects.borrow().values() {
                value.trace(visit);
            }
            for (value, _) in self.wasm_host_functions.borrow().values() {
                value.trace(visit);
            }
            for value in self.wasm_tag_objects.borrow().values() {
                value.trace(visit);
            }
            for value in self.wasm_js_exceptions.borrow().values() {
                value.trace(visit);
            }
            for value in self.wasm_extern_values.borrow().values() {
                value.trace(visit);
            }
        }
        // B5.4: the cached constructor boilerplate maps keep the shapes alive.
        for cell in self.construct_maps.iter() {
            if let Some(cell) = cell.get() {
                cell.trace(visit);
            }
        }
        // Cut 73: the cached ordinary-function boilerplate shape.
        self.function_boilerplate_map.get().trace(visit);
        if let Some(realm) = self.iter_result_realm.get() {
            realm.trace(visit);
        }
        if let Some(map) = self.iter_result_map.get() {
            map.trace(visit);
        }
        if let Some(map) = self.iter_result_empty.get() {
            map.trace(visit);
        }
        if let Some(methods) = self.generator_methods.get() {
            methods.trace(visit);
        }
        self.intl_number_format_data.trace(visit);
        self.intl_plural_rules_data.trace(visit);
        self.intl_date_time_format_data.trace(visit);
        self.intl_collator_data.trace(visit);
        self.intl_segments_data.trace(visit);
        self.intl_segment_iterator_data.trace(visit);
        self.temporal_data.trace(visit);
        self.temporal_calendars.trace(visit);
        for (value, text, _, _, _) in self.regexp_string_iter_data.borrow().values() {
            value.trace(visit);
            text.trace(visit);
        }
        for (text, _) in self.string_iter_data.borrow().values() {
            text.trace(visit);
        }
        self.global_symbol_registry.trace(visit);
        self.async_from_sync_continuations.trace(visit);
        self.error_stack.trace(visit);
        self.current_task_promise.trace(visit);
        // GC-4: WeakRef targets are held weakly — the table is deliberately
        // *not* traced, so a target dies unless reachable elsewhere (deref
        // then returns `undefined`; the compaction clears the entry). The
        // KeepDuringJob set (deref results of the current job) is traced.
        if let Ok(kept) = self.kept_during_job.try_borrow() {
            kept.trace(visit);
        } else {
            crux::heap::note_aborted_trace();
            return;
        }
        // GC-4: FinalizationRegistry — the cleanup callback is a strong
        // edge; each cell's held value is an ephemeron on its target (it
        // lives while the target does and is captured into a cleanup job
        // when the target dies); the unregister token is held weakly. The
        // compaction drops dead-target cells and clears dead tokens.
        if let Ok(registries) = self.finalization_registries.try_borrow() {
            for data in registries.values() {
                let Ok(data) = data.try_borrow() else {
                    crux::heap::note_aborted_trace();
                    return;
                };
                data.callback.trace(visit);
                for cell in &data.cells {
                    let Some(target) = value_box_addr(&cell.target) else {
                        continue;
                    };
                    let held = value_box_addr(&cell.held_value).unwrap_or(target);
                    crux::heap::note_ephemeron(target, held);
                }
            }
        } else {
            crux::heap::note_aborted_trace();
            return;
        }
        // `host_modules` is keyed by JsString: keys are heap edges too, so
        // trace the whole cell manually (the generic HashMap trace visits
        // values only).
        let Ok(host_modules) = self.host_modules.try_borrow() else {
            crux::heap::note_aborted_trace();
            return;
        };
        for (key, value) in host_modules.iter() {
            key.trace(visit);
            value.trace(visit);
        }
        let Ok(host_module_sources) = self.host_module_sources.try_borrow() else {
            crux::heap::note_aborted_trace();
            return;
        };
        for source in host_module_sources.values() {
            source.trace(visit);
        }
        self.module_namespaces.trace(visit);
        self.deferred_namespaces.trace(visit);
        self.module_sources.trace(visit);
        self.import_namespace_resolvers.trace(visit);
        self.deferred_module_waits.trace(visit);
        self.deferred_module_thens.trace(visit);
        self.module_eval_stack.trace(visit);
        let Ok(staging) = self.module_staging.try_borrow() else {
            crux::heap::note_aborted_trace();
            return;
        };
        if let Some(staging) = staging.as_ref() {
            staging.trace(visit);
        }
        self.entered_realm.trace(visit);
        self.async_from_sync.trace(visit);
        self.async_generator_awaits.trace(visit);
        self.iterator_helpers.trace(visit);
        self.wrapped_iterators.trace(visit);
        self.async_iterator_helpers.trace(visit);
        self.async_iterator_awaits.trace(visit);
        self.async_iterator_eager.trace(visit);
        self.async_iterator_pending.trace(visit);
        self.disposable_stacks.trace(visit);
        self.disposable_async_drivers.trace(visit);
        self.disposable_async_caps.trace(visit);
        self.async_body_disposal.trace(visit);
        for (state, _) in self.array_from_async.borrow().values() {
            state.trace(visit);
        }
        for (value, _, _) in self.wait_async.borrow().values() {
            value.trace(visit);
        }
        if let Ok(map) = self.array_iter_data.try_borrow() {
            for (value, _, _, _) in map.values() {
                value.trace(visit);
            }
        }
        // Visited because a buffer's [[ArrayBufferDetachKey]] is a GC value;
        // the state held only scalars and a refcounted block until that field
        // existed, which is why this line is newer than the table.
        self.buffer_data.trace(visit);
        self.symbol_data.trace(visit);
        self.bigint_data.trace(visit);
        self.regexp_data.trace(visit);
        self.raw_json_data.trace(visit);
        self.map_data.trace(visit);
        self.set_data.trace(visit);
        // GC-3: WeakMap/WeakSet entries are ephemerons — the key (and thus
        // the entry) lives only while it is reachable from other roots, and
        // the value lives only while its key does. Register the edges for
        // the collector's fixpoint instead of tracing them strongly; the
        // post-collection compaction drops entries whose key was swept.
        if let Ok(table) = self.weak_map_data.try_borrow() {
            for cell in table.values() {
                let Ok(data) = cell.try_borrow() else {
                    crux::heap::note_aborted_trace();
                    return;
                };
                for entry in data.entries.iter().flatten() {
                    let Some(key) = value_box_addr(&entry.0) else {
                        continue;
                    };
                    let value = value_box_addr(&entry.1).unwrap_or(key);
                    crux::heap::note_ephemeron(key, value);
                }
            }
        } else {
            crux::heap::note_aborted_trace();
            return;
        }
        if let Ok(table) = self.weak_set_data.try_borrow() {
            for cell in table.values() {
                let Ok(data) = cell.try_borrow() else {
                    crux::heap::note_aborted_trace();
                    return;
                };
                for element in data.entries.iter().flatten() {
                    if let Some(element) = value_box_addr(element) {
                        crux::heap::note_ephemeron(element, element);
                    }
                }
            }
        } else {
            crux::heap::note_aborted_trace();
            return;
        }
        // The iterator records are plain tuples (no `Trace` impl), so their
        // one heap value is visited by hand.
        if let Ok(table) = self.map_iter_data.try_borrow() {
            for record in table.values() {
                let Ok(record) = record.try_borrow() else {
                    crux::heap::note_aborted_trace();
                    return;
                };
                record.0.trace(visit);
            }
        } else {
            crux::heap::note_aborted_trace();
            return;
        }
        let Ok(table) = self.set_iter_data.try_borrow() else {
            crux::heap::note_aborted_trace();
            return;
        };
        for record in table.values() {
            let Ok(record) = record.try_borrow() else {
                crux::heap::note_aborted_trace();
                return;
            };
            record.0.trace(visit);
        }
    }
}

/// The agent's wasm engine store, still reachable from a synchronous host call.
///
/// Compiled wasm calls an imported JS closure without suspending the engine
/// (the `HostCall` driver): while it runs, the engine holds the store through
/// a raw pointer inside its native frame, and the JS can reenter the
/// `WebAssembly` JS-API (`memory.grow`, `memory.buffer`, a `WebAssembly.Global`
/// read...). A plain `RefCell` would panic on that second borrow, so the
/// store is *leased* here: [`WasmStore::with_execution`] records the store's
/// address for the duration of an engine run, and a borrow made from inside
/// it hands out the leased store instead.
#[cfg(feature = "wasm")]
pub struct WasmStore {
    store: RefCell<wasm::Store>,
    /// Address of the store while an engine run is executing on the current
    /// call stack ([`WasmStore::with_execution`]); null otherwise.
    executing: Cell<*mut wasm::Store>,
}

/// A read guard for [`WasmStore`]: either the `RefCell` borrow or the store
/// leased to a native engine run.
#[cfg(feature = "wasm")]
pub enum WasmStoreRef<'a> {
    Guard(Ref<'a, wasm::Store>),
    Leased(&'a wasm::Store),
}

#[cfg(feature = "wasm")]
impl std::ops::Deref for WasmStoreRef<'_> {
    type Target = wasm::Store;

    fn deref(&self) -> &wasm::Store {
        match self {
            WasmStoreRef::Guard(guard) => guard,
            WasmStoreRef::Leased(store) => store,
        }
    }
}

/// A write guard for [`WasmStore`]: either the `RefCell` borrow or the store
/// leased to a native engine run.
#[cfg(feature = "wasm")]
pub enum WasmStoreRefMut<'a> {
    Guard(RefMut<'a, wasm::Store>),
    Leased(&'a mut wasm::Store),
}

#[cfg(feature = "wasm")]
impl std::ops::Deref for WasmStoreRefMut<'_> {
    type Target = wasm::Store;

    fn deref(&self) -> &wasm::Store {
        match self {
            WasmStoreRefMut::Guard(guard) => guard,
            WasmStoreRefMut::Leased(store) => store,
        }
    }
}

#[cfg(feature = "wasm")]
impl std::ops::DerefMut for WasmStoreRefMut<'_> {
    fn deref_mut(&mut self) -> &mut wasm::Store {
        match self {
            WasmStoreRefMut::Guard(guard) => guard,
            WasmStoreRefMut::Leased(store) => store,
        }
    }
}

#[cfg(feature = "wasm")]
impl WasmStore {
    pub fn new(store: wasm::Store) -> Self {
        Self {
            store: RefCell::new(store),
            executing: Cell::new(std::ptr::null_mut()),
        }
    }

    /// The store's address while the engine leases it on this call stack, if
    /// a run is executing right now.
    fn leased_ptr(&self) -> Option<*mut wasm::Store> {
        let ptr = self.executing.get();
        if ptr.is_null() { None } else { Some(ptr) }
    }

    /// Borrow the store for reading; a reentrant borrow from inside a leased
    /// run receives the leased store.
    pub fn borrow(&self) -> WasmStoreRef<'_> {
        match self.store.try_borrow() {
            Ok(guard) => WasmStoreRef::Guard(guard),
            Err(_) => match self.leased_ptr() {
                // SAFETY: `ptr` is the store's own address, recorded by
                // `with_execution` for the whole dynamic extent of the run
                // (the store is a field of the agent, which does not move
                // while a run holds it). The engine keeps no live reference to
                // the store across a host call — it re-derives one from its
                // raw pointer afterwards — so handing the same storage to a
                // reentrant JS-API call aliases nothing.
                Some(ptr) => WasmStoreRef::Leased(unsafe { &*ptr }),
                // No run leases the store: report the ordinary borrow failure.
                None => WasmStoreRef::Guard(self.store.borrow()),
            },
        }
    }

    /// Borrow the store for writing; a reentrant borrow from inside a leased
    /// run receives the leased store.
    pub fn borrow_mut(&self) -> WasmStoreRefMut<'_> {
        match self.store.try_borrow_mut() {
            Ok(guard) => WasmStoreRefMut::Guard(guard),
            Err(_) => match self.leased_ptr() {
                // SAFETY: as in `borrow`; the engine holds no live reference
                // across a host call, and the engine-side call that resumes
                // after the host call re-derives its reference from its raw
                // pointer.
                Some(ptr) => WasmStoreRefMut::Leased(unsafe { &mut *ptr }),
                // No run leases the store: report the ordinary borrow failure.
                None => WasmStoreRefMut::Guard(self.store.borrow_mut()),
            },
        }
    }

    /// Run `f` with the engine holding the store, recording the store's
    /// address for the duration so a JS host function that reenters the
    /// `WebAssembly` JS-API reaches the same store instead of panicking on the
    /// borrow. Nested runs (a host call back into a wasm export) land on the
    /// same address.
    pub fn with_execution<R>(&self, f: impl FnOnce(&mut wasm::Store) -> R) -> R {
        let mut guard = self.borrow_mut();
        let ptr: *mut wasm::Store = match &mut guard {
            WasmStoreRefMut::Guard(guard) => &mut **guard as *mut wasm::Store,
            WasmStoreRefMut::Leased(store) => *store as *mut wasm::Store,
        };
        let previous = self.executing.replace(ptr);
        let store: &mut wasm::Store = &mut guard;
        let result = f(store);
        self.executing.set(previous);
        result
    }
}

pub struct Agent {
    /// The collector-visible root containers; see [`AgentRoots`].
    pub(crate) roots: Rc<AgentRoots>,
    /// A termination request (v8::Isolate::TerminateExecution). The request has
    /// to reach a running isolate from another thread while the isolate itself
    /// cannot leave its own, so it is an atomic rather than agent state. It is
    /// read at the points the engine already stops at — a loop's back edge, the
    /// compiled loop's probe, and a call.
    termination: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// The host's current async-context id (AsyncLocalStorage/async_hooks).
    /// Jobs capture this at enqueue and restore it while they run.
    async_context: usize,
    /// A host's heap size limit (`v8::CreateParams::heap_limits`'s maximum), in
    /// bytes, measured against the arena's live-box footprint. `None` — no
    /// limit — is this engine's default, and what V8's own default maximum of 0
    /// spells.
    heap_limit: Option<usize>,
    /// `--max-old-space`: a hard ceiling on [`crux::heap::Heap::heap_bytes`]
    /// (arena plus out-of-line payload). Unlike the host's near-limit callback,
    /// no host answers a larger limit here: a major that still leaves the heap
    /// above it terminates the run at the next check point.
    max_old_space: Option<usize>,
    /// The limit the host first asked for, which the callback is handed as
    /// V8's `initial_heap_limit`.
    initial_heap_limit: usize,
    /// The host's near-heap-limit callback, which answers the limit to continue
    /// with. At most one, because V8 keeps one: a host that registers a second
    /// removes the first, which is why only the last one can ever run.
    near_heap_limit: Option<NearHeapLimitCallback>,
    /// The IC caches shared by every Vm run in this agent (the global-var
    /// cells and the P3 member/element cells). They lived on the Vm before,
    /// so every function call and script evaluation started cold and
    /// re-zeroed ~900 bytes of cache; they are re-validated on every access
    /// (against the current realm's global object and each object's property
    /// vector), so sharing them across Vms — and across realms — is exact
    /// and warms a nested call to its caller's shapes.
    pub(crate) global_cells: [Option<(crux::AtomId, usize)>; crate::ir::GLOBAL_CELLS],
    pub(crate) member_cells: [Option<(u64, crux::AtomId, usize)>; crate::ir::MEMBER_CELLS],
    /// The write-side value cache (L1a warm-store fast path): (id, name,
    /// generation, slot) — "at this generation, `name` is an own writable
    /// data property of `id` at property-vector `slot`". A store whose (id,
    /// name, generation) match skips the full [[Set]] re-derivation and
    /// writes the recorded slot in place (the own writable data property
    /// shadows the whole chain — spec 7.3.3 — and every own-property
    /// mutation bumps the generation, so a match pins the slot's content).
    /// Index-only — no trace edges. Boxed per the Cut 27 lesson.
    pub(crate) member_write_cells:
        Box<[Option<crate::ir::MemberWriteCell>; crate::ir::MEMBER_WRITE_CELLS]>,
    /// The L2 shape-keyed store cells: (map id, name) -> slot/field for any
    /// ordinary object whose CURRENT map is `map_id` (see
    /// [`crate::ir::MemberMapWriteCell`]). Probed when the (id, name) cell
    /// misses — a store loop whose object working set exceeds
    /// `MEMBER_WRITE_CELLS` thrashes the identity table but shares one map,
    /// so the shape-keyed hit stays O(1). Index-only — no trace edges.
    pub(crate) member_write_map_cells:
        Box<[Option<crate::ir::MemberMapWriteCell>; crate::ir::MEMBER_MAP_WRITE_CELLS]>,
    /// The prototype-chain read cache (2026-09-01): (receiver id, name,
    /// receiver generation, the found property's vector slot, the walked
    /// links' (id, generation)) — a hit re-reads the found property LIVE
    /// (the chain cell caches the resolution, never the value), so a value
    /// write to the found link's own property is always observed. All-
    /// scalar — no trace edges. Boxed per the Cut 27 lesson.
    pub(crate) member_chain_cells: Box<[crate::ir::MemberChainCell; crate::ir::MEMBER_CELLS]>,
    /// The shape-keyed prototype-chain read cache (Cut 75): like
    /// `member_chain_cells` but keyed by the RECEIVER'S MAP id instead of
    /// its object id, so a per-iteration-fresh object (every `new`, every
    /// fresh-literal method read) shares one cell with every other object on
    /// the same map — the identity cell can never hit a fresh receiver, and
    /// each read otherwise pays a full spec [[Get]] (~500ns, measured
    /// 2026-09-08). The hit re-validates that the CURRENT receiver's map is
    /// still the recorded one AND that it does not own `name`
    /// (has_own_property_atom — authoritative for both the deferred
    /// map-field state and the materialized vector state), then walks the
    /// recorded links' (id, generation) exactly like the identity cell. `id`
    /// holds the map id; the hit ignores `generation`. All-scalar — no
    /// trace edges.
    pub(crate) member_chain_map_cells:
        Box<[crate::ir::MemberChainCell; crate::ir::MEMBER_MAP_CELLS]>,
    /// The array-length cache (Cut 35 slice 13): (id, generation, length) —
    /// a hit skips the borrow and number conversion the for-of fast path
    /// pays every step. Boxed per the Cut 27 lesson.
    pub(crate) array_length_cells:
        Box<[Option<crate::ir::ArrayLengthCell>; crate::ir::MEMBER_CELLS]>,
    /// The proto-keyed read-cell fallback (Cut 23): `(prototype id, name) →
    /// slot` — fresh objects (a constructor's new `this`) share the
    /// prototype's shape, so the slot cached for the prototype is validated
    /// against each object's own property vector on access (a divergent
    /// layout misses and re-resolves). Self-validating like `member_cells`.
    pub(crate) member_proto_cells: [Option<(u64, crux::AtomId, usize)>; crate::ir::MEMBER_CELLS],
    /// Part B, B5.2: map-keyed read-cell cache `(map_id, name) → slot` —
    /// the fast path for fresh objects whose map describes the property.
    /// Non-`Option` with an impossible-id `MemberMapCell::empty()` (map ids
    /// start at 1) so the compiled `GetMemberName` probe reads the
    /// `#[repr(C)]` cells directly at fixed offsets. Boxed per the Cut 27
    /// lesson (the 4096-slot table would otherwise bloat the Agent struct).
    pub(crate) member_map_cells: Box<[crate::ir::MemberMapCell; crate::ir::MEMBER_MAP_CELLS]>,
    pub(crate) array_element_cells:
        [Option<(u64, u64, crux::AtomId, usize)>; crate::ir::MEMBER_CELLS],
    /// The write-side chain cache (Cut 22): "the chain from this prototype
    /// holds no accessor/non-writable for this key" — the key's own
    /// property is absent on the receiver, so the store defines on it
    /// directly. Re-validated against the chain links' generations.
    pub(crate) member_store_cells: [Option<crate::ir::MemberStoreCell>; crate::ir::MEMBER_CELLS],
    /// The per-array for-of fast verdict (Cut 27): (array id, array
    /// generation, prototype id) — "this array iterates by index" (plain
    /// Array, no own @@iterator, prototype is the stock %Array.prototype%
    /// whose iterator infrastructure the Cut 24 verdict certified). The
    /// array generation catches an own @@iterator addition and proto
    /// changes (Cut 22's mechanism bumps it); the prototype's own mutations
    /// are re-validated per access through `for_of_fast_probe`. A hit skips
    /// the own-property scan, the intrinsics lookups, and the proto walk
    /// the bench's 100k begins ran each time. Boxed so the 16-entry table
    /// does not bloat the Agent struct's hot-field cache footprint (an
    /// inline copy regressed the leaf-call path by ~10ns/call).
    pub(crate) for_of_array_cells: Box<[Option<(u64, u32, u64)>; crate::ir::MEMBER_CELLS]>,
    /// The per-array species fast verdict: (array id, array generation,
    /// prototype id) — "this array is a plain stock Array whose chain
    /// `constructor` resolves to its realm's %Array%". The array generation
    /// catches an own `constructor` addition and proto changes (Cut 22's
    /// mechanism bumps it); the shared verdict is re-validated per access
    /// through the species probe. A hit skips the own-property scan and the
    /// proto walk on every result-building call. Boxed so the 16-entry table
    /// does not bloat the Agent struct's hot-field cache footprint.
    pub(crate) species_array_cells: Box<[Option<(u64, u32, u64)>; crate::ir::MEMBER_CELLS]>,
    /// G15: the per-callee leaf-call record table the compiled call sites and
    /// the slow-path helpers address (`JitCallContext::leaf_records`). It lives
    /// on the agent rather than in the per-run JIT context so a run does not
    /// memset it — the table is large enough to give a megamorphic site one
    /// record per callee. Records carry `leaf_gen` (a code generation) so a run
    /// that may have evicted compiled code re-probes instead of using a freed
    /// entry; a sweeping collection clears the table (a recycled box address
    /// could otherwise match a record's identity).
    pub(crate) leaf_records: Box<[crate::jit::LeafCallRecord; crate::jit::LEAF_CALL_RECORDS]>,
    /// The per-site monomorphic named-read records (the `SLAG_PROP_IC` L0
    /// cache): one `(map id, name, slot)` record per compiled `Op::MemberRead`
    /// site, indexed by the site's baked index. Read and written by compiled
    /// code through [`JitCallContext::member_read_records`], so it is a plain
    /// heap array like `leaf_records`. All-zero (`map_id == 0`) is cold.
    pub(crate) member_read_records:
        Box<[crate::ir::MemberReadRecord; crate::ir::MEMBER_READ_RECORDS]>,
    /// The per-site named-store records (the `SLAG_PROP_IC` write half): one
    /// `(map id, slot)` record per compiled named store, indexed by the site's
    /// baked index. Plain heap array like `member_read_records`. All-zero
    /// (`map_id == 0`) is cold.
    pub(crate) member_store_records:
        Box<[crate::ir::MemberStoreRecord; crate::ir::MEMBER_STORE_RECORDS]>,
    /// G15: the code generation the agent's leaf-call records carry. Bumped at
    /// the start of every top-level JIT run (whose lookup may have evicted
    /// compiled code), so records left by an earlier run never match.
    pub(crate) leaf_gen: u32,
    /// S3-A: the compiled body each leaf record's certified verdict was
    /// derived from, keyed by the record slot. The call lane reads it to skip
    /// the per-call `ecma_functions` lookup; an entry is only served when its
    /// `callee_id`/`body_site` still name the live callee, so a collision or a
    /// recycled box is a miss, not a wrong body. Boxed per the Cut 27 lesson on
    /// the Agent's hot-field footprint.
    pub(crate) certified_bodies:
        Box<std::cell::RefCell<Vec<Option<crate::jit::CertifiedBodyEntry>>>>,
    /// The builtin-call verdict cache (Cut 81's handler cell, widened to the
    /// full direct-dispatch decision): function id → the handler to run, the
    /// crux-native "run its own closure" verdict, or neither. Filling it
    /// skips BOTH the thread-local `BUILTIN_HANDLERS` get and the agent's
    /// `builtin_dispatch_cache` HashMap get on a warm builtin call — the two
    /// SipHash lookups that dominated the JIT's `Math.abs` row. Boxed per the
    /// Cut 27 lesson.
    pub(crate) builtin_call_cells:
        Box<[Option<(u64, crate::function::BuiltinCall)>; crate::ir::BUILTIN_HANDLER_CELLS]>,
    /// The installed-builtin CONSTRUCT handler cache (the construct-side
    /// mirror of the handler verdict `builtin_call_cells` carries): function
    /// id → the registered agent-dependent constructor, so a warm `new` skips
    /// the thread-local `CONSTRUCT_HANDLERS` RefCell<HashMap> get. Boxed per
    /// the Cut 27 lesson.
    pub(crate) builtin_ctor_cells:
        Box<[Option<(u64, crate::function::BuiltinCtor)>; crate::ir::BUILTIN_HANDLER_CELLS]>,
    /// The free-list of Vms for per-call reuse: `run_compiled_body`, the
    /// construct fast path, and the script/eval paths take one, run, and
    /// return it — a pooled Vm is never handed to a suspended
    /// generator/async state (those own their Vm). Boxed so taking and
    /// returning a Vm moves only the pointer: `Vm` is ~1.1KB, and the
    /// by-value pool copies dominated the non-leaf call path's profile
    /// (memcpy 37.6%, non-leaf calls -38% once boxed). `vec_box` would
    /// restore exactly that cost, so it is allowed on [`AgentRoots`].
    ///
    /// The pool itself lives in [`AgentRoots`]: its Vms' heap-buffered value
    /// stacks are roots.
    /// The installed JIT hook (the `jit` crate's `install`), consulted by
    /// the leaf-call path before interpreting a certified body. The Drop
    /// impl frees the installed cache.
    pub jit_hook: Option<crate::jit::JitHook>,
    /// The number of compiled JIT bodies currently executing on the native
    /// stack. The recursion guard for the JIT's private per-call frame
    /// buffers (`runtime::jit::MAX_JIT_DEPTH`), and the cache's in-flight
    /// signal: eviction is disabled while any frame runs.
    pub jit_depth: usize,
    /// How many typer-guard deopts this agent has taken. The process-global
    /// `jit::JIT_DEOPT_COUNT` is a gauge for the whole process, so a test that
    /// asserts on one of its own runs cannot read a delta of it — a parallel
    /// test's deopts land in the same counter. This one is the agent's own.
    pub(crate) deopt_count: std::cell::Cell<u64>,
    /// Whether a debug session is attached (`Isolate::SetDebugAttached`). While
    /// it is, the JIT refuses to compile and serves no cached entry: a stepping
    /// hook the interpreter consults is skipped by code compiled before the
    /// session, so a session turns compilation off rather than filtering after
    /// the fact. The read is one predictable load on the compile path, which is
    /// not hot, and nothing at all on an interpreted body's execution.
    pub debug_attached: std::cell::Cell<bool>,
    /// A host's pending `pause now` request (`Agent::request_pause`). The next
    /// debug point observes it, clears it and returns a paused outcome.
    pub pause_requested: std::cell::Cell<bool>,
    /// The session's breakpoints: a source identity and an offset into that
    /// text. `None` for the identity means "any script", which is what the
    /// facade's offset-only API has always meant.
    pub breakpoints: RefCell<Vec<(Option<u64>, u32)>>,
    /// How many `Vm` activations are on the native stack (`Vm::run_inner`
    /// increments it). Informational: parkability is decided per activation by
    /// [`Vm::pause_ok`], because a native frame between two activations (a
    /// builtin calling a callback) makes the inner one un-resumable however
    /// deep the stack is.
    pub vm_depth: std::cell::Cell<usize>,
    /// The engine's identity for the script that is running (see
    /// [`Agent::script_identity`]): the text a function declared right now
    /// belongs to. A direct eval clears it for its own run, because the eval's
    /// text is its own and its spans index that text.
    pub current_script: std::cell::Cell<Option<u64>>,
    /// The reason and position of the stop that is parking activations right
    /// now. Set by the debug point, taken by the innermost level's park.
    pause_info: Cell<Option<crate::ir::PauseInfo>>,
    /// Set while a stop's marker is unwinding: each layer that owns a `Vm` on
    /// the way out parks it and lets the marker continue, instead of routing it
    /// through a `catch`/`finally` as a thrown value.
    pause_in_flight: Cell<bool>,
    /// Declares the parkability of the activation about to start, for the
    /// starter that can park and resume it: `Some(true)` just before the run it
    /// names, taken by that run's owner. A `None` take means the activation is
    /// not parkable, which is the case for every run a starter did not declare
    /// (a generator's resumption, a module evaluation, a direct eval, the
    /// certified nested lane).
    pause_ticket: Cell<Option<bool>>,
    /// The step the host asked for the next resume, before it is armed: a resume
    /// is what knows the activation depth the step is relative to.
    pending_step: Cell<Option<crate::ir::StepMode>>,
    /// The armed step and the activation depth it was asked at. Cleared by the
    /// stop that consumes it or by the run that finishes without one.
    step: Cell<Option<(crate::ir::StepMode, usize)>>,
    /// How many parked activations are outside the one running now: 0 for a run
    /// that has not stopped, `i` while a resume is running its `i`-th level.
    level_depth: Cell<usize>,
    /// The heap this agent allocates in, when a host owns the arena (an
    /// isolate under the `v8` bridge). Null for a bare agent, whose heap is the
    /// thread's own.
    ///
    /// A collection is driven by the agent, not by the thread: it can run at a
    /// job boundary on a thread that has no isolate entered. Without this the
    /// collector would pick the thread's own arena and mark the agent's roots
    /// into it, which corrupts the arena that owns them.
    heap_state: std::cell::Cell<*const crux::heap::HeapState>,
    /// Host-defined operations (spec's host hooks); `None` uses the
    /// spec's default implementations.
    pub host_hooks: Option<Box<dyn HostHooks>>,
    /// [[LittleEndian]]: the host byte order used by GetValueFromBuffer.
    pub little_endian: bool,
    /// [[CanBlock]]: false for the main thread; Atomics.wait joins in
    /// Phase 17.
    pub can_block: bool,
    /// [[Signifier]]: globally unique per agent.
    pub signifier: u64,
    /// [[IsLockFree1/2/8]]: whether atomic ops of those sizes are lock-free.
    pub is_lock_free: [bool; 3],
    /// GC-2: a build-in-progress flag — native code accumulating
    /// handle-bearing values in local buffers (the class element build) sets
    /// it for the window; a `--gc-stress` collection that fires inside then
    /// aborts (retain everything), so the half-built buffers cannot be swept
    /// out from under the final record assignment.
    pub build_roots: std::cell::Cell<bool>,
    /// [[ModuleAsyncEvaluationCount]]: module linking (Phase 7).
    pub module_async_evaluation_count: u32,
    /// The two handlers `WebAssembly.compileStreaming` attaches to the source
    /// promise, keyed by function identity: a Rust-backed builtin carries no
    /// data of its own, so the stream it settles is found here. An entry is
    /// consumed when the handler runs, which is why the stream roots its own
    /// values (see `api::WasmStreaming`).
    /// The `disposeAsync` continuations, keyed by function identity: the
    /// driver id and whether the awaited disposal promise rejected.
    pub disposable_async_cont: std::collections::HashMap<u64, (u64, bool)>,
    /// The async-body disposal continuations, keyed by function identity:
    /// the driver id and whether the awaited disposal promise rejected.
    pub async_body_disposal_cont: std::collections::HashMap<u64, (u64, bool)>,
    /// Agent-dependent built-ins (`%eval%`-pattern functions that cannot run
    /// inside crux closures) dispatch by intrinsic identity in
    /// `function::call_inner`. The result of that linear chain is memoized
    /// per function id: `0` means no agent dispatch (a plain closure
    /// builtin), otherwise the index into the dispatch table.
    pub builtin_dispatch_cache: IdMap<u8>,
    /// DeferredModule `.then` continuations (import-defer): each waiter
    /// function id maps to (wait id, is-rejection); the wait state holds the
    /// remaining async-dependency countdown and the capability.
    pub deferred_module_waiter_fns: std::collections::HashMap<u64, (u64, bool)>,
    /// [[BooleanData]] of Boolean wrapper objects, keyed by object identity
    /// (spec 20.3.1: `new Boolean(v)` boxes the ToBoolean result).
    pub boolean_data: std::collections::HashMap<u64, bool>,
    /// [[NumberData]] of Number wrapper objects, keyed by object identity
    /// (spec 21.1.1: `new Number(v)` boxes the ToNumber result).
    pub number_data: std::collections::HashMap<u64, f64>,
    /// [[DateValue]] of Date instances, keyed by object identity (spec
    /// 21.4.3: ms since the epoch).
    pub date_data: IdMap<f64>,
    /// The [[InitializedLocale]] records of Intl.Locale instances, keyed by
    /// object identity (ECMA-402 §15: the canonical locale string).
    pub intl_locale_data: std::collections::HashMap<u64, crate::builtins::intl::IntlLocaleRecord>,
    /// The per-instance bound `format` functions: function id → the
    /// NumberFormat instance's object id (ECMA-402 §16.5.2 [[NumberFormat]]).
    pub intl_format_functions: std::collections::HashMap<u64, u64>,
    /// The [[InitializedRelativeTimeFormat]] records of
    /// Intl.RelativeTimeFormat instances, keyed by object identity
    /// (ECMA-402 §18: locale, style, numeric, numbering system).
    pub intl_rtf_data: std::collections::HashMap<
        u64,
        crate::builtins::intl::relative_time_format::RelativeTimeFormatRecord,
    >,
    /// The [[InitializedListFormat]] records of Intl.ListFormat instances,
    /// keyed by object identity (ECMA-402 §14: locale, type, style).
    pub intl_list_format_data:
        std::collections::HashMap<u64, crate::builtins::intl::list_format::ListFormatRecord>,
    /// The [[InitializedDisplayNames]] records of Intl.DisplayNames
    /// instances, keyed by object identity (ECMA-402 §12).
    pub intl_display_names_data:
        std::collections::HashMap<u64, crate::builtins::intl::display_names::DisplayNamesRecord>,
    /// The per-instance bound `format` functions: function id → the
    /// DateTimeFormat instance's object id (ECMA-402 §11.3.3).
    pub intl_dtf_format_functions: std::collections::HashMap<u64, u64>,
    /// The per-instance bound `compare` functions: function id → the
    /// Collator instance's object id (ECMA-402 §10.3.3).
    pub intl_collator_compare_functions: std::collections::HashMap<u64, u64>,
    /// The [[InitializedSegmenter]] records of Intl.Segmenter instances,
    /// keyed by object identity (ECMA-402 §19: locale, granularity).
    pub intl_segmenter_data:
        std::collections::HashMap<u64, crate::builtins::intl::segmenter::SegmenterRecord>,
    /// The [[InitializedDurationFormat]] records of Intl.DurationFormat
    /// instances, keyed by object identity (ECMA-402 §13: locale,
    /// numberingSystem, style, the per-unit options, fractionalDigits).
    pub intl_duration_format_data: std::collections::HashMap<
        u64,
        crate::builtins::intl::duration_format::DurationFormatRecord,
    >,
    /// Compiled regexp programs, keyed by source then flags. A `RegExp`
    /// literal creates a fresh object on every evaluation (spec 13.2.8), but
    /// its program is immutable and identical each time, so the compiled form
    /// is shared (see `compile_regexp`).
    pub(crate) compiled_regexps:
        std::collections::HashMap<Vec<u16>, Vec<(regexp::Flags, std::rc::Rc<regexp::Regex>)>>,
    /// UTF-16 units across the distinct source keys in `compiled_regexps`
    /// (one count per key, not per flags variant), bounded by
    /// `MAX_CACHED_PATTERN_UNITS`.
    pub(crate) compiled_regexp_units: usize,
    /// [[ErrorData]] markers of Error instances, keyed by object identity
    /// (spec 20.5.4: `Error.isError` and the `[object Error]` tag need it).
    pub error_data: std::collections::HashSet<u64>,
    /// The compiled module of `WebAssembly.Module` instances, keyed by object
    /// identity (JS-API spec: the [[Module]] internal slot; Wave 2 of Cut 10).
    #[cfg(feature = "wasm")]
    pub wasm_modules: std::collections::HashMap<u64, wasm::Module>,
    /// The shared wasm engine store every `WebAssembly.Instance` in this
    /// agent instantiates into (so imports alias cells across instances).
    #[cfg(feature = "wasm")]
    pub wasm_store: WasmStore,
    /// Exported-function wrappers: function id -> engine (instance, index).
    #[cfg(feature = "wasm")]
    pub wasm_exports: std::collections::HashMap<u64, (usize, usize)>,
    /// The memory-cell registry of `WebAssembly.Memory` wrapper objects:
    /// wrapper object id -> engine store cell (Cut 10 wave 3b).
    #[cfg(feature = "wasm")]
    pub wasm_memories: std::collections::HashMap<u64, usize>,
    /// The table-cell registry of `WebAssembly.Table` wrapper objects: wrapper
    /// object id -> engine store cell (Cut 10 wave 3b).
    #[cfg(feature = "wasm")]
    pub wasm_tables: std::collections::HashMap<u64, usize>,
    /// The global-cell registry of `WebAssembly.Global` wrapper objects:
    /// wrapper object id -> engine store cell (Cut 10 wave 3b).
    #[cfg(feature = "wasm")]
    pub wasm_globals: std::collections::HashMap<u64, usize>,
    /// The next external-host token (monotonic within the agent).
    #[cfg(feature = "wasm")]
    pub wasm_host_seq: u64,
    /// The tag-cell registry of `WebAssembly.Tag` wrapper objects: wrapper
    /// object id -> engine store cell (Cut 10 wave 4).
    #[cfg(feature = "wasm")]
    pub wasm_tags: std::collections::HashMap<u64, usize>,
    /// The engine tag cell behind `WebAssembly.JSTag` (the tag arbitrary JS
    /// exception values enter wasm with), once materialized: JS throws wrap
    /// in it, a wasm `catch` for it intercepts them, and an escape unwraps
    /// the payload back to the JS value (Cut 10 wave 4).
    #[cfg(feature = "wasm")]
    pub wasm_js_tag_cell: Option<usize>,
    /// The payload of `WebAssembly.Exception` objects, keyed by object id:
    /// the exception's tag cell and its arguments as engine values (Cut 10
    /// wave 4).
    #[cfg(feature = "wasm")]
    pub wasm_exceptions: std::collections::HashMap<u64, (usize, Vec<wasm::Value>)>,
    /// The next externref host token (monotonic within the agent).
    #[cfg(feature = "wasm")]
    pub wasm_extern_seq: u32,
    /// A machine-level failure from the synchronous wasm host-call driver (a
    /// conversion error with no thrown JS value): the invocation that started
    /// the run surfaces it unchanged instead of the engine's generic pending
    /// error.
    #[cfg(feature = "wasm")]
    pub wasm_host_failure: Option<JsError>,
    /// The nesting depth of class field initializers currently evaluating.
    /// A direct eval inside one applies the "Eval Inside Initializer" early
    /// errors (spec 19.2.1.1): `arguments` is a SyntaxError there.
    pub field_initializer_depth: usize,
    /// The realm count as a plain `Cell` (Cut 35 slice 25): the leaf-inline
    /// eligibility checks read `realms.len()` on every call, and the
    /// RefCell borrow was measurable there; `realms` is only ever pushed
    /// (via `initialize_host_defined_realm`) and never popped or cleared,
    /// so a count cell stays exact, and `Cell` permits the write through
    /// the `&Agent` like `RefCell` does.
    pub realm_count: std::cell::Cell<usize>,
    /// S3-A: the single realm's global [[Environment]], cached for the
    /// certified lane when a closure box elides the edge. `None` = not yet
    /// resolved. Only read while `realm_count == 1`, and `realm_count` only ever
    /// grows, so a second realm retires the cached value along with the lane
    /// that used it. The realm's own `global_env` field is what roots the box,
    /// so holding the handle here adds no rooting obligation.
    pub(crate) realm_global_env: std::cell::Cell<Option<crate::env::EnvRef>>,
    /// S3-A: whether the certified lane reads the record-owned body from
    /// `certified_bodies` instead of re-resolving it through `ecma_functions`.
    /// `SLAG_CACHED_BODY=0` disables it for a same-binary A/B; read once at
    /// construction so the hot lane pays a plain load, not an atomic.
    pub(crate) cached_body: bool,
    /// GC-1 slice 3: collect at every safe point when set (the `--gc-stress`
    /// mode; .notes/gc-plan.md GC-2 hardens the root audit under it).
    pub gc_stress: Cell<bool>,
    /// A5: the young-cohort size that paces a minor collection at a safe point.
    /// A `Cell` rather than the constant alone so `--nursery-threshold` and
    /// `--nursery-stress` can tune it without a rebuild (the tuning cut's whole
    /// point).
    pub nursery_threshold: Cell<usize>,
    /// A5: the young generation's byte ceiling that also paces a minor
    /// collection (the byte twin of [`Self::nursery_threshold`], defaulting to
    /// the engine's `NURSERY_BYTES`). A host sets this for
    /// `worker_threads`' `resourceLimits.maxYoungGenerationSizeMb`.
    pub young_generation_limit: Cell<usize>,
    /// The live-box count after the last *major* collection, for the growth
    /// threshold that decides when a safe point collects. Minors deliberately
    /// do not update it: it is the old generation's baseline (a minor promotes
    /// its survivors, so a fresh baseline would let the old generation grow
    /// without ever triggering the major that reclaims it).
    pub last_collected_live: Cell<usize>,
    /// The live boxes' *byte* footprint after the last major collection: the
    /// byte counterpart of [`Self::last_collected_live`], and the baseline the
    /// byte growth trigger compares against. Box counts hide a workload of a
    /// few large boxes; the bytes do not.
    pub last_collected_live_bytes: Cell<usize>,
    /// Hot constructor property patterns (Cut 35 slice 30): function id →
    /// `(count, array)` of the property names that constructor body assigns
    /// to `this`. Direct-mapped (a SipHash HashMap lookup per construct
    /// was measurable); re-validated by the function id. Used by
    /// `construct_this_object` to pre-warm the member store cache so the
    /// first `this.x =` hit the cache on the first construct, not the
    /// second (V8's AllocationSite / boilerplate approach). Boxed per the
    /// Cut 27 lesson.
    pub(crate) construct_property_patterns:
        Box<[Option<crate::ir::ConstructPatternCell>; crate::ir::CONSTRUCT_PATTERN_CELLS]>,
    /// The host's collection observers, in registration order
    /// (`crux::heap::GcObserver`). Taken out for the duration of a collection
    /// so one that runs host code cannot re-enter this list — a nested
    /// collection then runs none, which is also V8's shape: a collection never
    /// starts inside one.
    collection_observers: RefCell<Vec<Box<dyn crux::heap::GcObserver>>>,
    /// The JSX configuration used for new module parses when the host has not
    /// registered a per-source config (`Context::set_jsx_config`). `None`
    /// leaves JSX off; plain data, so it needs no GC trace edge.
    jsx_config: Option<parser::JsxConfig>,
}

/// A microtask queue a host owns and drains itself (`v8::MicrotaskQueue`).
///
/// The realm a context was created with it sends its promise jobs here instead
/// of the agent's own queue, so the host decides when that context's async work
/// runs — which is the whole of the feature: a vm context's continuations must
/// not join the outer context's turn. The policy is the queue's own: `Explicit`
/// is drained only by the host's `PerformCheckpoint`, `Auto` also by the
/// isolate's run.
pub(crate) struct MicrotaskQueue {
    policy: crate::api::MicrotasksPolicy,
    jobs: VecDeque<Job>,
}

impl Drop for Agent {
    fn drop(&mut self) {
        // The JIT cache is a heap allocation owned by the installed hook
        // (`jit::install` `Box::into_raw`'d it); free it here.
        if let Some(hook) = self.jit_hook {
            // SAFETY: the agent is the cache's sole owner and is being
            // dropped, so this runs exactly once with a live pointer.
            unsafe { (hook.drop_cache)(hook.cache) };
        }
        unregister_live_agent(&self.roots, self.signifier);
    }
}

/// Undoes the heap entry a collection installed for its agent.
struct InstalledHeap;

impl Drop for InstalledHeap {
    fn drop(&mut self) {
        crux::heap::leave();
    }
}

/// A3/A5: the default young-cohort size that paces a minor collection at a safe
/// point. Small enough that the cohort's reclamation trails allocation closely,
/// large enough that a minor is not run for a handful of boxes. `--nursery-
/// threshold` and `--nursery-stress` override it per agent.
///
/// 32 768, measured 2026-11-30 over the eight V8-V7 rows (3 interleaved reps)
/// against 8 192: gmean 329 -> 361, `earley-boyer` 187 -> 403 (its 4 ms minor at
/// an 8 k cohort is not worth running 1 270 times), `raytrace` and `richards`
/// flat, `splay` 1 562 -> 1 438 (a longer cohort is a longer pause, which its
/// latency metric feels). 65 536 buys `earley-boyer` another 65 points and costs
/// `splay` another 100, so the knee is here.
const DEFAULT_NURSERY_THRESHOLD: usize = 32768;

/// A3/A5: the young cohort's byte size that also paces a minor. The count
/// threshold above is invisible to a workload of a few large boxes — a
/// compiler's 1 MiB strings and emitted buffers — which is how Octane
/// `typescript` grew its arena to gigabytes with the collector never asked.
/// 16 MiB matches the default count at the ~450-byte object this engine
/// allocates, so small-object cadence is unchanged; a cohort of large boxes
/// now arms a minor after a bounded number of them instead of never.
const NURSERY_BYTES: usize = 16 * 1024 * 1024; // the default `young_generation_limit`

/// The floor on the major's byte baseline. The box baseline has an equivalent
/// floor of 1 024 boxes (~450 KiB at this engine's object size); without one a
/// near-empty heap would collect a major every few hundred KiB.
const MIN_MAJOR_BYTES: usize = 512 * 1024;

/// Stage C: how many boxes one incremental major marking slice traces. A safe
/// point advances at most this many, so the marking pause is bounded by the
/// budget rather than the live set; the final slice's sweep is still O(live).
const MARK_SLICE_BUDGET: usize = 32_768;

/// The error a check point throws when a termination request is outstanding:
/// V8's termination exception, which is a plain `Error` and not a NativeError.
pub fn termination_error() -> JsError {
    JsError::new(ErrorKind::Error, "execution terminated".into())
}

impl Agent {
    /// Tell this agent which heap it allocates in. Called by the host that
    /// owns the arena; a bare agent keeps the thread's own.
    ///
    /// # Safety
    ///
    /// `state` must stay alive for as long as this agent does.
    pub unsafe fn set_heap_state(&self, state: *const crux::heap::HeapState) {
        self.heap_state.set(state);
    }

    /// The flag a termination request sets, for a handle that has to cross
    /// threads to reach it (v8::IsolateHandle).
    pub fn termination_flag(&self) -> std::sync::Arc<std::sync::atomic::AtomicBool> {
        std::sync::Arc::clone(&self.termination)
    }

    /// Ask a running execution to stop (v8::Isolate::TerminateExecution).
    pub fn request_termination(&self) {
        self.termination
            .store(true, std::sync::atomic::Ordering::Relaxed);
    }

    /// Withdraw the request (v8::Isolate::CancelTerminateExecution).
    pub fn cancel_termination(&self) {
        self.termination
            .store(false, std::sync::atomic::Ordering::Relaxed);
    }

    /// Whether a request is outstanding and not yet withdrawn.
    pub fn is_terminating(&self) -> bool {
        self.termination.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Ask a running execution to stop at its next debug point
    /// (`Debugger.pause`). The point observes it and returns
    /// [`crate::ir::VmOutcome::Paused`], which is an outcome rather than an
    /// error so the enclosing `catch`/`finally` do not run.
    ///
    /// It takes effect at the next point of an activation the session made
    /// parkable, and a stop inside a called function parks the caller's
    /// activations too (see [`PausedRun`]).
    pub fn request_pause(&self) {
        self.pause_requested.set(true);
    }

    /// Whether a pause request is outstanding.
    pub(crate) fn pause_requested(&self) -> bool {
        self.pause_requested.get()
    }

    /// Replace the session's breakpoints: source offsets into the text the
    /// running body's spans index.
    ///
    /// A breakpoint is checked at each debug point by the offset of the
    /// statement it precedes, which is what a host gets when it resolves a
    /// (script, line, column) against the script's text. The set is agent-wide
    /// for now: a session debugging one script at a time is the shape the
    /// facade drives, and a multi-script session needs the script id that the
    /// facade's script registry will add (a shared offset across two scripts
    /// would otherwise cross-trigger).
    pub fn set_breakpoints(&self, offsets: &[u32]) {
        *self.breakpoints.borrow_mut() = offsets.iter().map(|offset| (None, *offset)).collect();
    }

    /// Replace the session's breakpoints with ones that name the script they
    /// belong to: a pair of the engine's source identity
    /// ([`Agent::script_identity`]) and the offset into that text.
    ///
    /// This is what a host with more than one script needs. An offset alone is
    /// ambiguous across scripts, because every script's spans start at zero.
    pub fn set_script_breakpoints(&self, breakpoints: &[(u64, u32)]) {
        *self.breakpoints.borrow_mut() = breakpoints
            .iter()
            .map(|(script, offset)| (Some(*script), *offset))
            .collect();
    }

    /// The engine's identity for a piece of source text: what a breakpoint names
    /// so it cannot fire in another script. Derived from the text, so the same
    /// text is the same script however many times a host hands it over.
    pub fn script_identity(source: &str) -> u64 {
        crate::function::source_identity(&JsString::from_utf8(source))
    }

    /// Whether a debug point at `offset` in a body compiled from `script` is a
    /// breakpoint.
    pub(crate) fn breakpoint_at(&self, script: Option<u64>, offset: u32) -> bool {
        self.breakpoints.borrow().iter().any(|(breaks_in, at)| {
            *at == offset && breaks_in.is_none_or(|breaks_in| Some(breaks_in) == script)
        })
    }

    /// The identity of the script running now, which is what a function
    /// declared at this moment belongs to.
    pub(crate) fn current_script(&self) -> Option<u64> {
        self.current_script.get()
    }

    /// The identity a function created right now belongs to.
    ///
    /// The running script is the common case. Outside one (a job the script
    /// queued, a callback a builtin is draining) the enclosing frame's own text
    /// is the answer, because that is the text whose spans the new body's spans
    /// index. That fallback hashes the text, so it only runs while a session is
    /// attached: without one no breakpoint can name a script, so the identity is
    /// never read and the hash would be paid for nothing.
    pub(crate) fn script_for_new_record(&self) -> Option<u64> {
        if let Some(script) = self.current_script.get() {
            return Some(script);
        }
        if !self.debug_attached.get() {
            return None;
        }
        let source = self.running_context().ok()?.source.clone()?;
        Some(crate::function::source_identity(&source))
    }

    /// Set the running script's identity, answering the one it replaced so a
    /// caller can put it back.
    pub(crate) fn set_current_script(&self, script: Option<u64>) -> Option<u64> {
        self.current_script.replace(script)
    }

    /// The paused run this agent is holding, if any. A host that saw
    /// [`crate::ir::paused_run_error`] reads the state from here.
    pub fn paused_reason(&self) -> Option<crate::ir::PauseReason> {
        self.roots
            .paused
            .borrow()
            .as_ref()
            .map(|run| run.info.reason)
    }

    /// Whether a run is parked, which is what stops a frame evaluation from
    /// pausing (and overwriting the record it is evaluating against).
    pub(crate) fn has_paused_run(&self) -> bool {
        self.roots.paused.borrow().is_some()
    }

    /// Where the paused run stopped, if it is holding one.
    pub fn paused_position(&self) -> Option<crux::span::Span> {
        self.roots
            .paused
            .borrow()
            .as_ref()
            .and_then(|run| run.info.position)
    }

    /// How many activations the parked run holds, innermost first: the script's
    /// activation plus one per call that was in progress below it. This is what
    /// a debugger's call frame list is built from.
    pub fn paused_depth(&self) -> usize {
        self.roots
            .paused
            .borrow()
            .as_ref()
            .map_or(0, |run| run.levels.len())
    }

    /// The parked run's frames, innermost first (a debugger's call stack).
    /// Empty when nothing is parked.
    pub fn paused_frames(&self) -> Vec<crate::api::stack_trace::StackFrame> {
        crate::api::stack_trace::paused_frames(self)
    }

    /// Take the parked run. Steps 3 and 4 of the protocol (resume and frame
    /// reads) are what consume it; until then this is how a test observes that
    /// the state survived the stop.
    pub fn take_paused_run(&self) -> Option<PausedRun> {
        self.roots.paused.borrow_mut().take()
    }

    /// Park a run that stopped at a debug point.
    ///
    /// Called once per activation on the way out, innermost first, so the
    /// levels accumulate in the order a resume consumes them.
    pub(crate) fn park_paused_level(&self, level: PausedLevel) {
        let mut paused = self.roots.paused.borrow_mut();
        match paused.as_mut() {
            Some(run) => run.levels.push(level),
            None => {
                let info = self.pause_info.get().unwrap_or(crate::ir::PauseInfo {
                    reason: crate::ir::PauseReason::Requested,
                    position: None,
                });
                *paused = Some(PausedRun {
                    levels: vec![level],
                    info,
                });
                self.pause_info.set(None);
            }
        }
    }

    /// The reason and position the debug point is parking with.
    pub(crate) fn set_pause_info(&self, info: crate::ir::PauseInfo) {
        self.pause_info.set(Some(info));
    }

    /// The stop a park point is about to report, for its error message.
    pub(crate) fn pause_info(&self) -> crate::ir::PauseInfo {
        self.pause_info
            .get()
            .or_else(|| self.roots.paused.borrow().as_ref().map(|run| run.info))
            .unwrap_or(crate::ir::PauseInfo {
                reason: crate::ir::PauseReason::Requested,
                position: None,
            })
    }

    /// Whether a stop's marker is unwinding (see [`Agent::pause_in_flight`]).
    pub(crate) fn pause_in_flight(&self) -> bool {
        self.pause_in_flight.get()
    }

    /// Mark a stop whose activation parked itself and whose callers still have
    /// to park theirs.
    pub(crate) fn set_pause_in_flight(&self) {
        self.pause_in_flight.set(true);
    }

    /// The stop reached the topmost activation: the run is parked and the
    /// host owns it now.
    pub(crate) fn clear_pause_in_flight(&self) {
        self.pause_in_flight.set(false);
    }

    /// Declare the activation about to start parkable or not.
    pub(crate) fn set_pause_ticket(&self, parkable: bool) {
        self.pause_ticket.set(Some(parkable));
    }

    /// Take the declaration the starter made for the run that is starting.
    pub(crate) fn take_pause_ticket(&self) -> Option<bool> {
        self.pause_ticket.take()
    }

    /// Withdraw a declaration whose run never took it (the callee turned out to
    /// be something other than a `Vm` activation).
    pub(crate) fn clear_pause_ticket(&self) {
        self.pause_ticket.set(None);
    }

    /// Ask the next resume to stop after one step (`Debugger.stepOver`,
    /// `stepInto`, `stepOut`). The resume arms it, because a step is relative to
    /// the activation that was halted, which only the resume knows.
    pub fn request_step(&self, mode: crate::ir::StepMode) {
        self.pending_step.set(Some(mode));
    }

    /// Take the step a resume is starting with. The caller arms it with the
    /// halted activation's depth.
    pub(crate) fn take_pending_step(&self) -> Option<crate::ir::StepMode> {
        self.pending_step.take()
    }

    /// Arm a step relative to the activation at `depth`.
    pub(crate) fn arm_step(&self, mode: crate::ir::StepMode, depth: usize) {
        self.step.set(Some((mode, depth)));
    }

    /// Consume the armed step: the stop it produced, or the run that finished
    /// without one, owns it.
    pub(crate) fn clear_step(&self) {
        self.step.set(None);
    }

    /// Set the activation depth a step is judged against (see
    /// [`Agent::level_depth`]).
    pub(crate) fn set_level_depth(&self, depth: usize) {
        self.level_depth.set(depth);
    }

    /// Whether the armed step wants a stop at the activation running now.
    ///
    /// The rule is the protocol's: a step *into* stops at any point, a step
    /// *over* at a point of the halted activation or an outer one (so a callee's
    /// points are passed through), and a step *out* only once the halted
    /// activation has returned.
    pub(crate) fn step_allows_stop(&self) -> bool {
        let depth = self.level_depth.get();
        match self.step.get() {
            Some((crate::ir::StepMode::Into, _)) => true,
            Some((crate::ir::StepMode::Over, armed)) => depth <= armed,
            Some((crate::ir::StepMode::Out, armed)) => depth < armed,
            None => false,
        }
    }

    /// Whether a stopped call or `new` can be resumed by the host: the callee
    /// runs on a `Vm` of its own that a level can own, and nothing between it
    /// and the script's activation has state only a native frame holds.
    ///
    /// A generator or async body is started and resumed by its own machinery, a
    /// class-field initializer's caller carries a depth counter outside the
    /// `Vm`, and a cross-realm callee's context chain includes a bootstrap
    /// context the resume would not reproduce. All of those defer their stops,
    /// which is the same answer a point they cannot reach gives today.
    pub(crate) fn pause_resumable_callee(&self, callee: &Value) -> bool {
        if !self.debug_attached.get() || self.realm_count.get() != 1 {
            return false;
        }
        let ValueKind::Function(function) = callee.kind() else {
            return false;
        };
        if !matches!(function.kind, crux::function::FunctionKind::EcmaScript) {
            return false;
        }
        self.ecma_function(&function.id()).is_some_and(|data| {
            !data.is_generator && !data.is_async && !data.class_field_initializer
        })
    }

    /// Consume the request (the debug point that observed it).
    pub(crate) fn clear_pause_request(&self) {
        self.pause_requested.set(false);
    }

    /// Attach or detach a debug session (`Isolate::SetDebugAttached`).
    ///
    /// Sets the flag `lookup_info_for` reads, and recompiles the bytecode,
    /// because the flag is a compile input: a body built without the points has
    /// nowhere for a session to stop, and one built with them pays a step
    /// dispatch per statement in the interpreter (`--jitless` measured +1.11%).
    /// Three owners hold a compiled body and all three have to be refreshed:
    /// the per-site `compiled_bodies` cache, the per-source `script_bodies`
    /// cache, and each `EcmaFunction` record's own `ir`, which is the one
    /// `ordinary_call` reads. The caches recompile lazily on their next use; a
    /// record has no such path, so it is recompiled here. An old body is not
    /// freed while the JIT cache lists it (its entry owns a strong `Rc`).
    ///
    /// The cost is one compile per registered function, on a transition a human
    /// triggered.
    pub fn set_debug_attached(&self, attached: bool) -> Result<(), JsError> {
        if self.debug_attached.get() == attached {
            return Ok(());
        }
        self.debug_attached.set(attached);
        self.roots.compiled_bodies.borrow_mut().clear();
        self.roots.script_bodies.borrow_mut().clear();
        // The recompile below replaces each record's `ir`; a side-table entry
        // still names the old body, so drop them and let a probe re-derive.
        for cell in self.certified_bodies.borrow_mut().iter_mut() {
            *cell = None;
        }
        let ids: Vec<u64> = self.roots.ecma_functions.borrow().keys().collect();
        for id in ids {
            crate::function::recompile_record(self, id)?;
        }
        Ok(())
    }

    /// Whether the compiler emits per-statement debug points: the session flag,
    /// with `SLAG_DEBUG_POINTS` as the same-binary A/B override.
    pub(crate) fn debug_points(&self) -> bool {
        crate::ir::debug_points_enabled(self.debug_attached.get())
    }

    /// The heap limit a host asked for, if any
    /// (`v8::CreateParams::heap_limits`).
    pub fn set_heap_limits(&mut self, initial: usize, maximum: usize) {
        self.initial_heap_limit = initial;
        // V8's default maximum is 0, which means "no limit": a host that asks
        // for 0 must not be given one at zero bytes, which would fire the
        // callback on the first allocation.
        self.heap_limit = (maximum > 0).then_some(maximum);
    }

    /// The limit in force, if any. A host reads its own limit back through this
    /// (`v8::Isolate::GetHeapStatistics`'s `heap_size_limit`), and the
    /// callback's answer replaces it.
    pub fn heap_limit(&self) -> Option<usize> {
        self.heap_limit
    }

    /// `--max-old-space N`: bound the truthfully accounted heap. A collection
    /// that cannot bring [`crux::heap::Heap::heap_bytes`] under `bytes`
    /// terminates execution, which is this engine's out-of-memory.
    pub fn set_max_old_space(&mut self, bytes: usize) {
        self.max_old_space = (bytes > 0).then_some(bytes);
    }

    /// Install the host's near-heap-limit callback
    /// (`v8::Isolate::AddNearHeapLimitCallback`). A replacement is the whole of
    /// "a second callback": see the field.
    pub fn set_near_heap_limit_callback(&mut self, callback: Option<NearHeapLimitCallback>) {
        self.near_heap_limit = callback;
    }

    /// Withdraw the callback and restore the limit the host named
    /// (`v8::Isolate::RemoveNearHeapLimitCallback`), where 0 is "leave the limit
    /// alone" — which is what `deno_core` passes.
    pub fn clear_near_heap_limit_callback(&mut self, heap_limit: usize) {
        self.near_heap_limit = None;
        if heap_limit > 0 {
            self.heap_limit = Some(heap_limit);
        }
    }

    /// Fire the host's callback when the live heap has reached the limit it set
    /// — this engine's substitute for a V8 out-of-memory, which it cannot have
    /// because its arena grows instead. Read at every budget crossing, after
    /// that trigger's collections, so a collection that reclaimed enough does
    /// not fire it. A host that terminates the execution inside its callback
    /// stops the run at the next check point; one that answers a larger limit
    /// keeps it going.
    fn check_heap_limit(&mut self) {
        // `--max-old-space`: no host to ask for a larger limit, so exceeding the
        // truthfully accounted heap terminates the run at the next check point.
        if let Some(ceiling) = self.max_old_space
            && crux::heap::with_heap(|heap| heap.heap_bytes()) > ceiling
        {
            if std::env::var("SLAG_MEM_STATS").is_ok_and(|value| value != "0") {
                crux::heap::with_heap(|heap| {
                    let total = heap.heap_bytes();
                    eprintln!(
                        "mem-breakdown\theap_bytes={total}\tarena_live={}",
                        heap.allocated_bytes(),
                    );
                    for (name, bytes, count) in heap.payload_breakdown().into_iter().take(12) {
                        eprintln!("mem-breakdown\t{name}\tbytes={bytes}\tcount={count}");
                    }
                    for (bucket, count, bytes, max) in heap.string_histogram().into_iter().take(16)
                    {
                        eprintln!("mem-strings\t{bucket}\tcount={count}\tbytes={bytes}\tmax={max}");
                    }
                });
            }
            self.request_termination();
            return;
        }
        let Some(limit) = self.heap_limit else {
            return;
        };
        let Some(callback) = self.near_heap_limit.as_mut() else {
            return;
        };
        let live = crux::heap::with_heap(|heap| heap.heap_bytes());
        if live < limit {
            return;
        }
        // The callback gets no isolate, so it cannot re-enter the engine; the
        // borrow below is what that shape buys.
        let next = callback(limit, self.initial_heap_limit);
        self.heap_limit = Some(next);
    }

    pub fn new() -> Self {
        crate::function::ensure_ecma_hook();
        // Built before the struct so the wasm store can share the very flag a
        // host's `IsolateHandle` sets: one request, two engines reading it.
        let termination = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        Self {
            termination: std::sync::Arc::clone(&termination),
            async_context: 0,
            heap_limit: None,
            max_old_space: None,
            initial_heap_limit: 0,
            near_heap_limit: None,
            global_cells: [None; crate::ir::GLOBAL_CELLS],
            member_cells: [None; crate::ir::MEMBER_CELLS],
            member_write_cells: {
                // The write table is larger than the other IC tables; build it
                // on the heap directly (a `from_fn` array temporary would sit on
                // the stack — ~128KB at MEMBER_WRITE_CELLS=4096 — and overflow a
                // small-stack embedding context).
                let mut cells: Vec<Option<crate::ir::MemberWriteCell>> =
                    Vec::with_capacity(crate::ir::MEMBER_WRITE_CELLS);
                cells.resize_with(crate::ir::MEMBER_WRITE_CELLS, || None);
                cells
                    .into_boxed_slice()
                    .try_into()
                    .unwrap_or_else(|_| unreachable!("sized exactly MEMBER_WRITE_CELLS"))
            },
            member_write_map_cells: {
                // Same heap-direct construction as the identity write table
                // (the boxed array must not sit on a small native stack).
                let mut cells: Vec<Option<crate::ir::MemberMapWriteCell>> =
                    Vec::with_capacity(crate::ir::MEMBER_MAP_WRITE_CELLS);
                cells.resize_with(crate::ir::MEMBER_MAP_WRITE_CELLS, || None);
                cells
                    .into_boxed_slice()
                    .try_into()
                    .unwrap_or_else(|_| unreachable!("sized exactly MEMBER_MAP_WRITE_CELLS"))
            },
            member_chain_cells: Box::new(
                [crate::ir::MemberChainCell::empty(); crate::ir::MEMBER_CELLS],
            ),
            member_chain_map_cells: {
                // Heap-direct: the 4096-slot table must not sit on a small
                // native stack.
                let mut cells: Vec<crate::ir::MemberChainCell> =
                    Vec::with_capacity(crate::ir::MEMBER_MAP_CELLS);
                cells.resize_with(crate::ir::MEMBER_MAP_CELLS, || {
                    crate::ir::MemberChainCell::empty()
                });
                cells
                    .into_boxed_slice()
                    .try_into()
                    .unwrap_or_else(|_| unreachable!("sized exactly MEMBER_MAP_CELLS"))
            },
            array_length_cells: Box::new(std::array::from_fn(|_| None)),
            member_proto_cells: [None; crate::ir::MEMBER_CELLS],
            member_map_cells: {
                // Heap-direct, as with the chain map table above.
                let mut cells: Vec<crate::ir::MemberMapCell> =
                    Vec::with_capacity(crate::ir::MEMBER_MAP_CELLS);
                cells.resize_with(crate::ir::MEMBER_MAP_CELLS, crate::ir::MemberMapCell::empty);
                cells
                    .into_boxed_slice()
                    .try_into()
                    .unwrap_or_else(|_| unreachable!("sized exactly MEMBER_MAP_CELLS"))
            },
            array_element_cells: [None; crate::ir::MEMBER_CELLS],
            member_store_cells: [None; crate::ir::MEMBER_CELLS],
            for_of_array_cells: Box::new([None; crate::ir::MEMBER_CELLS]),
            species_array_cells: Box::new([None; crate::ir::MEMBER_CELLS]),
            leaf_records: Box::new(
                [crate::jit::LeafCallRecord::empty(); crate::jit::LEAF_CALL_RECORDS],
            ),
            member_read_records: Box::new(
                [crate::ir::MemberReadRecord::empty(); crate::ir::MEMBER_READ_RECORDS],
            ),
            member_store_records: Box::new(
                [crate::ir::MemberStoreRecord::empty(); crate::ir::MEMBER_STORE_RECORDS],
            ),
            certified_bodies: Box::new(std::cell::RefCell::new(
                (0..crate::jit::LEAF_CALL_RECORDS).map(|_| None).collect(),
            )),
            leaf_gen: 0,
            builtin_call_cells: Box::new(std::array::from_fn(|_| None)),
            builtin_ctor_cells: Box::new(std::array::from_fn(|_| None)),
            construct_property_patterns: Box::new(std::array::from_fn(|_| None)),
            collection_observers: RefCell::new(Vec::new()),
            jit_hook: None,
            jit_depth: 0,
            deopt_count: std::cell::Cell::new(0),
            debug_attached: std::cell::Cell::new(false),
            pause_requested: std::cell::Cell::new(false),
            vm_depth: std::cell::Cell::new(0),
            current_script: std::cell::Cell::new(None),
            pause_info: Cell::new(None),
            pause_in_flight: Cell::new(false),
            pause_ticket: Cell::new(None),
            pending_step: Cell::new(None),
            step: Cell::new(None),
            level_depth: Cell::new(0),
            breakpoints: RefCell::new(Vec::new()),
            roots: Rc::new(AgentRoots::new()),
            heap_state: std::cell::Cell::new(std::ptr::null()),
            host_hooks: None,
            little_endian: cfg!(target_endian = "little"),
            can_block: false,
            signifier: NEXT_AGENT_ID.fetch_add(1, Ordering::Relaxed),
            is_lock_free: [
                is_lock_free_for_size(1),
                is_lock_free_for_size(2),
                is_lock_free_for_size(8),
            ],
            build_roots: std::cell::Cell::new(false),
            module_async_evaluation_count: 0,
            disposable_async_cont: std::collections::HashMap::new(),
            async_body_disposal_cont: std::collections::HashMap::new(),
            builtin_dispatch_cache: std::collections::HashMap::default(),
            deferred_module_waiter_fns: std::collections::HashMap::new(),
            boolean_data: std::collections::HashMap::new(),
            number_data: std::collections::HashMap::new(),
            date_data: std::collections::HashMap::default(),
            intl_locale_data: std::collections::HashMap::new(),
            intl_format_functions: std::collections::HashMap::new(),
            intl_rtf_data: std::collections::HashMap::new(),
            intl_list_format_data: std::collections::HashMap::new(),
            intl_display_names_data: std::collections::HashMap::new(),
            intl_dtf_format_functions: std::collections::HashMap::new(),
            intl_collator_compare_functions: std::collections::HashMap::new(),
            intl_segmenter_data: std::collections::HashMap::new(),
            intl_duration_format_data: std::collections::HashMap::new(),
            compiled_regexps: std::collections::HashMap::new(),
            compiled_regexp_units: 0,
            error_data: std::collections::HashSet::new(),
            #[cfg(feature = "wasm")]
            wasm_modules: std::collections::HashMap::new(),
            #[cfg(feature = "wasm")]
            wasm_store: {
                let mut store = wasm::Store::with_termination(std::sync::Arc::clone(&termination));
                // The synchronous host-call driver: compiled (and
                // interpreter-reached) wasm bodies call an imported JS closure
                // in place instead of parking the run, with the agent as its
                // context (repointed at each invocation).
                store.set_host_call(Some(wasm::HostCall {
                    context: 0,
                    call: crate::builtins::wasm::host_call,
                }));
                WasmStore::new(store)
            },
            #[cfg(feature = "wasm")]
            wasm_exports: std::collections::HashMap::new(),
            #[cfg(feature = "wasm")]
            wasm_memories: std::collections::HashMap::new(),
            #[cfg(feature = "wasm")]
            wasm_tables: std::collections::HashMap::new(),
            #[cfg(feature = "wasm")]
            wasm_globals: std::collections::HashMap::new(),
            #[cfg(feature = "wasm")]
            wasm_host_seq: 0,
            #[cfg(feature = "wasm")]
            wasm_tags: std::collections::HashMap::new(),
            #[cfg(feature = "wasm")]
            wasm_js_tag_cell: None,
            #[cfg(feature = "wasm")]
            wasm_exceptions: std::collections::HashMap::new(),
            #[cfg(feature = "wasm")]
            wasm_extern_seq: 0,
            #[cfg(feature = "wasm")]
            wasm_host_failure: None,
            field_initializer_depth: 0,
            realm_count: std::cell::Cell::new(0),
            realm_global_env: std::cell::Cell::new(None),
            cached_body: match std::env::var_os("SLAG_CACHED_BODY") {
                Some(value) => value.to_string_lossy() != "0",
                None => true,
            },
            gc_stress: Cell::new(false),
            nursery_threshold: Cell::new(DEFAULT_NURSERY_THRESHOLD),
            young_generation_limit: Cell::new(NURSERY_BYTES),
            last_collected_live: Cell::new(0),
            last_collected_live_bytes: Cell::new(0),
            jsx_config: None,
        }
    }

    /// Walk the activations a stack view reports — the execution-context stack,
    /// innermost first, filtered to the contexts that are code the engine is
    /// running (see [`crate::api::stack_trace::is_frame`]). `visit` returns
    /// `false` to stop.
    ///
    /// One walk for every frame view (`Error.stack` and the host-facing
    /// `StackFrame` list) so that "what is on the stack" is answered in one
    /// place. The next source of frames is the interpreter's same-stack call
    /// chain (`.notes/archive/perf/call-frame-plan.md` §8), and it has to be taught to each
    /// of them identically.
    pub(crate) fn for_each_frame(&self, mut visit: impl FnMut(&ExecutionContext) -> bool) {
        self.roots.execution_context_stack.with(|stack| {
            for context in stack
                .iter()
                .rev()
                .filter(|context| crate::api::stack_trace::is_frame(context))
            {
                if !visit(context) {
                    return;
                }
            }
        });
    }

    /// The running execution context: the top of the stack. Invariant: the
    /// stack is never empty after `initialize_host_defined_realm` has run.
    pub fn running_context(&self) -> Result<Ref<'_, ExecutionContext>, JsError> {
        self.roots.execution_context_stack.last().ok_or_else(|| {
            JsError::new(
                ErrorKind::ReferenceError,
                "No running execution context".into(),
            )
        })
    }

    pub fn running_context_mut(&self) -> Result<RefMut<'_, ExecutionContext>, JsError> {
        self.roots
            .execution_context_stack
            .last_mut()
            .ok_or_else(|| {
                JsError::new(
                    ErrorKind::ReferenceError,
                    "No running execution context".into(),
                )
            })
    }

    /// The `arguments` binding of the innermost running activation of
    /// `function`, when the activation's environment has one. An
    /// environment-path body binds the object at instantiation; a certified
    /// body keeps it in a frame slot instead (see
    /// [`crate::ir::active_arguments_slot`]). The legacy
    /// `Function.prototype.arguments` accessor is the only reader.
    /// The function of the activation that called the innermost running
    /// activation of `function` — the legacy `f.caller` value. Contexts with
    /// no function (the bootstrap/script/global frames, and a direct eval's
    /// frame) are skipped, so an eval does not become the reported caller. An
    /// activation that runs inline on its caller's Vm (a certified leaf) has
    /// no context of its own; the same-stack call frame saved the caller's
    /// function.
    pub(crate) fn caller_of_activation(&self, function: &Value) -> Option<Value> {
        let (matched, caller_below) = self.roots.execution_context_stack.with(|stack| match stack
            .iter()
            .rposition(|context| {
                context
                    .function
                    .as_ref()
                    .is_some_and(|callee| crux::ops::same_value(callee, function))
            }) {
            Some(index) => (
                true,
                stack[..index]
                    .iter()
                    .rev()
                    .find_map(|context| context.function),
            ),
            None => (false, None),
        });
        if matched {
            return caller_below;
        }
        // The activation may be running inline on its caller's Vm (a
        // certified leaf, or a tail-call frame replacement), with no context
        // of its own: the nearest enclosing function context is its caller.
        if !crate::ir::is_running_activation(function) {
            return None;
        }
        self.roots
            .execution_context_stack
            .with(|stack| stack.iter().rev().find_map(|context| context.function))
    }

    /// The arguments object of the innermost running activation of
    /// `function`: the object recorded on the context when it was materialized
    /// (function instantiation or `Step::CreateArguments`), or the object
    /// materialized from a deferred activation (a `Step::DeferArguments` body)
    /// and cached back as `Live`; else whatever the activation's environment
    /// binds to `arguments` (an environment-path body binds it at entry).
    /// `None` when the function is not running.
    pub(crate) fn activation_arguments(&mut self, function: &Value) -> Option<Value> {
        let index = self.roots.execution_context_stack.with(|stack| {
            stack.iter().rposition(|context| {
                context
                    .function
                    .as_ref()
                    .is_some_and(|callee| crux::ops::same_value(callee, function))
            })
        })?;
        let (state, realm, env, context_function) =
            self.roots.execution_context_stack.with(|stack| {
                let context = &stack[index];
                (
                    context.arguments_state.borrow().clone(),
                    context.realm,
                    context.lexical_environment,
                    context.function,
                )
            });
        match state {
            ArgumentsState::Unset => {
                let name = JsString::from_utf8("arguments");
                if !env.has_binding(&name).ok()? {
                    return None;
                }
                env.get_binding_value(&name, false).ok()
            }
            ArgumentsState::Live(value) => Some(value),
            ArgumentsState::Deferred(args) => {
                let function_value = context_function?;
                // The context still holds the deferred marker (and therefore
                // roots the argument values) across the creation's allocations;
                // install `Live` only once the object exists.
                let value = crate::function::materialize_deferred_arguments(
                    self,
                    realm,
                    function_value,
                    args.as_slice(),
                    env,
                )
                .ok()?;
                self.roots
                    .execution_context_stack
                    .update_context(index, |context| {
                        *context.arguments_state.borrow_mut() = ArgumentsState::Live(value);
                    });
                Some(value)
            }
        }
    }

    /// A Vm for a new run: a pooled one reset for this env/strict, or a
    /// fresh allocation when the pool is empty.
    pub(crate) fn take_vm(
        &mut self,
        lexical_env: crate::env::EnvRef,
        strict: bool,
    ) -> Box<crate::ir::Vm> {
        crate::call_census::count(crate::call_census::POOL_TAKE);
        match self.roots.vm_pool.borrow_mut().pop() {
            // `return_vm` fully reset the pooled Vm before it was pooled, so
            // only the per-run env and strictness need re-pointing.
            Some(mut vm) => {
                vm.rebind(lexical_env, strict);
                vm
            }
            None => Box::new(crate::ir::Vm::new(lexical_env, strict)),
        }
    }

    /// Return a Vm to the pool after a leaf run completed normally: the leaf
    /// machinery has already restored its persistent state, so only the
    /// handful of fields a leaf can leave dirty are dropped (see
    /// [`Vm::clean_after_leaf`]) instead of the full `reset`. An error path
    /// must keep using [`return_vm`](Self::return_vm) — an unwind can leave
    /// the value stack past the call site.
    pub(crate) fn return_leaf_vm(&mut self, mut vm: Box<crate::ir::Vm>) {
        crate::call_census::count(crate::call_census::POOL_RETURN);
        vm.clean_after_leaf();
        self.roots.vm_pool.borrow_mut().push(vm);
    }

    /// Return a Vm to the pool after its run finished (the next run reuses
    /// its Vec capacities and inline frame).
    pub(crate) fn return_vm(&mut self, mut vm: Box<crate::ir::Vm>) {
        crate::call_census::count(crate::call_census::POOL_RETURN);
        // GC-4: the pooled Vm must not trace the finished run's stale state —
        // a frame slot, value-stack entry, or scope-env binding holding a
        // WeakRef/FinalizationRegistry target would keep it alive until the
        // next run resets the Vm. So the Vm is ALWAYS fully reset before it
        // is pooled; `take_vm` then only has to re-point the env and
        // strictness for the next run (a pooled Vm is otherwise clean).
        match self.running_context() {
            Ok(context) => {
                let env = context.lexical_environment;
                vm.reset(env, false);
            }
            // No running context (defensive; every caller has one): reset in
            // place, keeping the Vm's own env, so the pooled Vm is still clean.
            Err(_) => vm.reset_for_pool(),
        }
        self.roots.vm_pool.borrow_mut().push(vm);
    }

    /// The record of the ECMAScript function `id`, when it is registered.
    ///
    /// A guard, not a reference: the table is in [`AgentRoots`]. Keep it to
    /// the statements that copy the fields out — see the field's own note.
    pub fn ecma_function(&self, id: &u64) -> Option<Ref<'_, crate::function::EcmaFunction>> {
        Ref::filter_map(self.roots.ecma_functions.borrow(), |table| table.get(id)).ok()
    }

    /// The mutable counterpart of [`ecma_function`](Self::ecma_function).
    pub(crate) fn ecma_function_mut(
        &self,
        id: &u64,
    ) -> Option<RefMut<'_, crate::function::EcmaFunction>> {
        RefMut::filter_map(self.roots.ecma_functions.borrow_mut(), |table| {
            table.get_mut(id)
        })
        .ok()
    }

    /// Read the whole record table. Enumeration is a test's job today — the
    /// snapshot writer resolves records one at a time by id — so it is
    /// test-only, like the accessors that check a table's shape.
    #[cfg(test)]
    pub(crate) fn with_ecma_functions<T>(
        &self,
        read: impl FnOnce(&crate::function::FunctionTable) -> T,
    ) -> T {
        read(&self.roots.ecma_functions.borrow())
    }

    pub(crate) fn register_ecma_function(&self, id: u64, data: crate::function::EcmaFunction) {
        self.roots.ecma_functions.borrow_mut().insert(id, data);
    }

    pub(crate) fn remove_ecma_function(&self, id: &u64) -> Option<crate::function::EcmaFunction> {
        self.roots.ecma_functions.borrow_mut().remove(id)
    }

    /// The [[MapData]] of `id`, when the object is a Map. The entry is an
    /// `Rc`-shared cell, so this hands the collection over and leaves the
    /// table unborrowed.
    pub(crate) fn map_collection(&self, id: u64) -> Option<Rc<RefCell<MapCollection>>> {
        self.roots.map_data.borrow().get(&id).cloned()
    }

    /// The [[SetData]] of `id`, when the object is a Set; see
    /// [`map_collection`](Self::map_collection).
    pub(crate) fn set_collection(&self, id: u64) -> Option<Rc<RefCell<SetCollection>>> {
        self.roots.set_data.borrow().get(&id).cloned()
    }

    /// The [[WeakMapData]] entry list of `id`, when the object is a WeakMap.
    pub fn weak_map_entries(&self, id: u64) -> Option<Rc<RefCell<MapCollection>>> {
        self.roots.weak_map_data.borrow().get(&id).cloned()
    }

    /// The [[WeakSetData]] entry list of `id`, when the object is a WeakSet.
    pub fn weak_set_entries(&self, id: u64) -> Option<Rc<RefCell<SetCollection>>> {
        self.roots.weak_set_data.borrow().get(&id).cloned()
    }

    /// The [[IteratedMap]] record of `id`, when the object is a Map iterator.
    pub fn map_iter_record(&self, id: u64) -> Option<Rc<RefCell<IterRecord>>> {
        self.roots.map_iter_data.borrow().get(&id).cloned()
    }

    /// The [[IteratedSet]] record of `id`, when the object is a Set iterator.
    pub fn set_iter_record(&self, id: u64) -> Option<Rc<RefCell<IterRecord>>> {
        self.roots.set_iter_data.borrow().get(&id).cloned()
    }

    /// A snapshot of a Map's [[MapData]]. The set-methods and the iterators
    /// read the list this way: no user code runs between the read and the
    /// use, so nothing needs the collection's guard held.
    pub fn map_entries(&self, id: u64) -> Option<Vec<MapEntry>> {
        Some(self.map_collection(id)?.borrow().entries.clone())
    }

    /// A snapshot of a Set's [[SetData]]; see [`map_entries`](Self::map_entries).
    pub fn set_entries(&self, id: u64) -> Option<Vec<SetEntry>> {
        Some(self.set_collection(id)?.borrow().entries.clone())
    }

    /// The [[DisposableStackData]] of a DisposableStack/AsyncDisposableStack.
    pub(crate) fn disposable_stack(
        &self,
        id: u64,
    ) -> Option<Rc<RefCell<crate::builtins::disposable::DisposableStackData>>> {
        self.roots.disposable_stacks.borrow().get(&id).cloned()
    }

    pub(crate) fn register_disposable_stack(
        &self,
        id: u64,
        data: crate::builtins::disposable::DisposableStackData,
    ) {
        self.roots
            .disposable_stacks
            .borrow_mut()
            .insert(id, Rc::new(RefCell::new(data)));
    }

    /// The global symbol registry (spec 20.4.2.1) as one guard: `Symbol.for`
    /// and the bridge both need to look a description up and insert it in the
    /// same borrow.
    pub fn symbol_registry(&self) -> std::cell::RefMut<'_, Vec<(JsString, Handle<Symbol>)>> {
        self.roots.global_symbol_registry.borrow_mut()
    }

    /// The Temporal record of `id`, when the object is a Temporal instance.
    /// A copy: the record is a small enum, and every reader wants it owned.
    pub(crate) fn temporal_record(
        &self,
        id: u64,
    ) -> Option<crate::builtins::temporal::TemporalRecord> {
        self.roots.temporal_data.borrow().get(&id).cloned()
    }

    /// The rendered stack of `id`, when it is an Error whose stack the engine
    /// captured. A copy: the record is a string and a frame list.
    pub(crate) fn error_stack(&self, id: u64) -> Option<ErrorStack> {
        self.roots.error_stack.borrow().get(&id).cloned()
    }

    /// The AsyncFromSyncIterator value-unwrap continuation of `id`.
    pub(crate) fn async_from_sync_continuation(
        &self,
        id: u64,
    ) -> Option<std::rc::Rc<crate::async_await::AsyncFromSyncContinuationEntry>> {
        self.roots
            .async_from_sync_continuations
            .borrow()
            .get(&id)
            .cloned()
    }

    /// The [[Cells]]/[[CleanupCallback]] record of a FinalizationRegistry.
    pub(crate) fn finalization_registry(
        &self,
        id: u64,
    ) -> Option<std::rc::Rc<RefCell<crate::builtins::weakref::FinalizationData>>> {
        self.roots
            .finalization_registries
            .borrow()
            .get(&id)
            .cloned()
    }

    /// Whether a host module was registered under `specifier`.
    pub fn has_host_module(&self, specifier: &JsString) -> bool {
        self.roots.host_modules.borrow().contains_key(specifier)
    }

    /// The module behind a namespace object, deferred or not (spec 10.4.6).
    pub fn module_namespace(&self, id: u64) -> Option<Handle<crate::module::SourceTextModule>> {
        self.roots.module_namespaces.borrow().get(&id).copied()
    }

    /// The module behind a deferred namespace object ([[Deferred]] = true).
    pub fn deferred_namespace(&self, id: u64) -> Option<Handle<crate::module::SourceTextModule>> {
        self.roots.deferred_namespaces.borrow().get(&id).copied()
    }

    /// The module behind an `%AbstractModuleSource%` instance.
    pub fn module_source(&self, id: u64) -> Option<Handle<crate::module::SourceTextModule>> {
        self.roots.module_sources.borrow().get(&id).copied()
    }

    /// A dynamic-import namespace resolver, when `id` names one.
    pub(crate) fn import_namespace_resolver(&self, id: u64) -> Option<(Value, Value)> {
        self.roots
            .import_namespace_resolvers
            .borrow()
            .get(&id)
            .copied()
    }

    /// The wait state of an `import.defer(...).then(...)` promise.
    pub(crate) fn deferred_module_wait(&self, id: u64) -> Option<crate::module::DeferredWait> {
        self.roots.deferred_module_waits.borrow().get(&id).cloned()
    }

    /// The module behind a DeferredModule `.then` method.
    pub(crate) fn deferred_module_then(
        &self,
        id: u64,
    ) -> Option<Handle<crate::module::SourceTextModule>> {
        self.roots.deferred_module_thens.borrow().get(&id).copied()
    }

    pub fn has_map(&self, id: u64) -> bool {
        self.roots.map_data.borrow().contains_key(&id)
    }

    pub fn has_set(&self, id: u64) -> bool {
        self.roots.set_data.borrow().contains_key(&id)
    }

    /// Whether `id` is a registered Map iterator. A predicate of its own
    /// because the record accessor hands out the record itself.
    pub fn has_map_iter(&self, id: u64) -> bool {
        self.roots.map_iter_data.borrow().contains_key(&id)
    }

    /// Whether `id` is a registered Set iterator.
    pub fn has_set_iter(&self, id: u64) -> bool {
        self.roots.set_iter_data.borrow().contains_key(&id)
    }

    /// The brand predicates for the per-object state tables: a value is a
    /// `DataView`, a Date, a RegExp … exactly when its object identity has a
    /// record in that table. The ones whose tables have not moved into
    /// [`AgentRoots`] read the field directly.
    pub fn has_data_view(&self, id: u64) -> bool {
        self.roots.dataview_data.borrow().contains_key(&id)
    }

    /// The exports object of a `WebAssembly.Instance`, or `None` when the object
    /// is not one: the record is what makes an instance an instance, the same way
    /// the DataView table answers `IsDataView`.
    #[cfg(feature = "wasm")]
    pub fn wasm_instance_exports_of(&self, id: u64) -> Option<Value> {
        self.roots.wasm_instance_exports.borrow().get(&id).copied()
    }

    /// The state of a registered ArrayBuffer, or `None`. A guard into the
    /// table: keep it to the statement that reads it (see the field's note).
    pub fn buffer_state(
        &self,
        id: u64,
    ) -> Option<Ref<'_, crate::builtins::array_buffer::BufferState>> {
        Ref::filter_map(self.roots.buffer_data.borrow(), |table| table.get(&id)).ok()
    }

    /// The state of a registered DataView, or `None`.
    pub fn dataview_state(
        &self,
        id: u64,
    ) -> Option<Ref<'_, crate::builtins::dataview::DataViewState>> {
        Ref::filter_map(self.roots.dataview_data.borrow(), |table| table.get(&id)).ok()
    }

    pub fn has_buffer(&self, id: u64) -> bool {
        self.roots.buffer_data.borrow().contains_key(&id)
    }

    /// Insert a buffer's state. Under the table's own borrow, so callers must
    /// have let go of any `buffer_state` guard.
    pub(crate) fn register_buffer(
        &self,
        id: u64,
        state: crate::builtins::array_buffer::BufferState,
    ) {
        self.roots.buffer_data.borrow_mut().insert(id, state);
    }

    /// Mutate a buffer's state in place, if it is registered.
    pub(crate) fn with_buffer_state<T>(
        &self,
        id: u64,
        write: impl FnOnce(&mut crate::builtins::array_buffer::BufferState) -> T,
    ) -> Option<T> {
        let mut table = self.roots.buffer_data.borrow_mut();
        table.get_mut(&id).map(write)
    }

    pub(crate) fn register_dataview(
        &self,
        id: u64,
        state: crate::builtins::dataview::DataViewState,
    ) {
        self.roots.dataview_data.borrow_mut().insert(id, state);
    }

    pub fn has_date(&self, id: u64) -> bool {
        self.date_data.contains_key(&id)
    }

    pub fn has_regexp(&self, id: u64) -> bool {
        self.roots.regexp_data.borrow().contains_key(&id)
    }

    pub fn has_boolean(&self, id: u64) -> bool {
        self.boolean_data.contains_key(&id)
    }

    pub fn has_number(&self, id: u64) -> bool {
        self.number_data.contains_key(&id)
    }

    pub fn has_symbol(&self, id: u64) -> bool {
        self.roots.symbol_data.borrow().contains_key(&id)
    }

    pub fn has_bigint(&self, id: u64) -> bool {
        self.roots.bigint_data.borrow().contains_key(&id)
    }

    /// The [[SymbolData]] of a Symbol wrapper, when `id` is one.
    pub(crate) fn symbol(&self, id: u64) -> Option<crux::symbol::Symbol> {
        self.roots.symbol_data.borrow().get(&id).cloned()
    }

    pub(crate) fn register_symbol(&self, id: u64, symbol: crux::symbol::Symbol) {
        self.roots.symbol_data.borrow_mut().insert(id, symbol);
    }

    /// The [[BigIntData]] of a BigInt wrapper, when `id` is one.
    pub(crate) fn bigint(&self, id: u64) -> Option<crux::BigInt> {
        self.roots.bigint_data.borrow().get(&id).cloned()
    }

    pub(crate) fn register_bigint(&self, id: u64, value: crux::BigInt) {
        self.roots.bigint_data.borrow_mut().insert(id, value);
    }

    /// The RegExp state of `id`, when the object is a RegExp. A clone, because
    /// the compiled program is `Rc`-shared and every reader wants an owned
    /// copy anyway (see the table's note).
    pub fn regexp_state(&self, id: u64) -> Option<crate::builtins::regexp::RegExpState> {
        self.roots.regexp_data.borrow().get(&id).cloned()
    }

    /// The two fields a match needs — the compiled program and the flags —
    /// without the [`Self::regexp_state`] clone, which copies the source
    /// string and its heap-allocated flag text. `test`/`exec` read the state
    /// on every call and use neither.
    pub fn regexp_program(&self, id: u64) -> Option<(std::rc::Rc<regexp::Regex>, regexp::Flags)> {
        self.roots
            .regexp_data
            .borrow()
            .get(&id)
            .map(|state| (std::rc::Rc::clone(&state.compiled), state.flags))
    }

    /// The flags of a RegExp instance, when `id` is one — a `Copy` record, so
    /// the flag getters never pay the [`Self::regexp_state`] clone.
    pub fn regexp_flags(&self, id: u64) -> Option<regexp::Flags> {
        self.roots
            .regexp_data
            .borrow()
            .get(&id)
            .map(|state| state.flags)
    }

    /// The source text of a RegExp instance, when `id` is one — the source
    /// getter needs only this, not the whole [`Self::regexp_state`] clone
    /// (which copies the heap-allocated flag text).
    pub fn regexp_source(&self, id: u64) -> Option<JsString> {
        self.roots
            .regexp_data
            .borrow()
            .get(&id)
            .map(|state| state.source.clone())
    }

    pub(crate) fn register_regexp(&self, id: u64, state: crate::builtins::regexp::RegExpState) {
        self.roots.regexp_data.borrow_mut().insert(id, state);
    }

    /// The [[RawJSON]] text of a `JSON.rawJSON` object, when `id` is one.
    pub(crate) fn raw_json_text(&self, id: u64) -> Option<JsString> {
        self.roots.raw_json_data.borrow().get(&id).cloned()
    }

    pub(crate) fn has_raw_json(&self, id: u64) -> bool {
        self.roots.raw_json_data.borrow().contains_key(&id)
    }

    pub(crate) fn register_raw_json(&self, id: u64, text: JsString) {
        self.roots.raw_json_data.borrow_mut().insert(id, text);
    }

    pub fn has_weak_map(&self, id: u64) -> bool {
        self.roots.weak_map_data.borrow().contains_key(&id)
    }

    pub fn has_weak_set(&self, id: u64) -> bool {
        self.roots.weak_set_data.borrow().contains_key(&id)
    }

    pub(crate) fn register_map(&self, id: u64, entries: MapCollection) {
        self.roots
            .map_data
            .borrow_mut()
            .insert(id, Rc::new(RefCell::new(entries)));
    }

    pub(crate) fn register_set(&self, id: u64, entries: SetCollection) {
        self.roots
            .set_data
            .borrow_mut()
            .insert(id, Rc::new(RefCell::new(entries)));
    }

    pub(crate) fn register_weak_map(&self, id: u64, entries: MapCollection) {
        self.roots
            .weak_map_data
            .borrow_mut()
            .insert(id, Rc::new(RefCell::new(entries)));
    }

    pub(crate) fn register_weak_set(&self, id: u64, entries: SetCollection) {
        self.roots
            .weak_set_data
            .borrow_mut()
            .insert(id, Rc::new(RefCell::new(entries)));
    }

    pub(crate) fn register_map_iter(&self, id: u64, record: IterRecord) {
        self.roots
            .map_iter_data
            .borrow_mut()
            .insert(id, Rc::new(RefCell::new(record)));
    }

    pub(crate) fn register_set_iter(&self, id: u64, record: IterRecord) {
        self.roots
            .set_iter_data
            .borrow_mut()
            .insert(id, Rc::new(RefCell::new(record)));
    }

    /// The leaf-inline record for `id` (Cut 34): a direct-mapped cache over
    /// the `ecma_functions` map, so a hot leaf call skips the table lookup.
    /// Invalidate every call-site record. A `LeafCallRecord`/`CertifiedInlineInfo`
    /// is trusted only while its `code_gen` matches the run's `leaf_gen`, so this
    /// sends the next call through the probe — which is the only route back into
    /// `JitCache::lookup` for a body reached from compiled code. The inliner's
    /// re-specialization trigger uses it so the body it just marked for a rebuild
    /// is actually rebuilt.
    pub(crate) fn bump_leaf_gen(&mut self) {
        self.leaf_gen = self.leaf_gen.wrapping_add(1);
    }

    /// A miss resolves from the map and caches the entry (only for a
    /// leaf-inlineable function); function ids are never reused, so a hit
    /// needs no generation check.
    ///
    /// The entry is handed back by value: the cache lives behind the roots'
    /// `RefCell`, so no borrow of it may escape into the caller (which runs a
    /// body that allocates). The clone is one `Rc` bump plus a copied handle —
    /// the callers cloned the same fields out of the borrowed entry before.
    ///
    /// The hit path costs one `RefCell` borrow per leaf call. Splitting the
    /// fill path out (and marking it cold) measured *slower* — 11% against the
    /// baseline on a closure-call loop, versus 8% for this shape — so the
    /// branch stays in one function.
    pub(crate) fn leaf_lookup(&mut self, id: u64) -> Option<crate::ir::LeafEntry> {
        let index = id.wrapping_mul(0x9E37_79B9_7F4A_7C15) as usize & (crate::ir::LEAF_CACHE - 1);
        let cached = {
            let cells = self.roots.leaf_cache.borrow();
            match cells[index].as_ref() {
                // A cached `None` is a body known not to be leaf-inlineable;
                // the outer `Some(entry)` tells the two apart from a cold cell.
                Some((cached_id, verdict)) if *cached_id == id => match verdict {
                    Some(entry) => Some(Some(entry.clone())),
                    None => Some(None),
                },
                _ => None,
            }
        };
        if let Some(hit) = cached {
            return hit;
        }
        // The record guard stays inside this block: the cache write below is
        // an allocation-free store, but a guard is never worth extending.
        let (ir, strict, environment, construct_inline) = {
            let data = self.ecma_function(&id)?;
            if !data.leaf_inline {
                drop(data);
                self.roots.leaf_cache.borrow_mut()[index] = Some((id, None));
                return None;
            }
            let ir = data.ir.clone().expect("leaf_inline implies a compiled ir");
            let environment = if ir.leaf_uses_env {
                Some(data.environment)
            } else {
                None
            };
            (ir, data.strict, environment, data.construct_inline)
        };
        let entry = crate::ir::LeafEntry {
            ir,
            strict,
            environment,
            // Cut 35 slice 15: the `Construct` step shares this cache,
            // so the construct-inline verdict rides along.
            construct_inline,
        };
        self.roots.leaf_cache.borrow_mut()[index] = Some((id, Some(entry.clone())));
        Some(entry)
    }

    /// The same-stack record for `id`: a direct-mapped cache over the
    /// `ecma_functions` map, so the interpreter's withdrawn-call lane skips a
    /// HashMap lookup per call (the same shape as [`Self::leaf_lookup`]). A
    /// miss resolves the record and caches it only when the body passes every
    /// gate the lane needs, so a hit is the whole verdict; ids are never
    /// reused, so a hit needs no generation check.
    pub(crate) fn same_stack_lookup(&mut self, id: u64) -> Option<crate::ir::SameStackEntry> {
        let index =
            id.wrapping_mul(0x9E37_79B9_7F4A_7C15) as usize & (crate::ir::SAME_STACK_CACHE - 1);
        let cached = {
            let cells = self.roots.same_stack_cache.borrow();
            match cells[index].as_ref() {
                Some((cached_id, entry)) if *cached_id == id => Some(entry.clone()),
                _ => None,
            }
        };
        if let Some(entry) = cached {
            return Some(entry);
        }
        let (ir, environment, realm, strict, parse_text) = {
            let data = self.ecma_function(&id)?;
            // Resumable and class-machinery bodies keep the pooled funnel,
            // which owns the iterator/promise and field-initializer context
            // handling.
            if data.is_generator
                || data.is_async
                || data.is_class_constructor
                || data.class_field_initializer
            {
                return None;
            }
            let ir = data.ir.clone()?;
            if !ir.same_stack_eligible() {
                return None;
            }
            (
                ir,
                data.environment,
                data.realm,
                data.strict,
                data.parse_text().cloned(),
            )
        };
        let entry = crate::ir::SameStackEntry {
            ir,
            environment,
            realm,
            strict,
            parse_text,
        };
        self.roots.same_stack_cache.borrow_mut()[index] = Some((id, entry.clone()));
        Some(entry)
    }

    /// The enumerable own string keys of `object`, as ready-made values: a
    /// direct-mapped cache over the property vector, so `Object.keys` on a
    /// stable object allocates only its result array.
    ///
    /// `None` means "not cacheable" — the object's key set is not its stored
    /// property vector (`own_string_props` refuses every exotic kind: a proxy,
    /// a typed array, a module namespace, an array, a string wrapper, a host
    /// object), and those keep the exact per-kind path.
    ///
    /// `Object.keys` is the caller this exists for, and it is the one caller
    /// the cache is sound for: `EnumerableOwnProperties` re-reads each
    /// descriptor because a getter for an earlier key may hide a later one,
    /// but reading *keys* runs no user code at all, so nothing can mutate the
    /// object between the validation and the array build. `values`/`entries`
    /// run getters and must keep re-reading enumerability per key.
    ///
    /// A fresh object can never hit the identity cell, so the shape cell
    /// (`described_shape_map`) is probed next: the key list is a function of the
    /// live map, and the boxed strings are immutable, so one build serves every
    /// object on that shape.
    pub(crate) fn enumerable_key_values(
        &mut self,
        object: &Handle<crux::object::JsObject>,
    ) -> Option<std::rc::Rc<[Value]>> {
        let id = object.id();
        let generation = object.generation();
        let index =
            id.wrapping_mul(0x9E37_79B9_7F4A_7C15) as usize & (crate::ir::ENUM_KEY_CELLS - 1);
        {
            let cells = self.roots.enum_key_cells.borrow();
            if let Some(cell) = cells[index].as_ref()
                && cell.id == id
                && cell.generation == generation
            {
                return Some(cell.keys.clone());
            }
        }
        let shape_map = crate::ir::described_shape_map(object);
        if let Some(map_id) = shape_map {
            let slot = map_id as usize & (crate::ir::ENUM_KEY_CELLS - 1);
            let cached = {
                let cells = self.roots.enum_key_shape_cells.borrow();
                match cells[slot].as_ref() {
                    Some(cell) if cell.map_id == map_id => Some(cell.keys.clone()),
                    _ => None,
                }
            };
            if let Some(keys) = cached {
                // Front the identity cell too: the next call on THIS object is
                // then one id + generation compare.
                self.roots.enum_key_cells.borrow_mut()[index] = Some(crate::ir::EnumKeyCell {
                    id,
                    generation,
                    keys: keys.clone(),
                });
                return Some(keys);
            }
        }
        let props = object.own_string_props()?;
        // The newly boxed keys accumulate in a local `Vec` the precise
        // collector cannot see while the next `atom_string_value` allocates;
        // root each and suppress the window.
        let mut roots = crux::heap::RootScope::new();
        let mut keys: Vec<Value> = Vec::new();
        for (key, enumerable) in props {
            if let crux::property::PropertyKey::String(id) = key
                && enumerable
            {
                let value = self.atom_string_value(id);
                roots.root_value(value);
                keys.push(value);
            }
        }
        let keys: std::rc::Rc<[Value]> = keys.into();
        if let Some(map_id) = shape_map {
            let slot = map_id as usize & (crate::ir::ENUM_KEY_CELLS - 1);
            self.roots.enum_key_shape_cells.borrow_mut()[slot] =
                Some(crate::ir::EnumKeyShapeCell {
                    map_id,
                    keys: keys.clone(),
                });
        }
        self.roots.enum_key_cells.borrow_mut()[index] = Some(crate::ir::EnumKeyCell {
            id,
            generation,
            keys: keys.clone(),
        });
        Some(keys)
    }

    /// The direct-mapped builtin-call verdict for `id`: a probe that fills from
    /// the thread-local `BUILTIN_HANDLERS` and the agent's
    /// `builtin_dispatch_cache` on a miss, so a warm builtin call skips both
    /// hashes. Registrations complete at realm bootstrap and the dispatch memo
    /// only ever gains ids for `FunctionKind::Builtin` functions, so a fill is
    /// final. An id matching NEITHER source is not cached: it may be a builtin
    /// whose dispatch verdict `call_inner` has not memoized yet (the first
    /// general call fills it), so a later call must re-probe.
    pub(crate) fn builtin_call_lookup(
        &mut self,
        id: u64,
        is_native: bool,
        is_resolver: bool,
    ) -> crate::function::BuiltinCall {
        let index = id.wrapping_mul(0x9E37_79B9_7F4A_7C15) as usize
            & (crate::ir::BUILTIN_HANDLER_CELLS - 1);
        if let Some((cached_id, call)) = self.builtin_call_cells[index]
            && cached_id == id
        {
            return call;
        }
        // A resolver's verdict is final for the box's life, like a registered
        // handler's: `set_resolver` runs once at creation, and a resolver's id
        // is never reused. Checking it first keeps a fresh resolver id off the
        // registry probe and the dispatch memo below. A host callback's
        // re-entrancy is likewise a property the embedding boundary records
        // once per function (`mark_host_reentrant`); an engine-defined built-in
        // is never marked. Folding the bit into the cached verdict keeps the
        // per-call cost a cell hit — the registry is read only when the verdict
        // is first computed.
        let call = if is_resolver && crate::function::resolver_inplace() {
            crate::function::BuiltinCall::Resolver
        } else if let Some(handler) = crate::function::builtin_handler(id) {
            crate::function::BuiltinCall::Handler {
                handler,
                reentrant: crate::function::host_reentrant(id),
            }
        } else if let Some(verdict) = self.builtin_dispatch_cache.get(&id) {
            if *verdict == 0 && is_native {
                crate::function::BuiltinCall::Native {
                    reentrant: crate::function::host_reentrant(id),
                }
            } else {
                crate::function::BuiltinCall::Other
            }
        } else {
            // An unregistered id — an `EcmaScript` body's — is `Other`, and
            // caching that verdict is what keeps the miss path (a thread-local
            // registry probe, a `RefCell` and a SipHash over the id) off the
            // hot non-leaf call. The cell is direct-mapped on a hash of the id,
            // so a collision evicts, exactly as for a builtin's verdict.
            crate::function::BuiltinCall::Other
        };
        self.builtin_call_cells[index] = Some((id, call));
        call
    }

    /// The registered agent-dependent builtin CONSTRUCT handler for `id` (the
    /// construct-side mirror of `builtin_handler_lookup`): a direct-mapped
    /// probe that fills from the thread-local `CONSTRUCT_HANDLERS` on a miss.
    pub(crate) fn builtin_ctor_lookup(&mut self, id: u64) -> Option<crate::function::BuiltinCtor> {
        let index = id.wrapping_mul(0x9E37_79B9_7F4A_7C15) as usize
            & (crate::ir::BUILTIN_HANDLER_CELLS - 1);
        let slot = &mut self.builtin_ctor_cells[index];
        if let Some((cached_id, ctor)) = slot
            && *cached_id == id
        {
            return Some(*ctor);
        }
        let ctor = crate::function::builtin_ctor(id)?;
        *slot = Some((id, ctor));
        Some(ctor)
    }

    /// spec 9.7.1 AgentSignifier.
    pub fn agent_signifier(&self) -> u64 {
        self.signifier
    }

    /// spec 9.7.2 AgentCanSuspend: false because [[CanBlock]] is false.
    pub fn agent_can_suspend(&self) -> bool {
        self.can_block
    }

    /// InitializeHostDefinedRealm (spec 9.3.4) and push the bootstrap
    /// execution context.
    pub fn initialize_host_defined_realm(&mut self) -> Result<Handle<Realm>, JsError> {
        self.initialize_host_defined_realm_with_global(None)
    }

    /// The same, for a realm whose global object is a host-defined exotic
    /// (`crux::host::HostOps`) — the seam V8 handler objects use.
    pub fn initialize_host_defined_realm_with_global(
        &mut self,
        global_ops: Option<std::rc::Rc<dyn crux::host::HostOps>>,
    ) -> Result<Handle<Realm>, JsError> {
        // Register as a live GC root before the bootstrap allocates the realm
        // boxes: an agent that holds a realm but has not yet entered a
        // `with_agent` window (the embedding created it and will evaluate it
        // later) would otherwise be invisible to a sibling's collection.
        live_agent_entered(self as *mut Agent as *mut ());
        let realm = initialize_host_defined_realm_with_global(self, global_ops)?;
        self.push_bootstrap_context(realm);
        Ok(realm)
    }

    /// Push the initial execution context created in
    /// InitializeHostDefinedRealm: Function and ScriptOrModule are null.
    pub fn push_bootstrap_context(&mut self, realm: Handle<Realm>) {
        let global_env = realm.global_env;
        self.roots.execution_context_stack.push(ExecutionContext {
            function: None,
            realm,
            script_or_module: None,
            lexical_environment: global_env,
            variable_environment: global_env,
            private_environment: None,
            source: None,
            annex_b_hoistable: Default::default(),
            arguments_state: Default::default(),
            position: None,
        });
    }

    /// Pop the context [`push_bootstrap_context`](Self::push_bootstrap_context)
    /// pushed. A host that brackets a script evaluation with a bootstrap
    /// context needs this to unwind it, and the stack is in `roots`.
    pub fn pop_bootstrap_context(&self) {
        self.roots.execution_context_stack.pop();
    }

    /// The first Realm Record this agent created. A host that owns one context
    /// per agent (the flat C surface does) gets that context's realm, and one
    /// answer does not depend on which execution context happens to be running.
    pub fn first_realm(&self) -> Option<Handle<Realm>> {
        self.roots.realms.borrow().first().copied()
    }

    /// The boxed value for an atom's string. `SetFunctionName` (an assignment's
    /// NamedEvaluation) and object-literal naming spell the same name at every
    /// evaluation of a site, and each one boxed a fresh `JsString` for it — one
    /// allocation per named closure.
    ///
    /// The cell holds the box, so it is traced like any other cached value; a
    /// collision simply drops the old entry (the box stays alive while anything
    /// else references it).
    pub(crate) fn atom_string_value(&self, atom: crux::AtomId) -> Value {
        #[cfg(target_pointer_width = "64")]
        const MUL: usize = 0x9E37_79B9_7F4A_7C15;
        #[cfg(target_pointer_width = "32")]
        const MUL: usize = 0x9E37_79B9;
        let index = (atom as usize).wrapping_mul(MUL) & (crate::ir::ATOM_STRING_CELLS - 1);
        let cell = &self.roots.atom_string_cells[index];
        if let Some((cached, value)) = cell.get()
            && cached == atom
        {
            return value;
        }
        let value = Value::String(Handle::new(crux::lookup(atom)));
        cell.set(Some((atom, value)));
        value
    }

    /// The boxed value for a string literal's text, cached for the agent.
    ///
    /// The text lives in the AST as `Arc<[u16]>` — plain data released with the
    /// program — not in the atom table, which a long-lived process would
    /// accumulate forever. The `Arc` also lets the box *share* the text instead
    /// of copying it, so the only thing a run adds is one GC box.
    ///
    /// The probe is a length-independent fingerprint then the `Arc` pointer; the
    /// cell holds a clone, so a matching pointer cannot be a reused address and
    /// the content need not be compared. Retention is bounded by a byte budget:
    /// text that would overflow it is boxed per evaluation (still sharing the
    /// text, so that path is cheap too).
    pub(crate) fn literal_string_value(&self, units: &Arc<[u16]>) -> Value {
        let fingerprint = crate::expr::literal_fingerprint(units);
        let index = (fingerprint as usize) & (crate::expr::LITERAL_STRING_CELLS - 1);
        let cell = &self.roots.literal_string_cells[index];
        if let Some((cached, key, value)) = cell.borrow().as_ref()
            && *cached == fingerprint
            && key.as_ptr() == units.as_ptr()
        {
            return *value;
        }
        let value = Value::String(Handle::new(JsString::from_arc(units.clone())));
        let held = self.roots.literal_string_units.get();
        let replaced = cell.borrow().as_ref().map_or(0, |(_, key, _)| key.len());
        let after = held.saturating_sub(replaced) + units.len();
        if after * 2 <= crate::expr::LITERAL_CACHE_BUDGET_BYTES {
            *cell.borrow_mut() = Some((fingerprint, units.clone(), value));
            self.roots.literal_string_units.set(after);
        }
        value
    }

    /// The boxed empty string, shared by every `Value` that spells `""`: an
    /// anonymous function's `name` is the common one, and a closure creation
    /// boxed a fresh copy of it.
    pub(crate) fn empty_string_value(&self) -> Value {
        if let Some(cached) = self.roots.empty_string.get() {
            return cached;
        }
        let boxed = Value::String(Handle::new(crux::JsString::from_utf8("")));
        self.roots.empty_string.set(Some(boxed));
        boxed
    }

    /// The boxed `typeof` result for `value` (spec 13.5.3.2), from this
    /// agent's cache. `typeof` answers one of eight constant strings, so the
    /// box is created once per agent rather than once per evaluation; the
    /// cached values are traced through [`AgentRoots`] like any other root.
    pub(crate) fn type_of_value(&self, value: &Value) -> Value {
        let kind = crux::value::type_of_kind(value);
        if let Some(cached) = self.roots.type_strings.borrow()[kind.index()] {
            return cached;
        }
        // Boxed outside the borrow: `Handle::new` may collect under
        // `--gc-stress`, and the trace would re-enter the same `RefCell`. The
        // fresh box is the collection's own extra root, so it survives.
        let boxed = Value::String(Handle::new(crux::JsString::from_utf8(kind.name())));
        self.roots.type_strings.borrow_mut()[kind.index()] = Some(boxed);
        boxed
    }

    /// The current Realm Record (the Realm component of the running context).
    pub fn current_realm(&self) -> Result<Handle<Realm>, JsError> {
        // A running execution context wins, as its own context wins in V8's
        // `GetCurrentContext`; with none running — the drain runs a job with
        // no context of its own — the realm the job was enqueued for is what
        // remains.
        if let Some(context) = self.roots.execution_context_stack.last() {
            return Ok(context.realm);
        }
        if let Some(realm) = self.roots.entered_realm.get() {
            return Ok(realm);
        }
        Err(JsError::new(
            ErrorKind::ReferenceError,
            "No running execution context".into(),
        ))
    }

    /// The Promise Record of `promise`, when the object is a promise (spec
    /// 27.2.1). The record is the object's own payload, so this is a match on
    /// its kind rather than a table lookup: it cannot go stale, nothing has to
    /// reap it, and no identity table has to be traced.
    pub fn promise_data(
        &self,
        promise: &Handle<crux::object::JsObject>,
    ) -> Option<Handle<crux::heap::GcCell<crate::promise::PromiseData>>> {
        match &promise.kind {
            crux::object::ObjectKind::Promise(data) => Some(*data),
            _ => None,
        }
    }

    /// Whether `object` is a promise (it carries a Promise Record).
    pub fn is_promise_object(&self, object: &Handle<crux::object::JsObject>) -> bool {
        self.promise_data(object).is_some()
    }

    /// Whether `id` names a generator object (the engine keys each one's
    /// suspended state by object identity).
    pub fn is_generator_object(&self, id: u64) -> bool {
        self.roots.generators.borrow().contains_key(&id)
    }

    /// HostEnqueueGenericJob (spec 9.5.3): schedule a job without additional
    /// constraints such as priority.
    /// The host's current async-context id.
    pub fn current_async_context(&self) -> usize {
        self.async_context
    }

    /// Set the host's current async-context id, returning the previous one.
    pub fn set_async_context(&mut self, context: usize) -> usize {
        let previous = self.async_context;
        self.async_context = context;
        previous
    }

    pub fn enqueue_generic_job(
        &mut self,
        realm: Option<Handle<Realm>>,
        closure: impl FnOnce(&mut Agent) -> Result<Value, JsError> + 'static,
    ) {
        let context = self.async_context;
        self.roots
            .generic_jobs
            .borrow_mut()
            .push_back(Job::new(realm, closure).with_async_context(context));
    }

    /// HostEnqueuePromiseJob (spec 9.5.4): schedule a job at promise
    /// priority. Jobs run in the order their enqueues happened.
    pub fn enqueue_promise_job(
        &mut self,
        realm: Option<Handle<Realm>>,
        closure: impl FnOnce(&mut Agent) -> Result<Value, JsError> + 'static,
    ) {
        let context = self.async_context;
        self.enqueue_promise_job_with_context(realm, context, closure);
    }

    /// HostEnqueuePromiseJob with an explicit async-context id (promise
    /// reactions use the source promise's creation context).
    pub fn enqueue_promise_job_with_context(
        &mut self,
        realm: Option<Handle<Realm>>,
        async_context: usize,
        closure: impl FnOnce(&mut Agent) -> Result<Value, JsError> + 'static,
    ) {
        // A host that owns the queue gets the job instead. The engine keeps it
        // alive (traced, and its closure region scanned) until the host runs it
        // through `run_host_job`, so a job held across a turn or a collection is
        // not swept.
        if self
            .host_hooks
            .as_ref()
            .is_some_and(|hooks| hooks.takes_promise_jobs())
        {
            let job = Job::new(realm, closure).with_async_context(async_context);
            let token = {
                let mut free = self.roots.host_job_free.borrow_mut();
                let mut slots = self.roots.host_jobs.borrow_mut();
                match free.pop() {
                    Some(slot) => {
                        slots[slot] = Some(job);
                        slot
                    }
                    None => {
                        slots.push(Some(job));
                        slots.len() - 1
                    }
                }
            };
            if let Some(hooks) = &self.host_hooks {
                hooks.enqueue_promise_job(realm.as_deref(), token as u64);
            }
            return;
        }
        // A realm the host gave its own queue sends its jobs there, so the host
        // drains them itself. A queue the host released, or an id nothing
        // knows, falls back to the default queue rather than dropping the job.
        let queue_id = realm
            .and_then(|realm| realm.microtask_queue.get())
            .map(|id| id as usize);
        if let Some(queue_id) = queue_id
            && let Some(queue) = self
                .roots
                .microtask_queues
                .borrow_mut()
                .get_mut(queue_id)
                .and_then(Option::as_mut)
        {
            queue
                .jobs
                .push_back(Job::new(realm, closure).with_async_context(async_context));
            return;
        }
        self.roots
            .promise_jobs
            .borrow_mut()
            .push_back(Job::new(realm, closure).with_async_context(async_context));
    }

    /// Make a microtask queue the host drains itself (`v8::MicrotaskQueue::new`).
    ///
    /// The id answers what a context attaches with
    /// (`v8::ContextOptions::microtask_queue`) and what `PerformCheckpoint`
    /// drains. Ids are never reused, so a released one stays a no-op.
    pub fn new_microtask_queue(&mut self, policy: crate::api::MicrotasksPolicy) -> u32 {
        let mut queues = self.roots.microtask_queues.borrow_mut();
        let id = queues.len() as u32;
        queues.push(Some(MicrotaskQueue {
            policy,
            jobs: VecDeque::new(),
        }));
        id
    }

    /// Release a host's queue, which is what dropping its `v8::MicrotaskQueue`
    /// does: what the queue still holds is dropped, and its id goes quiet (its
    /// realm's later jobs then take the default queue).
    pub fn release_microtask_queue(&mut self, id: u32) {
        let mut queues = self.roots.microtask_queues.borrow_mut();
        if let Some(slot) = queues.get_mut(id as usize) {
            *slot = None;
        }
    }

    /// Run one queue's jobs to completion (`MicrotaskQueue::PerformCheckpoint`).
    ///
    /// Only that queue: the default queue and the other host queues are
    /// untouched, and work the jobs enqueue for the same realm comes back to
    /// this queue.
    pub fn run_microtask_queue(&mut self, id: u32) -> Result<(), JsError> {
        crux::function::with_agent(self as *mut Agent as *mut (), || {
            crux::heap::reset_allocation_budget();
            self.run_host_finalizers();
            loop {
                let Some(job) = self.next_microtask_queue_job(id) else {
                    break;
                };
                self.run_job(job)?;
            }
            self.maybe_collect();
            Ok(())
        })
    }

    /// The next job in queue `id`, if the host has not released it.
    fn next_microtask_queue_job(&mut self, id: u32) -> Option<Job> {
        self.roots
            .microtask_queues
            .borrow_mut()
            .get_mut(id as usize)
            .and_then(Option::as_mut)
            .and_then(|queue| queue.jobs.pop_front())
    }

    /// The next job in an `Auto` host queue, if any.
    ///
    /// The isolate's own drain runs those too, because that is what `Auto`
    /// means; an `Explicit` queue is only ever drained by its own
    /// `PerformCheckpoint`.
    fn next_auto_microtask_queue_job(&mut self) -> Option<Job> {
        let mut queues = self.roots.microtask_queues.borrow_mut();
        for slot in queues.iter_mut() {
            if let Some(queue) = slot
                && queue.policy == crate::api::MicrotasksPolicy::Auto
                && let Some(job) = queue.jobs.pop_front()
            {
                return Some(job);
            }
        }
        None
    }

    /// HostEnqueueTimeoutJob (spec 9.5.5): schedule a job to run after at
    /// least `milliseconds` milliseconds.
    pub fn enqueue_timeout_job(
        &mut self,
        realm: Option<Handle<Realm>>,
        milliseconds: u64,
        closure: impl FnOnce(&mut Agent) -> Result<Value, JsError> + 'static,
    ) {
        // The deadline is host-monotonic nanoseconds (`crate::time`), so
        // scheduling works on targets whose std clock is unsupported.
        let deadline =
            crate::time::monotonic_nanos().saturating_add(milliseconds.saturating_mul(1_000_000));
        let context = self.async_context;
        self.roots.timeout_jobs.borrow_mut().push_back((
            deadline,
            Job::new(realm, closure).with_async_context(context),
        ));
    }

    /// RunJobs: drain the job queues — promise jobs first (FIFO), then due
    /// timeouts, then generic jobs — until nothing runnable remains.
    pub fn run_jobs(&mut self) -> Result<(), JsError> {
        crux::function::with_agent(self as *mut Agent as *mut (), || self.run_jobs_inner())
    }

    /// Run the host callbacks the collections since the last drain queued: the
    /// host finalizers (`crux::host`) and the weak-handle death callbacks
    /// (`crux::heap`) — the two things a collection has to tell a host, both
    /// deferred for the same reason.
    ///
    /// The sweep never runs host code itself — it runs mid-collection with the
    /// heap borrowed, and a callback may allocate or run JS — so this is the
    /// drain, and it happens outside a collection. A host that never asks
    /// is covered too: an outermost [`crate::api::Context`] entry drains here as
    /// well as doing so at the top of every job drain.
    pub(crate) fn run_host_finalizers(&mut self) {
        // `EmbedderRootsHandler::ResetRoot` first: the engine has already
        // dropped these roots, and the host clears the C++ handle that owned
        // each one before any weak callback observes the world.
        for callback in crux::heap::take_pending_traced_resets() {
            callback();
        }
        for (behaviour, object_id) in crux::host::take_pending_finalizers() {
            behaviour.finalize(object_id);
        }
        for callback in crux::heap::take_pending_weak_callbacks() {
            callback();
        }
        // A guaranteed finalizer registered from inside its own first pass: the
        // sweep had already taken the ones it queued, so this is the only place
        // the late registrations can run.
        for callback in crux::heap::take_late_second_pass_callbacks() {
            callback();
        }
        // The guaranteed pass, after every first pass: a first pass that cleared
        // its handle cannot cancel it (`SetSecondPassCallback`).
        for callback in crux::heap::take_pending_weak_second_pass_callbacks() {
            callback();
        }
    }

    fn run_jobs_inner(&mut self) -> Result<(), JsError> {
        // GC-5: the job drain is a fresh execution unit — the safe-point
        // allocation budget must not leak in from the previous script/job.
        crux::heap::reset_allocation_budget();
        // The post-collection drain, host bookkeeping first: a host finalizer
        // may itself enqueue a cleanup job or a promise job, and it is the
        // host's own release path rather than a JavaScript observer of one.
        self.run_host_finalizers();
        // GC-4: promote the FinalizationRegistry cleanup jobs enqueued by the
        // collector's compaction hook into the generic queue (the hook runs
        // with `&self` and cannot touch the queues directly).
        self.roots
            .generic_jobs
            .borrow_mut()
            .extend(self.roots.pending_cleanup_jobs.borrow_mut().drain(..));
        loop {
            let next = self.roots.promise_jobs.borrow_mut().pop_front();
            if let Some(job) = next {
                self.run_job(job)?;
                continue;
            }
            // Only read the deadline clock when a timer is actually queued
            // (on wasm32-unknown-unknown it is a host import).
            let due = {
                let jobs = self.roots.timeout_jobs.borrow();
                if jobs.is_empty() {
                    None
                } else {
                    let now = crate::time::monotonic_nanos();
                    jobs.iter().position(|(deadline, _)| *deadline <= now)
                }
            };
            if let Some(index) = due {
                let job = self.roots.timeout_jobs.borrow_mut().remove(index);
                if let Some((_, job)) = job {
                    self.run_job(job)?;
                    continue;
                }
            }
            let next = self.roots.generic_jobs.borrow_mut().pop_front();
            if let Some(job) = next {
                self.run_job(job)?;
                continue;
            }
            if let Some(job) = self.next_auto_microtask_queue_job() {
                self.run_job(job)?;
                continue;
            }
            break;
        }
        // GC-1 slice 3: the queue drain is a quiescent point (no job
        // closures hold values); a threshold-triggered collection here is
        // safe and bounds the cycle leaks.
        self.maybe_collect();
        Ok(())
    }

    fn run_job(&mut self, job: Job) -> Result<Value, JsError> {
        // GC-2: root the running closure's captures while it executes (see
        // `trace_roots`).
        let region = job.closure_region();
        RUNNING_JOB_REGION.with(|slot| *slot.borrow_mut() = Some(region));
        // The job runs in its own realm (spec 9.5.4): enter it for the closure,
        // so engine hooks that ask for the current realm answer one rather than
        // failing while a job is in flight. The creation realm follows it, so an
        // object a job builds belongs to the realm the job was enqueued for.
        let previous = self.roots.entered_realm.get();
        self.roots.entered_realm.set(job.realm);
        let previous_async_context = self.async_context;
        self.async_context = job.async_context;
        let previous_creation_realm =
            crux::object::set_current_realm(job.realm.map_or(0, |realm| realm.signifier));
        let result = (job.closure)(self);
        crux::object::set_current_realm(previous_creation_realm);
        self.async_context = previous_async_context;
        self.roots.entered_realm.set(previous);
        RUNNING_JOB_REGION.with(|slot| *slot.borrow_mut() = None);
        // GC-4: the job ended — its KeepDuringJob set is no longer needed.
        self.roots.kept_during_job.borrow_mut().clear();
        result
    }

    pub fn job_queues_empty(&self) -> bool {
        self.roots.promise_jobs.borrow().is_empty()
            && self.roots.generic_jobs.borrow().is_empty()
            && self.roots.timeout_jobs.borrow().is_empty()
    }

    /// Whether the host still holds a promise job it has not run. Engine-queue
    /// jobs are not counted here; this answers for the host's own slots.
    pub fn host_jobs_empty(&self) -> bool {
        self.roots.host_jobs.borrow().iter().all(Option::is_none)
    }

    /// Run the promise job a host took with `HostEnqueuePromiseJob`, by the
    /// token it was handed, and free its slot. `None` means the token names no
    /// waiting job (already run, or never this agent's). A job runs once.
    pub fn run_host_job(&mut self, token: usize) -> Option<Result<Value, JsError>> {
        let job = {
            let mut slots = self.roots.host_jobs.borrow_mut();
            slots.get_mut(token)?.take()?
        };
        self.roots.host_job_free.borrow_mut().push(token);
        Some(crux::function::with_agent(
            self as *mut Agent as *mut (),
            || {
                crux::heap::reset_allocation_budget();
                self.run_host_finalizers();
                let result = self.run_job(job);
                // The job drain is a safe quiescent point, as in `run_jobs_inner`.
                self.maybe_collect();
                result
            },
        ))
    }

    /// Finish a dynamic import a host answered with
    /// `DynamicImportAnswer::Pending`: link, evaluate and namespace `module`, and
    /// settle the import's capability. Run at the top level (not inside an
    /// engine borrow), so it takes `&mut self`. A token the host never registered
    /// is a no-op.
    pub fn finish_dynamic_import(
        &mut self,
        token: u64,
        module: Handle<crate::module::SourceTextModule>,
    ) -> Result<(), JsError> {
        let Some(pending) = self
            .roots
            .pending_dynamic_imports
            .borrow_mut()
            .remove(&token)
        else {
            return Ok(());
        };
        self.push_bootstrap_context(pending.realm);
        let result = crate::module::complete_dynamic_import(
            self,
            &module,
            pending.phase,
            &pending.capability.resolve,
            &pending.capability.reject,
        );
        self.pop_bootstrap_context();
        if let Err(error) = result {
            let rejection = crate::promise::error_value(self, &error);
            crate::function::call(
                self,
                &pending.capability.reject,
                Value::Undefined,
                &[rejection],
            )?;
        }
        Ok(())
    }

    /// Reject a dynamic import a host answered with
    /// `DynamicImportAnswer::Pending` when the host could not load the module.
    /// The import's capability is rejected with `reason` and the token is
    /// forgotten. Run at the top level (not inside an engine borrow), so it takes
    /// `&mut self`. A token the host never registered is a no-op.
    pub fn reject_dynamic_import(&mut self, token: u64, reason: Value) -> Result<(), JsError> {
        let Some(pending) = self
            .roots
            .pending_dynamic_imports
            .borrow_mut()
            .remove(&token)
        else {
            return Ok(());
        };
        self.push_bootstrap_context(pending.realm);
        let result = crate::function::call(
            self,
            &pending.capability.reject,
            Value::Undefined,
            &[reason],
        );
        self.pop_bootstrap_context();
        result.map(|_| ())
    }

    /// Nanoseconds until the earliest queued timeout is due (0 when a job is
    /// already due), or `None` when no timeout jobs are queued. Hosts use it
    /// to schedule the drain that lets engine timers progress.
    pub fn next_timeout_delay_ns(&self) -> Option<u64> {
        let now = crate::time::monotonic_nanos();
        self.roots
            .timeout_jobs
            .borrow()
            .iter()
            .map(|(deadline, _)| *deadline)
            .min()
            .map(|deadline| deadline.saturating_sub(now))
    }

    /// Parse and evaluate a Script (spec 16.1.4-16.1.6) in the current
    /// realm, returning the script's completion value.
    pub fn run_script(&mut self, source: &str) -> Result<Value, JsError> {
        self.run_script_named(source, None)
    }

    /// Like [`Agent::run_script`], for a script the host named: `name` is the
    /// script's resource name, which a host's dynamic-import callback is handed
    /// as the referrer of an `import()` written in this script.
    pub fn run_script_named(
        &mut self,
        source: &str,
        name: Option<JsString>,
    ) -> Result<Value, JsError> {
        self.run_script_mode(source, None, name)
    }

    /// Set the JSX configuration used for subsequent module parses and
    /// `compile_module` calls; `None` disables JSX.
    pub fn set_jsx_config(&mut self, config: Option<parser::JsxConfig>) {
        self.jsx_config = config;
    }

    /// The JSX configuration currently set on this agent.
    pub fn jsx_config(&self) -> Option<&parser::JsxConfig> {
        self.jsx_config.as_ref()
    }

    /// Like [`Agent::run_script`], parsing with the JSX extension enabled:
    /// JSX elements desugar to `rlx.h(...)` calls at parse time.
    pub fn run_script_jsx(&mut self, source: &str) -> Result<Value, JsError> {
        let config = parser::JsxConfig::rlx();
        self.run_script_with_jsx(source, &config)
    }

    /// Like [`Agent::run_script_jsx`], with a caller-supplied JSX lowering
    /// configuration (for example a classic `React.createElement` factory).
    pub fn run_script_with_jsx(
        &mut self,
        source: &str,
        config: &parser::JsxConfig,
    ) -> Result<Value, JsError> {
        self.run_script_mode(source, Some(config), None)
    }

    fn run_script_mode(
        &mut self,
        source: &str,
        jsx: Option<&parser::JsxConfig>,
        name: Option<JsString>,
    ) -> Result<Value, JsError> {
        self.run_script_boundary(|agent| {
            let realm = agent.current_realm()?;
            if let Some(config) = jsx {
                crate::script::parse_script_with_jsx(source, realm, name, config)
            } else {
                crate::script::parse_script(source, realm, name)
            }
        })
    }

    /// Run a program the host already parsed (a [`CompiledScript`]), so a run
    /// costs no lexing or parsing. The program is plain data — atoms, spans, and
    /// interned text — which is why it can be handed over from the thread that
    /// parsed it.
    ///
    /// [`CompiledScript`]: crate::embed::CompiledScript
    pub fn run_parsed_script(
        &mut self,
        code: syntax::ast::Program,
        source: &str,
        name: Option<JsString>,
    ) -> Result<Value, JsError> {
        self.run_script_boundary(|agent| {
            let realm = agent.current_realm()?;
            // A run is a fresh site space for the template-object cache, exactly
            // as a re-parse would be: two runs of one artifact keep the current
            // behaviour rather than sharing template objects.
            crate::expr::bump_template_parse_generation();
            Ok(Handle::new(crate::script::ScriptRecord {
                realm,
                code,
                source: JsString::from_utf8(source),
                name,
                jsx: None,
            }))
        })
    }

    /// The script-boundary work every run shares: the allocation budget and the
    /// dead-function queues are per-script, and a quiescent boundary may collect.
    fn run_script_boundary<F>(&mut self, build: F) -> Result<Value, JsError>
    where
        F: FnOnce(&mut Agent) -> Result<Handle<crate::script::ScriptRecord>, JsError>,
    {
        crux::function::with_agent(self as *mut Agent as *mut (), || {
            // GC-5: a fresh script is a fresh execution unit — the safe-point
            // allocation budget must not leak in from the previous script.
            crux::heap::reset_allocation_budget();
            // Release the records of closures a previous script's boundary
            // collection swept (the death queue is drained at every run
            // entry and collection trigger).
            self.reap_dead_functions();
            self.reap_dead_wrappers();
            let script = build(self)?;
            let result = crate::script::script_evaluation(self, &script);
            // GC-1 slice 3: a script boundary with no pending jobs is a
            // quiescent point — every live value is reachable from the
            // traced agent roots or the native stack, so a threshold-
            // triggered collection there cannot free a box a queued job
            // closure (opaque to tracing) still captures.
            //
            // The completion value is a Rust local until the caller stores it,
            // and a heap completion (`$262.evalScript("(function(){})")` returns
            // a function) is invisible to precise roots: a collection here swept
            // it, and the caller then stored a dangling address. Root the `Ok`
            // completion across the trigger (a thrown value is already rooted by
            // `JsError`'s throw-root table).
            if self.job_queues_empty() {
                let mut roots = crux::heap::RootScope::new();
                if let Ok(value) = &result {
                    roots.root_value(*value);
                }
                self.maybe_collect();
            }
            result
        })
    }

    /// GC-1 slice 3: gather the precise roots and mark-sweep. Must run at a
    /// quiescent point (no job closures in flight, no active RefCell borrows on
    /// the traced tables). Takes `&self` so the `--gc-stress` collector can run
    /// it from inside code that already holds `&mut Agent` without aliasing it.
    pub fn collect_garbage(&self) {
        self.collect_garbage_with(None);
    }

    /// The number of typer-guard deopts this agent has taken. Unlike the
    /// process-global `jit::JIT_DEOPT_COUNT`, no other agent contributes to it.
    pub fn jit_deopts(&self) -> u64 {
        self.deopt_count.get()
    }

    /// Record one typer-guard deopt on this agent, beside the global counter.
    pub(crate) fn note_jit_deopt(&self) {
        self.deopt_count.set(self.deopt_count.get() + 1);
    }

    /// [`Agent::collect_garbage`] with an extra root: the fresh box of the
    /// allocation that triggered a `--gc-stress` collection (GC-2).
    pub fn collect_garbage_with(&self, extra: Option<GcAny>) {
        self.collect_with(extra, false, false);
    }

    /// A3: a minor (young-generation) collection with an extra root. Only the
    /// boxes allocated since the last collection are at risk, so its cost is
    /// paced by the young cohort rather than the live set.
    pub fn collect_minor_garbage_with(&self, extra: Option<GcAny>) {
        self.collect_with(extra, true, false);
    }

    /// Stage C: one slice of an incremental major marking cycle. Starts the
    /// cycle when none is active (the caller decides a major is due) and
    /// finishes it — with the sweep — once the mark worklist drains.
    pub fn collect_incremental_slice(&self) {
        self.collect_with(None, false, true);
    }

    /// Register an observer of this agent's collections
    /// (`v8::Isolate::AddGCPrologueCallback` and its epilogue sibling, whose
    /// engine side this is).
    ///
    /// The observer runs around every collection this agent drives, prologue
    /// before the mark and epilogue after the sweep, with the generation. A
    /// host that measures a pause needs both ends, since a sweep's cost is the
    /// half a prologue-only hook cannot see.
    pub fn add_collection_observer(&self, observer: Box<dyn crux::heap::GcObserver>) {
        self.collection_observers.borrow_mut().push(observer);
    }

    /// The shared collection driver: the roots, the weak-compaction hook, and
    /// the abort conditions are identical for both generations; `minor` selects
    /// the young-only collector and its bookkeeping.
    fn collect_with(&self, extra: Option<GcAny>, minor: bool, incremental: bool) {
        let generation = if minor {
            crux::heap::GcGeneration::Minor
        } else {
            crux::heap::GcGeneration::Major
        };
        // The job closures' captured regions are scanned conservatively while
        // the roots are gathered, and a minor needs only the young cohort
        // there: an old box named from a region is not swept, and its young
        // children are the write barrier's remembered set.
        let _region_scan = minor.then(crux::heap::region_scan_young_only);
        // Taken out for the duration: an observer runs host code, and this list
        // must not be borrowed while that runs. A collection an observer
        // triggers therefore runs none of its own (see the field's note).
        let observers = std::mem::take(&mut *self.collection_observers.borrow_mut());
        if !incremental {
            for observer in &observers {
                observer.prologue(generation);
            }
        }
        // GC-2: a native build in progress (the class element build holds
        // `build_roots`) — abort the sweep (retain everything) so its local
        // buffers cannot be swept.
        if self.build_roots.get() {
            crux::heap::note_aborted_trace();
        }
        let mut roots: Vec<GcAny> = Vec::new();
        // A sweep slice consumes no roots: the mark is complete and the sweep
        // keeps only boxes it already classified. Rebuilding the whole agent
        // root set on every sweep safe point is pure overhead.
        let self_roots = Rc::as_ptr(&self.roots);
        let live = live_agent_roots();
        if !(incremental && crux::heap::sweeping_active()) {
            if let Some(extra) = extra {
                roots.push(extra);
            }
            // Every live agent on the thread is a precise root: the crux heap is
            // shared, but each agent's state is reachable only from its own
            // Rust-heap tables, so a nested or sibling agent's boxes would be
            // swept otherwise. `self` is traced below.
            for &agent_roots in &live {
                if agent_roots == self_roots {
                    continue;
                }
                // SAFETY: a registered roots allocation is alive — registration is
                // removed only in `Agent::drop`, which cannot run during a
                // collection on this thread, and the allocation is owned by the
                // agent.
                unsafe {
                    (&*agent_roots).trace(&mut |any| roots.push(any));
                    (&*agent_roots).trace_active_run_state(&mut |any| roots.push(any));
                }
            }
            self.roots.trace(&mut |any| roots.push(any));
            self.roots
                .trace_active_run_state(&mut |any| roots.push(any));
        }
        // GC-3/GC-4: the compaction hook runs between the mark and the sweep
        // (the would-be-swept boxes are still allocated), dropping dead weak
        // entries and capturing FinalizationRegistry held values into
        // cleanup jobs. The `precise` flag requests a scan-free mark for the
        // compaction's dead set: stale stack words must not keep a WeakRef
        // or FinalizationRegistry target alive (the sweep still uses the
        // conservative mark — the scan stays the safety net for Rust-held
        // handles).
        let has_weak = self.roots.has_weak_structures()
            || live.iter().any(|&agent_roots| {
                agent_roots != self_roots
                    // SAFETY: as above.
                    && unsafe { (&*agent_roots).has_weak_structures() }
            });
        // Cut 35 slice 31: the compaction hook (dead-set HashSet build +
        // weak-table walks) runs only when a weak structure actually exists
        // — the benchmark's collections have none, and the SipHash HashSet
        // of every dead address was measurable per collection.
        let compact: &mut crux::heap::CompactHook = if has_weak {
            &mut |dead, retain| {
                self.roots.compact_weak_tables(dead, retain);
                for &agent_roots in &live {
                    if agent_roots != self_roots {
                        // SAFETY: as above.
                        unsafe { (&*agent_roots).compact_weak_tables(dead, retain) };
                    }
                }
            }
        } else {
            &mut |_, _| {}
        };
        // Install the agent's own heap for the collection, when it has one: a
        // collection may run with no isolate entered (see the field).
        let installed = self.heap_state.get();
        let _installed = if installed.is_null() {
            None
        } else {
            crux::heap::enter(installed);
            Some(InstalledHeap)
        };
        let mut swept_addrs = crux::heap::with_heap_mut(|heap| {
            if incremental {
                heap.collect_incremental(&roots, MARK_SLICE_BUDGET, has_weak, compact)
                    .unwrap_or_default()
            } else if minor {
                heap.collect_minor_compacting(&roots, has_weak, compact)
            } else {
                heap.collect_compacting(&roots, compact)
            }
        });
        let swept = swept_addrs.len();
        // Drop Array Iterator entries whose iterator box the sweep reclaimed.
        // The sweep is the conservative mark's result, so an iterator held only
        // in a Rust stack local (the scan's job) is never pruned. The iterated
        // array was marked live through the map this cycle and is reclaimed on
        // the next one. The sweep's address list is arena order, not sorted;
        // sort it only when a reaper needs binary search over it (iterator or
        // generator tables, or regexp states that outnumber the swept list).
        let has_iterators = self
            .roots
            .array_iter_data
            .try_borrow()
            .is_ok_and(|map| !map.is_empty())
            || live.iter().any(|&agent_roots| {
                agent_roots != self_roots
                    // SAFETY: as above.
                    && unsafe { (&*agent_roots).array_iter_data.try_borrow().is_ok_and(|map| !map.is_empty()) }
            });
        let has_generators = self
            .roots
            .generators
            .try_borrow()
            .is_ok_and(|map| !map.is_empty())
            || self
                .roots
                .async_generators
                .try_borrow()
                .is_ok_and(|map| !map.is_empty())
            || live.iter().any(|&agent_roots| {
                agent_roots != self_roots
                    // SAFETY: as above.
                    && unsafe {
                        (&*agent_roots)
                            .generators
                            .try_borrow()
                            .is_ok_and(|map| !map.is_empty())
                            || (&*agent_roots)
                                .async_generators
                                .try_borrow()
                                .is_ok_and(|map| !map.is_empty())
                    }
            });
        let regexp_states = self
            .roots
            .regexp_data
            .try_borrow()
            .map_or(0, |map| map.len())
            + live
                .iter()
                .filter(|&&agent_roots| agent_roots != self_roots)
                .map(|&agent_roots| {
                    // SAFETY: as above.
                    unsafe {
                        (&*agent_roots)
                            .regexp_data
                            .try_borrow()
                            .map_or(0, |map| map.len())
                    }
                })
                .sum::<usize>();
        let has_regexps = regexp_states > 0;
        let mut dead_sorted = has_iterators || has_generators;
        if !dead_sorted && has_regexps && regexp_states > swept_addrs.len() {
            dead_sorted = true;
        }
        if dead_sorted {
            swept_addrs.sort_unstable();
        }
        if has_iterators {
            self.roots.reap_dead_iterators(&swept_addrs);
            for &agent_roots in &live {
                if agent_roots != self_roots {
                    // SAFETY: as above.
                    unsafe { (&*agent_roots).reap_dead_iterators(&swept_addrs) };
                }
            }
        }
        if has_generators {
            self.roots.reap_dead_generators(&swept_addrs);
            for &agent_roots in &live {
                if agent_roots != self_roots {
                    // SAFETY: as above.
                    unsafe { (&*agent_roots).reap_dead_generators(&swept_addrs) };
                }
            }
        }
        if has_regexps {
            self.roots.reap_dead_regexps(&swept_addrs, dead_sorted);
            for &agent_roots in &live {
                if agent_roots != self_roots {
                    // SAFETY: as above.
                    unsafe { (&*agent_roots).reap_dead_regexps(&swept_addrs, dead_sorted) };
                }
            }
        }
        for observer in &observers {
            if !incremental {
                observer.epilogue(generation);
            }
        }
        *self.collection_observers.borrow_mut() = observers;
        if incremental && (crux::heap::marking_active() || crux::heap::sweeping_active()) {
            // The cycle is still marking or sweeping: this slice has not
            // finished, and the major's growth baseline must not move.
            return;
        }
        if minor {
            // A minor reclassifies only its own cohort, so the major's growth
            // baseline (the post-major live count) is deliberately untouched.
            crux::heap::note_minor_collection(swept);
        } else {
            let (live, live_bytes) =
                crux::heap::with_heap(|heap| (heap.live_count(), heap.allocated_bytes()));
            self.last_collected_live.set(live);
            self.last_collected_live_bytes.set(live_bytes);
            crux::heap::note_collection(swept);
        }
    }

    /// A3 `--gc-verify`: after every minor collection, run a full precise mark
    /// and assert that nothing it would sweep is reachable. Implied by
    /// `--gc-stress`; exposed on its own for a normal-mode audit.
    ///
    /// It also turns the A2 write-barrier verifier on: a minor's correctness
    /// rests on the remembered set being complete, and `--gc-stress` cannot
    /// audit that in normal-mode operation (its per-allocation collection
    /// promotes every fresh box, so a store into an old container rarely has a
    /// young value to record).
    pub fn set_gc_verify(&self, enabled: bool) {
        crux::heap::set_verify_minor(enabled);
        if enabled {
            crux::heap::set_verify_barrier(true);
        }
    }

    /// `--precise-roots`: retained for command-line compatibility. Precise
    /// roots are now the only mode — the conservative native-stack scan has
    /// been removed — so this is a no-op.
    pub fn set_precise_roots(&self, enabled: bool) {
        crux::heap::set_precise_roots(enabled);
    }

    /// The safe-point collection trigger (A3 splits it by generation, A5 makes
    /// the levels independent): a minor collection is paced by the young cohort,
    /// a major by the old generation having grown past twice the post-major live
    /// count. Each level carries its own backoff, so a major that swept nothing
    /// suppresses only majors and a minor that reclaimed nothing suppresses only
    /// minors — a growing-live-set loop stops re-marking without stopping the
    /// other level's reclamation. Under `--gc-stress` both run at every safe
    /// point, so one sweep audits the barrier's old->young edges and the root
    /// set together.
    pub(crate) fn maybe_collect(&mut self) {
        // Release the records of closures the collector swept since the
        // last trigger (their boxes died at the sweep; the records' traced
        // `environment` roots would otherwise pin the captured chains
        // forever). The ids come from the crux-side death queue the sweep's
        // `drop_in_place` filled; ids this agent never registered (builtin
        // or bound functions) are filtered out.
        self.reap_dead_functions();
        self.reap_dead_wrappers();
        // A running compile holds GC handles in the compiler's local step
        // buffers the collector cannot see; a safe-point collection inside the
        // compile would sweep them, so the compile suppresses this trigger.
        let suppressed = crate::ir::is_compiling();
        // Stage C: an incremental major is in flight. Advance it instead of
        // running a minor (which would sweep a white young box the major has
        // not reached) or re-deciding a major.
        if !suppressed
            && !self.gc_stress.get()
            && (crux::heap::marking_active() || crux::heap::sweeping_active())
        {
            self.collect_incremental_slice();
            self.check_heap_limit();
            return;
        }
        let (young, young_bytes) =
            crux::heap::with_heap(|heap| (heap.young_count(), heap.young_bytes()));
        let base = self.last_collected_live.get().max(1024);
        let base_bytes = self.last_collected_live_bytes.get().max(MIN_MAJOR_BYTES);
        let threshold = base.saturating_mul(2);
        // The young cohort is the minor's to collect. Pace it by its size, and
        // also collect it when the cohort *alone* has grown past the major's
        // growth budget: a total-live comparison fires a full major there, but a
        // young-dominated growth is a minor's for a fraction of the cost. This is
        // the shape a churn loop hits — the young reaches the major threshold
        // (about half the post-major live) well before the nursery threshold, so
        // without this the major would starve the minor.
        //
        // The condition is the cohort's own size. The looser `live > threshold &&
        // young > 0` held on any long-lived heap (`live` stays above a threshold
        // that only a major re-derives, and a disabled major never does), so it
        // collected at every safe point: a minor per allocation budget against a
        // cohort of a few hundred, each one re-walking the whole root set. The
        // async-churn probe paid 537 of them for 20k iterations and spent a third
        // of its time in them.
        //
        // The byte half is not redundant with the count half. A box's payload is
        // unbounded, so a workload of a few large boxes (Octane `typescript`
        // allocates its compiler's 1 MiB-class strings and emitted buffers) never
        // reaches a box-count threshold no matter how much memory it holds; that
        // is how the arena grew to gigabytes with the collector never asked.
        //
        // `last_collected_live` is re-derived only by a MAJOR — so this baseline
        // can be frozen at an early, tiny live count for a while, making the
        // trigger fire well below the configured nursery and
        // `--nursery-threshold` inert above the stale value (`earley-boyer` at
        // 524288 still collected every ~11k young). Flooring the trigger at the
        // configured threshold makes the flag monotone, and is held back only by
        // one unrelated v8 teardown test. See `.notes/perf.md`.
        // The minor level backs off by widening its cohort multiple after a
        // collection that reclaimed nothing (see `note_minor_collection`), not
        // by latching off: a latch is an unbounded young cohort for the rest of
        // the script (the same defect the major level had).
        let young_dominated = young > threshold.max(self.nursery_threshold.get());
        let minor_growth = crux::heap::minor_growth();
        let young_threshold = self.nursery_threshold.get().saturating_mul(minor_growth);
        let young_byte_threshold = self
            .young_generation_limit
            .get()
            .saturating_mul(minor_growth);
        // Pace a minor on the *net* off-arena payload grown since the last
        // collection. A loop that allocates and discards large element buffers
        // keeps its box count (and arena bytes) low, so none of the other arms
        // fires and the buffers accumulate; measuring the delta rather than the
        // total means a large but stable live payload does not re-arm minor
        // every check. `minor_growth` widens the bound after an empty minor, so
        // a fully-live growing set still backs off.
        let payload_growth = if payload_pacing_on() {
            crux::heap::off_heap_payload().saturating_sub(crux::heap::last_minor_payload())
        } else {
            0
        };
        if !suppressed
            && !crux::heap::marking_active()
            && !crux::heap::sweeping_active()
            && (self.gc_stress.get()
                || young >= young_threshold
                || young_bytes >= young_byte_threshold
                || young_dominated
                || payload_growth >= young_byte_threshold)
        {
            self.clear_derived_caches();
            self.collect_minor_garbage_with(None);
        }
        // A major paces the *old generation's* growth, in both boxes and bytes.
        // `live` carries the young cohort still awaiting its minor, so both
        // comparisons subtract it and only promoted growth counts. The growth
        // factor widens after a sweep that freed nothing, but it is a factor and
        // not a latch: the heap stays bounded at that multiple of the post-major
        // live size. A latch let one script (`v8-v7`, every benchmark in one
        // file) grow unstopped once an early major happened to sweep nothing.
        let (live, live_bytes, young, young_bytes) = crux::heap::with_heap(|heap| {
            (
                heap.live_count(),
                heap.allocated_bytes(),
                heap.young_count(),
                heap.young_bytes(),
            )
        });
        let old_gen_live = live.saturating_sub(young);
        let old_gen_bytes = live_bytes.saturating_sub(young_bytes);
        let growth = crux::heap::major_growth();
        let major_threshold = base.saturating_mul(growth);
        let major_threshold_bytes = base_bytes.saturating_mul(growth);
        if !suppressed
            && (self.gc_stress.get()
                || old_gen_live > major_threshold
                || old_gen_bytes > major_threshold_bytes)
        {
            self.clear_derived_caches();
            if self.gc_stress.get() {
                // The stress mode is the audit: one complete collection per
                // allocation/safe point, not a sliced one.
                self.collect_garbage();
            } else {
                // Stage C: start or advance the incremental major. The sweep
                // lands on the slice that drains the worklist.
                self.collect_incremental_slice();
            }
        }
        // Drain the promise ids the sweep reclaimed. The entry's traced
        // `PromiseData` holds the settled result and its reactions, which is
        // the bulk of a long-lived promise's retained graph.
        // After the collections, so a host's heap-limit callback is not fired
        // for a heap a collection just brought back under the limit.
        self.check_heap_limit();
    }

    /// Drop the caches whose contents a live receiver already reaches before a
    /// collection walks the roots.
    ///
    /// Each is keyed by a receiver the hit path validates by (id, generation),
    /// and what it holds is derivable from that receiver: an own property's
    /// value (the member-read and array-element cells) or a base's enumeration
    /// (the for-in enum cache). Rooting the contents is therefore redundant —
    /// and it retains what the receiver no longer reaches. That is what a
    /// create-heavy loop paid for: every member-read cell held a per-iteration
    /// closure and every for-in enum cell a dead per-iteration base with its
    /// key strings, so a minor promoted them instead of sweeping them, and the
    /// loop accumulated garbage until the next major (measured 2026-09-20 on
    /// the captured-closure shape and the for-in head-let row: 53 and 260
    /// promoted boxes per minor, and the per-body cost grew with the iteration
    /// count where the interpreter's stayed flat — 1.15x at N=10k, 2.1x at
    /// N=300k).
    ///
    /// Clearing is safe at this point because every handle in a cell has been
    /// a root since the previous clear, so no sweep could have freed it, and
    /// because a for-in loop in flight owns its own copy of the key list (the
    /// Vm's `for_in_stack`, traced as an active run). The reads that follow
    /// re-warm the caches through the full Get/enumerate paths, and the
    /// warm-store front re-records the value cells, so nothing observes the
    /// difference beyond one cold read per site per collection.
    fn clear_derived_caches(&mut self) {
        for cell in self.roots.member_value_cells.iter() {
            cell.set(crate::ir::MemberValueCell::empty());
        }
        for cell in self.roots.array_element_value_cells.iter() {
            cell.set(None);
        }
        for cell in self.roots.for_in_cells.borrow_mut().iter_mut() {
            *cell = None;
        }
        for cell in self.roots.for_in_shape_cells.borrow_mut().iter_mut() {
            *cell = None;
        }
        for cell in self.roots.own_keys_shape_cells.borrow_mut().iter_mut() {
            *cell = None;
        }
        for cell in self.roots.enum_key_shape_cells.borrow_mut().iter_mut() {
            *cell = None;
        }
        for cell in self.roots.enum_key_cells.borrow_mut().iter_mut() {
            *cell = None;
        }
    }

    /// Drop the per-function records of closures whose boxes a sweep
    /// reclaimed (see [`Function::drop`] and the dead-function queue). Each
    /// record holds the closure's [[Environment]] — the per-iteration env a
    /// loop-created closure captures — so releasing it lets the collector
    /// reclaim the whole captured chain. The matching leaf-cache cell is
    /// cleared too: it also holds the closure env and would keep it
    /// reachable.
    fn reap_dead_functions(&mut self) {
        let dead = crux::function::take_dead_function_ids();
        if dead.is_empty() {
            return;
        }
        for id in dead {
            if self.remove_ecma_function(&id).is_none() {
                continue;
            }
            let index =
                id.wrapping_mul(0x9E37_79B9_7F4A_7C15) as usize & (crate::ir::LEAF_CACHE - 1);
            let mut cells = self.roots.leaf_cache.borrow_mut();
            if let Some((cached_id, _)) = &cells[index]
                && *cached_id == id
            {
                cells[index] = None;
            }
        }
        // The records just released owned the shared bodies the compile cache
        // is keyed by, so the entries whose body is now gone are reclaimable.
        self.purge_compiled_bodies();
    }

    /// Drop the entries of `compiled_bodies` whose shared body is gone.
    ///
    /// The table is keyed by the body's `Rc` address, which a reaped record
    /// hands back to the allocator: such an entry is dead weight, and a lookup
    /// that found it for a *different* body now allocated there would serve
    /// that body the wrong IR (`shared_compiled_body` checks liveness for
    /// exactly that reason). Reclaiming them keeps the table proportional to
    /// the live bodies it can still answer for — a body created once per call
    /// (`new Function` with a distinct source) otherwise leaves one per call.
    fn purge_compiled_bodies(&self) {
        let mut bodies = self.roots.compiled_bodies.borrow_mut();
        if bodies.len() < crate::function::COMPILED_BODIES_PURGE_AT {
            return;
        }
        bodies.retain(|_, entry| entry.body.strong_count() > 0);
    }

    /// Drop the per-object records of primitive-wrapper boxes a sweep
    /// reclaimed (see [`crux::object::JsObject`]'s `Drop` and the dead-id
    /// queue). The `number_data`/`boolean_data`/`bigint_data` tables answer
    /// the "is this a wrapper / what does it wrap" checks (valueOf, JSON
    /// stringify) and hold no handle to the object itself, so a dead
    /// wrapper's entry is pure retained memory — ids are never reused, so
    /// removing it is always safe.
    fn reap_dead_wrappers(&mut self) {
        let dead = crux::object::take_dead_wrapper_ids();
        if dead.is_empty() {
            return;
        }
        for id in dead {
            self.number_data.remove(&id);
            self.boolean_data.remove(&id);
            self.roots.bigint_data.borrow_mut().remove(&id);
        }
    }

    /// Toggle the `--gc-stress` mode: collect at every safe point instead of
    /// only on heap growth. Settable through `&Agent` (the cell).
    ///
    /// It also turns on the A2 write-barrier verifier: the stress net's whole
    /// job is to catch a missed root, and a missed old->young edge is the
    /// same class of bug (a young box swept out from under a live container),
    /// so the two audits run together.
    pub fn set_gc_stress(&self, enabled: bool) {
        self.gc_stress.set(enabled);
        // The profile default is on in debug builds; stress forces it on
        // regardless (see `crux::heap::set_verify_barrier`).
        crux::heap::set_verify_barrier(enabled || cfg!(debug_assertions));
        // A3: `--gc-stress` also forces the minor collection's self-check on, so
        // one stress sweep proves the barrier's old->young edges and the minor's
        // generation rule at the same time.
        crux::heap::set_verify_minor(enabled);
        if enabled {
            // GC-2: collect after *every* allocation. The collector finds
            // the current agent through the with_agent TLS window and roots
            // the fresh box; outside an agent window (realm bootstrap) it
            // is a no-op.
            crux::heap::enable_stress_collector(Box::new(|fresh| {
                if let Ok(agent) = crate::context::current_agent()
                    && !crate::ir::is_compiling()
                {
                    agent.collect_garbage_with(Some(fresh));
                }
            }));
        } else {
            crux::heap::disable_stress_collector();
        }
    }

    /// A5 `--nursery-threshold N`: the young-cohort size that paces a minor
    /// collection at a safe point. The tuning knob the cut exists for.
    pub fn set_nursery_threshold(&self, threshold: usize) {
        self.nursery_threshold.set(threshold.max(1));
    }

    /// Set the young generation's byte ceiling: the minor-collection byte
    /// threshold scales from this instead of the default `NURSERY_BYTES`
    /// (16 MiB). Exceeding it paces a minor collection; it is not an
    /// out-of-memory. `bytes == 0` restores the default.
    pub fn set_young_generation_limit(&self, bytes: usize) {
        self.young_generation_limit
            .set(if bytes == 0 { NURSERY_BYTES } else { bytes });
    }

    /// A5 `--nursery-stress`: run a minor collection at **every safe point**
    /// instead of every `--nursery-threshold` allocations, leaving the major on
    /// its normal trigger.
    ///
    /// The plan's wording was "a minor on every allocation"; the safe point is
    /// the useful cadence, because a per-allocation collector runs *before* the
    /// store that would create the edge it exists to find: the fresh box is the
    /// collection's own root, so it is promoted by its own allocation and the
    /// store is old->old. Landing after a run of stores, the safe point is where
    /// old->young edges actually get collected.
    ///
    /// It turns both verifiers on: a barrier gap is the failure this mode is
    /// for.
    pub fn set_nursery_stress(&self, enabled: bool) {
        self.nursery_threshold.set(if enabled {
            1
        } else {
            DEFAULT_NURSERY_THRESHOLD
        });
        if enabled {
            crux::heap::set_verify_barrier(true);
            crux::heap::set_verify_minor(true);
        }
    }
}

impl Default for Agent {
    fn default() -> Self {
        Self::new()
    }
}

/// Whether atomic operations on values of `bytes` bytes are lock-free
/// ([[IsLockFree1/2/8]]). Implementation-defined per spec 9.7; 4-byte
/// operations are always lock-free (there is no [[IsLockFree4]]).
fn is_lock_free_for_size(bytes: usize) -> bool {
    matches!(bytes, 1 | 2) || (bytes == 8 && cfg!(target_pointer_width = "64"))
}

/// A helper used by tests and the CLI: create an agent, bootstrap its
/// realm, evaluate `source`, then drain the job queues (the bootstrap
/// pipeline's RunJobs step).
pub fn evaluate(source: &str) -> Result<Value, JsError> {
    let mut agent = Agent::new();
    agent.initialize_host_defined_realm()?;
    let value = agent.run_script(source)?;
    agent.run_jobs()?;
    Ok(value)
}

/// Bounds on the compiled-regexp cache. A live `RegExp` object already keeps
/// its own program alive; the cache only extends it after the object dies, so
/// bounding the cache keeps a script that builds many distinct patterns from
/// pinning them. Two limits apply: an entry cap (`MAX_CACHED_REGEXPS`) and a
/// total source budget (`MAX_CACHED_PATTERN_UNITS`, UTF-16 units across the
/// distinct source keys). The entry cap lets a page with many literal patterns
/// reuse compiled programs; the units budget keeps the retained source and
/// programs bounded when the patterns are long, and a single source longer
/// than `MAX_CACHED_PATTERN_LEN` is never cached.
const MAX_CACHED_REGEXPS: usize = 512;
const MAX_CACHED_PATTERN_UNITS: usize = 32_768;
const MAX_CACHED_PATTERN_LEN: usize = 1024;

impl Agent {
    /// The compiled program for `pattern` with `flags`, reusing one compiled
    /// earlier for the same source and flags. `regexp::Regex` is immutable
    /// after construction, so the fresh object every literal evaluation creates
    /// can share it.
    pub(crate) fn compile_regexp(
        &mut self,
        pattern: &[u16],
        flags: regexp::Flags,
    ) -> Result<std::rc::Rc<regexp::Regex>, JsError> {
        if let Some(entries) = self.compiled_regexps.get(pattern)
            && let Some((_, compiled)) = entries.iter().find(|(cached, _)| *cached == flags)
        {
            return Ok(compiled.clone());
        }
        let compiled = std::rc::Rc::new(
            regexp::compile(pattern, flags)
                .map_err(|error| JsError::new(ErrorKind::SyntaxError, error.message.clone()))?,
        );
        let already_known = self.compiled_regexps.contains_key(pattern);
        if pattern.len() <= MAX_CACHED_PATTERN_LEN
            && (already_known
                || (self.compiled_regexps.len() < MAX_CACHED_REGEXPS
                    && self.compiled_regexp_units + pattern.len() <= MAX_CACHED_PATTERN_UNITS))
        {
            if !already_known {
                self.compiled_regexp_units += pattern.len();
            }
            self.compiled_regexps
                .entry(pattern.to_vec())
                .or_default()
                .push((flags, compiled.clone()));
        }
        Ok(compiled)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The points a two-statement body carries under a given session state,
    /// honouring the `SLAG_DEBUG_POINTS` override the perf protocol uses.
    fn expected_points(attached: bool) -> usize {
        if crate::ir::debug_points_enabled(attached) {
            2
        } else {
            0
        }
    }

    fn point_count(body: &crate::ir::CompiledBody) -> usize {
        body.steps
            .iter()
            .filter(|step| matches!(step, crate::ir::Step::DebugCheck { .. }))
            .count()
    }

    #[test]
    fn a_loop_runs_correctly_with_a_session_attached() {
        // End to end: the session path's bytecode carries a point per statement
        // and per back edge, and `continue` is what exercises the latter.
        let mut agent = Agent::new();
        agent.initialize_host_defined_realm().unwrap();
        agent.set_debug_attached(true).unwrap();
        let value = agent
            .run_script(
                "var s = 0; for (var i = 0; i < 100; i++) { if (i % 3 === 0) { continue; } s = s + i; } s",
            )
            .unwrap();
        assert_eq!(value.as_number(), Some(3267.0));
    }

    #[test]
    fn a_debug_session_recompiles_the_cached_script_bytecode() {
        let mut agent = Agent::new();
        agent.initialize_host_defined_realm().unwrap();
        let cached = |agent: &Agent| {
            agent
                .roots
                .script_bodies
                .borrow()
                .values()
                .next()
                .cloned()
                .expect("the script body is cached")
        };
        agent.run_script("var n = 1; n += 1;").unwrap();
        let before = cached(&agent);
        assert_eq!(point_count(&before), expected_points(false));
        agent.set_debug_attached(true).unwrap();
        agent.run_script("var n = 1; n += 1;").unwrap();
        let during = cached(&agent);
        assert_eq!(
            point_count(&during),
            expected_points(true),
            "a session sees the same statements, now with points"
        );
        assert!(
            !std::rc::Rc::ptr_eq(&before, &during),
            "the attach must recompile the cached script"
        );
        agent.set_debug_attached(false).unwrap();
        agent.run_script("var n = 1; n += 1;").unwrap();
        assert_eq!(
            point_count(&cached(&agent)),
            expected_points(false),
            "the detach must drop them again"
        );
    }

    #[test]
    fn a_debug_session_recompiles_a_function_record_in_place() {
        // The record's own `ir` is the body `ordinary_call` runs, and it has no
        // recompile-on-miss path, so `set_debug_attached` has to replace it.
        let mut agent = Agent::new();
        agent.initialize_host_defined_realm().unwrap();
        agent
            .run_script("function f() { return 1 + 1; } f();")
            .unwrap();
        let function_id = |agent: &Agent| {
            let table = agent.roots.ecma_functions.borrow();
            table
                .iter()
                .find(|(_, data)| {
                    data.name
                        .as_ref()
                        .is_some_and(|name| name.to_string_lossy() == "f")
                })
                .map(|(id, _)| id)
                .expect("f is a registered function")
        };
        let record_body = |agent: &Agent, id: u64| {
            agent
                .ecma_function(&id)
                .expect("the record is registered")
                .ir
                .clone()
                .expect("the record has a compiled body")
        };
        let id = function_id(&agent);
        let before = record_body(&agent, id);
        assert_eq!(point_count(&before), 0, "no session, no points");
        agent.set_debug_attached(true).unwrap();
        let during = record_body(&agent, id);
        assert_eq!(
            point_count(&during),
            1,
            "the attach must replace the record's body with one that has the point"
        );
        assert!(
            !std::rc::Rc::ptr_eq(&before, &during),
            "the record must hold the recompiled body"
        );
    }

    #[test]
    fn compiled_regexps_are_shared_by_source_and_flags() {
        let mut agent = Agent::new();
        let none = regexp::Flags::none();
        let first = agent.compile_regexp(&[b'a' as u16], none).unwrap();
        let second = agent.compile_regexp(&[b'a' as u16], none).unwrap();
        assert!(std::rc::Rc::ptr_eq(&first, &second));

        let mut global = none;
        global.g = true;
        let global = agent.compile_regexp(&[b'a' as u16], global).unwrap();
        assert!(!std::rc::Rc::ptr_eq(&first, &global));

        let other = agent.compile_regexp(&[b'b' as u16], none).unwrap();
        assert!(!std::rc::Rc::ptr_eq(&first, &other));
    }

    /// A distinct, valid regexp source of `len` UTF-16 units whose last four
    /// units encode `index` in hex (`len >= 4`).
    fn regexp_pattern(index: usize, len: usize) -> Vec<u16> {
        assert!(len >= 4);
        let mut pattern = vec![b'a' as u16; len];
        let hex = b"0123456789abcdef";
        let start = len - 4;
        pattern[start] = hex[(index >> 12) & 0xF] as u16;
        pattern[start + 1] = hex[(index >> 8) & 0xF] as u16;
        pattern[start + 2] = hex[(index >> 4) & 0xF] as u16;
        pattern[start + 3] = hex[index & 0xF] as u16;
        pattern
    }

    #[test]
    fn compiled_regexp_cache_is_bounded() {
        let mut agent = Agent::new();
        let none = regexp::Flags::none();
        let first_source = [b'a' as u16];
        let first = agent.compile_regexp(&first_source, none).unwrap();
        // Fill the remaining entry slots with distinct small patterns so the
        // entry cap, not the units budget, closes the cache.
        for index in 0..MAX_CACHED_REGEXPS - 1 {
            let pattern = regexp_pattern(index, 4);
            agent.compile_regexp(&pattern, none).unwrap();
        }
        assert_eq!(agent.compiled_regexps.len(), MAX_CACHED_REGEXPS);
        assert!(agent.compiled_regexp_units <= MAX_CACHED_PATTERN_UNITS);
        // The entry cap is full, so a new source is compiled but not retained.
        let extra = [b'z' as u16, b'z' as u16];
        let extra_first = agent.compile_regexp(&extra, none).unwrap();
        let extra_second = agent.compile_regexp(&extra, none).unwrap();
        assert!(!std::rc::Rc::ptr_eq(&extra_first, &extra_second));
        // A source cached before the cap still hits.
        let first_again = agent.compile_regexp(&first_source, none).unwrap();
        assert!(std::rc::Rc::ptr_eq(&first, &first_again));
        // A new flags variant of a known key is appended even at the entry cap.
        let mut global = none;
        global.g = true;
        let global_first = agent.compile_regexp(&first_source, global).unwrap();
        let global_second = agent.compile_regexp(&first_source, global).unwrap();
        assert!(std::rc::Rc::ptr_eq(&global_first, &global_second));
        assert_eq!(agent.compiled_regexps.len(), MAX_CACHED_REGEXPS);
    }

    #[test]
    fn more_than_64_small_regexp_patterns_are_cached() {
        let mut agent = Agent::new();
        let none = regexp::Flags::none();
        let count = 100usize;
        assert!(count > 64);
        let mut cached = Vec::with_capacity(count);
        for index in 0..count {
            let pattern = regexp_pattern(index, 4 + index % 5);
            let first = agent.compile_regexp(&pattern, none).unwrap();
            let second = agent.compile_regexp(&pattern, none).unwrap();
            assert!(
                std::rc::Rc::ptr_eq(&first, &second),
                "small pattern {index} must be served from the cache"
            );
            cached.push((pattern, first));
        }
        assert_eq!(agent.compiled_regexps.len(), count);
        let cached_units: usize = agent.compiled_regexps.keys().map(Vec::len).sum();
        assert_eq!(agent.compiled_regexp_units, cached_units);
        assert!(cached_units <= MAX_CACHED_PATTERN_UNITS);
        for (pattern, first) in cached {
            let again = agent.compile_regexp(&pattern, none).unwrap();
            assert!(std::rc::Rc::ptr_eq(&first, &again));
        }
    }

    #[test]
    fn regexp_cache_units_budget_bounds_many_long_patterns() {
        let mut agent = Agent::new();
        let none = regexp::Flags::none();
        let pattern_len = 128;
        let entries_at_budget = MAX_CACHED_PATTERN_UNITS / pattern_len;
        assert!(entries_at_budget < MAX_CACHED_REGEXPS);
        let first_pattern = regexp_pattern(0, pattern_len);
        let first = agent.compile_regexp(&first_pattern, none).unwrap();
        for index in 1..entries_at_budget {
            let pattern = regexp_pattern(index, pattern_len);
            agent.compile_regexp(&pattern, none).unwrap();
        }
        assert_eq!(agent.compiled_regexp_units, MAX_CACHED_PATTERN_UNITS);
        assert_eq!(agent.compiled_regexps.len(), entries_at_budget);
        assert!(agent.compiled_regexps.len() < MAX_CACHED_REGEXPS);

        // A new key past the units budget compiles but is not retained.
        let extra = regexp_pattern(entries_at_budget, pattern_len);
        let extra_first = agent.compile_regexp(&extra, none).unwrap();
        let extra_second = agent.compile_regexp(&extra, none).unwrap();
        assert!(!std::rc::Rc::ptr_eq(&extra_first, &extra_second));
        assert_eq!(agent.compiled_regexp_units, MAX_CACHED_PATTERN_UNITS);
        assert_eq!(agent.compiled_regexps.len(), entries_at_budget);

        // A key cached before the budget filled still hits, and a new flags
        // variant for it is still appended without growing the unit budget.
        let first_again = agent.compile_regexp(&first_pattern, none).unwrap();
        assert!(std::rc::Rc::ptr_eq(&first, &first_again));
        let mut global = none;
        global.g = true;
        let global_first = agent.compile_regexp(&first_pattern, global).unwrap();
        let global_second = agent.compile_regexp(&first_pattern, global).unwrap();
        assert!(std::rc::Rc::ptr_eq(&global_first, &global_second));
        assert_eq!(agent.compiled_regexp_units, MAX_CACHED_PATTERN_UNITS);
    }

    #[test]
    fn long_regexp_sources_are_not_cached() {
        let mut agent = Agent::new();
        let none = regexp::Flags::none();
        let pattern = vec![b'a' as u16; MAX_CACHED_PATTERN_LEN + 1];
        let first = agent.compile_regexp(&pattern, none).unwrap();
        let second = agent.compile_regexp(&pattern, none).unwrap();
        assert!(!std::rc::Rc::ptr_eq(&first, &second));
    }

    #[test]
    fn agent_record_fields_are_set() {
        let agent = Agent::new();
        assert!(!agent.can_block);
        assert!(!agent.agent_can_suspend());
        assert_eq!(agent.little_endian, cfg!(target_endian = "little"));
        assert_eq!(agent.is_lock_free.len(), 3);
    }

    #[test]
    fn signifiers_are_unique() {
        let a = Agent::new();
        let b = Agent::new();
        assert_ne!(a.agent_signifier(), b.agent_signifier());
    }

    #[test]
    fn bootstrap_context_sets_global_environments() {
        let mut agent = Agent::new();
        let realm = agent.initialize_host_defined_realm().unwrap();
        let context = agent.running_context().unwrap();
        assert!(context.function.is_none());
        assert!(context.script_or_module.is_none());
        assert!(context.private_environment.is_none());
        assert_eq!(context.realm.global_object, realm.global_object);
    }

    #[test]
    fn running_context_requires_a_bootstrap_context() {
        let agent = Agent::new();
        assert!(agent.running_context().is_err());
        assert!(agent.current_realm().is_err());
    }

    #[test]
    fn an_observer_brackets_each_collection_with_its_generation() {
        use crux::heap::{GcGeneration, GcObserver};
        use std::cell::RefCell;
        use std::rc::Rc;

        struct Watch(Rc<RefCell<Vec<(&'static str, GcGeneration)>>>);

        impl GcObserver for Watch {
            fn prologue(&self, generation: GcGeneration) {
                self.0.borrow_mut().push(("prologue", generation));
            }

            fn epilogue(&self, generation: GcGeneration) {
                self.0.borrow_mut().push(("epilogue", generation));
            }
        }

        let mut agent = Agent::new();
        agent.initialize_host_defined_realm().unwrap();
        let seen = Rc::new(RefCell::new(Vec::new()));
        agent.add_collection_observer(Box::new(Watch(Rc::clone(&seen))));

        agent.collect_garbage();
        agent.collect_minor_garbage_with(None);

        assert_eq!(
            *seen.borrow(),
            vec![
                ("prologue", GcGeneration::Major),
                ("epilogue", GcGeneration::Major),
                ("prologue", GcGeneration::Minor),
                ("epilogue", GcGeneration::Minor),
            ],
            "each collection is bracketed, and the two generations are told apart"
        );
    }

    #[test]
    fn timeout_jobs_run_when_due() {
        use std::cell::RefCell;
        use std::rc::Rc;

        let mut agent = Agent::new();
        let realm = agent.initialize_host_defined_realm().unwrap();
        let order: Rc<RefCell<Vec<&'static str>>> = Rc::new(RefCell::new(Vec::new()));
        agent.enqueue_timeout_job(Some(realm), 0, {
            let order = order.clone();
            move |_| {
                order.borrow_mut().push("timed");
                Ok(Value::Undefined)
            }
        });
        agent.run_jobs().unwrap();
        assert_eq!(*order.borrow(), vec!["timed"]);
    }

    #[test]
    fn a_minor_keeps_a_young_element_of_an_old_array() {
        // A5.1: a growing old array is exactly the shape the dirty low-water
        // mark exists for — the minor scans from the first appended element, and
        // must still find the young element appended since the last collection.
        let mut agent = Agent::new();
        agent.initialize_host_defined_realm().unwrap();
        agent
            .run_script("globalThis.a = []; for (var i = 0; i < 300; i++) { a.push({ i: i }); }")
            .unwrap();
        // Promote the array and its 300 elements.
        agent.collect_garbage();
        // A young element appended to the now-old array is reachable only
        // through it, so only the remembered set's dirty range can find it.
        agent
            .run_script("var fresh = { tag: 'kept' }; a.push(fresh);")
            .unwrap();
        agent.collect_minor_garbage_with(None);
        assert_eq!(
            agent
                .run_script("a[a.length - 1].tag === 'kept' && a[0].i === 0 && a.length === 301")
                .unwrap(),
            Value::Boolean(true),
            "the young element survived the minor and the old elements are intact"
        );
    }

    #[test]
    fn a_minor_keeps_a_young_property_value_of_an_old_spilled_object() {
        // The property vector beyond the inline slots lives in a GC slot box
        // (Phase 3b). An old object's old slot box holding a young property
        // value must be in the remembered set itself: a minor tracing the
        // JsObject stops at the old child box.
        let mut agent = Agent::new();
        agent.initialize_host_defined_realm().unwrap();
        agent
            .run_script(
                "globalThis.o = { a: 1, b: 2, c: 3, d: 4, e: 5, f: 6, g: 7, h: 8 };\n\
                 Object.keys(o);",
            )
            .unwrap();
        // Promote the object and its spilled property slot box.
        agent.collect_garbage();
        agent
            .run_script("var fresh = { tag: 'kept' }; o.young = fresh;")
            .unwrap();
        agent.collect_minor_garbage_with(None);
        assert_eq!(
            agent
                .run_script("o.young.tag === 'kept' && o.a === 1 && Object.keys(o).length === 9")
                .unwrap(),
            Value::Boolean(true),
            "the young property value survived the minor"
        );
    }

    #[test]
    fn a_minor_keeps_a_slot_box_installed_on_an_old_object() {
        // A spill on an old object allocates a young slot box and installs it
        // in the old box; the install takes the old-object barrier.
        let mut agent = Agent::new();
        agent.initialize_host_defined_realm().unwrap();
        agent
            .run_script("globalThis.o = {}; o.a = 1; o.b = 2; Object.keys(o);")
            .unwrap();
        // Promote the object with its two inline properties.
        agent.collect_garbage();
        agent.run_script("o.c = 3; o.d = 4;").unwrap();
        agent.collect_minor_garbage_with(None);
        assert_eq!(
            agent
                .run_script("o.a === 1 && o.b === 2 && o.c === 3 && o.d === 4")
                .unwrap(),
            Value::Boolean(true),
            "the spilled properties survived the minor"
        );
    }

    #[test]
    fn sibling_agent_state_survives_other_agents_gc_stress() {
        // Two agents share the thread-local crux heap, but a collection roots
        // only the collecting agent's tables. Box `a` so the conservative
        // stack scan cannot save its state from its inline fields, then run
        // `b` under `--gc-stress` (a collection after every allocation):
        // before the fix `a`'s world was swept out from under it (release AV;
        // the debug arena masks it).
        let mut a = Box::new(Agent::new());
        a.initialize_host_defined_realm().unwrap();
        a.run_script(
            "globalThis.keep = function f(n) { return { tag: 'kept', nested: { v: n } }; }; globalThis.marker = 'alive';",
        )
        .unwrap();
        let mut b = Agent::new();
        b.initialize_host_defined_realm().unwrap();
        b.set_gc_stress(true);
        b.run_script(
            "var acc = []; for (var i = 0; i < 4000; i++) { acc.push({ i: i }); } globalThis.acc = acc.length;",
        )
        .unwrap();
        b.set_gc_stress(false);
        let ok = a
            .run_script("globalThis.marker === 'alive' && globalThis.keep(7).nested.v === 7")
            .unwrap();
        assert_eq!(ok.as_boolean(), Some(true));
    }

    #[test]
    fn identity_hasher_spreads_sequential_ids() {
        use std::hash::Hasher;

        let hash_u64 = |i: u64| {
            let mut hasher = IdentityHasher::default();
            hasher.write_u64(i);
            hasher.finish()
        };
        let mut fingerprints = std::collections::HashSet::new();
        let mut buckets = std::collections::HashSet::new();
        for i in 0..1000u64 {
            let h = hash_u64(i);
            // hashbrown's 7-bit control-byte fingerprint and its bucket index
            // (the low bits, before the table-width mask) must both vary for
            // small sequential ids.
            fingerprints.insert((h >> (u64::BITS - 7)) as u8);
            buckets.insert(h as u16);
        }
        assert!(
            fingerprints.len() > 100,
            "sequential ids collapsed to {} fingerprints",
            fingerprints.len()
        );
        assert!(
            buckets.len() > 500,
            "sequential ids collapsed to {} low-bit buckets",
            buckets.len()
        );
        assert_eq!(hash_u64(5), hash_u64(5), "equal keys must hash equal");
        assert_ne!(hash_u64(5), hash_u64(6));

        // The typed writers agree on the same numeric value.
        let mut u32_hasher = IdentityHasher::default();
        u32_hasher.write_u32(5);
        let mut usize_hasher = IdentityHasher::default();
        usize_hasher.write_usize(5);
        assert_eq!(hash_u64(5), u32_hasher.finish());
        assert_eq!(hash_u64(5), usize_hasher.finish());

        // `write` of the same little/native-endian 8 bytes agrees too.
        let mut bytes_hasher = IdentityHasher::default();
        bytes_hasher.write(&5u64.to_ne_bytes());
        assert_eq!(hash_u64(5), bytes_hasher.finish());
    }

    #[test]
    fn realm_initialization_registers_the_agent_as_a_live_root() {
        // Realm bootstrap happens outside any `with_agent` window, so the
        // agent must be registered at initialization (not just at its first
        // run) — otherwise a sibling's collection could sweep its realm.
        let fresh = Agent::new();
        let fresh_ptr = &fresh as *const Agent;
        assert!(!is_live_agent(fresh_ptr));
        let ptr = {
            let mut agent = Agent::new();
            agent.initialize_host_defined_realm().unwrap();
            let ptr = &agent as *const Agent;
            assert!(is_live_agent(ptr));
            ptr
        };
        assert!(!is_live_agent(ptr), "drop must unregister");
    }

    #[test]
    fn reap_dead_regexps_sorted_and_unsorted_sweeps_keep_the_same_states() {
        let flags = regexp::Flags::none();
        let compiled = std::rc::Rc::new(regexp::compile(&[b'a' as u16], flags).unwrap());
        let make_state = |object_addr: usize| crate::builtins::regexp::RegExpState {
            source: JsString::from_utf8("a"),
            flags_text: String::new(),
            flags,
            compiled: std::rc::Rc::clone(&compiled),
            constructor: Value::Undefined,
            object_addr,
        };
        // Unsorted sweep list with gaps, including an address not in the map.
        let dead = [0x5000usize, 0x1000, 0x9000, 0x3000];
        let layout = [
            (1u64, 0usize),
            (2, 0x1000),
            (3, 0x2000),
            (4, 0x3000),
            (5, 0x4000),
            (6, 0x5000),
            (7, 0x7000),
        ];
        let expected = [1u64, 3, 5, 7];
        for dead_sorted in [true, false] {
            let agent = Agent::new();
            for &(id, addr) in &layout {
                agent.register_regexp(id, make_state(addr));
            }
            agent.roots.reap_dead_regexps(&[], dead_sorted);
            assert_eq!(agent.roots.regexp_data.borrow().len(), layout.len());
            let mut sweep = dead.to_vec();
            if dead_sorted {
                sweep.sort_unstable();
            }
            agent.roots.reap_dead_regexps(&sweep, dead_sorted);
            let map = agent.roots.regexp_data.borrow();
            let mut ids: Vec<u64> = map.keys().copied().collect();
            ids.sort_unstable();
            assert_eq!(ids, expected, "dead_sorted={dead_sorted}");
            assert_eq!(map[&1].object_addr, 0);
        }
    }

    #[test]
    fn dead_regexps_are_reaped_while_a_live_one_keeps_its_state() {
        let mut agent = Agent::new();
        agent.initialize_host_defined_realm().unwrap();
        let baseline = agent.roots.regexp_data.borrow().len();
        agent
            .run_script(
                "globalThis.keep = /keep-me/g;\n\
                 (function () {\n\
                     for (var i = 0; i < 200; i++) { new RegExp('dead' + i, 'g'); }\n\
                 })();",
            )
            .unwrap();
        let grown = agent.roots.regexp_data.borrow().len();
        assert_eq!(
            grown,
            baseline + 1 + 200,
            "each new RegExp registers its own state"
        );
        agent
            .run_script(
                "(function () {\n\
                     for (var i = 0; i < 50; i++) { 'a b'.split(/\\s+/g); }\n\
                 })();",
            )
            .unwrap();
        let after_split = agent.roots.regexp_data.borrow().len();
        assert!(
            after_split >= grown + 50,
            "split's per-call sticky splitters register states too ({grown} -> {after_split})"
        );
        agent.collect_garbage();
        let after = agent.roots.regexp_data.borrow().len();
        assert_eq!(
            after,
            baseline + 1,
            "only the live regexp's state survives the collection ({after_split} -> {after})"
        );
        assert_eq!(
            agent
                .run_script(
                    "keep.source === 'keep-me' && keep.flags === 'g' && \
                     keep.exec('xx keep-me yy')[0] === 'keep-me'"
                )
                .unwrap(),
            Value::Boolean(true),
            "the surviving regexp still matches through its state"
        );
        // `compile` replaces the state in place, still keyed by the same
        // object's address, so the recompiled regexp is not reaped either.
        agent.run_script("keep.compile('other', 'g');").unwrap();
        agent.collect_garbage();
        assert_eq!(
            agent
                .run_script("keep.exec('an other word')[0] === 'other'")
                .unwrap(),
            Value::Boolean(true),
            "a recompiled regexp keeps its replaced state across a collection"
        );
        assert_eq!(
            agent.roots.regexp_data.borrow().len(),
            baseline + 1,
            "no stale entry is left behind by compile"
        );
    }

    #[test]
    fn a_regexp_held_by_a_root_scope_is_not_reaped() {
        let mut agent = Agent::new();
        agent.initialize_host_defined_realm().unwrap();
        let value = agent.run_script("(/rust-held/g)").unwrap();
        let ValueKind::Object(object) = value.kind() else {
            panic!("the script must return the regexp object");
        };
        let id = object.id();
        let mut roots = crux::heap::RootScope::new();
        roots.root_value(value);
        agent.collect_garbage();
        let state = agent
            .regexp_state(id)
            .expect("a rooted regexp's state survives the collection");
        assert_eq!(state.source.to_string_lossy(), "rust-held");
        assert!(state.flags.g);
        drop(roots);
        agent.collect_garbage();
        assert!(
            agent.regexp_state(id).is_none(),
            "once unrooted and swept, the state is reaped"
        );
    }
}
