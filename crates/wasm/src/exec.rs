//! The wasm execution machine (spec ch. 4) over a [`Store`] of module
//! instances (spec ch. 4.2).
//!
//! Instances share the store's mutable state: globals, linear memories, and
//! tables are cells in store-owned pools, so a module that imports another
//! instance's memory, mutable global, or table aliases the same cell. Function
//! imports bind to a flattened target (a defined body in some instance, or a
//! host function).
//!
//! One shared operand stack plus an explicit stack of function frames (each
//! with its own instance, pc, locals, and control labels) keeps call depth
//! bounded by a configured limit instead of the host stack. Numeric semantics
//! live in [`crate::values`].
//!
//! Not executed yet ([`ExecFail::Unsupported`]): threads and the atomic
//! memory operations (a separate proposal outside the pinned corpus).

use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use byteblock::SharedBuffer;

use crate::instr::{Catch, Instr, LoadOp, NumOp, StoreOp, VecLoadOp};
use crate::module::{DataMode, ElementMode, ExportKind, ImportDesc, Module};
use crate::types::{
    BlockType, CompositeType, FieldType, FuncType, GlobalType, HeapType, Limits, MemType, RefType,
    StorageType, TableType, ValType,
};
use crate::values::{ExternInner, FuncAddr, RefValue, Trap, Value, exec_num, v128_to_u128};

/// How execution stopped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExecFail {
    Trap(Trap),
    /// A feature this cut does not execute yet (later cuts).
    Unsupported(&'static str),
    /// An uncaught wasm exception, thrown by `throw`/`throw_ref` and not
    /// handled by any `try_table`: the id of the exception in the store's
    /// pool. Only the outermost invocation edge sees this — the run loop
    /// converts it into a branch whenever a matching catch clause exists.
    Exception(usize),
    /// The attached termination flag was set: the host asked a running
    /// execution to stop (see [`Store::with_termination`]). Neither engine
    /// maps this onto a JS-visible wasm trap; the runtime turns it into the
    /// same `Error("execution terminated")` a JS termination produces.
    Terminated,
}

impl From<Trap> for ExecFail {
    fn from(trap: Trap) -> Self {
        ExecFail::Trap(trap)
    }
}

/// How instantiation stopped, split by the .wast command that asserts it:
/// [`InstantiateError::Unlinkable`] (import resolution/type failure),
/// [`InstantiateError::Trap`] (a trap during instantiation), or an
/// unsupported feature.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InstantiateError {
    Unlinkable(&'static str),
    Trap(Trap),
    Unsupported(&'static str),
}

impl From<Trap> for InstantiateError {
    fn from(trap: Trap) -> Self {
        InstantiateError::Trap(trap)
    }
}

impl From<ExecFail> for InstantiateError {
    fn from(fail: ExecFail) -> Self {
        match fail {
            ExecFail::Trap(trap) => InstantiateError::Trap(trap),
            ExecFail::Unsupported(reason) => InstantiateError::Unsupported(reason),
            ExecFail::Exception(_) => {
                InstantiateError::Unsupported("exception during instantiation")
            }
            ExecFail::Terminated => {
                InstantiateError::Unsupported("terminated during instantiation")
            }
        }
    }
}

impl std::fmt::Display for InstantiateError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            InstantiateError::Unlinkable(reason) => write!(f, "link error: {reason}"),
            InstantiateError::Trap(trap) => write!(f, "trap: {trap:?}"),
            InstantiateError::Unsupported(reason) => write!(f, "unsupported: {reason}"),
        }
    }
}

/// A host call the resumable driver must resolve: an *external* host function
/// (registered by [`Store::external_host`] — a JS-API function import) was
/// called from running wasm. The driver runs the embedder's function with
/// `args` while the store is not borrowed, then hands the results back to
/// [`Store::resume`].
#[derive(Debug)]
pub struct HostRequest {
    /// The token [`Store::external_host`] was registered with; the JS-API
    /// maps it back to the JS function it wraps.
    pub token: u64,
    /// The function's arguments, in parameter order.
    pub args: Vec<Value>,
}

/// What a resumable run produced at its next host-call boundary (or the
/// end).
#[derive(Debug)]
pub enum RunProgress {
    /// The invocation finished with these results.
    Finished(Vec<Value>),
    /// The invocation needs an external host call (see [`HostRequest`]).
    Host(HostRequest),
}

/// Default call-depth budget (the corpus's `assert_exhaustion` expects a
/// bounded stack).
pub const DEFAULT_DEPTH_LIMIT: usize = 4096;

/// Cut 11: compiled-to-compiled native re-entry depth budget. Each native
/// level costs a Cranelift frame plus Rust helper/trampoline frames; past
/// this the call helper runs callees through the interpreter (whose own frame
/// budget then applies), so runaway recursion traps like an interpreted run
/// instead of overflowing the native stack. Kept small enough that even the
/// debug build (and a 1 MB host main-thread stack) survives the worst corpus
/// recursion.
pub const NATIVE_CALL_DEPTH: usize = 64;

/// The page size of linear memory, in bytes.
pub const PAGE_SIZE: u64 = 65536;

/// The host's memory and table allocation ceilings. A declaration beyond
/// these is a link error at instantiation rather than an allocator abort; a
/// grow beyond them fails (returns -1), which is the spec's host-limit rule.
pub const MAX_MEMORY_PAGES: u64 = 1 << 14;
pub const MAX_TABLE_ELEMENTS: u64 = 1 << 22;

/// A linear memory's bytes: a handle to the shared byte block the runtime can
/// alias (`Memory.prototype.buffer`), presented as the byte slice the engine
/// addresses.
///
/// Deref keeps the engine's slice-level memory code (`len`, indexing,
/// `copy_from_slice`, `fill`, `to_vec`, …) working over the new storage, so the
/// conversion did not have to be rewritten around a byte-copy API
/// (`.notes/wasm-analysis.md` §7 item 8; the block also carries the base the
/// compiled path's descriptors read).
///
/// # Safety
///
/// Each deref rebuilds the slice from the block's live base ([`SharedBuffer::data_ptr`],
/// which `resize` refreshes) and its current length, so no pointer is cached.
/// A borrow taken here is invalidated by a `resize` that moves the storage, so
/// a caller must not hold one across a grow — the contract the compiled path's
/// descriptors and the JIT's inline element stores already rely on.
#[derive(Debug)]
pub(crate) struct MemoryBytes(SharedBuffer);

impl MemoryBytes {
    /// A zero-filled block of `byte_length` bytes, with storage for up to
    /// `capacity` bytes. A shared memory passes its declared maximum so the
    /// block can absorb every later grow in place (old views keep aliasing it);
    /// an unshared one passes its current length, because the JS-API detaches
    /// the old buffer on a grow anyway.
    fn new(byte_length: usize, capacity: usize) -> Self {
        MemoryBytes(SharedBuffer::new_with_capacity(byte_length, capacity))
    }

    /// The block itself, so an owner can alias these bytes instead of copying
    /// them (the JS-API's `Memory.prototype.buffer`).
    pub(crate) fn block(&self) -> &SharedBuffer {
        &self.0
    }

    /// Grow in place to `byte_length` (never shorter: wasm grows a memory
    /// only). Only a shared memory may use this: its block is allocated at the
    /// declared maximum, so prior SharedArrayBuffers keep aliasing it. Returns
    /// `false` when the block could not be resized and the move failed too.
    fn grow_in_place(&mut self, byte_length: usize) -> bool {
        if self.0.resize(byte_length).is_ok() {
            return true;
        }
        self.move_to_new_block(byte_length)
    }

    /// Move to a fresh block of `byte_length`, copying the live bytes. Returns
    /// `false` if the new block could not be claimed for the engine, which is
    /// what keeps the memory unshareable.
    ///
    /// An unshared grow detaches the previous buffer, and that buffer's storage
    /// *is* this block — detaching it marks the block itself unreachable, so the
    /// memory must leave it behind rather than resizing it in place. This is the
    /// one copy the JS-API costs a grow, and why an unshared grow is the only
    /// place the engine moves its storage.
    fn move_to_new_block(&mut self, byte_length: usize) -> bool {
        let live = self.0.read(0, self.0.byte_length()).unwrap_or_default();
        let block = SharedBuffer::new(byte_length);
        if !block.claim_for_engine() {
            // A fresh block is private, so this cannot happen; refusing the
            // grow is better than addressing a block another agent can reach.
            return false;
        }
        if !live.is_empty() && block.write(0, &live).is_err() {
            // Unreachable: the new block is exactly `byte_length` long and
            // `live` is the old block's length, which never exceeds it.
            return false;
        }
        self.0 = block;
        true
    }
}

impl std::ops::Deref for MemoryBytes {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        // SAFETY: `data_ptr` is the block's live base and `byte_length` its
        // current length, so the range is in bounds and valid for reads; the
        // storage outlives every borrow of it (the handle holds it), and no
        // borrow may be held across a resize (see the type's note).
        unsafe { std::slice::from_raw_parts(self.0.data_ptr(), self.0.byte_length()) }
    }
}

impl std::ops::DerefMut for MemoryBytes {
    fn deref_mut(&mut self) -> &mut [u8] {
        // SAFETY: as `deref`, and the `&mut self` borrow proves no other slice
        // into this memory is live through the engine's own handle.
        unsafe { std::slice::from_raw_parts_mut(self.0.data_ptr(), self.0.byte_length()) }
    }
}

/// A linear memory: growable byte storage plus its declared maximum.
#[derive(Debug)]
pub struct Memory {
    pub(crate) bytes: MemoryBytes,
    max_pages: Option<u64>,
    shared: bool,
}

impl Memory {
    /// A zero-filled memory of `min_pages` pages, capped at `max_pages`.
    ///
    /// A shared memory's block is allocated at the declared maximum so a grow
    /// resizes it in place — every prior SharedArrayBuffer must keep aliasing
    /// the memory — while an unshared memory's block starts at its current
    /// length (a grow moves it, since the old buffer is detached then).
    pub fn new(min_pages: u64, max_pages: Option<u64>, shared: bool) -> Result<Self, &'static str> {
        if min_pages > MAX_MEMORY_PAGES {
            return Err("memory minimum exceeds the host limit");
        }
        if shared && max_pages.is_some_and(|max| max > MAX_MEMORY_PAGES) {
            // A shared memory's block is allocated at the declared maximum.
            return Err("shared memory maximum exceeds the host limit");
        }
        let pages_to_bytes = |pages: u64| -> Result<usize, &'static str> {
            pages
                .checked_mul(PAGE_SIZE)
                .and_then(|bytes| usize::try_from(bytes).ok())
                .ok_or("memory size overflow")
        };
        let byte_length = pages_to_bytes(min_pages)?;
        let capacity = if shared {
            max_pages
                .map(pages_to_bytes)
                .transpose()?
                .unwrap_or(byte_length)
                .max(byte_length)
        } else {
            byte_length
        };
        let bytes = MemoryBytes::new(byte_length, capacity);
        // The engine addresses a linear memory through plain slices, so its
        // storage must never become visible to another agent thread. Claiming it
        // is what makes that so. A shared memory is not claimed: it is only ever
        // reachable from JS (a module cannot declare one, and `memory_matches`
        // refuses to bind one under `workers`).
        if !shared && !bytes.block().claim_for_engine() {
            return Err("linear memory is shared with another agent");
        }
        Ok(Memory {
            bytes,
            max_pages,
            shared,
        })
    }

    /// The memory's byte block, for an owner that must alias it (the JS-API's
    /// `Memory.prototype.buffer`) rather than copy it.
    pub fn block(&self) -> &SharedBuffer {
        self.bytes.block()
    }

    pub fn pages(&self) -> u64 {
        self.bytes.len() as u64 / PAGE_SIZE
    }

    /// Grow by `delta` pages; returns the old size in pages, or `None` when
    /// the growth would exceed the declared maximum (a memory32 is also
    /// capped at 2^16 pages — 4 GiB — even without a declared maximum;
    /// memory64 is only bounded by what a byte vector can address).
    pub fn grow(&mut self, delta: u64, memory64: bool) -> Option<u64> {
        let old = self.pages();
        let new = old.checked_add(delta)?;
        let cap = match self.max_pages {
            Some(max) => max.min(MAX_MEMORY_PAGES),
            None if memory64 => MAX_MEMORY_PAGES,
            None => MAX_MEMORY_PAGES,
        };
        if new > cap {
            return None;
        }
        let byte_len = new.checked_mul(PAGE_SIZE)?;
        let Ok(byte_len) = usize::try_from(byte_len) else {
            return None;
        };
        if self.shared {
            if !self.bytes.grow_in_place(byte_len) {
                return None;
            }
        } else if !self.bytes.move_to_new_block(byte_len) {
            return None;
        }
        Some(old)
    }
}

/// A table instance: reference slots plus its declared maximum.
#[derive(Debug)]
pub struct TableInst {
    elements: Vec<RefValue>,
    max: Option<u64>,
    /// Some instantiated module's **code** can write this cell (`table.set`,
    /// `table.fill`, `table.grow`, `table.init`, `table.copy`), so the element
    /// segments that started it do not fix its contents.
    #[cfg(feature = "compile")]
    wasm_writable: bool,
    /// A reference that can drive an external host function may enter this
    /// cell without the element segments that started it accounting for it: a
    /// JS-API write stored one, or a module whose code writes tables was
    /// instantiated beside an external host. Once set it never clears — a
    /// compiled `call_indirect` through this cell could reach a host call the
    /// compiled path cannot suspend at, so bodies that call through it run
    /// interpreted.
    #[cfg(feature = "compile")]
    host_tainted: bool,
}

impl TableInst {
    fn new(min: u64, max: Option<u64>, init: RefValue) -> Result<Self, &'static str> {
        if min > MAX_TABLE_ELEMENTS {
            return Err("table minimum exceeds the host limit");
        }
        Ok(TableInst {
            elements: vec![init; min as usize],
            max,
            #[cfg(feature = "compile")]
            wasm_writable: false,
            #[cfg(feature = "compile")]
            host_tainted: false,
        })
    }

    /// Grow by `delta` slots, filling with `init`; returns the old size, or
    /// `None` when the growth would exceed the limits (a 32-bit table is
    /// capped at 2^32-1 slots even without a declared maximum).
    fn grow(&mut self, delta: u64, init: RefValue, table64: bool) -> Option<u64> {
        let old = self.elements.len() as u64;
        let new = old.checked_add(delta)?;
        let cap = self
            .max
            .unwrap_or(if table64 {
                usize::MAX as u64
            } else {
                u64::from(u32::MAX)
            })
            .min(MAX_TABLE_ELEMENTS);
        if new > cap {
            return None;
        }
        self.elements.resize(new as usize, init);
        Some(old)
    }
}

/// A tag instance: the exception's payload shape (its function type's
/// parameters; the results are empty by validation).
#[derive(Debug)]
pub struct TagInst {
    ty: FuncType,
    /// The instance and module type index that declared the tag, when it came
    /// from a module (used for cross-module import matching); `None` for
    /// standalone JS-API tags.
    owner: Option<(usize, u32)>,
}

/// A concrete exception: which tag was thrown plus the argument values.
/// Both in-flight exceptions (unwinding to a catch) and `exnref` values
/// reference these cells by id.
#[derive(Debug)]
pub struct ExceptionInst {
    pub tag: usize,
    pub args: Vec<Value>,
}

/// A GC aggregate object (struct or array) in the store's object pool. The
/// owning instance's module owns `ty`, which fixes the field/element storage
/// layout; each data slot is a [`Value`] (packed cells keep the wrapped
/// unsigned bits). Objects are append-only, so ids stay stable.
#[derive(Debug)]
pub struct GcObject {
    /// The instance whose module allocated this object (its type space owns
    /// `ty`).
    pub owner: usize,
    /// The object's type index in the owner's module.
    pub ty: u32,
    pub data: GcData,
}

#[derive(Debug)]
pub enum GcData {
    /// One value per declared struct field.
    Struct(Vec<Value>),
    /// One value per array element.
    Array(Vec<Value>),
}

/// A value handed to [`Store::instantiate`] for one import. Function, global,
/// memory, table, and tag values reference cells/instances that stay alive in
/// the store.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExternVal {
    /// A host function (e.g. the spectest `print*` family).
    HostFunc(usize),
    /// The function at `index` in the full function space of `instance`.
    Func { instance: usize, index: usize },
    /// A shared global cell.
    Global(usize),
    /// A shared memory cell.
    Memory(usize),
    /// A shared table cell.
    Table(usize),
    /// A shared tag cell.
    Tag(usize),
    /// The value exists but its kind is not executable this cut.
    Unsupported(&'static str),
}

/// The canonical identity of a function: instance function spaces alias the
/// target they resolve to, so one function surfaced through any number of
/// import/export chains shares a key (the JS-API's wrapper-object memo).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FuncKey {
    /// A host function (the spectest `print*` family or an external JS
    /// closure registered through [`Store::external_host`]).
    Host(usize),
    /// The `defined`-th function declared by `instance`.
    Owned { instance: usize, defined: usize },
}

/// Where a function index ultimately executes: a host routine or a defined
/// body of some instance.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FuncTarget {
    Host(usize),
    Owned { instance: usize, defined: usize },
}

/// A host function: the spectest `print*` family is type-only (no body, no
/// results), while the JS-API's function imports are *external* — their
/// results come from the embedder when a resumable run reaches a
/// [`HostRequest`].
struct HostFunc {
    ty: FuncType,
    token: Option<u64>,
}

/// A module instance: the module (code, types, exports) plus its index
/// spaces. Globals, memories, tables, and tags are cell ids into the owning
/// store, so imports alias the exporter's cells; functions are flattened
/// [`FuncTarget`]s. Data and element segments are retained per instance for
/// the bulk-memory instructions (active segments are dropped after use).
pub struct Instance {
    module: Module,
    funcs: Vec<FuncTarget>,
    tables: Vec<usize>,
    globals: Vec<usize>,
    memories: Vec<usize>,
    tags: Vec<usize>,
    element_segments: Vec<Option<Vec<RefValue>>>,
    data_segments: Vec<Option<Vec<u8>>>,
    depth_limit: usize,
    /// Per-body structural maps (`end`/`else` positions), computed once per
    /// body on the first branch into it and cached here. Recomputing per
    /// branch made every `br`/`br_if`/`br_table`/`if`/`else`/catch dispatch
    /// scan the whole body with two allocations.
    body_maps: Vec<Option<Rc<BodyMap>>>,
    /// Cut 11: one optional compiled entry per module-defined function
    /// (parallel to `Module::bodies`); `None` keeps the interpreter path.
    #[cfg(feature = "compile")]
    compiled: Vec<Option<crate::compile::CompiledFunc>>,
    /// Cut 11: per module-defined body (parallel to `Module::bodies`), the
    /// compiled entry's address, or 0 where the body stays interpreted. A
    /// compiled body reaches this table through the scratch region's metadata
    /// slot (`compile::ENTRIES_SLOT`) to call a compiled callee directly.
    #[cfg(feature = "compile")]
    entries: Vec<u64>,
    /// Cut 11 Wave 3: per module-defined body (parallel to `Module::bodies`),
    /// whether its direct callee graph can reach an external host function (a
    /// function import resolved to a token'd host). The compiled path cannot
    /// suspend at an external host boundary, so such bodies run interpreted;
    /// later instances importing a function of this one consult this when
    /// deciding their own bodies.
    #[cfg(feature = "compile")]
    host_reachable: Vec<bool>,
}

/// An embedder-installed synchronous host call: with one installed, compiled
/// bodies may call an external host function (an imported JS closure) without
/// leaving the native frame. `context` is opaque to the engine; `call` runs
/// host function `token` with `args` and writes the declared results into
/// `out`. `false` means the call failed and the embedder parked the failure on
/// the store ([`Store::park_exception`] for a JS exception, or nothing for a
/// machine-level error the embedder reports itself); the engine then unwinds a
/// parked exception exactly like a thrown one, catchable by `try_table`.
///
/// Available in every build so an embedder can install it unconditionally;
/// without the native backend (`compile` feature) no body compiles, so an
/// installed driver simply never runs.
#[derive(Clone, Copy)]
pub struct HostCall {
    pub context: u64,
    pub call: fn(context: u64, token: u64, args: &[Value], out: &mut [Value]) -> bool,
}

/// The store: every live instance plus the shared pools they reference.
pub struct Store {
    pub instances: Vec<Instance>,
    host_funcs: Vec<HostFunc>,
    globals: Vec<Value>,
    global_types: Vec<GlobalType>,
    memories: Vec<Memory>,
    memory_types: Vec<MemType>,
    tables: Vec<TableInst>,
    table_types: Vec<TableType>,
    tags: Vec<TagInst>,
    exceptions: Vec<ExceptionInst>,
    /// Live GC struct/array objects; ids double as `RefValue::Struct/Array`
    /// payloads.
    objects: Vec<GcObject>,
    /// Runs suspended at an external-host-call boundary, innermost last
    /// ([`Store::start`] parks here; [`Store::resume`] pops and continues).
    suspended: Vec<Suspended>,
    /// A termination request channel: the flag the host sets to stop a
    /// running execution, shared with the agent that owns the run. `None`
    /// for a store no host attached one to, whose compiled bodies point
    /// their probe at [`TERMINATION_NEVER`] instead.
    termination: Option<Arc<AtomicBool>>,
    /// Cut 11 test hook: when true, even compiled bodies run on the
    /// interpreter (lets the equivalence tests compare both paths).
    #[cfg(feature = "compile")]
    compile_off: bool,
    /// The embedder's synchronous host-call driver, when it installed one:
    /// while present, reaching an external host is no reason for a body to
    /// stay interpreted.
    host_call: Option<HostCall>,
    /// Cut 11: an error the call helper could not express as a trap code
    /// (an external host boundary, an escaping exception, an unsupported
    /// form), parked here so the compiled caller surfaces the exact error
    /// the interpreter would have produced. Also where a synchronous host
    /// driver leaves the exception it threw ([`Store::park_exception`]).
    pending_error: Option<ExecFail>,
    /// Cut 11: current compiled-to-compiled native call depth. Above
    /// [`NATIVE_CALL_DEPTH`] the call helper routes callees through the
    /// interpreter instead, bounding the native stack so the interpreter's
    /// exhaustion semantics still hold for runaway recursion.
    #[cfg(feature = "compile")]
    native_depth: usize,
    /// Cut 11: per-native-depth buffers for compiled-to-compiled re-entry,
    /// reused across calls. Allocating them per call (two descriptor words per
    /// module memory, a cell and a word per used global, and a `SCRATCH_SLOTS`
    /// scratch) was several `Vec`s per call, including a 2 KiB scratch. Indexed
    /// by depth, so a nested call never disturbs an outer level's buffers.
    #[cfg(feature = "compile")]
    native_frames: Vec<NativeFrame>,
}

impl Default for Store {
    fn default() -> Self {
        Self::new()
    }
}

/// The flag a store with no host-supplied termination channel points its
/// compiled scratch slot at. Never set, so such a store's compiled loops
/// branch to [`ExecFail::Terminated`] only when a request exists.
static TERMINATION_NEVER: AtomicBool = AtomicBool::new(false);

/// Cut 11: the `memory.grow` runtime helper called from compiled bodies
/// through a helper-signature `call_indirect` (its address rides the entry
/// ABI as param 9). `memory` is a module memory index (imports first); the
/// helper resolves it to the instance's store cell, grows the backing `Vec`
/// through the store (enforcing the cell's declared maximum and the memory32
/// 2^16-page cap), then rewrites the caller-owned descriptor entry at `desc`
/// — data pointer, then byte length — so later compiled accesses see the
/// reallocated buffer (a `Vec` data pointer is unstable across a resize).
/// Returns the old page count, or `u64::MAX` (-1) when the growth would
/// exceed the limits (the descriptor is then untouched).
///
/// # Safety
///
/// The caller (a compiled body running under [`Store::start_owned`]) holds
/// `&mut self` for the whole call, so `store` stays valid and uniquely
/// borrowed; `desc` points into the caller-owned descriptor array, which
/// stays alive for the call. The instance/memory indices come from a
/// validated module, so the store-cell lookups always resolve.
#[cfg(feature = "compile")]
pub unsafe extern "C" fn memory_grow_helper(
    store: *mut Store,
    instance: u64,
    memory: u64,
    delta: u64,
    desc: *mut u64,
) -> u64 {
    // SAFETY: the caller (a compiled body running under `Store::start_owned`)
    // holds `&mut self` for the whole call, so the raw store pointer stays
    // valid and uniquely borrowed; `desc` points into the caller-owned
    // descriptor array, which stays alive for the call. The instance/memory
    // indices come from a validated module, so the lookups always resolve.
    let store = unsafe { &mut *store };
    let cell = store
        .instances
        .get(instance as usize)
        .and_then(|inst| inst.memories.get(memory as usize))
        .copied();
    let Some(cell) = cell else {
        return u64::MAX;
    };
    match store.grow_memory(cell, delta) {
        Some(old) => {
            let grown = &store.memories[cell];
            unsafe {
                *desc = grown.bytes.as_ptr() as u64;
                *desc.add(1) = grown.bytes.len() as u64;
            }
            old
        }
        None => u64::MAX,
    }
}

/// Decode one u64 call slot into an interpreter value of `ty` (the compiled
/// entry ABI's argument marshaling, inverted). Numeric types decode directly;
/// a reference type decodes its token (the lowerable subset only carries
/// null/function/external/i31 references). Returns `None` for an unsupported
/// type or an unencodable token.
#[cfg(feature = "compile")]
fn value_from_call_slot(ty: ValType, slot: u64) -> Option<Value> {
    match ty {
        ValType::I32 => Some(Value::I32(slot as u32 as i32)),
        ValType::I64 => Some(Value::I64(slot as i64)),
        ValType::F32 => Some(Value::F32(slot as u32)),
        ValType::F64 => Some(Value::F64(slot)),
        // Any reference parameter decodes by token: the lowerable subset only
        // ever carries null/function/external/i31 references across a
        // boundary, and the token carries its own kind.
        ValType::Ref(_) => crate::values::token_to_ref(slot),
        _ => None,
    }
}

/// Encode an interpreter value into its u64 call slot (numeric types, plus
/// null/function references as their tokens).
#[cfg(feature = "compile")]
fn value_to_call_slot(value: Value) -> Option<u64> {
    match value {
        Value::I32(bits) => Some(bits as u32 as u64),
        Value::I64(bits) => Some(bits as u64),
        Value::F32(bits) => Some(u64::from(bits)),
        Value::F64(bits) => Some(bits),
        Value::Ref(_) => crate::values::ref_to_token(value),
        _ => None,
    }
}

/// Cut 11: the call helper for compiled bodies (its address rides the entry
/// ABI as param 10). It resolves the call target the same way the interpreter
/// would and runs it to completion through the interpreter engine — compiled
/// bodies call out rather than re-entering other compiled bodies, which keeps
/// the native stack bounded and preserves the interpreter's frame-depth and
/// host-boundary semantics exactly. Arguments arrive as u64 slots at
/// `scratch[0..params)`; the results overwrite `scratch[0..results)`. After
/// the callee runs (success or trap — wasm traps do not roll back growth)
/// the caller's memory descriptors at `mems` are refreshed from the store, so
/// later compiled accesses see any memory the callee grew. Returns a trap
/// code (0 = ok); a non-trap error is parked on the store and the
/// [`crate::compile::TRAP_PENDING_ERROR`] sentinel returned.
///
/// `mode` selects the operation: `0` = direct call to function index-space
/// entry `x` (`y`/`z` unused); `1` = `call_indirect` through table `x` at
/// element `y`, type-checked against `z`; `2` = `call_ref` on the function
/// token `x`, type-checked against `z`; `3` = `table.get` at table `x` slot
/// `y`, token written to `scratch[0]`; `4` = `table.set` of token `z` at
/// table `x` slot `y`; `5`-`8` = the bulk-memory ops (see [`bulk_op`]);
/// `9`-`14` = the table bulk ops (see [`table_bulk_op`]); `15` = a `throw`
/// of tag index-space entry `x` whose payload rides `scratch[0..nargs)`,
/// parked as an in-flight exception (see [`throw_op`]); `16` = a `throw_ref`
/// re-raising the exception whose pool id is `x` (see [`rethrow_op`]);
/// `17`/`18` = `global.get`/`global.set` over any global index-space entry
/// (see [`global_op`]);
/// `40`/`41` = `extern.convert_any`/`any.convert_extern` re-tagging the
/// token `x` (see [`gc_convert_op`]); `50`-`56` = the array bulk ops (see
/// [`array_bulk_op`]); `60` = the `ref.test`/`ref.cast` type match check
/// (see [`ref_cast_op`]); `70` = a v128 register op mirroring `simd_exec`
/// over operands in `scratch` (see [`simd_op`]); `71`-`74` = the v128
/// memory/shuffle ops (see [`v128_mem`]).
///
/// # Safety
///
/// The caller (a compiled body running under [`Store::start_owned`]) holds
/// `&mut self` for the whole call, so `store` stays valid and uniquely
/// borrowed; `scratch` and `mems` point into caller-owned buffers that stay
/// alive for the call. The instance/table/type indices come from a validated
/// module.
#[cfg(feature = "compile")]
pub unsafe extern "C" fn wasm_call_helper(
    store: *mut Store,
    instance: u64,
    mode: u64,
    x: u64,
    y: u64,
    z: u64,
    nargs: u64,
    scratch: *mut u64,
    mems: *mut u64,
) -> i32 {
    let code_of = crate::compile::code_of_trap;
    let store_ptr = store;
    let store = unsafe { &mut *store_ptr };
    // A compiled `throw` (mode 15) or `throw_ref` (mode 16) parks an
    // in-flight exception as a pending error for the entry to drain (no
    // compiled body can contain a `try_table` catch, so the exception always
    // escapes the native path).
    if mode == 15 || mode == 16 {
        if mode == 15 {
            return throw_op(store, instance, x, nargs, scratch);
        }
        return rethrow_op(store, x);
    }
    // A compiled exception dispatch (modes 19-20) tests a parked exception
    // against a `try_table` clause tag and spills a matched payload.
    if mode == 19 || mode == 20 {
        return exception_dispatch_op(store, instance, mode, x, scratch);
    }
    // A compiled `global.get` (17) / `global.set` (18) accesses the store
    // cell directly (imported and call-bearing globals never ride the `gvals`
    // snapshot; see [`global_op`]).
    if mode == 17 || mode == 18 {
        return global_op(store, instance, mode, x, scratch);
    }
    // Compiled GC aggregate ops (modes 30-38) mirror the interpreter's
    // struct/array semantics against the store's object pool.
    if (30..=38).contains(&mode) {
        return gc_op(store, instance, mode, x, y, z, nargs, scratch);
    }
    // Compiled extern/any conversion (modes 40-41) re-tag a reference token.
    if mode == 40 || mode == 41 {
        return gc_convert_op(store, mode, x, scratch);
    }
    // Compiled array bulk ops (modes 50-56) mirror the interpreter's array
    // segment/fill/copy semantics against the store's object pool.
    if (50..=56).contains(&mode) {
        return array_bulk_op(store, instance, mode, x, y, z, nargs, scratch);
    }
    // A compiled ref.test/ref.cast match check (mode 60) runs the runtime
    // type-lattice test against the store.
    if mode == 60 {
        return ref_cast_op(store, instance, x, y, z, scratch);
    }
    // A compiled v128 register op (mode 70) reproduces the interpreter's
    // `simd_exec` over operands spilled to the caller-owned scratch.
    if mode == 70 {
        return simd_op(store, x, y, scratch);
    }
    // Compiled v128 memory/shuffle ops (modes 71-74) mirror the interpreter's
    // vector loads/stores over a bounds-checked effective address.
    if (71..=74).contains(&mode) {
        return v128_mem(store, mode, x, y, z, scratch);
    }
    // Table reads/writes (modes 3/4), the bulk-memory ops (modes 5-8), and
    // the table bulk ops (modes 9-14) resolve cells/segments directly.
    if (3..=14).contains(&mode) {
        if mode == 3 || mode == 4 {
            return table_op(store, instance, mode, x, y, z, scratch);
        }
        if mode <= 8 {
            return bulk_op(store, instance, mode, x, y, scratch);
        }
        return table_bulk_op(store, instance, mode, x, y, scratch);
    }
    // Resolve the target and the declared type with immutable reads only,
    // dropping every borrow before the store is mutated below.
    let caller = match store.instances.get(instance as usize) {
        Some(instance) => instance,
        None => return code_of(Trap::UnknownFunction),
    };
    // Resolve the target and the declared type's shape with immutable reads
    // only, dropping every borrow before the store is mutated below. The type
    // is materialized only on the interpreted fallback, which needs the
    // parameter types to decode the argument slots.
    let (nparams, nresults, target) = match mode {
        0 => {
            let Some(ty) = store.func_type_ref(instance as usize, x as usize) else {
                return code_of(Trap::UnknownFunction);
            };
            let Some(target) = caller.funcs.get(x as usize).copied() else {
                return code_of(Trap::UnknownFunction);
            };
            (ty.params.len(), ty.results.len(), target)
        }
        1 => {
            let Some(ty) = caller.module.func_at(z as u32) else {
                return code_of(Trap::UnknownFunction);
            };
            let (nparams, nresults) = (ty.params.len(), ty.results.len());
            let Some(cell) = caller.tables.get(x as usize).copied() else {
                return code_of(Trap::OutOfBoundsTableAccess);
            };
            let Some(table) = store.tables.get(cell) else {
                return code_of(Trap::OutOfBoundsTableAccess);
            };
            let Some(&entry) = table.elements.get(y as usize) else {
                return code_of(Trap::UndefinedElement);
            };
            let RefValue::Func(address) = entry else {
                return code_of(Trap::UninitializedElement);
            };
            let Some(target) = store
                .instances
                .get(address.instance)
                .and_then(|i| i.funcs.get(address.index))
                .copied()
            else {
                return code_of(Trap::UnknownFunction);
            };
            if !store.func_type_matches(&caller.module, z as u32, target) {
                return code_of(Trap::IndirectCallTypeMismatch);
            }
            (nparams, nresults, target)
        }
        _ => {
            // `call_ref`: `x` is a function token (mode 2; anything else is
            // an internal error, not a wasm trap). A null reference is the
            // null-function-reference trap.
            let Some(value) = crate::values::token_to_ref(x) else {
                return crate::compile::TRAP_PENDING_ERROR;
            };
            let Value::Ref(RefValue::Func(address)) = value else {
                return code_of(Trap::NullFunctionReference);
            };
            let Some(ty) = caller.module.func_at(z as u32) else {
                return code_of(Trap::UnknownFunction);
            };
            let (nparams, nresults) = (ty.params.len(), ty.results.len());
            let Some(target) = store
                .instances
                .get(address.instance)
                .and_then(|i| i.funcs.get(address.index))
                .copied()
            else {
                return code_of(Trap::UnknownFunction);
            };
            if !store.func_type_matches(&caller.module, z as u32, target) {
                return code_of(Trap::IndirectCallTypeMismatch);
            }
            (nparams, nresults, target)
        }
    };
    if nparams as u64 != nargs {
        store.set_pending_error(ExecFail::Unsupported("compiled call arity"));
        return crate::compile::TRAP_PENDING_ERROR;
    }
    if let FuncTarget::Host(id) = target
        && let Some(token) = store.host_funcs.get(id).and_then(|host| host.token)
    {
        // A token'd host import is an external host function (a JS-API
        // closure). With a synchronous host-call driver installed the
        // compiled body calls it right here, results landing in the caller's
        // slots; a failure the embedder parked unwinds like a thrown
        // exception. Without a driver the body should never have compiled
        // (the reachability analysis keeps it interpreted), so report it
        // rather than call the host incorrectly.
        let Some(host_call) = store.host_call else {
            store.set_pending_error(ExecFail::Unsupported(
                "external host function in compiled wasm without a host driver",
            ));
            return crate::compile::TRAP_PENDING_ERROR;
        };
        let ty = match mode {
            0 => store.func_type_ref(instance as usize, x as usize).cloned(),
            _ => store
                .instances
                .get(instance as usize)
                .and_then(|inst| inst.module.func_at_cloned(z as u32)),
        };
        let Some(ty) = ty else {
            return code_of(Trap::UnknownFunction);
        };
        let decoded = (|| -> Option<(Vec<Value>, Vec<Value>)> {
            let mut args = Vec::with_capacity(ty.params.len());
            let mut word = 0usize;
            for param in &ty.params {
                let value = match param {
                    ValType::V128 => {
                        let lo = unsafe { *scratch.add(word) };
                        let hi = unsafe { *scratch.add(word + 1) };
                        Value::V128([lo, hi])
                    }
                    other => {
                        let slot = unsafe { *scratch.add(word) };
                        value_from_call_slot(*other, slot)?
                    }
                };
                word += if matches!(param, ValType::V128) { 2 } else { 1 };
                args.push(value);
            }
            let mut out = Vec::with_capacity(ty.results.len());
            for result in &ty.results {
                out.push(default_value(*result).ok()?);
            }
            Some((args, out))
        })();
        let Some((args, mut out)) = decoded else {
            store.set_pending_error(ExecFail::Unsupported(
                "unsupported value across a compiled host call",
            ));
            return crate::compile::TRAP_PENDING_ERROR;
        };
        // The embedder's driver may re-enter the JS-API and therefore this
        // store; no reference to it is held across the call.
        let ok = (host_call.call)(host_call.context, token, &args, &mut out);
        let store = unsafe { &mut *store_ptr };
        if !ok {
            return crate::compile::TRAP_PENDING_ERROR;
        }
        let mut word = 0usize;
        for (result, value) in ty.results.iter().zip(out.iter()) {
            match value {
                Value::V128([lo, hi]) => unsafe {
                    *scratch.add(word) = *lo;
                    *scratch.add(word + 1) = *hi;
                },
                other => {
                    let Some(slot) = value_to_call_slot(*other) else {
                        store.set_pending_error(ExecFail::Unsupported(
                            "unsupported result across a compiled host call",
                        ));
                        return crate::compile::TRAP_PENDING_ERROR;
                    };
                    unsafe { *scratch.add(word) = slot };
                }
            }
            word += if matches!(result, ValType::V128) {
                2
            } else {
                1
            };
        }
        // A host function may have grown a memory the caller cached.
        refresh_descriptors(store, instance, mems);
        return crate::compile::TRAP_NONE;
    }
    // Native compiled-to-compiled re-entry: when the callee is itself a
    // compiled module-defined function and we are inside the native depth
    // budget, run it natively — each native level carries its own
    // descriptor/global/scratch buffers. A callee the lazy tier has not
    // reached yet compiles here first (`ensure_compiled`). Deeper chains (or
    // interpreted or host callees) fall through to the interpreter path below,
    // which preserves the interpreter's exhaustion semantics and bounds the
    // native stack.
    let native = match target {
        FuncTarget::Owned {
            instance: own,
            defined,
        } if !store.compile_off && store.native_depth < NATIVE_CALL_DEPTH => {
            store.ensure_compiled(own, defined).map(|func| (own, func))
        }
        _ => None,
    };
    if let Some((own, native_ptr)) = native {
        store.native_depth += 1;
        // SAFETY: the native entry and its buffers are handled inside
        // `run_native_callee` (callee-owned buffers stay alive for the call;
        // `store` stays uniquely borrowed by this whole helper invocation).
        let code = unsafe {
            run_native_callee(
                store as *mut Store,
                native_ptr,
                own,
                NativeCall {
                    argc: nparams,
                    nout: nresults,
                    args_out: scratch,
                    caller_instance: instance as usize,
                    caller_mems: mems,
                },
            )
        };
        store.native_depth -= 1;
        return code;
    }
    // The interpreted fallback is the one place this path needs the parameter
    // types themselves.
    let params = match mode {
        0 => store.func_params(instance as usize, x as usize),
        _ => store
            .instances
            .get(instance as usize)
            .and_then(|inst| inst.module.func_at(z as u32))
            .map(|ty| ty.params.clone()),
    };
    let Some(params) = params else {
        return code_of(Trap::UnknownFunction);
    };
    // Decode the argument slots (numeric values, function tokens for
    // function-reference parameters, or a v128 as two words) in parameter
    // order.
    let mut args = Vec::with_capacity(params.len());
    let mut word = 0usize;
    for param in &params {
        match param {
            ValType::V128 => {
                let lo = unsafe { *scratch.add(word) };
                let hi = unsafe { *scratch.add(word + 1) };
                args.push(Value::V128([lo, hi]));
                word += 2;
            }
            _ => {
                let slot = unsafe { *scratch.add(word) };
                word += 1;
                match value_from_call_slot(*param, slot) {
                    Some(value) => args.push(value),
                    None => {
                        store.set_pending_error(ExecFail::Unsupported(
                            "unsupported value across a compiled call",
                        ));
                        return crate::compile::TRAP_PENDING_ERROR;
                    }
                }
            }
        }
    }
    // Run the callee through the interpreter (compile off for the whole
    // subtree): identical semantics, bounded native stack.
    let previous = store.compile_off;
    store.compile_off = true;
    let outcome = store.run_target(target, &args);
    store.compile_off = previous;
    // The callee may have grown a memory (its `Vec` reallocated): refresh
    // the caller-owned descriptors so later compiled accesses see the new
    // data pointer/length. Growth persists across traps, so do this on every
    // return from the run.
    refresh_descriptors(store, instance, mems);
    match outcome {
        Ok(results) => {
            let mut word = 0usize;
            for result in results.iter() {
                match result {
                    Value::V128([lo, hi]) => {
                        unsafe {
                            *scratch.add(word) = *lo;
                            *scratch.add(word + 1) = *hi;
                        }
                        word += 2;
                    }
                    _ => {
                        let Some(slot) = value_to_call_slot(*result) else {
                            store.set_pending_error(ExecFail::Unsupported(
                                "unsupported result across a compiled call",
                            ));
                            return crate::compile::TRAP_PENDING_ERROR;
                        };
                        unsafe { *scratch.add(word) = slot };
                        word += 1;
                    }
                }
            }
            crate::compile::TRAP_NONE
        }
        Err(ExecFail::Trap(trap)) => code_of(trap),
        Err(error) => {
            store.set_pending_error(error);
            crate::compile::TRAP_PENDING_ERROR
        }
    }
}

/// Cut 11: one native call level's buffers, kept for the life of the store and
/// reused by every call at that depth (see `Store::native_frames`).
#[cfg(feature = "compile")]
#[derive(Default)]
struct NativeFrame {
    /// Memory descriptors: a data pointer and a byte length per module memory.
    descriptors: Vec<u64>,
    /// The callee's used-global cells, in `gvals` order.
    cells: Vec<usize>,
    /// The callee's global values.
    gvals: Vec<u64>,
    /// Argument/result slots for the callee's own call sites.
    scratch: Vec<u64>,
}

/// The caller-side buffers a native compiled re-entry (Wave 3) hands to the
/// callee: the argument slots the caller already spilled (also where results
/// land), plus the caller's instance index and descriptor pointer so the
/// callee's memory growth can be refreshed back after the call.
#[cfg(feature = "compile")]
struct NativeCall {
    argc: usize,
    nout: usize,
    args_out: *mut u64,
    caller_instance: usize,
    caller_mems: *mut u64,
}

/// Run a compiled callee natively from the call helper (Wave 3 direct
/// compiled-to-compiled re-entry). The callee's arguments already sit in the
/// caller's scratch at `call.args_out`; the callee writes its results back
/// there and gets fresh caller-owned buffers for its own memories
/// (descriptors), used globals, and internal-call scratch. Its global
/// mutations are flushed back to the store's cells on return (writes persist
/// across traps), and the caller's memory descriptors are refreshed in case
/// the callee grew a memory. Returns the callee entry's trap code.
///
/// # Safety
///
/// `store` stays valid and uniquely borrowed for the whole call;
/// `native_ptr` points at a compiled entry kept alive by its instance;
/// `call.args_out`/`call.caller_mems` are the caller's buffers, alive for the
/// call; the buffers live on the store and are reused at this depth, so the
/// native call sets no new allocation up.
#[cfg(feature = "compile")]
unsafe fn run_native_callee(
    store: *mut Store,
    native_ptr: *const crate::compile::CompiledFunc,
    own: usize,
    call: NativeCall,
) -> i32 {
    let func = unsafe { &*native_ptr };
    let store_ref = unsafe { &mut *store };
    // This depth's buffers, taken out of the store for the call so the flush
    // below can borrow the store mutably again; they go back with their
    // allocations intact.
    let depth = store_ref.native_depth;
    while store_ref.native_frames.len() <= depth {
        store_ref.native_frames.push(NativeFrame::default());
    }
    let mut frame = std::mem::take(&mut store_ref.native_frames[depth]);
    // The callee's memory descriptors, from its own instance's cells.
    frame.descriptors.clear();
    for cell in &store_ref.instances[own].memories {
        match store_ref.memories.get(*cell) {
            Some(memory) => {
                frame.descriptors.push(memory.bytes.as_ptr() as u64);
                frame.descriptors.push(memory.bytes.len() as u64);
            }
            None => {
                frame.descriptors.push(0);
                frame.descriptors.push(0);
            }
        }
    }
    // The callee's used globals ride this level's buffer, seeded from its
    // cells (word layout per `seed_globals_into`) and flushed back after the
    // call. The scratch was zeroed when this depth first allocated it; every
    // read of it is preceded by the caller's spill.
    let used = func.used_globals();
    frame.cells.clear();
    frame.cells.extend(
        used.iter()
            .map(|index| store_ref.instances[own].globals[*index as usize]),
    );
    seed_globals_into(store_ref, &frame.cells, &mut frame.gvals);
    if frame.scratch.len() < crate::compile::SCRATCH_WORDS {
        frame.scratch.resize(crate::compile::SCRATCH_WORDS, 0);
    }
    // A frame is reused across callees, so re-point its metadata slots at
    // whichever instance this call targets and at this store's termination
    // flag (the compiled loop header's probe reads it).
    frame.scratch[crate::compile::ENTRIES_SLOT] = store_ref.instances[own].entries.as_ptr() as u64;
    frame.scratch[crate::compile::TERMINATION_SLOT] = store_ref.termination_flag_ptr();
    let runtime = crate::compile::CompiledRuntime {
        store: store as u64,
        instance: own as u64,
        grow: memory_grow_helper as *const () as usize as u64,
        call: wasm_call_helper as *const () as usize as u64,
        scratch: frame.scratch.as_ptr() as u64,
    };
    // SAFETY: enforced by `CompiledFunc::call_raw`'s contract (the buffers
    // above stay alive for the call).
    let code = unsafe {
        func.call_raw(
            call.args_out,
            call.argc as u64,
            frame.descriptors.as_ptr(),
            frame.descriptors.len() as u64,
            frame.gvals.as_mut_ptr(),
            call.args_out,
            call.nout as u64,
            runtime,
        )
    };
    // Flush the callee's global writes back to its cells (survive traps) and
    // refresh the caller's descriptors (the callee may have grown a memory
    // shared with the caller, or any memory the caller later touches).
    let store_ref = unsafe { &mut *store };
    flush_globals(store_ref, &frame.cells, &frame.gvals);
    store_ref.native_frames[depth] = frame;
    refresh_descriptors(store_ref, call.caller_instance as u64, call.caller_mems);
    code
}

/// A compiled exception dispatch (runtime helper modes 19-20), the catch side
/// of the native `try_table` wave. The store's parked pending error is either
/// an in-flight exception (`ExecFail::Exception`) — catchable — or a trap or
/// other error that must propagate. Mode 19 (`x` = a `try_table` clause's tag,
/// in this instance's tag index space; `u64::MAX` for `catch_all`/`catch_all_ref`)
/// writes 1 to `scratch[0]` when the parked error is an exception whose tag cell
/// equals the clause's resolved cell — the interpreter's clause match, imported
/// aliases included — and 0 otherwise (a parked trap never matches). Mode 20
/// consumes the pending error (so a matched catch cannot let the same exception
/// escape later) and writes what the clause receives to `scratch[0..]` as call
/// slots (a v128 param takes two words); `x` selects it: 0 the tag payload
/// alone, 1 the payload followed by the exception-reference token
/// (`catch_ref`), 2 the token alone (`catch_all_ref`, whose tag — and so the
/// payload width — the lowering does not know).
#[cfg(feature = "compile")]
fn exception_dispatch_op(
    store: &mut Store,
    instance: u64,
    mode: u64,
    x: u64,
    scratch: *mut u64,
) -> i32 {
    match mode {
        19 => {
            let matched = match &store.pending_error {
                Some(ExecFail::Exception(exn)) => store.exceptions.get(*exn).is_some_and(|exn| {
                    if x == u64::MAX {
                        true
                    } else {
                        store
                            .instances
                            .get(instance as usize)
                            .and_then(|inst| inst.tags.get(x as usize))
                            .is_some_and(|cell| exn.tag == *cell)
                    }
                }),
                _ => false,
            };
            unsafe {
                *scratch = u64::from(matched);
            }
            crate::compile::TRAP_NONE
        }
        _ => {
            // Consume the parked exception and spill its payload (a matched
            // catch must not let it escape the body later). `x` selects what
            // the clause receives: 0 = the tag payload only (the lowering
            // reads nothing for a plain `catch`/`catch_all`), 1 = payload then
            // the exception-reference token (`catch_ref`), 2 = only the token
            // (`catch_all_ref`, whose tag — and so its payload width — the
            // lowering does not know).
            let Some(ExecFail::Exception(exn)) = store.pending_error.take() else {
                return crate::compile::TRAP_NONE;
            };
            if x == 2 {
                unsafe {
                    *scratch = crate::values::REF_EXN_TAG | exn as u64;
                }
                return crate::compile::TRAP_NONE;
            }
            let append_ref = x != 0;
            let Some(exception) = store.exceptions.get(exn) else {
                return crate::compile::TRAP_NONE;
            };
            let args = exception.args.clone();
            let params = store
                .tags
                .get(exception.tag)
                .map(|tag| tag.ty.params.clone())
                .unwrap_or_default();
            let mut word = 0usize;
            for (arg, ty) in args.iter().zip(&params) {
                match ty {
                    ValType::V128 => {
                        let Value::V128([lo, hi]) = arg else { break };
                        unsafe {
                            *scratch.add(word) = *lo;
                            *scratch.add(word + 1) = *hi;
                        }
                        word += 2;
                    }
                    _ => {
                        let Some(slot) = value_to_call_slot(*arg) else {
                            break;
                        };
                        unsafe {
                            *scratch.add(word) = slot;
                        }
                        word += 1;
                    }
                }
            }
            if append_ref {
                let token = crate::values::REF_EXN_TAG | exn as u64;
                unsafe {
                    *scratch.add(word) = token;
                }
            }
            crate::compile::TRAP_NONE
        }
    }
}

/// A compiled `table.get` (mode 3) or `table.set` (mode 4): resolve the
/// instance's table `x`, bounds-check slot `y`, and read/write the element.
/// A `table.get` writes the element's token to `scratch[0]`.
#[cfg(feature = "compile")]
fn table_op(
    store: &mut Store,
    instance: u64,
    mode: u64,
    x: u64,
    y: u64,
    z: u64,
    scratch: *mut u64,
) -> i32 {
    let code_of = crate::compile::code_of_trap;
    let Some(cell) = store
        .instances
        .get(instance as usize)
        .and_then(|inst| inst.tables.get(x as usize))
        .copied()
    else {
        return code_of(Trap::OutOfBoundsTableAccess);
    };
    let Some(len) = store.tables.get(cell).map(|table| table.elements.len()) else {
        return code_of(Trap::OutOfBoundsTableAccess);
    };
    if y as usize >= len {
        return code_of(Trap::OutOfBoundsTableAccess);
    }
    if mode == 3 {
        let entry = store.tables[cell].elements[y as usize];
        let Some(token) = crate::values::ref_to_token(Value::Ref(entry)) else {
            store.set_pending_error(ExecFail::Unsupported(
                "unsupported table element across a compiled table.get",
            ));
            return crate::compile::TRAP_PENDING_ERROR;
        };
        unsafe {
            *scratch = token;
        }
        crate::compile::TRAP_NONE
    } else {
        let Some(value) = crate::values::token_to_ref(z) else {
            store.set_pending_error(ExecFail::Unsupported(
                "unsupported table element across a compiled table.set",
            ));
            return crate::compile::TRAP_PENDING_ERROR;
        };
        let Value::Ref(reference) = value else {
            return crate::compile::TRAP_PENDING_ERROR;
        };
        store.tables[cell].elements[y as usize] = reference;
        crate::compile::TRAP_NONE
    }
}

/// A compiled bulk-memory op (runtime helper modes 5-8). The operand slots
/// (addresses/offsets/length, each a u64) ride `scratch[0..3]`:
/// `memory.copy` (5, `x`=dst memory, `y`=src memory), `memory.fill` (6,
/// `x`=memory, value in slot 1), `memory.init` (7, `x`=data index, `y`=
/// memory), `data.drop` (8, `x`=data index). Bounds failures are
/// `OutOfBoundsMemoryAccess`, mirroring the interpreter exactly (overlapping
/// copies move through a temporary; a dropped data segment is empty).
#[cfg(feature = "compile")]
fn bulk_op(store: &mut Store, instance: u64, mode: u64, x: u64, y: u64, scratch: *mut u64) -> i32 {
    let code_of = crate::compile::code_of_trap;
    let Some(inst) = store.instances.get(instance as usize) else {
        return code_of(Trap::UnknownFunction);
    };
    let slot = |i: usize| unsafe { *scratch.add(i) };
    match mode {
        5 => {
            // memory.copy: dst address, src address, length.
            let Some(&dst_cell) = inst.memories.get(x as usize) else {
                return code_of(Trap::OutOfBoundsMemoryAccess);
            };
            let Some(&src_cell) = inst.memories.get(y as usize) else {
                return code_of(Trap::OutOfBoundsMemoryAccess);
            };
            let (dst, src, len) = (slot(0), slot(1), slot(2));
            let Some(dst_size) = store.memories.get(dst_cell).map(|m| m.bytes.len() as u64) else {
                return code_of(Trap::OutOfBoundsMemoryAccess);
            };
            let Some(src_size) = store.memories.get(src_cell).map(|m| m.bytes.len() as u64) else {
                return code_of(Trap::OutOfBoundsMemoryAccess);
            };
            if dst.checked_add(len).is_none_or(|end| end > dst_size)
                || src.checked_add(len).is_none_or(|end| end > src_size)
            {
                return code_of(Trap::OutOfBoundsMemoryAccess);
            }
            let (dst, src, len) = (dst as usize, src as usize, len as usize);
            if dst_cell == src_cell {
                let bytes = &mut store.memories[dst_cell].bytes;
                bytes.copy_within(src..src + len, dst);
            } else {
                let source = store.memories[src_cell].bytes[src..src + len].to_vec();
                store.memories[dst_cell].bytes[dst..dst + len].copy_from_slice(&source);
            }
            crate::compile::TRAP_NONE
        }
        6 => {
            // memory.fill: dst address, byte value, length.
            let Some(&cell) = inst.memories.get(x as usize) else {
                return code_of(Trap::OutOfBoundsMemoryAccess);
            };
            let Some(memory) = store.memories.get_mut(cell) else {
                return code_of(Trap::OutOfBoundsMemoryAccess);
            };
            let (dst, len) = (slot(0) as usize, slot(2) as usize);
            if dst
                .checked_add(len)
                .is_none_or(|end| end > memory.bytes.len())
            {
                return code_of(Trap::OutOfBoundsMemoryAccess);
            }
            memory.bytes[dst..dst + len].fill(slot(1) as u8);
            crate::compile::TRAP_NONE
        }
        7 => {
            // memory.init: dst address, data offset, length.
            let Some(&cell) = inst.memories.get(y as usize) else {
                return code_of(Trap::OutOfBoundsMemoryAccess);
            };
            let Some(memory) = store.memories.get(cell) else {
                return code_of(Trap::OutOfBoundsMemoryAccess);
            };
            let dst = slot(0) as usize;
            let src = slot(1) as usize;
            let len = slot(2) as usize;
            let segment = inst
                .data_segments
                .get(x as usize)
                .and_then(Option::as_deref)
                .unwrap_or(&[]);
            if dst
                .checked_add(len)
                .is_none_or(|end| end > memory.bytes.len())
                || src.checked_add(len).is_none_or(|end| end > segment.len())
            {
                return code_of(Trap::OutOfBoundsMemoryAccess);
            }
            let bytes = &mut store.memories[cell].bytes;
            bytes[dst..dst + len].copy_from_slice(&segment[src..src + len]);
            crate::compile::TRAP_NONE
        }
        _ => {
            // data.drop: the segment becomes empty (a later init reads none).
            let Some(segment) = store.instances[instance as usize]
                .data_segments
                .get_mut(x as usize)
            else {
                return code_of(Trap::UnknownFunction);
            };
            *segment = None;
            crate::compile::TRAP_NONE
        }
    }
}

/// A compiled table bulk op (runtime helper modes 9-14). The operand slots
/// (table addresses, lengths, and the reference token where one exists, each
/// a u64) ride `scratch[0..3]`: `table.size` (9, `x`=table, size written to
/// `scratch[0]`), `table.grow` (10, `x`=table, delta at slot 0 and the init
/// token at slot 1, old length or all-ones written to slot 0), `table.fill`
/// (11, `x`=table, dst/value/len at slots 0-2), `table.init` (12, `x`=elem
/// index, `y`=table, dst/src/len at slots 0-2), `table.copy` (13, `x`=dst
/// table, `y`=src table, dst/src/len at slots 0-2), and `elem.drop` (14,
/// `x`=elem index). Bounds failures are `OutOfBoundsTableAccess`, mirroring
/// the interpreter exactly (a dropped element segment is empty, overlapping
/// same-table copies move through a temporary, and growth caps follow the
/// table's address type). The `size`/`grow` result is the full u64 scalar
/// (an all-ones failure), and the compiled body loads it at its own width.
#[cfg(feature = "compile")]
fn table_bulk_op(
    store: &mut Store,
    instance: u64,
    mode: u64,
    x: u64,
    y: u64,
    scratch: *mut u64,
) -> i32 {
    let code_of = crate::compile::code_of_trap;
    match mode {
        9 => {
            // table.size: the current length as the table's address width.
            let Some(cell) = table_cell_of(store, instance, x) else {
                return code_of(Trap::OutOfBoundsTableAccess);
            };
            let Some(size) = table_cell_len(store, cell) else {
                return code_of(Trap::OutOfBoundsTableAccess);
            };
            unsafe {
                *scratch = size;
            }
            crate::compile::TRAP_NONE
        }
        10 => {
            // table.grow: grow by `slot(0)` slots filled with the reference
            // decoded from `slot(1)`; the old length, or all-ones (an i32/i64
            // -1 at the table's width) when the growth would exceed the
            // limits.
            let Some(cell) = table_cell_of(store, instance, x) else {
                return code_of(Trap::OutOfBoundsTableAccess);
            };
            let delta = unsafe { *scratch };
            let token = unsafe { *scratch.add(1) };
            let Some(value) = crate::values::token_to_ref(token) else {
                store.set_pending_error(ExecFail::Unsupported(
                    "unsupported table element across a compiled table.grow",
                ));
                return crate::compile::TRAP_PENDING_ERROR;
            };
            let Value::Ref(init) = value else {
                return crate::compile::TRAP_PENDING_ERROR;
            };
            let table64 = table_cell_is64(store, cell);
            let old = store.tables[cell].grow(delta, init, table64);
            unsafe {
                *scratch = old.unwrap_or(u64::MAX);
            }
            crate::compile::TRAP_NONE
        }
        11 => {
            // table.fill: fill `[dst, dst+len)` with the reference token.
            let Some(cell) = table_cell_of(store, instance, x) else {
                return code_of(Trap::OutOfBoundsTableAccess);
            };
            let Some(size) = table_cell_len(store, cell) else {
                return code_of(Trap::OutOfBoundsTableAccess);
            };
            let dst = unsafe { *scratch };
            let len = unsafe { *scratch.add(2) };
            if dst.checked_add(len).is_none_or(|end| end > size) {
                return code_of(Trap::OutOfBoundsTableAccess);
            }
            let Some(value) = crate::values::token_to_ref(unsafe { *scratch.add(1) }) else {
                store.set_pending_error(ExecFail::Unsupported(
                    "unsupported table element across a compiled table.fill",
                ));
                return crate::compile::TRAP_PENDING_ERROR;
            };
            let Value::Ref(fill) = value else {
                return crate::compile::TRAP_PENDING_ERROR;
            };
            let (dst, len) = (dst as usize, len as usize);
            store.tables[cell].elements[dst..dst + len].fill(fill);
            crate::compile::TRAP_NONE
        }
        12 => {
            // table.init: copy `[src, src+len)` of element segment `x` into
            // table `y` at `[dst, dst+len)`; a dropped segment is empty.
            let Some(cell) = table_cell_of(store, instance, y) else {
                return code_of(Trap::OutOfBoundsTableAccess);
            };
            let Some(size) = table_cell_len(store, cell) else {
                return code_of(Trap::OutOfBoundsTableAccess);
            };
            let (dst, src, len) = (unsafe { *scratch }, unsafe { *scratch.add(1) }, unsafe {
                *scratch.add(2)
            });
            let Some(segment) = store.instances[instance as usize]
                .element_segments
                .get(x as usize)
            else {
                return code_of(Trap::OutOfBoundsTableAccess);
            };
            let source = segment.as_deref().unwrap_or(&[]);
            if dst.checked_add(len).is_none_or(|end| end > size)
                || src
                    .checked_add(len)
                    .is_none_or(|end| end > source.len() as u64)
            {
                return code_of(Trap::OutOfBoundsTableAccess);
            }
            let (dst, src, len) = (dst as usize, src as usize, len as usize);
            let elements = &mut store.tables[cell].elements;
            elements[dst..dst + len].copy_from_slice(&source[src..src + len]);
            crate::compile::TRAP_NONE
        }
        13 => {
            // table.copy: `[src, src+len)` of the `y` table into `[dst,
            // dst+len)` of the `x` table; same-cell copies behave like a
            // memmove, different cells snapshot the source first.
            let Some(dst_cell) = table_cell_of(store, instance, x) else {
                return code_of(Trap::OutOfBoundsTableAccess);
            };
            let Some(src_cell) = table_cell_of(store, instance, y) else {
                return code_of(Trap::OutOfBoundsTableAccess);
            };
            let (dst_size, src_size) = match (
                table_cell_len(store, dst_cell),
                table_cell_len(store, src_cell),
            ) {
                (Some(dst), Some(src)) => (dst, src),
                _ => return code_of(Trap::OutOfBoundsTableAccess),
            };
            let (dst, src, len) = (unsafe { *scratch }, unsafe { *scratch.add(1) }, unsafe {
                *scratch.add(2)
            });
            if dst.checked_add(len).is_none_or(|end| end > dst_size)
                || src.checked_add(len).is_none_or(|end| end > src_size)
            {
                return code_of(Trap::OutOfBoundsTableAccess);
            }
            let (dst, src, len) = (dst as usize, src as usize, len as usize);
            if dst_cell == src_cell {
                let elements = &mut store.tables[dst_cell].elements;
                elements.copy_within(src..src + len, dst);
            } else {
                let source = store.tables[src_cell].elements[src..src + len].to_vec();
                store.tables[dst_cell].elements[dst..dst + len].copy_from_slice(&source);
            }
            crate::compile::TRAP_NONE
        }
        _ => {
            // elem.drop: the segment becomes empty (a later init reads none).
            let Some(segment) = store.instances[instance as usize]
                .element_segments
                .get_mut(x as usize)
            else {
                return code_of(Trap::UnknownFunction);
            };
            *segment = None;
            crate::compile::TRAP_NONE
        }
    }
}

/// The store cell of `instance`'s table index-space entry `table`.
#[cfg(feature = "compile")]
fn table_cell_of(store: &Store, instance: u64, table: u64) -> Option<usize> {
    store
        .instances
        .get(instance as usize)
        .and_then(|inst| inst.tables.get(table as usize))
        .copied()
}

/// A table cell's current length, or `None` when the cell is gone.
#[cfg(feature = "compile")]
fn table_cell_len(store: &Store, cell: usize) -> Option<u64> {
    store
        .tables
        .get(cell)
        .map(|table| table.elements.len() as u64)
}

/// A table cell's `table64` flag (its address operands and `table.size`/
/// `table.grow` values are i64), used to cap growth exactly like the
/// interpreter's cell-level `grow`.
#[cfg(feature = "compile")]
fn table_cell_is64(store: &Store, cell: usize) -> bool {
    store
        .table_types
        .get(cell)
        .map(|table_type| table_type.table64)
        .unwrap_or(false)
}

/// A compiled `throw` of tag index-space entry `x` (runtime helper mode 15):
/// decode the payload from `scratch[0..nargs)` in parameter order and park an
/// in-flight exception on the store as a pending error, exactly like the
/// interpreter's `throw` (the exception escapes — no compiled body can
/// contain a `try_table` catch, so there is nothing to catch inside the
/// native path and the entry drains it into [`ExecFail::Exception`]).
#[cfg(feature = "compile")]
fn throw_op(store: &mut Store, instance: u64, x: u64, nargs: u64, scratch: *mut u64) -> i32 {
    let Some(cell) = store
        .instances
        .get(instance as usize)
        .and_then(|inst| inst.tags.get(x as usize))
        .copied()
    else {
        return crate::compile::code_of_trap(Trap::UnknownFunction);
    };
    let Some(tag) = store.tags.get(cell) else {
        return crate::compile::code_of_trap(Trap::UnknownFunction);
    };
    let params = tag.ty.params.clone();
    if params.len() as u64 != nargs {
        store.set_pending_error(ExecFail::Unsupported("compiled throw arity"));
        return crate::compile::TRAP_PENDING_ERROR;
    }
    let mut args = Vec::with_capacity(params.len());
    for (i, param) in params.iter().enumerate() {
        let slot = unsafe { *scratch.add(i) };
        let Some(value) = value_from_call_slot(*param, slot) else {
            store.set_pending_error(ExecFail::Unsupported(
                "unsupported payload across a compiled throw",
            ));
            return crate::compile::TRAP_PENDING_ERROR;
        };
        args.push(value);
    }
    let exn = store.new_exception(cell, args);
    store.set_pending_error(ExecFail::Exception(exn));
    crate::compile::TRAP_PENDING_ERROR
}

/// A compiled `throw_ref` (runtime helper mode 16): re-raise the exception
/// whose store-pool id is `x`, exactly like the interpreter's `throw_ref` on a
/// non-null `exnref` — the exception is already in the pool, so this only
/// parks it as a pending error for the entry to drain.
#[cfg(feature = "compile")]
fn rethrow_op(store: &mut Store, x: u64) -> i32 {
    store.set_pending_error(ExecFail::Exception(x as usize));
    crate::compile::TRAP_PENDING_ERROR
}

/// A compiled GC aggregate op (runtime helper modes 30-38), mirroring the
/// interpreter's struct/array semantics exactly. Operands ride the caller-
/// owned scratch as u64 slots (reference values as tokens) word-indexed in
/// declaration order — a v128 value spans two words, every other one — and a
/// single result value is written back to `scratch[0]` (two words when it is
/// a v128). Modes: `30` = `struct.new` (ty=`x`,
/// field values at `scratch[0..words)`), `31` = `struct.new_default` (ty=`x`),
/// `32` = `struct.get`/`_s`/`_u` (field=`x`, read mode=`y`, object token at
/// `scratch[0]`, result to `scratch[0]`), `33` = `struct.set` (field=`x`,
/// object at `scratch[0]`, value at `scratch[1]`), `34` = `array.new` (ty=`x`,
/// value at `scratch[0]`, length after the value's words), `35` =
/// `array.new_default` (ty=`x`, length at `scratch[0]`), `36` =
/// `array.get`/`_s`/`_u` (read mode=`y`, object at `scratch[0]`, index at
/// `scratch[1]`), `37` = `array.set` (object at `scratch[0]`, index at
/// `scratch[1]`, value at `scratch[2]`),
/// `38` = `array.len` (object at `scratch[0]`, length to `scratch[0]`).
/// Newly allocated struct/array tokens land in `scratch[0]`.
#[cfg(feature = "compile")]
#[allow(clippy::too_many_arguments)]
fn gc_op(
    store: &mut Store,
    instance: u64,
    mode: u64,
    x: u64,
    y: u64,
    _z: u64,
    nargs: u64,
    scratch: *mut u64,
) -> i32 {
    let code_of = crate::compile::code_of_trap;
    let slot = |i: usize| unsafe { *scratch.add(i) };
    let write = |i: usize, value: u64| unsafe { *scratch.add(i) = value };
    let instance = instance as usize;
    match mode {
        30 | 31 => {
            // struct.new / struct.new_default. Field values ride the scratch
            // word-indexed in field order (a v128 field spans two words), the
            // layout the lowering derives from the same storage list.
            let Some(storages) = gc_type_struct_fields(store, instance, x as u32) else {
                return code_of(Trap::UnknownFunction);
            };
            if mode == 30 && storages.len() as u64 != nargs {
                return gc_unsupported(store, "compiled struct.new arity");
            }
            let mut cells = Vec::with_capacity(storages.len());
            let mut word = 0usize;
            for storage in storages {
                let cell = if mode == 31 {
                    match default_storage(storage) {
                        Ok(value) => value,
                        Err(_) => return gc_unsupported(store, "non-defaultable struct field"),
                    }
                } else {
                    let Some(value) = storage_from_slot_words(storage, scratch, word) else {
                        return gc_unsupported(store, "unsupported struct.new field");
                    };
                    match wrap_cell(storage, value) {
                        Ok(value) => value,
                        Err(_) => return gc_unsupported(store, "packed struct field write"),
                    }
                };
                cells.push(cell);
                word += storage_slot_words(storage);
            }
            let id = alloc_struct(store, instance, x as u32, cells);
            match crate::values::struct_ref_token(id) {
                Some(token) => {
                    write(0, token);
                    crate::compile::TRAP_NONE
                }
                None => gc_unsupported(store, "struct pool id overflow"),
            }
        }
        32 => {
            // struct.get[_s|_u]: field `x`, read mode from `y`.
            let Some(id) = struct_object_of(slot(0)) else {
                return gc_object_error(store, code_of, slot(0), Trap::NullStructReference);
            };
            let out = match gc_read_struct(store, id, x as usize, y) {
                Ok(out) => out,
                Err(fail) => return fail,
            };
            match write_value_slots(scratch, 0, out) {
                Some(()) => crate::compile::TRAP_NONE,
                None => gc_unsupported(store, "unsupported struct.get result"),
            }
        }
        33 => {
            // struct.set: field `x`, object at slot 0, value at slot 1.
            let Some(id) = struct_object_of(slot(0)) else {
                return gc_object_error(store, code_of, slot(0), Trap::NullStructReference);
            };
            let Some(fields) = gc_object_struct_fields(store, id) else {
                return gc_unsupported(store, "struct object layout");
            };
            let Some(&storage) = fields.get(x as usize) else {
                return gc_unsupported(store, "struct field out of range");
            };
            let Some(value) = storage_from_slot_words(storage, scratch, 1) else {
                return gc_unsupported(store, "unsupported struct.set value");
            };
            let cell = match wrap_cell(storage, value) {
                Ok(cell) => cell,
                Err(_) => return gc_unsupported(store, "packed struct field write"),
            };
            match &mut store.objects[id].data {
                GcData::Struct(cells) => {
                    cells[x as usize] = cell;
                    crate::compile::TRAP_NONE
                }
                _ => gc_unsupported(store, "struct.set of non-struct"),
            }
        }
        34 | 35 => {
            // array.new / array.new_default: ty=`x`, value+length or length.
            // A value rides the scratch word-indexed (a v128 spans two
            // words), so the length sits after the value's words.
            let Some(storage) = gc_type_array_storage(store, instance, x as u32) else {
                return code_of(Trap::UnknownFunction);
            };
            let len_slot = if mode == 34 {
                storage_slot_words(storage)
            } else {
                0
            };
            let cell = if mode == 34 {
                let Some(value) = storage_from_slot_words(storage, scratch, 0) else {
                    return gc_unsupported(store, "unsupported array.new value");
                };
                match wrap_cell(storage, value) {
                    Ok(cell) => cell,
                    Err(_) => return gc_unsupported(store, "packed array element write"),
                }
            } else {
                match default_storage(storage) {
                    Ok(value) => value,
                    Err(_) => return gc_unsupported(store, "non-defaultable array element"),
                }
            };
            let len = slot(len_slot) as u32 as i32;
            match alloc_array_filled(store, instance, x as u32, len, cell) {
                Ok(id) => match crate::values::array_ref_token(id) {
                    Some(token) => {
                        write(0, token);
                        crate::compile::TRAP_NONE
                    }
                    None => gc_unsupported(store, "array pool id overflow"),
                },
                Err(ExecFail::Trap(trap)) => code_of(trap),
                Err(_) => gc_unsupported(store, "array allocation"),
            }
        }
        36 => {
            // array.get[_s|_u]: object at slot 0, index at slot 1.
            let Some(id) = array_object_of(slot(0)) else {
                return gc_object_error(store, code_of, slot(0), Trap::NullArrayReference);
            };
            let index = slot(1) as u32 as usize;
            let out = match gc_read_array(store, id, index, y) {
                Ok(out) => out,
                Err(fail) => return fail,
            };
            match write_value_slots(scratch, 0, out) {
                Some(()) => crate::compile::TRAP_NONE,
                None => gc_unsupported(store, "unsupported array.get result"),
            }
        }
        37 => {
            // array.set: object at slot 0, index at slot 1, value at slot 2.
            let Some(id) = array_object_of(slot(0)) else {
                return gc_object_error(store, code_of, slot(0), Trap::NullArrayReference);
            };
            let index = slot(1) as u32 as usize;
            let Some(storage) = gc_array_storage(store, id).ok() else {
                return gc_unsupported(store, "array object layout");
            };
            let Some(value) = storage_from_slot_words(storage, scratch, 2) else {
                return gc_unsupported(store, "unsupported array.set value");
            };
            let cell = match wrap_cell(storage, value) {
                Ok(cell) => cell,
                Err(_) => return gc_unsupported(store, "packed array element write"),
            };
            match &mut store.objects[id].data {
                GcData::Array(cells) => {
                    if index >= cells.len() {
                        return code_of(Trap::OutOfBoundsArrayAccess);
                    }
                    cells[index] = cell;
                    crate::compile::TRAP_NONE
                }
                _ => gc_unsupported(store, "array.set of non-array"),
            }
        }
        _ => {
            // array.len: object at slot 0 -> its length.
            let Some(id) = array_object_of(slot(0)) else {
                return gc_object_error(store, code_of, slot(0), Trap::NullArrayReference);
            };
            let len = match &store.objects[id].data {
                GcData::Array(cells) => cells.len() as u64,
                _ => return gc_unsupported(store, "array.len of non-array"),
            };
            write(0, len);
            crate::compile::TRAP_NONE
        }
    }
}

/// A compiled array bulk op (runtime helper modes 50-56), mirroring the
/// interpreter's array segment/fill/copy semantics exactly. Operands ride the
/// caller-owned scratch as u64 slots (array references as tokens, i32
/// offsets/lengths zero-extended) word-indexed in operand order — a v128
/// value spans two words, every other one. Modes: `50` = `array.new_fixed`
/// (ty=`x`, `nargs` elements at `scratch[0..words)`), `51` = `array.fill`
/// (object at `scratch[0]`, start `scratch[1]`, value `scratch[2]`, length
/// after the value's words),
/// `52` = `array.copy` (dst object `scratch[0]`, dst offset `scratch[1]`, src
/// object `scratch[2]`, src offset `scratch[3]`, length `scratch[4]`),
/// `53` = `array.new_data` (ty=`x`, data index=`y`, src `scratch[0]`, length
/// `scratch[1]`), `54` = `array.new_elem` (ty=`x`, elem index=`y`, src
/// `scratch[0]`, length `scratch[1]`), `55` = `array.init_data` (ty=`x`, data
/// index=`y`, object `scratch[0]`, dst offset `scratch[1]`, src `scratch[2]`,
/// length `scratch[3]`), `56` = `array.init_elem` (ty=`x`, elem index=`y`,
/// same slots as `55`). Newly allocated array tokens land in `scratch[0]`;
/// out-of-bounds ranges trap with the interpreter's trap kind per source
/// (array, memory for a data segment, table for an element segment).
#[cfg(feature = "compile")]
#[allow(clippy::too_many_arguments)]
fn array_bulk_op(
    store: &mut Store,
    instance: u64,
    mode: u64,
    x: u64,
    y: u64,
    _z: u64,
    nargs: u64,
    scratch: *mut u64,
) -> i32 {
    let code_of = crate::compile::code_of_trap;
    let slot = |i: usize| unsafe { *scratch.add(i) };
    let write = |i: usize, value: u64| unsafe { *scratch.add(i) = value };
    let instance = instance as usize;
    let array_id = |object: u64| -> Option<usize> { array_object_of(object) };
    match mode {
        50 => {
            // array.new_fixed: the elements arrive in slot order, each at its
            // word offset (a v128 spans two words).
            let Some(storage) = gc_type_array_storage(store, instance, x as u32) else {
                return code_of(Trap::UnknownFunction);
            };
            let mut cells = Vec::with_capacity(nargs as usize);
            let mut word = 0usize;
            for _ in 0..nargs as usize {
                let Some(value) = storage_from_slot_words(storage, scratch, word) else {
                    return gc_unsupported(store, "unsupported array.new_fixed element");
                };
                let cell = match wrap_cell(storage, value) {
                    Ok(cell) => cell,
                    Err(_) => return gc_unsupported(store, "packed array element write"),
                };
                cells.push(cell);
                word += storage_slot_words(storage);
            }
            let id = alloc_array(store, instance, x as u32, cells);
            match crate::values::array_ref_token(id) {
                Some(token) => {
                    write(0, token);
                    crate::compile::TRAP_NONE
                }
                None => gc_unsupported(store, "array pool id overflow"),
            }
        }
        51 => {
            // array.fill: object, start, value (word 2), length (after the
            // value's words — word 4 for a v128).
            let Some(id) = array_id(slot(0)) else {
                return gc_object_error(store, code_of, slot(0), Trap::NullArrayReference);
            };
            let start = slot(1) as u32 as usize;
            let Some(storage) = gc_array_storage(store, id).ok() else {
                return gc_unsupported(store, "array object layout");
            };
            let Some(value) = storage_from_slot_words(storage, scratch, 2) else {
                return gc_unsupported(store, "unsupported array.fill value");
            };
            let cell = match wrap_cell(storage, value) {
                Ok(cell) => cell,
                Err(_) => return gc_unsupported(store, "packed array element write"),
            };
            let len = slot(2 + storage_slot_words(storage)) as u32 as usize;
            let cells = match &mut store.objects[id].data {
                GcData::Array(cells) => cells,
                _ => return gc_unsupported(store, "array.fill of non-array"),
            };
            let Some(end) = start.checked_add(len) else {
                return code_of(Trap::OutOfBoundsArrayAccess);
            };
            if end > cells.len() {
                return code_of(Trap::OutOfBoundsArrayAccess);
            }
            cells[start..end].fill(cell);
            crate::compile::TRAP_NONE
        }
        52 => {
            // array.copy: dst object, dst offset, src object, src offset, len.
            let Some(dst) = array_id(slot(0)) else {
                return gc_object_error(store, code_of, slot(0), Trap::NullArrayReference);
            };
            let Some(src) = array_id(slot(2)) else {
                return gc_object_error(store, code_of, slot(2), Trap::NullArrayReference);
            };
            let dst_off = slot(1) as u32 as usize;
            let src_off = slot(3) as u32 as usize;
            let n = slot(4) as u32 as usize;
            let (src_len, dst_len) = match (&store.objects[src].data, &store.objects[dst].data) {
                (GcData::Array(a), GcData::Array(b)) => (a.len(), b.len()),
                _ => return gc_unsupported(store, "array.copy of non-array"),
            };
            let Some(src_end) = src_off.checked_add(n) else {
                return code_of(Trap::OutOfBoundsArrayAccess);
            };
            let Some(dst_end) = dst_off.checked_add(n) else {
                return code_of(Trap::OutOfBoundsArrayAccess);
            };
            if src_end > src_len || dst_end > dst_len {
                return code_of(Trap::OutOfBoundsArrayAccess);
            }
            let values = match &store.objects[src].data {
                GcData::Array(cells) => cells[src_off..src_end].to_vec(),
                _ => return gc_unsupported(store, "array.copy of non-array"),
            };
            match &mut store.objects[dst].data {
                GcData::Array(cells) => cells[dst_off..dst_end].copy_from_slice(&values),
                _ => return gc_unsupported(store, "array.copy of non-array"),
            }
            crate::compile::TRAP_NONE
        }
        53 | 54 => {
            // array.new_data / array.new_elem: src and length, built from the
            // data/element segment.
            let Some(storage) = gc_type_array_storage(store, instance, x as u32) else {
                return code_of(Trap::UnknownFunction);
            };
            let src = slot(0) as u32 as u64;
            let n = slot(1) as u32 as u64;
            if mode == 53 {
                let Some(width) = storage_width(storage) else {
                    return gc_unsupported(store, "array.new_data of references");
                };
                let bytes = match store.instances[instance].data_segments.get(y as usize) {
                    Some(segment) => segment.as_deref().unwrap_or(&[]),
                    None => return code_of(Trap::OutOfBoundsMemoryAccess),
                };
                let total = match n.checked_mul(width as u64) {
                    Some(total) => total,
                    None => return code_of(Trap::OutOfBoundsMemoryAccess),
                };
                let end = match src.checked_add(total) {
                    Some(end) => end,
                    None => return code_of(Trap::OutOfBoundsMemoryAccess),
                };
                if end > bytes.len() as u64 {
                    return code_of(Trap::OutOfBoundsMemoryAccess);
                }
                // Reserve only after the bounds checks hold (an in-bounds but
                // oversized request still traps instead of aborting on
                // allocation — the `alloc_array_filled` rule).
                let mut cells = Vec::new();
                if cells.try_reserve_exact(n as usize).is_err() {
                    return code_of(Trap::OutOfBoundsMemoryAccess);
                }
                for i in 0..n {
                    match data_element(storage, bytes, (src + i * width as u64) as usize) {
                        Some(cell) => cells.push(cell),
                        None => return gc_unsupported(store, "array.new_data element read"),
                    }
                }
                let id = alloc_array(store, instance, x as u32, cells);
                match crate::values::array_ref_token(id) {
                    Some(token) => {
                        write(0, token);
                        crate::compile::TRAP_NONE
                    }
                    None => gc_unsupported(store, "array pool id overflow"),
                }
            } else {
                let items = match store.instances[instance].element_segments.get(y as usize) {
                    Some(segment) => segment.as_deref().unwrap_or(&[]),
                    None => return code_of(Trap::OutOfBoundsTableAccess),
                };
                let end = match src.checked_add(n) {
                    Some(end) => end,
                    None => return code_of(Trap::OutOfBoundsTableAccess),
                };
                if end > items.len() as u64 {
                    return code_of(Trap::OutOfBoundsTableAccess);
                }
                let mut cells = Vec::new();
                if cells.try_reserve_exact(n as usize).is_err() {
                    return code_of(Trap::OutOfBoundsTableAccess);
                }
                for i in 0..n {
                    cells.push(Value::Ref(items[(src + i) as usize]));
                }
                let id = alloc_array(store, instance, x as u32, cells);
                match crate::values::array_ref_token(id) {
                    Some(token) => {
                        write(0, token);
                        crate::compile::TRAP_NONE
                    }
                    None => gc_unsupported(store, "array pool id overflow"),
                }
            }
        }
        55 | 56 => {
            // array.init_data / array.init_elem: dst object, dst offset, src,
            // length.
            let Some(id) = array_id(slot(0)) else {
                return gc_object_error(store, code_of, slot(0), Trap::NullArrayReference);
            };
            let dst_off = slot(1) as u32 as usize;
            let src = slot(2) as u32 as u64;
            let n = slot(3) as u32 as u64;
            let Some(storage) = gc_array_storage(store, id).ok() else {
                return gc_unsupported(store, "array object layout");
            };
            let len = match &store.objects[id].data {
                GcData::Array(cells) => cells.len(),
                _ => return gc_unsupported(store, "array.init of non-array"),
            };
            let Some(dst_end) = dst_off.checked_add(n as usize) else {
                return code_of(Trap::OutOfBoundsArrayAccess);
            };
            if dst_end > len {
                return code_of(Trap::OutOfBoundsArrayAccess);
            }
            let cells = match &mut store.objects[id].data {
                GcData::Array(cells) => cells,
                _ => return gc_unsupported(store, "array.init of non-array"),
            };
            if mode == 55 {
                let Some(width) = storage_width(storage) else {
                    return gc_unsupported(store, "array.init_data of references");
                };
                let bytes = match store.instances[instance].data_segments.get(y as usize) {
                    Some(segment) => segment.as_deref().unwrap_or(&[]),
                    None => return code_of(Trap::OutOfBoundsMemoryAccess),
                };
                let total = match n.checked_mul(width as u64) {
                    Some(total) => total,
                    None => return code_of(Trap::OutOfBoundsMemoryAccess),
                };
                let end = match src.checked_add(total) {
                    Some(end) => end,
                    None => return code_of(Trap::OutOfBoundsMemoryAccess),
                };
                if end > bytes.len() as u64 {
                    return code_of(Trap::OutOfBoundsMemoryAccess);
                }
                for i in 0..n {
                    let value =
                        match data_element(storage, bytes, (src + i * width as u64) as usize) {
                            Some(value) => value,
                            None => return gc_unsupported(store, "array.init_data element read"),
                        };
                    let cell = match wrap_cell(storage, value) {
                        Ok(cell) => cell,
                        Err(_) => return gc_unsupported(store, "packed array element write"),
                    };
                    cells[dst_off + i as usize] = cell;
                }
            } else {
                let items = match store.instances[instance].element_segments.get(y as usize) {
                    Some(segment) => segment.as_deref().unwrap_or(&[]),
                    None => return code_of(Trap::OutOfBoundsTableAccess),
                };
                let end = match src.checked_add(n) {
                    Some(end) => end,
                    None => return code_of(Trap::OutOfBoundsTableAccess),
                };
                if end > items.len() as u64 {
                    return code_of(Trap::OutOfBoundsTableAccess);
                }
                for i in 0..n {
                    cells[dst_off + i as usize] = Value::Ref(items[(src + i) as usize]);
                }
            }
            crate::compile::TRAP_NONE
        }
        _ => gc_unsupported(store, "bad array bulk mode"),
    }
}

/// The struct/array field storage types declared at type index `ty` of
/// `instance`'s module.
#[cfg(feature = "compile")]
fn gc_type_struct_fields(store: &Store, instance: usize, ty: u32) -> Option<Vec<StorageType>> {
    let module = &store.instances.get(instance)?.module;
    struct_field_types(module, ty).map(|fields| fields.iter().map(|field| field.ty).collect())
}

/// The array element storage declared at type index `ty` of `instance`'s
/// module.
#[cfg(feature = "compile")]
fn gc_type_array_storage(store: &Store, instance: usize, ty: u32) -> Option<StorageType> {
    let module = &store.instances.get(instance)?.module;
    array_element_type(module, ty).map(|field| field.ty)
}

/// The storage types of an existing struct object (from its own type).
#[cfg(feature = "compile")]
fn gc_object_struct_fields(store: &Store, object: usize) -> Option<Vec<StorageType>> {
    let gc_object = &store.objects.get(object)?;
    let module = &store.instances.get(gc_object.owner)?.module;
    struct_field_types(module, gc_object.ty)
        .map(|fields| fields.iter().map(|field| field.ty).collect())
}

/// The store-pool id when `token` is a struct object token, else `None`.
#[cfg(feature = "compile")]
fn struct_object_of(token: u64) -> Option<usize> {
    match crate::values::token_to_ref(token) {
        Some(Value::Ref(RefValue::Struct(id))) => Some(id),
        _ => None,
    }
}

/// The store-pool id when `token` is an array object token, else `None`.
#[cfg(feature = "compile")]
fn array_object_of(token: u64) -> Option<usize> {
    match crate::values::token_to_ref(token) {
        Some(Value::Ref(RefValue::Array(id))) => Some(id),
        _ => None,
    }
}

/// A `struct.get[_s|_u]` read of field `field` (read mode `read`) of the
/// struct object `id`. `Ok` carries the read value; a non-trap failure is
/// parked on the store and reported as the pending-error sentinel.
#[cfg(feature = "compile")]
fn gc_read_struct(store: &mut Store, id: usize, field: usize, read: u64) -> Result<Value, i32> {
    let storage = match gc_object_struct_fields(store, id) {
        Some(storage) => storage,
        None => return Err(gc_unsupported(store, "struct object layout")),
    };
    let Some(st) = storage.get(field).copied() else {
        return Err(gc_unsupported(store, "struct field out of range"));
    };
    let Some(&cell) = (match &store.objects[id].data {
        GcData::Struct(cells) => cells.get(field),
        _ => None,
    }) else {
        return Err(gc_unsupported(store, "struct.get of non-struct"));
    };
    let mode = match read {
        1 => GcRead::Signed,
        2 => GcRead::Unsigned,
        _ => GcRead::Plain,
    };
    match mode {
        GcRead::Plain => Ok(cell),
        GcRead::Signed => extend_cell(st, cell, true)
            .map_err(|_| gc_unsupported(store, "packed signed struct read")),
        GcRead::Unsigned => extend_cell(st, cell, false)
            .map_err(|_| gc_unsupported(store, "packed unsigned struct read")),
    }
}

/// An `array.get[_s|_u]` read of element `index` (read mode `read`) of the
/// array object `id`. `Ok` carries the read value; an index past the end is
/// the out-of-bounds-array trap and other failures are parked.
#[cfg(feature = "compile")]
fn gc_read_array(store: &mut Store, id: usize, index: usize, read: u64) -> Result<Value, i32> {
    let code_of = crate::compile::code_of_trap;
    let st = match gc_array_storage(store, id) {
        Ok(st) => st,
        Err(_) => return Err(gc_unsupported(store, "array object layout")),
    };
    let Some(&cell) = (match &store.objects[id].data {
        GcData::Array(cells) => cells.get(index),
        _ => None,
    }) else {
        return match &store.objects[id].data {
            GcData::Array(_) => Err(code_of(Trap::OutOfBoundsArrayAccess)),
            _ => Err(gc_unsupported(store, "array.get of non-array")),
        };
    };
    let mode = match read {
        1 => GcRead::Signed,
        2 => GcRead::Unsigned,
        _ => GcRead::Plain,
    };
    match mode {
        GcRead::Plain => Ok(cell),
        GcRead::Signed => extend_cell(st, cell, true)
            .map_err(|_| gc_unsupported(store, "packed signed array read")),
        GcRead::Unsigned => extend_cell(st, cell, false)
            .map_err(|_| gc_unsupported(store, "packed unsigned array read")),
    }
}

/// An object read/write hit an object that is not the expected struct/array
/// kind: a null operand is its null-reference trap; anything else is an
/// unsupported (parked) error.
#[cfg(feature = "compile")]
fn gc_object_error(
    store: &mut Store,
    code_of: fn(Trap) -> i32,
    token: u64,
    null_trap: Trap,
) -> i32 {
    match crate::values::token_to_ref(token) {
        Some(Value::Ref(RefValue::Null)) => code_of(null_trap),
        _ => gc_unsupported(store, "non-object GC operand"),
    }
}

/// A compiled `extern.convert_any` (mode 40) / `any.convert_extern` (mode
/// 41): convert between an internal `any` value and its `extern` box by
/// re-tagging the token, exactly like the interpreter's `wrap`/`unwrap_extern`
/// (a null passes through unchanged; host values ride the `any` token region,
/// so unboxing a host external works too). The result token lands in
/// `scratch[0]`.
#[cfg(feature = "compile")]
fn gc_convert_op(store: &mut Store, mode: u64, x: u64, scratch: *mut u64) -> i32 {
    let Some(value) = crate::values::token_to_ref(x) else {
        return gc_unsupported(store, "unencodable convert operand");
    };
    let token = match (mode, value) {
        (40, Value::Ref(reference)) => {
            if reference == RefValue::Null {
                Some(crate::values::REF_NULL_TOKEN)
            } else {
                match ExternInner::wrap(reference) {
                    Some(inner) => crate::values::ref_to_token(Value::Ref(RefValue::Extern(inner))),
                    None => {
                        return gc_unsupported(store, "extern.convert_any of unboxable reference");
                    }
                }
            }
        }
        (41, Value::Ref(reference)) => {
            if reference == RefValue::Null {
                Some(crate::values::REF_NULL_TOKEN)
            } else {
                let RefValue::Extern(inner) = reference else {
                    return gc_unsupported(store, "any.convert_extern of non-extern");
                };
                let internal = inner.into_ref();
                if matches!(internal, RefValue::Func(_) | RefValue::Exn(_)) {
                    return gc_unsupported(store, "any.convert_extern of an unboxable external");
                }
                crate::values::ref_to_token(Value::Ref(internal))
            }
        }
        _ => return gc_unsupported(store, "bad convert mode"),
    };
    match token {
        Some(token) => unsafe {
            *scratch = token;
        },
        None => return gc_unsupported(store, "unencodable convert result"),
    }
    crate::compile::TRAP_NONE
}

/// Park a non-trap error for the compiled entry to drain and return the
/// pending-error sentinel.
#[cfg(feature = "compile")]
fn gc_unsupported(store: &mut Store, what: &'static str) -> i32 {
    store.set_pending_error(ExecFail::Unsupported(what));
    crate::compile::TRAP_PENDING_ERROR
}

/// The declared type index of a function reference within its owner module,
/// when it resolves to one (host functions from outside a module's type space
/// are treated as abstract `func`, exactly like the interpreter).
#[cfg(feature = "compile")]
fn gc_func_type_index(store: &Store, addr: FuncAddr) -> Option<u32> {
    let instance = store.instances.get(addr.instance)?;
    let func_imports = instance
        .module
        .imports
        .iter()
        .filter(|import| matches!(import.desc, ImportDesc::Func(_)))
        .count();
    if addr.index < func_imports {
        instance
            .module
            .imports
            .iter()
            .filter_map(|import| match import.desc {
                ImportDesc::Func(ty) => Some(ty),
                _ => None,
            })
            .nth(addr.index)
    } else {
        instance
            .module
            .functions
            .get(addr.index - func_imports)
            .copied()
    }
}

/// Whether a runtime reference matches a target reftype (`nullable`, `heap`)
/// whose type indices live in `frame`'s module, mirroring the interpreter's
/// `Engine::ref_matches`: null matches only a nullable target; i31/host/
/// extern/exn and unresolved funcs match by their abstract heap; struct/array
/// objects and resolved funcs match by subtype (same-module) or by walking
/// the owner's supertype chain against the frame module's target type
/// (cross-module equivalence).
#[cfg(feature = "compile")]
fn ref_matches_target(
    store: &Store,
    frame: usize,
    reference: RefValue,
    nullable: bool,
    heap: HeapType,
) -> Option<bool> {
    if reference == RefValue::Null {
        return Some(nullable);
    }
    let concrete = match reference {
        RefValue::Func(addr) => match gc_func_type_index(store, addr) {
            Some(ty) => Some((addr.instance, ty)),
            None => return Some(runtime_abs_matches(HeapType::Func, heap)),
        },
        RefValue::Struct(id) => Some((store.objects.get(id)?.owner, store.objects.get(id)?.ty)),
        RefValue::Array(id) => Some((store.objects.get(id)?.owner, store.objects.get(id)?.ty)),
        RefValue::Host(_) => return Some(runtime_abs_matches(HeapType::Any, heap)),
        RefValue::I31(_) => return Some(runtime_abs_matches(HeapType::I31, heap)),
        RefValue::Extern(_) => return Some(runtime_abs_matches(HeapType::Extern, heap)),
        RefValue::Exn(_) => return Some(runtime_abs_matches(HeapType::Exn, heap)),
        RefValue::Null => return Some(nullable),
    };
    let (owner, ty) = concrete?;
    let module = &store.instances.get(owner)?.module;
    let composite = module.types.get(ty as usize)?.composite.clone();
    Some(match heap {
        HeapType::Type(target) => {
            let owner_module = &store.instances.get(owner)?.module;
            if owner == frame {
                owner_module.type_is_subtype(ty, target)
            } else {
                let frame_module = &store.instances.get(frame)?.module;
                let mut current = ty;
                loop {
                    if crate::module::type_indices_equivalent(
                        &frame_module.types,
                        &frame_module.rec_groups,
                        target,
                        &owner_module.types,
                        &owner_module.rec_groups,
                        current,
                    ) {
                        break true;
                    }
                    let Some(parent) = owner_module
                        .types
                        .get(current as usize)
                        .and_then(|sub| sub.supertypes.first())
                        .copied()
                    else {
                        break false;
                    };
                    current = parent;
                }
            }
        }
        abstract_target => {
            let kind = match &composite {
                CompositeType::Func(_) => HeapType::Func,
                CompositeType::Struct(_) => HeapType::Struct,
                CompositeType::Array(_) => HeapType::Array,
            };
            runtime_abs_matches(kind, abstract_target)
        }
    })
}

/// A compiled `ref.test`/`ref.cast` match check (runtime helper mode 60):
/// whether the reference token `x` matches the target reftype (`y` nullable,
/// `z` the target heap code — a type index or an abstract heap's negative
/// code). The 0/1 result lands in `scratch[0]`; a reference the token model
/// cannot decode parks an error.
#[cfg(feature = "compile")]
fn ref_cast_op(store: &mut Store, frame: u64, x: u64, y: u64, z: u64, scratch: *mut u64) -> i32 {
    let Some(value) = crate::values::token_to_ref(x) else {
        return gc_unsupported(store, "unencodable cast operand");
    };
    let Value::Ref(reference) = value else {
        return gc_unsupported(store, "non-reference cast operand");
    };
    let heap = if z as i64 >= 0 {
        HeapType::Type(z as u32)
    } else {
        match HeapType::from_s33(z as i64) {
            Some(heap) => heap,
            None => return gc_unsupported(store, "unknown cast target heap"),
        }
    };
    match ref_matches_target(store, frame as usize, reference, y != 0, heap) {
        Some(matches) => unsafe {
            *scratch = u64::from(matches);
        },
        None => return gc_unsupported(store, "cast target resolution"),
    }
    crate::compile::TRAP_NONE
}

/// Read the v128 (two u64 words, little-endian) at `scratch[word]`.
///
/// # Safety
///
/// `scratch` must point at `word + 2` writable u64 slots.
#[cfg(feature = "compile")]
unsafe fn scratch_read_v128(scratch: *mut u64, word: usize) -> u128 {
    // SAFETY: `scratch` points at `word + 2` readable u64 slots (enforced by
    // this helper's `# Safety` contract).
    unsafe {
        let lo = *scratch.add(word);
        let hi = *scratch.add(word + 1);
        u128::from(lo) | (u128::from(hi) << 64)
    }
}

/// Write the v128 `value` at `scratch[word]` (two u64 words, little-endian).
///
/// # Safety
///
/// `scratch` must point at `word + 2` writable u64 slots.
#[cfg(feature = "compile")]
unsafe fn scratch_write_v128(scratch: *mut u64, word: usize, value: u128) {
    // SAFETY: `scratch` points at `word + 2` writable u64 slots (enforced by
    // this helper's `# Safety` contract).
    unsafe {
        *scratch.add(word) = value as u64;
        *scratch.add(word + 1) = (value >> 64) as u64;
    }
}

/// A compiled v128 register op (runtime helper mode 70): reproduce the
/// interpreter's `simd_exec` dispatch over operand values read from the
/// caller-owned scratch (in interpreter pop order: a v128 operand is two u64
/// words, a scalar one word), writing the result back over `scratch[0]` — a
/// v128 as two words, a scalar as one. `sub` = x; the extract/replace lane
/// immediate = y. Relaxed ops dispatch first, exactly like the interpreter.
#[cfg(feature = "compile")]
fn simd_op(store: &mut Store, x: u64, y: u64, scratch: *mut u64) -> i32 {
    use crate::simd::{VecSig, lane_bits_to_value, scalar_to_lane_bits};
    let sub = x as u16;
    let lane = y as u8;
    let read = |word: usize| unsafe { scratch_read_v128(scratch, word) };
    let read_word = |index: usize| unsafe { *scratch.add(index) };
    let write = |word: usize, value: u128| unsafe { scratch_write_v128(scratch, word, value) };
    let write_word = |index: usize, bits: u64| unsafe { *scratch.add(index) = bits };
    let write_value = |value: Value| {
        let bits = match value {
            Value::I32(v) => v as u32 as u64,
            Value::I64(v) => v as u64,
            Value::F32(bits) => u64::from(bits),
            Value::F64(bits) => bits,
            // Scalar simd results are numeric; a V128/ref here is a bug.
            _ => 0,
        };
        write_word(0, bits);
    };
    // Relaxed SIMD ops take a fixed v128 operand count and one deterministic
    // behavior each (spec: any result in the allowed set). The operands ride
    // scratch slots in pop order (c, b, a for arity 3; b, a for 2; a for 1).
    if crate::simd::is_relaxed(sub) {
        let arity = crate::simd::relaxed_arity(sub);
        let out = match arity {
            1 => crate::simd::exec_relaxed(sub, read(0), None, None),
            2 => {
                let b = read(0);
                let a = read(2);
                crate::simd::exec_relaxed(sub, a, Some(b), None)
            }
            _ => {
                let c = read(0);
                let b = read(2);
                let a = read(4);
                crate::simd::exec_relaxed(sub, a, Some(b), Some(c))
            }
        };
        return match out {
            Some(out) => {
                write(0, out);
                crate::compile::TRAP_NONE
            }
            None => gc_unsupported(store, "relaxed simd opcode"),
        };
    }
    match crate::simd::sig(sub) {
        Some(VecSig::Not) => {
            write(0, crate::simd::exec_not(read(0)));
            crate::compile::TRAP_NONE
        }
        Some(VecSig::Unop) => match crate::simd::exec_unop(sub, read(0)) {
            Some(out) => {
                write(0, out);
                crate::compile::TRAP_NONE
            }
            None => gc_unsupported(store, "simd unop"),
        },
        Some(VecSig::Binop) => {
            let b = read(0);
            let a = read(2);
            match crate::simd::exec_binop(sub, a, b) {
                Some(out) => {
                    write(0, out);
                    crate::compile::TRAP_NONE
                }
                None => gc_unsupported(store, "simd binop"),
            }
        }
        Some(VecSig::Ternop) => {
            let c = read(0);
            let b = read(2);
            let a = read(4);
            write(0, crate::simd::exec_bitselect(a, b, c));
            crate::compile::TRAP_NONE
        }
        Some(VecSig::Shift) => {
            let count = read_word(0) as u32;
            let v = read(1);
            match crate::simd::exec_shift(sub, v, count) {
                Some(out) => {
                    write(0, out);
                    crate::compile::TRAP_NONE
                }
                None => gc_unsupported(store, "simd shift"),
            }
        }
        Some(VecSig::Splat(kind)) => {
            let scalar = lane_bits_to_value(read_word(0), kind);
            let Some(bits) = scalar_to_lane_bits(scalar, kind) else {
                return gc_unsupported(store, "simd splat operand");
            };
            match crate::simd::exec_splat(sub, bits) {
                Some(out) => {
                    write(0, out);
                    crate::compile::TRAP_NONE
                }
                None => gc_unsupported(store, "simd splat"),
            }
        }
        Some(VecSig::ExtractS(_) | VecSig::ExtractU(_) | VecSig::Extract(_)) => {
            match crate::simd::exec_extract(sub, read(0), lane as usize) {
                Some(value) => {
                    write_value(value);
                    crate::compile::TRAP_NONE
                }
                None => gc_unsupported(store, "simd extract"),
            }
        }
        Some(VecSig::Replace(kind)) => {
            let scalar = lane_bits_to_value(read_word(0), kind);
            let Some(bits) = scalar_to_lane_bits(scalar, kind) else {
                return gc_unsupported(store, "simd replace operand");
            };
            let v = read(1);
            match crate::simd::exec_replace(sub, v, lane as usize, bits) {
                Some(out) => {
                    write(0, out);
                    crate::compile::TRAP_NONE
                }
                None => gc_unsupported(store, "simd replace"),
            }
        }
        Some(VecSig::Test) => match crate::simd::exec_any_all_true(sub, read(0)) {
            Some(out) => {
                write_word(0, out as u32 as u64);
                crate::compile::TRAP_NONE
            }
            None => gc_unsupported(store, "simd all_true"),
        },
        Some(VecSig::Bitmask) => match crate::simd::exec_bitmask(sub, read(0)) {
            Some(out) => {
                write_word(0, out as u32 as u64);
                crate::compile::TRAP_NONE
            }
            None => gc_unsupported(store, "simd bitmask"),
        },
        None => gc_unsupported(store, "simd opcode"),
    }
}

/// A compiled v128 memory/shuffle op (runtime helper modes 71-74): shuffle
/// (71) composes a vector from the two vectors in scratch by the lane-index
/// bytes packed into `x`/`y` (eight per word); a `v128.load*` form (72)
/// materializes the vector from the `op` code in `x` over the `size` bytes at
/// `y` (the effective address, bounds-checked by the compiled `mem_ea`); a
/// lane load (73) reads `x` bytes at `z` into lane `y` of the vector in
/// scratch; a lane store (74) writes lane `y`'s `x` bytes to `z`. Vector
/// results land in `scratch[0]`; all mirror the interpreter's v128 memory
/// instructions exactly.
#[cfg(feature = "compile")]
fn v128_mem(store: &mut Store, mode: u64, x: u64, y: u64, z: u64, scratch: *mut u64) -> i32 {
    match mode {
        71 => {
            let b = unsafe { scratch_read_v128(scratch, 0) };
            let a = unsafe { scratch_read_v128(scratch, 2) };
            let mut out = 0u128;
            for i in 0..16usize {
                let lane = if i < 8 {
                    (x >> (8 * i)) as u8
                } else {
                    (y >> (8 * (i - 8))) as u8
                };
                let source = if lane < 16 { a } else { b };
                let byte = crate::simd::lane_bits(source, (lane & 15) as usize, 1);
                out = crate::simd::set_lane(out, i, 1, byte);
            }
            unsafe { scratch_write_v128(scratch, 0, out) };
            crate::compile::TRAP_NONE
        }
        72 => {
            let Some(op) = crate::instr::VecLoadOp::from_code(x) else {
                return gc_unsupported(store, "simd load form");
            };
            let ptr = y as *const u8;
            let size = op.bytes();
            // SAFETY: the compiled `mem_ea` bounds-checked `size` bytes at
            // this effective address, and no growth can intervene between the
            // check and this call, so the slice stays in bounds.
            let bytes = unsafe { std::slice::from_raw_parts(ptr, size) };
            match load_vec(op, bytes) {
                Some(out) => {
                    unsafe { scratch_write_v128(scratch, 0, out) };
                    crate::compile::TRAP_NONE
                }
                None => gc_unsupported(store, "simd load form"),
            }
        }
        73 => {
            let size = x as usize;
            let lane = y as u8;
            let ptr = z as *const u8;
            let vector = unsafe { scratch_read_v128(scratch, 0) };
            // SAFETY: the compiled `mem_ea` bounds-checked `size` bytes at
            // this effective address (see mode 72).
            let bytes = unsafe { std::slice::from_raw_parts(ptr, size) };
            let mut bits = 0u64;
            for (i, &byte) in bytes.iter().enumerate() {
                bits |= u64::from(byte) << (8 * i);
            }
            let out = crate::simd::set_lane(vector, lane as usize, size, bits);
            unsafe { scratch_write_v128(scratch, 0, out) };
            crate::compile::TRAP_NONE
        }
        74 => {
            let size = x as usize;
            let lane = y as u8;
            let ptr = z as *mut u8;
            let vector = unsafe { scratch_read_v128(scratch, 0) };
            let bits = crate::simd::lane_bits(vector, lane as usize, size);
            // SAFETY: the compiled `mem_ea` bounds-checked `size` bytes at
            // this effective address (see mode 72).
            let bytes = unsafe { std::slice::from_raw_parts_mut(ptr, size) };
            for (i, byte) in bytes.iter_mut().enumerate() {
                *byte = (bits >> (8 * i)) as u8;
            }
            crate::compile::TRAP_NONE
        }
        _ => gc_unsupported(store, "v128 memory op"),
    }
}

/// Decode a value of `storage` from its single u64 scratch slot (a reference
/// decodes its token). A v128 has no single-slot form; callers read it with
/// [`storage_from_slot_words`].
#[cfg(feature = "compile")]
fn storage_from_slot(storage: StorageType, value: u64) -> Option<Value> {
    match storage {
        StorageType::I8 | StorageType::I16 | StorageType::I32 => {
            Some(Value::I32(value as u32 as i32))
        }
        StorageType::I64 => Some(Value::I64(value as i64)),
        StorageType::F32 => Some(Value::F32(value as u32)),
        StorageType::F64 => Some(Value::F64(value)),
        StorageType::Ref(reference) => value_from_call_slot(ValType::Ref(reference), value),
        StorageType::V128 => None,
    }
}

/// The number of u64 scratch words one field/element value of `storage`
/// occupies in the GC helpers' word-indexed layouts (a v128 spans two,
/// every other storage type one) — the layout both the compiled callers and
/// these helpers derive offsets from.
#[cfg(feature = "compile")]
fn storage_slot_words(storage: StorageType) -> usize {
    if matches!(storage, StorageType::V128) {
        2
    } else {
        1
    }
}

/// Read a struct/array field/element value of `storage` from the u64 slot
/// words starting at `scratch[word]` (a v128 spans two words, little-endian).
/// Returns `None` when the value cannot be encoded from its slots.
#[cfg(feature = "compile")]
fn storage_from_slot_words(storage: StorageType, scratch: *mut u64, word: usize) -> Option<Value> {
    if matches!(storage, StorageType::V128) {
        // SAFETY: the compiled caller spilled `word + 2` slots for the value.
        Some(Value::v128(unsafe { scratch_read_v128(scratch, word) }))
    } else {
        // SAFETY: the compiled caller spilled the single word slot.
        let bits = unsafe { *scratch.add(word) };
        storage_from_slot(storage, bits)
    }
}

/// Write a GC read result to the u64 slot word(s) starting at `scratch[word]`
/// (a v128 spans two words, little-endian; every other value one slot).
/// Returns `None` when the value cannot be encoded to slots.
#[cfg(feature = "compile")]
fn write_value_slots(scratch: *mut u64, word: usize, value: Value) -> Option<()> {
    match value {
        Value::V128(bits) => {
            // SAFETY: the caller reserves `word + 2` slots for the result.
            unsafe { scratch_write_v128(scratch, word, v128_to_u128(bits)) };
        }
        value => {
            let bits = value_to_call_slot(value)?;
            // SAFETY: the caller reserves the single result slot.
            unsafe { *scratch.add(word) = bits };
        }
    }
    Some(())
}

/// Rewrite the caller-owned memory descriptors at `mems` (one data-pointer +
/// byte-length `u64` pair per memory index of `instance`) from the store's
/// current cells. Called after an interpreted callee runs, since any
/// `memory.grow` it performed reallocated the memory's backing `Vec`.
#[cfg(feature = "compile")]
fn refresh_descriptors(store: &mut Store, instance: u64, mems: *mut u64) {
    let Some(cells) = store
        .instances
        .get(instance as usize)
        .map(|inst| inst.memories.clone())
    else {
        return;
    };
    for (index, cell) in cells.iter().enumerate() {
        let slot = unsafe { mems.add(2 * index) };
        match store.memories.get(*cell) {
            Some(memory) => unsafe {
                *slot = memory.bytes.as_ptr() as u64;
                *slot.add(1) = memory.bytes.len() as u64;
            },
            None => unsafe {
                *slot = 0;
                *slot.add(1) = 0;
            },
        }
    }
}

/// Fill a compiled body's `gvals` buffer from the store's global cells: one
/// u64 word per numeric global, two (lo/hi) per v128, in `cells` order — the
/// layout the compiled `do_global_get`/`set` use (cumulative word offsets).
/// `out` keeps its allocation between calls.
#[cfg(feature = "compile")]
fn seed_globals_into(store: &Store, cells: &[usize], out: &mut Vec<u64>) {
    out.clear();
    for &cell in cells {
        match store.globals[cell] {
            Value::I32(bits) => out.push(bits as u32 as u64),
            Value::I64(bits) => out.push(bits as u64),
            Value::F32(bits) => out.push(u64::from(bits)),
            Value::F64(bits) => out.push(bits),
            Value::V128([lo, hi]) => {
                out.push(lo);
                out.push(hi);
            }
            _ => out.push(0),
        }
    }
}

/// Flush a compiled body's `gvals` buffer back to the store's global cells,
/// consuming the same per-type word layout [`seed_globals_into`] produced.
#[cfg(feature = "compile")]
fn flush_globals(store: &mut Store, cells: &[usize], words: &[u64]) {
    let mut word = 0usize;
    for &cell in cells {
        let value = match store.global_types[cell].value {
            ValType::I32 => {
                let bits = words[word];
                word += 1;
                Value::I32(bits as u32 as i32)
            }
            ValType::I64 => {
                let bits = words[word];
                word += 1;
                Value::I64(bits as i64)
            }
            ValType::F32 => {
                let bits = words[word];
                word += 1;
                Value::F32(bits as u32)
            }
            ValType::F64 => {
                let bits = words[word];
                word += 1;
                Value::F64(bits)
            }
            ValType::V128 => {
                let lo = words[word];
                let hi = words[word + 1];
                word += 2;
                Value::V128([lo, hi])
            }
            _ => {
                // A compiled body never touches a non-carried global type;
                // keep the cursor in lockstep defensively.
                word += 1;
                continue;
            }
        };
        store.globals[cell] = value;
    }
}

/// A compiled `global.get` (mode 17) / `global.set` (mode 18) over any global
/// index-space entry — imported cells included. An imported cell can alias
/// another import slot, and a call-bearing body's writes must be visible to
/// (and reads fresh from) callees, so these access the store cell the way the
/// interpreter does instead of riding the caller-owned `gvals` snapshot. A
/// `get` writes the cell's value to `scratch` as its compiled slots (a v128
/// occupies two words; a reference rides its u64 token); a `set` reads them
/// back from `scratch`.
#[cfg(feature = "compile")]
fn global_op(store: &mut Store, instance: u64, mode: u64, x: u64, scratch: *mut u64) -> i32 {
    let cell = match store
        .instances
        .get(instance as usize)
        .and_then(|inst| inst.globals.get(x as usize))
        .copied()
    {
        Some(cell) => cell,
        None => {
            store.set_pending_error(ExecFail::Unsupported(
                "unresolved global in a compiled body",
            ));
            return crate::compile::TRAP_PENDING_ERROR;
        }
    };
    let value_ty = match store.global_types.get(cell).map(|ty| ty.value) {
        Some(value_ty) => value_ty,
        None => {
            store.set_pending_error(ExecFail::Unsupported(
                "unresolved global in a compiled body",
            ));
            return crate::compile::TRAP_PENDING_ERROR;
        }
    };
    if mode == 17 {
        // SAFETY: `scratch` is the caller-owned scratch region, sized for any
        // call site the body can lower (two words for a v128).
        unsafe {
            match store.globals[cell] {
                Value::V128([lo, hi]) => {
                    *scratch = lo;
                    *scratch.add(1) = hi;
                }
                value => match value_to_call_slot(value) {
                    Some(slot) => *scratch = slot,
                    None => {
                        store.set_pending_error(ExecFail::Unsupported(
                            "unsupported value across a compiled global.get",
                        ));
                        return crate::compile::TRAP_PENDING_ERROR;
                    }
                },
            }
        }
        return crate::compile::TRAP_NONE;
    }
    // Set: rebuild the value from the spilled slots and write the cell.
    let value = match value_ty {
        ValType::V128 => {
            // SAFETY: the compiled `global.set` spilled both words.
            let lo = unsafe { *scratch };
            let hi = unsafe { *scratch.add(1) };
            Value::V128([lo, hi])
        }
        ValType::Ref(_) => {
            // SAFETY: the compiled `global.set` spilled the token.
            let token = unsafe { *scratch };
            match crate::values::token_to_ref(token) {
                Some(value) => value,
                None => {
                    store.set_pending_error(ExecFail::Unsupported(
                        "unsupported token across a compiled global.set",
                    ));
                    return crate::compile::TRAP_PENDING_ERROR;
                }
            }
        }
        _ => {
            // SAFETY: the compiled `global.set` spilled the scalar slot.
            match value_from_call_slot(value_ty, unsafe { *scratch }) {
                Some(value) => value,
                None => {
                    store.set_pending_error(ExecFail::Unsupported(
                        "unsupported value across a compiled global.set",
                    ));
                    return crate::compile::TRAP_PENDING_ERROR;
                }
            }
        }
    };
    store.globals[cell] = value;
    crate::compile::TRAP_NONE
}

/// The inputs of the host-reachability walk, bundled so the recursive step
/// keeps a short argument list (see [`Store::host_reachable_bodies`]).
#[cfg(feature = "compile")]
struct HostWalk<'a> {
    module: &'a Module,
    funcs: &'a [FuncTarget],
    imported: usize,
    has_external_host: bool,
    /// The instance being analyzed (not yet pushed for a fresh
    /// instantiation; its `funcs`/`tables` are the slices above).
    self_id: usize,
    /// The instance's table index space: table index -> store cell id.
    tables: &'a [usize],
    /// The references this module's active element segments will put into
    /// each table index (evaluated but not yet applied — the analysis counts
    /// segment entries that have not landed yet).
    segment_targets: &'a std::collections::BTreeMap<u32, Vec<RefValue>>,
}

/// The table indices a module's **code** can write (`table.set`, `table.fill`,
/// `table.grow`, `table.copy` destination, `table.init`). Element segments are
/// applied once at instantiation and judged by the references they carry
/// instead.
#[cfg(feature = "compile")]
fn module_table_writes(module: &Module) -> std::collections::BTreeSet<u32> {
    let mut writes = std::collections::BTreeSet::new();
    for body in &module.bodies {
        for instr in &body.body {
            match instr {
                Instr::TableSet(table)
                | Instr::TableFill(table)
                | Instr::TableGrow(table)
                | Instr::TableInit { table, .. } => {
                    writes.insert(*table);
                }
                Instr::TableCopy { dst, .. } => {
                    writes.insert(*dst);
                }
                _ => {}
            }
        }
    }
    writes
}

impl Store {
    pub fn new() -> Self {
        Store {
            instances: Vec::new(),
            host_funcs: Vec::new(),
            globals: Vec::new(),
            global_types: Vec::new(),
            memories: Vec::new(),
            memory_types: Vec::new(),
            tables: Vec::new(),
            table_types: Vec::new(),
            tags: Vec::new(),
            exceptions: Vec::new(),
            objects: Vec::new(),
            suspended: Vec::new(),
            termination: None,
            #[cfg(feature = "compile")]
            compile_off: false,
            host_call: None,
            pending_error: None,
            #[cfg(feature = "compile")]
            native_depth: 0,
            #[cfg(feature = "compile")]
            native_frames: Vec::new(),
        }
    }

    /// A store whose running executions read `flag` at each loop back edge
    /// (the interpreter) and each loop header (the compiled backend), so a
    /// host that sets it from another thread stops a wasm loop. `Agent::new`
    /// attaches the agent's own termination request this way.
    pub fn with_termination(flag: Arc<AtomicBool>) -> Self {
        Self {
            termination: Some(flag),
            ..Self::new()
        }
    }

    /// The address the compiled backend's termination probe reads: the
    /// attached flag, or [`TERMINATION_NEVER`] when the store has none.
    pub fn termination_flag_ptr(&self) -> u64 {
        match &self.termination {
            Some(flag) => Arc::as_ptr(flag) as usize as u64,
            None => &TERMINATION_NEVER as *const AtomicBool as usize as u64,
        }
    }

    /// Whether a termination request is outstanding. Read at
    /// [`Engine::branch_to`], the interpreter's control-transfer choke point.
    fn termination_requested(&self) -> bool {
        self.termination
            .as_ref()
            .is_some_and(|flag| flag.load(Ordering::Relaxed))
    }

    /// Park a non-trap error for the running compiled call to drain.
    #[cfg(feature = "compile")]
    pub(crate) fn set_pending_error(&mut self, error: ExecFail) {
        self.pending_error = Some(error);
    }

    /// Take the parked error, if any (cleared on read).
    #[cfg(feature = "compile")]
    pub(crate) fn take_pending_error(&mut self) -> Option<ExecFail> {
        self.pending_error.take()
    }

    /// Force (or re-enable) the interpreter for this store's invocations,
    /// bypassing compiled bodies. Cut 11 equivalence tests compare the two
    /// paths on the same module.
    #[cfg(feature = "compile")]
    pub fn set_compile(&mut self, enabled: bool) {
        self.compile_off = !enabled;
    }

    /// Install (or replace, or remove with `None`) the synchronous host-call
    /// driver. With one installed, compiled bodies call external host functions
    /// synchronously instead of staying interpreted for host reachability;
    /// toggling it re-derives that analysis, so bodies become (or stop being)
    /// compilable under the new rule.
    pub fn set_host_call(&mut self, call: Option<HostCall>) {
        let had = self.host_call.is_some();
        self.host_call = call;
        #[cfg(feature = "compile")]
        {
            if had == self.host_call.is_some() {
                return;
            }
            for instance in &mut self.instances {
                instance.host_reachable.fill(false);
            }
            self.recompute_host_reachability();
        }
        #[cfg(not(feature = "compile"))]
        let _ = had;
    }

    /// The opaque context the embedder's host-call driver is called with, when
    /// a driver is installed.
    pub fn host_call_context(&self) -> Option<u64> {
        self.host_call.map(|call| call.context)
    }

    /// Point the installed host-call driver at a (possibly new) embedder
    /// context; a no-op when no driver is installed.
    pub fn set_host_call_context(&mut self, context: u64) {
        if let Some(call) = &mut self.host_call {
            call.context = context;
        }
    }

    /// Park an in-flight wasm exception as the pending error, the way a
    /// compiled `throw` does: the next `try_table` dispatch, the invocation
    /// entry, or the synchronous host-call path sees it. Used by the
    /// synchronous host-call driver.
    pub fn park_exception(&mut self, exn: usize) {
        self.pending_error = Some(ExecFail::Exception(exn));
    }

    /// Run the installed synchronous host-call driver for `token` with `args`
    /// and the host function's declared results. Returns the results the
    /// driver wrote, or the failure it left on the store: a parked exception
    /// ([`Store::park_exception`]) comes back as [`ExecFail::Exception`], so
    /// the caller unwinds it like a wasm `throw`; a driver that returned
    /// failure without parking one reports the generic error below.
    pub fn host_call_sync(&mut self, token: u64, args: &[Value]) -> Result<Vec<Value>, ExecFail> {
        let Some(host_call) = self.host_call else {
            return Err(ExecFail::Unsupported(
                "external host function without a host driver",
            ));
        };
        let ty = self
            .host_funcs
            .iter()
            .find(|host| host.token == Some(token))
            .map(|host| host.ty.clone())
            .ok_or(ExecFail::Unsupported("unknown external host function"))?;
        if ty.params.len() != args.len() {
            return Err(ExecFail::Unsupported("external host function arity"));
        }
        let mut out = Vec::with_capacity(ty.results.len());
        for result in &ty.results {
            out.push(default_value(*result)?);
        }
        let ok = (host_call.call)(host_call.context, token, args, &mut out);
        if !ok {
            if let Some(error) = self.pending_error.take() {
                return Err(error);
            }
            return Err(ExecFail::Unsupported("external host function failed"));
        }
        Ok(out)
    }

    /// Cut 11 item 14: the lazy compile tier. Returns the compiled entry for
    /// module-defined body `defined` of `instance`, compiling it now if this
    /// is the first time execution has reached it.
    ///
    /// `None` — the body stays interpreted — for an interpreter-forced store
    /// (including the call helper's own interpreted fallback, which forces
    /// `compile_off` for a whole subtree), a body whose callee graph can reach
    /// an external host (it cannot suspend at a native frame), a body outside
    /// the lowering subset, and an instance instantiated while compilation was
    /// off (its `compiled` table is empty).
    ///
    /// Installing an entry overwrites one slot of a table that is only ever
    /// resized by `instantiate`, which cannot run while a native call is in
    /// flight, so a pointer handed out here stays valid for the call.
    #[cfg(feature = "compile")]
    fn ensure_compiled(
        &mut self,
        instance: usize,
        defined: usize,
    ) -> Option<*const crate::compile::CompiledFunc> {
        if self.compile_off {
            return None;
        }
        let inst = self.instances.get_mut(instance)?;
        // A compile-off instantiation leaves the table empty; that is also how
        // a store flipped back on leaves its older instances.
        if inst.compiled.len() <= defined {
            return None;
        }
        if let Some(func) = inst.compiled[defined].as_ref() {
            return Some(func as *const crate::compile::CompiledFunc);
        }
        if inst.host_reachable.get(defined).copied().unwrap_or(false) {
            return None;
        }
        let func = crate::compile::compile_body(&inst.module, defined)?;
        inst.entries[defined] = func.entry_addr();
        inst.compiled[defined] = Some(func);
        inst.compiled[defined].as_ref().map(|func| func as *const _)
    }

    /// How many of `instance`'s module-defined bodies have compiled so far.
    /// The lazy tier's progress: an uncompiled body simply runs interpreted,
    /// so execution cannot observe it (`None` when compilation is off for the
    /// instance, or there is no such instance).
    #[cfg(feature = "compile")]
    pub fn compiled_bodies(&self, instance: usize) -> Option<usize> {
        self.instances
            .get(instance)
            .map(|inst| inst.compiled.iter().filter(|entry| entry.is_some()).count())
    }

    /// Compiled-coverage totals across every live instance: how many
    /// module-defined functions compile vs. the total, plus a coarse reason
    /// per function that did not (see [`crate::compile::body_compile_reason`]).
    /// An interpreter-forced store reports zeros. Each fallback records its
    /// module-defined body index alongside the coarse reason, so a run can
    /// pinpoint which functions of which module stayed interpreted.
    ///
    /// Instantiation compiles lazily, so a body that never ran has no entry
    /// yet. This is a *static* measure, so it forces every body through the
    /// tier before counting (`ensure_compiled` on an already-compiled body
    /// just returns its entry).
    #[cfg(feature = "compile")]
    pub fn compile_coverage(&mut self) -> (usize, usize, Vec<(usize, String)>) {
        let mut compiled = 0usize;
        let mut defined = 0usize;
        let mut reasons = Vec::new();
        for instance in 0..self.instances.len() {
            if self.instances[instance].compiled.is_empty() {
                // Interpreter-forced store: nothing was compiled.
                continue;
            }
            let bodies = self.instances[instance].module.bodies.len();
            defined += bodies;
            for index in 0..bodies {
                if self.ensure_compiled(instance, index).is_some() {
                    compiled += 1;
                } else {
                    reasons.push((
                        index,
                        crate::compile::body_compile_reason(
                            &self.instances[instance].module,
                            index,
                        ),
                    ));
                }
            }
        }
        (compiled, defined, reasons)
    }

    /// Register a type-only host function (spectest `print*` family); returns
    /// its id.
    pub fn host_func(&mut self, ty: FuncType) -> usize {
        self.host_funcs.push(HostFunc { ty, token: None });
        self.host_funcs.len() - 1
    }

    /// Register an *external* host function — one whose results the caller of
    /// a resumable run supplies via [`Store::resume`]. The JS-API registers a
    /// JS closure import this way, keyed by an embedder `token`. Returns its
    /// id.
    pub fn external_host(&mut self, ty: FuncType, token: u64) -> usize {
        let first = !self.has_external_host();
        self.host_funcs.push(HostFunc {
            ty,
            token: Some(token),
        });
        // With an external host in the store, a table cell a module's code can
        // write may now receive a host-reaching reference (a funcref argument
        // the host supplies), so those cells leave the compiled indirect path.
        #[cfg(feature = "compile")]
        if first {
            self.taint_wasm_writable_tables();
        }
        #[cfg(not(feature = "compile"))]
        let _ = first;
        self.host_funcs.len() - 1
    }

    /// A table slot was written outside wasm (the JS-API `Table.prototype`
    /// `set`/`grow`): when the stored reference can reach an external host, the
    /// cell stops taking part in the compiled indirect path and compiled bodies
    /// that relied on its contents are demoted. No compiled frame is active
    /// here: JS only runs while the engine is parked or outside a wasm run.
    pub fn note_table_reference(&mut self, cell: usize, reference: RefValue) {
        #[cfg(feature = "compile")]
        {
            if self.compile_off {
                return;
            }
            match self.tables.get(cell) {
                Some(table) if !table.host_tainted => {}
                _ => return,
            }
            if !self.reference_target_reaches_host(reference) {
                return;
            }
            if let Some(table) = self.tables.get_mut(cell) {
                table.host_tainted = true;
            }
            self.recompute_host_reachability();
        }
        #[cfg(not(feature = "compile"))]
        let _ = (cell, reference);
    }

    /// Whether a reference written from outside wasm can drive an external
    /// host. Unresolvable targets stay conservative.
    #[cfg(feature = "compile")]
    fn reference_target_reaches_host(&self, reference: RefValue) -> bool {
        let RefValue::Func(address) = reference else {
            return false;
        };
        let Some(target) = self
            .instances
            .get(address.instance)
            .and_then(|inst| inst.funcs.get(address.index))
            .copied()
        else {
            return true;
        };
        match target {
            FuncTarget::Host(id) => self.host_has_token(id),
            FuncTarget::Owned { instance, defined } => self
                .instances
                .get(instance)
                .and_then(|inst| inst.host_reachable.get(defined))
                .copied()
                .unwrap_or(true),
        }
    }

    /// The store just gained its first external host: every table cell a
    /// module's code can write is now possibly host-reaching.
    #[cfg(feature = "compile")]
    fn taint_wasm_writable_tables(&mut self) {
        if self.compile_off {
            return;
        }
        let mut changed = false;
        for table in &mut self.tables {
            if table.wasm_writable && !table.host_tainted {
                table.host_tainted = true;
                changed = true;
            }
        }
        if changed {
            self.recompute_host_reachability();
        }
    }

    /// Re-derive every instance's host-reachable bodies against the store's
    /// current table cells and demote the compiled entries that are no longer
    /// allowed to run natively. Reachability only grows (a tainted cell can
    /// only add reachable bodies), so iterating to a fixpoint terminates; each
    /// round lets an earlier instance's raised answer reach later instances'
    /// cross-instance references.
    #[cfg(feature = "compile")]
    fn recompute_host_reachability(&mut self) {
        loop {
            let mut changed = false;
            for index in 0..self.instances.len() {
                if self.instances[index].compiled.is_empty() {
                    // Compiled nothing (compile-off instantiation, or no
                    // bodies): the interpreter's parked-run path already.
                    continue;
                }
                let fresh = {
                    let instance = &self.instances[index];
                    let applied = std::collections::BTreeMap::new();
                    self.host_reachable_bodies(
                        &instance.module,
                        &instance.funcs,
                        &instance.tables,
                        index,
                        &applied,
                    )
                };
                let instance = &mut self.instances[index];
                for (defined, reachable) in fresh.into_iter().enumerate() {
                    if !reachable
                        || instance
                            .host_reachable
                            .get(defined)
                            .copied()
                            .unwrap_or(true)
                    {
                        continue;
                    }
                    instance.host_reachable[defined] = true;
                    // Safe to drop: no compiled frame is on the stack whenever
                    // JS runs or a module is instantiated.
                    instance.compiled[defined] = None;
                    instance.entries[defined] = 0;
                    changed = true;
                }
            }
            if !changed {
                break;
            }
        }
    }

    /// Register a standalone tag cell (a JS-API `WebAssembly.Tag`); returns
    /// its id. The payload shape is the tag's function type (parameters only).
    pub fn tag(&mut self, ty: FuncType) -> usize {
        self.tags.push(TagInst { ty, owner: None });
        self.tags.len() - 1
    }

    /// Register a standalone global cell (spectest values); returns its id.
    pub fn global(&mut self, ty: GlobalType, value: Value) -> usize {
        self.global_types.push(ty);
        self.globals.push(value);
        self.globals.len() - 1
    }

    /// Register a standalone memory cell (spectest memory); returns its id.
    pub fn memory(&mut self, ty: MemType) -> Result<usize, ExecFail> {
        let memory = Memory::new(ty.limits.min, ty.limits.max, ty.limits.shared)
            .map_err(ExecFail::Unsupported)?;
        self.memory_types.push(ty);
        self.memories.push(memory);
        Ok(self.memories.len() - 1)
    }

    /// Register a standalone table cell (spectest table); returns its id.
    pub fn table(&mut self, ty: TableType, init: RefValue) -> Result<usize, ExecFail> {
        let table =
            TableInst::new(ty.limits.min, ty.limits.max, init).map_err(ExecFail::Unsupported)?;
        self.table_types.push(ty);
        self.tables.push(table);
        Ok(self.tables.len() - 1)
    }

    /// Which module-defined bodies of the instance being instantiated can
    /// reach an external host function (Cut 11 Wave 3's
    /// one-host-call-mechanism rule): a native run cannot suspend at an
    /// external host boundary, so those bodies are not compiled and fall back
    /// to the interpreter's parked-run protocol. `funcs` is the new instance's
    /// full function index space (resolved imports, then its own defined
    /// bodies), `tables` its table index space (store cell ids) and
    /// `segment_targets` the references this module's active element segments
    /// are about to put into each table index.
    ///
    /// Direct calls follow the resolved index space. An indirect call is
    /// judged from the targets its table cell can hold: the cell's current
    /// elements plus this module's pending segment items, filtered by the type
    /// the call declares (the runtime check the call performs). A cell whose
    /// contents the segments do not fix — one a module's code can write, or
    /// one already tainted — stays conservative. A `call_ref` reads its target
    /// off the operand stack, so any external host in the store rules it out.
    #[cfg(feature = "compile")]
    fn host_reachable_bodies(
        &self,
        module: &Module,
        funcs: &[FuncTarget],
        tables: &[usize],
        self_id: usize,
        segment_targets: &std::collections::BTreeMap<u32, Vec<RefValue>>,
    ) -> Vec<bool> {
        // A synchronous host-call driver makes reaching a host a non-issue:
        // compiled bodies call it like any other callee, and the interpreter
        // (reached from a native frame through the call helper's fallback, or
        // as the entry body) calls it the same way instead of parking — so no
        // body is held back for host reachability.
        if self.host_call.is_some() {
            return vec![false; module.bodies.len()];
        }
        let imported = module
            .imports
            .iter()
            .filter(|import| matches!(&import.desc, ImportDesc::Func(_)))
            .count();
        // DFS states over the module's own bodies: 0 unvisited, 1 on the
        // current path, 2 resolved (`result[defined]` holds the answer). Only
        // this module's bodies can cycle: every cross-instance edge points at
        // another instance's body, whose `host_reachable` answer is read
        // (monotone in `Store::recompute_host_reachability`, which re-runs
        // until nothing changes).
        let mut result = vec![false; module.bodies.len()];
        let mut state = vec![0u8; module.bodies.len()];
        let walk = HostWalk {
            module,
            funcs,
            imported,
            has_external_host: self.has_external_host(),
            self_id,
            tables,
            segment_targets,
        };
        for defined in 0..module.bodies.len() {
            self.host_reachable_of(&walk, defined, &mut state, &mut result);
        }
        result
    }

    /// Whether the store holds an external host function (a JS-API import):
    /// the only call the compiled path cannot make.
    pub fn has_external_host(&self) -> bool {
        self.host_funcs.iter().any(|host| host.token.is_some())
    }

    /// Whether host function `id` is external (its results come from the
    /// embedder, so reaching it parks a resumable run).
    #[cfg(feature = "compile")]
    fn host_has_token(&self, id: usize) -> bool {
        self.host_funcs
            .get(id)
            .is_some_and(|host| host.token.is_some())
    }

    /// Whether `reference` can be the callee of a `call_indirect` with
    /// `type_index` in `walk.module`: the runtime type check the call would
    /// perform. Null and non-function references can never match.
    #[cfg(feature = "compile")]
    fn reference_can_be_called_as(
        &self,
        walk: &HostWalk<'_>,
        reference: RefValue,
        type_index: u32,
    ) -> bool {
        let RefValue::Func(address) = reference else {
            return false;
        };
        let Some(target) = self.function_target(walk, address) else {
            return false;
        };
        match target {
            FuncTarget::Host(id) => {
                let declared = walk.module.func_at_cloned(type_index);
                declared.is_some_and(|ty| self.host_funcs.get(id).is_some_and(|host| host.ty == ty))
            }
            FuncTarget::Owned { instance, defined } => {
                let (owner, owner_type) = if instance == walk.self_id {
                    match walk.module.functions.get(defined) {
                        Some(ty) => (walk.module, *ty),
                        None => return false,
                    }
                } else {
                    match self
                        .instances
                        .get(instance)
                        .and_then(|inst| inst.module.functions.get(defined))
                    {
                        Some(ty) => (&self.instances[instance].module, *ty),
                        None => return false,
                    }
                };
                crate::module::type_indices_equivalent(
                    &walk.module.types,
                    &walk.module.rec_groups,
                    type_index,
                    &owner.types,
                    &owner.rec_groups,
                    owner_type,
                )
            }
        }
    }

    /// Resolve a function reference address against the instance being
    /// analyzed (`walk.funcs`, full index space) or an existing instance.
    #[cfg(feature = "compile")]
    fn function_target(&self, walk: &HostWalk<'_>, address: FuncAddr) -> Option<FuncTarget> {
        if address.instance == walk.self_id {
            walk.funcs.get(address.index).copied()
        } else {
            self.instances
                .get(address.instance)
                .and_then(|inst| inst.funcs.get(address.index))
                .copied()
        }
    }

    /// Whether calling `reference` can reach an external host function.
    #[cfg(feature = "compile")]
    fn reference_reaches_host(
        &self,
        walk: &HostWalk<'_>,
        reference: RefValue,
        state: &mut [u8],
        result: &mut [bool],
    ) -> bool {
        let RefValue::Func(address) = reference else {
            return false;
        };
        let Some(target) = self.function_target(walk, address) else {
            // An unresolvable reference: stay conservative.
            return walk.has_external_host;
        };
        self.target_reaches_host(walk, target, Some((state, result)))
    }

    /// Whether calling `target` can reach an external host function. Own
    /// bodies of the instance being analyzed recurse through `dfs`; other
    /// instances answer from their recorded `host_reachable` (monotone: a
    /// tainted cell can only add reachable bodies).
    #[cfg(feature = "compile")]
    fn target_reaches_host(
        &self,
        walk: &HostWalk<'_>,
        target: FuncTarget,
        dfs: Option<(&mut [u8], &mut [bool])>,
    ) -> bool {
        match target {
            FuncTarget::Host(id) => self.host_has_token(id),
            FuncTarget::Owned { instance, defined } if instance == walk.self_id => {
                match dfs {
                    // Reached from the body walk: recurse into the DFS so
                    // cycles among this instance's bodies resolve.
                    Some((state, result)) => self.host_reachable_of(walk, defined, state, result),
                    // Imported targets never name this instance's own body, so
                    // this is an unexpected shape: stay conservative.
                    None => true,
                }
            }
            FuncTarget::Owned { instance, defined } => self
                .instances
                .get(instance)
                .and_then(|inst| inst.host_reachable.get(defined))
                .copied()
                .unwrap_or(true),
        }
    }

    /// Whether a `call_indirect`/`return_call_indirect` of `walk.module`
    /// through `table_index` with declared type `type_index` can reach an
    /// external host function.
    #[cfg(feature = "compile")]
    fn indirect_call_reaches_host(
        &self,
        walk: &HostWalk<'_>,
        type_index: u32,
        table_index: u32,
        state: &mut [u8],
        result: &mut [bool],
    ) -> bool {
        let cell = match walk.tables.get(table_index as usize).copied() {
            Some(cell) => cell,
            None => return walk.has_external_host,
        };
        let Some(table) = self.tables.get(cell) else {
            return walk.has_external_host;
        };
        // A cell a module's code can write may receive a host-reaching
        // reference at any time (through `table.set`, `table.init`, ...), and
        // a tainted cell already holds one. Only cells whose contents element
        // segments fix can be judged from the contents below.
        if table.host_tainted || table.wasm_writable {
            return walk.has_external_host;
        }
        let own_targets: &[RefValue] = walk
            .segment_targets
            .get(&table_index)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        for reference in table.elements.iter().chain(own_targets) {
            let reference = *reference;
            if !self.reference_can_be_called_as(walk, reference, type_index) {
                continue;
            }
            if self.reference_reaches_host(walk, reference, state, result) {
                return true;
            }
        }
        false
    }

    /// Whether executing body `defined` (of the instance `host_reachable_bodies`
    /// is analyzing) can reach an external host: `Call`/`ReturnCall` through
    /// the resolved function index space, and `call_indirect` through the
    /// targets its table cell can hold. A `call_ref` target is read off the
    /// operand stack, so any external host in the store rules it out.
    #[cfg(feature = "compile")]
    fn host_reachable_of(
        &self,
        walk: &HostWalk<'_>,
        defined: usize,
        state: &mut [u8],
        result: &mut [bool],
    ) -> bool {
        if state[defined] == 2 {
            return result[defined];
        }
        if state[defined] == 1 {
            // A back edge to a body still being resolved contributes nothing:
            // any cycle member that reaches a host reports it when it finishes.
            return false;
        }
        state[defined] = 1;
        let mut reachable = false;
        for instr in &walk.module.bodies[defined].body {
            let index = match instr {
                Instr::Call(index) | Instr::ReturnCall(index) => *index as usize,
                Instr::CallIndirect {
                    type_index,
                    table_index,
                }
                | Instr::ReturnCallIndirect {
                    type_index,
                    table_index,
                } => {
                    if self.indirect_call_reaches_host(
                        walk,
                        *type_index,
                        *table_index,
                        state,
                        result,
                    ) {
                        reachable = true;
                        break;
                    }
                    continue;
                }
                Instr::CallRef(_) | Instr::ReturnCallRef(_) => {
                    if walk.has_external_host {
                        reachable = true;
                        break;
                    }
                    continue;
                }
                _ => continue,
            };
            if index < walk.imported {
                match walk.funcs.get(index) {
                    // A direct call to a token'd host import (a JS-API
                    // closure) would park the run; the compiled path cannot.
                    // A direct call into another instance's body reaches the
                    // host only when that body can.
                    Some(&target) if self.target_reaches_host(walk, target, None) => {
                        reachable = true;
                    }
                    Some(_) | None => {}
                }
            } else if self.host_reachable_of(walk, index - walk.imported, state, result) {
                reachable = true;
            }
            if reachable {
                break;
            }
        }
        state[defined] = 2;
        result[defined] = reachable;
        reachable
    }

    /// Instantiate `module`, resolving each import through `resolve` (module
    /// name, field name) to an [`ExternVal`] or `None` for an unknown import.
    /// Returns the new instance's id.
    ///
    /// The start function runs to completion here, so an external host call
    /// during start is refused: this form has no way to deliver host results.
    /// Use [`Store::instantiate_deferred`] when the embedder can resume.
    pub fn instantiate(
        &mut self,
        module: &Module,
        resolve: &mut dyn FnMut(&str, &str) -> Option<ExternVal>,
    ) -> Result<usize, InstantiateError> {
        let (id, progress) = self.instantiate_deferred(module, resolve)?;
        if let Some(progress) = progress {
            match progress {
                RunProgress::Finished(_) => {}
                RunProgress::Host(_) => {
                    self.suspended.pop();
                    return Err(InstantiateError::Unsupported(
                        "external host function in a non-resumable run",
                    ));
                }
            }
        }
        Ok(id)
    }

    /// Instantiate `module` and begin its start function without running it.
    ///
    /// Returns the instance id and the start function's progress: `None` when
    /// the module has no start function, `Some(Finished)` when it ran to
    /// completion, and `Some(Host(..))` when it parked at an external host
    /// call, which the caller resumes with [`Store::resume`]. The instance is
    /// registered and its segments are initialized before the start function
    /// begins, so a parked instance is visible to the store; a caller that
    /// abandons the run should discard the instance (or the store) itself.
    pub fn instantiate_deferred(
        &mut self,
        module: &Module,
        resolve: &mut dyn FnMut(&str, &str) -> Option<ExternVal>,
    ) -> Result<(usize, Option<RunProgress>), InstantiateError> {
        let self_id = self.instances.len();
        let mut funcs = Vec::with_capacity(module.imports.len() + module.functions.len());
        let mut tables = Vec::with_capacity(module.imports.len());
        let mut globals = Vec::with_capacity(module.imports.len());
        let mut memories = Vec::with_capacity(module.imports.len());
        let mut tags = Vec::with_capacity(module.imports.len());

        for import in &module.imports {
            match &import.desc {
                ImportDesc::Func(type_index) => {
                    let value = resolve(&import.module, &import.name)
                        .ok_or(InstantiateError::Unlinkable("unknown import"))?;
                    match value {
                        ExternVal::HostFunc(id) => {
                            let target = FuncTarget::Host(id);
                            if !self.func_type_matches(module, *type_index, target) {
                                return Err(InstantiateError::Unlinkable(
                                    "incompatible import type",
                                ));
                            }
                            funcs.push(FuncTarget::Host(id));
                        }
                        ExternVal::Func { instance, index } => {
                            let target = *self
                                .instances
                                .get(instance)
                                .and_then(|i| i.funcs.get(index))
                                .ok_or(InstantiateError::Unlinkable("unknown import"))?;
                            if !self.func_type_matches(module, *type_index, target) {
                                return Err(InstantiateError::Unlinkable(
                                    "incompatible import type",
                                ));
                            }
                            funcs.push(target);
                        }
                        ExternVal::Unsupported(reason) => {
                            return Err(InstantiateError::Unsupported(reason));
                        }
                        _ => {
                            return Err(InstantiateError::Unlinkable("incompatible import type"));
                        }
                    }
                }
                ImportDesc::Global(gty) => {
                    let value = resolve(&import.module, &import.name)
                        .ok_or(InstantiateError::Unlinkable("unknown import"))?;
                    match value {
                        ExternVal::Global(cell) => {
                            let actual = *self
                                .global_types
                                .get(cell)
                                .ok_or(InstantiateError::Unlinkable("unknown import"))?;
                            // Mutability must match exactly. An immutable
                            // import's value type may subsume (a non-null
                            // `(ref func)` satisfies `funcref`), but a mutable
                            // global is an invariant container: the importer
                            // could write into it, so the value type must be
                            // identical.
                            let value_ok = if gty.mutable {
                                gty.value == actual.value
                            } else {
                                matches_val(gty.value, actual.value)
                            };
                            if actual.mutable != gty.mutable || !value_ok {
                                return Err(InstantiateError::Unlinkable(
                                    "incompatible import type",
                                ));
                            }
                            globals.push(cell);
                        }
                        ExternVal::Unsupported(reason) => {
                            return Err(InstantiateError::Unsupported(reason));
                        }
                        _ => {
                            return Err(InstantiateError::Unlinkable("incompatible import type"));
                        }
                    }
                }
                ImportDesc::Memory(mt) => {
                    let value = resolve(&import.module, &import.name)
                        .ok_or(InstantiateError::Unlinkable("unknown import"))?;
                    match value {
                        ExternVal::Memory(cell) => {
                            let actual = self.memory_type_of(cell);
                            if !memory_matches(actual, *mt) {
                                return Err(InstantiateError::Unlinkable(
                                    "incompatible import type",
                                ));
                            }
                            memories.push(cell);
                        }
                        ExternVal::Unsupported(reason) => {
                            return Err(InstantiateError::Unsupported(reason));
                        }
                        _ => {
                            return Err(InstantiateError::Unlinkable("incompatible import type"));
                        }
                    }
                }
                ImportDesc::Table(tt) => {
                    let value = resolve(&import.module, &import.name)
                        .ok_or(InstantiateError::Unlinkable("unknown import"))?;
                    match value {
                        ExternVal::Table(cell) => {
                            let actual = self.table_type_of(cell);
                            if !table_matches(actual, *tt) {
                                return Err(InstantiateError::Unlinkable(
                                    "incompatible import type",
                                ));
                            }
                            tables.push(cell);
                        }
                        ExternVal::Unsupported(reason) => {
                            return Err(InstantiateError::Unsupported(reason));
                        }
                        _ => {
                            return Err(InstantiateError::Unlinkable("incompatible import type"));
                        }
                    }
                }
                ImportDesc::Tag(type_index) => {
                    let expected = module
                        .func_at_cloned(*type_index)
                        .ok_or(InstantiateError::Unlinkable("unknown import"))?;
                    let value = resolve(&import.module, &import.name)
                        .ok_or(InstantiateError::Unlinkable("unknown import"))?;
                    match value {
                        ExternVal::Tag(cell) => {
                            // Tags match by payload shape: the imported type
                            // must be equivalent to the tag's declared type
                            // (cross-module rec-group aware when the tag was
                            // declared by a module).
                            let ok = match self.tags.get(cell).and_then(|t| t.owner) {
                                Some((owner_instance, owner_type)) => {
                                    self.instances.get(owner_instance).is_some_and(|owner| {
                                        crate::module::type_indices_equivalent(
                                            &module.types,
                                            &module.rec_groups,
                                            *type_index,
                                            &owner.module.types,
                                            &owner.module.rec_groups,
                                            owner_type,
                                        )
                                    })
                                }
                                None => self.tags.get(cell).map(|t| t.ty.clone()) == Some(expected),
                            };
                            if !ok {
                                return Err(InstantiateError::Unlinkable(
                                    "incompatible import type",
                                ));
                            }
                            tags.push(cell);
                        }
                        ExternVal::Unsupported(reason) => {
                            return Err(InstantiateError::Unsupported(reason));
                        }
                        _ => {
                            return Err(InstantiateError::Unlinkable("incompatible import type"));
                        }
                    }
                }
            }
        }

        for (defined, _) in module.functions.iter().enumerate() {
            funcs.push(FuncTarget::Owned {
                instance: self_id,
                defined,
            });
        }

        for type_index in &module.tags {
            let ty = module
                .func_at_cloned(*type_index)
                .ok_or(InstantiateError::Unlinkable("unknown tag type"))?;
            self.tags.push(TagInst {
                ty,
                owner: Some((self_id, *type_index)),
            });
            tags.push(self.tags.len() - 1);
        }

        for table in &module.tables {
            let init = if let Some(init_expr) = &table.init {
                let values = self.global_values(&globals);
                eval_ref_const(self, module, init_expr, &values, self_id)?
            } else {
                RefValue::Null
            };
            self.table_types.push(table.ty);
            self.tables.push(
                TableInst::new(table.ty.limits.min, table.ty.limits.max, init)
                    .map_err(InstantiateError::Unlinkable)?,
            );
            tables.push(self.tables.len() - 1);
        }

        for memory in &module.memories {
            self.memory_types.push(*memory);
            self.memories.push(
                Memory::new(memory.limits.min, memory.limits.max, memory.limits.shared)
                    .map_err(InstantiateError::Unlinkable)?,
            );
            memories.push(self.memories.len() - 1);
        }

        for global in &module.globals {
            let values = self.global_values(&globals);
            let value = eval_const(self, module, &global.init, &values, self_id)
                .map_err(InstantiateError::from)?;
            self.global_types.push(global.ty);
            self.globals.push(value);
            globals.push(self.globals.len() - 1);
        }

        // Cut 11 Wave 3: bodies that can reach an external host function are
        // not compiled (they run interpreted, whose parked-run protocol is the
        // one host-call mechanism). `Store::ensure_compiled` consults this
        // before compiling a body on demand.
        //
        // A `call_indirect` is judged from what its table cell can hold: the
        // cell's current elements plus the references this module's active
        // element segments are about to put there, filtered by the call site's
        // declared type. A cell a module's code can write may later hold a
        // host-reaching reference, so with an external host in the store it
        // cannot take part in the compiled indirect path either.
        #[cfg(feature = "compile")]
        let mut tainted_cells: Vec<usize> = Vec::new();
        #[cfg(feature = "compile")]
        let active_targets: std::collections::BTreeMap<u32, Vec<RefValue>> = if self.compile_off {
            std::collections::BTreeMap::new()
        } else {
            let values = self.global_values(&globals);
            let mut targets: std::collections::BTreeMap<u32, Vec<RefValue>> =
                std::collections::BTreeMap::new();
            for segment in &module.elements {
                let ElementMode::Active { table, .. } = &segment.mode else {
                    continue;
                };
                for item in &segment.init {
                    let reference = eval_ref_const(self, module, item, &values, self_id)?;
                    targets.entry(*table).or_default().push(reference);
                }
            }
            for table_index in module_table_writes(module) {
                if let Some(cell) = tables.get(table_index as usize).copied() {
                    self.tables[cell].wasm_writable = true;
                    if self.has_external_host() && !self.tables[cell].host_tainted {
                        self.tables[cell].host_tainted = true;
                        tainted_cells.push(cell);
                    }
                }
            }
            targets
        };
        #[cfg(feature = "compile")]
        let host_reachable = if self.compile_off {
            Vec::new()
        } else {
            self.host_reachable_bodies(module, &funcs, &tables, self_id, &active_targets)
        };

        #[cfg(feature = "compile")]
        let compiled: Vec<Option<crate::compile::CompiledFunc>> = if self.compile_off {
            // Interpreter-forced store: don't pay the compile cost at all (the
            // equivalence harness runs whole corpora twice).
            Vec::new()
        } else {
            // Cut 11 item 14: nothing compiles up front. A body compiles the
            // first time execution reaches it (`Store::ensure_compiled`), so a
            // module with many rarely-called bodies pays only for what runs.
            (0..module.bodies.len()).map(|_| None).collect()
        };
        // The direct-call table compiled bodies consult through the scratch
        // region's metadata slot: an address per compiled body, 0 where a body
        // stays interpreted (its callers then go through the helper).
        #[cfg(feature = "compile")]
        let entries: Vec<u64> = compiled
            .iter()
            .map(|entry| entry.as_ref().map_or(0, |func| func.entry_addr()))
            .collect();
        self.instances.push(Instance {
            module: module.clone(),
            funcs,
            tables,
            globals,
            memories,
            tags,
            element_segments: Vec::new(),
            data_segments: Vec::new(),
            depth_limit: DEFAULT_DEPTH_LIMIT,
            body_maps: vec![None; module.bodies.len()],
            #[cfg(feature = "compile")]
            compiled,
            #[cfg(feature = "compile")]
            entries,
            #[cfg(feature = "compile")]
            host_reachable,
        });

        // Instantiate element segments in order (all elements before data),
        // then data segments. Writes to imported tables/memories land in the
        // shared cells and persist even if a later segment traps.
        #[cfg(feature = "compile")]
        let mut segment_applied = false;
        for segment in &module.elements {
            let values = self.global_values(&self.instances[self_id].globals);
            let items: Vec<RefValue> = segment
                .init
                .iter()
                .map(|item| eval_ref_const(self, module, item, &values, self_id))
                .collect::<Result<_, _>>()?;
            match &segment.mode {
                ElementMode::Active { table, offset } => {
                    let cell = self.instances[self_id]
                        .tables
                        .get(*table as usize)
                        .copied()
                        .ok_or(InstantiateError::Trap(Trap::OutOfBoundsTableAccess))?;
                    let offset_value = eval_const(self, module, offset, &values, self_id)
                        .map_err(InstantiateError::from)?;
                    // The active offset's width follows the table's address
                    // type: i32 for a 32-bit table, i64 for a table64.
                    let start = match offset_value {
                        Value::I32(offset) => offset as u32 as usize,
                        Value::I64(offset) => offset as u64 as usize,
                        _ => {
                            return Err(InstantiateError::Unsupported("non-address table offset"));
                        }
                    };
                    let end = start
                        .checked_add(items.len())
                        .ok_or(InstantiateError::Trap(Trap::OutOfBoundsTableAccess))?;
                    let table = &mut self.tables[cell];
                    if end > table.elements.len() {
                        return Err(InstantiateError::Trap(Trap::OutOfBoundsTableAccess));
                    }
                    table.elements[start..end].copy_from_slice(&items);
                    self.instances[self_id].element_segments.push(None);
                    #[cfg(feature = "compile")]
                    {
                        segment_applied = true;
                    }
                }
                ElementMode::Passive => {
                    self.instances[self_id].element_segments.push(Some(items));
                }
                ElementMode::Declarative => {
                    self.instances[self_id].element_segments.push(None);
                }
            }
        }

        // A cell this instantiation changed — a module's code wrote a table
        // beside an external host, or an element segment replaced entries of a
        // (possibly shared) cell — may have been relied on by an earlier
        // instance's compiled bodies; re-derive and demote.
        #[cfg(feature = "compile")]
        if !tainted_cells.is_empty() || segment_applied {
            self.recompute_host_reachability();
        }

        for segment in &module.data {
            if let DataMode::Active { memory, offset } = &segment.mode {
                let memory_index = *memory as usize;
                let cell = self.instances[self_id]
                    .memories
                    .get(memory_index)
                    .copied()
                    .ok_or(ExecFail::Trap(Trap::OutOfBoundsMemoryAccess))
                    .map_err(InstantiateError::from)?;
                let values = self.global_values(&self.instances[self_id].globals);
                let offset_value = eval_const(self, module, offset, &values, self_id)
                    .map_err(InstantiateError::from)?;
                // The active offset's width follows the memory's address type:
                // i32 for a memory32, i64 for a memory64.
                let start = match offset_value {
                    Value::I32(offset) => offset as u32 as usize,
                    Value::I64(offset) => offset as u64 as usize,
                    _ => {
                        return Err(InstantiateError::Unsupported("non-address data offset"));
                    }
                };
                let end = start
                    .checked_add(segment.bytes.len())
                    .ok_or(ExecFail::Trap(Trap::OutOfBoundsMemoryAccess))
                    .map_err(InstantiateError::from)?;
                let memory = &mut self.memories[cell];
                if end > memory.bytes.len() {
                    return Err(InstantiateError::Trap(Trap::OutOfBoundsMemoryAccess));
                }
                memory.bytes[start..end].copy_from_slice(&segment.bytes);
                self.instances[self_id].data_segments.push(None);
            } else {
                self.instances[self_id]
                    .data_segments
                    .push(Some(segment.bytes.clone()));
            }
        }

        // Begin the start function, if any, and hand its progress back: a
        // host call during start is resumable by an embedder that drives the
        // run, and a non-resumable caller rejects it in `instantiate`.
        let progress = match module.start {
            Some(start) => {
                let target = *self.instances[self_id]
                    .funcs
                    .get(start as usize)
                    .ok_or(ExecFail::Trap(Trap::UnknownFunction))
                    .map_err(InstantiateError::from)?;
                Some(
                    self.start_target(target, &[])
                        .map_err(InstantiateError::from)?,
                )
            }
            None => None,
        };
        Ok((self_id, progress))
    }

    /// The export `name` of `instance` as an importable value.
    pub fn export(&self, instance: usize, name: &str) -> Option<ExternVal> {
        let inst = self.instances.get(instance)?;
        let export = inst.module.exports.iter().find(|e| e.name == name)?;
        Some(match export.kind {
            ExportKind::Func => ExternVal::Func {
                instance,
                index: export.index as usize,
            },
            ExportKind::Global => ExternVal::Global(inst.globals[export.index as usize]),
            ExportKind::Memory => ExternVal::Memory(inst.memories[export.index as usize]),
            ExportKind::Table => ExternVal::Table(inst.tables[export.index as usize]),
            ExportKind::Tag => ExternVal::Tag(inst.tags[export.index as usize]),
        })
    }

    /// All exports of `instance`, for `register`-style name resolution.
    pub fn exports(&self, instance: usize) -> Vec<(String, ExternVal)> {
        self.instances
            .get(instance)
            .map(|inst| {
                inst.module
                    .exports
                    .iter()
                    .map(|export| {
                        let value = match export.kind {
                            ExportKind::Func => ExternVal::Func {
                                instance,
                                index: export.index as usize,
                            },
                            ExportKind::Global => {
                                ExternVal::Global(inst.globals[export.index as usize])
                            }
                            ExportKind::Memory => {
                                ExternVal::Memory(inst.memories[export.index as usize])
                            }
                            ExportKind::Table => {
                                ExternVal::Table(inst.tables[export.index as usize])
                            }
                            ExportKind::Tag => ExternVal::Tag(inst.tags[export.index as usize]),
                        };
                        (export.name.clone(), value)
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    /// The full-space function index of exported function `name`, if any.
    pub fn exported_func(&self, instance: usize, name: &str) -> Option<usize> {
        self.instances
            .get(instance)?
            .module
            .exports
            .iter()
            .find_map(|export| {
                (export.name == name && export.kind == ExportKind::Func)
                    .then_some(export.index as usize)
            })
    }

    /// The canonical identity of the function at full-space `index` of
    /// `instance`: imports alias the target they resolve to, so a function
    /// re-exported through later instances keeps its defining instance's key.
    pub fn func_key(&self, instance: usize, index: usize) -> Option<FuncKey> {
        let inst = self.instances.get(instance)?;
        let target = inst.funcs.get(index)?;
        Some(match target {
            FuncTarget::Host(id) => FuncKey::Host(*id),
            FuncTarget::Owned { instance, defined } => FuncKey::Owned {
                instance: *instance,
                defined: *defined,
            },
        })
    }

    /// The current value of exported global `name`, if any.
    pub fn export_global_value(&self, instance: usize, name: &str) -> Option<Value> {
        let inst = self.instances.get(instance)?;
        let export = inst
            .module
            .exports
            .iter()
            .find(|e| e.name == name && e.kind == ExportKind::Global)?;
        let cell = inst.globals[export.index as usize];
        self.globals.get(cell).copied()
    }

    /// The declared function type at `index` (full function index space) of
    /// `instance`, if any. Used by the runner to shape reference arguments
    /// (a `ref.host` payload argument is an internal `any` value, while a
    /// `ref.extern` payload is wrapped as an external).
    pub fn func_type(&self, instance: usize, index: usize) -> Option<FuncType> {
        self.func_type_ref(instance, index).cloned()
    }

    /// The declared function type at `index` by reference — the clone-free form
    /// of [`Store::func_type`], for callers that need only its shape. The type
    /// lives in the instance's own module, so it stays valid as long as `self`.
    pub fn func_type_ref(&self, instance: usize, index: usize) -> Option<&FuncType> {
        let inst = self.instances.get(instance)?;
        let func_imports = inst
            .module
            .imports
            .iter()
            .filter(|import| matches!(import.desc, ImportDesc::Func(_)))
            .count();
        let ti = if index < func_imports {
            inst.module
                .imports
                .iter()
                .filter_map(|import| match import.desc {
                    ImportDesc::Func(ty) => Some(ty),
                    _ => None,
                })
                .nth(index)
        } else {
            inst.module.functions.get(index - func_imports).copied()
        }?;
        inst.module.func_at(ti)
    }

    /// The parameter types of function `index` (full function index space) of
    /// `instance`.
    pub fn func_params(&self, instance: usize, index: usize) -> Option<Vec<ValType>> {
        self.func_type(instance, index).map(|ty| ty.params)
    }

    /// Invoke function `index` (full index space) of `instance` with `args`.
    /// Non-resumable: an external host function reached mid-run (possible only
    /// when a module imported a JS-API closure) fails as unsupported here —
    /// the JS-API uses [`Store::start`]/[`Store::resume`] instead.
    pub fn invoke(
        &mut self,
        instance: usize,
        index: usize,
        args: &[Value],
    ) -> Result<Vec<Value>, ExecFail> {
        let target = *self
            .instances
            .get(instance)
            .and_then(|i| i.funcs.get(index))
            .ok_or(ExecFail::Trap(Trap::UnknownFunction))?;
        self.run_target(target, args)
    }

    /// Start a resumable invocation of function `index` (full index space) of
    /// `instance` with `args`, running until the next external-host-call
    /// boundary or completion. A [`RunProgress::Host`] result parks the run
    /// inside the store; the caller runs the embedder host function with the
    /// store unborrowed and passes its results to [`Store::resume`]. Reentrant
    /// invocations simply nest: each suspension pushes, each resume pops.
    pub fn start(
        &mut self,
        instance: usize,
        index: usize,
        args: &[Value],
    ) -> Result<RunProgress, ExecFail> {
        let target = *self
            .instances
            .get(instance)
            .and_then(|i| i.funcs.get(index))
            .ok_or(ExecFail::Trap(Trap::UnknownFunction))?;
        self.start_target(target, args)
    }

    /// Resume the most recently suspended run with an external host function's
    /// results (or an error, which abandons that run and propagates).
    pub fn resume(&mut self, reply: Result<Vec<Value>, ExecFail>) -> Result<RunProgress, ExecFail> {
        let suspended = self
            .suspended
            .pop()
            .ok_or(ExecFail::Unsupported("resume without a suspended run"))?;
        let results = reply?;
        let mut engine = Engine {
            store: self,
            stack: suspended.stack,
            frames: suspended.frames,
            local_pool: Vec::new(),
            label_pool: Vec::new(),
        };
        engine.stack.extend(results);
        engine.run()
    }

    /// Discard the most recently suspended run (its external host function
    /// threw and the caller abandons the invocation it was part of). Returns
    /// whether there was a run to discard.
    pub fn abandon(&mut self) -> bool {
        self.suspended.pop().is_some()
    }

    /// Resume the most recently suspended run with an in-flight exception
    /// instead of host results: the exception unwinds inside wasm (a matching
    /// `try_table` catches it, or it escapes to this caller as
    /// [`ExecFail::Exception`]). Used when an imported JS function throws a
    /// `WebAssembly.Exception` whose tag the wasm frames can catch.
    pub fn resume_exception(&mut self, exn: usize) -> Result<RunProgress, ExecFail> {
        let suspended = self
            .suspended
            .pop()
            .ok_or(ExecFail::Unsupported("resume without a suspended run"))?;
        let mut engine = Engine {
            store: self,
            stack: suspended.stack,
            frames: suspended.frames,
            local_pool: Vec::new(),
            label_pool: Vec::new(),
        };
        // No wasm frames are left to catch (a top-level external-host call or
        // an outermost tail call): the exception escapes immediately.
        if engine.frames.is_empty() {
            return Err(ExecFail::Exception(exn));
        }
        match engine.unwind(exn)? {
            Some(results) => Ok(RunProgress::Finished(results)),
            None => engine.run(),
        }
    }

    fn run_target(&mut self, target: FuncTarget, args: &[Value]) -> Result<Vec<Value>, ExecFail> {
        match target {
            FuncTarget::Owned { instance, defined } => self.run_owned(instance, defined, args),
            FuncTarget::Host(id) => {
                if self.host_funcs[id].token.is_some() {
                    return Err(ExecFail::Unsupported(
                        "external host function needs a resumable run",
                    ));
                }
                let ty = self.host_funcs[id].ty.clone();
                if ty.params.len() != args.len() {
                    return Err(ExecFail::Unsupported("host function arity"));
                }
                if !ty.results.is_empty() {
                    return Err(ExecFail::Unsupported("host function results"));
                }
                Ok(Vec::new())
            }
        }
    }

    /// Start a resumable run against `target`. An external host target parks
    /// an empty run so [`Store::resume`] delivers its results directly as the
    /// invocation's, or — when a synchronous host-call driver is installed —
    /// runs the host function right here; a type-only host target finishes
    /// immediately.
    fn start_target(
        &mut self,
        target: FuncTarget,
        args: &[Value],
    ) -> Result<RunProgress, ExecFail> {
        match target {
            FuncTarget::Owned { instance, defined } => self.start_owned(instance, defined, args),
            FuncTarget::Host(id) => {
                let ty = self.host_funcs[id].ty.clone();
                if ty.params.len() != args.len() {
                    return Err(ExecFail::Unsupported("host function arity"));
                }
                match self.host_funcs[id].token {
                    Some(token) => {
                        // An installed synchronous host-call driver runs the
                        // imported closure here instead of parking the run.
                        if self.host_call.is_some() {
                            return Ok(RunProgress::Finished(self.host_call_sync(token, args)?));
                        }
                        self.suspended.push(Suspended {
                            stack: Vec::new(),
                            frames: Vec::new(),
                        });
                        Ok(RunProgress::Host(HostRequest {
                            token,
                            args: args.to_vec(),
                        }))
                    }
                    None => {
                        if !ty.results.is_empty() {
                            return Err(ExecFail::Unsupported("host function results"));
                        }
                        Ok(RunProgress::Finished(Vec::new()))
                    }
                }
            }
        }
    }

    /// Run a module-defined function by its index into `Module::bodies`.
    fn run_owned(
        &mut self,
        instance: usize,
        defined: usize,
        args: &[Value],
    ) -> Result<Vec<Value>, ExecFail> {
        match self.start_owned(instance, defined, args)? {
            RunProgress::Finished(results) => Ok(results),
            // A non-resumable caller reached an external host function (only
            // possible through an instance start function): discard the parked
            // run and report the limitation.
            RunProgress::Host(_) => {
                self.suspended.pop();
                Err(ExecFail::Unsupported(
                    "external host function in a non-resumable run",
                ))
            }
        }
    }

    /// Construct and run a root frame for `defined` of `instance`, parking at
    /// the next external-host boundary instead of failing.
    fn start_owned(
        &mut self,
        instance: usize,
        defined: usize,
        args: &[Value],
    ) -> Result<RunProgress, ExecFail> {
        let (signature, declared) = {
            let module = &self.instances[instance].module;
            let body = module
                .bodies
                .get(defined)
                .ok_or(ExecFail::Trap(Trap::UnknownFunction))?;
            let type_index = module
                .functions
                .get(defined)
                .copied()
                .ok_or(ExecFail::Trap(Trap::UnknownFunction))?;
            let signature = module.func_at_cloned(type_index);
            let signature = signature.ok_or(ExecFail::Trap(Trap::UnknownFunction))?;
            (signature, body.locals.clone())
        };
        // The caller converts arguments by the declared parameter list; an
        // internal caller that does not would let extra arguments shift every
        // declared local (and too few underflow the frame).
        if args.len() != signature.params.len() {
            return Err(ExecFail::Unsupported("function arity"));
        }
        // Cut 11: a compiled leaf entry runs synchronously (no host boundary
        // in the current subset), so it is a `Finished` run like an
        // interpreter run that never suspends. A body not yet compiled
        // compiles here on first reach (item 14); `set_compile(false)` forces
        // the interpreter for equivalence testing.
        #[cfg(feature = "compile")]
        let compiled = self.ensure_compiled(instance, defined);
        #[cfg(feature = "compile")]
        if let Some(func_ptr) = compiled {
            // SAFETY: the instance (and its compiled entries) is stable for
            // this whole method — nothing below pushes to `instances`. The
            // reference is only used to reach the native entry and the
            // function's global metadata while we mutate global/memory cells.
            let func = unsafe { &*func_ptr };
            // Per-memory descriptors (data pointer, byte length) for the
            // module's whole memory index space, caller-owned for the leaf
            // call. A compiled `memory.grow` reallocates a cell's backing
            // `Vec` through the runtime helper, which refreshes the
            // descriptor entry in place; `desc` pointers stay valid because
            // this array is never resized mid-call.
            let memory_cells = self.instances[instance].memories.clone();
            let mut descriptors: Vec<u64> = Vec::with_capacity(2 * memory_cells.len());
            for cell in memory_cells {
                match self.memories.get(cell) {
                    Some(memory) => {
                        descriptors.push(memory.bytes.as_ptr() as u64);
                        descriptors.push(memory.bytes.len() as u64);
                    }
                    None => {
                        descriptors.push(0);
                        descriptors.push(0);
                    }
                }
            }
            let mems = (descriptors.as_ptr(), descriptors.len() as u64);
            // The used globals' current bits ride a caller-owned buffer: the
            // compiled body reads and mutates slots in place, so its writes
            // are visible to the store even when it traps.
            let used = func.used_globals().to_vec();
            let cells = used
                .iter()
                .map(|index| self.instances[instance].globals[*index as usize])
                .collect::<Vec<_>>();
            let mut globals = Vec::with_capacity(cells.len());
            seed_globals_into(self, &cells, &mut globals);
            // Runtime pointers the compiled body can call back into: the
            // store address and instance index for the `memory.grow` and call
            // helpers, the helpers' code addresses, and a caller-owned
            // scratch region for call argument/result slots (entry params
            // 7-11).
            // The body's direct-call table rides the scratch metadata slot.
            let entries_ptr = self.instances[instance].entries.as_ptr() as u64;
            let termination_ptr = self.termination_flag_ptr();
            let mut scratch = vec![0u64; crate::compile::SCRATCH_WORDS];
            scratch[crate::compile::ENTRIES_SLOT] = entries_ptr;
            scratch[crate::compile::TERMINATION_SLOT] = termination_ptr;
            let runtime = crate::compile::CompiledRuntime {
                store: self as *mut Store as u64,
                instance: instance as u64,
                grow: memory_grow_helper as *const () as usize as u64,
                call: wasm_call_helper as *const () as usize as u64,
                scratch: scratch.as_ptr() as u64,
            };
            let result =
                crate::compile::run_compiled(func, &signature, mems, &mut globals, args, runtime);
            flush_globals(self, &cells, &globals);
            return Ok(RunProgress::Finished(result?));
        }
        let mut locals = args.to_vec();
        for ty in &declared {
            locals.push(default_value(*ty)?);
        }
        let results = signature.results.len();
        let mut engine = Engine {
            store: self,
            stack: Vec::new(),
            local_pool: Vec::new(),
            label_pool: Vec::new(),
            frames: vec![Frame {
                instance,
                pc: 0,
                locals,
                base: 0,
                results,
                body_index: defined,
                labels: vec![Label {
                    arity: results,
                    height: 0,
                    is_loop: false,
                    open: 0,
                }],
            }],
        };
        engine.run()
    }

    /// Whether a resolved function target satisfies a declared module type
    /// index: an owned function's type must be rec-group equivalent across the
    /// two module type spaces; a host function's signature must equal the
    /// declared one (host signatures carry no module-defined types).
    fn func_type_matches(&self, module: &Module, type_index: u32, target: FuncTarget) -> bool {
        match target {
            FuncTarget::Host(id) => {
                let declared = module.func_at_cloned(type_index).unwrap_or(FuncType {
                    params: Vec::new(),
                    results: Vec::new(),
                });
                self.host_funcs[id].ty == declared
            }
            FuncTarget::Owned { instance, defined } => {
                let Some(owner) = self.instances.get(instance) else {
                    return false;
                };
                let Some(&owner_type) = owner.module.functions.get(defined) else {
                    return false;
                };
                crate::module::type_indices_equivalent(
                    &module.types,
                    &module.rec_groups,
                    type_index,
                    &owner.module.types,
                    &owner.module.rec_groups,
                    owner_type,
                )
            }
        }
    }

    fn global_values(&self, cells: &[usize]) -> Vec<Value> {
        cells.iter().map(|&cell| self.globals[cell]).collect()
    }

    /// A memory cell's type for import matching: the declared maximum but the
    /// *current* size as the minimum (a grown memory can satisfy a larger
    /// import minimum).
    fn memory_type_of(&self, cell: usize) -> MemType {
        let declared = self.memory_types[cell];
        MemType {
            limits: Limits {
                min: self.memories[cell].pages(),
                max: declared.limits.max,
                shared: declared.limits.shared,
            },
            memory64: declared.memory64,
        }
    }

    /// A table cell's type for import matching (current size as the minimum).
    fn table_type_of(&self, cell: usize) -> TableType {
        let declared = self.table_types[cell];
        TableType {
            element: declared.element,
            limits: Limits {
                min: self.tables[cell].elements.len() as u64,
                max: declared.limits.max,
                shared: declared.limits.shared,
            },
            table64: declared.table64,
        }
    }

    // ---- cell accessors for the JS-API wrapper objects (Cut 10 wave 3b) ----
    //
    // The runtime's `WebAssembly.Memory`/`Table`/`Global` wrappers hold these
    // store cell ids and read/write the shared cells through this surface so
    // imports alias the exporter's state.

    /// A global cell's declared type.
    pub fn global_type(&self, cell: usize) -> Option<GlobalType> {
        self.global_types.get(cell).copied()
    }

    /// A memory cell's declared type.
    pub fn memory_type(&self, cell: usize) -> Option<MemType> {
        self.memory_types.get(cell).copied()
    }

    /// A table cell's declared type.
    pub fn table_type(&self, cell: usize) -> Option<TableType> {
        self.table_types.get(cell).copied()
    }

    /// A global cell's current value.
    pub fn global_value(&self, cell: usize) -> Option<Value> {
        self.globals.get(cell).copied()
    }

    /// Overwrite a global cell. The caller is responsible for checking
    /// mutability and value-type compatibility first.
    pub fn set_global(&mut self, cell: usize, value: Value) -> bool {
        match self.globals.get_mut(cell) {
            Some(slot) => {
                *slot = value;
                true
            }
            None => false,
        }
    }

    /// A tag cell's declared payload type.
    pub fn tag_type(&self, cell: usize) -> Option<FuncType> {
        self.tags.get(cell).map(|tag| tag.ty.clone())
    }

    /// Allocate a thrown exception instance carrying `tag`'s payload `args`;
    /// returns the exception id an escaping run reports. Used both by the
    /// interpreter's `throw` and by the JS-API when a JS-thrown
    /// `WebAssembly.Exception` enters wasm.
    pub fn new_exception(&mut self, tag: usize, args: Vec<Value>) -> usize {
        self.exceptions.push(ExceptionInst { tag, args });
        self.exceptions.len() - 1
    }

    /// The tag cell an exception instance was thrown with.
    pub fn exception_tag(&self, id: usize) -> Option<usize> {
        self.exceptions.get(id).map(|exception| exception.tag)
    }

    /// The payload of an exception instance.
    pub fn exception_args(&self, id: usize) -> Option<Vec<Value>> {
        self.exceptions
            .get(id)
            .map(|exception| exception.args.clone())
    }

    /// A memory cell's current size in pages.
    pub fn memory_size(&self, cell: usize) -> Option<u64> {
        self.memories.get(cell).map(Memory::pages)
    }

    /// Grow a memory cell by `delta` pages, enforcing the cell's declared
    /// maximum (and the memory32 2^16-page cap); the old size in pages on
    /// success.
    pub fn grow_memory(&mut self, cell: usize, delta: u64) -> Option<u64> {
        let memory64 = self.memory_types.get(cell)?.memory64;
        self.memories.get_mut(cell)?.grow(delta, memory64)
    }

    /// A memory cell's current bytes (the whole linear memory).
    pub fn memory_bytes(&self, cell: usize) -> Option<&[u8]> {
        self.memories.get(cell).map(|memory| &*memory.bytes)
    }

    /// A memory cell's current bytes, mutably: an embedder that owns a
    /// standalone memory cell writes guest memory through this.
    pub fn memory_bytes_mut(&mut self, cell: usize) -> Option<&mut [u8]> {
        self.memories.get_mut(cell).map(|memory| &mut *memory.bytes)
    }

    /// A memory cell's byte block, so the JS-API can present `buffer` as a view
    /// over the engine's own storage rather than a copy of it.
    pub fn memory_block(&self, cell: usize) -> Option<SharedBuffer> {
        self.memories.get(cell).map(|memory| memory.block().clone())
    }

    /// A table cell's current length.
    pub fn table_size(&self, cell: usize) -> Option<u64> {
        self.tables
            .get(cell)
            .map(|table| table.elements.len() as u64)
    }

    /// Read one table slot (an out-of-bounds index is a table-access trap).
    pub fn table_get(&self, cell: usize, index: u64) -> Option<Result<RefValue, Trap>> {
        let table = self.tables.get(cell)?;
        Some(match table.elements.get(index as usize) {
            Some(value) => Ok(*value),
            None => Err(Trap::OutOfBoundsTableAccess),
        })
    }

    /// Write one table slot (an out-of-bounds index is a table-access trap).
    pub fn table_set(
        &mut self,
        cell: usize,
        index: u64,
        value: RefValue,
    ) -> Option<Result<(), Trap>> {
        let table = self.tables.get_mut(cell)?;
        Some(match table.elements.get_mut(index as usize) {
            Some(slot) => {
                *slot = value;
                Ok(())
            }
            None => Err(Trap::OutOfBoundsTableAccess),
        })
    }

    /// Grow a table cell by `delta` slots, filling with `init`; the old
    /// length on success (a 32-bit table caps at 2^32-1 slots).
    pub fn grow_table(&mut self, cell: usize, delta: u64, init: RefValue) -> Option<u64> {
        let table64 = self.table_types.get(cell)?.table64;
        self.tables.get_mut(cell)?.grow(delta, init, table64)
    }
}

/// One invocation parked at an external-host-call boundary: the operand and
/// frame stacks exactly as the engine left them ([`Store::resume`] pops the
/// entry, pushes the host results, and continues).
struct Suspended {
    stack: Vec<Value>,
    frames: Vec<Frame>,
}

/// A function frame on the machine's call stack.
struct Frame {
    /// The instance whose module (code) and cells this frame executes in.
    instance: usize,
    pc: usize,
    locals: Vec<Value>,
    /// Operand-stack height when this frame's body started (arguments
    /// popped; results are produced above this line).
    base: usize,
    /// Number of result values this function produces.
    results: usize,
    /// Defined-function index into `Module::bodies` of the frame's instance.
    body_index: usize,
    /// Control labels of the current function (the function label is the
    /// bottom-most entry).
    labels: Vec<Label>,
}

#[derive(Clone, Copy)]
struct Label {
    /// Values a branch to this label carries (results for block/if/func,
    /// parameters for loop).
    arity: usize,
    /// Operand-stack height below this construct's inputs.
    height: usize,
    /// Whether branching to this label restarts the body (loop) or exits it.
    is_loop: bool,
    /// Instruction index of the opening `block`/`loop`/`if`.
    open: usize,
}

struct Engine<'a> {
    store: &'a mut Store,
    stack: Vec<Value>,
    frames: Vec<Frame>,
    /// Reusable `locals` buffers from popped frames (avoids one `Vec`
    /// allocation per call).
    local_pool: Vec<Vec<Value>>,
    /// Reusable `labels` buffers from popped frames.
    label_pool: Vec<Vec<Label>>,
}

/// What the next engine iteration must do.
enum Ctl {
    /// Advance the top frame's pc by one.
    Next,
    /// The instruction already set the pc / pushed or popped a frame.
    Settled,
    /// The whole invocation finished.
    Finished(Vec<Value>),
    /// An external host function was called: the run must park and let the
    /// resumable driver supply its results (`token`, `args`).
    Host { token: u64, args: Vec<Value> },
}

/// Where an in-flight exception's unwind stopped.
enum CatchResult {
    /// No clause in the scanned frame matched; pop the frame and keep going.
    Miss,
    /// A clause matched and branched; execution continues (pc already set).
    Caught,
    /// A clause targeted the outermost frame's function label.
    Finished(Vec<Value>),
}

/// Per-body maps: the matching `End` for each opening structured
/// instruction, and the `Else` (if any) for each `if`.
struct BodyMap {
    end: Vec<usize>,
    else_: Vec<Option<usize>>,
}

fn precompute(body: &[Instr]) -> BodyMap {
    let mut end = vec![usize::MAX; body.len()];
    let mut else_ = vec![None; body.len()];
    let mut opens: Vec<usize> = Vec::new();
    for (pc, instr) in body.iter().enumerate() {
        match instr {
            Instr::Block(_) | Instr::Loop(_) | Instr::If(_) | Instr::TryTable { .. } => {
                opens.push(pc)
            }
            Instr::Else => {
                if let Some(&open) = opens.last() {
                    else_[open] = Some(pc);
                }
            }
            Instr::End => {
                if let Some(open) = opens.pop() {
                    end[open] = pc;
                }
            }
            _ => {}
        }
    }
    BodyMap { end, else_ }
}

impl<'a> Engine<'a> {
    fn body(&self, frame_index: usize) -> &[Instr] {
        &self.store.instances[self.frames[frame_index].instance]
            .module
            .bodies[self.frames[frame_index].body_index]
            .body
    }

    fn pop(&mut self) -> Result<Value, ExecFail> {
        self.stack.pop().ok_or(ExecFail::Trap(Trap::Unreachable))
    }

    fn pop_i32(&mut self) -> Result<i32, ExecFail> {
        match self.pop()? {
            Value::I32(v) => Ok(v),
            _ => Err(ExecFail::Trap(Trap::Unreachable)),
        }
    }

    fn pop_i64(&mut self) -> Result<i64, ExecFail> {
        match self.pop()? {
            Value::I64(v) => Ok(v),
            _ => Err(ExecFail::Trap(Trap::Unreachable)),
        }
    }

    /// The store cell a memory instruction's `memidx` resolves to.
    fn mem_cell(&self, instance: usize, memory: u32) -> Result<usize, ExecFail> {
        self.store.instances[instance]
            .memories
            .get(memory as usize)
            .copied()
            .ok_or(ExecFail::Unsupported("no memory"))
    }

    /// Whether the memory at `memidx` is a memory64 (its address operand and
    /// `memory.size/grow` values are i64).
    fn memory_is64(&self, instance: usize, memory: u32) -> Result<bool, ExecFail> {
        let cell = self.mem_cell(instance, memory)?;
        Ok(self.store.memory_types[cell].memory64)
    }

    /// Pop a memory instruction's address operand, sized by the referenced
    /// memory's index type (i32 for a memory32, i64 for a memory64), widened
    /// to the unsigned u64 used for effective-address arithmetic, and resolve
    /// the memory cell in the same pass (the access reads the cell's backing
    /// bytes next).
    fn pop_mem_addr_cell(
        &mut self,
        instance: usize,
        memory: u32,
    ) -> Result<(u64, usize), ExecFail> {
        let cell = self.mem_cell(instance, memory)?;
        let addr = if self.store.memory_types[cell].memory64 {
            self.pop_i64()? as u64
        } else {
            self.pop_i32()? as u32 as u64
        };
        Ok((addr, cell))
    }

    /// Pop a memory instruction's address operand only (the bulk-memory ops,
    /// which address two memories or need the cell separately).
    fn pop_mem_addr(&mut self, instance: usize, memory: u32) -> Result<u64, ExecFail> {
        Ok(self.pop_mem_addr_cell(instance, memory)?.0)
    }

    /// The in-bounds byte offset for a memory access at `addr` with static
    /// `offset` and `size`, or a trap. Collapses the two `checked_add`s
    /// (offset, then size) into one runtime add on the address: `offset + size`
    /// is a static constant, so only `addr + offset + size` and the length
    /// compare remain.
    fn mem_start(&self, cell: usize, addr: u64, offset: u64, size: u64) -> Result<usize, ExecFail> {
        let span = offset
            .checked_add(size)
            .ok_or(ExecFail::Trap(Trap::OutOfBoundsMemoryAccess))?;
        let end = addr
            .checked_add(span)
            .ok_or(ExecFail::Trap(Trap::OutOfBoundsMemoryAccess))?;
        if end > self.store.memories[cell].bytes.len() as u64 {
            return Err(ExecFail::Trap(Trap::OutOfBoundsMemoryAccess));
        }
        Ok((end - size) as usize)
    }

    /// The table cell the top frame addresses at `table_index`.
    fn table_cell(&self, frame_index: usize, table_index: usize) -> Result<usize, ExecFail> {
        let instance = self.frames[frame_index].instance;
        self.store.instances[instance]
            .tables
            .get(table_index)
            .copied()
            .ok_or(ExecFail::Trap(Trap::OutOfBoundsTableAccess))
    }

    /// Whether the table at `table_index` is a table64 (its address operands
    /// and `table.size/grow` values are i64).
    fn table_is64(&self, frame_index: usize, table_index: usize) -> Result<bool, ExecFail> {
        let cell = self.table_cell(frame_index, table_index)?;
        Ok(self.store.table_types[cell].table64)
    }

    /// Pop a table instruction's address operand, sized by the referenced
    /// table's index type (i32 for a 32-bit table, i64 for a table64),
    /// widened to the unsigned u64 used for bounds checks.
    fn pop_table_addr(&mut self, frame_index: usize, table_index: usize) -> Result<u64, ExecFail> {
        if self.table_is64(frame_index, table_index)? {
            Ok(self.pop_i64()? as u64)
        } else {
            Ok(self.pop_i32()? as u32 as u64)
        }
    }

    /// Run until the outermost frame returns (or an external host function is
    /// reached, parking the run so the resumable driver can supply its
    /// results). A `throw`/`throw_ref` inside any frame becomes an in-flight
    /// exception that unwinds to the nearest matching `try_table` catch
    /// clause (across call frames); only an exception no handler matches
    /// reaches the caller of `run`.
    fn run(&mut self) -> Result<RunProgress, ExecFail> {
        loop {
            // A parked run with no frames left (a top-level external-host
            // invocation, or an outermost tail call to one) is done: the
            // operand stack holds the results.
            if self.frames.is_empty() {
                return Ok(RunProgress::Finished(self.stack.split_off(0)));
            }
            let ctl = match self.step() {
                Ok(ctl) => ctl,
                Err(ExecFail::Exception(exn)) => match self.unwind(exn)? {
                    Some(results) => return Ok(RunProgress::Finished(results)),
                    None => continue,
                },
                Err(error) => return Err(error),
            };
            match ctl {
                Ctl::Next => {
                    let top = self.frames.len() - 1;
                    self.frames[top].pc += 1;
                }
                Ctl::Settled => {}
                Ctl::Finished(results) => return Ok(RunProgress::Finished(results)),
                Ctl::Host { token, args } => {
                    // With a synchronous host-call driver installed the call
                    // runs right here (the driver may re-enter the engine, so
                    // no borrow of the store outlives this frame's locals,
                    // which are just the operand stack and the frames); the
                    // run only parks when no driver is installed.
                    if self.store.host_call.is_some() {
                        match self.store.host_call_sync(token, &args) {
                            Ok(results) => {
                                self.stack.extend(results);
                                continue;
                            }
                            Err(ExecFail::Exception(exn)) => match self.unwind(exn)? {
                                Some(results) => return Ok(RunProgress::Finished(results)),
                                None => continue,
                            },
                            Err(error) => return Err(error),
                        }
                    }
                    self.store.suspended.push(Suspended {
                        stack: std::mem::take(&mut self.stack),
                        frames: std::mem::take(&mut self.frames),
                    });
                    return Ok(RunProgress::Host(HostRequest { token, args }));
                }
            }
        }
    }

    /// Deliver an in-flight exception (a cell in `store.exceptions`) to the
    /// nearest matching catch clause, popping call frames that cannot handle
    /// it. Returns `Some(results)` when a catch targeted the outermost
    /// frame's function label (the invocation returns those results),
    /// `None` when execution continues after a caught branch, and the
    /// original error when the exception escapes to the host.
    fn unwind(&mut self, exn: usize) -> Result<Option<Vec<Value>>, ExecFail> {
        let (tag, args) = {
            let exception = &self.store.exceptions[exn];
            (exception.tag, exception.args.clone())
        };
        loop {
            match self.catch_in_top_frame(tag, &args, exn)? {
                CatchResult::Miss => {}
                CatchResult::Caught => return Ok(None),
                CatchResult::Finished(results) => return Ok(Some(results)),
            }
            if self.frames.len() == 1 {
                return Err(ExecFail::Exception(exn));
            }
            // The top frame had no handler: abandon it (and its operand-stack
            // contribution) and continue searching in its caller.
            let frame = self.frames.pop().unwrap();
            let base = frame.base;
            self.recycle_frame(frame);
            self.stack.truncate(base);
        }
    }

    /// Scan the top frame's active `try_table` scopes (labels still on the
    /// stack) for the first catch clause matching `tag`, innermost scope
    /// first, and branch to its target label with the clause's payload when
    /// one matches.
    fn catch_in_top_frame(
        &mut self,
        tag: usize,
        args: &[Value],
        exn: usize,
    ) -> Result<CatchResult, ExecFail> {
        let frame_index = self.frames.len() - 1;
        let count = self.frames[frame_index].labels.len();
        // Resolve the clause and its payload under an immutable borrow, then
        // branch (which needs `&mut self`): scanning a scope must not clone its
        // `TryTable` nor build a per-clause cell table.
        let mut hit: Option<(usize, u32, Vec<Value>)> = None;
        for pos in (0..count).rev() {
            let open = self.frames[frame_index].labels[pos].open;
            let instance = self.frames[frame_index].instance;
            let Some(Instr::TryTable { catches, .. }) = self.body(frame_index).get(open) else {
                continue;
            };
            for clause in catches {
                // The clause tags are indices into this frame's tag space; the
                // thrown exception carries the tag's store cell, so resolve each
                // clause against the same instance before comparing.
                let matched = match clause {
                    Catch::Tag {
                        tag: clause_tag,
                        label,
                    } => {
                        let cell = self.store.instances[instance]
                            .tags
                            .get(*clause_tag as usize)
                            .copied();
                        (cell == Some(tag)).then(|| (*label, args.to_vec()))
                    }
                    Catch::TagRef {
                        tag: clause_tag,
                        label,
                    } => {
                        let cell = self.store.instances[instance]
                            .tags
                            .get(*clause_tag as usize)
                            .copied();
                        (cell == Some(tag)).then(|| {
                            let mut payload = args.to_vec();
                            payload.push(Value::Ref(RefValue::Exn(exn)));
                            (*label, payload)
                        })
                    }
                    Catch::All { label } => Some((*label, Vec::new())),
                    Catch::AllRef { label } => Some((*label, vec![Value::Ref(RefValue::Exn(exn))])),
                };
                if let Some((label, payload)) = matched {
                    hit = Some((pos, label, payload));
                    break;
                }
            }
            if hit.is_some() {
                break;
            }
        }
        match hit {
            Some((pos, label, payload)) => self.catch_branch(pos, label, payload),
            None => Ok(CatchResult::Miss),
        }
    }

    /// Perform the branch a matched catch clause requests: drop the try's
    /// inner labels plus the try label itself, then deliver `payload` to the
    /// clause's target label (relative to the labels that enclosed the
    /// `try_table`), exactly like a `br` to that label.
    fn catch_branch(
        &mut self,
        pos: usize,
        label: u32,
        payload: Vec<Value>,
    ) -> Result<CatchResult, ExecFail> {
        let frame_index = self.frames.len() - 1;
        self.frames[frame_index].labels.truncate(pos);
        let target_pos = pos
            .checked_sub(1 + label as usize)
            .ok_or(ExecFail::Trap(Trap::UnknownFunction))?;
        let target = self.frames[frame_index].labels[target_pos];
        self.stack.truncate(target.height);
        self.stack.extend(payload);
        if target_pos == 0 {
            // The clause targeted the function label: the payload is this
            // frame's results, so return from it.
            self.frames.pop();
            if self.frames.is_empty() {
                let results = self.stack.split_off(0);
                return Ok(CatchResult::Finished(results));
            }
            return Ok(CatchResult::Caught);
        }
        let map = self.map_for(frame_index);
        if target.is_loop {
            self.frames[frame_index].labels.truncate(target_pos + 1);
            self.frames[frame_index].pc = target.open + 1;
        } else {
            self.frames[frame_index].labels.truncate(target_pos);
            self.frames[frame_index].pc = map.end[target.open] + 1;
        }
        Ok(CatchResult::Caught)
    }

    /// Execute one instruction of the top frame.
    fn step(&mut self) -> Result<Ctl, ExecFail> {
        let frame_index = self.frames.len() - 1;
        let body = self.body(frame_index);
        if self.frames[frame_index].pc >= body.len() {
            return self.finish();
        }
        let pc = self.frames[frame_index].pc;
        let instr = body[pc].clone();
        match instr {
            Instr::Unreachable => Err(ExecFail::Trap(Trap::Unreachable)),
            Instr::Nop => Ok(Ctl::Next),
            // Legacy exception handling is rewritten into `try_table` form by
            // the decoder; a marker in a body here would be a translator gap.
            Instr::LegacyTry(_)
            | Instr::LegacyCatch(_)
            | Instr::LegacyCatchAll
            | Instr::LegacyDelegate(_)
            | Instr::LegacyRethrow(_) => Err(ExecFail::Unsupported("legacy exception instruction")),
            Instr::Block(_) | Instr::Loop(_) | Instr::If(_) | Instr::TryTable { .. } => {
                self.enter_structured(pc, instr)?;
                Ok(Ctl::Settled)
            }
            Instr::Else => {
                self.exit_if()?;
                Ok(Ctl::Settled)
            }
            Instr::End => {
                self.frames[frame_index].labels.pop();
                Ok(Ctl::Next)
            }
            Instr::Br(label) => {
                if self.branch_to(label as usize)? {
                    return self.finish();
                }
                Ok(Ctl::Settled)
            }
            Instr::BrIf(label) => {
                if self.pop_i32()? != 0 {
                    if self.branch_to(label as usize)? {
                        return self.finish();
                    }
                    Ok(Ctl::Settled)
                } else {
                    Ok(Ctl::Next)
                }
            }
            Instr::BrTable { targets, default } => {
                let index = self.pop_i32()?;
                let target = if index >= 0 && (index as usize) < targets.len() {
                    targets[index as usize]
                } else {
                    default
                };
                if self.branch_to(target as usize)? {
                    return self.finish();
                }
                Ok(Ctl::Settled)
            }
            Instr::Return => self.finish(),
            Instr::Call(index) => self.do_call(index as usize),
            Instr::ReturnCall(index) => self.do_tail_call(index as usize),
            Instr::CallIndirect {
                type_index,
                table_index,
            } => self.call_indirect(type_index as usize, table_index as usize),
            Instr::ReturnCallIndirect {
                type_index,
                table_index,
            } => self.return_call_indirect(type_index as usize, table_index as usize),
            Instr::CallRef(type_index) => self.call_ref(type_index as usize),
            Instr::ReturnCallRef(type_index) => self.return_call_ref(type_index as usize),
            Instr::Drop => {
                self.pop()?;
                Ok(Ctl::Next)
            }
            Instr::Select | Instr::SelectTyped(_) => {
                let cond = self.pop_i32()?;
                let b = self.pop()?;
                let a = self.pop()?;
                self.stack.push(if cond != 0 { a } else { b });
                Ok(Ctl::Next)
            }
            Instr::LocalGet(index) => {
                let value = self.frames[frame_index].locals[index as usize];
                self.stack.push(value);
                Ok(Ctl::Next)
            }
            Instr::LocalSet(index) => {
                let value = self.pop()?;
                self.frames[frame_index].locals[index as usize] = value;
                Ok(Ctl::Next)
            }
            Instr::LocalTee(index) => {
                let value = self.pop()?;
                self.frames[frame_index].locals[index as usize] = value;
                self.stack.push(value);
                Ok(Ctl::Next)
            }
            Instr::GlobalGet(index) => {
                let instance = self.frames[frame_index].instance;
                let cell = self.store.instances[instance].globals[index as usize];
                let value = self.store.globals[cell];
                self.stack.push(value);
                Ok(Ctl::Next)
            }
            Instr::GlobalSet(index) => {
                let value = self.pop()?;
                let instance = self.frames[frame_index].instance;
                let cell = self.store.instances[instance].globals[index as usize];
                self.store.globals[cell] = value;
                Ok(Ctl::Next)
            }
            Instr::TableGet(table) => {
                let frame_index = self.frames.len() - 1;
                let index = self.pop_table_addr(frame_index, table as usize)?;
                let cell = self.table_cell(frame_index, table as usize)?;
                let elements = &self.store.tables[cell].elements;
                if index >= elements.len() as u64 {
                    return Err(ExecFail::Trap(Trap::OutOfBoundsTableAccess));
                }
                let value = Value::Ref(elements[index as usize]);
                self.stack.push(value);
                Ok(Ctl::Next)
            }
            Instr::TableSet(table) => {
                let value = self.pop()?;
                let frame_index = self.frames.len() - 1;
                let index = self.pop_table_addr(frame_index, table as usize)?;
                let cell = self.table_cell(frame_index, table as usize)?;
                let elements = &mut self.store.tables[cell].elements;
                if index >= elements.len() as u64 {
                    return Err(ExecFail::Trap(Trap::OutOfBoundsTableAccess));
                }
                let Value::Ref(reference) = value else {
                    return Err(ExecFail::Unsupported("non-reference table value"));
                };
                elements[index as usize] = reference;
                Ok(Ctl::Next)
            }
            Instr::I32Const(v) => {
                self.stack.push(Value::I32(v));
                Ok(Ctl::Next)
            }
            Instr::I64Const(v) => {
                self.stack.push(Value::I64(v));
                Ok(Ctl::Next)
            }
            Instr::F32Const(bits) => {
                self.stack.push(Value::F32(bits));
                Ok(Ctl::Next)
            }
            Instr::F64Const(bits) => {
                self.stack.push(Value::F64(bits));
                Ok(Ctl::Next)
            }
            Instr::Num(op) => {
                // A stack array rather than a Vec: this is the interpreter's
                // hottest allocation site (every numeric instruction) and the
                // arity is at most 2.
                let value = if num_inputs(op) == 1 {
                    let a = self.pop()?;
                    exec_num(op, &[a])?
                } else {
                    let b = self.pop()?;
                    let a = self.pop()?;
                    exec_num(op, &[a, b])?
                };
                self.stack.push(value);
                Ok(Ctl::Next)
            }
            // ---- v128 (Cut 7) ----
            Instr::V128Const(bits) => {
                self.stack.push(Value::v128(bits));
                Ok(Ctl::Next)
            }
            Instr::VecLoad {
                memory, op, offset, ..
            } => {
                let instance = self.frames[frame_index].instance;
                let (addr, cell) = self.pop_mem_addr_cell(instance, memory)?;
                let size = op.bytes() as u64;
                let start = self.mem_start(cell, addr, offset, size)?;
                let bytes = &self.store.memories[cell].bytes[start..start + size as usize];
                let value = load_vec(op, bytes).ok_or(ExecFail::Unsupported("simd load form"))?;
                self.stack.push(Value::v128(value));
                Ok(Ctl::Next)
            }
            Instr::VecStore { memory, offset, .. } => {
                let value = self.pop()?;
                let instance = self.frames[frame_index].instance;
                let (addr, cell) = self.pop_mem_addr_cell(instance, memory)?;
                let Value::V128(bits) = value else {
                    return Err(ExecFail::Unsupported("non-v128 store"));
                };
                let start = self.mem_start(cell, addr, offset, 16)?;
                self.store.memories[cell].bytes[start..start + 16]
                    .copy_from_slice(&v128_to_u128(bits).to_le_bytes());
                Ok(Ctl::Next)
            }
            Instr::VecLaneLoad {
                memory,
                size,
                offset,
                lane,
                ..
            } => {
                let vector = self.pop_v128()?;
                let instance = self.frames[frame_index].instance;
                let (addr, cell) = self.pop_mem_addr_cell(instance, memory)?;
                let size = size as u64;
                let start = self.mem_start(cell, addr, offset, size)?;
                let mut bits = 0u64;
                for (i, &byte) in self.store.memories[cell].bytes[start..start + size as usize]
                    .iter()
                    .enumerate()
                {
                    bits |= u64::from(byte) << (8 * i);
                }
                let out = crate::simd::set_lane(vector, lane as usize, size as usize, bits);
                self.stack.push(Value::v128(out));
                Ok(Ctl::Next)
            }
            Instr::VecLaneStore {
                memory,
                size,
                offset,
                lane,
                ..
            } => {
                let vector = self.pop_v128()?;
                let instance = self.frames[frame_index].instance;
                let (addr, cell) = self.pop_mem_addr_cell(instance, memory)?;
                let size = size as u64;
                let start = self.mem_start(cell, addr, offset, size)?;
                let bits = crate::simd::lane_bits(vector, lane as usize, size as usize);
                for (i, byte) in self.store.memories[cell].bytes[start..start + size as usize]
                    .iter_mut()
                    .enumerate()
                {
                    *byte = (bits >> (8 * i)) as u8;
                }
                Ok(Ctl::Next)
            }
            Instr::VecShuffle(lanes) => {
                let b = self.pop_v128()?;
                let a = self.pop_v128()?;
                let mut out = 0u128;
                for (i, &lane) in lanes.iter().enumerate() {
                    let source = if lane < 16 { a } else { b };
                    let index = (lane & 15) as usize;
                    let byte = crate::simd::lane_bits(source, index, 1);
                    out = crate::simd::set_lane(out, i, 1, byte);
                }
                self.stack.push(Value::v128(out));
                Ok(Ctl::Next)
            }
            Instr::Vec(sub) => self.simd_exec(sub, None),
            Instr::VecLane { op, lane } => self.simd_exec(op, Some(lane)),
            Instr::Load {
                memory, op, offset, ..
            } => {
                let instance = self.frames[frame_index].instance;
                let (addr, cell) = self.pop_mem_addr_cell(instance, memory)?;
                let size = load_size(op);
                let start = self.mem_start(cell, addr, offset, size as u64)?;
                let value = read_mem(op, &self.store.memories[cell].bytes[start..start + size]);
                self.stack.push(value);
                Ok(Ctl::Next)
            }
            Instr::Store {
                memory, op, offset, ..
            } => {
                let value = self.pop()?;
                let instance = self.frames[frame_index].instance;
                let (addr, cell) = self.pop_mem_addr_cell(instance, memory)?;
                let size = store_size(op);
                let start = self.mem_start(cell, addr, offset, size as u64)?;
                write_mem(
                    op,
                    value,
                    &mut self.store.memories[cell].bytes[start..start + size],
                );
                Ok(Ctl::Next)
            }
            Instr::MemorySize(memory) => {
                let instance = self.frames[frame_index].instance;
                let cell = self.mem_cell(instance, memory)?;
                let pages = self.store.memories[cell].pages();
                if self.store.memory_types[cell].memory64 {
                    self.stack.push(Value::I64(pages as i64));
                } else {
                    self.stack.push(Value::I32(pages as i32));
                }
                Ok(Ctl::Next)
            }
            Instr::MemoryGrow(memory) => {
                let instance = self.frames[frame_index].instance;
                let cell = self.mem_cell(instance, memory)?;
                let memory64 = self.store.memory_types[cell].memory64;
                let delta = if memory64 {
                    self.pop_i64()? as u64
                } else {
                    self.pop_i32()? as u32 as u64
                };
                let old = self.store.memories[cell].grow(delta, memory64);
                match old {
                    Some(old) if memory64 => self.stack.push(Value::I64(old as i64)),
                    Some(old) => self.stack.push(Value::I32(old as i32)),
                    None if memory64 => self.stack.push(Value::I64(-1)),
                    None => self.stack.push(Value::I32(-1)),
                }
                Ok(Ctl::Next)
            }
            Instr::MemoryInit { data_index, memory } => {
                self.memory_init(data_index as usize, frame_index, memory)
            }
            Instr::DataDrop(data_index) => {
                let instance = self.frames[frame_index].instance;
                self.store.instances[instance].data_segments[data_index as usize] = None;
                Ok(Ctl::Next)
            }
            Instr::MemoryCopy { dst, src } => self.memory_copy(frame_index, dst, src),
            Instr::MemoryFill(memory) => self.memory_fill(frame_index, memory),
            Instr::RefNull(_) => {
                self.stack.push(Value::Ref(RefValue::Null));
                Ok(Ctl::Next)
            }
            Instr::RefIsNull => {
                let value = self.pop()?;
                let is_null = matches!(value, Value::Ref(RefValue::Null));
                self.stack.push(Value::I32(i32::from(is_null)));
                Ok(Ctl::Next)
            }
            Instr::RefFunc(index) => {
                let instance = self.frames[frame_index].instance;
                let value = Value::Ref(RefValue::Func(FuncAddr {
                    instance,
                    index: index as usize,
                }));
                self.stack.push(value);
                Ok(Ctl::Next)
            }
            Instr::RefEq => {
                let b = self.pop()?;
                let a = self.pop()?;
                let equal = match (a, b) {
                    (Value::Ref(x), Value::Ref(y)) => x == y,
                    _ => return Err(ExecFail::Unsupported("ref.eq on non-reference")),
                };
                self.stack.push(Value::I32(i32::from(equal)));
                Ok(Ctl::Next)
            }
            Instr::RefAsNonNull => {
                let value = self.pop()?;
                match value {
                    Value::Ref(RefValue::Null) => Err(ExecFail::Trap(Trap::NullReference)),
                    reference => {
                        self.stack.push(reference);
                        Ok(Ctl::Next)
                    }
                }
            }
            Instr::BrOnNull(label) => {
                let value = self.pop()?;
                if matches!(value, Value::Ref(RefValue::Null)) {
                    if self.branch_to(label as usize)? {
                        return self.finish();
                    }
                    Ok(Ctl::Settled)
                } else {
                    self.stack.push(value);
                    Ok(Ctl::Next)
                }
            }
            Instr::BrOnNonNull(label) => {
                let value = self.pop()?;
                if !matches!(value, Value::Ref(RefValue::Null)) {
                    self.stack.push(value);
                    if self.branch_to(label as usize)? {
                        return self.finish();
                    }
                    Ok(Ctl::Settled)
                } else {
                    // The null is consumed: the branch is not taken and the
                    // value does not continue on the fall-through path.
                    Ok(Ctl::Next)
                }
            }
            Instr::Throw(index) => {
                // Pop the tag's arguments and raise an in-flight exception.
                let frame_index = self.frames.len() - 1;
                let instance = self.frames[frame_index].instance;
                let cell = self.store.instances[instance]
                    .tags
                    .get(index as usize)
                    .copied()
                    .ok_or(ExecFail::Trap(Trap::UnknownFunction))?;
                let param_count = self.store.tags[cell].ty.params.len();
                let args = self.take_top(param_count);
                let exn = self.store.exceptions.len();
                self.store
                    .exceptions
                    .push(ExceptionInst { tag: cell, args });
                Err(ExecFail::Exception(exn))
            }
            Instr::ThrowRef => {
                let value = self.pop()?;
                match value {
                    Value::Ref(RefValue::Null) => Err(ExecFail::Trap(Trap::NullExceptionReference)),
                    Value::Ref(RefValue::Exn(exn)) => Err(ExecFail::Exception(exn)),
                    _ => Err(ExecFail::Unsupported("throw_ref on non-exception ref")),
                }
            }
            Instr::TableInit {
                element_index,
                table,
            } => self.table_init(element_index as usize, table as usize),
            Instr::ElemDrop(element_index) => {
                let instance = self.frames[frame_index].instance;
                self.store.instances[instance].element_segments[element_index as usize] = None;
                Ok(Ctl::Next)
            }
            Instr::TableCopy { dst, src } => self.table_copy(dst as usize, src as usize),
            Instr::TableGrow(table) => self.table_grow(table as usize),
            Instr::TableSize(table) => self.table_size(table as usize),
            Instr::TableFill(table) => self.table_fill(table as usize),
            // ---- GC aggregates (Cut 9 wave 3) ----
            Instr::StructNew(ty) => {
                let instance = self.frames[frame_index].instance;
                let storage = self.frame_struct_storage(instance, ty)?;
                let mut cells = Vec::with_capacity(storage.len());
                for st in storage.iter().rev() {
                    let value = self.pop()?;
                    cells.push(wrap_cell(*st, value)?);
                }
                cells.reverse();
                let id = alloc_struct(self.store, instance, ty, cells);
                self.stack.push(Value::Ref(RefValue::Struct(id)));
                Ok(Ctl::Next)
            }
            Instr::StructNewDefault(ty) => {
                let instance = self.frames[frame_index].instance;
                let storage = self.frame_struct_storage(instance, ty)?;
                let mut cells = Vec::with_capacity(storage.len());
                for st in storage {
                    cells.push(default_storage(st)?);
                }
                let id = alloc_struct(self.store, instance, ty, cells);
                self.stack.push(Value::Ref(RefValue::Struct(id)));
                Ok(Ctl::Next)
            }
            Instr::StructGet { field, .. } => self.struct_field_read(field as usize, GcRead::Plain),
            Instr::StructGetS { field, .. } => {
                self.struct_field_read(field as usize, GcRead::Signed)
            }
            Instr::StructGetU { field, .. } => {
                self.struct_field_read(field as usize, GcRead::Unsigned)
            }
            Instr::StructSet { field, .. } => {
                let value = self.pop()?;
                let reference = self.pop()?;
                let Value::Ref(reference) = reference else {
                    return Err(ExecFail::Unsupported("non-reference struct operand"));
                };
                let RefValue::Struct(id) = reference else {
                    return Err(if reference == RefValue::Null {
                        ExecFail::Trap(Trap::NullStructReference)
                    } else {
                        ExecFail::Unsupported("non-struct struct.set operand")
                    });
                };
                let storage = gc_struct_storage(self.store, id)?;
                let st = *storage
                    .get(field as usize)
                    .ok_or(ExecFail::Unsupported("struct field out of range"))?;
                let cell = wrap_cell(st, value)?;
                match &mut self.store.objects[id].data {
                    GcData::Struct(cells) => {
                        cells[field as usize] = cell;
                    }
                    _ => return Err(ExecFail::Unsupported("struct.set of non-struct")),
                }
                Ok(Ctl::Next)
            }
            Instr::ArrayNew(ty) => {
                let instance = self.frames[frame_index].instance;
                let len = self.pop_i32()?;
                let value = self.pop()?;
                let st = self.frame_array_storage(instance, ty)?;
                let cell = wrap_cell(st, value)?;
                let id = alloc_array_filled(self.store, instance, ty, len, cell)?;
                self.stack.push(Value::Ref(RefValue::Array(id)));
                Ok(Ctl::Next)
            }
            Instr::ArrayNewDefault(ty) => {
                let instance = self.frames[frame_index].instance;
                let len = self.pop_i32()?;
                let st = self.frame_array_storage(instance, ty)?;
                let cell = default_storage(st)?;
                let id = alloc_array_filled(self.store, instance, ty, len, cell)?;
                self.stack.push(Value::Ref(RefValue::Array(id)));
                Ok(Ctl::Next)
            }
            Instr::ArrayNewFixed { ty, n } => {
                let instance = self.frames[frame_index].instance;
                let st = self.frame_array_storage(instance, ty)?;
                let mut cells = Vec::with_capacity(n as usize);
                for _ in 0..n {
                    let value = self.pop()?;
                    cells.push(wrap_cell(st, value)?);
                }
                cells.reverse();
                let id = alloc_array(self.store, instance, ty, cells);
                self.stack.push(Value::Ref(RefValue::Array(id)));
                Ok(Ctl::Next)
            }
            Instr::ArrayNewData { ty, data } => {
                let instance = self.frames[frame_index].instance;
                let st = self.frame_array_storage(instance, ty)?;
                let n = self.pop_i32()? as u32 as u64;
                let src = self.pop_i32()? as u32 as u64;
                let width = u64::from(
                    storage_width(st).ok_or(ExecFail::Unsupported("array.new_data of refs"))?
                        as u32,
                );
                let instance2 = self.frames[frame_index].instance;
                // A dropped data segment behaves as empty (spec: `data.drop`
                // empties the segment, so zero-length uses still succeed).
                let bytes = self.store.instances[instance2].data_segments[data as usize]
                    .as_deref()
                    .unwrap_or(&[]);
                let total = n
                    .checked_mul(width)
                    .ok_or(ExecFail::Trap(Trap::OutOfBoundsMemoryAccess))?;
                let end = src
                    .checked_add(total)
                    .ok_or(ExecFail::Trap(Trap::OutOfBoundsMemoryAccess))?;
                if end > bytes.len() as u64 {
                    return Err(ExecFail::Trap(Trap::OutOfBoundsMemoryAccess));
                }
                // An in-bounds but oversized request still traps instead of
                // aborting on allocation (the `alloc_array_filled` rule).
                let mut cells = Vec::new();
                if cells.try_reserve_exact(n as usize).is_err() {
                    return Err(ExecFail::Trap(Trap::OutOfBoundsMemoryAccess));
                }
                for i in 0..n {
                    let at = (src + i * width) as usize;
                    cells.push(
                        data_element(st, bytes, at)
                            .ok_or(ExecFail::Unsupported("array.new_data element read"))?,
                    );
                }
                let id = alloc_array(self.store, instance, ty, cells);
                self.stack.push(Value::Ref(RefValue::Array(id)));
                Ok(Ctl::Next)
            }
            Instr::ArrayNewElem { ty, elem } => {
                let instance = self.frames[frame_index].instance;
                let n = self.pop_i32()? as u32 as u64;
                let src = self.pop_i32()? as u32 as u64;
                // A dropped element segment behaves as empty.
                let items = self.store.instances[instance].element_segments[elem as usize]
                    .as_deref()
                    .unwrap_or(&[]);
                let end = src
                    .checked_add(n)
                    .ok_or(ExecFail::Trap(Trap::OutOfBoundsTableAccess))?;
                if end > items.len() as u64 {
                    return Err(ExecFail::Trap(Trap::OutOfBoundsTableAccess));
                }
                let mut cells = Vec::new();
                if cells.try_reserve_exact(n as usize).is_err() {
                    return Err(ExecFail::Trap(Trap::OutOfBoundsTableAccess));
                }
                for i in 0..n {
                    cells.push(Value::Ref(items[(src + i) as usize]));
                }
                let id = alloc_array(self.store, instance, ty, cells);
                self.stack.push(Value::Ref(RefValue::Array(id)));
                Ok(Ctl::Next)
            }
            Instr::ArrayGet(ty) => self.array_read(ty, GcRead::Plain),
            Instr::ArrayGetS(ty) => self.array_read(ty, GcRead::Signed),
            Instr::ArrayGetU(ty) => self.array_read(ty, GcRead::Unsigned),
            Instr::ArraySet(_ty) => {
                let value = self.pop()?;
                let index = self.pop_i32()?;
                let reference = self.pop()?;
                let Value::Ref(reference) = reference else {
                    return Err(ExecFail::Unsupported("non-reference array operand"));
                };
                let RefValue::Array(id) = reference else {
                    return Err(if reference == RefValue::Null {
                        ExecFail::Trap(Trap::NullArrayReference)
                    } else {
                        ExecFail::Unsupported("non-array array.set operand")
                    });
                };
                if (index as u32 as usize) >= gc_array_len(self.store, id)? {
                    return Err(ExecFail::Trap(Trap::OutOfBoundsArrayAccess));
                }
                let st = gc_array_storage(self.store, id)?;
                let cell = wrap_cell(st, value)?;
                match &mut self.store.objects[id].data {
                    GcData::Array(cells) => cells[index as u32 as usize] = cell,
                    _ => return Err(ExecFail::Unsupported("array.set of non-array")),
                }
                Ok(Ctl::Next)
            }
            Instr::ArrayLen => {
                let reference = self.pop()?;
                let Value::Ref(reference) = reference else {
                    return Err(ExecFail::Unsupported("non-reference array operand"));
                };
                let RefValue::Array(id) = reference else {
                    return Err(if reference == RefValue::Null {
                        ExecFail::Trap(Trap::NullArrayReference)
                    } else {
                        ExecFail::Unsupported("array.len of non-array")
                    });
                };
                let len = match &self.store.objects[id].data {
                    GcData::Array(cells) => cells.len(),
                    _ => return Err(ExecFail::Unsupported("array.len of non-array")),
                };
                self.stack.push(Value::I32(len as i32));
                Ok(Ctl::Next)
            }
            Instr::ArrayFill(_ty) => {
                let n = self.pop_i32()? as u32 as usize;
                let value = self.pop()?;
                let start = self.pop_i32()? as u32 as usize;
                let reference = self.pop()?;
                let Value::Ref(reference) = reference else {
                    return Err(ExecFail::Unsupported("non-reference array operand"));
                };
                let RefValue::Array(id) = reference else {
                    return Err(if reference == RefValue::Null {
                        ExecFail::Trap(Trap::NullArrayReference)
                    } else {
                        ExecFail::Unsupported("array.fill of non-array")
                    });
                };
                let st = gc_array_storage(self.store, id)?;
                let cell = wrap_cell(st, value)?;
                let cells = match &mut self.store.objects[id].data {
                    GcData::Array(cells) => cells,
                    _ => return Err(ExecFail::Unsupported("array.fill of non-array")),
                };
                let Some(end) = start.checked_add(n) else {
                    return Err(ExecFail::Trap(Trap::OutOfBoundsArrayAccess));
                };
                if end > cells.len() {
                    return Err(ExecFail::Trap(Trap::OutOfBoundsArrayAccess));
                }
                cells[start..end].fill(cell);
                Ok(Ctl::Next)
            }
            Instr::ArrayCopy { .. } => self.array_copy(),
            Instr::ArrayInitData { data, .. } => self.array_init_data(data as usize),
            Instr::ArrayInitElem { elem, .. } => self.array_init_elem(elem as usize),
            Instr::RefTest { nullable, heap } => {
                let reference = self.pop()?;
                let Value::Ref(reference) = reference else {
                    return Err(ExecFail::Unsupported("ref.test of non-reference"));
                };
                let matches = self.ref_matches(reference, nullable, heap)?;
                self.stack.push(Value::I32(i32::from(matches)));
                Ok(Ctl::Next)
            }
            Instr::RefCast { nullable, heap } => {
                let value = self.pop()?;
                let Value::Ref(reference) = value else {
                    return Err(ExecFail::Unsupported("ref.cast of non-reference"));
                };
                if self.ref_matches(reference, nullable, heap)? {
                    self.stack.push(Value::Ref(reference));
                    Ok(Ctl::Next)
                } else {
                    // The spec reports every failed cast (including casting a
                    // null to a non-nullable target) as `cast failure`.
                    Err(ExecFail::Trap(Trap::CastFailure))
                }
            }
            Instr::BrOnCast { label, to, .. } => {
                let value = self.pop()?;
                let Value::Ref(reference) = value else {
                    return Err(ExecFail::Unsupported("br_on_cast of non-reference"));
                };
                let matches = self.ref_matches(reference, to.nullable, to.heap)?;
                self.stack.push(Value::Ref(reference));
                if matches {
                    if self.branch_to(label as usize)? {
                        return self.finish();
                    }
                    Ok(Ctl::Settled)
                } else {
                    Ok(Ctl::Next)
                }
            }
            Instr::BrOnCastFail { label, to, .. } => {
                let value = self.pop()?;
                let Value::Ref(reference) = value else {
                    return Err(ExecFail::Unsupported("br_on_cast_fail of non-reference"));
                };
                let matches = self.ref_matches(reference, to.nullable, to.heap)?;
                self.stack.push(Value::Ref(reference));
                if matches {
                    Ok(Ctl::Next)
                } else if self.branch_to(label as usize)? {
                    self.finish()
                } else {
                    Ok(Ctl::Settled)
                }
            }
            Instr::AnyConvertExtern => {
                let value = self.pop()?;
                let Value::Ref(reference) = value else {
                    return Err(ExecFail::Unsupported("any.convert_extern of non-reference"));
                };
                self.stack.push(Value::Ref(reference.unwrap_extern()));
                Ok(Ctl::Next)
            }
            Instr::ExternConvertAny => {
                let value = self.pop()?;
                let Value::Ref(reference) = value else {
                    return Err(ExecFail::Unsupported("extern.convert_any of non-reference"));
                };
                let wrapped = match reference {
                    RefValue::Null => RefValue::Null,
                    other => match ExternInner::wrap(other) {
                        Some(inner) => RefValue::Extern(inner),
                        None => {
                            return Err(ExecFail::Unsupported(
                                "extern.convert_any of unboxable reference",
                            ));
                        }
                    },
                };
                self.stack.push(Value::Ref(wrapped));
                Ok(Ctl::Next)
            }
            Instr::RefI31 => {
                let value = self.pop_i32()?;
                self.stack.push(Value::Ref(RefValue::i31(value)));
                Ok(Ctl::Next)
            }
            Instr::I31GetS => self.i31_read(true),
            Instr::I31GetU => self.i31_read(false),
        }
    }

    // ---- GC execution helpers ----

    /// The struct field storage types declared at type index `ty` of the
    /// given instance's module (cloned so no borrow outlives the call).
    fn frame_struct_storage(&self, instance: usize, ty: u32) -> Result<Vec<StorageType>, ExecFail> {
        let module = &self.store.instances[instance].module;
        match struct_field_types(module, ty) {
            Some(fields) => Ok(fields.iter().map(|field| field.ty).collect()),
            None => Err(ExecFail::Unsupported("unknown struct type")),
        }
    }

    /// The array element storage declared at type index `ty` of the given
    /// instance's module.
    fn frame_array_storage(&self, instance: usize, ty: u32) -> Result<StorageType, ExecFail> {
        let module = &self.store.instances[instance].module;
        match array_element_type(module, ty) {
            Some(field) => Ok(field.ty),
            None => Err(ExecFail::Unsupported("unknown array type")),
        }
    }

    fn pop_struct_ref(&mut self) -> Result<usize, ExecFail> {
        let value = self.pop()?;
        let Value::Ref(reference) = value else {
            return Err(ExecFail::Unsupported("non-reference struct operand"));
        };
        match reference {
            RefValue::Struct(id) => Ok(id),
            RefValue::Null => Err(ExecFail::Trap(Trap::NullStructReference)),
            _ => Err(ExecFail::Unsupported("struct operand is not a struct")),
        }
    }

    fn pop_array_ref(&mut self) -> Result<usize, ExecFail> {
        let value = self.pop()?;
        let Value::Ref(reference) = value else {
            return Err(ExecFail::Unsupported("non-reference array operand"));
        };
        match reference {
            RefValue::Array(id) => Ok(id),
            RefValue::Null => Err(ExecFail::Trap(Trap::NullArrayReference)),
            _ => Err(ExecFail::Unsupported("array operand is not an array")),
        }
    }

    /// `struct.get[_s|_u]` on the popped object.
    fn struct_field_read(&mut self, field: usize, mode: GcRead) -> Result<Ctl, ExecFail> {
        let id = self.pop_struct_ref()?;
        let storage = gc_struct_storage(self.store, id)?;
        let st = *storage
            .get(field)
            .ok_or(ExecFail::Unsupported("struct field out of range"))?;
        let cell = match &self.store.objects[id].data {
            GcData::Struct(cells) => *cells
                .get(field)
                .ok_or(ExecFail::Unsupported("struct field out of range"))?,
            _ => return Err(ExecFail::Unsupported("struct.get of non-struct")),
        };
        let out = match mode {
            GcRead::Plain => cell,
            GcRead::Signed => extend_cell(st, cell, true)?,
            GcRead::Unsigned => extend_cell(st, cell, false)?,
        };
        self.stack.push(out);
        Ok(Ctl::Next)
    }

    /// `array.get[_s|_u]`: pop the index, then the array; bounds-checked.
    fn array_read(&mut self, _ty: u32, mode: GcRead) -> Result<Ctl, ExecFail> {
        let index = self.pop_i32()? as u32 as usize;
        let id = self.pop_array_ref()?;
        let st = gc_array_storage(self.store, id)?;
        let cell = match &self.store.objects[id].data {
            GcData::Array(cells) => cells
                .get(index)
                .copied()
                .ok_or(ExecFail::Trap(Trap::OutOfBoundsArrayAccess))?,
            _ => return Err(ExecFail::Unsupported("array.get of non-array")),
        };
        let out = match mode {
            GcRead::Plain => cell,
            GcRead::Signed => extend_cell(st, cell, true)?,
            GcRead::Unsigned => extend_cell(st, cell, false)?,
        };
        self.stack.push(out);
        Ok(Ctl::Next)
    }

    fn i31_read(&mut self, signed: bool) -> Result<Ctl, ExecFail> {
        let reference = self.pop()?;
        let Value::Ref(reference) = reference else {
            return Err(ExecFail::Unsupported("non-reference i31 operand"));
        };
        match reference {
            RefValue::Null => Err(ExecFail::Trap(Trap::NullI31Reference)),
            RefValue::I31(value) => {
                // `get_s` sign-extends bit 30; `get_u` zero-extends it.
                let out = if signed { (value << 1) >> 1 } else { value };
                self.stack.push(Value::I32(out));
                Ok(Ctl::Next)
            }
            _ => Err(ExecFail::Unsupported("i31.get of non-i31")),
        }
    }

    fn array_copy(&mut self) -> Result<Ctl, ExecFail> {
        // Bottom-to-top operands: dst array, dst offset, src array, src
        // offset, length.
        let n = self.pop_i32()? as u32 as usize;
        let src_offset = self.pop_i32()? as u32 as usize;
        let src = self.pop_array_ref()?;
        let dst_offset = self.pop_i32()? as u32 as usize;
        let dst = self.pop_array_ref()?;
        let src_len = gc_array_len(self.store, src)?;
        let dst_len = gc_array_len(self.store, dst)?;
        let Some(src_end) = src_offset.checked_add(n) else {
            return Err(ExecFail::Trap(Trap::OutOfBoundsArrayAccess));
        };
        let Some(dst_end) = dst_offset.checked_add(n) else {
            return Err(ExecFail::Trap(Trap::OutOfBoundsArrayAccess));
        };
        if src_end > src_len || dst_end > dst_len {
            return Err(ExecFail::Trap(Trap::OutOfBoundsArrayAccess));
        }
        // Copy through a temporary so overlapping source/destination ranges
        // behave like memmove.
        let values = match &self.store.objects[src].data {
            GcData::Array(cells) => cells[src_offset..src_end].to_vec(),
            _ => return Err(ExecFail::Unsupported("array.copy of non-array")),
        };
        match &mut self.store.objects[dst].data {
            GcData::Array(cells) => cells[dst_offset..dst_end].copy_from_slice(&values),
            _ => return Err(ExecFail::Unsupported("array.copy of non-array")),
        }
        Ok(Ctl::Next)
    }

    fn array_init_data(&mut self, data: usize) -> Result<Ctl, ExecFail> {
        // Bottom-to-top operands: array, dst offset, data offset, length.
        let n = self.pop_i32()? as u32 as u64;
        let src = self.pop_i32()? as u32 as u64;
        let dst_offset = self.pop_i32()? as u32 as usize;
        let array = self.pop_array_ref()?;
        let frame_index = self.frames.len() - 1;
        let instance = self.frames[frame_index].instance;
        let st = gc_array_storage(self.store, array)?;
        let width = u64::from(
            storage_width(st).ok_or(ExecFail::Unsupported("array.init_data of refs"))? as u32,
        );
        let len = gc_array_len(self.store, array)?;
        let dst_end = dst_offset
            .checked_add(n as usize)
            .ok_or(ExecFail::Trap(Trap::OutOfBoundsArrayAccess))?;
        if dst_end > len {
            return Err(ExecFail::Trap(Trap::OutOfBoundsArrayAccess));
        }
        // A dropped data segment behaves as empty (zero-length uses succeed).
        let bytes = self.store.instances[instance].data_segments[data]
            .as_deref()
            .unwrap_or(&[]);
        let total = n
            .checked_mul(width)
            .ok_or(ExecFail::Trap(Trap::OutOfBoundsMemoryAccess))?;
        let data_end = src
            .checked_add(total)
            .ok_or(ExecFail::Trap(Trap::OutOfBoundsMemoryAccess))?;
        if data_end > bytes.len() as u64 {
            return Err(ExecFail::Trap(Trap::OutOfBoundsMemoryAccess));
        }
        let cells = match &mut self.store.objects[array].data {
            GcData::Array(cells) => cells,
            _ => return Err(ExecFail::Unsupported("array.init_data of non-array")),
        };
        for i in 0..n {
            let at = (src + i * width) as usize;
            let value = data_element(st, bytes, at)
                .ok_or(ExecFail::Unsupported("array.init_data element read"))?;
            cells[dst_offset + i as usize] = wrap_cell(st, value)?;
        }
        Ok(Ctl::Next)
    }

    fn array_init_elem(&mut self, elem: usize) -> Result<Ctl, ExecFail> {
        // Bottom-to-top operands: array, dst offset, elem offset, length.
        let n = self.pop_i32()? as u32 as u64;
        let src = self.pop_i32()? as u32 as u64;
        let dst_offset = self.pop_i32()? as u32 as usize;
        let array = self.pop_array_ref()?;
        let frame_index = self.frames.len() - 1;
        let instance = self.frames[frame_index].instance;
        let len = gc_array_len(self.store, array)?;
        let dst_end = dst_offset
            .checked_add(n as usize)
            .ok_or(ExecFail::Trap(Trap::OutOfBoundsArrayAccess))?;
        if dst_end > len {
            return Err(ExecFail::Trap(Trap::OutOfBoundsArrayAccess));
        }
        // A dropped element segment behaves as empty.
        let items = self.store.instances[instance].element_segments[elem]
            .as_deref()
            .unwrap_or(&[]);
        let src_end = src
            .checked_add(n)
            .ok_or(ExecFail::Trap(Trap::OutOfBoundsTableAccess))?;
        if src_end > items.len() as u64 {
            return Err(ExecFail::Trap(Trap::OutOfBoundsTableAccess));
        }
        let cells = match &mut self.store.objects[array].data {
            GcData::Array(cells) => cells,
            _ => return Err(ExecFail::Unsupported("array.init_elem of non-array")),
        };
        for i in 0..n {
            cells[dst_offset + i as usize] = Value::Ref(items[(src + i) as usize]);
        }
        Ok(Ctl::Next)
    }

    /// Whether a runtime reference matches the target reftype (`nullable`,
    /// `heap`) whose heap index is in the top frame's module type space.
    fn ref_matches(
        &self,
        reference: RefValue,
        nullable: bool,
        heap: HeapType,
    ) -> Result<bool, ExecFail> {
        if reference == RefValue::Null {
            return Ok(nullable);
        }
        let frame_index = self.frames.len() - 1;
        let frame_instance = self.frames[frame_index].instance;
        let concrete = match reference {
            RefValue::Func(addr) => match self.func_type_index(addr) {
                Some(ty) => Some((addr.instance, ty)),
                None => return Ok(runtime_abs_matches(HeapType::Func, heap)),
            },
            RefValue::Struct(id) => Some((self.store.objects[id].owner, self.store.objects[id].ty)),
            RefValue::Array(id) => Some((self.store.objects[id].owner, self.store.objects[id].ty)),
            RefValue::Host(_) => return Ok(runtime_abs_matches(HeapType::Any, heap)),
            RefValue::I31(_) => return Ok(runtime_abs_matches(HeapType::I31, heap)),
            RefValue::Extern(_) => return Ok(runtime_abs_matches(HeapType::Extern, heap)),
            RefValue::Exn(_) => return Ok(runtime_abs_matches(HeapType::Exn, heap)),
            RefValue::Null => unreachable!(),
        };
        let Some((owner, ty)) = concrete else {
            return Ok(false);
        };
        let module = &self.store.instances[owner].module;
        let composite = module
            .types
            .get(ty as usize)
            .ok_or(ExecFail::Trap(Trap::UnknownFunction))?
            .composite
            .clone();
        let matches = match heap {
            HeapType::Type(target) => {
                let owner_module = &self.store.instances[owner].module;
                let frame_module = &self.store.instances[frame_instance].module;
                if owner == frame_instance {
                    owner_module.type_is_subtype(ty, target)
                } else {
                    // A cross-module cast: the object's concrete type must be
                    // equivalent to the target, or reach it through the owner's
                    // declared supertype chain (each edge compared by
                    // equivalence against the frame module's target).
                    let mut current = ty;
                    loop {
                        if crate::module::type_indices_equivalent(
                            &frame_module.types,
                            &frame_module.rec_groups,
                            target,
                            &owner_module.types,
                            &owner_module.rec_groups,
                            current,
                        ) {
                            break true;
                        }
                        let Some(parent) = owner_module
                            .types
                            .get(current as usize)
                            .and_then(|sub| sub.supertypes.first())
                            .copied()
                        else {
                            break false;
                        };
                        current = parent;
                    }
                }
            }
            abstract_target => {
                let kind = match &composite {
                    CompositeType::Func(_) => HeapType::Func,
                    CompositeType::Struct(_) => HeapType::Struct,
                    CompositeType::Array(_) => HeapType::Array,
                };
                runtime_abs_matches(kind, abstract_target)
            }
        };
        Ok(matches)
    }

    /// Whether a resolved function target satisfies a declared module type
    /// index of the top frame's module (see [`Store::func_type_matches`]).
    fn func_type_matches(&self, module: &Module, type_index: u32, target: FuncTarget) -> bool {
        self.store.func_type_matches(module, type_index, target)
    }

    /// The type index of a function reference's declared type, within the
    /// module instance that owns the reference. Function references cannot be
    /// resolved to a declared type only when they are bound to a host
    /// function from outside the module's type space (treated as abstract
    /// `func` by the caller).
    fn func_type_index(&self, addr: FuncAddr) -> Option<u32> {
        let instance = self.store.instances.get(addr.instance)?;
        let func_imports = instance
            .module
            .imports
            .iter()
            .filter(|import| matches!(import.desc, ImportDesc::Func(_)))
            .count();
        if addr.index < func_imports {
            instance
                .module
                .imports
                .iter()
                .filter_map(|import| match import.desc {
                    ImportDesc::Func(ty) => Some(ty),
                    _ => None,
                })
                .nth(addr.index)
        } else {
            instance
                .module
                .functions
                .get(addr.index - func_imports)
                .copied()
        }
    }

    // ---- bulk memory ----

    fn memory_init(
        &mut self,
        data_index: usize,
        frame_index: usize,
        memory: u32,
    ) -> Result<Ctl, ExecFail> {
        // Operands (bottom to top): dst address, data offset, length; the
        // data offset and length are i32 in both address models.
        let len = self.pop_i32()? as u32 as usize;
        let src = self.pop_i32()? as u32 as usize;
        let instance = self.frames[frame_index].instance;
        let cell = self.mem_cell(instance, memory)?;
        let dst = self.pop_mem_addr(instance, memory)? as usize;
        let Some(segment) = self.store.instances[instance].data_segments.get(data_index) else {
            return Err(ExecFail::Trap(Trap::OutOfBoundsMemoryAccess));
        };
        let source = segment.as_deref().unwrap_or(&[]);
        let ok = dst
            .checked_add(len)
            .is_some_and(|end| end <= self.store.memories[cell].bytes.len())
            && src.checked_add(len).is_some_and(|end| end <= source.len());
        if !ok {
            return Err(ExecFail::Trap(Trap::OutOfBoundsMemoryAccess));
        }
        let bytes = &mut self.store.memories[cell].bytes;
        bytes[dst..dst + len].copy_from_slice(&source[src..src + len]);
        Ok(Ctl::Next)
    }

    fn memory_copy(
        &mut self,
        frame_index: usize,
        dst_memory: u32,
        src_memory: u32,
    ) -> Result<Ctl, ExecFail> {
        let instance = self.frames[frame_index].instance;
        // The length is the smaller of the two memories' address types.
        let len =
            if self.memory_is64(instance, dst_memory)? && self.memory_is64(instance, src_memory)? {
                self.pop_i64()? as u64
            } else {
                u64::from(self.pop_i32()? as u32)
            };
        let src = self.pop_mem_addr(instance, src_memory)?;
        let dst = self.pop_mem_addr(instance, dst_memory)?;
        let dst_cell = self.mem_cell(instance, dst_memory)?;
        let src_cell = self.mem_cell(instance, src_memory)?;
        let dst_size = self.store.memories[dst_cell].bytes.len() as u64;
        let src_size = self.store.memories[src_cell].bytes.len() as u64;
        if dst.checked_add(len).is_none_or(|end| end > dst_size)
            || src.checked_add(len).is_none_or(|end| end > src_size)
        {
            return Err(ExecFail::Trap(Trap::OutOfBoundsMemoryAccess));
        }
        let dst = dst as usize;
        let src = src as usize;
        let len = len as usize;
        if dst_cell == src_cell {
            // Copy as if through a temporary, so overlapping regions behave
            // like a memmove (Vec::copy_within does exactly that).
            let bytes = &mut self.store.memories[dst_cell].bytes;
            bytes.copy_within(src..src + len, dst);
        } else {
            let source = self.store.memories[src_cell].bytes[src..src + len].to_vec();
            self.store.memories[dst_cell].bytes[dst..dst + len].copy_from_slice(&source);
        }
        Ok(Ctl::Next)
    }

    fn memory_fill(&mut self, frame_index: usize, memory: u32) -> Result<Ctl, ExecFail> {
        let instance = self.frames[frame_index].instance;
        let cell = self.mem_cell(instance, memory)?;
        // Operands (bottom to top): dst address, byte value, length; all of
        // the address type except the value, which is i32.
        let len = self.pop_mem_addr(instance, memory)? as usize;
        let value = self.pop_i32()? as u8;
        let dst = self.pop_mem_addr(instance, memory)? as usize;
        let bytes = &mut self.store.memories[cell].bytes;
        if dst.checked_add(len).is_none_or(|end| end > bytes.len()) {
            return Err(ExecFail::Trap(Trap::OutOfBoundsMemoryAccess));
        }
        bytes[dst..dst + len].fill(value);
        Ok(Ctl::Next)
    }

    // ---- table instructions ----

    fn table_init(&mut self, element_index: usize, table: usize) -> Result<Ctl, ExecFail> {
        let frame_index = self.frames.len() - 1;
        // Operands (bottom to top): dst index, elem offset, length; the elem
        // offset and length are i32 in both table address models.
        let len = self.pop_i32()? as u32 as u64;
        let src = self.pop_i32()? as u32 as u64;
        let dst = self.pop_table_addr(frame_index, table)?;
        let instance = self.frames[frame_index].instance;
        let cell = self.table_cell(frame_index, table)?;
        let Some(segment) = self.store.instances[instance]
            .element_segments
            .get(element_index)
        else {
            return Err(ExecFail::Trap(Trap::OutOfBoundsTableAccess));
        };
        let source = segment.as_deref().unwrap_or(&[]);
        let size = self.store.tables[cell].elements.len() as u64;
        let ok = dst.checked_add(len).is_some_and(|end| end <= size)
            && src
                .checked_add(len)
                .is_some_and(|end| end <= source.len() as u64);
        if !ok {
            return Err(ExecFail::Trap(Trap::OutOfBoundsTableAccess));
        }
        let dst = dst as usize;
        let src = src as usize;
        let len = len as usize;
        let elements = &mut self.store.tables[cell].elements;
        elements[dst..dst + len].copy_from_slice(&source[src..src + len]);
        Ok(Ctl::Next)
    }

    fn table_copy(&mut self, dst_table: usize, src_table: usize) -> Result<Ctl, ExecFail> {
        let frame_index = self.frames.len() - 1;
        // The length is the smaller of the two tables' address types.
        let len = if self.table_is64(frame_index, dst_table)?
            && self.table_is64(frame_index, src_table)?
        {
            self.pop_i64()? as u64
        } else {
            u64::from(self.pop_i32()? as u32)
        };
        let src = self.pop_table_addr(frame_index, src_table)?;
        let dst = self.pop_table_addr(frame_index, dst_table)?;
        let dst_cell = self.table_cell(frame_index, dst_table)?;
        let src_cell = self.table_cell(frame_index, src_table)?;
        let dst_size = self.store.tables[dst_cell].elements.len() as u64;
        let src_size = self.store.tables[src_cell].elements.len() as u64;
        if dst.checked_add(len).is_none_or(|end| end > dst_size)
            || src.checked_add(len).is_none_or(|end| end > src_size)
        {
            return Err(ExecFail::Trap(Trap::OutOfBoundsTableAccess));
        }
        let dst = dst as usize;
        let src = src as usize;
        let len = len as usize;
        if dst_cell == src_cell {
            // Copy as if through a temporary, so overlapping regions behave
            // like a memmove (Vec::copy_within does exactly that).
            let elements = &mut self.store.tables[dst_cell].elements;
            elements.copy_within(src..src + len, dst);
        } else {
            let source = self.store.tables[src_cell].elements[src..src + len].to_vec();
            self.store.tables[dst_cell].elements[dst..dst + len].copy_from_slice(&source);
        }
        Ok(Ctl::Next)
    }

    fn table_grow(&mut self, table: usize) -> Result<Ctl, ExecFail> {
        let frame_index = self.frames.len() - 1;
        let table64 = self.table_is64(frame_index, table)?;
        let delta = if table64 {
            self.pop_i64()? as u64
        } else {
            u64::from(self.pop_i32()? as u32)
        };
        let init = self.pop()?;
        let Value::Ref(init) = init else {
            return Err(ExecFail::Unsupported("non-reference table value"));
        };
        let cell = self.table_cell(frame_index, table)?;
        let old = self.store.tables[cell].grow(delta, init, table64);
        match old {
            Some(old) if table64 => self.stack.push(Value::I64(old as i64)),
            Some(old) => self.stack.push(Value::I32(old as i32)),
            None if table64 => self.stack.push(Value::I64(-1)),
            None => self.stack.push(Value::I32(-1)),
        }
        Ok(Ctl::Next)
    }

    fn table_size(&mut self, table: usize) -> Result<Ctl, ExecFail> {
        let frame_index = self.frames.len() - 1;
        let cell = self.table_cell(frame_index, table)?;
        let size = self.store.tables[cell].elements.len() as u64;
        if self.table_is64(frame_index, table)? {
            self.stack.push(Value::I64(size as i64));
        } else {
            self.stack.push(Value::I32(size as i32));
        }
        Ok(Ctl::Next)
    }

    fn table_fill(&mut self, table: usize) -> Result<Ctl, ExecFail> {
        let frame_index = self.frames.len() - 1;
        let len = self.pop_table_addr(frame_index, table)? as usize;
        let value = self.pop()?;
        let Value::Ref(value) = value else {
            return Err(ExecFail::Unsupported("non-reference table value"));
        };
        let dst = self.pop_table_addr(frame_index, table)? as usize;
        let cell = self.table_cell(frame_index, table)?;
        let elements = &mut self.store.tables[cell].elements;
        if dst.checked_add(len).is_none_or(|end| end > elements.len()) {
            return Err(ExecFail::Trap(Trap::OutOfBoundsTableAccess));
        }
        elements[dst..dst + len].fill(value);
        Ok(Ctl::Next)
    }

    fn advance(&mut self, next: usize) {
        let frame_index = self.frames.len() - 1;
        self.frames[frame_index].pc = next;
    }

    /// Pop a v128 value (validated code only ever has one here).
    fn pop_v128(&mut self) -> Result<u128, ExecFail> {
        match self.pop()? {
            Value::V128(value) => Ok(v128_to_u128(value)),
            _ => Err(ExecFail::Unsupported("expected v128 operand")),
        }
    }

    /// Execute a pure-register (or lane-immediate) v128 op. `lane` is present
    /// for the extract/replace forms.
    fn simd_exec(&mut self, sub: u16, lane: Option<u8>) -> Result<Ctl, ExecFail> {
        use crate::simd::VecSig;
        let unsupported = || ExecFail::Unsupported("simd opcode");
        // Relaxed SIMD ops take a fixed operand count and one deterministic
        // behavior each (the spec allows a set of results per op); dispatch
        // them before the category match so the ternary forms do not fall
        // into the bitselect-only `Ternop` arm.
        if crate::simd::is_relaxed(sub) {
            let arity = crate::simd::relaxed_arity(sub);
            let c = (arity == 3).then(|| self.pop_v128()).transpose()?;
            let b = (arity >= 2).then(|| self.pop_v128()).transpose()?;
            let a = self.pop_v128()?;
            let out = crate::simd::exec_relaxed(sub, a, b, c).ok_or_else(unsupported)?;
            self.stack.push(Value::v128(out));
            return Ok(Ctl::Next);
        }
        match crate::simd::sig(sub) {
            Some(VecSig::Not) => {
                let v = self.pop_v128()?;
                self.stack.push(Value::v128(crate::simd::exec_not(v)));
            }
            Some(VecSig::Unop) => {
                let v = self.pop_v128()?;
                let out = crate::simd::exec_unop(sub, v).ok_or_else(unsupported)?;
                self.stack.push(Value::v128(out));
            }
            Some(VecSig::Binop) => {
                let b = self.pop_v128()?;
                let a = self.pop_v128()?;
                let out = crate::simd::exec_binop(sub, a, b).ok_or_else(unsupported)?;
                self.stack.push(Value::v128(out));
            }
            Some(VecSig::Ternop) => {
                let c = self.pop_v128()?;
                let b = self.pop_v128()?;
                let a = self.pop_v128()?;
                self.stack
                    .push(Value::v128(crate::simd::exec_bitselect(a, b, c)));
            }
            Some(VecSig::Shift) => {
                let count = self.pop_i32()? as u32;
                let v = self.pop_v128()?;
                let out = crate::simd::exec_shift(sub, v, count).ok_or_else(unsupported)?;
                self.stack.push(Value::v128(out));
            }
            Some(VecSig::Splat(kind)) => {
                let scalar = self.pop()?;
                let bits =
                    crate::simd::scalar_to_lane_bits(scalar, kind).ok_or_else(unsupported)?;
                let out = crate::simd::exec_splat(sub, bits).ok_or_else(unsupported)?;
                self.stack.push(Value::v128(out));
            }
            Some(VecSig::ExtractS(kind) | VecSig::ExtractU(kind) | VecSig::Extract(kind)) => {
                let v = self.pop_v128()?;
                let index = lane.ok_or_else(unsupported)? as usize;
                let value = crate::simd::exec_extract(sub, v, index).ok_or_else(unsupported)?;
                let _ = kind;
                self.stack.push(value);
            }
            Some(VecSig::Replace(kind)) => {
                let scalar = self.pop()?;
                let bits =
                    crate::simd::scalar_to_lane_bits(scalar, kind).ok_or_else(unsupported)?;
                let v = self.pop_v128()?;
                let index = lane.ok_or_else(unsupported)? as usize;
                let out = crate::simd::exec_replace(sub, v, index, bits).ok_or_else(unsupported)?;
                self.stack.push(Value::v128(out));
            }
            Some(VecSig::Test) => {
                let v = self.pop_v128()?;
                let out = crate::simd::exec_any_all_true(sub, v).ok_or_else(unsupported)?;
                self.stack.push(Value::I32(out));
            }
            Some(VecSig::Bitmask) => {
                let v = self.pop_v128()?;
                let out = crate::simd::exec_bitmask(sub, v).ok_or_else(unsupported)?;
                self.stack.push(Value::I32(out));
            }
            None => return Err(unsupported()),
        }
        Ok(Ctl::Next)
    }

    /// Enter a `block`/`loop`/`if` at `pc` (which is the top frame's pc). The
    /// instruction is passed in because `step` already has it — re-fetching and
    /// cloning it here was a second clone per structured instruction.
    fn enter_structured(&mut self, pc: usize, instr: Instr) -> Result<(), ExecFail> {
        let frame_index = self.frames.len() - 1;
        let (params, arity) = self.block_counts(&instr)?;
        let height = self.stack.len().saturating_sub(params);
        match instr {
            Instr::Block(_) | Instr::TryTable { .. } => {
                self.frames[frame_index].labels.push(Label {
                    arity,
                    height,
                    is_loop: false,
                    open: pc,
                });
                self.advance(pc + 1);
            }
            Instr::Loop(_) => {
                self.frames[frame_index].labels.push(Label {
                    arity: params,
                    height,
                    is_loop: true,
                    open: pc,
                });
                self.advance(pc + 1);
            }
            Instr::If(_) => {
                let cond = self.pop_i32()?;
                let map = self.map_for(frame_index);
                if cond != 0 {
                    self.frames[frame_index].labels.push(Label {
                        arity,
                        height,
                        is_loop: false,
                        open: pc,
                    });
                    self.advance(pc + 1);
                } else if let Some(else_pc) = map.else_[pc] {
                    self.frames[frame_index].labels.push(Label {
                        arity,
                        height,
                        is_loop: false,
                        open: pc,
                    });
                    self.advance(else_pc + 1);
                } else {
                    self.advance(map.end[pc] + 1);
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn exit_if(&mut self) -> Result<(), ExecFail> {
        let frame_index = self.frames.len() - 1;
        let label = self.frames[frame_index]
            .labels
            .pop()
            .ok_or(ExecFail::Trap(Trap::Unreachable))?;
        let end = self.map_for(frame_index).end[label.open];
        self.advance(end + 1);
        Ok(())
    }

    /// Branch to `label` in the top frame. Returns `true` when the target is
    /// the function label (i.e. the function must return).
    fn branch_to(&mut self, label: usize) -> Result<bool, ExecFail> {
        if self.store.termination_requested() {
            return Err(ExecFail::Terminated);
        }
        let frame_index = self.frames.len() - 1;
        let (pos, is_loop, arity, height, open, is_func) = {
            let frame = &self.frames[frame_index];
            let count = frame.labels.len();
            let Some(pos) = count.checked_sub(1 + label) else {
                return Err(ExecFail::Trap(Trap::UnknownFunction));
            };
            let target = frame.labels[pos];
            (
                pos,
                target.is_loop,
                target.arity,
                target.height,
                target.open,
                pos == 0,
            )
        };
        self.move_top_to(arity, height);
        if is_func {
            return Ok(true);
        }
        let map = self.map_for(frame_index);
        let frame = &mut self.frames[frame_index];
        if is_loop {
            frame.labels.truncate(pos + 1);
            frame.pc = open + 1;
        } else {
            frame.labels.truncate(pos);
            frame.pc = map.end[open] + 1;
        }
        Ok(false)
    }

    /// The structural map of the top-`frame_index` frame's body: the matching
    /// `end` for each opening structured instruction and the `Else` for each
    /// `if`. Computed once per body and cached on its instance, because this
    /// sits on the per-branch path (`br`/`br_if`/`br_table`, `if`/`else`, and
    /// catch dispatch), where rescanning is O(body length) plus two
    /// allocations every time.
    fn map_for(&mut self, frame_index: usize) -> Rc<BodyMap> {
        let (instance, body_index) = {
            let frame = &self.frames[frame_index];
            (frame.instance, frame.body_index)
        };
        if let Some(map) = &self.store.instances[instance].body_maps[body_index] {
            return Rc::clone(map);
        }
        let map = Rc::new(precompute(self.body(frame_index)));
        self.store.instances[instance].body_maps[body_index] = Some(Rc::clone(&map));
        map
    }

    fn block_counts(&self, instr: &Instr) -> Result<(usize, usize), ExecFail> {
        let bt = match instr {
            Instr::Block(bt) | Instr::Loop(bt) | Instr::If(bt) => *bt,
            Instr::TryTable { blocktype, .. } => *blocktype,
            _ => return Ok((0, 0)),
        };
        match bt {
            BlockType::Empty => Ok((0, 0)),
            BlockType::Val(_) => Ok((0, 1)),
            BlockType::Type(index) => {
                let frame_index = self.frames.len() - 1;
                let instance = self.frames[frame_index].instance;
                let ty = self
                    .store
                    .instances
                    .get(instance)
                    .and_then(|i| i.module.func_at(index))
                    .ok_or(ExecFail::Trap(Trap::UnknownFunction))?;
                Ok((ty.params.len(), ty.results.len()))
            }
        }
    }

    fn resolve_target(&self, address: FuncAddr) -> Result<FuncTarget, ExecFail> {
        self.store
            .instances
            .get(address.instance)
            .and_then(|i| i.funcs.get(address.index))
            .copied()
            .ok_or(ExecFail::Trap(Trap::UnknownFunction))
    }

    /// Pop a function reference from the operand stack.
    fn pop_func_ref(&mut self) -> Result<FuncAddr, ExecFail> {
        match self.pop()? {
            Value::Ref(RefValue::Func(address)) => Ok(address),
            Value::Ref(RefValue::Null) => Err(ExecFail::Trap(Trap::NullFunctionReference)),
            _ => Err(ExecFail::Trap(Trap::NullFunctionReference)),
        }
    }

    fn call_indirect(&mut self, type_index: usize, table_index: usize) -> Result<Ctl, ExecFail> {
        let frame_index = self.frames.len() - 1;
        let index = self.pop_table_addr(frame_index, table_index)?;
        let instance = self.frames[frame_index].instance;
        if self.frames.len() + 1 > self.store.instances[instance].depth_limit {
            return Err(ExecFail::Trap(Trap::CallStackExhausted));
        }
        let cell = self.table_cell(frame_index, table_index)?;
        let elements = &self.store.tables[cell].elements;
        if index >= elements.len() as u64 {
            return Err(ExecFail::Trap(Trap::UndefinedElement));
        }
        let entry = elements[index as usize];
        let RefValue::Func(address) = entry else {
            return Err(ExecFail::Trap(Trap::UninitializedElement));
        };
        let target = self.resolve_target(address)?;
        if !self.func_type_matches(
            &self.store.instances[instance].module,
            type_index as u32,
            target,
        ) {
            return Err(ExecFail::Trap(Trap::IndirectCallTypeMismatch));
        }
        self.call_target(target)
    }

    fn return_call_indirect(
        &mut self,
        type_index: usize,
        table_index: usize,
    ) -> Result<Ctl, ExecFail> {
        let frame_index = self.frames.len() - 1;
        let index = self.pop_table_addr(frame_index, table_index)?;
        let instance = self.frames[frame_index].instance;
        let cell = self.table_cell(frame_index, table_index)?;
        let elements = &self.store.tables[cell].elements;
        if index >= elements.len() as u64 {
            return Err(ExecFail::Trap(Trap::UndefinedElement));
        }
        let entry = elements[index as usize];
        let RefValue::Func(address) = entry else {
            return Err(ExecFail::Trap(Trap::UninitializedElement));
        };
        let target = self.resolve_target(address)?;
        if !self.func_type_matches(
            &self.store.instances[instance].module,
            type_index as u32,
            target,
        ) {
            return Err(ExecFail::Trap(Trap::IndirectCallTypeMismatch));
        }
        self.tail_target(target)
    }

    fn call_ref(&mut self, type_index: usize) -> Result<Ctl, ExecFail> {
        let address = self.pop_func_ref()?;
        let frame_index = self.frames.len() - 1;
        let instance = self.frames[frame_index].instance;
        if self.frames.len() + 1 > self.store.instances[instance].depth_limit {
            return Err(ExecFail::Trap(Trap::CallStackExhausted));
        }
        let target = self.resolve_target(address)?;
        if !self.func_type_matches(
            &self.store.instances[instance].module,
            type_index as u32,
            target,
        ) {
            return Err(ExecFail::Trap(Trap::IndirectCallTypeMismatch));
        }
        self.call_target(target)
    }

    fn return_call_ref(&mut self, type_index: usize) -> Result<Ctl, ExecFail> {
        let address = self.pop_func_ref()?;
        let frame_index = self.frames.len() - 1;
        let instance = self.frames[frame_index].instance;
        let target = self.resolve_target(address)?;
        if !self.func_type_matches(
            &self.store.instances[instance].module,
            type_index as u32,
            target,
        ) {
            return Err(ExecFail::Trap(Trap::IndirectCallTypeMismatch));
        }
        self.tail_target(target)
    }

    /// Run a host function called from the top frame.
    fn call_host(&mut self, id: usize) -> Result<(), ExecFail> {
        let ty = self.store.host_funcs[id].ty.clone();
        if !ty.results.is_empty() {
            return Err(ExecFail::Unsupported("host function results"));
        }
        for _ in 0..ty.params.len() {
            self.pop()?;
        }
        Ok(())
    }

    /// Call `target` from the top frame: pop its arguments, push its frame,
    /// run a type-only host body, or suspend for an external host call — and
    /// advance past the call.
    fn call_target(&mut self, target: FuncTarget) -> Result<Ctl, ExecFail> {
        let caller = self.frames.len() - 1;
        match target {
            FuncTarget::Host(id) => {
                let ty = self.store.host_funcs[id].ty.clone();
                match self.store.host_funcs[id].token {
                    Some(token) => {
                        let mut args = Vec::with_capacity(ty.params.len());
                        for _ in 0..ty.params.len() {
                            args.push(self.pop()?);
                        }
                        args.reverse();
                        self.frames[caller].pc += 1;
                        Ok(Ctl::Host { token, args })
                    }
                    None => {
                        self.call_host(id)?;
                        let caller = self.frames.len() - 1;
                        self.frames[caller].pc += 1;
                        Ok(Ctl::Settled)
                    }
                }
            }
            FuncTarget::Owned {
                instance: own,
                defined,
            } => {
                let (param_count, result_count) = {
                    let module = &self.store.instances[own].module;
                    let type_index = module
                        .functions
                        .get(defined)
                        .copied()
                        .ok_or(ExecFail::Trap(Trap::UnknownFunction))?;
                    let signature = module
                        .func_at(type_index)
                        .ok_or(ExecFail::Trap(Trap::UnknownFunction))?;
                    (signature.params.len(), signature.results.len())
                };
                let mut locals = self.take_locals();
                for _ in 0..param_count {
                    locals.push(self.pop()?);
                }
                locals.reverse();
                {
                    let module = &self.store.instances[own].module;
                    let body = module
                        .bodies
                        .get(defined)
                        .ok_or(ExecFail::Trap(Trap::UnknownFunction))?;
                    for ty in &body.locals {
                        locals.push(default_value(*ty)?);
                    }
                }
                let base = self.stack.len();
                self.frames[caller].pc += 1;
                let mut labels = self.take_labels();
                labels.push(Label {
                    arity: result_count,
                    height: base,
                    is_loop: false,
                    open: 0,
                });
                self.frames.push(Frame {
                    instance: own,
                    pc: 0,
                    locals,
                    base,
                    results: result_count,
                    body_index: defined,
                    labels,
                });
                Ok(Ctl::Settled)
            }
        }
    }

    /// Make a (direct, non-tail) call from the top frame.
    fn do_call(&mut self, index: usize) -> Result<Ctl, ExecFail> {
        let caller = self.frames.len() - 1;
        let instance = self.frames[caller].instance;
        if self.frames.len() + 1 > self.store.instances[instance].depth_limit {
            return Err(ExecFail::Trap(Trap::CallStackExhausted));
        }
        let target = *self
            .store
            .instances
            .get(instance)
            .and_then(|i| i.funcs.get(index))
            .ok_or(ExecFail::Trap(Trap::UnknownFunction))?;
        self.call_target(target)
    }

    /// Tail-call `target`: replace the top frame in place at the same
    /// operand-stack base, so the callee's results flow to the caller of the
    /// (now replaced) frame.
    fn tail_target(&mut self, target: FuncTarget) -> Result<Ctl, ExecFail> {
        let top = self.frames.len() - 1;
        match target {
            FuncTarget::Host(id) => {
                let ty = self.store.host_funcs[id].ty.clone();
                match self.store.host_funcs[id].token {
                    Some(token) => {
                        let mut args = Vec::with_capacity(ty.params.len());
                        for _ in 0..ty.params.len() {
                            args.push(self.pop()?);
                        }
                        args.reverse();
                        // The tail-called frame ends now: its results will be
                        // the host reply, delivered to its caller (or, for the
                        // outermost frame, as the invocation's results) when
                        // the run resumes.
                        let base = self.frames[top].base;
                        self.stack.truncate(base);
                        let recycled = self
                            .frames
                            .pop()
                            .ok_or(ExecFail::Trap(Trap::UnknownFunction))?;
                        self.recycle_frame(recycled);
                        Ok(Ctl::Host { token, args })
                    }
                    None => {
                        if !ty.results.is_empty() {
                            return Err(ExecFail::Unsupported("host function results"));
                        }
                        for _ in 0..ty.params.len() {
                            self.pop()?;
                        }
                        self.finish()
                    }
                }
            }
            FuncTarget::Owned {
                instance: own,
                defined,
            } => {
                let (param_count, result_count) = {
                    let module = &self.store.instances[own].module;
                    let type_index = module
                        .functions
                        .get(defined)
                        .copied()
                        .ok_or(ExecFail::Trap(Trap::UnknownFunction))?;
                    let signature = module
                        .func_at(type_index)
                        .ok_or(ExecFail::Trap(Trap::UnknownFunction))?;
                    (signature.params.len(), signature.results.len())
                };
                let mut locals = self.take_locals();
                for _ in 0..param_count {
                    locals.push(self.pop()?);
                }
                locals.reverse();
                {
                    let module = &self.store.instances[own].module;
                    let body = module
                        .bodies
                        .get(defined)
                        .ok_or(ExecFail::Trap(Trap::UnknownFunction))?;
                    for ty in &body.locals {
                        locals.push(default_value(*ty)?);
                    }
                }
                let base = self.frames[top].base;
                let recycled = self
                    .frames
                    .pop()
                    .ok_or(ExecFail::Trap(Trap::UnknownFunction))?;
                self.recycle_frame(recycled);
                let mut labels = self.take_labels();
                labels.push(Label {
                    arity: result_count,
                    height: base,
                    is_loop: false,
                    open: 0,
                });
                self.frames.push(Frame {
                    instance: own,
                    pc: 0,
                    locals,
                    base,
                    results: result_count,
                    body_index: defined,
                    labels,
                });
                Ok(Ctl::Settled)
            }
        }
    }

    /// Make a tail call (`return_call`) from the top frame.
    fn do_tail_call(&mut self, index: usize) -> Result<Ctl, ExecFail> {
        let top = self.frames.len() - 1;
        let instance = self.frames[top].instance;
        let target = *self
            .store
            .instances
            .get(instance)
            .and_then(|i| i.funcs.get(index))
            .ok_or(ExecFail::Trap(Trap::UnknownFunction))?;
        self.tail_target(target)
    }

    /// Pop the top frame, transferring its results to its caller. Returns the
    /// results when the popped frame was the outermost one.
    fn finish_top(&mut self) -> Result<Option<Vec<Value>>, ExecFail> {
        let frame = self
            .frames
            .pop()
            .ok_or(ExecFail::Trap(Trap::UnknownFunction))?;
        let results = frame.results;
        let base = frame.base;
        self.recycle_frame(frame);
        if self.frames.is_empty() {
            // Once per invocation: the popped frame's results *are* the return
            // value, so this is the one path that still needs an owned `Vec`.
            return Ok(Some(self.take_top(results)));
        }
        self.move_top_to(results, base);
        Ok(None)
    }

    /// `finish_top` wrapped into a [`Ctl`].
    fn finish(&mut self) -> Result<Ctl, ExecFail> {
        match self.finish_top()? {
            Some(results) => Ok(Ctl::Finished(results)),
            None => Ok(Ctl::Settled),
        }
    }

    /// Move the top `count` values down to `target` (a height at or below
    /// them), closing the gap in place. This is what a branch and a returning
    /// frame do with their values; `take_top` + `extend` allocated a `Vec` on
    /// every branch and every return.
    fn move_top_to(&mut self, count: usize, target: usize) {
        let len = self.stack.len();
        let start = len.saturating_sub(count);
        if start > target {
            self.stack.copy_within(start..len, target);
        }
        self.stack.truncate(target + count);
    }

    fn take_top(&mut self, count: usize) -> Vec<Value> {
        let len = self.stack.len();
        let start = len.saturating_sub(count);
        let values = self.stack[start..].to_vec();
        self.stack.truncate(start);
        values
    }

    /// Take a reusable `locals` buffer (or allocate a fresh one), cleared for
    /// a new frame.
    fn take_locals(&mut self) -> Vec<Value> {
        let mut locals = self.local_pool.pop().unwrap_or_default();
        locals.clear();
        locals
    }

    /// Take a reusable `labels` buffer (or allocate a fresh one), cleared for
    /// a new frame.
    fn take_labels(&mut self) -> Vec<Label> {
        let mut labels = self.label_pool.pop().unwrap_or_default();
        labels.clear();
        labels
    }

    /// Return a popped frame's buffers to the reuse pools. The caller reads
    /// the frame's copy fields (`base`, `results`) before recycling.
    fn recycle_frame(&mut self, frame: Frame) {
        self.local_pool.push(frame.locals);
        self.label_pool.push(frame.labels);
    }
}

fn default_value(ty: ValType) -> Result<Value, ExecFail> {
    Ok(match ty {
        ValType::I32 => Value::I32(0),
        ValType::I64 => Value::I64(0),
        ValType::F32 => Value::F32(0),
        ValType::F64 => Value::F64(0),
        ValType::V128 => Value::V128([0, 0]),
        // Non-defaultable (non-null) reference locals are validated as
        // initialized-before-use; the null placeholder below is never read by
        // a valid module.
        ValType::Ref(_) => Value::Ref(RefValue::Null),
    })
}

fn num_inputs(op: NumOp) -> usize {
    use NumOp::*;
    match op {
        I32Eqz | I64Eqz | I32Clz | I32Ctz | I32Popcnt | I64Clz | I64Ctz | I64Popcnt | F32Abs
        | F32Neg | F32Ceil | F32Floor | F32Trunc | F32Nearest | F32Sqrt | F64Abs | F64Neg
        | F64Ceil | F64Floor | F64Trunc | F64Nearest | F64Sqrt | I32WrapI64 | I32TruncF32S
        | I32TruncF32U | I32TruncF64S | I32TruncF64U | I64ExtendI32S | I64ExtendI32U
        | I64TruncF32S | I64TruncF32U | I64TruncF64S | I64TruncF64U | F32ConvertI32S
        | F32ConvertI32U | F32ConvertI64S | F32ConvertI64U | F32DemoteF64 | F64ConvertI32S
        | F64ConvertI32U | F64ConvertI64S | F64ConvertI64U | F64PromoteF32 | I32ReinterpretF32
        | I64ReinterpretF64 | F32ReinterpretI32 | F64ReinterpretI64 | I32Extend8S
        | I32Extend16S | I64Extend8S | I64Extend16S | I64Extend32S | I32TruncSatF32S
        | I32TruncSatF32U | I32TruncSatF64S | I32TruncSatF64U | I64TruncSatF32S
        | I64TruncSatF32U | I64TruncSatF64S | I64TruncSatF64U => 1,
        _ => 2,
    }
}

/// Bytes an `iN.load*` reads from memory (spec 2.4.5).
fn load_size(op: LoadOp) -> usize {
    use LoadOp::*;
    match op {
        I32 | F32 => 4,
        I64 | F64 => 8,
        I32Load8S | I32Load8U | I64Load8S | I64Load8U => 1,
        I32Load16S | I32Load16U | I64Load16S | I64Load16U => 2,
        I64Load32S | I64Load32U => 4,
    }
}

/// Materialize a v128 from a `v128.load*` memory slice.
fn load_vec(op: VecLoadOp, bytes: &[u8]) -> Option<u128> {
    use crate::simd::set_lane;
    let le = |bytes: &[u8]| -> u64 {
        let mut out = 0u64;
        for (i, &b) in bytes.iter().enumerate() {
            out |= u64::from(b) << (8 * i);
        }
        out
    };
    let mut out = 0u128;
    match op {
        VecLoadOp::V128 => out = u128::from_le_bytes(bytes.try_into().ok()?),
        VecLoadOp::I8x8S | VecLoadOp::I8x8U => {
            let signed = matches!(op, VecLoadOp::I8x8S);
            for (i, &b) in bytes.iter().enumerate() {
                let wide = if signed {
                    (b as i8) as i16 as u16 as u64
                } else {
                    u64::from(b)
                };
                out = set_lane(out, i, 2, wide);
            }
        }
        VecLoadOp::I16x4S | VecLoadOp::I16x4U => {
            let signed = matches!(op, VecLoadOp::I16x4S);
            for i in 0..4 {
                let raw = le(&bytes[2 * i..2 * i + 2]) as u16;
                let wide = if signed {
                    (raw as i16) as i32 as u32 as u64
                } else {
                    u64::from(raw)
                };
                out = set_lane(out, i, 4, wide);
            }
        }
        VecLoadOp::I32x2S | VecLoadOp::I32x2U => {
            let signed = matches!(op, VecLoadOp::I32x2S);
            for i in 0..2 {
                let raw = le(&bytes[4 * i..4 * i + 4]) as u32;
                let wide = if signed {
                    (raw as i32) as i64 as u64
                } else {
                    u64::from(raw)
                };
                out = set_lane(out, i, 8, wide);
            }
        }
        VecLoadOp::I8Splat => {
            for i in 0..16 {
                out = set_lane(out, i, 1, u64::from(bytes[0]));
            }
        }
        VecLoadOp::I16Splat => {
            let raw = le(&bytes[0..2]);
            for i in 0..8 {
                out = set_lane(out, i, 2, raw);
            }
        }
        VecLoadOp::I32Splat => {
            let raw = le(&bytes[0..4]);
            for i in 0..4 {
                out = set_lane(out, i, 4, raw);
            }
        }
        VecLoadOp::I64Splat => {
            let raw = le(&bytes[0..8]);
            for i in 0..2 {
                out = set_lane(out, i, 8, raw);
            }
        }
        VecLoadOp::I32Zero => {
            out = set_lane(0, 0, 4, le(&bytes[0..4]));
        }
        VecLoadOp::I64Zero => {
            out = set_lane(0, 0, 8, le(&bytes[0..8]));
        }
    }
    Some(out)
}

/// Bytes an `iN.store*` writes to memory.
fn store_size(op: StoreOp) -> usize {
    use StoreOp::*;
    match op {
        I32 | F32 => 4,
        I64 | F64 => 8,
        I32Store8 | I64Store8 => 1,
        I32Store16 | I64Store16 => 2,
        I64Store32 => 4,
    }
}

/// Little-endian read of `bytes` as a u64 (the caller slices exactly
/// [`load_size`] bytes; unused high bytes are zero).
fn le_u64(bytes: &[u8]) -> u64 {
    let mut value = 0u64;
    for (shift, &byte) in bytes.iter().enumerate() {
        value |= u64::from(byte) << (8 * shift);
    }
    value
}

/// Interpret the memory slice as the loaded value (with the load's sign or
/// zero extension).
fn read_mem(op: LoadOp, bytes: &[u8]) -> Value {
    use LoadOp::*;
    let raw = le_u64(bytes);
    match op {
        I32 => Value::I32(raw as u32 as i32),
        I64 => Value::I64(raw as i64),
        F32 => Value::F32(raw as u32),
        F64 => Value::F64(raw),
        I32Load8S => Value::I32((raw as u8) as i8 as i32),
        I32Load8U => Value::I32((raw as u8) as i32),
        I32Load16S => Value::I32((raw as u16) as i16 as i32),
        I32Load16U => Value::I32((raw as u16) as i32),
        I64Load8S => Value::I64((raw as u8) as i8 as i64),
        I64Load8U => Value::I64((raw as u8) as i64),
        I64Load16S => Value::I64((raw as u16) as i16 as i64),
        I64Load16U => Value::I64((raw as u16) as i64),
        I64Load32S => Value::I64((raw as u32) as i32 as i64),
        I64Load32U => Value::I64((raw as u32) as i64),
    }
}

/// Store the value's low bits, little-endian, over the memory slice (the
/// caller slices exactly `store_size(op)` bytes).
fn write_mem(_op: StoreOp, value: Value, bytes: &mut [u8]) {
    let bits = match value {
        Value::I32(v) => v as u32 as u64,
        Value::I64(v) => v as u64,
        Value::F32(bits) => bits as u64,
        Value::F64(bits) => bits,
        Value::V128([lo, _]) => lo,
        Value::Ref(_) => 0,
    };
    for (shift, byte) in bytes.iter_mut().enumerate() {
        *byte = (bits >> (8 * shift)) as u8;
    }
}

/// Whether an imported memory type is satisfied by a provided one: the
/// provider must have at least the requested minimum, and no larger a maximum
/// than the request allows (spec 4.5.2 external-type subsumption).
fn memory_matches(actual: MemType, requested: MemType) -> bool {
    actual.memory64 == requested.memory64
        && limits_match(actual.limits, requested.limits)
        // Under `workers` a shared memory's storage is visible to another agent
        // thread, while the interpreter addresses a memory through plain
        // slices, so binding one would be a data race. `decode_memory_limits`
        // rejects a shared module memory type, so this only refuses to bind a
        // host's shared memory — the safe outcome, and the reason the
        // single-agent build can keep ignoring the flag.
        && (!byteblock::WORKERS || actual.limits.shared == requested.limits.shared)
}

/// Whether an imported table type is satisfied by a provided one: element
/// reference types must be identical (tables are invariant containers) and
/// limits subsume.
fn table_matches(actual: TableType, requested: TableType) -> bool {
    actual.table64 == requested.table64
        && actual.element == requested.element
        && limits_match(actual.limits, requested.limits)
}

/// Whether an imported memory/table type is satisfied by a provided one. The
/// `shared` flag is deliberately not compared: `decode_memory_limits` rejects
/// a shared module memory type as malformed, so the only shared type the store
/// can see is a host-created JS `WebAssembly.Memory`, and the shared bridge is
/// intentional. Comparing it would reject every shared memory import without
/// enabling a single conformant shared module.
fn limits_match(actual: Limits, requested: Limits) -> bool {
    actual.min >= requested.min
        && requested
            .max
            .is_none_or(|max| actual.max.is_some_and(|a| a <= max))
}

fn matches_ref(expected: RefType, actual: RefType) -> bool {
    if !expected.nullable && actual.nullable {
        return false;
    }
    match (expected.heap, actual.heap) {
        (crate::types::HeapType::Func, crate::types::HeapType::Func) => true,
        (crate::types::HeapType::Extern, crate::types::HeapType::Extern) => true,
        (crate::types::HeapType::Exn, crate::types::HeapType::Exn) => true,
        (crate::types::HeapType::Type(x), crate::types::HeapType::Type(y)) => x == y,
        // A typed function reference is a function reference.
        (crate::types::HeapType::Func, crate::types::HeapType::Type(_)) => true,
        _ => false,
    }
}

/// Whether `actual` value type fits an `expected` value type (reference
/// subtyping for refs, equality otherwise).
fn matches_val(expected: ValType, actual: ValType) -> bool {
    if expected == actual {
        return true;
    }
    match (expected, actual) {
        (ValType::Ref(e), ValType::Ref(a)) => matches_ref(e, a),
        _ => false,
    }
}

/// Evaluate a constant initializer expression (no terminating `end`).
/// `module` provides the type layout for GC aggregate constant expressions
/// (spec const-expr rules) and `func_instance` is the instance whose function
/// space a `ref.func` refers to; aggregate allocations land in `store`
/// (constant `struct.new`/`array.new` and friends).
fn eval_const(
    store: &mut Store,
    module: &Module,
    expr: &[Instr],
    globals: &[Value],
    func_instance: usize,
) -> Result<Value, ExecFail> {
    let mut stack: Vec<Value> = Vec::new();
    for instr in expr {
        match instr {
            Instr::I32Const(v) => stack.push(Value::I32(*v)),
            Instr::I64Const(v) => stack.push(Value::I64(*v)),
            Instr::F32Const(bits) => stack.push(Value::F32(*bits)),
            Instr::F64Const(bits) => stack.push(Value::F64(*bits)),
            Instr::V128Const(bits) => stack.push(Value::v128(*bits)),
            Instr::GlobalGet(index) => {
                let value = *globals
                    .get(*index as usize)
                    .ok_or(ExecFail::Trap(Trap::UnknownFunction))?;
                stack.push(value);
            }
            Instr::Num(op) => {
                let inputs = num_inputs(*op);
                let mut operands = Vec::with_capacity(inputs);
                for _ in 0..inputs {
                    operands.push(
                        stack
                            .pop()
                            .ok_or(ExecFail::Unsupported("malformed constant expression"))?,
                    );
                }
                operands.reverse();
                stack.push(exec_num(*op, &operands)?);
            }
            Instr::RefNull(_) => stack.push(Value::Ref(RefValue::Null)),
            Instr::RefFunc(index) => stack.push(Value::Ref(RefValue::Func(FuncAddr {
                instance: func_instance,
                index: *index as usize,
            }))),
            Instr::RefI31 => {
                let Value::I32(value) = stack
                    .pop()
                    .ok_or(ExecFail::Unsupported("malformed constant expression"))?
                else {
                    return Err(ExecFail::Unsupported("non-i32 ref.i31 constant"));
                };
                stack.push(Value::Ref(RefValue::i31(value)));
            }
            Instr::AnyConvertExtern => {
                let value = stack
                    .pop()
                    .ok_or(ExecFail::Unsupported("malformed constant expression"))?;
                let unwrapped = match value {
                    Value::Ref(reference) => reference.unwrap_extern(),
                    _ => return Err(ExecFail::Unsupported("non-reference internalize")),
                };
                stack.push(Value::Ref(unwrapped));
            }
            Instr::ExternConvertAny => {
                let value = stack
                    .pop()
                    .ok_or(ExecFail::Unsupported("malformed constant expression"))?;
                let wrapped = match value {
                    Value::Ref(RefValue::Null) => RefValue::Null,
                    Value::Ref(reference) => match ExternInner::wrap(reference) {
                        Some(inner) => RefValue::Extern(inner),
                        None => return Err(ExecFail::Unsupported("unboxable externalize")),
                    },
                    _ => return Err(ExecFail::Unsupported("non-reference externalize")),
                };
                stack.push(Value::Ref(wrapped));
            }
            Instr::StructNew(ty) => {
                let fields = struct_field_types(module, *ty)
                    .ok_or(ExecFail::Unsupported("unknown struct type"))?;
                let mut cells = Vec::with_capacity(fields.len());
                for field in fields.iter().rev() {
                    let value = stack
                        .pop()
                        .ok_or(ExecFail::Unsupported("malformed constant expression"))?;
                    cells.push(wrap_cell(field.ty, value)?);
                }
                cells.reverse();
                let id = alloc_struct(store, func_instance, *ty, cells);
                stack.push(Value::Ref(RefValue::Struct(id)));
            }
            Instr::StructNewDefault(ty) => {
                let fields = struct_field_types(module, *ty)
                    .ok_or(ExecFail::Unsupported("unknown struct type"))?;
                let mut cells = Vec::with_capacity(fields.len());
                for field in fields {
                    cells.push(default_storage(field.ty)?);
                }
                let id = alloc_struct(store, func_instance, *ty, cells);
                stack.push(Value::Ref(RefValue::Struct(id)));
            }
            Instr::ArrayNew(ty) => {
                let field = array_element_type(module, *ty)
                    .ok_or(ExecFail::Unsupported("unknown array type"))?;
                let len = pop_const_i32(&mut stack)?;
                let value = stack
                    .pop()
                    .ok_or(ExecFail::Unsupported("malformed constant expression"))?;
                let cell = wrap_cell(field.ty, value)?;
                let id = alloc_array_filled(store, func_instance, *ty, len, cell)?;
                stack.push(Value::Ref(RefValue::Array(id)));
            }
            Instr::ArrayNewDefault(ty) => {
                let field = array_element_type(module, *ty)
                    .ok_or(ExecFail::Unsupported("unknown array type"))?;
                let len = pop_const_i32(&mut stack)?;
                let cell = default_storage(field.ty)?;
                let id = alloc_array_filled(store, func_instance, *ty, len, cell)?;
                stack.push(Value::Ref(RefValue::Array(id)));
            }
            Instr::ArrayNewFixed { ty, n } => {
                let field = array_element_type(module, *ty)
                    .ok_or(ExecFail::Unsupported("unknown array type"))?;
                let mut cells = Vec::with_capacity(*n as usize);
                for _ in 0..*n {
                    let value = stack
                        .pop()
                        .ok_or(ExecFail::Unsupported("malformed constant expression"))?;
                    cells.push(wrap_cell(field.ty, value)?);
                }
                cells.reverse();
                let id = alloc_array(store, func_instance, *ty, cells);
                stack.push(Value::Ref(RefValue::Array(id)));
            }
            _ => return Err(ExecFail::Unsupported("constant expression")),
        }
    }
    stack
        .pop()
        .ok_or(ExecFail::Unsupported("empty constant expression"))
}

/// Pop an i32 from a constant-expression value stack.
fn pop_const_i32(stack: &mut Vec<Value>) -> Result<i32, ExecFail> {
    match stack.pop() {
        Some(Value::I32(v)) => Ok(v),
        _ => Err(ExecFail::Unsupported("malformed constant expression")),
    }
}

/// Evaluate a constant expression that must produce a reference value.
fn eval_ref_const(
    store: &mut Store,
    module: &Module,
    expr: &[Instr],
    globals: &[Value],
    func_instance: usize,
) -> Result<RefValue, InstantiateError> {
    match eval_const(store, module, expr, globals, func_instance)? {
        Value::Ref(reference) => Ok(reference),
        _ => Err(InstantiateError::Unsupported("non-reference constant")),
    }
}

// ---- GC object helpers ----

/// The declared struct fields at type index `ty` of `module`.
fn struct_field_types(module: &Module, ty: u32) -> Option<&[FieldType]> {
    module
        .types
        .get(ty as usize)
        .and_then(|sub| match &sub.composite {
            CompositeType::Struct(fields) => Some(fields.as_slice()),
            _ => None,
        })
}

/// The declared array element field at type index `ty` of `module`.
fn array_element_type(module: &Module, ty: u32) -> Option<&FieldType> {
    module
        .types
        .get(ty as usize)
        .and_then(|sub| match &sub.composite {
            CompositeType::Array(field) => Some(field),
            _ => None,
        })
}

/// The field storage of a live struct object (its own declared type's
/// fields, in order).
fn gc_struct_storage(store: &Store, object: usize) -> Result<Vec<StorageType>, ExecFail> {
    let gc_object = &store.objects[object];
    let module = &store.instances[gc_object.owner].module;
    match struct_field_types(module, gc_object.ty) {
        Some(fields) => Ok(fields.iter().map(|f| f.ty).collect()),
        None => Err(ExecFail::Unsupported("struct object layout")),
    }
}

/// The element storage of a live array object.
fn gc_array_storage(store: &Store, object: usize) -> Result<StorageType, ExecFail> {
    let gc_object = &store.objects[object];
    let module = &store.instances[gc_object.owner].module;
    match array_element_type(module, gc_object.ty) {
        Some(field) => Ok(field.ty),
        None => Err(ExecFail::Unsupported("array object layout")),
    }
}

/// The default (zero/null) value for a storage type. Non-null reference
/// storage is not defaultable (validation rejects those declarations).
fn default_storage(storage: StorageType) -> Result<Value, ExecFail> {
    Ok(match storage {
        StorageType::I8 | StorageType::I16 | StorageType::I32 => Value::I32(0),
        StorageType::I64 => Value::I64(0),
        StorageType::F32 => Value::F32(0),
        StorageType::F64 => Value::F64(0),
        StorageType::V128 => Value::V128([0, 0]),
        StorageType::Ref(reftype) if reftype.nullable => Value::Ref(RefValue::Null),
        StorageType::Ref(_) => {
            return Err(ExecFail::Unsupported("non-defaultable reference field"));
        }
    })
}

/// Store `value` into a cell of the given storage type: packed cells keep
/// the wrapped unsigned low bits, everything else keeps the value verbatim.
fn wrap_cell(storage: StorageType, value: Value) -> Result<Value, ExecFail> {
    Ok(match storage {
        StorageType::I8 => match value {
            Value::I32(v) => Value::I32((v as u8) as i32),
            _ => return Err(ExecFail::Unsupported("i8 cell write")),
        },
        StorageType::I16 => match value {
            Value::I32(v) => Value::I32((v as u16) as i32),
            _ => return Err(ExecFail::Unsupported("i16 cell write")),
        },
        StorageType::I32
        | StorageType::I64
        | StorageType::F32
        | StorageType::F64
        | StorageType::V128
        | StorageType::Ref(_) => value,
    })
}

/// Read a cell with the signed/unsigned extension of the packed `get_s`/
/// `get_u` forms. Only valid for packed cells (which validation restricts the
/// `_s`/`_u` instructions to).
fn extend_cell(storage: StorageType, cell: Value, signed: bool) -> Result<Value, ExecFail> {
    let Value::I32(bits) = cell else {
        return Err(ExecFail::Unsupported("packed read of non-i32 cell"));
    };
    let out = match (storage, signed) {
        (StorageType::I8, false) => (bits as u8) as i32,
        (StorageType::I8, true) => (bits as u8) as i8 as i32,
        (StorageType::I16, false) => (bits as u16) as i32,
        (StorageType::I16, true) => (bits as u16) as i16 as i32,
        _ => return Err(ExecFail::Unsupported("unpacked signed/unsigned read")),
    };
    Ok(Value::I32(out))
}

/// The byte width of a storage type (packed, numeric, or vector). Reference
/// storage has no byte width (refs never come from data segments).
fn storage_width(storage: StorageType) -> Option<usize> {
    match storage {
        StorageType::I8 => Some(1),
        StorageType::I16 => Some(2),
        StorageType::I32 | StorageType::F32 => Some(4),
        StorageType::I64 | StorageType::F64 => Some(8),
        StorageType::V128 => Some(16),
        StorageType::Ref(_) => None,
    }
}

/// Load one data-segment element of `storage` at byte offset `at` (little
/// endian). Packed and integer loads are unsigned; packed cells keep the
/// wrapped low bits. Returns `None` when the slice is short or the storage is
/// a reference.
fn data_element(storage: StorageType, bytes: &[u8], at: usize) -> Option<Value> {
    let width = storage_width(storage)?;
    let bytes = bytes.get(at..at + width)?;
    let mut bits = 0u64;
    for (i, &byte) in bytes.iter().enumerate() {
        bits |= u64::from(byte) << (8 * i);
    }
    Some(match storage {
        StorageType::I8 | StorageType::I16 => Value::I32(bits as u32 as i32),
        StorageType::I32 => Value::I32(bits as u32 as i32),
        StorageType::I64 => Value::I64(bits as i64),
        StorageType::F32 => Value::F32(bits as u32),
        StorageType::F64 => Value::F64(bits),
        StorageType::V128 => {
            let mut wide = 0u128;
            for (i, &byte) in bytes.iter().enumerate() {
                wide |= u128::from(byte) << (8 * i);
            }
            Value::v128(wide)
        }
        StorageType::Ref(_) => return None,
    })
}

/// Append a struct object to the pool; returns its stable id.
fn alloc_struct(store: &mut Store, owner: usize, ty: u32, cells: Vec<Value>) -> usize {
    store.objects.push(GcObject {
        owner,
        ty,
        data: GcData::Struct(cells),
    });
    store.objects.len() - 1
}

/// Append an array object to the pool; returns its stable id.
fn alloc_array(store: &mut Store, owner: usize, ty: u32, cells: Vec<Value>) -> usize {
    store.objects.push(GcObject {
        owner,
        ty,
        data: GcData::Array(cells),
    });
    store.objects.len() - 1
}

/// Append an array of `len` copies of `cell`; an oversized request traps like
/// an out-of-bounds memory access instead of aborting on allocation.
fn alloc_array_filled(
    store: &mut Store,
    owner: usize,
    ty: u32,
    len: i32,
    cell: Value,
) -> Result<usize, ExecFail> {
    let count = len as u32 as usize;
    let mut elements = Vec::new();
    elements
        .try_reserve_exact(count)
        .map_err(|_| ExecFail::Trap(Trap::OutOfBoundsMemoryAccess))?;
    elements.resize(count, cell);
    Ok(alloc_array(store, owner, ty, elements))
}

/// How a `get` reads a GC field/element cell: verbatim, or with the packed
/// sign/zero extension of `get_s`/`get_u`.
#[derive(Clone, Copy, PartialEq, Eq)]
enum GcRead {
    Plain,
    Signed,
    Unsigned,
}

/// The live length of an array object.
fn gc_array_len(store: &Store, id: usize) -> Result<usize, ExecFail> {
    match &store.objects[id].data {
        GcData::Array(cells) => Ok(cells.len()),
        _ => Err(ExecFail::Unsupported("array operand is not an array")),
    }
}

/// The abstract-heap lattice for runtime `ref.test`/`ref.cast` between an
/// actual value's (abstract) heap kind and the target heap (spec 3.3.3):
/// `eq` covers `i31`/`struct`/`array`, all of which sit under `any`. The
/// `_`-arm rejects unrelated kinds (`func`/`extern`/`exn`/bottom) and the
/// concrete `Type` form (handled before the abstract lattice is consulted).
fn runtime_abs_matches(sub: HeapType, sup: HeapType) -> bool {
    use HeapType::*;
    if sub == sup {
        return true;
    }
    match sub {
        Eq => sup == Any,
        I31 | Struct | Array => sup == Eq || sup == Any,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A module memory the engine executes against cannot be published as a
    /// SharedArrayBuffer (M-12): the interpreter addresses it through plain
    /// slices, which cannot race with another agent's access.
    #[test]
    fn a_linear_memory_cannot_be_shared_with_another_agent() {
        if !byteblock::WORKERS {
            // The single-agent storage cannot be shared in the first place.
            return;
        }
        let memory = Memory::new(1, None, false).expect("memory");
        assert!(
            !memory.block().mark_shared(),
            "a claimed linear memory refuses to become shareable"
        );
        assert!(!memory.block().is_shared());
    }

    /// Under `workers`, a shared memory cannot satisfy an unshared import: wasm
    /// would address its bytes plainly while another agent thread reads them.
    /// The single-agent build keeps ignoring the flag (see `memory_matches`).
    #[test]
    fn a_shared_memory_does_not_match_an_unshared_import() {
        if !byteblock::WORKERS {
            return;
        }
        let shared = MemType {
            limits: Limits {
                min: 1,
                max: Some(2),
                shared: true,
            },
            memory64: false,
        };
        let unshared = MemType {
            limits: Limits::new(1, Some(2)),
            memory64: false,
        };
        assert!(!memory_matches(shared, unshared));
        assert!(!memory_matches(unshared, shared));
        assert!(memory_matches(shared, shared));
        assert!(memory_matches(unshared, unshared));
    }

    /// A shared memory the engine does not execute against is still created for
    /// the JS-API, and its block is shareable.
    #[test]
    fn a_shared_memory_keeps_a_shareable_block() {
        let memory = Memory::new(1, Some(2), true).expect("shared memory");
        assert!(
            memory.block().mark_shared(),
            "a shared memory's block can be published to another agent"
        );
    }

    fn host_calling_start_module() -> Module {
        let bytes = wat::parse_str(
            r#"
            (module
              (import "env" "tick" (func $tick))
              (global $seen (mut i32) (i32.const 0))
              (func $start (global.set $seen (i32.const 1)) (call $tick))
              (start $start)
              (func (export "seen") (result i32) (global.get $seen)))
            "#,
        )
        .expect("wat");
        crate::binary::decode(&bytes).expect("decode")
    }

    /// A start function may call an imported host function. The resumable form
    /// parks at that boundary, and the caller's reply finishes instantiation.
    #[test]
    fn a_start_functions_host_call_is_resumable() {
        let module = host_calling_start_module();
        let mut store = Store::new();
        let tick = store.external_host(
            FuncType {
                params: Vec::new(),
                results: Vec::new(),
            },
            7,
        );
        let mut served = false;
        let mut resolve = |_module: &str, _name: &str| -> Option<ExternVal> {
            if served {
                return None;
            }
            served = true;
            Some(ExternVal::HostFunc(tick))
        };

        let (instance, progress) = store
            .instantiate_deferred(&module, &mut resolve)
            .expect("instantiate");
        let Some(RunProgress::Host(request)) = progress else {
            panic!("the start function should park at the host call");
        };
        assert_eq!(request.token, 7);
        let progress = store.resume(Ok(Vec::new())).expect("resume");
        assert!(matches!(progress, RunProgress::Finished(_)));

        let seen = store.exported_func(instance, "seen").expect("seen export");
        let RunProgress::Finished(values) = store.start(instance, seen, &[]).expect("seen") else {
            panic!("seen parked");
        };
        assert!(matches!(values.as_slice(), [Value::I32(1)]));
    }

    /// Without a resume path the same module is refused, rather than run with a
    /// host the caller cannot answer.
    #[test]
    fn instantiate_refuses_a_host_call_during_start() {
        let module = host_calling_start_module();
        let mut store = Store::new();
        let tick = store.external_host(
            FuncType {
                params: Vec::new(),
                results: Vec::new(),
            },
            7,
        );
        let mut resolve = |_module: &str, _name: &str| Some(ExternVal::HostFunc(tick));
        let error = store
            .instantiate(&module, &mut resolve)
            .expect_err("instantiate should refuse a host call during start");
        assert!(matches!(error, InstantiateError::Unsupported(_)));
    }

    /// The host-reachability analysis cannot follow an indirect call, so a
    /// store that owns an external host must keep such a body interpreted. A
    /// compiled body would reach the host through the non-resumable runner and
    /// trap instead of parking the run.
    #[test]
    fn an_indirect_tail_call_reaches_a_host_from_a_resumable_run() {
        let bytes = wat::parse_str(
            r#"
            (module
              (import "env" "print" (func $print (param i32)))
              (table 1 funcref)
              (elem (i32.const 0) $target)
              (func $target (param i32) (call $print (local.get 0)))
              (func (export "go") (param i32)
                (return_call_indirect (param i32) (local.get 0) (i32.const 0))))
            "#,
        )
        .expect("wat");
        let module = crate::binary::decode(&bytes).expect("decode");
        let mut store = Store::new();
        let host = store.external_host(
            FuncType {
                params: vec![ValType::I32],
                results: Vec::new(),
            },
            9,
        );
        let mut resolve = |_module: &str, _name: &str| Some(ExternVal::HostFunc(host));
        let (instance, progress) = store
            .instantiate_deferred(&module, &mut resolve)
            .expect("instantiate");
        assert!(progress.is_none(), "the module has no start function");

        let go = store.exported_func(instance, "go").expect("go export");
        let progress = store.start(instance, go, &[Value::I32(7)]).expect("start");
        let RunProgress::Host(request) = progress else {
            panic!("the host call should park the run");
        };
        assert_eq!(request.token, 9);
        assert_eq!(request.args, vec![Value::I32(7)]);
        let progress = store.resume(Ok(Vec::new())).expect("resume");
        assert!(matches!(progress, RunProgress::Finished(_)));
    }

    /// Beside an external host, a `call_indirect` is judged from the table
    /// entries its declared type can actually call: Oniguruma's VM dispatches
    /// through a table whose host-reaching entries all have other types, and
    /// those bodies must stay compilable.
    #[cfg(feature = "compile")]
    #[test]
    fn a_type_filtered_indirect_call_compiles_beside_an_external_host() {
        let bytes = wat::parse_str(
            r#"
            (module
              (import "env" "print" (func $print (param i32)))
              (type $loud (func (param i32)))
              (type $add (func (param i32 i32) (result i32)))
              (table 2 funcref)
              (elem (i32.const 0) $loud $plain)
              (func $loud (param i32) (call $print (local.get 0)))
              (func $plain (param i32 i32) (result i32)
                (i32.add (local.get 0) (local.get 1)))
              (func (export "safe") (param i32 i32) (result i32)
                (local.get 0) (local.get 1) (i32.const 1)
                (call_indirect (type $add)))
              (func (export "unsafe") (param i32)
                (local.get 0) (i32.const 0) (call_indirect (type $loud))))
            "#,
        )
        .expect("wat");
        let module = crate::binary::decode(&bytes).expect("decode");
        let mut store = Store::new();
        let host = store.external_host(
            FuncType {
                params: vec![ValType::I32],
                results: Vec::new(),
            },
            9,
        );
        let mut resolve = |_module: &str, _name: &str| Some(ExternVal::HostFunc(host));
        let (instance, progress) = store
            .instantiate_deferred(&module, &mut resolve)
            .expect("instantiate");
        assert!(progress.is_none(), "the module has no start function");

        // Bodies: 0 `$loud`, 1 `$plain`, 2 `safe`, 3 `unsafe`.
        let (_, _, reasons) = store.compile_coverage();
        let held: Vec<usize> = reasons.iter().map(|(index, _)| *index).collect();
        assert!(held.contains(&0), "$loud calls the host directly: {held:?}");
        assert!(
            held.contains(&3),
            "unsafe's declared type matches $loud: {held:?}"
        );
        assert!(
            !held.contains(&2),
            "safe's declared type only matches $plain: {held:?}"
        );
        assert!(
            !held.contains(&1),
            "$plain never reaches the host: {held:?}"
        );

        let safe = store.exported_func(instance, "safe").expect("safe export");
        let result = store
            .invoke(instance, safe, &[Value::I32(2), Value::I32(3)])
            .expect("safe runs");
        assert!(matches!(result.as_slice(), [Value::I32(5)]));

        let unsafe_fn = store
            .exported_func(instance, "unsafe")
            .expect("unsafe export");
        let progress = store
            .start(instance, unsafe_fn, &[Value::I32(7)])
            .expect("start");
        let RunProgress::Host(request) = progress else {
            panic!("the unsafe dispatch must park at the host");
        };
        assert_eq!(request.token, 9);
        assert_eq!(request.args, vec![Value::I32(7)]);
        store.resume(Ok(Vec::new())).expect("resume");
    }

    /// A JS-API table write of a host-reaching function takes the cell out of
    /// the compiled indirect path and demotes the bodies already compiled
    /// against it; the next dispatch parks at the host instead of failing.
    #[cfg(feature = "compile")]
    #[test]
    fn storing_a_host_reaching_reference_demotes_compiled_indirect_bodies() {
        let dispatch_bytes = wat::parse_str(
            r#"
            (module
              (type $i (func (param i32) (result i32)))
              (table 1 funcref)
              (func (export "dispatch") (param i32) (result i32)
                (local.get 0) (i32.const 0) (call_indirect (type $i))))
            "#,
        )
        .expect("wat");
        let loud_bytes = wat::parse_str(
            r#"
            (module
              (import "env" "print" (func $print (param i32) (result i32)))
              (func (export "loud") (param i32) (result i32)
                (call $print (local.get 0))))
            "#,
        )
        .expect("wat");
        let dispatch_module = crate::binary::decode(&dispatch_bytes).expect("decode");
        let loud_module = crate::binary::decode(&loud_bytes).expect("decode");

        let mut store = Store::new();
        let (dispatcher, _) = store
            .instantiate_deferred(&dispatch_module, &mut |_, _| None)
            .expect("instantiate dispatcher");
        store.compile_coverage();
        assert_eq!(
            store.compiled_bodies(dispatcher),
            Some(1),
            "with no external host every body compiles"
        );

        let host = store.external_host(
            FuncType {
                params: vec![ValType::I32],
                results: vec![ValType::I32],
            },
            5,
        );
        let mut resolve = |_module: &str, _name: &str| Some(ExternVal::HostFunc(host));
        let (loud, _) = store
            .instantiate_deferred(&loud_module, &mut resolve)
            .expect("instantiate loud");
        let loud_fn = store.exported_func(loud, "loud").expect("loud export");
        store.compile_coverage();
        assert_eq!(
            store.compiled_bodies(loud),
            Some(0),
            "loud reaches the host directly"
        );
        assert_eq!(
            store.compiled_bodies(dispatcher),
            Some(1),
            "the external host alone does not demote the dispatcher"
        );

        // Table cell 0 is the dispatcher's only table in this fresh store.
        let reference = RefValue::Func(FuncAddr {
            instance: loud,
            index: loud_fn,
        });
        assert!(matches!(store.table_set(0, 0, reference), Some(Ok(()))));
        store.note_table_reference(0, reference);
        store.compile_coverage();
        assert_eq!(
            store.compiled_bodies(dispatcher),
            Some(0),
            "a host-reaching table entry demotes the compiled dispatch"
        );

        let dispatch = store
            .exported_func(dispatcher, "dispatch")
            .expect("dispatch export");
        let progress = store
            .start(dispatcher, dispatch, &[Value::I32(3)])
            .expect("start");
        let RunProgress::Host(request) = progress else {
            panic!("the demoted body must park at the host");
        };
        assert_eq!(request.token, 5);
        assert_eq!(request.args, vec![Value::I32(3)]);
        let progress = store.resume(Ok(vec![Value::I32(33)])).expect("resume");
        let RunProgress::Finished(results) = progress else {
            panic!("the host result finishes the run");
        };
        assert_eq!(results, vec![Value::I32(33)]);
    }

    /// A module whose code writes a table can be handed a host-reaching
    /// reference by the host later, so beside an external host its indirect
    /// calls stay interpreted even with a clean element segment.
    #[cfg(feature = "compile")]
    #[test]
    fn a_module_written_table_is_conservative_beside_an_external_host() {
        let bytes = wat::parse_str(
            r#"
            (module
              (import "env" "print" (func $print (param i32)))
              (type $h (func (param i32)))
              (table 1 funcref)
              (elem declare func $loud)
              (func $loud (type $h) (call $print (local.get 0)))
              (func (export "install")
                (table.set 0 (i32.const 0) (ref.func $loud)))
              (func (export "dispatch") (param i32)
                (local.get 0) (i32.const 0) (call_indirect (type $h))))
            "#,
        )
        .expect("wat");
        let module = crate::binary::decode(&bytes).expect("decode");
        let mut store = Store::new();
        let host = store.external_host(
            FuncType {
                params: vec![ValType::I32],
                results: Vec::new(),
            },
            4,
        );
        let mut resolve = |_module: &str, _name: &str| Some(ExternVal::HostFunc(host));
        let (instance, _) = store
            .instantiate_deferred(&module, &mut resolve)
            .expect("instantiate");

        // Bodies: 0 `$loud`, 1 `install`, 2 `dispatch`.
        let (_, _, reasons) = store.compile_coverage();
        let held: Vec<usize> = reasons.iter().map(|(index, _)| *index).collect();
        assert!(held.contains(&0), "$loud calls the host: {held:?}");
        assert!(
            held.contains(&2),
            "dispatch calls through a module-written table: {held:?}"
        );

        let install = store
            .exported_func(instance, "install")
            .expect("install export");
        store.invoke(instance, install, &[]).expect("install runs");
        let dispatch = store
            .exported_func(instance, "dispatch")
            .expect("dispatch export");
        let progress = store
            .start(instance, dispatch, &[Value::I32(4)])
            .expect("start");
        let RunProgress::Host(request) = progress else {
            panic!("the dispatch must park at the host");
        };
        assert_eq!(request.token, 4);
        assert_eq!(request.args, vec![Value::I32(4)]);
        store.resume(Ok(Vec::new())).expect("resume");
    }

    /// A synchronous host-call driver lets a compiled body call an external
    /// host function without leaving the native frame: the analysis stops
    /// holding bodies back and the driver's reply lands in the caller's
    /// slots.
    #[cfg(feature = "compile")]
    #[test]
    fn a_compiled_body_calls_an_external_host_synchronously() {
        fn double_driver(_context: u64, _token: u64, args: &[Value], out: &mut [Value]) -> bool {
            let Value::I32(value) = args[0] else {
                return false;
            };
            out[0] = Value::I32(value * 2);
            true
        }

        let bytes = wat::parse_str(
            r#"
            (module
              (import "env" "print" (func $print (param i32) (result i32)))
              (table 1 funcref)
              (elem (i32.const 0) $plain)
              (func $plain (param i32) (result i32) (call $print (local.get 0)))
              (func (export "run") (param i32) (result i32)
                (i32.add (call $print (local.get 0)) (i32.const 1)))
              (func (export "indirect") (param i32) (result i32)
                (local.get 0) (i32.const 0)
                (call_indirect (type 0))))
            "#,
        )
        .expect("wat");
        let module = crate::binary::decode(&bytes).expect("decode");
        let mut store = Store::new();
        store.set_host_call(Some(HostCall {
            context: 0,
            call: double_driver,
        }));
        let host = store.external_host(
            FuncType {
                params: vec![ValType::I32],
                results: vec![ValType::I32],
            },
            9,
        );
        let mut resolve = |_module: &str, _name: &str| Some(ExternVal::HostFunc(host));
        let (instance, _) = store
            .instantiate_deferred(&module, &mut resolve)
            .expect("instantiate");

        let (compiled, defined, reasons) = store.compile_coverage();
        assert_eq!(
            compiled, defined,
            "a driver unblocks every body: {reasons:?}"
        );

        let run = store.exported_func(instance, "run").expect("run export");
        let result = store
            .invoke(instance, run, &[Value::I32(3)])
            .expect("run succeeds");
        assert!(matches!(result.as_slice(), [Value::I32(7)]));

        let indirect = store
            .exported_func(instance, "indirect")
            .expect("indirect export");
        let result = store
            .invoke(instance, indirect, &[Value::I32(5)])
            .expect("indirect succeeds");
        assert!(matches!(result.as_slice(), [Value::I32(10)]));
    }

    /// A synchronous host call that fails with a parked exception is catchable
    /// by a compiled `try_table`, exactly like a wasm `throw`.
    #[cfg(feature = "compile")]
    #[test]
    fn a_synchronous_host_exception_is_catchable_in_compiled_code() {
        struct ThrowDriver {
            store: *mut Store,
            tag: usize,
            throwing: std::cell::Cell<bool>,
        }

        fn driver(context: u64, _token: u64, args: &[Value], out: &mut [Value]) -> bool {
            // SAFETY: the test owns the store and the driver for the whole
            // call; the engine re-derives its own references after this
            // returns.
            let driver = unsafe { &*(context as *const ThrowDriver) };
            if driver.throwing.get() {
                let store = unsafe { &mut *driver.store };
                let exn = store.new_exception(driver.tag, vec![Value::I32(5)]);
                store.park_exception(exn);
                return false;
            }
            out[0] = args[0];
            true
        }

        let bytes = wat::parse_str(
            r#"
            (module
              (import "env" "print" (func $print (param i32) (result i32)))
              (func (export "run") (param i32) (result i32)
                (block $h
                  (try_table (catch_all $h)
                    (drop (call $print (local.get 0)))
                    (return (i32.const 11)))
                  (unreachable))
                (i32.const 22)))
            "#,
        )
        .expect("wat");
        let module = crate::binary::decode(&bytes).expect("decode");
        let mut store = Store::new();
        let tag = store.tag(FuncType {
            params: vec![ValType::I32],
            results: Vec::new(),
        });
        let driver_state = ThrowDriver {
            store: &mut store as *mut Store,
            tag,
            throwing: std::cell::Cell::new(true),
        };
        store.set_host_call(Some(HostCall {
            context: &driver_state as *const ThrowDriver as u64,
            call: driver,
        }));
        let host = store.external_host(
            FuncType {
                params: vec![ValType::I32],
                results: vec![ValType::I32],
            },
            3,
        );
        let mut resolve = |_module: &str, _name: &str| Some(ExternVal::HostFunc(host));
        let (instance, _) = store
            .instantiate_deferred(&module, &mut resolve)
            .expect("instantiate");
        let run = store.exported_func(instance, "run").expect("run export");

        let result = store
            .invoke(instance, run, &[Value::I32(1)])
            .expect("the exception is caught");
        assert!(matches!(result.as_slice(), [Value::I32(22)]));

        // The compiled entry runs once (compiled bodies exercise the driver
        // synchronously); the interpreter path is covered separately.
        driver_state.throwing.set(false);
        let result = store
            .invoke(instance, run, &[Value::I32(1)])
            .expect("the host returns normally");
        assert!(matches!(result.as_slice(), [Value::I32(11)]));
    }

    /// With a synchronous host-call driver installed the interpreter calls an
    /// external host function in place too: the run finishes instead of
    /// parking at the host boundary, and a thrown exception unwinds through
    /// the interpreter's `try_table` catch. Without a driver the same module
    /// still parks (the resumable protocol the runtime's host loop drives).
    #[cfg(feature = "compile")]
    #[test]
    fn an_interpreted_body_calls_an_external_host_synchronously() {
        struct Driver {
            store: *mut Store,
            tag: usize,
            throwing: std::cell::Cell<bool>,
        }

        fn driver(context: u64, _token: u64, args: &[Value], out: &mut [Value]) -> bool {
            // SAFETY: the test owns the store and the driver state for the
            // whole call; the engine re-derives its own references after this
            // returns.
            let state = unsafe { &*(context as *const Driver) };
            if state.throwing.get() {
                let store = unsafe { &mut *state.store };
                let exn = store.new_exception(state.tag, vec![Value::I32(5)]);
                store.park_exception(exn);
                return false;
            }
            let Value::I32(value) = args[0] else {
                return false;
            };
            out[0] = Value::I32(value * 2);
            true
        }

        let bytes = wat::parse_str(
            r#"
            (module
              (import "env" "print" (func $print (param i32) (result i32)))
              (func (export "run") (param i32) (result i32)
                (call $print (local.get 0)))
              (func (export "guarded") (param i32) (result i32)
                (block $h
                  (try_table (catch_all $h)
                    (drop (call $print (local.get 0)))
                    (return (i32.const 11)))
                  (unreachable))
                (i32.const 22)))
            "#,
        )
        .expect("wat");
        let module = crate::binary::decode(&bytes).expect("decode");
        let mut store = Store::new();
        let tag = store.tag(FuncType {
            params: vec![ValType::I32],
            results: Vec::new(),
        });
        let host = store.external_host(
            FuncType {
                params: vec![ValType::I32],
                results: vec![ValType::I32],
            },
            4,
        );
        let mut resolve = |_module: &str, _name: &str| Some(ExternVal::HostFunc(host));
        let (instance, _) = store
            .instantiate_deferred(&module, &mut resolve)
            .expect("instantiate");
        let run = store.exported_func(instance, "run").expect("run export");
        let guarded = store
            .exported_func(instance, "guarded")
            .expect("guarded export");

        // No driver yet: the interpreter parks at the host boundary.
        let parked = store.start(instance, run, &[Value::I32(3)]).expect("parks");
        assert!(
            matches!(parked, RunProgress::Host(_)),
            "parks without a driver"
        );
        assert!(store.abandon());

        // Interpreter-forced store with a driver: the host runs in place.
        store.set_compile(false);
        let state = Driver {
            store: &mut store as *mut Store,
            tag,
            throwing: std::cell::Cell::new(false),
        };
        store.set_host_call(Some(HostCall {
            context: &state as *const Driver as u64,
            call: driver,
        }));

        let progress = store
            .start(instance, run, &[Value::I32(3)])
            .expect("finishes");
        match progress {
            RunProgress::Finished(values) => {
                assert!(matches!(values.as_slice(), [Value::I32(6)]), "doubled");
            }
            RunProgress::Host(_) => panic!("a driver must not park the run"),
        }

        state.throwing.set(true);
        let progress = store
            .start(instance, guarded, &[Value::I32(1)])
            .expect("the exception is caught");
        match progress {
            RunProgress::Finished(values) => {
                assert!(matches!(values.as_slice(), [Value::I32(22)]), "caught");
            }
            RunProgress::Host(_) => panic!("a driver must not park the run"),
        }
        state.throwing.set(false);
        let progress = store
            .start(instance, guarded, &[Value::I32(1)])
            .expect("host returns");
        match progress {
            RunProgress::Finished(values) => {
                assert!(matches!(values.as_slice(), [Value::I32(11)]), "no throw");
            }
            RunProgress::Host(_) => panic!("a driver must not park the run"),
        }
    }

    /// Run an export of a legacy exception-handling module and return its
    /// result (or `Err("exception")` when a wasm exception escapes). The body
    /// is decoded and validated through the normal pipeline — the legacy
    /// instructions are rewritten into `try_table` form at decode — and run
    /// on both engines when the compiler is built in, which must agree.
    fn legacy_outcome(wat: &str, export: &str) -> Result<Vec<Value>, String> {
        let bytes = wat::parse_str(wat).expect("wat");
        let module = crate::binary::decode(&bytes).expect("decode");
        crate::valid::validate(&module).expect("validate");
        let invoke = |compiled: bool| -> Result<Vec<Value>, String> {
            let mut store = Store::new();
            #[cfg(feature = "compile")]
            store.set_compile(compiled);
            #[cfg(not(feature = "compile"))]
            let _ = compiled;
            let mut resolve = |_module: &str, _name: &str| None;
            let (instance, _) = store
                .instantiate_deferred(&module, &mut resolve)
                .expect("instantiate");
            let function = store.exported_func(instance, export).expect("export");
            match store.invoke(instance, function, &[]) {
                Ok(values) => Ok(values),
                Err(ExecFail::Exception(_)) => Err("exception".to_string()),
                Err(other) => Err(format!("{other:?}")),
            }
        };
        let interpreted = invoke(false)?;
        #[cfg(feature = "compile")]
        {
            let compiled = invoke(true)?;
            assert_eq!(compiled, interpreted, "compiled and interpreted disagree");
        }
        Ok(interpreted)
    }

    const LEGACY_TAG: &str = "(tag $e (param i32))";

    #[test]
    fn legacy_try_catch_all_runs_the_handler() {
        let module = format!(
            r#"
            (module
              {LEGACY_TAG}
              (func (export "caught") (result i32)
                try (result i32)
                  i32.const 7
                  throw $e
                catch_all
                  i32.const 42
                end)
              (func (export "fell_through") (result i32)
                try (result i32)
                  i32.const 3
                catch_all
                  i32.const 4
                end))
            "#
        );
        assert_eq!(legacy_outcome(&module, "caught"), Ok(vec![Value::I32(42)]));
        assert_eq!(
            legacy_outcome(&module, "fell_through"),
            Ok(vec![Value::I32(3)])
        );
    }

    #[test]
    fn legacy_try_catch_delivers_the_tag_payload() {
        let module = format!(
            r#"
            (module
              {LEGACY_TAG}
              (func (export "payload") (result i32)
                try (result i32)
                  i32.const 5
                  throw $e
                catch $e
                end))
            "#
        );
        assert_eq!(legacy_outcome(&module, "payload"), Ok(vec![Value::I32(5)]));
    }

    #[test]
    fn legacy_rethrow_reaches_the_enclosing_catch() {
        // `rethrow 0` re-raises the exception of the catch clause it sits in;
        // `rethrow 1` re-raises the one caught by the next enclosing try (the
        // handler's own nested try is the label at depth 0 there).
        let module = format!(
            r#"
            (module
              {LEGACY_TAG}
              (func (export "one") (result i32)
                try (result i32)
                  try (result i32)
                    i32.const 9
                    throw $e
                  catch_all
                    rethrow 0
                  end
                catch $e
                end)
              (func (export "outer") (result i32)
                try (result i32)
                  try (result i32)
                    i32.const 8
                    throw $e
                  catch_all
                    try
                      i32.const 0
                      throw $e
                    catch_all
                      rethrow 1
                    end
                    unreachable
                  end
                catch $e
                end))
            "#
        );
        assert_eq!(legacy_outcome(&module, "one"), Ok(vec![Value::I32(9)]));
        assert_eq!(legacy_outcome(&module, "outer"), Ok(vec![Value::I32(8)]));
    }

    #[test]
    fn legacy_br_to_the_try_label_skips_the_handler() {
        let module = format!(
            r#"
            (module
              {LEGACY_TAG}
              (func (export "br") (result i32)
                try (result i32)
                  i32.const 8
                  br 0
                catch_all
                  i32.const 0
                end))
            "#
        );
        assert_eq!(legacy_outcome(&module, "br"), Ok(vec![Value::I32(8)]));
    }

    #[test]
    fn legacy_delegate_to_an_enclosing_try_uses_its_catch() {
        let module = format!(
            r#"
            (module
              {LEGACY_TAG}
              (func (export "del") (result i32)
                try (result i32)
                  try
                    i32.const 4
                    throw $e
                  delegate 0
                  i32.const 0
                catch $e
                end))
            "#
        );
        assert_eq!(legacy_outcome(&module, "del"), Ok(vec![Value::I32(4)]));
    }

    #[test]
    fn legacy_delegate_skips_catches_it_names_past() {
        // `delegate 2` names the block outside the try: the enclosing catch is
        // inside that block, so the exception bypasses it and escapes the
        // function; `delegate 1` names the function label itself.
        let module = format!(
            r#"
            (module
              {LEGACY_TAG}
              (func (export "block") (result i32)
                block
                  try
                    block
                      try
                        i32.const 4
                        throw $e
                      delegate 2
                    end
                    i32.const 99
                    drop
                  catch $e
                    drop
                    i32.const 4
                    return
                  end
                end
                i32.const 5)
              (func (export "function") (result i32)
                try (result i32)
                  try
                    i32.const 4
                    throw $e
                  delegate 1
                  i32.const 0
                catch $e
                end))
            "#
        );
        assert_eq!(
            legacy_outcome(&module, "block"),
            Err("exception".to_string())
        );
        assert_eq!(
            legacy_outcome(&module, "function"),
            Err("exception".to_string())
        );
    }

    /// A legacy module with no handlers at all still translates: a clause-less
    /// `try` is a block with a label, and a delegated try whose target is the
    /// function label still returns normally when nothing throws.
    #[test]
    fn legacy_try_without_clauses_is_a_block() {
        let module = format!(
            r#"
            (module
              {LEGACY_TAG}
              (func (export "plain") (result i32)
                try (result i32)
                  i32.const 21
                end)
              (func (export "delegated") (result i32)
                try (result i32)
                  try
                    nop
                  delegate 1
                  i32.const 6
                catch_all
                  i32.const 0
                end))
            "#
        );
        assert_eq!(legacy_outcome(&module, "plain"), Ok(vec![Value::I32(21)]));
        assert_eq!(
            legacy_outcome(&module, "delegated"),
            Ok(vec![Value::I32(6)])
        );
    }

    /// A compiled `try_table catch_all_ref` delivers the exception reference
    /// itself (its tag — and so its payload width — is unknown to the lowering,
    /// so the payload slot must not be mistaken for the reference), and
    /// `throw_ref` re-raises the same exception: the tag and payload survive.
    #[cfg(feature = "compile")]
    #[test]
    fn a_compiled_catch_all_ref_rethrows_the_same_exception() {
        let bytes = wat::parse_str(
            r#"
            (module
              (tag $tag (export "tag") (param i32))
              (func (export "run")
                (block $outer
                  (block $inner (result exnref)
                    (try_table (catch_all_ref $inner)
                      (i32.const 42)
                      (throw $tag))
                    (unreachable))
                  (throw_ref))))
            "#,
        )
        .expect("wat");
        let module = crate::binary::decode(&bytes).expect("decode");
        let mut store = Store::new();
        let mut resolve = |_module: &str, _name: &str| None;
        let (instance, _) = store
            .instantiate_deferred(&module, &mut resolve)
            .expect("instantiate");
        let tag_cell = match store.export(instance, "tag") {
            Some(ExternVal::Tag(cell)) => cell,
            other => panic!("tag export: {other:?}"),
        };
        let run = store.exported_func(instance, "run").expect("run export");
        let failure = store
            .invoke(instance, run, &[])
            .expect_err("the rethrown exception escapes");
        assert_eq!(
            store.compiled_bodies(instance),
            Some(1),
            "the body runs compiled"
        );
        match failure {
            ExecFail::Exception(exn) => {
                assert_eq!(store.exception_tag(exn), Some(tag_cell));
                assert_eq!(store.exception_args(exn), Some(vec![Value::I32(42)]));
            }
            other => panic!("expected the rethrown exception, got {other:?}"),
        }
    }

    /// A host function re-exported by a module runs through the installed
    /// driver as a top-level call target (no wasm frame at all).
    #[test]
    fn a_top_level_external_host_target_runs_through_the_driver() {
        fn double_driver(_context: u64, _token: u64, args: &[Value], out: &mut [Value]) -> bool {
            let Value::I32(value) = args[0] else {
                return false;
            };
            out[0] = Value::I32(value * 2);
            true
        }

        let bytes = wat::parse_str(
            r#"
            (module
              (import "env" "print" (func $print (param i32) (result i32)))
              (export "print" (func $print)))
            "#,
        )
        .expect("wat");
        let module = crate::binary::decode(&bytes).expect("decode");
        let mut store = Store::new();
        store.set_host_call(Some(HostCall {
            context: 0,
            call: double_driver,
        }));
        let host = store.external_host(
            FuncType {
                params: vec![ValType::I32],
                results: vec![ValType::I32],
            },
            1,
        );
        let mut resolve = |_module: &str, _name: &str| Some(ExternVal::HostFunc(host));
        let (instance, _) = store
            .instantiate_deferred(&module, &mut resolve)
            .expect("instantiate");
        let print = store
            .exported_func(instance, "print")
            .expect("print export");
        let progress = store
            .start(instance, print, &[Value::I32(4)])
            .expect("finishes");
        match progress {
            RunProgress::Finished(values) => {
                assert!(matches!(values.as_slice(), [Value::I32(8)]), "doubled");
            }
            RunProgress::Host(_) => panic!("a driver must not park the run"),
        }
    }
}
