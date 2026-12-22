//! The Vm-side JIT integration: the hook the `jit` crate installs, the
//! slow-path helper table that routes the compiled code's fallbacks back
//! into the interpreter's machinery, and the per-call context those helpers
//! operate on.
//!
//! The dependency direction is one-way (`jit` depends on `runtime`), so the
//! hook is a runtime-owned registry of function pointers: the `jit` crate
//! installs a compiled-body cache (see `jit::JitCache`) and the runtime's
//! leaf-call path (`Vm::run_jit_leaf`, in `ir.rs`) consults it before
//! interpreting a certified body.
//!
//! # ABI contracts
//!
//! - **Entry**: `extern "C" fn(frame, stack, ctx) -> u64` — `frame` points
//!   at the body's frame slots, `stack` at one-past-the-frame (the compiled
//!   body pushes above it), `ctx` at the per-call [`JitCallContext`]. The
//!   return value is the completion value's bits.
//! - **Error signaling**: the context's first byte (`pending`, offset 0) is
//!   the JIT's error flag — after every slow-path helper call the compiled
//!   code loads it and, when set, jumps to its error exit (returning
//!   `undefined`); the runtime converts the pending [`JsError`] to an `Err`.
//!   This keeps the compiled body from executing any further side effect
//!   after a throwing slow path.
//! - **Slow paths**: [`JitSlowPaths`] is `#[repr(C)]` with the same field
//!   order as `jit::JitHelpers` (each field a function pointer), so the
//!   `jit` crate can convert the table without a runtime dependency.

use std::os::raw::c_void;

use crux::Value;
use crux::value::ValueKind;
use syntax::ast::{AssignOp, BinaryOp, UnaryOp, UpdateOp};

use crate::agent::Agent;
use crate::context::ReferenceBase;
use crate::env::EnvRecord;
use crate::frame::Frame;
use crate::ir::{
    Activation, Builder, CompiledBody, EnvStack, INTRINSIC_COUNT, MEMBER_CELLS, MemberValueCell,
    PropertyKeyName, ScopeInfo, Vm,
};
use crux::error::{ErrorKind, JsError};

/// The compiled entry ABI (mirrors `jit::JitEntry`; all arguments are
/// pointers, so the `*mut u64`/`*mut c_void` spelling difference is
/// ABI-invisible).
pub type JitEntry =
    unsafe extern "C" fn(frame: *mut c_void, stack: *mut c_void, ctx: *mut c_void) -> u64;

/// Reinterpret a stored code-entry word (a `usize` the JIT widened to `u64`)
/// as a [`JitEntry`]. Going through `usize` keeps the cast size-matched on
/// every target: a function pointer is 32 bits on wasm32, so a direct `u64`
/// transmute would not compile. The JIT hook itself is native-only, but this
/// module and its interpreter references compile for wasm32 too.
fn entry_from_word(word: u64) -> JitEntry {
    // SAFETY: callers pass only a word the JIT wrote from a real entry
    // (`JitCompiledInfo::entry as u64`); `usize` and a function pointer are
    // both pointer-sized, so the transmute is exact.
    unsafe { std::mem::transmute::<usize, JitEntry>(word as usize) }
}

/// The per-body compiled-code metadata the cache returns on a hit (mirrors
/// `jit::JitCompiledInfo` — `#[repr(C)]`, layout-identical).
#[repr(C)]
#[derive(Clone, Copy)]
pub struct JitCompiledInfo {
    /// The entry point (cast to `usize`).
    pub entry: usize,
    /// The body's maximum value-stack depth above the frame, in slots — the
    /// JIT's working area size.
    pub stack_usage: usize,
    /// Whether the compiled code can return `DISPATCH_DEOPT` (a speculation
    /// guard). Such a body must NOT be inlined by a compiled caller — the
    /// caller's machine code has no deopt path, so a deopt would surface as a
    /// bogus value. The inline lanes (`leaf_call_probe`, `certified_verdict`,
    /// the self-call path) refuse a body with this set and fall back to a
    /// runtime-driven lane that can resume.
    pub deopts: bool,
}

/// The registry the `jit` crate populates (see `jit::install`).
#[derive(Clone, Copy)]
pub struct JitHook {
    /// The installed cache (owned by the installer; freed by `drop_cache`).
    pub cache: *mut c_void,
    /// Look up (and compile on first use) a body. `body` points at the
    /// caller's `Rc<CompiledBody>`; `in_flight` is true while another
    /// compiled body is executing, so the cache must not evict (a running
    /// frame's entry pointer stays live). Returns a `JitCompiledInfo`
    /// pointer, or null when the body is not JIT-compilable.
    pub lookup: unsafe extern "C" fn(
        cache: *mut c_void,
        body: *const c_void,
        in_flight: bool,
    ) -> *const c_void,
    /// Free the cache (called by the Agent's drop).
    pub drop_cache: unsafe extern "C" fn(cache: *mut c_void),
    /// The slow-path helper table.
    pub helpers: *const JitSlowPaths,
}

/// The M4-A core-JIT hook: a separate bridge because the core cache is keyed by
/// the lowered [`CoreBody`](crate::ir::CoreBody), not the `Step`-indexed
/// `CompiledBody::jit_info`. It shares the installed `JitCache` allocation with
/// [`JitHook`] (whose `drop_cache` owns the free) and the same helper table.
#[derive(Clone, Copy)]
pub struct CoreJitHook {
    /// The installed cache (owned by `JitHook::drop_cache`).
    pub cache: *mut c_void,
    /// Look up (and compile on first entry) a lowered core body. `core` points
    /// at the caller's `Rc<CoreBody>`; `body` at the live `CompiledBody` (the
    /// compile reads its scope/layout, and the cache does not retain it).
    pub lookup_core: unsafe extern "C" fn(
        cache: *mut c_void,
        core: *const c_void,
        body: *const c_void,
        in_flight: bool,
    ) -> *const c_void,
    /// The slow-path helper table (shared with [`JitHook::helpers`]).
    pub helpers: *const JitSlowPaths,
}

/// The per-call leaf-inline descriptor the compiled `CallFast`/`CallFastSlot`
/// probe writes (Cut 37): the machine code reads the leaf's entry and frame
/// layout from here after the probe accepts, then calls the entry directly
/// in the caller's working buffer. `#[repr(C)]` so the compiled code reads
/// the fields at fixed offsets (`offset_of!`).
#[repr(C)]
#[derive(Clone, Copy)]
pub struct LeafInlineInfo {
    /// The leaf's JIT entry (0 = the probe rejected the call site).
    pub entry: u64,
    /// The leaf's maximum value-stack depth above its frame, in slots.
    pub stack_usage: u64,
    /// The leaf's frame size (params + vars + TDZ slots).
    pub frame_size: u32,
    /// The leaf's parameter count.
    pub arity: u32,
    /// G14: the leaf's `this` slot, or [`NO_THIS_SLOT`] when it has none.
    pub this_slot: u32,
    /// G14: whether the leaf is strict (its `this` binding keeps the
    /// receiver, so no nullish→global coercion applies).
    pub strict: u32,
    /// G14: per-slot TDZ bits for slots `0..min(frame_size, 64)` — a set bit
    /// means the slot starts `uninitialized`, else `undefined`. Slots at or
    /// above 64 are described only by `fill_ok`.
    pub tdz_mask: u64,
    /// G14: 1 when `tdz_mask` covers the whole frame, so the compiled hit
    /// path can rebuild it from this record alone. 0 for a frame wider than
    /// the mask, which keeps the hit path on the full probe (its verdict is
    /// still valid — only the descriptor is truncated).
    pub fill_ok: u32,
    /// G13: 1 when the leaf reads its environment (context or per-iteration
    /// slots), so the compiled hit path cannot call it in-frame — the
    /// `body_context`/`lexical_env` swap has to span the call. The site takes
    /// the env lane instead.
    pub uses_env: u32,
    /// G13: 1 when the leaf reads a per-iteration binding, so the lane swaps
    /// `lexical_env` as well as `body_context` (`CompiledBody::leaf_needs_env`).
    pub needs_env: u32,
}

impl LeafInlineInfo {
    /// An empty descriptor: entry 0 makes the compiled code fall back to
    /// `call_slow`.
    pub const fn empty() -> Self {
        Self {
            entry: 0,
            stack_usage: 0,
            frame_size: 0,
            arity: 0,
            this_slot: NO_THIS_SLOT,
            strict: 0,
            tdz_mask: 0,
            fill_ok: 0,
            uses_env: 0,
            needs_env: 0,
        }
    }
}

/// C1: the per-callee certified-callee descriptor the probe writes when the
/// LEAF verdict refuses a callee that is a certified (non-leaf) body. The
/// compiled call site reads it to run the callee through `certified_call`
/// without re-deriving what is a pure function of the callee — the
/// `ecma_functions` lookup, `certified_callee_eligible()` and
/// `global_reads_are_unshadowed` — on every visit. `#[repr(C)]`, all scalar
/// fields, so the compiled code reads them at fixed offsets.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct CertifiedInlineInfo {
    /// The callee's compiled entry (0 = the callee is not a certified-lane
    /// target, so the site falls back to `call_slow`).
    pub entry: u64,
    /// The callee's maximum value-stack depth above its frame, in slots.
    pub stack_usage: u64,
    /// Frame-fill descriptor, mirroring [`LeafInlineInfo`]'s.
    pub frame_size: u32,
    pub arity: u32,
    pub this_slot: u32,
    pub strict: u32,
    pub tdz_mask: u64,
    /// 1 when `tdz_mask` covers the whole frame; 0 keeps the site on
    /// `call_slow` (the fill cannot be rebuilt from a truncated mask).
    pub fill_ok: u32,
    /// `Vm::global_reads_are_unshadowed(environment, ident_names)` at probe
    /// time — a chain walk the lane would otherwise repeat per call.
    pub globals_unshadowed: u32,
    /// Whether the callee body has a `CallApply`/intrinsic site, so the lane
    /// can skip `call_apply_intrinsic_bits`/`intrinsic_bits` when absent.
    pub has_call_apply: u32,
    pub has_call_intrinsic: u32,
    /// `CompiledBody::self_call_eligible` at probe time: whether the callee may
    /// run a *self*-call through `self_call_inline`, which assumes the frame has
    /// no `this`/`arguments` slot. A lane run's nested context enables that path
    /// for the callee it installs, so it must not inherit the caller's answer.
    pub self_ok: u32,
    /// The callee's unique function id. The record's box-address identity
    /// (`callee_payload`/`callee_hi`) is unsound on its own for a POSITIVE
    /// cached verdict: a swept callee's box can be recycled by a different
    /// closure, and the address then matches while the descriptor is another
    /// body's. The leaf lane tolerates that (its stale verdicts are
    /// rejections); the certified lane must re-check the id, which the lane
    /// already resolves for the `ecma_functions` lookup.
    pub callee_id: u64,
    /// The callee body's site id at probe time.
    pub body_site: u64,
}

impl CertifiedInlineInfo {
    /// An empty descriptor: entry 0 makes the compiled code fall back to
    /// `call_slow`.
    pub const fn empty() -> Self {
        Self {
            entry: 0,
            stack_usage: 0,
            frame_size: 0,
            arity: 0,
            this_slot: NO_THIS_SLOT,
            strict: 0,
            tdz_mask: 0,
            fill_ok: 0,
            globals_unshadowed: 0,
            has_call_apply: 0,
            has_call_intrinsic: 0,
            self_ok: 0,
            callee_id: 0,
            body_site: 0,
        }
    }
}

/// S3-A: the compiled body a record's certified verdict was derived from,
/// cached in [`Agent::certified_bodies`](crate::agent::Agent) keyed by the
/// record slot. The lane reads it to skip the per-call `ecma_functions`
/// lookup and its `Rc` clone; the clone it hands out is what keeps the body
/// alive across the nested frame (the lane allocates, and the GC may run
/// while the body executes). `callee_id` is monotonic and never reused, so a
/// recycled box cannot present the pair a stale entry holds.
///
/// The `environment` is stored here too: a closure's [[Environment]] is
/// immutable, and `callee_id` names exactly one closure, so the entry's
/// environment is correct for any visit whose callee carries that id. (The
/// leaf lane cannot cache it — its records key on the shared `body_site` —
/// which is why its env lane re-reads the box.) The closure's edge (or the
/// realm's `global_env`) roots the box, so holding the handle adds no rooting
/// obligation of its own.
#[derive(Debug, Clone)]
pub struct CertifiedBodyEntry {
    pub callee_id: u64,
    pub body_site: u64,
    pub body: std::rc::Rc<CompiledBody>,
    pub environment: crate::env::EnvRef,
    /// The callee's realm global object, cached so a warm call does not decode
    /// `ctx.global_bits` per call. The realm roots the object, so holding the
    /// handle adds no rooting obligation of its own.
    pub global: crux::handle::Handle<crux::object::JsObject>,
}

/// S3-A: a certified verdict together with the body it was derived from, so a
/// caller can publish both to the record and the side table in one step and
/// the two can never disagree about which body a slot's descriptor names.
struct CertifiedVerdict {
    info: CertifiedInlineInfo,
    body: Option<std::rc::Rc<CompiledBody>>,
    /// The refusal may clear once the callee compiles (a core-JIT body still
    /// deferred by work admission, or one that will rebuild guard-free after
    /// its first deopt). The probe must not cache this as a stable rejection.
    transient: bool,
}

impl CertifiedVerdict {
    fn empty() -> Self {
        Self {
            info: CertifiedInlineInfo::empty(),
            body: None,
            transient: false,
        }
    }

    fn transient_empty() -> Self {
        Self {
            info: CertifiedInlineInfo::empty(),
            body: None,
            transient: true,
        }
    }
}

/// Publish `verdict` to the slot's leaf record and the certified-body side
/// table together. A verdict with no compiled body, or a callee whose
/// environment cannot be resolved, publishes no side entry — the lane then
/// falls back to the `ecma_functions` lookup rather than risk a wrong body.
fn store_certified(
    agent: &Agent,
    bodies: &std::cell::RefCell<Vec<Option<CertifiedBodyEntry>>>,
    record: &mut LeafCallRecord,
    slot: usize,
    verdict: CertifiedVerdict,
    environment: Option<crate::env::EnvRef>,
) {
    record.certified = verdict.info;
    if record.certified.entry != 0 {
        note_core_lane_probe(1);
    }
    let global = agent.current_realm().ok().map(|realm| realm.global_object);
    let entry = match (verdict.body, environment, global) {
        (Some(body), Some(environment), Some(global)) => Some(CertifiedBodyEntry {
            callee_id: verdict.info.callee_id,
            body_site: verdict.info.body_site,
            body,
            environment,
            global,
        }),
        _ => None,
    };
    if let Some(cell) = bodies.borrow_mut().get_mut(slot) {
        *cell = entry;
    }
}

/// S3-A: the record-owned body, live environment and realm global for
/// `function`, when the fresh descriptor and the side entry both still name it.
/// Returns a clone of the cached `Rc` plus the entry's environment and global.
#[inline]
fn certified_body_for(
    agent: &Agent,
    id: u64,
    site: u64,
    slot: usize,
    info: &CertifiedInlineInfo,
) -> Option<(
    std::rc::Rc<CompiledBody>,
    crate::env::EnvRef,
    crux::handle::Handle<crux::object::JsObject>,
)> {
    // `callee_id` is the discriminator the site alone cannot supply: a swept
    // box recycled by another closure can present the same `body_site`.
    if info.entry == 0 || info.callee_id != id || info.body_site != site {
        return None;
    }
    let bodies = agent.certified_bodies.borrow();
    let entry = bodies.get(slot)?.as_ref()?;
    if entry.callee_id != id || entry.body_site != site {
        return None;
    }
    Some((
        std::rc::Rc::clone(&entry.body),
        entry.environment,
        entry.global,
    ))
}

/// S3-A: the full callee resolution the lane needs from the side table — the
/// body plus the cached environment, strictness and global object — or `None`
/// to fall back to the `ecma_functions` lookup. Every refusal here is a
/// fallback, never a lane abandonment.
#[inline]
fn resolve_cached_callee(
    agent: &Agent,
    id: u64,
    site: u64,
    info: &CertifiedInlineInfo,
    stats_on: bool,
) -> Option<(
    std::rc::Rc<CompiledBody>,
    crate::env::EnvRef,
    bool,
    crux::handle::Handle<crux::object::JsObject>,
)> {
    // The lane substitutes the caller's global object for the callee's, which
    // is only the same object when one realm exists (the gate every record
    // probe runs).
    if !agent.cached_body || agent.realm_count.get() != 1 {
        return None;
    }
    let slot = leaf_record_slot(site) & (LEAF_CALL_RECORDS - 1);
    let resolved = certified_body_for(agent, id, site, slot, info);
    if stats_on {
        lane_stats::note_cached(resolved.is_some());
    }
    let (body, environment, global) = resolved?;
    Some((body, environment, info.strict != 0, global))
}

/// The live closure's [[Environment]] as an `EnvRef`. The box elides the edge
/// (stores 0) when the closure's [[Environment]] is its realm's global
/// environment (`register_function`), so reconstruct that from the single
/// realm; a multi-realm run declines.
fn callee_environment(
    agent: &Agent,
    function: &crux::function::Function,
) -> Option<crate::env::EnvRef> {
    let addr = function.environment_addr();
    if addr != 0 {
        // SAFETY: the word names the box's live [[Environment]] edge — the
        // callee handle keeps the closure and the edge keeps the environment,
        // and it was registered from an `EnvRef`, so the payload is an
        // `EnvRecord`.
        return unsafe { crux::heap::GcAny::from_addr(addr).cast::<EnvRecord>() };
    }
    if agent.realm_count.get() != 1 {
        return None;
    }
    // The realm's global environment is fixed for the life of a single-realm
    // agent, so cache the handle rather than re-read the running context on
    // every call whose closure box elided the edge.
    if let Some(environment) = agent.realm_global_env.get() {
        return Some(environment);
    }
    let environment = agent.current_realm().ok()?.global_env;
    agent.realm_global_env.set(Some(environment));
    Some(environment)
}

/// G14: the `this_slot` sentinel for a leaf with no `this` slot, and the
/// widest frame the record's `tdz_mask` can describe.
pub const NO_THIS_SLOT: u32 = u32::MAX;
const TDZ_MASK_SLOTS: usize = u64::BITS as usize;

/// The per-callee leaf-call record (Cut 39, G15): the compiled `CallFast`/
/// `CallFastSlot` sites reuse the probe helper's verdict instead of calling it
/// every visit. The record is keyed by the CALLEE, not the call site — the
/// verdict (the leaf's entry and its frame layout) is a pure function of the
/// callee's compiled body, so one record serves every site that calls it, and
/// a megamorphic site (many callees through one call step) holds one record
/// per callee instead of thrashing a handful of slots.
///
/// The table lives on the `Agent` (see `JitCallContext::leaf_records`) rather
/// than inline in the per-run context: a context is created once per JIT run
/// — including the hot leaf path — so an inline table makes every run pay its
/// memset. The machine code trusts a record only when ALL of: its `code_gen`
/// matches the running context's `leaf_gen` (the shared table outlives a run,
/// and a run whose start could have evicted compiled code must re-probe rather
/// than jump to a freed entry), the ctx's LIVE `leaf_epoch` still equals
/// `epoch` (no slow-path helper that can re-enter the interpreter has run
/// since the probe), and the callee's NaN-box upper bits + payload match
/// `callee_hi`/`callee_payload` — together all 64 value bits, so the identity
/// check is exact. The probe fills `leaf_inline`; a zero `entry` caches a
/// rejection (the site falls back to `call_slow`). `#[repr(C)]` with
/// all-scalar fields: the compiled code reads the fields at fixed offsets
/// (`offset_of!`).
#[repr(C)]
#[derive(Clone, Copy)]
pub struct LeafCallRecord {
    /// The callee's `bits & PAYLOAD_MASK` (the box address >> 4) at probe time.
    pub callee_payload: u64,
    /// The callee's compiled-body site id. The record's KEY: a hit means the
    /// live callee's BODY is the one described here. The identity fields above
    /// gate the lanes that may use per-closure facts.
    pub body_site: u64,
    /// The probe's verdict (see `LeafInlineInfo`).
    pub leaf_inline: LeafInlineInfo,
    /// C1: the probe's certified-callee verdict (see `CertifiedInlineInfo`),
    /// filled when the leaf verdict refuses. Unused by the leaf lanes.
    pub certified: CertifiedInlineInfo,
    /// The leaf-eligibility epoch at probe time (see `JitCallContext::leaf_epoch`).
    pub epoch: u32,
    /// The code generation at probe time (see `JitCallContext::leaf_gen`).
    pub code_gen: u32,
    /// The callee's `bits >> 44` (the NaN-box prefix + tag) at probe time.
    /// `u32::MAX` — impossible for a real value — marks an empty record, so an
    /// unwritten slot never matches.
    pub callee_hi: u32,
}

impl LeafCallRecord {
    /// An empty record: `callee_hi` is impossible, so the first visit probes.
    pub const fn empty() -> Self {
        Self {
            callee_payload: 0,
            body_site: u64::MAX,
            leaf_inline: LeafInlineInfo::empty(),
            certified: CertifiedInlineInfo::empty(),
            epoch: 0,
            code_gen: 0,
            callee_hi: u32::MAX,
        }
    }
}

/// G15: the number of direct-mapped `LeafCallRecord`s in the agent's table
/// (see `JitCallContext::leaf_records`). Sized so a megamorphic call site —
/// many callees through one call step — can hold one record per callee. A
/// collision (two callees, one slot) is only a re-probe: the exact identity
/// check still gates every reuse.
pub const LEAF_CALL_RECORDS: usize = 256;

/// The bit position [`leaf_record_slot`] shifts the callee hash down to
/// [`LEAF_CALL_RECORDS`] slots — the table size in bits. The machine code
/// (`emit_leaf_record_slot`) and the runtime share this constant, so keep
/// them in lockstep.
pub const LEAF_CALL_RECORD_SHIFT: u32 = 56;

const _: () = assert!(LEAF_CALL_RECORDS == 1 << (u64::BITS - LEAF_CALL_RECORD_SHIFT));

/// G15: the direct-mapped slot for `callee` in the agent's record table — a
/// multiplicative hash of the full NaN-boxed value taking the HIGH bits. The
/// payload is the box address >> 4, so consecutive allocations differ only in
/// the LOW bits; a low-bit fold (`>> 4`, `>> 16`, `>> 28`, or `& mask` on the
/// payload) collapsed a run of closures onto a handful of slots. Multiplying
/// by the golden ratio spreads any allocation stride across the whole table.
/// The machine code computes the same fold in `emit_leaf_record_slot`, and
/// `the_emitter_and_runtime_leaf_record_slots_agree` pins the two together:
/// a divergence is SILENT (the verdict is written to one slot and read from
/// another, so the site simply never inlines).
#[inline]
pub fn leaf_record_slot(site: u64) -> usize {
    (site.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> LEAF_CALL_RECORD_SHIFT) as usize
}

/// The body site of a callee value: 0 for anything that is not a function box.
pub fn callee_body_site(callee: u64) -> u64 {
    match Value::from_bits(callee).kind() {
        ValueKind::Function(function) => function.body_site(),
        _ => 0,
    }
}

/// M10: the compiled `Step::CallApply` fast path inlines a dense
/// `argArray`'s elements only up to this count (the fast-form cap): the
/// element copy and the in-frame leaf would overflow the caller's working
/// buffer above it, so longer arrays fall back to the `call_apply` slow
/// path. The compiler reserves the same number of slots in the body's
/// `max_stack_usage` so the copy has room.
pub const JIT_APPLY_MAX_ARGS: usize = 64;

/// Cut 65: the field offsets of the interpreter's completion register
/// (`Activation::completion` / `Activation::completion_is_empty`) — the
/// compiled script-path completion steps write the register directly (a
/// certified script's fall-off-end completion reads it, and the jit crate
/// cannot name the `pub(crate)` `Activation` to `offset_of!` its fields).
pub const ACT_COMPLETION_OFFSET: usize = std::mem::offset_of!(Activation, completion);
pub const ACT_COMPLETION_IS_EMPTY_OFFSET: usize =
    std::mem::offset_of!(Activation, completion_is_empty);

/// The string-builder field offsets the compiled 1-unit append fast
/// path reads/writes directly (the jit crate cannot name the `pub(crate)`
/// `Vm`/`Builder`). `buf`/`len`/`cap` are explicit `#[repr(C)]` cursor fields,
/// so the offsets are stable without depending on the `Vec`'s internal layout.
pub const VM_BUILDER_OFFSET: usize = std::mem::offset_of!(Vm, builder);
pub const BUILDER_OWNER_OFFSET: usize = std::mem::offset_of!(Builder, owner);
pub const BUILDER_ENABLED_OFFSET: usize = std::mem::offset_of!(Builder, enabled);
pub const BUILDER_RHS_OK_OFFSET: usize = std::mem::offset_of!(Builder, rhs_ok);
pub const BUILDER_RHS_UNIT_OFFSET: usize = std::mem::offset_of!(Builder, rhs_unit);
pub const BUILDER_RHS_BITS_OFFSET: usize = std::mem::offset_of!(Builder, rhs_bits);
pub const BUILDER_BUF_OFFSET: usize = std::mem::offset_of!(Builder, buf);
pub const BUILDER_LEN_OFFSET: usize = std::mem::offset_of!(Builder, len);
pub const BUILDER_CAP_OFFSET: usize = std::mem::offset_of!(Builder, cap);

/// The offsets of a `Vec`'s cursor: std's `Vec` is `cap + ptr + len` — the
/// fields are private, so `offset_of!` cannot name them, and repr(Rust) is
/// free to reorder them (the measured order is `cap`, `ptr`, `len`, NOT the
/// declaration order). `VEC_LEN_OFFSET` has relied on `len` being last since
/// Cut 68; `vec_cursor_offsets_match_the_compiled_paths` asserts all three so
/// a toolchain that lays them out differently fails loudly instead of letting
/// the compiled `EnterTry`/`Exit` write through a misread pointer.
const VEC_PTR_OFFSET: usize = std::mem::size_of::<usize>();
const VEC_CAP_OFFSET: usize = 0;
const VEC_LEN_OFFSET: usize = 2 * std::mem::size_of::<usize>();

/// Cut 68: the leaf-eligibility state field offsets the compiled leaf-cache
/// gate re-validates when the epoch is stale (a disturbing helper ran): the
/// `Vm::can_inline_leaf` conditions plus the realm count — all plain `len`/
/// `Cell` reads, so the machine code re-checks them at-rest and re-stamps the
/// epoch instead of re-running the full `leaf_call_probe`. The jit crate
/// cannot name the `pub(crate)` `Vm`/`Agent`/`EnvStack`, hence the constants.
pub const VM_TRY_STACK_LEN_OFFSET: usize = std::mem::offset_of!(Vm, try_stack) + VEC_LEN_OFFSET;
/// The compiled `EnterTry`/`Exit` fast paths push and pop a `TryFrame` in
/// place, so they read the try stack's cursor and write a frame through it
/// (see `emit_enter_try`/`emit_exit_try`), plus the two `Vm` fields a frame
/// records at entry and the `ip` an exit leaves behind.
pub const VM_TRY_STACK_PTR_OFFSET: usize = std::mem::offset_of!(Vm, try_stack) + VEC_PTR_OFFSET;
pub const VM_TRY_STACK_CAP_OFFSET: usize = std::mem::offset_of!(Vm, try_stack) + VEC_CAP_OFFSET;
/// The statement-list completion stack (`Vm::list_stack`) cursor and the
/// layout of one `(Value, bool)` save entry, for the compiled inline
/// `CompletionListBegin`/`CompletionListEnd` fast paths.
pub const VM_LIST_STACK_PTR_OFFSET: usize = std::mem::offset_of!(Vm, list_stack) + VEC_PTR_OFFSET;
pub const VM_LIST_STACK_CAP_OFFSET: usize = std::mem::offset_of!(Vm, list_stack) + VEC_CAP_OFFSET;
pub const VM_LIST_STACK_LEN_OFFSET: usize = std::mem::offset_of!(Vm, list_stack) + VEC_LEN_OFFSET;
pub const LIST_STACK_ENTRY_SIZE: usize = std::mem::size_of::<(Value, bool)>();
pub const LIST_STACK_VALUE_OFFSET: usize = std::mem::offset_of!((Value, bool), 0);
pub const LIST_STACK_EMPTY_OFFSET: usize = std::mem::offset_of!((Value, bool), 1);
pub const ACT_LEXICAL_ENV_OFFSET: usize = std::mem::offset_of!(Activation, lexical_env);
pub const ACT_STRICT_OFFSET: usize = std::mem::offset_of!(Activation, strict);
pub const ACT_BODY_CONTEXT_OFFSET: usize = std::mem::offset_of!(Activation, body_context);
/// The two compiled context-read caches (see `ir::SlotRun`).
pub const VM_CTX_RUN_OFFSET: usize = std::mem::offset_of!(Vm, ctx_run);
pub const VM_LEX_RUN_OFFSET: usize = std::mem::offset_of!(Vm, lex_run);
pub const SLOT_RUN_KEY_OFFSET: usize = std::mem::offset_of!(crate::ir::SlotRun, key);
pub const SLOT_RUN_CURSOR_OFFSET: usize = std::mem::offset_of!(crate::ir::SlotRun, cursor);
pub const SLOT_RUN_LEN_OFFSET: usize = std::mem::offset_of!(crate::ir::SlotRun, len);

/// Inline capture-context read layout (see `emit_context_slot_read`): the
/// `EnvRecord` tag lives at offset 0 as a `u8` (`#[repr(u8)]`), and a
/// `Declarative` record's slots run is reached through its `DeclarativeEnv`
/// payload. The payload offset is a property of the enum's layout, so it is
/// measured once rather than assumed; the field offsets are compile-time
/// `offset_of!`s.
pub const ENV_TAG_OFFSET: usize = 0;
pub const ENV_DECLARATIVE_TAG: u8 = 0;
pub const ENV_DECL_SLOTS_OFFSET: usize = std::mem::offset_of!(crate::env::DeclarativeEnv, slots);
pub const ENV_DECL_RUN_LEN_OFFSET: usize =
    std::mem::offset_of!(crate::env::DeclarativeEnv, run_len);

/// The byte offset from an `EnvRecord` value to its `Declarative` payload.
///
/// Measured from a stack value (the layout is a property of the type, the same
/// on the GC heap); cached for the process. The compiled read validates the
/// tag byte before treating a box as declarative, and declines to the helper
/// when the tag does not match, so a layout surprise costs speed, never
/// correctness.
pub fn env_declarative_payload_offset() -> usize {
    use std::sync::OnceLock;
    static OFF: OnceLock<usize> = OnceLock::new();
    *OFF.get_or_init(|| {
        let record = crate::env::EnvRecord::Declarative(crate::env::DeclarativeEnv::new(None));
        let base = std::ptr::from_ref(&record) as usize;
        let payload = match &record {
            crate::env::EnvRecord::Declarative(env) => std::ptr::from_ref(env) as usize,
            _ => unreachable!(),
        };
        payload - base
    })
}

/// The byte offset from a `Gc<EnvRecord>` box base (the value a
/// `body_context`/`lexical_env` field stores) to the `EnvRecord` payload the
/// handle derefs to. The compiled walk adds this before reading the tag.
pub fn env_record_offset() -> usize {
    use std::sync::OnceLock;
    static OFF: OnceLock<usize> = OnceLock::new();
    *OFF.get_or_init(crux::heap::gc_payload_offset::<crate::env::EnvRecord>)
}

/// Whether the inline capture-context read's layout assumptions hold on this
/// build: the `EnvRecord` discriminant is a `u8` at offset 0 equal to
/// `ENV_DECLARATIVE_TAG`, and the declarative payload sits past the tag. The
/// compiled walk validates the tag before reading, so this is a belt-and-braces
/// check: if it ever returns false the seam disables the walk and every read
/// takes the helper (slower, still correct).
pub fn env_layout_is_inline_readable() -> bool {
    use std::sync::OnceLock;
    static OK: OnceLock<bool> = OnceLock::new();
    *OK.get_or_init(|| {
        let record = crate::env::EnvRecord::Declarative(crate::env::DeclarativeEnv::new(None));
        let base = std::ptr::from_ref(&record) as *const u8;
        // SAFETY: the discriminant is the first byte of a `repr(C, u8)` enum.
        let tag = unsafe { *base.add(ENV_TAG_OFFSET) };
        tag == ENV_DECLARATIVE_TAG && env_declarative_payload_offset() >= 1
    })
}
pub const ACT_IP_OFFSET: usize = std::mem::offset_of!(Activation, ip);
/// The fused loop's counter (`Activation::loop_counter`, a raw `f64`). A
/// compiled counter loop keeps it in a register and never writes the field, so
/// a guard that deopts mid-loop must restore it — the interpreter's
/// `fast_loop_inc`/`fast_loop_test` read the field, not a frame slot.
pub const ACT_LOOP_COUNTER_OFFSET: usize = std::mem::offset_of!(Activation, loop_counter);
/// G19: the pending `switch` discriminant (a raw `Value` `u64`) and its
/// presence flag — the compiled `SwitchDisc`/`SwitchTest` read and write them
/// in machine code.
pub const ACT_SWITCH_DISC_OFFSET: usize = std::mem::offset_of!(Activation, switch_disc);
pub const ACT_SWITCH_DISC_SET_OFFSET: usize = std::mem::offset_of!(Activation, switch_disc_set);
pub const VM_PENDING_LEN_OFFSET: usize = std::mem::offset_of!(Vm, pending) + VEC_LEN_OFFSET;
/// The value stack's and the array-index stack's length fields: a leaf call run
/// from machine code restores both to their pre-call lengths (anything a helper
/// inside the leaf appended is dropped), matching `leaf_call_env`'s truncates.
pub const VM_STACK_LEN_OFFSET: usize = std::mem::offset_of!(Vm, stack) + VEC_LEN_OFFSET;
pub const VM_ARRAY_INDEX_STACK_LEN_OFFSET: usize =
    std::mem::offset_of!(Vm, array_index_stack) + VEC_LEN_OFFSET;
pub const VM_FOR_OF_STACK_LEN_OFFSET: usize =
    std::mem::offset_of!(Vm, for_of_stack) + VEC_LEN_OFFSET;
pub const VM_FOR_OF_BOUNDARIES_LEN_OFFSET: usize =
    std::mem::offset_of!(Vm, for_of_boundaries) + VEC_LEN_OFFSET;
pub const VM_FOR_IN_STACK_LEN_OFFSET: usize =
    std::mem::offset_of!(Vm, for_in_stack) + VEC_LEN_OFFSET;
pub const VM_ASYNC_FOR_OF_STACK_LEN_OFFSET: usize =
    std::mem::offset_of!(Vm, async_for_of_stack) + VEC_LEN_OFFSET;
pub const VM_DESTRUCTURE_STACK_LEN_OFFSET: usize =
    std::mem::offset_of!(Vm, destructure_stack) + VEC_LEN_OFFSET;
pub const VM_ENV_STACK_LEN_OFFSET: usize =
    std::mem::offset_of!(Vm, env_stack) + std::mem::offset_of!(EnvStack, len);
pub const AGENT_REALM_COUNT_OFFSET: usize = std::mem::offset_of!(Agent, realm_count);

/// A statically initialized `None` for [`JitCallContext::error`]. Writing
/// `error: None` inline in the per-call context literal makes rustc materialize
/// a 48-byte temporary whose payload is undef and then copy it across the
/// stack (the partial store followed by a wide load stalls store forwarding on
/// the hot lane); copying the bytes out of this fully initialized slot avoids
/// that without changing the context layout.
struct SyncNoneError(Option<JsError>);

// SAFETY: the value is a read-only `None` that is never mutated or exposed;
// copying it out only produces independent empty `Option`s that own nothing.
unsafe impl Sync for SyncNoneError {}

static NO_JIT_ERROR: SyncNoneError = SyncNoneError(None);

/// A valid, fully initialized `None` for [`JitCallContext::error`]. The copy
/// owns nothing (`None` holds no error), so callers only initialize a fresh
/// context's `error` field with it.
#[inline(always)]
pub(crate) fn none_jit_error() -> Option<JsError> {
    // SAFETY: `NO_JIT_ERROR` is a static, fully initialized `None`; `ptr::read`
    // produces a fresh `None` and leaves the static untouched.
    unsafe { std::ptr::read(&NO_JIT_ERROR.0) }
}

/// The per-call context the Vm passes to a compiled body as its `ctx`
/// argument. `pending` is offset 0 — the compiled code's error-check ABI.
#[repr(C)]
pub struct JitCallContext {
    /// Set by a slow-path helper that hit an interpreter error; the JIT
    /// checks this byte after every helper call.
    pub pending: bool,
    /// The pending error (valid when `pending`).
    pub error: Option<JsError>,
    /// The running Agent (helpers route interpreter machinery through it).
    pub agent: *mut Agent,
    /// The running Vm (member helpers need its member machinery).
    pub vm: *mut Vm,
    /// Points at the live `Activation` register block (a stable heap-box address
    /// while that activation is active). The compiled code reads and writes the
    /// activation fields (`ip`, completion, switch discriminant, env/strict)
    /// through this pointer instead of fixed `Vm` offsets. `self_call_inline`
    /// updates it around a nested self-call (the nested activation is a fresh
    /// box); null in the scaffold's bare test contexts.
    pub activation: *mut c_void,
    /// The current realm's global object (`Vm::global` resolved once per
    /// call): the compiled `LoadGlobal`/`StoreGlobal` fast paths read its
    /// live `id`/`generation` in place to validate the global-value cells —
    /// a stale ctx snapshot would miss a mutation a helper made mid-run.
    pub global_object: *mut c_void,
    /// G14: the running realm's global object as a NaN-boxed value, snapshot
    /// once per call alongside `global_object` — the leaf fill's
    /// `OrdinaryCallBindThis` needs its BITS for a sloppy nullish receiver,
    /// and reading them here keeps the fill off the `Agent` borrow (the probe
    /// and the compiled hit path then bind the identical global).
    pub global_bits: u64,
    /// The `Agent::global_value_cells` array base (the JIT indexes it by
    /// `name & (GLOBAL_CELLS - 1)` and reads the `#[repr(C)]` cells).
    pub global_value_cells: *mut c_void,
    /// The `Agent::member_value_cells` array base (the compiled
    /// `GetMemberName` probe indexes it by `(object_id ^ name) &
    /// (MEMBER_CELLS - 1)` and reads the `#[repr(C)]` cells).
    pub member_value_cells: *mut c_void,
    /// The `Agent::computed_read_cells` array base (the compiled computed-read
    /// probe indexes it by `computed_read_cell_index(id, key_bits)` and reads
    /// the `#[repr(C)]` cells).
    pub computed_read_cells: *mut c_void,
    /// The `Agent::member_map_cells` array base (the compiled
    /// `GetMemberName` shape probe indexes it by `(map_id ^ name) &
    /// (MEMBER_CELLS - 1)` and reads the `#[repr(C)]` cells: a map id pins
    /// the descriptor layout for every instance of the shape, so a hit needs
    /// no per-object identity or generation).
    pub member_map_cells: *mut c_void,
    /// The `Agent::member_chain_map_cells` array base (the compiled
    /// prototype-chain read probe indexes it by `(map_id ^ name) &
    /// (MEMBER_CELLS - 1)` and re-validates the map id, the name, and the
    /// receiver's `named_version == 0`).
    pub member_chain_cells: *mut c_void,
    /// The `Agent::member_chain_map_cells` array base — the map-keyed
    /// prototype-chain table.
    pub member_chain_map_cells: *mut c_void,
    /// Whether every name the body reads through the env chain
    /// ([`CompiledBody::ident_names`]) resolves at the global environment
    /// record — the compiled `LoadIdent` probe is sound only then, because a
    /// cell hit returns the GLOBAL binding's value and the cell table is
    /// shared by name across bodies (an intervening record could hold a
    /// shadowing binding of that name). Computed once per call by
    /// `Vm::global_reads_are_unshadowed` — a certified body adds no envs of its
    /// own mid-run (no `with`/`eval` in its own statements).
    pub globals_unshadowed: bool,
    /// One-past-the-end of the JIT's working buffer (in bytes): the
    /// compiled leaf-call probe checks the inline leaf's frame + working
    /// area fits above the current stack top before accepting.
    pub buf_end: *mut c_void,
    /// Cut 39: the leaf-eligibility epoch — the compiled code bumps it after
    /// every slow-path helper that can re-enter the interpreter (a getter,
    /// setter, `valueOf`/`toString`, or nested call), and a leaf-call record is
    /// trusted only while its `epoch == leaf_epoch`. A certified body's own
    /// statements never touch the Vm stacks or realm count the probe's
    /// eligibility checks, so a helper is the only way those can change
    /// mid-run.
    pub leaf_epoch: u32,
    /// Cut 39/G15: the running agent's leaf-call record table
    /// (`Agent::leaf_records`). The compiled call sites and the slow-path
    /// helpers address it through this base pointer rather than an inline
    /// array, so a context — created once per JIT run, including the hot leaf
    /// path — costs nothing to set up regardless of the table size.
    pub leaf_records: *mut LeafCallRecord,
    /// The running agent's per-site monomorphic named-read records
    /// (`Agent::member_read_records`, the `SLAG_PROP_IC` L0 cache). The compiled
    /// `Op::MemberRead` sites bake a table index and address this base directly;
    /// as with `leaf_records`, a per-run pointer keeps the context cheap.
    pub member_read_records: *mut crate::ir::MemberReadRecord,
    /// The running agent's per-site named-store records
    /// (`Agent::member_store_records`, the `SLAG_PROP_IC` write half). The
    /// compiled named-store sites bake a table index and address this base.
    pub member_store_records: *mut crate::ir::MemberStoreRecord,
    /// G15: the code generation this run's records carry (see `Agent::leaf_gen`).
    /// The record table is shared across runs, so a record is trusted only
    /// while its `code_gen` matches: a run whose start could have evicted compiled
    /// code (freeing the entries a previous run recorded) re-probes instead of
    /// jumping to a freed entry.
    pub leaf_gen: u32,
    /// The compiled body whose machine code is running: the step-index
    /// helpers (`create_function`/`create_arrow`/`create_function_decl`/
    /// `regexp_literal`) read their step's payload (the AST and the
    /// enclosing-chain layouts) back out of `steps[step]` instead of
    /// marshalling it across the FFI boundary. The runtime holds the `Rc`
    /// for the duration of the call, so the pointer is live.
    pub body: *const crate::ir::CompiledBody,
    /// The core-JIT handler carrier (`CoreBody::carrier`) for a compiled core
    /// body. The control/error helpers consult this table instead of `body` so
    /// their handler ranges and targets are in core-instruction space. Null for
    /// the Step tier.
    pub carrier: *const crate::ir::CompiledBody,
    /// Cut 45: a compiled body's `tail_call` helper replaced the frame (the
    /// Vm's `tail_replaced` field carries the next body). The machine code
    /// returns the placeholder value; `run_jit_body` signals the caller to
    /// loop on the new body instead of completing.
    pub tail: bool,
    /// Cut 47: the running closure's NaN-boxed bits (the Vm's
    /// `current_function`), for the compiled `TailCallSelfCheck` — the
    /// machine code compares the resolved callee against it to recognize a
    /// global-name self-tail-call at runtime (the name could have been
    /// reassigned to a different closure). `0` when no function is running
    /// (a body that can contain the check always runs with one).
    pub current_function: u64,
    /// G21: the running body's compiled entry and working-area size, when the
    /// body is self-call eligible (`self_inline_ok`). A compiled `CallSlow`
    /// site whose callee IS the running closure then runs this body's entry
    /// directly with a nested frame carved from `vm.stack`, instead of
    /// re-entering `do_call_fast`. `0`/`false` for a body that is not
    /// eligible (a script, a resumable body, a leaf run) or not compiled.
    pub self_entry: u64,
    pub self_stack_usage: u64,
    /// G21: whether the running body may take the compiled self-call path
    /// (`CompiledBody::self_call_eligible`). Computed once at run entry.
    pub self_inline_ok: bool,
    /// M10: the running realm's %Function.prototype.apply%/%call% intrinsic
    /// bits at ctx setup — the compiled `Step::CallApply` fast path compares
    /// the member-read result against them to recognize the intrinsic (then
    /// rebuilds the call layout in machine code instead of the `call_apply`
    /// slow-path round trip). 0 when the body has no `CallApply` site or no
    /// realm/intrinsic is current (the identity check then never matches and
    /// the site falls back to the slow path). The intrinsics are stable for
    /// the realm's life and a certified body's own statements never switch
    /// realms, so a per-run snapshot is sound.
    pub apply_builtin_bits: u64,
    pub call_builtin_bits: u64,
    /// The running realm's identity words for each recognized Stage-B
    /// intrinsic, as a POINTER to the realm's lazily-filled `[u64;
    /// INTRINSIC_COUNT]` (0 words when the body has no `CallIntrinsic` site).
    /// The compiled `CallIntrinsic` site compares the resolved callee against
    /// its kind's word, and the identity check is the retirement — a reassigned
    /// `Math.<name>` no longer matches. A pointer rather than an inline array:
    /// the words are realm-static, so the per-call nested context stores one
    /// word instead of `INTRINSIC_COUNT`, and the array is filled once per
    /// realm. Never null when the body has the site; may point at a static
    /// zeros array for a body that does not.
    pub intrinsic_bits: *const u64,
    /// The current realm's %String.prototype% as a NaN-boxed `Value` word (0
    /// when no realm is current), snapshotted at ctx setup. The compiled
    /// member read serves a primitive string's non-index members from the
    /// shared member-value cell keyed by this prototype's id and validated by
    /// its live generation: `ToObject` of a string uses the realm's
    /// %String.prototype% *intrinsic*, not the reassignable `String.prototype`
    /// property, so the value is stable for the realm's life.
    pub string_prototype_bits: u64,
    /// Cut 55: a control-transfer dispatch that completed the body (a
    /// `return` reaching the end of the finally chain) carries the body's
    /// result value here — the dispatch helpers signal `DISPATCH_DONE` and
    /// the compiled code returns this field's bits instead of a step target.
    pub dispatch_value: u64,
    /// Cut 58: the suspension payload a compiled body's `Yield`/`Await`
    /// helper records — valid when the machine code returns
    /// `DISPATCH_SUSPEND` (`run_jit_body` converts it to a `Suspended`
    /// outcome and saves the working region). The machine code never reads
    /// it.
    pub suspension: Option<crate::ir::Suspension>,
    /// Cut 58: the machine code's working-stack pointer at the suspension
    /// (the live top of the region `run_jit_body` keeps on `vm.stack`).
    pub suspend_sp: u64,
    /// Cut 58: the resume mode for a re-entered compiled body — 0 = normal
    /// (the entry jumps to the continuation block with the resume value
    /// pushed at the top of the restored region), 1 = throw, 2 = return
    /// (the entry routes through the control machinery with `resume_value`).
    pub resume_kind: u8,
    /// Cut 58: the step index to resume at (0 = a fresh run — the entry
    /// uses the stack parameter's working base).
    pub resume_ip: usize,
    /// A guard inside a fused register body records the op its program resumes
    /// at, as `op + 1` (0 = none). `run_jit_body` transfers it to
    /// `Vm::reg_resume` on a `DISPATCH_DEOPT`; the interpreter's `RunRegBody`
    /// handler pops the mirrored accumulator and continues from that op. The
    /// machine code never reads it, and a fresh ctx starts at 0.
    pub reg_resume: u64,
    /// Cut 58: the working-stack pointer the entry should use on a resume
    /// (the restored region base plus the pushed-resume-value offset).
    pub resume_sp: u64,
    /// The resume value for the machinery kinds (throw/return).
    pub resume_value: u64,
    /// The compiled-loop safe-point countdown for the **termination** check:
    /// machine code decrements it at each loop header (a block executed once
    /// per iteration) and calls `gc_safepoint` when it reaches zero, resetting
    /// it to [`JIT_GC_PROBE_INTERVAL`]. Seeded per run — a compiled body is
    /// single-threaded and the field never crosses a context boundary.
    ///
    /// Pacing *collections* off this countdown was wrong (see
    /// [`JitCallContext::alloc_count`]); it survives for the termination
    /// request, which has no allocation to ride on.
    pub gc_ticks: u64,
    /// The address of this heap's allocation counter ([`crux::heap::alloc_counter_ptr`]),
    /// which `Gc::new` bumps. A loop header reads it inline and calls the safe
    /// point once it reaches [`crux::heap::ALLOC_BUDGET`], so compiled code
    /// paces collections on the same quantity the interpreter's back edge does.
    ///
    /// The per-run countdown above cannot serve that purpose: it is seeded at
    /// each body entry, so a program made of many *short* loop entries (every
    /// compiled loop running fewer than the interval's iterations per call —
    /// `raytrace`'s nested 100x100 render, or any loop inside a helper called
    /// in a loop) never reaches it. The cohort then grows to the nursery
    /// threshold and one huge minor pays for the whole run
    /// (`scratch/alloc_short.js`: 4M boxes, one ~100k-box minor per call, versus
    /// 785 small minors when interpreted).
    pub alloc_count: *const u64,
    /// S7: the call step the running body's certified-lane site is dispatching,
    /// written by machine code immediately before `certified_call`. The helper
    /// keys the caller body's per-step monomorphism record by it, which is what
    /// lets an eagerly compiled body (one the interpreter never ran) still earn
    /// its call-site map. `u64::MAX` = no site (the interpreter funnel does not
    /// write it).
    pub spec_step: u64,
    /// C4a: the realm snapshot captured once at the top-level activation and
    /// inherited by every nested certified context. The realm is invariant for
    /// the duration of a top-level JIT run, so nested calls read these words
    /// instead of re-resolving `agent.current_realm()` per call. A cross-realm
    /// nested context recomputes `realm_string_bits` for its own callee realm
    /// (see `certified_lane_inline`); the other words remain the parent's.
    pub realm_intrinsic_bits: *const u64,
    pub realm_apply_bits: u64,
    pub realm_call_bits: u64,
    pub realm_string_bits: u64,
    /// C4a: the diagnostic on-switches resolved once at the top-level
    /// activation (`SLAG_LANE_STATS` / `SLAG_BODY_STATS`). The lane takes them
    /// from the inherited context instead of re-reading the atomics per call.
    pub lane_stats_on: bool,
    pub body_stats_on: bool,
}

/// The offset of [`JitCallContext::spec_step`], stored by the compiled
/// certified-call site. The store is emitted only while the trial inliner is
/// armed (`feedback::inliner_wanted`), so a default build's call lane is
/// unchanged.
pub const CTX_SPEC_STEP_OFFSET: usize = std::mem::offset_of!(JitCallContext, spec_step);

/// The number of loop-header visits between compiled safe-point polls for the
/// termination request (see `JitCallContext::gc_ticks`). Collection pacing is
/// not tied to this interval — it follows the heap's allocation counter — so a
/// compiled loop's cohort bound is `ALLOC_BUDGET`, not 1024 iterations.
pub const JIT_GC_PROBE_INTERVAL: u64 = 1024;

/// A direct-mapped global-value cell the compiled `LoadGlobal`/`StoreGlobal`
/// fast paths read and write in place: `name` plus the capturing
/// `(global_id, generation)` validate the cached `value` against the global
/// object's LIVE identity and generation, and `slot` locates the binding's
/// property-vector entry for the store side. The generation must move on
/// EVERY change to what a global name resolves to, not just own-property
/// changes: a slow-path helper that mutated the global mid-run bumps it, and
/// so does a change to the global env's declarative record (the global env
/// bumps it for those, which is what makes a declarative binding cacheable).
/// `#[repr(C)]` with all-scalar fields: the compiled code loads the fields
/// at fixed offsets (`offset_of!`).
#[repr(C)]
#[derive(Clone, Copy)]
pub struct GlobalValueCell {
    /// The global binding's atom (the cell's own slot identity check).
    pub name: crux::AtomId,
    /// The global object's identity at capture time.
    pub global_id: u64,
    /// The global object's generation at capture time (see the type doc: it
    /// also moves for the global env's declarative bindings).
    pub generation: u32,
    /// The binding's property-vector slot at capture time — the compiled
    /// `StoreGlobal` fast path passes it to `set_global_slot` (the property
    /// write cannot be inlined: the vector's enum layout is runtime
    /// internal). `u32::MAX` when the slot was never resolved or when the
    /// binding is declarative (no property backs it), which disables the
    /// store fast path (a load-only cell still validates). For a declarative
    /// binding this field holds the binding-vector index and `declarative`
    /// is 1.
    pub slot: u32,
    /// 1 when `slot` is an index into the global env's declarative bindings
    /// (a top-level `let`/`const`/`class`), 0 when it is a global-object
    /// property slot. The generation bump every declarative mutation
    /// performs validates the index.
    pub declarative: u32,
    /// The cached value's bits.
    pub value: crux::Value,
}

impl GlobalValueCell {
    /// An empty cell: `global_id` is an impossible object id, so the JIT's
    /// validation never matches it and the read falls to the slow path.
    pub fn empty() -> Self {
        Self {
            name: 0,
            global_id: u64::MAX,
            generation: 0,
            slot: u32::MAX,
            declarative: 0,
            value: crux::Value::from_bits(0),
        }
    }
}

impl crux::heap::Trace for GlobalValueCell {
    fn trace(&self, visit: &mut dyn FnMut(crux::heap::GcAny)) {
        // Defense in depth: a validated cell's value is also reachable from
        // the global object, so this only keeps a stale cell's handle alive
        // (harmless over-retention) and never under-roots.
        self.value.trace(visit);
    }
}

/// Bounds `Helper as usize` for the temporary helper instrument
/// (`JIT_HELPER_STATS`); `crates/jit` asserts at compile time that every
/// `Helper` variant fits, so the array can never be indexed out of bounds in a
/// release build. `runtime` cannot name the enum (`jit` depends on `runtime`,
/// not the reverse), hence the literal with headroom.
pub const HELPER_COUNT: usize = 194;

/// Temporary instrumentation: how many times each slow-path helper entry point
/// ran, indexed by `Helper as usize` (`crates/jit/src/helpers.rs` defines the
/// order). Compiled code bumps a slot with an inline load/store, so a host
/// running several agents on several threads can lose increments — it measures,
/// it does not synchronize. Off unless `JIT_HELPER_STATS` is set when the body
/// is compiled.
pub struct HelperCounts(core::cell::UnsafeCell<[u64; HELPER_COUNT]>);

// SAFETY: the array is only touched by compiled code (which does not run
// concurrently with the dumper for a one-shot measurement) and by the dumper.
unsafe impl Sync for HelperCounts {}

impl HelperCounts {
    const fn new() -> Self {
        Self(core::cell::UnsafeCell::new([0; HELPER_COUNT]))
    }

    /// The base address compiled code bakes in as its increment target.
    pub fn base(&self) -> *mut u64 {
        self.0.get() as *mut u64
    }

    /// A copy of the counters, for the dumper.
    pub fn snapshot(&self) -> [u64; HELPER_COUNT] {
        // SAFETY: a read of the instrument's own array (see the type's doc).
        unsafe { *self.0.get() }
    }
}

/// The single instrument counter array (see [`HelperCounts`]).
pub static JIT_HELPER_COUNTS: HelperCounts = HelperCounts::new();

/// Stage O diagnostic (see [`DISPATCH_DEOPT`]): when non-negative, the
/// compiler emits a deopt guard at that step in every eligible body, so the
/// spill/resume path is exercised before any transform consumes it. Set
/// from `SLAG_JIT_DEOPT_PROBE` (read once, at the first compiled run).
pub static JIT_DEOPT_PROBE: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(-1);

/// How many compiled bodies have bailed to the interpreter (Stage O
/// telemetry).
pub static JIT_DEOPT_COUNT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// How many bodies the JIT compiled (compile events: a recompile after an
/// eviction counts again, so `compiled - evicted` approximates the live
/// compiled body count).
static JIT_COMPILED_COUNT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// How many bodies the JIT refused (too large, or a step the emitter cannot
/// lower); a refused body runs interpreted.
static JIT_REFUSED_COUNT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// How many bodies the compiled-body cache evicted.
static JIT_EVICTED_COUNT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// M4-C core-JIT diagnostic counters: compiled/refused bodies, deferred
/// admission consults, budget declines, cache evictions/retirements and total
/// compile time/units (the latter feeds the adaptive cost estimate).
static CORE_JIT_COMPILED_COUNT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static CORE_JIT_REFUSED_COUNT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static CORE_JIT_DEFERRED_COUNT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static CORE_JIT_BUDGET_DECLINED_COUNT: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);
static CORE_JIT_EVICTED_COUNT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static CORE_JIT_COMPILE_NS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static CORE_JIT_COMPILE_UNITS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Start of the process-wide core-JIT compile budget window. Initialized when
/// the JIT is installed (or on the first admission consult in a harness that
/// builds the cache directly), so compile share is measured against elapsed
/// wall time rather than a short slice.
static CORE_JIT_START: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();

/// Start the core-JIT compile-budget clock (idempotent).
pub fn init_core_jit_clock() {
    let _ = CORE_JIT_START.get_or_init(std::time::Instant::now);
}

// A narrow test override for the core-JIT admission gate: when set, the work
// threshold is exactly this value and the compile budget is bypassed, so a
// test can exercise admission/crossing deterministically without depending on
// ambient compile time.
thread_local! {
    static CORE_JIT_ADMISSION_OVERRIDE: std::cell::Cell<Option<u32>> =
        const { std::cell::Cell::new(None) };
}

/// Set (or clear) the per-thread admission override; see
/// [`CORE_JIT_ADMISSION_OVERRIDE`].
#[doc(hidden)]
pub fn force_core_jit_work_threshold_for_tests(threshold: Option<u32>) {
    CORE_JIT_ADMISSION_OVERRIDE.with(|cell| cell.set(threshold));
}

/// Whether the core-JIT diagnostic stats are enabled (`SLAG_CORE_JIT_STATS`,
/// read once). Shared by the `jit` crate's per-body compile/refusal lines.
pub fn core_jit_stats_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("SLAG_CORE_JIT_STATS").is_ok_and(|value| value != "0"))
}

/// Whether detailed per-consult admission diagnostics are on
/// (`SLAG_CORE_JIT_STATS=2`). Read once, like the summary switch.
fn core_jit_detail_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| matches!(std::env::var("SLAG_CORE_JIT_STATS").as_deref(), Ok("2")))
}

/// Record one core body compiled to machine code. `units` is
/// [`CoreBody::compile_cost_units`](crate::ir::CoreBody::compile_cost_units),
/// recorded so the estimate adapts to this host's measured compile speed.
#[inline]
pub fn record_core_jit_compiled(ms: f64, units: u64) {
    use std::sync::atomic::Ordering::Relaxed;
    CORE_JIT_COMPILED_COUNT.fetch_add(1, Relaxed);
    let ns = (ms.max(0.0) * 1_000_000.0) as u64;
    CORE_JIT_COMPILE_NS.fetch_add(ns, Relaxed);
    CORE_JIT_COMPILE_UNITS.fetch_add(units.max(1), Relaxed);
}

/// Record one core body the lift/lower/static cap refused.
#[inline]
pub fn record_core_jit_refused() {
    CORE_JIT_REFUSED_COUNT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
}

/// Record one core-JIT admission consult that stayed below the work threshold.
#[inline]
pub fn record_core_jit_deferred() {
    CORE_JIT_DEFERRED_COUNT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
}

/// Record one core-JIT admission consult deferred by the compile-time budget.
#[inline]
pub fn record_core_jit_budget_declined() {
    CORE_JIT_BUDGET_DECLINED_COUNT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
}

/// Record one core-JIT entry retired or evicted from the cache.
#[inline]
pub fn record_core_jit_evicted() {
    CORE_JIT_EVICTED_COUNT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
}

/// A snapshot of the process-global core-JIT counters.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CoreJitStats {
    pub compiled: u64,
    pub refused: u64,
    pub deferred: u64,
    pub budget_declined: u64,
    pub evicted: u64,
    pub compile_ns: u64,
}

/// The process-global core-JIT counters.
pub fn core_jit_stats() -> CoreJitStats {
    use std::sync::atomic::Ordering::Relaxed;
    CoreJitStats {
        compiled: CORE_JIT_COMPILED_COUNT.load(Relaxed),
        refused: CORE_JIT_REFUSED_COUNT.load(Relaxed),
        deferred: CORE_JIT_DEFERRED_COUNT.load(Relaxed),
        budget_declined: CORE_JIT_BUDGET_DECLINED_COUNT.load(Relaxed),
        evicted: CORE_JIT_EVICTED_COUNT.load(Relaxed),
        compile_ns: CORE_JIT_COMPILE_NS.load(Relaxed),
    }
}

/// Print the core-JIT summary (`SLAG_CORE_JIT_STATS=1`), including the total
/// compile time, at exit or at the end of a corpus run. A no-op unless the
/// variable is set.
pub fn dump_core_jit_stats() {
    if !core_jit_stats_enabled() {
        return;
    }
    let stats = core_jit_stats();
    eprintln!(
        "core-jit-stats\tcompiled={}\trefused={}\tdeferred={}\tbudget_declined={}\tevicted={}\tcompile_ms={:.3}",
        stats.compiled,
        stats.refused,
        stats.deferred,
        stats.budget_declined,
        stats.evicted,
        stats.compile_ns as f64 / 1e6
    );
}

/// A snapshot of the process-global JIT counters, for a host's telemetry.
/// These aggregate every context on the thread: a host that runs one context
/// (the common embed) reads that context's totals. This is the read the
/// refusal census used to dump — `compiled` vs `refused` is the signal that a
/// body which compiled on one engine build was refused on another.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct JitStats {
    /// Bodies compiled to machine code.
    pub compiled: u64,
    /// Bodies the JIT refused; they run interpreted.
    pub refused: u64,
    /// Bodies evicted from the compiled-body cache.
    pub evicted: u64,
    /// Compiled runs that bailed to the interpreter.
    pub deopted: u64,
}

#[inline]
fn record_compiled() {
    JIT_COMPILED_COUNT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
}

#[inline]
fn record_refused() {
    JIT_REFUSED_COUNT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
}

/// Count one body evicted from the compiled-body cache. Called by the cache
/// (`crates/jit`'s `JitCache::evict_if_needed`).
#[inline]
pub fn record_evicted() {
    JIT_EVICTED_COUNT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
}

/// The process-global JIT counters (see [`JitStats`]).
pub fn jit_stats() -> JitStats {
    use std::sync::atomic::Ordering::Relaxed;
    JitStats {
        compiled: JIT_COMPILED_COUNT.load(Relaxed),
        refused: JIT_REFUSED_COUNT.load(Relaxed),
        evicted: JIT_EVICTED_COUNT.load(Relaxed),
        deopted: JIT_DEOPT_COUNT.load(Relaxed),
    }
}

/// Whether each deopt is traced to stderr (`SLAG_JIT_DEOPT_TRACE`).
pub(crate) static JIT_DEOPT_TRACE: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Read the Stage O deopt-probe switches once. Diagnostics only: the probe
/// is off unless the environment asks for it.
fn init_deopt_probe_env() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        if let Ok(value) = std::env::var("SLAG_JIT_DEOPT_PROBE")
            && let Ok(step) = value.parse::<i64>()
        {
            JIT_DEOPT_PROBE.store(step, std::sync::atomic::Ordering::Relaxed);
        }
        if std::env::var_os("SLAG_JIT_DEOPT_TRACE").is_some() {
            JIT_DEOPT_TRACE.store(true, std::sync::atomic::Ordering::Relaxed);
        }
    });
}

/// The runtime's slow-path helper table (field order mirrors
/// `jit::JitHelpers`).
#[repr(C)]
#[derive(Clone, Copy)]
pub struct JitSlowPaths {
    /// Full binary-operator semantics (`apply_binary`); `op` is a
    /// `BinaryOp` discriminant.
    pub binary_slow: extern "C" fn(ctx: *mut c_void, op: u64, a: u64, b: u64) -> u64,
    /// Full unary-operator semantics (`eval_unary_value`) for the coercing
    /// kinds (`+x`, `-x`, `~x`): they may call user code (`valueOf`/
    /// `toString`) and may throw (a BigInt/Number mix), so the compiled code
    /// routes them here; `op` is a `UnaryOp` discriminant.
    pub unary_slow: extern "C" fn(ctx: *mut c_void, op: u64, value: u64) -> u64,
    /// Cut 41: the string-string `Add` fast path — the compiled `Add`
    /// checked both operands' string tags, so the rope concat runs directly
    /// (skipping `apply_binary`'s dispatch and number checks). Returns the
    /// concatenated value, or 0 when either operand is not a string (a
    /// string value's bits are never 0 — the sentinel is unreachable from
    /// the compiled path's tag check).
    pub concat_strings: extern "C" fn(ctx: *mut c_void, a: u64, b: u64) -> u64,
    /// Seed the string builder for a planned append loop.
    pub builder_bind: extern "C" fn(ctx: *mut c_void, slot: u64) -> u64,
    /// Materialize the string builder back into its slot.
    pub builder_store: extern "C" fn(ctx: *mut c_void, slot: u64) -> u64,
    /// Append `right` to the builder owning `slot`; returns the new
    /// accumulator bits (the exact generic `+` on fallback).
    pub builder_append: extern "C" fn(ctx: *mut c_void, slot: u64, right: u64) -> u64,
    /// The length the builder owning `slot` is accumulating (the in-loop
    /// `s.length` of a planned append loop), or the exact `slot.length`.
    pub builder_length: extern "C" fn(ctx: *mut c_void, slot: u64) -> u64,
    /// Flush the active append-loop builder on a compiled error path (no-op
    /// when none is active).
    pub builder_unwind: extern "C" fn(ctx: *mut c_void) -> u64,
    /// JS relational semantics for a loop test on a non-Number; returns 1
    /// when the test holds.
    pub relational_slow: extern "C" fn(ctx: *mut c_void, op: u64, a: u64, b: u64) -> u64,
    /// The general `++`/`--` machinery on a non-Number; returns the new value.
    pub update_value_slow: extern "C" fn(ctx: *mut c_void, inc: u64, value: u64) -> u64,
    /// The postfix `UpdateLocal` slow path: like `update_value_slow`, but
    /// also writes `ToNumeric(value)` (the postfix result) to the caller's
    /// working-region slot `out_old`; returns the new value.
    pub update_value_slow_with_old:
        extern "C" fn(ctx: *mut c_void, inc: u64, value: u64, out_old: *mut u64) -> u64,
    /// Full JS `ToBoolean` for a heap value; returns 1 when truthy.
    pub to_boolean_slow: extern "C" fn(ctx: *mut c_void, value: u64) -> u64,
    /// Throws the TDZ ReferenceError (reported through the context).
    pub tdz_error: extern "C" fn(ctx: *mut c_void) -> u64,
    /// The compiled-loop safe point: the loop header calls it when the heap's
    /// allocation counter reached `ALLOC_BUDGET` (the interpreter's own trigger)
    /// or the termination ticker underflowed. Runs `Agent::maybe_collect` when
    /// the budget is exceeded and clears the leaf-call-cache records (a
    /// collection can recycle a freed closure box's address, which a record's
    /// payload match would then mistake for the original callee). Returns 0.
    pub gc_safepoint: extern "C" fn(ctx: *mut c_void) -> u64,
    /// `Get(o, name)`; `name` is an `AtomId`.
    pub get_member_name: extern "C" fn(ctx: *mut c_void, object: u64, name: u64) -> u64,
    /// A compiled member read whose map-cell hit recorded an ordinal at or
    /// above `INLINE_FIELDS` (Slice 3): the machine validated the shape, so
    /// read the map-described vector slot live (skipping the full-Get
    /// machinery); a hole or a divergent shape falls back to the full `Get`.
    /// `slot` is the map cell's recorded vector slot.
    pub get_member_map_slot:
        extern "C" fn(ctx: *mut c_void, object: u64, name: u64, slot: u64) -> u64,
    /// The `SLAG_PROP_IC` L0 record fill: writes `(map_id, slot, name)` into the
    /// per-site record at `record`. Cold (runs only on the shape-resolve slow
    /// path). Returns an unused zero.
    pub fill_member_read_record:
        extern "C" fn(ctx: *mut c_void, record: u64, map_id: u64, slot: u64, name: u64) -> u64,
    /// The `SLAG_PROP_IC` write-record fill: writes `(map_id, slot)` into the
    /// per-site store record at `record`. Cold (the first store after a shape
    /// resolves). Returns an unused zero.
    pub fill_member_store_record:
        extern "C" fn(ctx: *mut c_void, record: u64, map_id: u64, slot: u64) -> u64,
    /// `Get(o, key)` with a computed key.
    pub get_member_computed: extern "C" fn(ctx: *mut c_void, object: u64, key: u64) -> u64,
    /// `Set(o, name, v)` (plain assignment); returns the stored value.
    pub set_member_name: extern "C" fn(ctx: *mut c_void, object: u64, name: u64, value: u64) -> u64,
    /// `Set(o, key, v)` with a computed key; returns the stored value.
    pub set_member_computed:
        extern "C" fn(ctx: *mut c_void, object: u64, key: u64, value: u64) -> u64,
    /// The fused register computed-member compound (`o[k] op= v`): `op` is
    /// an `AssignOp` discriminant; the run discards the result.
    pub rmw_compound_computed:
        extern "C" fn(ctx: *mut c_void, object: u64, key: u64, value: u64, op: u64) -> u64,
    /// The fused register computed-member update (`o[k]++` / `o[k]--`): `op`
    /// is an `UpdateOp` discriminant; the run discards the result.
    pub rmw_update_computed: extern "C" fn(ctx: *mut c_void, object: u64, key: u64, op: u64) -> u64,
    /// The general `CallFast` (a body may contain calls — leaf bodies never
    /// do): `args` points at the JIT buffer's argument region (`argc`
    /// slots). Runs the interpreter's call machinery on the Vm's own stack.
    pub call_slow: extern "C" fn(
        ctx: *mut c_void,
        callee: u64,
        this: u64,
        argc: u64,
        args: *mut u64,
        direct_eval: u64,
    ) -> u64,
    /// The compiled `Step::CallApply` (perf.md "remaining apply floor"):
    /// `args` points at the JIT buffer's argument region (`argc` slots, the
    /// `thisArg` first); `kind` is 0 for `apply`, 1 for `call`. Runs
    /// `Vm::do_call_apply` — the intrinsic check, the direct call of the
    /// receiver on this Vm (leaf-inline included), or the general fallback
    /// call of the resolved function.
    pub call_apply: extern "C" fn(
        ctx: *mut c_void,
        resolved: u64,
        callee: u64,
        argc: u64,
        args: *mut u64,
        kind: u64,
    ) -> u64,
    /// M10: the compiled `CallApply` fast path's dense-`argArray` element
    /// fill (see [`apply_args_fill`]): `arg_array` is the `apply` argument
    /// array value; `dest` is the JIT buffer address the elements are
    /// written at. Returns the element count, or `u64::MAX` when the array
    /// is not a dense fast Array / is too long / has no room (the call site
    /// then falls back to `call_apply` — nothing was written).
    pub apply_args_fill: extern "C" fn(ctx: *mut c_void, arg_array: u64, dest: u64) -> u64,
    /// Cut 37: the compiled leaf-call probe — validates the callee (a
    /// certified, environment-free, this-less leaf whose body has compiled
    /// machine code) and that the inline frame + working area fit above the
    /// current stack top in the JIT buffer, fills the leaf's frame (the
    /// params/vars/TDZ slots above the argument region; the aliased case is
    /// the arguments themselves), and returns the leaf's JIT entry (0 = the
    /// call site falls back to `call_slow`). `args` points at the argument
    /// region's first slot; `argc` is the argument count; `this` is the call's
    /// UNBOUND receiver (spec's `thisArgument` — the probe applies
    /// `OrdinaryCallBindThis` when it fills the frame's `this` slot); `slot` is
    /// the record slot the compiled call site selected (`leaf_record_slot` of
    /// the callee) — the probe records the callee identity, the code
    /// generation and the live leaf-eligibility epoch there, so the compiled
    /// code can skip the probe on repeat visits.
    pub leaf_call_probe: extern "C" fn(
        ctx: *mut c_void,
        callee: u64,
        this: u64,
        args: *mut u64,
        argc: u64,
        slot: u64,
    ) -> u64,
    /// G14: the compiled leaf-call hit path's frame rebuild for a NON-aliased
    /// frame — `leaf_call_probe` minus the validation the compiled record gate
    /// already did (the generation, the callee identity and the
    /// leaf-eligibility epoch all matched). It re-derives the callee's scope,
    /// rebuilds its frame above the argument region and returns the cached
    /// entry, or 0 when the frame no longer fits (the site falls back to
    /// `call_slow`). `slot` is the compiled call site's record slot.
    pub leaf_call_fill: extern "C" fn(
        ctx: *mut c_void,
        callee: u64,
        this: u64,
        args: *mut u64,
        argc: u64,
        slot: u64,
    ) -> u64,
    /// G13: run a certified leaf that reads its environment on the caller's
    /// ctx and buffer, rebuilding the frame and swapping the
    /// `body_context`/`lexical_env` around the compiled entry in one call.
    /// Returns the result bits, or `u64::MAX` to fall back to `call_slow`.
    /// `slot` is the compiled call site's record slot.
    pub leaf_call_env: extern "C" fn(
        ctx: *mut c_void,
        callee: u64,
        this: u64,
        args: *mut u64,
        argc: u64,
        slot: u64,
    ) -> u64,
    /// C1: run a certified (non-leaf) callee through the call-site record's
    /// cached verdict — the layout the probe cached — without the per-call
    /// `ecma_functions` re-derivation. Returns the result bits, or `u64::MAX`
    /// to fall back to `call_slow`. `slot` is the compiled call site's record
    /// slot.
    pub certified_call: extern "C" fn(
        ctx: *mut c_void,
        callee: u64,
        this: u64,
        args: *mut u64,
        argc: u64,
        slot: u64,
    ) -> u64,
    /// Read a declared top-level `var` off the global object (`name` is an
    /// `AtomId`); returns the value.
    pub get_global: extern "C" fn(ctx: *mut c_void, name: u64) -> u64,
    /// Write a declared top-level `var`; returns the stored value.
    pub set_global: extern "C" fn(ctx: *mut c_void, name: u64, value: u64) -> u64,
    /// The compiled `StoreGlobal` fast path's property-vector write: `slot`
    /// is the binding's property-vector slot (the compiled code validated
    /// the cell's `name`/`global_id`/`generation` against the live global,
    /// so the vector entry is a writable data property of `name`). Falls
    /// back to `set_global` semantics on a shape mismatch. Returns the
    /// stored value.
    pub set_global_slot: extern "C" fn(ctx: *mut c_void, name: u64, slot: u64, value: u64) -> u64,
    /// Cut 40: the compiled `AssignMemberName` fast path's in-place
    /// property write: the compiled code validated the member value cell
    /// (object id + name + generation) and computed the compound's new
    /// value, so `write_data_property` writes the vector entry directly
    /// (mirroring the inline field) and refreshes the cell — no generation
    /// bump, no [[Set]] chain walk. Falls back to the full Set machinery on
    /// any doubt (a non-writable property, a shape change, an exotic
    /// receiver). Returns the stored value.
    pub set_member_slot: extern "C" fn(ctx: *mut c_void, object: u64, name: u64, value: u64) -> u64,
    /// The identifier read a certified body uses for an outer/global binding
    /// (`resolve_binding` + `get_value`); `name` is an `AtomId`.
    pub load_ident: extern "C" fn(ctx: *mut c_void, name: u64) -> u64,
    /// The matching write: the global store cell when the body's globals are
    /// unshadowed, else `resolve_binding` + `put_value`. Returns the stored
    /// value.
    pub store_ident: extern "C" fn(ctx: *mut c_void, name: u64, value: u64) -> u64,
    /// `Step::TypeofIdent`: `typeof` of a name that resolves through the
    /// environment chain; `name` is an `AtomId`. Returns the `typeof` string —
    /// `"undefined"` for an unresolvable reference, per spec 13.5.3.2 step 1.
    pub typeof_ident: extern "C" fn(ctx: *mut c_void, name: u64) -> u64,
    /// Resolve an identifier reference and push it onto the Vm's reference
    /// stack (the write path's `put_var_reference` pops it).
    pub resolve_var_ident: extern "C" fn(ctx: *mut c_void, name: u64) -> u64,
    /// `PutValue` on the reference stack's top, popped with the stored value.
    pub put_var_reference: extern "C" fn(ctx: *mut c_void, value: u64) -> u64,
    /// The identifier `++`/`--` (resolve, update, store, return the result).
    pub update_ident:
        extern "C" fn(ctx: *mut c_void, name: u64, op: u64, prefix: u64, old: u64) -> u64,
    /// The named member update (`o.x++` / `o.x--`): `op` is an `UpdateOp`
    /// discriminant, `prefix` nonzero for the prefix form. Applies
    /// `ToNumeric(old) ± 1`, stores it as `o.x`, and returns the prefix's new
    /// value or the postfix's old numeric value. The compiled `UpdateMemberName`
    /// step calls this only for a non-Number old value; the Number shape is
    /// computed inline.
    pub update_member_name: extern "C" fn(
        ctx: *mut c_void,
        op: u64,
        prefix: u64,
        object: u64,
        name: u64,
        old: u64,
    ) -> u64,
    /// The computed member update (`o[k]++` / `o[k]--`): `op` is an
    /// `UpdateOp` discriminant, `prefix` nonzero for the prefix form. The
    /// receiver's nullish check precedes the old value's `ToNumeric`; the
    /// key's `ToPropertyKey` follows. Stores `ToNumeric(old) ± 1` through the
    /// general [[Set]] machinery and returns the prefix's new value or the
    /// postfix's old numeric value. The compiled `UpdateMemberComputed` step
    /// calls this only for a non-Number old value; the Number shape is
    /// computed inline.
    pub update_member_computed: extern "C" fn(
        ctx: *mut c_void,
        op: u64,
        prefix: u64,
        object: u64,
        key: u64,
        old: u64,
    ) -> u64,
    /// The general named member assign (`o.x = v` and `o.x += v`): `op` is
    /// an `AssignOp` discriminant, `old` the cached GetValue for a compound
    /// op (ignored for `=`). Returns the stored value (the assignment's
    /// result).
    pub assign_member_name: extern "C" fn(
        ctx: *mut c_void,
        op: u64,
        object: u64,
        name: u64,
        old: u64,
        value: u64,
    ) -> u64,
    /// The general computed member assign (`o[k] = v` and `o[k] += v`);
    /// `old` as above. Returns the stored value.
    pub assign_member_computed: extern "C" fn(
        ctx: *mut c_void,
        op: u64,
        object: u64,
        key: u64,
        old: u64,
        value: u64,
    ) -> u64,
    /// The JIT's inline dense-array element write (`AssignMemberComputed`
    /// with a plain `=`): returns 1 when the element was stored through
    /// `array_element_write` (the object is a plain Array and the key a
    /// canonical index Number), 0 when the machine code must fall back to
    /// `assign_member_computed`. Never sets the pending byte — the checks
    /// (Array kind, canonical index, chain walk) are exactly the fast path
    /// of `assign_computed_plain`, so the slow path is correct on 0.
    pub fast_array_element_write:
        extern "C" fn(ctx: *mut c_void, object: u64, key: u64, value: u64) -> u64,
    /// The JIT-inline dense-array append (gap-close M1 C): the compiled
    /// gate has verified the receiver is a dense Array (`array_dense` set)
    /// and the key is a canonical index Number equal to `slots.length` —
    /// this helper runs the remaining stateful append (extensibility, the
    /// chain-clean verdict, the buffer push, the length write + mirror,
    /// the generation bump) through the shared `array_element_write`
    /// machinery. Returns 1 on a stored append, 0 to fall back (the slow
    /// path re-runs everything correctly — nothing observable ran on the
    /// fast attempt). Never sets the pending byte: the chain walk bails on
    /// any non-plain link, so no trap or getter can run.
    pub dense_array_append:
        extern "C" fn(ctx: *mut c_void, object: u64, index: u64, value: u64) -> u64,
    /// The capture-context read (`LoadContextSlot`): `depth` is the static
    /// context-chain depth, `index` the binding's context slot. Returns the
    /// value (a TDZ marker throws the ReferenceError).
    pub load_context: extern "C" fn(ctx: *mut c_void, depth: u64, index: u64) -> u64,
    /// The capture-context write (`StoreContextSlot`): the TDZ and const
    /// checks, then the slot write. Returns the stored value.
    pub store_context: extern "C" fn(ctx: *mut c_void, depth: u64, index: u64, value: u64) -> u64,
    /// The first-write context store (`InitContextSlot`, depth 0, no checks).
    /// Returns the stored value.
    pub init_context: extern "C" fn(ctx: *mut c_void, index: u64, value: u64) -> u64,
    /// The capture-context `++`/`--` (`UpdateContextSlot`): read, update,
    /// store, return the old (postfix) or new (prefix) value.
    pub update_context:
        extern "C" fn(ctx: *mut c_void, depth: u64, index: u64, op: u64, prefix: u64) -> u64,
    /// The per-iteration read (`LoadPerIteration`): `depth` walks out
    /// through the enclosing per-iteration envs (0 = this loop's env),
    /// `index` the head's slot. Returns the value.
    pub load_per_iter: extern "C" fn(ctx: *mut c_void, depth: u64, index: u64) -> u64,
    /// The per-iteration write (`StorePerIteration`): the bindings are
    /// always initialized and mutable, so no checks. Returns the stored
    /// value.
    pub store_per_iter: extern "C" fn(ctx: *mut c_void, depth: u64, index: u64, value: u64) -> u64,
    /// The per-iteration `++`/`--` (`UpdatePerIteration`); returns the old
    /// (postfix) or new (prefix) value.
    pub update_per_iter:
        extern "C" fn(ctx: *mut c_void, depth: u64, index: u64, op: u64, prefix: u64) -> u64,
    /// `GetValue` of the reference stack's top (`GetVarReference`); the
    /// reference stays for the write path. Returns the value.
    pub get_var_reference: extern "C" fn(ctx: *mut c_void) -> u64,
    /// The identifier `++`/`--` through the reference machinery
    /// (`UpdateVarReference`): pops the reference, puts the updated value,
    /// returns the old (postfix) or new (prefix) value.
    pub update_var_reference:
        extern "C" fn(ctx: *mut c_void, op: u64, prefix: u64, old: u64) -> u64,
    /// The compound assign through the reference machinery
    /// (`PutVarReferenceOp`): pops the reference, puts `old op value`.
    /// Returns the new value.
    pub put_var_reference_op: extern "C" fn(ctx: *mut c_void, op: u64, old: u64, value: u64) -> u64,
    /// Drop the reference stack's top (`PopVarReference`).
    pub pop_var_reference: extern "C" fn(ctx: *mut c_void) -> u64,
    /// Create a function expression's closure (`Step::CreateFunction`):
    /// `step` is the step index into `JitCallContext::body`, whose payload
    /// (the function AST, strictness, enclosing chains) is read back out.
    /// Returns the created function value.
    pub create_function: extern "C" fn(ctx: *mut c_void, step: u64) -> u64,
    /// Create an arrow function's closure (`Step::CreateArrow`). Returns the
    /// created function value.
    pub create_arrow: extern "C" fn(ctx: *mut c_void, step: u64) -> u64,
    /// Instantiate a hoisted top-level function declaration
    /// (`Step::FunctionDeclInit`) and store it into its frame or
    /// capture-context slot. Returns the created function value (the step
    /// completes with no value).
    pub create_function_decl: extern "C" fn(ctx: *mut c_void, step: u64) -> u64,
    /// `new.target` (`Step::NewTarget`): the active constructor, or
    /// *undefined* at the script level.
    pub new_target: extern "C" fn(ctx: *mut c_void) -> u64,
    /// A `RegExp` literal (`Step::RegExpLiteral`): construct a fresh RegExp
    /// object; `step` is the step index into `JitCallContext::body` (the
    /// pattern/flags `JsString`s live in the step).
    pub regexp_literal: extern "C" fn(ctx: *mut c_void, step: u64) -> u64,
    /// Cut 45: a proper tail call (`Step::TailCallFast` and the fused
    /// global/slot forms) — mirrors the interpreter's `tail_call_shared`:
    /// an ordinary certified callee replaces the current frame on the Vm
    /// (`ctx.tail` + `Vm::tail_replaced`); anything else is a normal call
    /// whose result completes the calling body's return. `args` points at
    /// `argc` slots in the JIT buffer.
    pub tail_call: extern "C" fn(
        ctx: *mut c_void,
        callee: u64,
        this: u64,
        argc: u64,
        args: *mut u64,
        direct_eval: u64,
    ) -> u64,
    /// `Step::ArgsBase` (Cut 49, the vector call form): record the current
    /// argument-vector length as the argument boundary.
    pub args_base: extern "C" fn(ctx: *mut c_void) -> u64,
    /// `Step::ArgsPush`: append one value to the argument vector.
    pub args_push: extern "C" fn(ctx: *mut c_void, value: u64) -> u64,
    /// `Step::ArgsSpread`: append an iterable's elements to the argument
    /// vector (the iterator protocol).
    pub args_spread: extern "C" fn(ctx: *mut c_void, iterable: u64) -> u64,
    /// `Step::Call` (the vector form): the callee/receiver on the JIT
    /// buffer, the arguments in the Vm's vector — run the full call and
    /// return its result.
    pub call_vector:
        extern "C" fn(ctx: *mut c_void, this: u64, callee: u64, direct_eval: u64) -> u64,
    /// `Step::Construct` (the vector form): the callee on the JIT buffer,
    /// the arguments in the Vm's vector, and the caller's current working
    /// `sp` — run the construct machinery (the construct-inline leaf fast
    /// path or the general path) and return the constructed value. The `sp`
    /// lets an environment-free leaf body run on the caller's ctx with a
    /// frame carved from its buffer.
    pub construct: extern "C" fn(ctx: *mut c_void, callee: u64, sp: u64) -> u64,
    /// `Step::TaggedTemplate` (Cut 78): the tag + its `this` on the JIT
    /// buffer, the substitutions in the Vm's vector above an argument
    /// boundary, and the step index (the `TemplateLiteral` payload lives in
    /// the step) — mirror the interpreter handler and run the tag.
    pub tagged_template: extern "C" fn(ctx: *mut c_void, tag: u64, this: u64, step: u64) -> u64,
    /// `Step::TailCall` (the vector form): like `tail_call`, reading the
    /// arguments from the Vm's vector instead of the JIT buffer.
    pub tail_call_vector:
        extern "C" fn(ctx: *mut c_void, this: u64, callee: u64, direct_eval: u64) -> u64,
    /// Cut 51: the vector-form self-tail-call (`Step::TailCallSelfVector`,
    /// and `TailCallSelfCheckVector`'s identity-match path): pop the
    /// argument boundary, split the Vm's argument vector, and rebind the
    /// frame in place (params from the arguments, missing params and the
    /// var/lexical/`this` slots back to their entry state). Returns 1 on
    /// success — the machine code jumps back to the body's re-entry block —
    /// and 0 with a pending error on failure (the block terminates instead
    /// of re-entering).
    pub tail_call_self_vector: extern "C" fn(ctx: *mut c_void) -> u64,
    /// `Step::ArrayBegin`: create a fresh array, push 0 onto the Vm's
    /// array-index stack, and return the array (the machine code pushes it
    /// onto the work stack for the element steps).
    pub array_begin: extern "C" fn(ctx: *mut c_void) -> u64,
    /// `Step::ArrayElement`: define `value` at the current index (the
    /// array-index stack top), bump the index, and return the array.
    pub array_element: extern "C" fn(ctx: *mut c_void, array: u64, value: u64) -> u64,
    /// `Step::ArraySpread`: define each iterable element at the current
    /// index, bumping per element, and return the array.
    pub array_spread: extern "C" fn(ctx: *mut c_void, array: u64, iterable: u64) -> u64,
    /// `Step::ArrayHole`: bump the array-index stack top (a hole skips an
    /// index; the array itself stays on the work stack, untouched).
    pub array_hole: extern "C" fn(ctx: *mut c_void) -> u64,
    /// `Step::ArrayEnd`: pop the index stack, set the array's `length`, and
    /// return the array.
    pub array_end: extern "C" fn(ctx: *mut c_void, array: u64) -> u64,
    /// The compiled `Step::ArrayFast` fused whole-literal create
    /// (`array_fast(ctx, count, sp)`) — the machine code pushed one value per
    /// element in source order below the working `sp`, so the helper creates
    /// the array and appends them in one call (the interpreter's fused
    /// handler).
    pub array_fast: extern "C" fn(ctx: *mut c_void, count: u64, sp: u64) -> u64,
    /// `Step::ObjectBegin`: create a plain object with the realm's
    /// `Object.prototype` and return it (the machine code pushes it onto the
    /// work stack for the property steps).
    pub object_begin: extern "C" fn(ctx: *mut c_void) -> u64,
    /// Cut 72: the compiled `Step::ObjectFast` fused whole-literal create
    /// (`object_fast(ctx, step, sp)`) — the names payload is read back from
    /// the running body and the n values sit below the machine-code working
    /// `sp` in source order. Creates the object on the forked shape and
    /// adopts all fields in one call (the interpreter's fused handler).
    pub object_fast: extern "C" fn(ctx: *mut c_void, step: u64, sp: u64) -> u64,
    /// `Step::ObjectInitName`: define an own data property (with the
    /// `__proto__` setter special case and name inference).
    pub object_init_name: extern "C" fn(
        ctx: *mut c_void,
        object: u64,
        name: u64,
        set_name: u64,
        shorthand: u64,
        value: u64,
    ) -> u64,
    /// `Step::ObjectInitComputed`: define an own data property under a
    /// computed (already-converted) key.
    pub object_init_computed:
        extern "C" fn(ctx: *mut c_void, object: u64, key: u64, set_name: u64, value: u64) -> u64,
    /// `Step::ObjectKeyToPropertyKey`: ToPropertyKey the top value, returning
    /// the converted String/Symbol value.
    pub object_key_to_property_key: extern "C" fn(ctx: *mut c_void, key: u64) -> u64,
    /// `Step::ObjectMethodName`/`ObjectMethodComputed`: define a method
    /// (instantiate + make-method + name + define); the function payload is
    /// read back from the running body at `step`.
    pub object_method_name: extern "C" fn(ctx: *mut c_void, object: u64, step: u64) -> u64,
    pub object_method_computed:
        extern "C" fn(ctx: *mut c_void, object: u64, key: u64, step: u64) -> u64,
    /// `Step::ObjectAccessorName`/`ObjectAccessorComputed`: define a get/set
    /// accessor; the get/param/body payload is read back from the running
    /// body at `step`.
    pub object_accessor_name: extern "C" fn(ctx: *mut c_void, object: u64, step: u64) -> u64,
    pub object_accessor_computed:
        extern "C" fn(ctx: *mut c_void, object: u64, key: u64, step: u64) -> u64,
    /// `Step::ObjectSpread`: copy the source's own enumerable properties.
    pub object_spread: extern "C" fn(ctx: *mut c_void, object: u64, from: u64) -> u64,
    /// `Step::PushStr`: push a string literal — the `JsString` payload is
    /// read back from the running body at `step` and wrapped in a value.
    pub push_str: extern "C" fn(ctx: *mut c_void, step: u64) -> u64,
    /// `Step::TemplateSub`: the substitution's `ToString`, run in evaluation
    /// order (a primitive is passed through for the join to spell).
    pub template_sub: extern "C" fn(ctx: *mut c_void, value: u64) -> u64,
    /// `Step::TemplateJoin`: assemble a whole template literal into one string.
    /// The `quasis` payload is read back from the running body at `step`; the
    /// substitution values sit below the working `sp` in source order.
    pub template_join: extern "C" fn(ctx: *mut c_void, step: u64, sp: u64) -> u64,
    /// `Step::Push` with a heap constant (a plain string/bigint literal —
    /// `compile_literal` emits `Push(Value::String(...))`, only templates use
    /// `PushStr`): return the payload's bits (the step holds the strong ref,
    /// mirroring the interpreter's `stack.push(*value)`).
    pub push_const: extern "C" fn(ctx: *mut c_void, step: u64) -> u64,
    /// A register body's heap constant (`LeafOp::LoadConst`/`BinConst` or a
    /// a member op's `RegOperand::Const`): read the value out of the running
    /// body's register op at `(step, op)` and return its bits. `field`
    /// selects the const-bearing field of the op (0 = the op's own Value,
    /// 1 = `StoreMemberName.value`, 2 = `GetMemberComputed(.Local).key`,
    /// 3/4 = `StoreMemberComputed.key/value`, 5 = the computed-store/key or
    /// fused-RMW operand, 6 = `CompoundMemberComputedLocal.key`).
    pub load_const: extern "C" fn(ctx: *mut c_void, step: u64, op: u64, field: u64) -> u64,
    /// `Step::EnterBlock` (Cut 55): push a declarative block environment and
    /// instantiate its declarations; `decls` are read back from the running
    /// body at `step`.
    pub enter_block: extern "C" fn(ctx: *mut c_void, step: u64) -> u64,
    /// `Step::LeaveBlock` (Cut 55): pop the block environment.
    pub leave_block: extern "C" fn(ctx: *mut c_void) -> u64,
    /// `Step::EnterTry` (Cut 55): push a `TryFrame` for `handler`.
    pub enter_try: extern "C" fn(ctx: *mut c_void, handler: u64) -> u64,
    /// `Step::Exit` (Cut 55): run `control_transfer` with `Ctl::Normal`;
    /// returns the target step index to jump to.
    pub exit_try: extern "C" fn(ctx: *mut c_void, ip: u64, after: u64, handler: u64) -> u64,
    /// `Step::Return` in a try body (Cut 55): run `control_transfer` with
    /// `Ctl::Return`; a finally interception returns its step, a completed
    /// body signals `DISPATCH_DONE` with the value in `dispatch_value`.
    pub return_control: extern "C" fn(ctx: *mut c_void, ip: u64, value: u64) -> u64,
    /// `Step::Break` (Cut 55): `control_transfer` with `Ctl::Break`; returns
    /// the target step.
    pub break_control: extern "C" fn(ctx: *mut c_void, ip: u64, target: u64) -> u64,
    /// `Step::Continue` (Cut 55): `control_transfer` with `Ctl::Continue`;
    /// returns the target step.
    pub continue_control: extern "C" fn(ctx: *mut c_void, ip: u64, target: u64) -> u64,
    /// `Step::Throw` (Cut 55): run `throw_machinery`; a catch/finally
    /// interception returns its step, an escaping throw sets the pending
    /// error (with the thrown value attached) and signals `DISPATCH_PROPAGATE`.
    pub throw_control: extern "C" fn(ctx: *mut c_void, ip: u64, value: u64) -> u64,
    /// `Step::FinallyEnd` (Cut 55): pop the pending control and re-apply it
    /// (routing through any further finally/catch); returns the target step,
    /// `DISPATCH_DONE` (a completed return), or `DISPATCH_PROPAGATE` (an
    /// escaping throw).
    pub finally_end: extern "C" fn(ctx: *mut c_void, ip: u64) -> u64,
    /// `Step::SaveCompletion`: snapshot the pending-control stack for the
    /// try statement identified by `handler`, so a nested finally that
    /// overrides the pending it drains can be undone when the outer finally
    /// body completes normally. Returns 0.
    pub save_completion: extern "C" fn(ctx: *mut c_void, handler: u64) -> u64,
    /// `Step::RestoreCompletion`: put back the snapshot `save_completion`
    /// took for `handler` (a missing entry leaves the stack alone). Returns 0.
    pub restore_completion: extern "C" fn(ctx: *mut c_void, handler: u64) -> u64,
    /// `Step::CatchBind` (Cut 55): bind the catch parameter and instantiate
    /// the catch body's declarations; the parameter is read back from the
    /// running body at `step`.
    pub catch_bind: extern "C" fn(ctx: *mut c_void, step: u64) -> u64,
    /// The pending-error dispatch (Cut 55): route the context's pending
    /// `JsError` through `throw_machinery` as a thrown value; returns the
    /// catch/finally step, or `DISPATCH_PROPAGATE` when the throw escapes
    /// the body (the pending error is re-set with the value attached).
    pub dispatch_error: extern "C" fn(ctx: *mut c_void, ip: u64) -> u64,
    /// `Step::SwitchDisc` (Cut 56): store the popped discriminant.
    pub switch_disc: extern "C" fn(ctx: *mut c_void, value: u64) -> u64,
    /// `Step::SwitchTest` (Cut 56): strictly-equal the case test against the
    /// stored discriminant; returns 1 on a match (the machine code jumps to
    /// the case block), 0 otherwise.
    pub switch_test: extern "C" fn(ctx: *mut c_void, case: u64, test: u64) -> u64,
    /// `Step::ForInBegin` (Cut 57): push a for-in enumeration state for the
    /// RHS (a nullish RHS pushes an empty-key state so the loop is skipped).
    pub for_in_begin: extern "C" fn(ctx: *mut c_void, step: u64, value: u64) -> u64,
    /// `Step::ForInNext` (Cut 57): advance the innermost for-in enumeration;
    /// on a live key, write it at `stack[0]` and return 1; on exhaustion,
    /// pop the state and return 0.
    pub for_in_next: extern "C" fn(ctx: *mut c_void, stack: u64) -> u64,
    /// `Step::ForOfBegin` (Cut 57): get the RHS's iterator (the fast-array
    /// verdict for a plain Array with the stock `@@iterator`) and push the
    /// entry plus its `(top, end)` boundary; `step` indexes the running
    /// body's `ForOfBegin` payload (the fixup-patched boundary span).
    pub for_of_begin: extern "C" fn(ctx: *mut c_void, step: u64, value: u64) -> u64,
    /// `Step::ForOfNext` (Cut 57): advance the innermost for-of entry; on an
    /// element, write it at `stack[0]` and return 1; on exhaustion, pop the
    /// entry and boundary and return 0. A generic `next()` error propagates
    /// without closing (the `for_of_stepping` flag stays set).
    pub for_of_next: extern "C" fn(ctx: *mut c_void, stack: u64) -> u64,
    /// `Step::ForOfNextBindLocal` (Cut 57): like `for_of_next`, landing the
    /// element directly in frame slot `slot` (the fused bind).
    pub for_of_next_bind_local: extern "C" fn(ctx: *mut c_void, slot: u64) -> u64,
    /// The compiled fast-array cursor's fallback advance (G17): set the
    /// innermost `Fast` entry's index to the inline cursor's (the compiled
    /// path advances its own copy), then `for_of_next_bind_local`'s advance.
    pub for_of_fast_next: extern "C" fn(ctx: *mut c_void, slot: u64, index: u64) -> u64,
    /// `Step::ForOfClose` (Cut 57): pop the innermost boundary and close a
    /// generic iterator (the fast entry has nothing to close).
    pub for_of_close: extern "C" fn(ctx: *mut c_void) -> u64,
    /// Cut 57: a compiled body's engine-error escape with a live for-of
    /// entry — close all active for-of iterators with a throw completion
    /// (mirroring `run_inner`'s uncovered-error close) so the pending error
    /// surfaces with the iterators closed.
    pub for_of_close_all: extern "C" fn(ctx: *mut c_void) -> u64,
    /// `Step::EnterPerIteration` (Cut 57): push the first per-iteration env
    /// of a certified loop (a fresh copy of the capture context's head
    /// slots); `step` indexes the running body's `names` payload.
    pub enter_per_iteration: extern "C" fn(ctx: *mut c_void, step: u64) -> u64,
    /// `Step::PerIteration` (Cut 57): replace the lexical env with a fresh
    /// per-iteration env copied from the previous one (the loop exit's
    /// `LeaveBlock` restores the loop env); `step` indexes the running
    /// body's `names` payload.
    pub per_iteration: extern "C" fn(ctx: *mut c_void, step: u64) -> u64,
    /// `Step::Yield` (Cut 58): record the suspension — the value, delegate
    /// flag, working-stack pointer, and continuation step — then signal
    /// `DISPATCH_SUSPEND`.
    pub yield_suspend:
        extern "C" fn(ctx: *mut c_void, sp: u64, value: u64, delegate: u64, ip: u64) -> u64,
    /// `Step::Await` (Cut 58): like `yield_suspend`, with an `Await`
    /// suspension.
    pub await_suspend: extern "C" fn(ctx: *mut c_void, sp: u64, value: u64, ip: u64) -> u64,
    /// `Step::DestructureBegin` (Cut 59): `GetIterator` on the value and
    /// push the record (not-done) on the destructure stack.
    pub destructure_begin: extern "C" fn(ctx: *mut c_void, value: u64) -> u64,
    /// `Step::DestructureNext` (Cut 59): step the innermost destructure
    /// iterator, returning the element bits (an exhausted iterator returns
    /// `undefined` and marks itself done). A `next()` error leaves
    /// `destructure_stepping` set so the close machinery skips it.
    pub destructure_next: extern "C" fn(ctx: *mut c_void) -> u64,
    /// `Step::DestructureRest` (Cut 59): collect the remaining values into a
    /// fresh array and pop the iterator (no close), returning the array bits.
    pub destructure_rest: extern "C" fn(ctx: *mut c_void) -> u64,
    /// `Step::DestructureObjCoercible` (Cut 59): RequireObjectCoercible of an
    /// object pattern's value, pushing it on the object stack with a fresh
    /// excluded frame.
    pub destructure_obj_coercible: extern "C" fn(ctx: *mut c_void, value: u64) -> u64,
    /// `Step::DestructureObjKey` (Cut 59): the object pattern's constant key
    /// (read from the step payload); returns the property value bits.
    pub destructure_obj_key: extern "C" fn(ctx: *mut c_void, step: u64) -> u64,
    /// `Step::DestructureObjKeyComputed` (Cut 59): convert the popped key,
    /// record it in the exclusion set, and return the property value bits.
    pub destructure_obj_key_computed: extern "C" fn(ctx: *mut c_void, key: u64) -> u64,
    /// `Step::DestructureObjKeyStore` (Cut 59): push the converted key for
    /// the later `DestructureObjKeyGet`.
    pub destructure_obj_key_store: extern "C" fn(ctx: *mut c_void, key: u64) -> u64,
    /// `Step::DestructureObjKeyGet` (Cut 59): pop the stored key, convert it,
    /// record it in the exclusion set, and return the property value bits.
    pub destructure_obj_key_get: extern "C" fn(ctx: *mut c_void) -> u64,
    /// `Step::DestructureObjRest` (Cut 59): CopyDataProperties into a fresh
    /// rest object (the exclusion set read from the step payload), returning
    /// the rest object bits.
    pub destructure_obj_rest: extern "C" fn(ctx: *mut c_void, step: u64) -> u64,
    /// `Step::DestructureClose` (Cut 59): pop the innermost destructure
    /// iterator and close it when it was not exhausted.
    pub destructure_close: extern "C" fn(ctx: *mut c_void) -> u64,
    /// `Step::DestructureObjEnd` (Cut 59): pop the object pattern's base and
    /// its exclusion frame.
    pub destructure_obj_end: extern "C" fn(ctx: *mut c_void) -> u64,
    /// Cut 59: a compiled body's engine-error escape with a live destructure
    /// — close all active not-done destructure iterators (mirroring
    /// `run_inner`'s uncovered-error close, skipping when `destructure_stepping`)
    /// and clear the object-pattern stacks.
    pub destructure_close_all: extern "C" fn(ctx: *mut c_void) -> u64,
    /// `Step::CreateArguments` (Cut 60): build the body's `arguments` object
    /// (sloppy mapped — aliasing the formals through the capture context — or
    /// strict unmapped) and store it into the frame slot; `step` indexes the
    /// running body's `slot`/`mapped` payload.
    pub create_arguments: extern "C" fn(ctx: *mut c_void, step: u64) -> u64,
    /// `Step::TypeofTop` (Cut 60): compute the `typeof` string of the value
    /// (pops it) and return it. Never errors.
    pub typeof_top: extern "C" fn(ctx: *mut c_void, value: u64) -> u64,
    /// `Step::CallIntrinsic` for `%String.prototype.charCodeAt%`: the receiver
    /// (`this`, a String primitive per the compiled guard) and the Number
    /// argument; returns the code unit as a Number, or NaN out of range. Never
    /// errors, never triggers the collector.
    pub char_code_at: extern "C" fn(ctx: *mut c_void, this: u64, arg: u64) -> u64,
    /// `Step::CallIntrinsic` for `%String.prototype.split%`: the receiver (a
    /// String primitive per the compiled guard) and the String separator.
    /// Returns the result array, or the hole sentinel when the runtime fast
    /// path declines (the compiled site then takes the general call).
    pub string_split: extern "C" fn(ctx: *mut c_void, this: u64, separator: u64) -> u64,
    /// `Step::CallIntrinsic` for `%Array.prototype.indexOf%`: the raw receiver,
    /// the search element, and `fromIndex` (or `undefined`). Returns the index
    /// as a Number, or `undefined` to fall back (a hole, a sparse or non-Array
    /// receiver, or a non-Number `from`). Never errors.
    pub array_index_of: extern "C" fn(ctx: *mut c_void, this: u64, search: u64, from: u64) -> u64,
    /// `Step::CallIntrinsic` for `%String.prototype.indexOf%`: the String
    /// receiver, the String search, and `from` (a Number or `undefined`).
    /// Returns the index as a Number, or `undefined` (never a valid index) to
    /// fall back — a non-String receiver/search or a non-Number `from`.
    pub string_index_of: extern "C" fn(ctx: *mut c_void, this: u64, search: u64, from: u64) -> u64,
    /// `Step::CallIntrinsic` for `%String.prototype.slice%`: the String receiver
    /// and the start/end bounds (Numbers or `undefined`). Returns the sliced
    /// String, or `undefined` (never a valid slice result) to fall back — a
    /// non-String receiver or a non-Number bound.
    pub string_slice: extern "C" fn(ctx: *mut c_void, this: u64, start: u64, end: u64) -> u64,
    /// `Step::CallIntrinsic` for `%Map.prototype.get%`: the receiver and the key;
    /// returns the value (or `undefined` for a missing key), or the hole
    /// sentinel when the receiver is not a Map (the compiled site takes the
    /// general call, which throws). Never errors.
    pub map_get: extern "C" fn(ctx: *mut c_void, this: u64, key: u64) -> u64,
    /// `Step::CallIntrinsic` for `%Set.prototype.has%`: the receiver and the
    /// value; returns a Boolean, or the hole sentinel when the receiver is not a
    /// Set. Never errors.
    pub set_has: extern "C" fn(ctx: *mut c_void, this: u64, value: u64) -> u64,
    /// `Step::CallIntrinsic` for `%Map.prototype.has%`: the receiver and the
    /// key; returns a Boolean, or the hole sentinel when the receiver is not a
    /// Map. Never errors.
    pub map_has: extern "C" fn(ctx: *mut c_void, this: u64, key: u64) -> u64,
    /// `Step::CallIntrinsic` for `%Set.prototype.add%`: the receiver and the
    /// value; returns the receiver (the spec's return), or the hole sentinel
    /// when the receiver is not a Set. Never errors.
    pub set_add: extern "C" fn(ctx: *mut c_void, this: u64, value: u64) -> u64,
    /// `Step::CallIntrinsic` for `%Map.prototype.set%`: the receiver, key and
    /// value; returns the receiver (the spec's return), or the hole sentinel
    /// when the receiver is not a Map. Never errors.
    pub map_set: extern "C" fn(ctx: *mut c_void, this: u64, key: u64, value: u64) -> u64,
    /// `Step::CallIntrinsic` for `%Array.prototype.at%`: the receiver and the
    /// index; returns the element (or `undefined`), or the hole sentinel when
    /// the receiver is not a dense Array. Never errors.
    pub array_at: extern "C" fn(ctx: *mut c_void, this: u64, index: u64) -> u64,
    /// `Step::CallIntrinsic` for `%Array.prototype.includes%`: the receiver, the
    /// search element, and `fromIndex` (or `undefined`); returns a Boolean, or
    /// the hole sentinel to fall back. Never errors.
    pub array_includes: extern "C" fn(ctx: *mut c_void, this: u64, search: u64, from: u64) -> u64,
    /// `Step::CallIntrinsic` for `%Array.prototype.push%` (single element): the
    /// receiver and the value; returns the new length, or the hole sentinel to
    /// fall back. Never errors.
    pub array_push: extern "C" fn(ctx: *mut c_void, this: u64, value: u64) -> u64,
    /// `Step::CallIntrinsic` for `%Array.prototype.pop%`: the receiver;
    /// returns the popped element (or `undefined`), or the hole sentinel to
    /// fall back. Never errors.
    pub array_pop: extern "C" fn(ctx: *mut c_void, this: u64) -> u64,
    /// `Step::CallIntrinsic` for `%Array.prototype.reverse%`: the receiver;
    /// reverses a fully-populated dense Array in place and returns it, or the
    /// hole sentinel to fall back. Never errors.
    pub array_reverse: extern "C" fn(ctx: *mut c_void, this: u64) -> u64,
    /// A compiled `GetMemberName` with the `length` atom: the slots length of
    /// an IntegerIndexed receiver, or the canonical-NaN sentinel otherwise
    /// (the machine code falls back to the member-cell probe /
    /// `get_member_name`). Pure — no user code, no Vm mutation — so it never
    /// sets the pending byte.
    pub typed_array_length: extern "C" fn(ctx: *mut c_void, object: u64) -> u64,
    /// A compiled `GetMemberName` with the `length` atom on a String receiver:
    /// the code-unit count as a Number, or the canonical-NaN sentinel for any
    /// other receiver. A string's `length` is an own virtual property, so this
    /// narrow helper replaces the general `get_member_name` in a string loop.
    /// Pure — reads only the box.
    pub string_length: extern "C" fn(ctx: *mut c_void, object: u64) -> u64,
    /// `Step::GetSuperBase` (Cut 61): the this-binding check + the base (the
    /// home object's [[Prototype]] for a certified body, the env walk
    /// otherwise).
    pub get_super_base: extern "C" fn(ctx: *mut c_void) -> u64,
    /// `Step::ThisValue` (Cut 61): the current run's this binding — the
    /// certified frame slot or the Function env's binding.
    pub this_value: extern "C" fn(ctx: *mut c_void) -> u64,
    /// `Step::GetSuperName` (Cut 61): `base.name` with the this receiver.
    pub get_super_name: extern "C" fn(ctx: *mut c_void, base: u64, name: u64) -> u64,
    /// `Step::GetSuperComputed` (Cut 61): `base[key]` with the this receiver.
    pub get_super_computed: extern "C" fn(ctx: *mut c_void, base: u64, key: u64) -> u64,
    /// `Step::GetSuperComputedKeep` (Cut 61): like `get_super_computed`, with
    /// the converted key written at `stack[0]` for the write (the machine
    /// code advances sp past it, then pushes the returned value).
    pub get_super_computed_keep:
        extern "C" fn(ctx: *mut c_void, stack: u64, base: u64, key: u64) -> u64,
    /// `Step::AssignSuperName` (Cut 61): `super.x = v` / `super.x op= v`.
    pub assign_super_name:
        extern "C" fn(ctx: *mut c_void, op: u64, base: u64, name: u64, old: u64, value: u64) -> u64,
    /// `Step::AssignSuperComputed` (Cut 61): `super[k] = v` / `super[k] op= v`.
    pub assign_super_computed:
        extern "C" fn(ctx: *mut c_void, op: u64, base: u64, key: u64, old: u64, value: u64) -> u64,
    /// `Step::UpdateSuperName` (Cut 61): `super.x++`/`--` (prefix/postfix).
    pub update_super_name: extern "C" fn(
        ctx: *mut c_void,
        op: u64,
        prefix: u64,
        base: u64,
        name: u64,
        old: u64,
    ) -> u64,
    /// `Step::UpdateSuperComputed` (Cut 61): `super[k]++`/`--`.
    pub update_super_computed:
        extern "C" fn(ctx: *mut c_void, op: u64, prefix: u64, base: u64, key: u64, old: u64) -> u64,
    /// `Step::DeleteSuper` (Cut 61): `delete super.x` — always the
    /// ReferenceError (spec 13.5.1.2 step 4.b).
    pub delete_super: extern "C" fn(ctx: *mut c_void) -> u64,
    /// `Step::ResolveSuperRefName` (Cut 61): build the super reference on the
    /// var_ref_stack (update/logical-assign paths).
    pub resolve_super_ref_name: extern "C" fn(ctx: *mut c_void, name: u64) -> u64,
    /// `Step::ResolveSuperRefComputed` (Cut 61): the computed-key form.
    pub resolve_super_ref_computed: extern "C" fn(ctx: *mut c_void, base: u64, key: u64) -> u64,
    /// The fused plain-argument construct: the callee and its arguments in
    /// the JIT buffer (`argc` slots), with no VM argument vector. `sp` is the
    /// base the construct leaf may carve its frame from (the result slot in
    /// the per-step tier, the end of the argument run in the optimizing tier).
    pub construct_args:
        extern "C" fn(ctx: *mut c_void, callee: u64, args: *mut u64, argc: u64, sp: u64) -> u64,
    /// Core-body helpers (field order mirrors `jit::JitHelpers`): read their
    /// payload from `CoreBody::side`.
    pub core_object_fast: extern "C" fn(ctx: *mut c_void, site: u64, sp: u64) -> u64,
    pub core_closure: extern "C" fn(ctx: *mut c_void, site: u64, arg0: u64, arg1: u64) -> u64,
    pub core_enter_block: extern "C" fn(ctx: *mut c_void, site: u64) -> u64,
    pub core_per_iteration: extern "C" fn(ctx: *mut c_void, site: u64, mode: u64) -> u64,
    pub core_for_in_begin: extern "C" fn(ctx: *mut c_void, top: u64, end: u64, value: u64) -> u64,
    pub core_for_of_begin:
        extern "C" fn(ctx: *mut c_void, top: u64, end: u64, value: u64, cursor: u64) -> u64,
    pub core_for_binding: extern "C" fn(ctx: *mut c_void, site: u64, value: u64) -> u64,
    pub core_restore_per_iteration: extern "C" fn(ctx: *mut c_void) -> u64,
    pub core_resolve_ident_store: extern "C" fn(ctx: *mut c_void, name: u64) -> u64,
    pub core_set_function_name: extern "C" fn(ctx: *mut c_void, name: u64, value: u64) -> u64,
    pub core_bind_pattern: extern "C" fn(ctx: *mut c_void, site: u64, decl: u64, value: u64) -> u64,
    pub core_regexp_literal: extern "C" fn(ctx: *mut c_void, site: u64) -> u64,
    pub core_template_join: extern "C" fn(ctx: *mut c_void, site: u64, sp: u64) -> u64,
    pub core_tagged_template:
        extern "C" fn(ctx: *mut c_void, tag: u64, this: u64, site: u64) -> u64,
    pub core_completion_save: extern "C" fn(ctx: *mut c_void, handler: u64) -> u64,
    pub core_completion_restore: extern "C" fn(ctx: *mut c_void, handler: u64) -> u64,
    pub core_completion_list_begin: extern "C" fn(ctx: *mut c_void) -> u64,
    pub core_completion_list_end: extern "C" fn(ctx: *mut c_void) -> u64,
}

/// Print the closure-creation phase instrument's per-phase cycles
/// (`SLAG_CLOSURE_PHASES=1`). One line per phase: total and per closure.
pub fn dump_closure_phases() {
    crate::function::phases::dump();
}

/// Print the call-path census (`SLAG_CALL_CENSUS=1`): one compact line of
/// process-wide lane counts. Inert unless the variable is set.
pub fn dump_call_census() {
    crate::call_census::dump();
}

/// The runtime's slow-path table, installed into every `JitHook`.
pub static JIT_SLOW_PATHS: JitSlowPaths = JitSlowPaths {
    binary_slow,
    unary_slow,
    concat_strings,
    builder_bind,
    builder_store,
    builder_append,
    builder_length,
    builder_unwind,
    relational_slow,
    update_value_slow,
    update_value_slow_with_old,
    to_boolean_slow,
    tdz_error,
    gc_safepoint,
    get_member_name,
    get_member_map_slot,
    fill_member_read_record,
    fill_member_store_record,
    get_member_computed,
    set_member_name,
    set_member_computed,
    rmw_compound_computed,
    rmw_update_computed,
    call_slow,
    call_apply,
    apply_args_fill,
    leaf_call_probe,
    leaf_call_fill,
    leaf_call_env,
    certified_call,
    get_global,
    set_global,
    set_global_slot,
    load_ident,
    store_ident,
    typeof_ident,
    resolve_var_ident,
    put_var_reference,
    update_ident,
    update_member_name,
    update_member_computed,
    assign_member_name,
    assign_member_computed,
    fast_array_element_write,
    dense_array_append,
    set_member_slot,
    load_context,
    store_context,
    init_context,
    update_context,
    load_per_iter,
    store_per_iter,
    update_per_iter,
    get_var_reference,
    update_var_reference,
    put_var_reference_op,
    pop_var_reference,
    create_function,
    create_arrow,
    create_function_decl,
    new_target,
    regexp_literal,
    tail_call,
    args_base,
    args_push,
    args_spread,
    call_vector,
    construct,
    tagged_template,
    tail_call_vector,
    tail_call_self_vector,
    array_begin,
    array_element,
    array_spread,
    array_hole,
    array_end,
    array_fast,
    object_begin,
    object_fast,
    object_init_name,
    object_init_computed,
    object_key_to_property_key,
    object_method_name,
    object_method_computed,
    object_accessor_name,
    object_accessor_computed,
    object_spread,
    push_str,
    template_sub,
    template_join,
    push_const,
    load_const,
    enter_block,
    leave_block,
    enter_try,
    exit_try,
    return_control,
    break_control,
    continue_control,
    throw_control,
    finally_end,
    save_completion,
    restore_completion,
    catch_bind,
    dispatch_error,
    switch_disc,
    switch_test,
    for_in_begin,
    for_in_next,
    for_of_begin,
    for_of_next,
    for_of_next_bind_local,
    for_of_fast_next,
    for_of_close,
    for_of_close_all,
    enter_per_iteration,
    per_iteration,
    yield_suspend,
    await_suspend,
    destructure_begin,
    destructure_next,
    destructure_rest,
    destructure_obj_coercible,
    destructure_obj_key,
    destructure_obj_key_computed,
    destructure_obj_key_store,
    destructure_obj_key_get,
    destructure_obj_rest,
    destructure_close,
    destructure_obj_end,
    destructure_close_all,
    create_arguments,
    typeof_top,
    char_code_at,
    string_split,
    array_index_of,
    string_index_of,
    string_slice,
    map_get,
    set_has,
    map_has,
    set_add,
    map_set,
    array_at,
    array_includes,
    array_push,
    array_pop,
    array_reverse,
    typed_array_length,
    string_length,
    get_super_base,
    this_value,
    get_super_name,
    get_super_computed,
    get_super_computed_keep,
    assign_super_name,
    assign_super_computed,
    update_super_name,
    update_super_computed,
    delete_super,
    resolve_super_ref_name,
    resolve_super_ref_computed,
    construct_args,
    core_object_fast,
    core_closure,
    core_enter_block,
    core_per_iteration,
    core_for_in_begin,
    core_for_of_begin,
    core_for_binding,
    core_restore_per_iteration,
    core_resolve_ident_store,
    core_set_function_name,
    core_bind_pattern,
    core_regexp_literal,
    core_template_join,
    core_tagged_template,
    core_completion_save,
    core_completion_restore,
    core_completion_list_begin,
    core_completion_list_end,
};

/// The slack (in slots) reserved above a compiled body's working area on the
/// value stack: the member helpers push their stored value once per call, and
/// the JIT's own usage is bounded by `JitCompiledInfo::stack_usage`.
pub const JIT_STACK_SLACK: usize = 16;

/// Slots reserved above a compiled body's own working region for the frame of a
/// callee it inlines. The machine leaf-inline and the shared construct leaf
/// carve the callee's `frame + working area + JIT_STACK_SLACK` above the
/// caller's current `sp`; without this reserve the caller's buffer has only
/// `JIT_STACK_SLACK` free at its deepest call site and any callee with a frame
/// of its own fails the room check. Measured: the shared construct leaf could
/// only serve `frame + working <= 1`, so every real constructor fell back to
/// the private-buffer path (~20 ns each). A leaf needs no headroom (it makes no
/// calls), so only bodies that can call reserve it.
pub const JIT_INLINE_HEADROOM: usize = 4;

/// The maximum number of JIT frames nested on the native stack. Each runs
/// its frame/working region on `vm.stack`, so unbounded JIT nesting would
/// still consume native stack (one machine frame per level); deeper
/// recursion falls back to the interpreter.
pub const MAX_JIT_DEPTH: usize = 128;

/// The number of executed-work units a body must reach before it is
/// compiled. Each consult adds the body's straight-line step count and each
/// interpreted loop back edge adds the body's step count too, so work counts
/// interpreted steps rather than calls or iterations. A flat floor of this
/// value keeps tiny bodies from compiling after a few fast calls; the
/// size-scaled term in [`work_threshold_for`] makes larger bodies earn back
/// their proportionally larger compile.
///
/// `SLAG_JIT_WORK` overrides it for A/B measurement.
pub(crate) const JIT_WORK_THRESHOLD: u32 = 16_384;

/// Read a u32 tuning knob once, so a hot path never takes the environment
/// lock or allocates. `SLAG_JIT_WORK` / `SLAG_JIT_WORK_PER_STEP` override the
/// tier-up thresholds for A/B measurement.
fn env_u32(name: &str, default: u32) -> u32 {
    std::env::var(name)
        .ok()
        .and_then(|value| value.trim().parse().ok())
        .unwrap_or(default)
}

// Test-only: make every consult compile immediately on the current test
// thread. The JIT crate's e2e tests assert compiled call lanes after a single
// call, while the production tier-up policy deliberately keeps a short body
// interpreted; `JitCache::new` sets this in a test build so those tests keep
// exercising the lanes they name. Thread-local, so the few tests that assert
// the deferral policy can clear it without racing the rest of the suite. A
// `pub` fn (not `#[cfg(test)]`) because the jit crate is a dependency compiled
// without `cfg(test)`.
thread_local! {
    static FORCE_EAGER: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static EAGER_BUDGET_OFF: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// See [`FORCE_EAGER`].
#[doc(hidden)]
pub fn force_eager_compilation_for_tests() {
    FORCE_EAGER.with(|flag| flag.set(true));
    EAGER_BUDGET_OFF.with(|flag| flag.set(false));
}

/// Undo [`force_eager_compilation_for_tests`] on this thread: a test that
/// asserts the production tier-up policy calls this before running. It also
/// disables the bounded eager budget, so a unit test of the work gate sees the
/// gate rather than a first-consult compile.
#[doc(hidden)]
pub fn force_lazy_compilation_for_tests() {
    FORCE_EAGER.with(|flag| flag.set(false));
    EAGER_BUDGET_OFF.with(|flag| flag.set(true));
}

/// Restore the production policy on this thread: work-based tier-up plus the
/// bounded eager budget. A test that exercises the budget itself uses this
/// instead of the lazy seam.
#[doc(hidden)]
pub fn force_default_tiering_for_tests() {
    FORCE_EAGER.with(|flag| flag.set(false));
    EAGER_BUDGET_OFF.with(|flag| flag.set(false));
}

// M4-B4 diagnostic seam: count the call-site probes on this thread that
// resolved a compiled core-JIT callee entry into a leaf record (`[0]`) or a
// certified descriptor (`[1]`). Both are cold paths (a call site probes once per
// callee before its cached record gate hits), so the counters add no per-call
// cost; thread-local so parallel tests do not interfere.
thread_local! {
    static CORE_LANE_PROBES: std::cell::Cell<[u64; 2]> =
        const { std::cell::Cell::new([0, 0]) };
}

/// The core-JIT call-site probes resolved on this thread since the last reset.
#[doc(hidden)]
pub fn core_lane_probe_counts() -> (u64, u64) {
    CORE_LANE_PROBES.with(|counts| {
        let [leaf, certified] = counts.get();
        (leaf, certified)
    })
}

/// Reset [`core_lane_probe_counts`] on this thread.
#[doc(hidden)]
pub fn reset_core_lane_probe_counts() {
    CORE_LANE_PROBES.with(|counts| counts.set([0, 0]));
}

#[inline]
fn note_core_lane_probe(slot: usize) {
    if crate::ir::core_jit_active() {
        CORE_LANE_PROBES.with(|counts| {
            let mut current = counts.get();
            current[slot] = current[slot].saturating_add(1);
            counts.set(current);
        });
    }
}

fn eager_compilation() -> bool {
    FORCE_EAGER.with(|flag| flag.get())
}

pub(crate) fn work_threshold() -> u32 {
    if eager_compilation() {
        return 0;
    }
    static VALUE: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
    *VALUE.get_or_init(|| env_u32("SLAG_JIT_WORK", JIT_WORK_THRESHOLD))
}

/// Extra executed-work units required per body step. Compile cost grows with
/// the step count, so a body of `steps` steps must execute `steps * K`
/// interpreted steps before it compiles. Measured release compiles cost
/// ~0.1-0.16 ms per Step while interpreted steps cost ~10-40 ns, so without a
/// size-scaled gate the flat floor compiles bodies that cannot repay: on the
/// Octane churn rows 62 large bodies compiled through the work gate alone
/// accounted for 2.7 s of 3.2 s of codegen. `SLAG_JIT_WORK_PER_STEP` overrides
/// it (0 restores a flat work threshold; `SLAG_JIT_WORK=0` disables the gate).
const JIT_WORK_PER_STEP: u32 = 8_192;

fn work_per_step() -> u32 {
    static VALUE: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
    *VALUE.get_or_init(|| env_u32("SLAG_JIT_WORK_PER_STEP", JIT_WORK_PER_STEP))
}

/// The executed-work count `steps`-sized body must reach: the flat
/// [`JIT_WORK_THRESHOLD`], raised by the size-scaled term. A flat threshold of
/// 0 disables the work gate entirely, and the per-step term with it.
pub(crate) fn work_threshold_for(steps: usize) -> u32 {
    let base = work_threshold();
    if base == 0 {
        return 0;
    }
    let scaled = (steps as u64)
        .saturating_mul(work_per_step() as u64)
        .min(u32::MAX as u64) as u32;
    base.max(scaled)
}

/// The M4-C core-JIT executed-work floor, independent of the Step tier's
/// thresholds. A body must accumulate this much core work before it is
/// considered for compilation; `SLAG_CORE_JIT_WORK=0` disables the gate.
const CORE_JIT_WORK_THRESHOLD: u32 = 16_384;

/// Bootstrap and safety constants for the compile-cost estimate. The estimate
/// is refined by measured compile time per `compile_cost_units` once bodies
/// have compiled in this process, so the same model adapts across hosts. The
/// safety factor is modest: the smoothed rate is a mean over measured
/// compiles, and an inflated estimate both delays hot bodies and makes the
/// process-wide budget deny compiles that would fit.
const CORE_JIT_DEFAULT_MS_PER_UNIT: f64 = 0.15;
const CORE_JIT_BOOTSTRAP_UNITS: f64 = 128.0;
const CORE_JIT_FIXED_COMPILE_MS: f64 = 0.5;
// The process budget below is deliberately below the 5% target and the
// adaptive rate smooths outliers, so a small safety factor keeps estimates
// honest without over-reserving budget from hot bodies.
const CORE_JIT_ESTIMATE_SAFETY: f64 = 1.1;
const CORE_JIT_MIN_MS_PER_UNIT: f64 = 0.04;
const CORE_JIT_MAX_MS_PER_UNIT: f64 = 1.0;

/// Default interpreted core work units per millisecond, used to convert the
/// compile-cost estimate into an executed-work threshold. Calibrated for a
/// mix of tight loops (faster) and call/object-heavy bodies (slower).
const CORE_JIT_WORK_PER_MS_DEFAULT: u64 = 100_000;

/// The Step tier compiles a body after roughly this many invocations (its
/// per-step work threshold is `steps * 8192` and every call contributes
/// `steps` units). The core tier keeps the same invocation ceiling for small
/// bodies so a hot helper called from a tight loop — whose per-call work is
/// only one body length — is admitted on the same lifetime as the `Step`
/// tier instead of waiting for the compile-cost estimate (which is dominated
/// by fixed overhead for a tiny body). Larger bodies still use the
/// compile-cost-scaled threshold, which is stricter than this ceiling for
/// expensive compiles.
const CORE_JIT_INVOCATION_CAP: u64 = 8_192;

/// Bodies at or below this core instruction count use the invocation ceiling.
const CORE_JIT_SMALL_BODY_INSTS: usize = 128;

/// A small body containing a loop compiles once it reaches the flat work
/// floor: the wrapper around a hot loop is entered once and earns no second
/// consult (the `Step` tier's first-consult loop-body rule), and the
/// process-wide compile budget still bounds total compile time.
const CORE_JIT_LOOP_BODY_INSTS: usize = 128;

/// Default required ratio of executed interpreted work time to estimated
/// compile time before a body is admitted. With the estimate safety above, a
/// body compiles only after running for several times its compile cost.
const CORE_JIT_WORK_RATIO_DEFAULT: f64 = 2.0;

/// Default process-wide compile budget: estimated compile time may not exceed
/// this percentage of elapsed wall time (plus the bounded virtual head start
/// below). The rate and head start are calibrated so a short multi-second
/// workload has enough early allowance for its hot warm-up bodies while the
/// measured compile share stays under the 5% target.
const CORE_JIT_BUDGET_PCT_DEFAULT: f64 = 2.4;

/// Virtual elapsed-time head start for the compile budget. The Octane harness
/// warms up for about a second before scoring, and a short-lived process has
/// almost no elapsed time at its first hot body, so a pure elapsed-relative
/// budget would starve the warm-up bodies. This grants a bounded initial
/// allowance (~98 ms) and grows slowly enough that the total measured compile
/// time still stays below the 5% share target at multi-second durations.
const CORE_JIT_BUDGET_CREDIT_MS: f64 = 4_100.0;

fn env_u64(name: &str, default: u64) -> u64 {
    std::env::var(name)
        .ok()
        .and_then(|value| value.trim().parse().ok())
        .unwrap_or(default)
}

fn env_f64(name: &str, default: f64) -> f64 {
    std::env::var(name)
        .ok()
        .and_then(|value| value.trim().parse().ok())
        .unwrap_or(default)
}

fn core_jit_work_floor() -> u32 {
    static VALUE: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
    *VALUE.get_or_init(|| env_u32("SLAG_CORE_JIT_WORK", CORE_JIT_WORK_THRESHOLD))
}

fn core_jit_work_per_ms() -> u64 {
    static VALUE: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *VALUE.get_or_init(|| env_u64("SLAG_CORE_JIT_WORK_PER_MS", CORE_JIT_WORK_PER_MS_DEFAULT))
}

fn core_jit_invocation_cap() -> u64 {
    static VALUE: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *VALUE.get_or_init(|| env_u64("SLAG_CORE_JIT_INVOCATIONS", CORE_JIT_INVOCATION_CAP))
}

fn core_jit_work_ratio() -> f64 {
    static VALUE: std::sync::OnceLock<f64> = std::sync::OnceLock::new();
    *VALUE.get_or_init(|| env_f64("SLAG_CORE_JIT_WORK_RATIO", CORE_JIT_WORK_RATIO_DEFAULT))
}

fn core_jit_budget_pct() -> f64 {
    static VALUE: std::sync::OnceLock<f64> = std::sync::OnceLock::new();
    *VALUE.get_or_init(|| env_f64("SLAG_CORE_JIT_BUDGET_PCT", CORE_JIT_BUDGET_PCT_DEFAULT))
}

/// The compile-cost estimate's millisecond-per-unit ratio, a smoothed blend of
/// the bootstrap default and this process's measured compile time. Clamped so
/// one compile-time outlier cannot poison every later estimate.
fn core_jit_ms_per_unit() -> f64 {
    use std::sync::atomic::Ordering::Relaxed;
    let units = CORE_JIT_COMPILE_UNITS.load(Relaxed) as f64;
    let total_ms = CORE_JIT_COMPILE_NS.load(Relaxed) as f64 / 1e6;
    let ratio = (total_ms + CORE_JIT_DEFAULT_MS_PER_UNIT * CORE_JIT_BOOTSTRAP_UNITS)
        / (units + CORE_JIT_BOOTSTRAP_UNITS);
    ratio.clamp(CORE_JIT_MIN_MS_PER_UNIT, CORE_JIT_MAX_MS_PER_UNIT)
}

/// Compile-time estimate for `units` at `ms_per_unit`, including the fixed
/// overhead and the safety factor.
fn core_jit_estimate_ms(units: u64, ms_per_unit: f64) -> f64 {
    (CORE_JIT_FIXED_COMPILE_MS + units as f64 * ms_per_unit) * CORE_JIT_ESTIMATE_SAFETY
}

/// Estimated compile time in milliseconds for `core`, including a fixed
/// overhead, the adaptive per-unit rate and a safety factor for the budget
/// guard and admission threshold.
fn core_jit_estimate_compile_ms(core: &crate::ir::CoreBody) -> f64 {
    core_jit_estimate_ms(core.compile_cost_units(), core_jit_ms_per_unit())
}

/// Whether `spent_ms + est_ms` fits within `pct` percent of `elapsed_ms`.
/// `pct <= 0` disables the budget.
fn core_jit_budget_fits(elapsed_ms: f64, spent_ms: f64, est_ms: f64, pct: f64) -> bool {
    pct <= 0.0 || spent_ms + est_ms <= elapsed_ms * pct / 100.0
}

/// The process-wide compile budget's elapsed window in milliseconds.
fn core_jit_elapsed_ms() -> f64 {
    CORE_JIT_START
        .get_or_init(std::time::Instant::now)
        .elapsed()
        .as_secs_f64()
        * 1e3
}

/// Whether the process-wide compile budget allows spending `est_ms` more on a
/// compile: cumulative measured compile time plus this estimate must stay
/// within the configured percentage of elapsed wall time since process start.
fn core_jit_budget_allows(est_ms: f64) -> bool {
    use std::sync::atomic::Ordering::Relaxed;
    if eager_compilation()
        || CORE_JIT_ADMISSION_OVERRIDE
            .with(|cell| cell.get())
            .is_some()
    {
        return true;
    }
    let pct = core_jit_budget_pct();
    let elapsed_ms = core_jit_elapsed_ms() + CORE_JIT_BUDGET_CREDIT_MS;
    let spent_ms = CORE_JIT_COMPILE_NS.load(Relaxed) as f64 / 1e6;
    core_jit_budget_fits(elapsed_ms, spent_ms, est_ms, pct)
}

/// The executed core work a body must reach before compilation: the flat
/// floor, raised by the estimated compile cost converted to interpreted
/// runtime at the conservative work rate and required payback ratio. The core
/// tier never consults the Step tier's `steps.len()` thresholds,
/// `OPT_MAX_STEPS` or `prefer_register_tier`.
fn core_jit_work_threshold(core: &crate::ir::CoreBody) -> u64 {
    let floor = u64::from(core_jit_work_floor());
    let len = core.code.len() as u64;
    if core.loop_sites() > 0 && core.code.len() <= CORE_JIT_LOOP_BODY_INSTS {
        return floor.max(len);
    }
    let ratio = core_jit_work_ratio();
    if ratio <= 0.0 {
        return floor;
    }
    let est_ms = core_jit_estimate_compile_ms(core);
    if !est_ms.is_finite() || est_ms <= 0.0 {
        return floor;
    }
    let work_per_ms = core_jit_work_per_ms() as f64;
    let required = est_ms * ratio * work_per_ms;
    let required = if required >= u64::MAX as f64 {
        u64::MAX
    } else {
        required as u64
    };
    let mut threshold = floor.max(required);
    if core.code.len() <= CORE_JIT_SMALL_BODY_INSTS {
        let cap = len.saturating_mul(core_jit_invocation_cap());
        threshold = threshold.min(floor.max(cap));
    }
    threshold
}

/// Whether `core` has accumulated enough executed work (or the test build's
/// eager/override seam is active) to attempt compilation, together with the
/// work threshold in effect so a deferral can record the next work count to
/// consult at.
fn core_jit_admitted_with_threshold(core: &crate::ir::CoreBody) -> (bool, u64) {
    if eager_compilation() {
        return (true, 0);
    }
    if let Some(threshold) = CORE_JIT_ADMISSION_OVERRIDE.with(|cell| cell.get()) {
        return (core.jit_work() >= threshold, u64::from(threshold));
    }
    let generation = CORE_JIT_COMPILED_COUNT.load(std::sync::atomic::Ordering::Relaxed);
    let threshold = match core.cached_jit_threshold(generation) {
        Some(threshold) => threshold,
        None => {
            let threshold = core_jit_work_threshold(core);
            core.set_cached_jit_threshold(generation, threshold);
            threshold
        }
    };
    (
        threshold == 0 || u64::from(core.jit_work()) >= threshold,
        threshold,
    )
}

/// The body-size cap for compilation: [`JIT_MAX_COMPILE_STEPS`], or
/// `SLAG_JIT_MAX_STEPS` when set. A release build compiles far more cheaply
/// than the debug figure the cap was chosen on; the seam prices a larger cap
/// on a workload whose hot body is just over it (`zlib`'s emscripten code has
/// nine bodies between 1.3k and 20k steps).
///
/// The override is process-global and read once, so a test that exports
/// `SLAG_JIT_MAX_STEPS` builds bodies from the const while `lookup_info` uses
/// the variable's cap; the size-cap tests are not hermetic under that export.
fn max_compile_steps() -> usize {
    static VALUE: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *VALUE.get_or_init(|| {
        std::env::var("SLAG_JIT_MAX_STEPS")
            .ok()
            .and_then(|value| value.trim().parse().ok())
            .unwrap_or(JIT_MAX_COMPILE_STEPS)
    })
}

/// Wall-clock budget for *first-consult* loop-body compiles. A body that runs a
/// long loop has no second consult in which to earn a compile, so it would
/// stay interpreted for its whole life (Octane's `navier-stokes` and its grid
/// loops). Compiling every such body eagerly is what made `typescript` spend
/// ~62% of its run in Cranelift, so this is a bounded warm-up spend: once the
/// budget is exhausted, loop bodies tier up by work like any other. The budget
/// is actual compile time, because compile cost varies by two orders of
/// magnitude with body size; a step count cannot bound it.
static EAGER_COMPILE_NANOS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
const EAGER_COMPILE_BUDGET_MS: u64 = 100;
/// Only bodies at or below this size may use the eager budget. A 600-step
/// body's compile is a large fraction of the whole budget for one body.
const EAGER_MAX_STEPS: usize = 512;

fn eager_compile_budget_nanos() -> u64 {
    static VALUE: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *VALUE.get_or_init(|| {
        std::env::var("SLAG_JIT_EAGER_MS")
            .ok()
            .and_then(|value| value.trim().parse().ok())
            .unwrap_or(EAGER_COMPILE_BUDGET_MS)
            .saturating_mul(1_000_000)
    })
}

fn eager_max_steps() -> usize {
    static VALUE: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *VALUE.get_or_init(|| {
        std::env::var("SLAG_JIT_EAGER_STEPS")
            .ok()
            .and_then(|value| value.trim().parse().ok())
            .unwrap_or(EAGER_MAX_STEPS)
    })
}

fn eager_compile_allowed(steps: usize) -> bool {
    // In a test build's eager mode the thresholds are already zero, so the
    // budget has nothing to gate; a lazy test turns the budget off so it can
    // assert the work gate directly.
    if eager_compilation() || EAGER_BUDGET_OFF.with(|flag| flag.get()) {
        return false;
    }
    steps <= eager_max_steps()
        && EAGER_COMPILE_NANOS.load(std::sync::atomic::Ordering::Relaxed)
            < eager_compile_budget_nanos()
}

fn note_eager_compile(nanos: u64) {
    EAGER_COMPILE_NANOS.fetch_add(nanos, std::sync::atomic::Ordering::Relaxed);
}

/// The largest body (in steps) the JIT will compile at all. Compile cost is
/// roughly linear in a body's step count, and a body above this cap costs more
/// to compile than a pass over the workload repays, so the interpreter serves
/// it. Measured on deno's tsc probe (`.notes/archive/perf/non-leaf-jit.md` §6): in a debug
/// build the 567 compiled bodies cost **52.2 s** to compile, and the 125 of them
/// above this cap cost **36.6 s** of that (18 bodies over 256 steps alone cost
/// 17.3 s, the 2,277-step scanner ~2.8 s). Refusing them, two samples each in
/// one session: ungated **151.7 s**, this cap **129.7 s** (the two samples
/// agreeing to 0.2 s), and pre-`Unary` **136.4 s** — so the cap both removes the
/// regression the `Unary` slice's extra compiles caused and lands ahead of the
/// state before it. 514 of 567 bodies stay compiled; the compact loops that
/// probe's build wins (`--jit-bench` rows, the 2.4× leaf loop) are all far under
/// it — the claim that nothing worth compiling is refused does not survive the
/// release measurement below, which finds the opcost loops sitting just over.
/// A release build compiles ~10× cheaper, so the cap is conservative there — it
/// trades a bounded compile for an unbounded one, which is the property worth
/// keeping. A body containing a self-tail-call is exempt ([`body_has_self_tail
/// _call`]), because its iterations are unbounded within one call. The proxy is
/// the step count, so a `RunRegBody` (whose op list is inside the step) can hide
/// cost; the cap errs toward compiling it.
///
/// The calibration above is a **debug** measurement, and debug is not what
/// ships: the numbers it refuses are exactly the ones a release build compiles
/// cheaply. So the cap is per-profile — debug keeps the measured 128, release
/// gets the larger bound. Measured on the opcost family (per-file alternating
/// A/B against the 128 binary, 3 samples each, release): the seven rows whose
/// `bench()` body is 129-133 steps are refused at 128 and compile at 1024, where
/// they run 1.2×-2.0× faster — `array_push` 2.0×, `math_call` 2.0×, `set_has`
/// 1.9×, `obj_prop` 1.7×, `string_charat` 1.6×, `regexp_test` 1.2×,
/// `string_indexof` 1.0× — and no already-compiled row regressed. The
/// multi-thousand-step bodies the probe above names (the 2,277-step scanner)
/// stay refused at both. Note the step count is a body-wide proxy: a large
/// prologue around a small hot loop counts against it, which is the shape every
/// opcost row has.
#[cfg(debug_assertions)]
pub(crate) const JIT_MAX_COMPILE_STEPS: usize = 128;

/// Release's cap: see [`JIT_MAX_COMPILE_STEPS`]. Raised from 1024 after the
/// 2026-12-01 Octane run: `zlib`'s hot emscripten bodies are 1.3k-3k steps and
/// sat just over it, so the interpreter served the whole run (27 s). At 4096
/// they compile and it reads 14.5 s (1.9x); at 8192 the 7.7k-step body also
/// compiles and the row is 5.5% slower than at 4096, so the 3k body is the
/// knee. The size-scaled work threshold below is what keeps a large *cold*
/// body (typescript's compiler) from compiling merely because the cap allows
/// it.
#[cfg(not(debug_assertions))]
pub(crate) const JIT_MAX_COMPILE_STEPS: usize = 4096;

/// The `BinaryOp` variants in declaration order (a fieldless enum's
/// discriminant is its index — guaranteed by the language).
const BINARY_OPS: [BinaryOp; 22] = [
    BinaryOp::Exp,
    BinaryOp::Mul,
    BinaryOp::Div,
    BinaryOp::Rem,
    BinaryOp::Add,
    BinaryOp::Sub,
    BinaryOp::LeftShift,
    BinaryOp::RightShift,
    BinaryOp::UnsignedRightShift,
    BinaryOp::LessThan,
    BinaryOp::GreaterThan,
    BinaryOp::LessEqual,
    BinaryOp::GreaterEqual,
    BinaryOp::In,
    BinaryOp::Instanceof,
    BinaryOp::Equal,
    BinaryOp::NotEqual,
    BinaryOp::StrictEqual,
    BinaryOp::StrictNotEqual,
    BinaryOp::BitAnd,
    BinaryOp::BitXor,
    BinaryOp::BitOr,
];

/// The `UnaryOp` variants in declaration order (a fieldless enum's
/// discriminant is its index — guaranteed by the language). Only the
/// coercing kinds and `Not` are ever emitted as a `Step::Unary`
/// (`delete`/`void`/`typeof` lower to their own steps), but the table covers
/// every variant so the helper mirrors the interpreter's error for a stray
/// one.
const UNARY_OPS: [UnaryOp; 7] = [
    UnaryOp::Delete,
    UnaryOp::Void,
    UnaryOp::Typeof,
    UnaryOp::Plus,
    UnaryOp::Minus,
    UnaryOp::BitNot,
    UnaryOp::Not,
];

const UPDATE_OPS: [UpdateOp; 2] = [UpdateOp::Increment, UpdateOp::Decrement];

/// The `AssignOp` variants in declaration order (a fieldless enum's
/// discriminant is its index).
const ASSIGN_OPS: [AssignOp; 16] = [
    AssignOp::Assign,
    AssignOp::AddAssign,
    AssignOp::SubAssign,
    AssignOp::MulAssign,
    AssignOp::DivAssign,
    AssignOp::RemAssign,
    AssignOp::ExpAssign,
    AssignOp::LeftShiftAssign,
    AssignOp::RightShiftAssign,
    AssignOp::UnsignedRightShiftAssign,
    AssignOp::BitAndAssign,
    AssignOp::BitXorAssign,
    AssignOp::BitOrAssign,
    AssignOp::AndAssign,
    AssignOp::OrAssign,
    AssignOp::NullishAssign,
];

unsafe fn ctx_of(ctx: *mut c_void) -> &'static mut JitCallContext {
    // SAFETY: the Vm passes `&mut JitCallContext` on its stack for the
    // duration of the (synchronous) compiled call.
    unsafe { &mut *(ctx as *mut JitCallContext) }
}

/// Report an interpreter error through the per-call context and return the
/// placeholder value the compiled code discards.
/// The `CompiledBody` the control machinery routes against: the core carrier
/// when this is a compiled core body, else the running body itself.
fn control_body(ctx: &JitCallContext) -> *const crate::ir::CompiledBody {
    if ctx.carrier.is_null() {
        ctx.body
    } else {
        ctx.carrier
    }
}

fn slow_error(ctx: &mut JitCallContext, error: JsError) -> u64 {
    ctx.error = Some(error);
    ctx.pending = true;
    Value::Undefined.bits()
}

extern "C" fn binary_slow(ctx: *mut c_void, op: u64, a: u64, b: u64) -> u64 {
    let ctx = unsafe { ctx_of(ctx) };
    let agent = unsafe { &mut *ctx.agent };
    let op = BINARY_OPS
        .get(op as usize)
        .copied()
        .unwrap_or(BinaryOp::Add);
    match crate::expr::apply_binary(agent, op, &Value::from_bits(a), &Value::from_bits(b)) {
        Ok(value) => value.bits(),
        Err(error) => slow_error(ctx, error),
    }
}

/// The coercing unary operators' full semantics (`eval_unary_value`):
/// `+x`/`-x`/`~x` may call user code and may throw, so the compiled code
/// routes them here. `!x` lowers inline (a truthiness test plus a select) and
/// never reaches this helper; `delete`/`void`/`typeof` lower to their own
/// steps, and the table fallback mirrors the interpreter's error for them.
extern "C" fn unary_slow(ctx: *mut c_void, op: u64, value: u64) -> u64 {
    let ctx = unsafe { ctx_of(ctx) };
    let agent = unsafe { &mut *ctx.agent };
    let op = UNARY_OPS.get(op as usize).copied().unwrap_or(UnaryOp::Not);
    match crate::expr::eval_unary_value(agent, &op, Value::from_bits(value)) {
        Ok(value) => value.bits(),
        Err(error) => slow_error(ctx, error),
    }
}

extern "C" fn concat_strings(_ctx: *mut c_void, a: u64, b: u64) -> u64 {
    // The compiled `Add` fast path checked both operands' string tags, so
    // both are strings and the rope concat cannot throw. The 0 sentinel is
    // defense in depth for a non-string operand (unreachable from the
    // compiled path — a string value's bits are never 0).
    let a = Value::from_bits(a);
    let b = Value::from_bits(b);
    match (a.as_string(), b.as_string()) {
        (Some(a), Some(b)) => Value::String(crux::string::JsString::concat(&a, &b)).bits(),
        _ => 0,
    }
}

/// Seed the per-Vm string builder from `slot`.
extern "C" fn builder_bind(ctx: *mut c_void, slot: u64) -> u64 {
    let ctx = unsafe { ctx_of(ctx) };
    if ctx.vm.is_null() {
        return 0;
    }
    let vm = unsafe { &mut *ctx.vm };
    vm.builder_bind(slot as usize);
    0
}

/// Materialize the per-Vm string builder back into `slot`.
extern "C" fn builder_store(ctx: *mut c_void, slot: u64) -> u64 {
    let ctx = unsafe { ctx_of(ctx) };
    if ctx.vm.is_null() {
        return 0;
    }
    let vm = unsafe { &mut *ctx.vm };
    vm.builder_store(slot as usize);
    0
}

/// Append `right` to the builder owning `slot`, or run the exact
/// generic `slot = slot + right`. Returns the accumulator bits.
extern "C" fn builder_append(ctx: *mut c_void, slot: u64, right: u64) -> u64 {
    let ctx = unsafe { ctx_of(ctx) };
    if ctx.vm.is_null() {
        return right;
    }
    let agent = unsafe { &mut *ctx.agent };
    let vm = unsafe { &mut *ctx.vm };
    let right = Value::from_bits(right);
    if vm.builder_try_append(slot as usize, &right) {
        return right.bits();
    }
    match vm.builder_generic_add(agent, slot as usize, &right) {
        Ok(value) => value.bits(),
        Err(error) => slow_error(ctx, error),
    }
}

/// The compiled `BuilderLength` leaf: the length the builder owning `slot` is
/// accumulating (the in-loop `s.length` of a planned append loop), or the exact
/// `slot.length` when the builder is not owning it. Returns the length as a
/// Number value.
extern "C" fn builder_length(ctx: *mut c_void, slot: u64) -> u64 {
    let ctx = unsafe { ctx_of(ctx) };
    if ctx.vm.is_null() {
        return Value::Number(f64::NAN).bits();
    }
    let agent = unsafe { &mut *ctx.agent };
    let vm = unsafe { &mut *ctx.vm };
    match vm.builder_length(agent, slot as usize) {
        Ok(value) => value.bits(),
        Err(error) => slow_error(ctx, error),
    }
}

/// Flush the active append-loop builder on a compiled body's error path: the
/// accumulator slot must hold the string built so far when a `catch` observes
/// it. No-op when no builder is active.
extern "C" fn builder_unwind(ctx: *mut c_void) -> u64 {
    let ctx = unsafe { ctx_of(ctx) };
    if !ctx.vm.is_null() {
        let vm = unsafe { &mut *ctx.vm };
        vm.builder_unwind();
    }
    0
}

extern "C" fn relational_slow(ctx: *mut c_void, op: u64, a: u64, b: u64) -> u64 {
    let ctx = unsafe { ctx_of(ctx) };
    let agent = unsafe { &mut *ctx.agent };
    let op = BINARY_OPS
        .get(op as usize)
        .copied()
        .unwrap_or(BinaryOp::LessThan);
    match crate::expr::apply_binary(agent, op, &Value::from_bits(a), &Value::from_bits(b)) {
        Ok(value) => crux::convert::to_boolean(&value) as u64,
        Err(error) => {
            slow_error(ctx, error);
            0
        }
    }
}

extern "C" fn update_value_slow(ctx: *mut c_void, inc: u64, value: u64) -> u64 {
    let ctx = unsafe { ctx_of(ctx) };
    let agent = unsafe { &mut *ctx.agent };
    let inc = UPDATE_OPS
        .get(inc as usize)
        .copied()
        .unwrap_or(UpdateOp::Increment);
    match crate::ir::update_value(agent, &inc, &Value::from_bits(value)) {
        Ok((_, new)) => new.bits(),
        Err(error) => slow_error(ctx, error),
    }
}

extern "C" fn update_value_slow_with_old(
    ctx: *mut c_void,
    inc: u64,
    value: u64,
    out_old: *mut u64,
) -> u64 {
    let ctx = unsafe { ctx_of(ctx) };
    let agent = unsafe { &mut *ctx.agent };
    let inc = UPDATE_OPS
        .get(inc as usize)
        .copied()
        .unwrap_or(UpdateOp::Increment);
    match crate::ir::update_value(agent, &inc, &Value::from_bits(value)) {
        Ok((old_numeric, new)) => {
            if !out_old.is_null() {
                // SAFETY: the compiled caller passes the working-region slot
                // it will push the postfix result into; it stays traced.
                unsafe { *out_old = old_numeric.bits() };
            }
            new.bits()
        }
        Err(error) => slow_error(ctx, error),
    }
}

extern "C" fn to_boolean_slow(_ctx: *mut c_void, value: u64) -> u64 {
    // `ToBoolean` cannot throw.
    crux::convert::to_boolean(&Value::from_bits(value)) as u64
}

extern "C" fn tdz_error(ctx: *mut c_void) -> u64 {
    let ctx = unsafe { ctx_of(ctx) };
    slow_error(
        ctx,
        JsError::new(
            ErrorKind::ReferenceError,
            "Cannot access a binding before initialization".into(),
        ),
    )
}

/// The compiled-loop safe point: the machine code calls it when the heap's
/// allocation counter reached [`crux::heap::ALLOC_BUDGET`] (exactly the check
/// the interpreter makes at a loop back edge; the header reads the counter
/// itself so the call is skipped while nothing was allocated) or when the
/// termination ticker underflowed — the interval the interpreter has no
/// equivalent of, because a compiled loop is a host request's only check point.
/// When enough boxes were allocated since
/// the last check, run the real collection trigger. Can never set the
/// pending error — a GC runs no user code (finalizer callbacks are queued
/// as jobs). The leaf-call-cache records are cleared when a sweep actually
/// freed a box: a record matches its callee by payload, so a freed box whose
/// address a later allocation recycles could match it and apply the cached
/// verdict to the new object. A crossing that freed nothing — with the nursery
/// pacing minors, most of them — keeps the verdicts, so an allocating compiled
/// loop no longer re-probes its call sites on every budget crossing.
extern "C" fn gc_safepoint(ctx: *mut c_void) -> u64 {
    let ctx = unsafe { ctx_of(ctx) };
    // The termination request is read on every probe and before the budget: a
    // compiled loop has no other check point, so the read cannot be conditional
    // on a collection being due.
    if unsafe { &*ctx.agent }.is_terminating() {
        return slow_error(ctx, crate::agent::termination_error());
    }
    if !crux::heap::allocation_budget_exceeded() {
        return 0;
    }
    let agent = unsafe { &mut *ctx.agent };
    agent.maybe_collect();
    if crux::heap::take_swept_since_check() > 0 {
        agent.leaf_records.fill(LeafCallRecord::empty());
        // The side table's identities are id-based and survive a sweep, but
        // the record it shadows was just cleared, so keep the two in step and
        // release the bodies a dead slot was pinning.
        for cell in agent.certified_bodies.borrow_mut().iter_mut() {
            *cell = None;
        }
    }
    0
}

/// M1 member-probe census (`SLAG_MEMBER_STATS`): a diagnostic that
/// classifies, at the JIT's member helpers, why a compiled member read or store
/// missed to the helper. Inert (a `OnceLock` read and a branch) unless the
/// variable is set when the process starts. It answers the question in
/// `.notes/perf-call-member.md`: is the member cost dictionary-mode objects (a
/// shape redesign) or a shape cell that was never recorded (a bounded
/// store-path fix)?
mod member_stats {
    use std::sync::atomic::{AtomicU64, Ordering};

    pub const READ_NON_PLAIN: usize = 0;
    pub const READ_DICT: usize = 1;
    pub const READ_OWN_UNRECORDED: usize = 2;
    pub const READ_HOLE: usize = 3;
    pub const READ_OWN_PRESENT: usize = 4;
    pub const READ_PROTO: usize = 5;
    pub const READ_TOTAL: usize = 6;
    pub const STORE_SLOT: usize = 7;
    pub const STORE_NON_PLAIN: usize = 8;
    pub const STORE_DICT: usize = 9;
    pub const STORE_UNRECORDED: usize = 10;
    // Sub-buckets of `READ_PROTO` (a proto miss is also counted here once).
    pub const PROTO_GEN: usize = 11;
    pub const PROTO_IDENT_OTHER: usize = 12;
    pub const PROTO_NOIDENT_DEFERRED: usize = 13;
    pub const PROTO_NOIDENT_VECTOR: usize = 14;
    pub const N: usize = 15;

    static COUNTERS: [AtomicU64; N] = [const { AtomicU64::new(0) }; N];
    // 0 = unknown, 1 = off, 2 = on. A relaxed load keeps the hot path free when
    // the census is off (the engine runs helpers on one thread, so the benign
    // init race is harmless).
    static STATE: AtomicU64 = AtomicU64::new(0);

    pub fn on() -> bool {
        match STATE.load(Ordering::Relaxed) {
            0 => {
                let on = std::env::var("SLAG_MEMBER_STATS").is_ok_and(|value| value != "0");
                STATE.store(if on { 2 } else { 1 }, Ordering::Relaxed);
                on
            }
            1 => false,
            _ => true,
        }
    }

    pub fn bump(bucket: usize) {
        COUNTERS[bucket].fetch_add(1, Ordering::Relaxed);
    }

    pub fn dump() {
        if !on() {
            return;
        }
        const NAMES: [&str; N] = [
            "read_non_plain",
            "read_dict",
            "read_own_unrecorded",
            "read_hole",
            "read_own_present",
            "read_proto",
            "read_total",
            "store_slot",
            "store_non_plain",
            "store_dict",
            "store_unrecorded",
            "proto_gen_stale",
            "proto_ident_other",
            "proto_noident_deferred",
            "proto_noident_vector",
        ];
        let total = COUNTERS[READ_TOTAL].load(Ordering::Relaxed);
        for (bucket, name) in NAMES.iter().enumerate() {
            let count = COUNTERS[bucket].load(Ordering::Relaxed);
            let pct = if total == 0 {
                0.0
            } else {
                100.0 * count as f64 / total as f64
            };
            eprintln!("member\t{name}\t{count}\t{pct:.2}");
        }
    }
}

/// Print the M1 member-probe census (`SLAG_MEMBER_STATS`); inert otherwise.
pub fn dump_member_stats() {
    member_stats::dump();
}

/// C1 measurement (`SLAG_LANE_STATS`): a gated, sampled timer around the
/// certified-lane frame build. `certified_lane_inline` does the per-call work
/// C1 would move into CLIF — the `ecma_function` lookup, the scratch save, the
/// `vm.stack` resize, and the frame-fill loop — so this reports its average
/// cost per call and, times the `CertifiedCall` count, its total share of a
/// run. That is the number to justify (or rule out) the C1 rework before
/// touching the §21 traps. Inert unless the variable is set; samples one call
/// in `SAMPLE_INTERVAL` so the `Instant::now` cost does not move the reading.
pub(crate) mod lane_stats {
    use std::sync::atomic::{AtomicU64, Ordering};

    const SAMPLE_INTERVAL: u64 = 1024;

    static STATE: AtomicU64 = AtomicU64::new(0); // 0 unknown, 1 off, 2 on
    static START: AtomicU64 = AtomicU64::new(0);
    static CALLS: AtomicU64 = AtomicU64::new(0);
    static TICK: AtomicU64 = AtomicU64::new(0);
    static SAMPLES: AtomicU64 = AtomicU64::new(0);
    static PRE_CYCLES: AtomicU64 = AtomicU64::new(0);
    static RESTORE_CYCLES: AtomicU64 = AtomicU64::new(0);
    static WHOLE_CYCLES: AtomicU64 = AtomicU64::new(0);
    static CACHED_HITS: AtomicU64 = AtomicU64::new(0);
    static CACHED_MISSES: AtomicU64 = AtomicU64::new(0);

    // Per-phase laps of the frame build (see `lap`).
    pub const PH_LOOKUP: usize = 0;
    pub const PH_THIS: usize = 1;
    pub const PH_SCRATCH: usize = 2;
    pub const PH_RESIZE: usize = 3;
    pub const PH_FILL: usize = 4;
    pub const PH_CTX: usize = 5;
    pub const PH_COUNT: usize = 6;
    static PHASES: [AtomicU64; PH_COUNT] = [const { AtomicU64::new(0) }; PH_COUNT];

    /// A cycle-accurate timestamp. `Instant` on Windows has ~100 ns ticks, too
    /// coarse for a ~10 ns frame build; `rdtsc` resolves single cycles. On a
    /// non-x86 target it reports 0, which makes the ratio meaningless but the
    /// instrument inert (it only runs with the env var set).
    #[inline]
    pub fn now() -> u64 {
        #[cfg(target_arch = "x86_64")]
        {
            // SAFETY: `rdtsc` is always available on x86-64 and reads a
            // monotonically increasing counter; it has no memory effect.
            unsafe { core::arch::x86_64::_rdtsc() }
        }
        #[cfg(not(target_arch = "x86_64"))]
        {
            0
        }
    }

    #[inline]
    pub fn on() -> bool {
        match STATE.load(Ordering::Relaxed) {
            0 => {
                let on = std::env::var("SLAG_LANE_STATS").is_ok_and(|value| value != "0");
                STATE.store(if on { 2 } else { 1 }, Ordering::Relaxed);
                on
            }
            1 => false,
            _ => true,
        }
    }

    /// Count the call and decide whether this one is timed, using the on-switch
    /// the caller resolved once at the top-level activation. Returns
    /// `(on, sample_t0, mark)`; when off the timing atomics are untouched.
    #[inline]
    pub fn begin_with(on: bool) -> (bool, Option<u64>, Option<u64>) {
        if on && tick() {
            let first = now();
            (true, Some(first), Some(first))
        } else {
            (on, None, None)
        }
    }

    /// Count every call (the denominator) and decide whether this one is timed.
    #[inline]
    pub fn tick() -> bool {
        // Record the start of the measured window once (the first certified
        // call, i.e. after the compile spike).
        if START.load(Ordering::Relaxed) == 0 {
            START.store(now(), Ordering::Relaxed);
        }
        CALLS.fetch_add(1, Ordering::Relaxed);
        TICK.fetch_add(1, Ordering::Relaxed)
            .is_multiple_of(SAMPLE_INTERVAL)
    }

    pub fn note_pre(cycles: u64) {
        SAMPLES.fetch_add(1, Ordering::Relaxed);
        PRE_CYCLES.fetch_add(cycles, Ordering::Relaxed);
    }

    /// Whether the S3-A side table served the callee (vs the `ecma_functions`
    /// fallback). Only meaningful when the lane serves calls at all.
    pub fn note_cached(hit: bool) {
        if hit {
            CACHED_HITS.fetch_add(1, Ordering::Relaxed);
        } else {
            CACHED_MISSES.fetch_add(1, Ordering::Relaxed);
        }
    }

    pub fn note_whole(cycles: u64) {
        WHOLE_CYCLES.fetch_add(cycles, Ordering::Relaxed);
    }

    /// The post-call restore (`nested_frame`/env-field/cursor restore). Timed
    /// separately because `pre_cyc` stops at the callee entry.
    pub fn note_restore(cycles: u64) {
        RESTORE_CYCLES.fetch_add(cycles, Ordering::Relaxed);
    }

    /// Record the ticks since the previous lap into `phase` and advance the
    /// mark. A no-op on an unsampled call (`mark` is `None`).
    #[inline]
    pub fn lap(mark: &mut Option<u64>, phase: usize) {
        if let Some(prev) = *mark {
            let now = now();
            PHASES[phase].fetch_add(now.wrapping_sub(prev), Ordering::Relaxed);
            *mark = Some(now);
        }
    }

    pub fn dump() {
        if !on() {
            return;
        }
        let calls = CALLS.load(Ordering::Relaxed);
        let samples = SAMPLES.load(Ordering::Relaxed).max(1);
        let pre = PRE_CYCLES.load(Ordering::Relaxed) as f64 / samples as f64;
        let restore = RESTORE_CYCLES.load(Ordering::Relaxed) as f64 / samples as f64;
        let whole = WHOLE_CYCLES.load(Ordering::Relaxed) as f64 / samples as f64;
        // The clean share: total frame-build ticks (per-call mean x all calls)
        // over the whole measured execution window, same TSC timebase. `whole`
        // includes nested calls (a call's subtree), so it is not a denominator;
        // this is.
        let start = START.load(Ordering::Relaxed);
        let elapsed = if start == 0 {
            0
        } else {
            now().wrapping_sub(start)
        };
        let pre_all = pre * calls as f64;
        let share = if elapsed == 0 {
            0.0
        } else {
            100.0 * pre_all / elapsed as f64
        };
        eprintln!(
            "lane\tcalls\t{calls}\n\tlane\tsamples\t{samples}\n\tlane\tpre_cyc\t{pre:.1}\n\tlane\twhole_cyc(incl nested)\t{whole:.1}\n\tlane\tframe_build_pct_of_exec\t{share:.2}\n\tlane\tside_table_hit\t{}\n\tlane\tside_table_miss\t{}",
            CACHED_HITS.load(Ordering::Relaxed),
            CACHED_MISSES.load(Ordering::Relaxed)
        );
        const NAMES: [&str; PH_COUNT] = ["lookup", "this", "scratch", "resize", "fill", "ctx"];
        for (i, name) in NAMES.iter().enumerate() {
            let cyc = PHASES[i].load(Ordering::Relaxed) as f64 / samples as f64;
            eprintln!("\tlane\tphase_{name}\t{cyc:.1}");
        }
        eprintln!("\tlane\tphase_restore\t{restore:.1}");
    }
}

/// Print the C1 lane timer (`SLAG_LANE_STATS`); inert otherwise.
pub fn dump_lane_stats() {
    lane_stats::dump();
}

/// Per-compiled-body self time (`SLAG_BODY_STATS`): the steady-state profile
/// the watchdog sampler cannot give, because a sample in JIT-generated code
/// lands "outside" the executable image and resolves to no function. This keeps
/// a nesting stack across `certified_lane_inline` entries and attributes each
/// body's **self** cycles (its own `entry` minus the nested calls it made) to
/// its `body_site`, then dumps the top sites by self time. It runs on every
/// certified call (the nesting must be complete to compute self time), so it is
/// slow — a diagnostic run, not a timing one — and inert unless the variable is
/// set. `body_site` is opaque (a registration id); the frame size and call
/// count are printed to help identify the body.
pub(crate) mod body_stats {
    use std::cell::RefCell;
    use std::sync::atomic::{AtomicU64, Ordering};

    static STATE: AtomicU64 = AtomicU64::new(0); // 0 unknown, 1 off, 2 on

    struct Frame {
        site: u64,
        start: u64,
        child: u64,
    }

    #[derive(Clone)]
    struct Site {
        site: u64,
        frame: u32,
        name: String,
        /// The distinct member/ident names the body touches, rendered once, so
        /// `body_site` (opaque) can be matched to source by its property set.
        desc: String,
        calls: u64,
        self_c: u64,
    }

    #[derive(Default)]
    struct State {
        stack: Vec<Frame>,
        sites: Vec<Site>,
    }

    thread_local! {
        static ST: RefCell<State> = RefCell::new(State::default());
    }

    #[inline]
    fn now() -> u64 {
        #[cfg(target_arch = "x86_64")]
        {
            // SAFETY: `rdtsc` is always available on x86-64; no memory effect.
            unsafe { core::arch::x86_64::_rdtsc() }
        }
        #[cfg(not(target_arch = "x86_64"))]
        {
            0
        }
    }

    #[inline]
    pub fn on() -> bool {
        match STATE.load(Ordering::Relaxed) {
            0 => {
                let on = std::env::var("SLAG_BODY_STATS").is_ok_and(|value| value != "0");
                STATE.store(if on { 2 } else { 1 }, Ordering::Relaxed);
                on
            }
            1 => false,
            _ => true,
        }
    }

    /// A compact identity for an opaque body: the distinct member/ident names
    /// it touches (up to 8), rendered from their atoms. A richards method that
    /// reads `link,id,kind` names itself this way where `Function::name` is
    /// empty.
    fn describe(steps: &[crate::ir::Step]) -> String {
        use crate::ir::Step;
        let mut names: Vec<crux::string::AtomId> = Vec::new();
        for step in steps {
            let name = match step {
                Step::GetMemberName { name }
                | Step::AssignMemberName { name, .. }
                | Step::UpdateMemberName { name, .. }
                | Step::LoadIdent { name }
                | Step::StoreIdent { name }
                | Step::ResolveIdentStore { name } => *name,
                _ => continue,
            };
            if !names.contains(&name) {
                names.push(name);
                if names.len() >= 8 {
                    break;
                }
            }
        }
        let mut out = String::new();
        for (i, atom) in names.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            let text = crux::string::lookup(*atom);
            out.push_str(&String::from_utf16_lossy(text.as_slice()));
        }
        out
    }

    pub fn enter(
        site: u64,
        frame: u32,
        name: Option<&crux::string::JsString>,
        steps: &[crate::ir::Step],
    ) {
        ST.with(|st| {
            let mut st = st.borrow_mut();
            st.stack.push(Frame {
                site,
                start: now(),
                child: 0,
            });
            // On the first visit only, resolve the display name (a String alloc
            // per new body, not per call).
            if !st.sites.iter().any(|s| s.site == site) && st.sites.len() < 4096 {
                let name = name
                    .map(|n| String::from_utf16_lossy(n.as_slice()))
                    .unwrap_or_default();
                let desc = describe(steps);
                st.sites.push(Site {
                    site,
                    frame,
                    name,
                    desc,
                    calls: 0,
                    self_c: 0,
                });
            }
        });
    }

    pub fn leave() {
        ST.with(|st| {
            let mut st = st.borrow_mut();
            let now = now();
            let Some(frame) = st.stack.pop() else {
                return;
            };
            let total = now.wrapping_sub(frame.start);
            let self_c = total.saturating_sub(frame.child);
            if let Some(parent) = st.stack.last_mut() {
                parent.child += total;
            }
            // A body has one site, pre-created by `enter`.
            if let Some(site) = st.sites.iter_mut().find(|s| s.site == frame.site) {
                site.calls += 1;
                site.self_c += self_c;
            }
        });
    }

    pub fn dump() {
        if !on() {
            return;
        }
        ST.with(|st| {
            let st = st.borrow();
            let mut sites: Vec<Site> = st.sites.clone();
            sites.sort_by_key(|a| std::cmp::Reverse(a.self_c));
            let total_self: u64 = sites.iter().map(|s| s.self_c).sum();
            for s in sites.iter().take(20) {
                let share = if total_self == 0 {
                    0.0
                } else {
                    100.0 * s.self_c as f64 / total_self as f64
                };
                let self_avg = s.self_c as f64 / s.calls.max(1) as f64;
                let name: String = s.name.chars().take(40).collect();
                let desc: String = s.desc.chars().take(64).collect();
                eprintln!(
                    "body\tsite\t{}\tframe\t{}\tname\t{name}\tprops\t{desc}\tcalls\t{}\tself_pct\t{share:.2}\tself_avg_cyc\t{self_avg:.1}",
                    s.site, s.frame, s.calls
                );
            }
        });
    }
}

/// Print the per-body self-time profile (`SLAG_BODY_STATS`); inert otherwise.
pub fn dump_body_stats() {
    body_stats::dump();
}

/// M1: classify a compiled member read that reached the helper (see
/// `member_stats`). `described` mirrors the compiled shape probe's own test —
/// the map-keyed cell names this `(map, name)` — so the buckets separate a
/// dictionary-mode receiver, an own property the shape cell never recorded (a
/// bounded store-path gap), a constructor-presize hole, a prototype read whose
/// chain cell missed, and the case that should not occur (own and described).
fn classify_member_read(agent: &crate::agent::Agent, object: Value, name: crux::AtomId) -> usize {
    let Some(obj) = object.as_object() else {
        return member_stats::READ_NON_PLAIN;
    };
    let Some(map) = obj.map.get() else {
        return member_stats::READ_DICT;
    };
    let index = ((map.id() as usize) ^ (name as usize)) & (MEMBER_CELLS - 1);
    let cell = &agent.member_map_cells[index];
    let described = cell.map_id == map.id() && cell.name == name;
    if obj.has_own_property_atom(name) {
        if described {
            member_stats::READ_OWN_PRESENT
        } else {
            member_stats::READ_OWN_UNRECORDED
        }
    } else if described {
        member_stats::READ_HOLE
    } else {
        // A prototype read whose chain cell missed: split by whether an
        // identity cell exists (and is only stale on generation) or none does.
        member_stats::bump(classify_proto_miss(agent, &obj, name));
        member_stats::READ_PROTO
    }
}

/// M1: split a prototype-read miss by the chain cell's state. `ident` means the
/// per-receiver identity cell exists; the compiled guard then needs `generation
/// == recorded || named_version == 0`, so a stale generation is the identity
/// arm's fault. No identity cell means the MAP-keyed arm should serve it, which
/// only happens for a vector-free (`props_deferred`) or short dense-array
/// receiver — so a vector receiver is excluded by that gate.
fn classify_proto_miss(
    agent: &crate::agent::Agent,
    obj: &crux::object::JsObject,
    name: crux::AtomId,
) -> usize {
    let index = ((obj.id() as usize) ^ (name as usize)) & (MEMBER_CELLS - 1);
    let cell = &agent.member_chain_cells[index];
    if cell.id == obj.id() && cell.name == name {
        if cell.generation == obj.generation() || obj.named_version.get() == 0 {
            member_stats::PROTO_IDENT_OTHER
        } else {
            member_stats::PROTO_GEN
        }
    } else if obj.props_deferred.get() {
        member_stats::PROTO_NOIDENT_DEFERRED
    } else {
        member_stats::PROTO_NOIDENT_VECTOR
    }
}

/// M1: classify a compiled member store that fell to the full `SetMemberName`
/// (the shape store probe missed): a dictionary-mode receiver is a shape
/// redesign, a map-carrying one is a store cell never recorded.
fn classify_member_store(object: Value) -> usize {
    match object.as_object() {
        None => member_stats::STORE_NON_PLAIN,
        Some(obj) if obj.map.get().is_none() => member_stats::STORE_DICT,
        Some(_) => member_stats::STORE_UNRECORDED,
    }
}

extern "C" fn get_member_name(ctx: *mut c_void, object: u64, name: u64) -> u64 {
    let ctx = unsafe { ctx_of(ctx) };
    let agent = unsafe { &mut *ctx.agent };
    let object = Value::from_bits(object);
    let name = name as crux::AtomId;
    if member_stats::on() {
        member_stats::bump(member_stats::READ_TOTAL);
        member_stats::bump(classify_member_read(agent, object, name));
    }
    let vm = unsafe { &mut *ctx.vm };
    match vm.get_member_name(agent, object, name) {
        Ok(value) => value.bits(),
        Err(error) => slow_error(ctx, error),
    }
}

extern "C" fn get_member_map_slot(ctx: *mut c_void, object: u64, name: u64, slot: u64) -> u64 {
    let ctx = unsafe { ctx_of(ctx) };
    let agent = unsafe { &mut *ctx.agent };
    let vm = unsafe { &mut *ctx.vm };
    let object = Value::from_bits(object);
    let name = name as crux::AtomId;
    // The compiled shape probe validated the receiver's CURRENT map describes
    // `name` at `slot` (an ordinal >= INLINE_FIELDS; a map id pins the
    // descriptor layout, and the transition discipline puts the described
    // key's vector entry at the ordinal on every map-carrying object), so
    // read the map-described vector slot live — no full-Get re-derivation.
    // Warm the value cell like the map path's hit (the next read — and the
    // compiled probe — serves from it). A hole (a boilerplate pre-sized
    // field the body skipped — not an own property) or a divergent shape
    // falls back to the full Get (the prototype chain must be consulted).
    if let Some(obj) = object.as_object()
        && let Some(value) = obj.map_field(slot as usize)
    {
        agent.roots.member_value_cells[(obj.id() as usize ^ name as usize) & (MEMBER_CELLS - 1)]
            .set(MemberValueCell {
                id: obj.id(),
                name,
                generation: obj.generation(),
                value,
            });
        return value.bits();
    }
    match vm.get_member_name(agent, object, name) {
        Ok(value) => value.bits(),
        Err(error) => slow_error(ctx, error),
    }
}

extern "C" fn fill_member_read_record(
    _ctx: *mut c_void,
    record: u64,
    map_id: u64,
    slot: u64,
    name: u64,
) -> u64 {
    // SAFETY: `record` is a `MemberReadRecord` address baked by a compiled
    // `Op::MemberRead` site into `Agent::member_read_records` (valid for the
    // agent's lifetime); the site calls this only after resolving the shape on
    // its slow path. The record is a `(map id, name) -> in-fields slot` FACT
    // about an immutable map, so a torn or stale write only costs a miss.
    let rec = record as *mut crate::ir::MemberReadRecord;
    unsafe {
        (*rec).map_id = map_id;
        (*rec).name = name as u32;
        (*rec).slot = slot as u32;
    }
    0
}

extern "C" fn fill_member_store_record(
    _ctx: *mut c_void,
    record: u64,
    map_id: u64,
    slot: u64,
) -> u64 {
    // The `SLAG_PROP_IC` write-record fill: the compiled named store resolved
    // `(map_id, slot)` from the map cell on its cold update path; cache it
    // per-site so the next store is a hash-free map-id compare. The record is a
    // `(map id, slot)` FACT about an immutable map, so a torn write only misses.
    // SAFETY: `record` points into `Agent::member_store_records` (valid for the
    // agent's lifetime).
    let rec = record as *mut crate::ir::MemberStoreRecord;
    unsafe {
        (*rec).map_id = map_id;
        (*rec).slot = slot as u32;
    }
    0
}

/// `SLAG_JIT_SLOWCLASS`: classify the first slow-path computed-member calls —
/// the array state that made the compiled dense probe decline (dense flag,
/// `elem_len` vs `elements` length, hole at the key). Diagnostic only.
fn slowclass_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("SLAG_JIT_SLOWCLASS").is_some())
}

fn classify_slow_computed(op: &str, object: Value, key: Value) {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEEN: AtomicU64 = AtomicU64::new(0);
    let n = SEEN.fetch_add(1, Ordering::Relaxed);
    // The first 2000 calls in full, then a sample across the whole run.
    if n >= 2000 && !n.is_multiple_of(200_000) {
        return;
    }
    let ValueKind::Object(obj) = object.kind() else {
        eprintln!("slowclass-{op}: non-object receiver");
        return;
    };
    let dense_set = obj.array_dense.get().is_some();
    match &obj.kind {
        crux::object::ObjectKind::Array(slots) => {
            let elements = slots.elements();
            let idx = key.as_number().map(|n| n as isize);
            let in_elems = idx.map(|i| i >= 0 && (i as usize) < elements.len());
            let hole = idx
                .map(|i| i >= 0 && (i as usize) < elements.len() && elements[i as usize].is_hole())
                .unwrap_or(true);
            eprintln!(
                "slowclass-{op}: obj={} dense={dense_set} elem_len={} elems={} length={} key={idx:?} in_elems={in_elems:?} hole={hole}",
                obj.id,
                slots.elem_len.get(),
                elements.len(),
                slots.length.get(),
            );
        }
        _ => eprintln!("slowclass-{op}: obj={} dense={dense_set} non-array", obj.id),
    }
}

extern "C" fn get_member_computed(ctx: *mut c_void, object: u64, key: u64) -> u64 {
    let ctx = unsafe { ctx_of(ctx) };
    let agent = unsafe { &mut *ctx.agent };
    let vm = unsafe { &mut *ctx.vm };
    let object = Value::from_bits(object);
    let key = Value::from_bits(key);
    if slowclass_enabled() {
        classify_slow_computed("read", object, key);
    }
    match vm.get_member_computed(agent, object, key) {
        Ok(value) => value.bits(),
        Err(error) => slow_error(ctx, error),
    }
}

extern "C" fn set_member_name(ctx: *mut c_void, object: u64, name: u64, value: u64) -> u64 {
    let ctx = unsafe { ctx_of(ctx) };
    let object = Value::from_bits(object);
    let value = Value::from_bits(value);
    if member_stats::on() {
        member_stats::bump(classify_member_store(object));
    }
    if object.is_undefined() || object.is_null() {
        return slow_error(
            ctx,
            JsError::new(ErrorKind::TypeError, "Cannot set properties of null".into()),
        );
    }
    let agent = unsafe { &mut *ctx.agent };
    let vm = unsafe { &mut *ctx.vm };
    match vm.assign_member(
        agent,
        object,
        crate::ir::PropertyKeyName::Name(name as crux::AtomId),
        None,
        value,
        syntax::ast::AssignOp::Assign,
    ) {
        // `assign_member` pushed the result (the assignment's value); pop it
        // back so the interpreter's value stack stays balanced across the
        // JIT body's helpers.
        Ok(()) => match vm.stack.pop() {
            Some(result) => result.bits(),
            None => value.bits(),
        },
        Err(error) => slow_error(ctx, error),
    }
}

extern "C" fn set_member_computed(ctx: *mut c_void, object: u64, key: u64, value: u64) -> u64 {
    let ctx = unsafe { ctx_of(ctx) };
    let agent = unsafe { &mut *ctx.agent };
    let vm = unsafe { &mut *ctx.vm };
    let object = Value::from_bits(object);
    let key = Value::from_bits(key);
    let value = Value::from_bits(value);
    if slowclass_enabled() {
        classify_slow_computed("write", object, key);
    }
    match vm.assign_computed_plain(agent, object, key, value) {
        Ok(()) => match vm.stack.pop() {
            Some(result) => result.bits(),
            None => value.bits(),
        },
        Err(error) => slow_error(ctx, error),
    }
}

extern "C" fn rmw_compound_computed(
    ctx: *mut c_void,
    object: u64,
    key: u64,
    value: u64,
    op: u64,
) -> u64 {
    let ctx = unsafe { ctx_of(ctx) };
    let object = Value::from_bits(object);
    let key = Value::from_bits(key);
    let value = Value::from_bits(value);
    let op = ASSIGN_OPS
        .get(op as usize)
        .copied()
        .unwrap_or(AssignOp::AddAssign);
    let agent = unsafe { &mut *ctx.agent };
    let vm = unsafe { &mut *ctx.vm };
    match vm.compound_member_computed(agent, object, key, op, value) {
        Ok(()) => value.bits(),
        Err(error) => slow_error(ctx, error),
    }
}

extern "C" fn rmw_update_computed(ctx: *mut c_void, object: u64, key: u64, op: u64) -> u64 {
    let ctx = unsafe { ctx_of(ctx) };
    let object = Value::from_bits(object);
    let key = Value::from_bits(key);
    let op = UPDATE_OPS
        .get(op as usize)
        .copied()
        .unwrap_or(UpdateOp::Increment);
    let agent = unsafe { &mut *ctx.agent };
    let vm = unsafe { &mut *ctx.vm };
    match vm.update_member_computed(agent, object, key, op) {
        Ok(()) => Value::Undefined.bits(),
        Err(error) => slow_error(ctx, error),
    }
}

extern "C" fn call_slow(
    ctx: *mut c_void,
    callee: u64,
    this: u64,
    argc: u64,
    args: *mut u64,
    direct_eval: u64,
) -> u64 {
    let ctx = unsafe { ctx_of(ctx) };
    // G21: a self-call — the callee IS the running closure — runs the
    // compiled body directly, with a nested frame carved from `vm.stack`,
    // instead of re-entering the interpreter's call machinery
    // (`do_call_fast` -> `ordinary_call` -> `run_compiled_body` ->
    // `run_jit_body`: a fresh Vm take/return, an execution-context push, a
    // frame setup, a global-shadow walk, a root registration and a whole new
    // ctx) for every recursion level. The identity check is exact — a
    // self-call's callee is the running closure, so its body is this same
    // compiled body (`self_entry` names it). A termination request, a
    // non-eligible body, or the depth cap falls through to the interpreter
    // path below, which surfaces the error or runs interpreted.
    if ctx.self_inline_ok
        && direct_eval == 0
        && ctx.current_function != 0
        && callee == ctx.current_function
        && let Some(result) = self_call_inline(ctx, args, argc)
    {
        return result;
    }
    // A call to a *different* certified body takes the same shape: its machine
    // code runs directly, with a nested frame carved from `vm.stack`, instead
    // of the interpreter funnel. `None` (an ineligible or not-yet-compiled callee)
    // falls through to that funnel, which ports the callee and promotes it.
    // One decode serves both lanes below: only a function box is a candidate
    // for either, and a method call's callee is usually an engine builtin.
    let callee_function = match Value::from_bits(callee).kind() {
        ValueKind::Function(function) => Some(function),
        _ => None,
    };
    // A callee that is not an ECMAScript function — an engine builtin, a bound
    // function, a proxy — can never be a lane target. Gate the record probe on
    // the kind first: `record_certified` dereferences the callee's body site
    // through the box, all of it wasted on a builtin (method) call, the common
    // slow-call shape. The decoded function is reused by the lane below.
    if direct_eval == 0
        && let Some(function) = callee_function
        && matches!(function.kind, crux::function::FunctionKind::EcmaScript)
    {
        // Serving the record's cached verdict is only sound with every Vm
        // stack clear: a nested run's pending error is attributed through the
        // CALLER's try/boundary stacks, so with a `try` open a throwing callee
        // ran this way let its exception escape the caller's `catch` (test262
        // `super-must-be-called.js`). The compiled site gates its own
        // certified route the same way (`emit_leaf_cert_ready`); with a stack
        // open, derive the verdict instead.
        let cached = if unsafe { &*ctx.vm }.leaf_stacks_clear() {
            record_certified(ctx, callee)
        } else {
            None
        };
        let (info, same) = match cached {
            Some((info, same)) => (Some(info), same),
            None => (None, true),
        };
        let outcome = certified_lane_inline::<false>(
            ctx,
            callee,
            &function,
            this,
            args,
            argc,
            info.as_ref(),
            same,
        );
        if slow_trace_on() {
            use std::sync::atomic::{AtomicUsize, Ordering};
            static N: AtomicUsize = AtomicUsize::new(0);
            if N.fetch_add(1, Ordering::Relaxed) < 14 {
                eprintln!(
                    "slow: cached={} served={} err={}",
                    info.is_some(),
                    matches!(&outcome, Ok(Some(_))),
                    outcome.is_err()
                );
            }
        }
        match outcome {
            Ok(Some(result)) => return result,
            Ok(None) => {}
            Err(error) => return slow_error(ctx, error),
        }
    }
    // A registered builtin runs its handler directly on the JIT's argument
    // buffer: the `vm.stack` round trip (push `this`/callee/args, the funnel,
    // the truncate/pop) is the whole overhead this lane removes. The verdict
    // is the same per-function-id cell `fast_call_core` uses. A reentrant host
    // callback still needs its own activation, and a cross-realm call keeps
    // the general path (the callee's realm must be current for its handler).
    if direct_eval == 0
        && let Some(function) = callee_function
        && !unsafe { &*ctx.agent }.is_terminating()
        && unsafe { &*ctx.agent }.realm_count.get() == 1
    {
        let agent = unsafe { &mut *ctx.agent };
        let is_native = matches!(
            &function.kind,
            crux::function::FunctionKind::Builtin { call: Some(_), .. }
        );
        // SAFETY: the JIT passes a pointer into its own live stack buffer with
        // `argc` slots; the machine code is suspended for this call.
        let args_slice = unsafe { std::slice::from_raw_parts(args as *const Value, argc as usize) };
        let this_value = Value::from_bits(this);
        match agent.builtin_call_lookup(function.id(), is_native, function.resolver().is_some()) {
            crate::function::BuiltinCall::Handler {
                handler,
                reentrant: false,
            } => {
                return match handler(agent, &this_value, args_slice) {
                    Ok(value) => value.bits(),
                    Err(error) => slow_error(ctx, error),
                };
            }
            crate::function::BuiltinCall::Resolver => {
                if let Some((flag, data, is_reject)) = function.resolver() {
                    return match crate::builtins::promise::dispatch_resolver(
                        agent, flag, data, is_reject, args_slice,
                    ) {
                        Ok(value) => value.bits(),
                        Err(error) => slow_error(ctx, error),
                    };
                }
            }
            crate::function::BuiltinCall::Native { reentrant: false } => {
                if let crux::function::FunctionKind::Builtin {
                    call: Some(native), ..
                } = &function.kind
                {
                    return match native(agent as *mut Agent as *mut (), &this_value, args_slice) {
                        Ok(value) => value.bits(),
                        Err(error) => slow_error(ctx, error),
                    };
                }
            }
            _ => {}
        }
    }
    let argc = argc as usize;
    let agent = unsafe { &mut *ctx.agent };
    let vm = unsafe { &mut *ctx.vm };
    let entry_len = vm.stack.len();
    vm.stack.push(Value::from_bits(this));
    vm.stack.push(Value::from_bits(callee));
    // The arguments are pushed straight from the JIT buffer (no copy): the
    // buffer is only written by the machine code, which is suspended for
    // the duration of this synchronous helper, so it is stable even while
    // `vm.stack` reallocates.
    for i in 0..argc {
        // SAFETY: the JIT passes a pointer into its own (live) stack buffer
        // with `argc` slots.
        vm.stack.push(Value::from_bits(unsafe { *args.add(i) }));
    }
    if direct_eval == 0 {
        let callee_value = Value::from_bits(callee);
        let this_value = Value::from_bits(this);
        match vm.run_nested_call(agent, &callee_value, this_value, entry_len + 2, argc) {
            Ok(Some(result)) => {
                vm.stack.truncate(entry_len);
                return result.bits();
            }
            Ok(None) => {}
            Err(error) => {
                vm.stack.truncate(entry_len);
                return slow_error(ctx, error);
            }
        }
    }
    match vm.do_call_fast(agent, argc, direct_eval != 0) {
        Ok(()) => {
            // The general path withdrew the activation instead of performing
            // it in the dispatch frame; this helper's own frame is small, so
            // complete it here before reading the result. An engine builtin
            // that ran in place withdrew nothing, so the check is skipped.
            if vm.has_pending_call()
                && let Err(error) = vm.complete_pending_call(agent)
            {
                vm.stack.truncate(entry_len);
                return slow_error(ctx, error);
            }
            // `do_call_fast` replaced `[this, callee, args]` with the result.
            let result = match vm.stack.pop() {
                Some(value) => value,
                None => {
                    vm.stack.truncate(entry_len);
                    return slow_error(
                        ctx,
                        JsError::new(
                            ErrorKind::TypeError,
                            "the JIT call produced no result".into(),
                        ),
                    );
                }
            };
            debug_assert_eq!(vm.stack.len(), entry_len);
            result.bits()
        }
        Err(error) => {
            vm.stack.truncate(entry_len);
            slow_error(ctx, error)
        }
    }
}

/// G21: run the running body's compiled entry for a self-call (see
/// [`call_slow`]) — a nested frame carved from `vm.stack`, the caller's
/// working-area bound and array-index cursor swapped for its duration, and the
/// entry called on the shared ctx. Returns `None` when the call must fall back
/// to the interpreter path (the depth cap, a termination request, or an entry
/// the body does not have).
fn self_call_inline(ctx: &mut JitCallContext, args: *mut u64, argc: u64) -> Option<u64> {
    let agent = unsafe { &mut *ctx.agent };
    if agent.jit_depth >= MAX_JIT_DEPTH || agent.is_terminating() || ctx.self_entry == 0 {
        return None;
    }
    // SAFETY: `ctx.body` is the `Rc<CompiledBody>` the runtime holds for the
    // call's duration (see `JitCallContext::body`), and the machine code is
    // suspended for this synchronous helper.
    let body = unsafe { &*ctx.body };
    let scope = body.scope.as_ref()?;
    // SAFETY: `ctx.self_entry` is the entry `run_jit_body` obtained from the
    // cache for this same body.
    let entry = entry_from_word(ctx.self_entry);
    let argc = argc as usize;
    let args_ptr = args as *const Value;
    let stack_args = unsafe {
        let vm = &*ctx.vm;
        if argc == 0 {
            Some((vm.stack.len(), 0))
        } else {
            vm.stack_args_range(args_ptr, argc)
        }
    };
    // SAFETY: the JIT passes a pointer into its own live stack buffer with
    // `argc` slots (the machine code is suspended for this synchronous call).
    let args = unsafe { std::slice::from_raw_parts(args_ptr, argc) };
    let frame_len = scope.frame_size;
    let buf_len = frame_len + ctx.self_stack_usage as usize + JIT_STACK_SLACK + JIT_INLINE_HEADROOM;
    let copy_args = stack_args.is_none() && argc > 0;
    let arg_slots = if copy_args { argc } else { 0 };
    // C0c: the nested frame/working region is a `vm.stack` segment above the
    // caller's own region (which reserved the stack to `stack_cap`, so the
    // `resize` below cannot reallocate under either run's baked pointers). A
    // nest that would exceed the cap falls back to the funnel instead.
    let (buf_base, frame, saved_scratch) = unsafe {
        let vm = &mut *ctx.vm;
        let original_base = vm.stack.len();
        if original_base
            .saturating_add(arg_slots)
            .saturating_add(buf_len)
            > vm.stack_cap
        {
            return None;
        }
        // The per-activation scratch registers must not leak either way: a
        // caller mid-`switch` (fall-through), mid-optional-chain, mid-`s += e`
        // append loop, or writing an error span would otherwise have its live
        // values read by the nested body or clobbered by it. `save_scratch`
        // records the stack top (this segment's base) so `restore_scratch`
        // unwinds the segment along with the other cursors.
        let scratch = vm.save_scratch();
        ctx.activation = vm.activation_ptr();
        let base = if copy_args {
            let slot = vm.stack.len();
            let ptr = vm.stack.as_mut_ptr().add(slot);
            for (index, value) in args.iter().enumerate() {
                ptr.add(index).write(*value);
            }
            vm.stack.set_len(slot + argc);
            slot + argc
        } else {
            original_base
        };
        let target = base + buf_len;
        let cap = vm.stack_cap.max(target);
        if vm.stack.capacity() < cap {
            vm.stack.reserve(cap.saturating_sub(vm.stack.len()));
        }
        // Write the frame slots once through the raw pointer, then fill only
        // the working region with `Undefined` and publish the length: the
        // stack resize never touches the frame slots.
        let slots = vm.stack.as_mut_ptr().add(base);
        for slot in 0..frame_len {
            let value = if slot < scope.arity {
                args.get(slot).copied().unwrap_or(Value::Undefined)
            } else if scope.tdz_store.get(slot).copied().unwrap_or(false) {
                Value::uninitialized()
            } else {
                Value::Undefined
            };
            slots.add(slot).write(value);
        }
        for slot in frame_len..buf_len {
            slots.add(slot).write(Value::Undefined);
        }
        vm.stack.set_len(target);
        let args_loc = if let Some((start, count)) = stack_args {
            crate::frame::FrameArgsLoc::Stack {
                base: start as u32,
                count: count as u32,
            }
        } else if copy_args {
            crate::frame::FrameArgsLoc::Stack {
                base: original_base as u32,
                count: argc as u32,
            }
        } else {
            crate::frame::FrameArgsLoc::None
        };
        let frame = Frame {
            base: base as u32,
            len: frame_len as u32,
            offset: 0,
            args: args_loc,
            new_target: None,
            derived_this: false,
            legacy: false,
        };
        vm.push_frame(frame);
        (base, frame, scratch)
    };
    let buf_ptr = unsafe { (&mut *ctx.vm).stack.as_mut_ptr().add(buf_base) };
    let frame_ptr = buf_ptr as *mut c_void;
    let stack_ptr = unsafe { buf_ptr.add(frame_len) } as *mut c_void;
    // The nested run shares the caller's ctx, so two caller-owned cursors must
    // follow the nested region for the call's duration: `buf_end` (a leaf call
    // inside the nested body re-checks its room against it) and the array
    // index stack (a throw mid-literal must not leak an entry into the
    // caller). Both are restored on return.
    let saved_end = ctx.buf_end;
    ctx.buf_end = unsafe { buf_ptr.add(buf_len) } as *mut c_void;
    agent.jit_depth += 1;
    // SAFETY: `ctx` is the live per-call context the enclosing compiled body
    // passed to this helper; the entry expects exactly that ABI.
    let result = unsafe {
        entry(
            frame_ptr,
            stack_ptr,
            ctx as *mut JitCallContext as *mut c_void,
        )
    };
    agent.jit_depth -= 1;
    unsafe {
        let vm = &mut *ctx.vm;
        let popped = vm.pop_frame();
        debug_assert_eq!(popped, Some(frame));
        vm.restore_scratch(saved_scratch);
        ctx.activation = vm.activation_ptr();
    }
    ctx.buf_end = saved_end;
    Some(result)
}

/// Decode `callee` once for the lanes: a non-function or non-ECMAScript callee
/// can never be a lane target (its call returns a builtin result, not a run of
/// an ECMAScript body).
#[inline]
fn decode_lane_callee(callee: u64) -> Option<crux::handle::Handle<crux::function::Function>> {
    let callee_value = Value::from_bits(callee);
    let ValueKind::Function(function) = callee_value.kind() else {
        return None;
    };
    if !matches!(function.kind, crux::function::FunctionKind::EcmaScript) {
        return None;
    }
    Some(function)
}

/// The derived (non-side-table) callee resolution: the `ecma_functions`
/// lookup, the generator/async/class/construct eligibility gates and the
/// cross-realm `arguments` check. Outlined as one cold unit so the hot cached
/// lane does not carry it in its instruction footprint.
#[cold]
#[inline(never)]
fn resolve_derived_lane_callee(
    agent: &mut Agent,
    id: u64,
    construct: bool,
) -> Option<(
    std::rc::Rc<CompiledBody>,
    crate::env::EnvRef,
    bool,
    crux::handle::Handle<crux::object::JsObject>,
)> {
    let data = agent.ecma_function(&id)?;
    if data.is_generator || data.is_async {
        return None;
    }
    if construct {
        // C2: the construct gate (base kind, no fields/private methods, a
        // constructible definition with a non-lexical `this`, and the
        // shared-lane eligibility) — a non-leaf certified base constructor
        // is admitted here, unlike the leaf-only `construct_inline`.
        if !data.certified_construct_eligible() {
            return None;
        }
    } else if data.is_class_constructor {
        return None;
    }
    let body = data.ir.clone()?;
    let realm = data.realm;
    // A lane run pushes no execution context/realm, so `current_realm` stays
    // the caller's: a cross-realm callee must use the funnel, which pushes the
    // callee's realm. That realm is what error objects, intrinsic identities
    // and the unmapped-`arguments` object are built from (the TCO realm test:
    // a revoked Proxy invocation inside a cross-realm function must throw that
    // realm's TypeError).
    if !agent
        .current_realm()
        .is_ok_and(|current| current.as_ptr() == realm.as_ptr())
    {
        return None;
    }
    Some((body, data.environment, data.strict, realm.global_object))
}

/// The shared certified-body lane: a call (`construct == false`) or a base
/// constructor (`construct == true`) to a *different* certified body runs its
/// machine code directly on this ctx, with a nested frame carved from
/// `vm.stack`, instead of the interpreter funnel (`do_call_fast` ->
/// `ordinary_call` -> `run_compiled_body` -> `run_jit_body`, or
/// `step_construct_impl` -> `function::construct` -> `ordinary_construct`: a
/// pooled-Vm take/reset, an `ExecutionContext` push, a frame setup, a
/// `globals_unshadowed` walk and a whole new ctx). It is [`self_call_inline`]'s
/// shape generalised to any callee — the nested activation shares the caller's
/// `Vm`, and the gate (`certified_callee_eligible`, plus
/// `certified_construct_eligible` for a construct) is exactly the guarantee
/// that the body reads or writes none of the caller-owned state this lane does
/// not save. A construct creates the receiver (`construct_this_object`) and
/// applies the base-return rule. Returns `Ok(None)` when the callee is not an
/// eligible, already-compiled certified body (the caller then takes the
/// interpreter path, which ports and promotes it); `Err` only from
/// `construct_this_object`'s prototype read.
#[allow(clippy::too_many_arguments)]
fn certified_lane_inline<const CONSTRUCT: bool>(
    ctx: &mut JitCallContext,
    callee: u64,
    function: &crux::function::Function,
    this: u64,
    args: *mut u64,
    argc: u64,
    cached: Option<&CertifiedInlineInfo>,
    // Whether `callee` IS the closure the descriptor was probed from.
    same_callee: bool,
) -> Result<Option<u64>, JsError> {
    let callee_value = Value::from_bits(callee);
    // C1 measurement: time the frame build (everything above `entry`) on a
    // sampled basis. See `lane_stats`.
    let (stats_on, sample_t0, mut mark) = lane_stats::begin_with(ctx.lane_stats_on);
    let agent = unsafe { &mut *ctx.agent };
    if agent.jit_depth >= MAX_JIT_DEPTH || agent.is_terminating() {
        return Ok(None);
    }
    let Some(hook) = agent.jit_hook else {
        return Ok(None);
    };
    let id = function.id();
    let site = function.body_site();
    // The callee's execution context: the lane runs the compiled body without
    // pushing one, but a closure the body creates resolves its directive
    // prologue and source text through the running context. In an eval script
    // the caller's source is a different text whose offsets still fit the
    // callee's spans (so `"use strict"` would be read from the wrong slice).
    let (callee_realm, callee_source, callee_private, callee_script) = {
        let agent = unsafe { &*ctx.agent };
        let Some(data) = agent.ecma_function(&id) else {
            return Ok(None);
        };
        (
            data.realm,
            data.parse_text().cloned(),
            data.private_environment,
            data.declaring_script_or_module.clone(),
        )
    };
    // S3-A: the record's side table can hand back the compiled body its
    // verdict was derived from, skipping the `ecma_functions` lookup and its
    // `Rc` clone — the lane's per-call cost once the record is warm. Any
    // refusal falls through to the derived lookup below, never abandons the
    // lane.
    let cached_callee = if CONSTRUCT {
        None
    } else {
        cached.and_then(|info| resolve_cached_callee(agent, id, site, info, stats_on))
    };
    // Resolve the callee's registered record: a generator/async body's
    // call/construct produces an iterator or a promise rather than a run of
    // the body. A class constructor cannot be CALLED at all (the call gate
    // refuses it), but a base class constructor IS what the construct lane
    // runs.
    let (body, environment, strict, global) =
        if let Some((body, environment, strict, global)) = cached_callee {
            (body, environment, strict, global)
        } else {
            let Some(resolved) = resolve_derived_lane_callee(agent, id, CONSTRUCT) else {
                return Ok(None);
            };
            resolved
        };
    // The lane's gate: the self gate minus the `this` requirement (bound
    // below) plus the super/`ThisValue` machinery it cannot install. The
    // call-site probe already ran it (cached); the derived path re-runs it. A
    // construct already ran it inside `certified_construct_eligible` above, so
    // it is not re-scanned here.
    if cached.is_none() && !CONSTRUCT && !body.certified_callee_eligible() {
        return Ok(None);
    }
    // A core-JIT body with a handler table can hand the remainder of its
    // activation to the core interpreter (catch/finally bodies are not
    // lowered); this nested lane has no resume path, so let the funnel run it.
    if crate::ir::core_jit_active() && !body.handlers.is_empty() {
        return Ok(None);
    }
    let Some(scope) = body.scope.as_ref() else {
        return Ok(None);
    };
    // The cached record was filled for the callee's realm; if this call runs
    // under a different current realm the lane would run the callee with the
    // caller's realm (wrong error objects / intrinsics), so fall back to the
    // funnel that pushes the callee's realm. Single-realm runs skip the check.
    if agent.realm_count.get() > 1
        && !agent
            .current_realm()
            .is_ok_and(|current| current.global_object.id() == global.id())
    {
        return Ok(None);
    }
    // C1: the call-site probe cached the entry, `stack_usage` and the frame
    // descriptor, validated by the record's identity + code-generation gates.
    // A run's eviction is a boundary event (the compile that opens a run), not
    // a mid-run one, so the cached entry stays valid for the run and no
    // `lookup_info` re-consult is needed; the derived path (the `call_slow`
    // fallback) still compiles/promotes through the choke point.
    let (entry, stack_usage, frame_len) = if let Some(cached) = cached {
        // The box-address identity can match a recycled box whose descriptor
        // is another body's; the id is the exact discriminator.
        if cached.fill_ok == 0 || cached.body_site == 0 || cached.body_site != site {
            return Ok(None);
        }
        (
            entry_from_word(cached.entry),
            cached.stack_usage as usize,
            cached.frame_size as usize,
        )
    } else {
        // Compile (or promote) through the same choke point every other JIT
        // site uses; a below-threshold or sticky-refused body falls back here.
        let info_ptr = lookup_info_for(agent, hook, &body, true);
        if info_ptr.is_null() {
            return Ok(None);
        }
        // SAFETY: `lookup_info` just returned the cache's live entry, and no
        // frame is in flight to evict it (`in_flight` was true).
        let info = unsafe { &*info_ptr };
        // A deopt-bearing callee must not run in this lane: unlike the probe
        // path (`certified_verdict`) and `leaf_call_probe`, this derived
        // fallback has no deopt path of its own, so a `DISPATCH_DEOPT` from the
        // callee would be returned to the caller as if it were the call's
        // result. Refuse, and let the caller funnel through the interpreter,
        // which resumes the deopt (`run_jit_body`).
        if info.deopts {
            return Ok(None);
        }
        // SAFETY: `info.entry` is a code pointer the cache owns.
        let entry: JitEntry = unsafe { std::mem::transmute(info.entry) };
        (entry, info.stack_usage, scope.frame_size)
    };
    lane_stats::lap(&mut mark, lane_stats::PH_LOOKUP);
    let argc = argc as usize;
    let args_ptr = args as *const Value;
    // Locate the argument block before the frame is carved: the compiled
    // caller's operand area is a `vm.stack` segment, so the common pointer is
    // already a live stack range (traced with the Vm). A pointer outside the
    // stack is copied into the new frame segment below its slots.
    let stack_args = unsafe {
        let vm = &*ctx.vm;
        if argc == 0 {
            Some((vm.stack.len(), 0))
        } else {
            vm.stack_args_range(args_ptr, argc)
        }
    };
    // SAFETY: the JIT passes a pointer into its own live stack buffer with
    // `argc` slots (the machine code is suspended for this synchronous call).
    let args = unsafe { std::slice::from_raw_parts(args_ptr, argc) };
    let buf_len = frame_len + stack_usage + JIT_STACK_SLACK + JIT_INLINE_HEADROOM;
    // OrdinaryCallBindThis (spec 10.2.1.1) into the callee's `this` slot — the
    // same bind `setup_certified_frame` is handed by `ordinary_call`: strict
    // keeps the call's `this` as-is; sloppy coerces a nullish `this` to the
    // callee realm's global object and passes an object/function through. A
    // primitive receiver must be boxed (`to_object` allocates and can throw),
    // so that case falls back to the funnel instead. Resolved before the region
    // is carved so a refusal leaves no segment on the stack.
    let (strict, this_slot, arity) = match cached {
        Some(cached) => (
            cached.strict != 0,
            (cached.this_slot != NO_THIS_SLOT).then_some(cached.this_slot as usize),
            cached.arity as usize,
        ),
        None => (strict, scope.this_slot, scope.arity),
    };
    let this_value: Option<Value> = if CONSTRUCT {
        // C2: the receiver is created here — after every refusal above, so a
        // declined construct leaves no receiver behind (`construct_this_object`
        // reads the constructor's `prototype`, an observable getter). A direct
        // `new C()` passes the callee as `new.target` (the construct helper's
        // own new_target), so the lane needs no separate value.
        Some(crate::function::construct_this_object(
            agent,
            &callee_value,
        )?)
    } else if this_slot.is_some() {
        let this = Value::from_bits(this);
        Some(if strict {
            this
        } else {
            match this.kind() {
                ValueKind::Undefined | ValueKind::Null => Value::Object(global),
                ValueKind::Object(_) | ValueKind::Function(_) => this,
                _ => return Ok(None),
            }
        })
    } else {
        None
    };
    lane_stats::lap(&mut mark, lane_stats::PH_THIS);
    // The nested run reads the callee's environment, function and strictness
    // from the shared `Vm`, and a *different* body may use the shared scratch
    // registers (the `switch` discriminant, the statement-completion register,
    // the optional-chain short flag, the string builder, the register
    // accumulator, `ip`); `save_scratch` saves and resets them and
    // `restore_scratch` puts the caller's back, so neither run sees the
    // other's. It runs before the region is carved so `restore_scratch` unwinds
    // the segment along with the other cursors.
    //
    // A callee with `handlers` owns a `try`, whose `EnterTry` frames live on
    // the shared `Vm::try_stack` — and an uncaught throw inside it scans that
    // stack against *this* body's handler table. Such a run takes the C3a
    // isolation: park the caller's control state when it holds any, and clear
    // whatever the callee abandons on an abrupt exit. A callee without
    // `handlers` cannot touch those stacks (the gate), so the common call keeps
    // the one-length fast path.
    let callee_control = !body.handlers.is_empty();
    let copy_args = stack_args.is_none() && argc > 0;
    let arg_slots = if copy_args { argc } else { 0 };
    let (scratch, control_free, buf_base) = unsafe {
        let vm = &mut *ctx.vm;
        let base = vm.stack.len();
        // C0c: the region is a `vm.stack` segment above the caller's own
        // region, which reserved the stack to `stack_cap` so the `resize`
        // below cannot reallocate under either run's baked pointers. A nest
        // that would exceed the cap falls back to the funnel.
        if base.saturating_add(arg_slots).saturating_add(buf_len) > vm.stack_cap {
            return Ok(None);
        }
        let control_free = if callee_control {
            vm.is_control_free()
        } else {
            true
        };
        let mut scratch = if control_free {
            vm.save_scratch()
        } else {
            vm.save_scratch_full()
        };
        scratch.mark_env_swapped();
        vm.activation.lexical_env = environment;
        vm.env_stack.reset(environment);
        vm.activation.body_context = Some(environment);
        vm.activation.current_function = Some(callee_value);
        vm.activation.strict = strict;
        (scratch, control_free, base)
    };
    let activation = unsafe { (&mut *ctx.vm).activation_ptr() };
    lane_stats::lap(&mut mark, lane_stats::PH_SCRATCH);
    let frame = unsafe {
        let vm = &mut *ctx.vm;
        let original_base = buf_base;
        let buf_base = if copy_args {
            // The incoming pointer was outside `vm.stack` (a host or native
            // buffer): reserve the original arguments at the caller's stack
            // top so the frame records a live, traced stack range.
            let slot = vm.stack.len();
            let ptr = vm.stack.as_mut_ptr().add(slot);
            for (index, value) in args.iter().enumerate() {
                ptr.add(index).write(*value);
            }
            vm.stack.set_len(slot + argc);
            slot + argc
        } else {
            original_base
        };
        // The caller's compiled activation pinned `vm.stack` to `stack_cap`
        // (`run_jit_body`/`run_jit_leaf`/`run_inner`), so extending the stack
        // to `buf_base + buf_len` cannot reallocate the backing buffer under
        // its baked pointers and the per-call `reserve` that used to re-pin it
        // is redundant. The capacity check keeps the raw write safe even if
        // that invariant is ever broken.
        debug_assert!(
            vm.stack.capacity() >= vm.stack_cap,
            "the caller's activation must pin vm.stack to stack_cap"
        );
        let target = buf_base + buf_len;
        if vm.stack.capacity() < target {
            vm.stack.reserve(target - vm.stack.len());
        }
        // Write each frame slot once and the working region with `Undefined`:
        // `Value`'s validity invariant is never asserted on bytes that hold no
        // value yet, and the frame slots are never rewritten by a second pass.
        let slots = vm.stack.as_mut_ptr().add(buf_base);
        for slot in 0..frame_len {
            let value = if Some(slot) == this_slot {
                this_value.unwrap_or(Value::Undefined)
            } else if slot < arity.min(argc) {
                args.get(slot).copied().unwrap_or(Value::Undefined)
            } else if match cached {
                Some(cached) => cached.tdz_mask >> slot & 1 == 1,
                None => scope.tdz_store.get(slot).copied().unwrap_or(false),
            } {
                Value::uninitialized()
            } else {
                Value::Undefined
            };
            // SAFETY: `slots` points at a `frame_len + stack_usage + slack`
            // segment on `vm.stack` whose backing allocation is pinned.
            slots.add(slot).write(value);
        }
        for slot in frame_len..buf_len {
            // SAFETY: see above; this is the working region.
            slots.add(slot).write(Value::Undefined);
        }
        vm.stack.set_len(target);
        let args_loc = if let Some((start, count)) = stack_args {
            crate::frame::FrameArgsLoc::Stack {
                base: start as u32,
                count: count as u32,
            }
        } else if copy_args {
            crate::frame::FrameArgsLoc::Stack {
                base: original_base as u32,
                count: argc as u32,
            }
        } else {
            crate::frame::FrameArgsLoc::None
        };
        let frame = Frame {
            base: buf_base as u32,
            len: frame_len as u32,
            offset: 0,
            args: args_loc,
            new_target: CONSTRUCT.then_some(callee_value),
            derived_this: false,
            legacy: false,
        };
        vm.push_frame(frame);
        frame
    };
    let buf_ptr = unsafe { (&mut *ctx.vm).stack.as_mut_ptr().add(frame.base as usize) };
    lane_stats::lap(&mut mark, lane_stats::PH_RESIZE);
    lane_stats::lap(&mut mark, lane_stats::PH_FILL);
    let frame_ptr = buf_ptr as *mut c_void;
    let stack_ptr = unsafe { buf_ptr.add(frame_len) } as *mut c_void;
    let (apply_builtin_bits, call_builtin_bits) =
        if cached.map_or(body.has_call_apply, |c| c.has_call_apply != 0) {
            (ctx.realm_apply_bits, ctx.realm_call_bits)
        } else {
            (0, 0)
        };
    let intrinsic_bits = if cached.map_or(body.has_call_intrinsic, |c| c.has_call_intrinsic != 0) {
        ctx.realm_intrinsic_bits
    } else {
        ZERO_INTRINSIC_BITS.as_ptr()
    };
    // The frame-reading Rust helpers (`builder_bind`/`builder_store`,
    // `create_function_decl`) resolve `frame_get` through the pushed frame;
    // `Step::CreateArguments` reads the activation's frame-recorded argument
    // range (set above) through `Vm::current_call_args`.
    let global_bits = Value::Object(global).bits();
    // The realm's %String.prototype% word is a per-run snapshot the compiled
    // string member read keys its cell by. A callee in the CALLER's realm
    // shares the snapshot the caller's context already holds — re-resolving
    // it here is a realm lookup and a cache probe on every nested call. The
    // globals are the realm identity the lane already resolved (the callee's
    // `realm.global_object` against the parent context's); a cross-realm
    // callee recomputes it from the agent's current realm instead.
    let string_prototype_bits =
        if global.as_ptr() as *mut c_void == ctx.global_object && ctx.realm_string_bits != 0 {
            ctx.realm_string_bits
        } else {
            string_prototype_bits(agent)
        };
    // The nested context installs `body` as the running function, so the
    // self-call lane it can take is *this* body's — not the caller's. Mirror
    // `run_jit_body`: the path is enabled only for a body whose frame has no
    // `this`/`arguments` slot and no hazard step, because `self_call_inline`
    // rebuilds the frame from the arguments alone and would leave the `this`
    // slot `undefined`. Resolved before the context literal so no lazy call
    // sits between sourcing `error` and storing it into the context.
    let globals_unshadowed = cached.map_or_else(
        || globals_unshadowed_for(&body, environment),
        |c| same_callee && c.globals_unshadowed != 0,
    );
    let self_ok = match cached {
        Some(cached) => cached.self_ok != 0,
        None => body.self_call_eligible(),
    };
    // A core-JIT callee's handler table is instruction-indexed and lives on
    // the `CoreBody`'s carrier: hand the nested entry that carrier (kept alive
    // through the call by the cached core body on `body`) so `control_body(ctx)`
    // routes core instructions against the right ranges.
    let nested_carrier = if crate::ir::core_jit_active() {
        crate::ir::core_body_ref(&body).carrier.as_ref() as *const crate::ir::CompiledBody
    } else {
        std::ptr::null()
    };
    let error = none_jit_error();
    let mut nested = JitCallContext {
        pending: false,
        error,
        agent: ctx.agent,
        vm: ctx.vm,
        activation,
        global_object: global.as_ptr() as *mut c_void,
        global_value_cells: ctx.global_value_cells,
        member_value_cells: ctx.member_value_cells,
        computed_read_cells: ctx.computed_read_cells,
        member_map_cells: ctx.member_map_cells,
        member_chain_cells: ctx.member_chain_cells,
        member_chain_map_cells: ctx.member_chain_map_cells,
        globals_unshadowed,
        buf_end: (buf_ptr as usize + buf_len * std::mem::size_of::<Value>()) as *mut c_void,
        leaf_epoch: 0,
        leaf_records: ctx.leaf_records,
        member_read_records: ctx.member_read_records,
        member_store_records: ctx.member_store_records,
        leaf_gen: ctx.leaf_gen,
        body: std::rc::Rc::as_ptr(&body),
        carrier: nested_carrier,
        tail: false,
        current_function: callee,
        self_entry: if self_ok { entry as usize as u64 } else { 0 },
        self_stack_usage: stack_usage as u64,
        self_inline_ok: self_ok,
        apply_builtin_bits,
        call_builtin_bits,
        intrinsic_bits,
        string_prototype_bits,
        dispatch_value: 0,
        suspension: None,
        suspend_sp: 0,
        global_bits,
        resume_kind: 0,
        resume_ip: 0,
        reg_resume: 0,
        resume_sp: 0,
        resume_value: 0,
        gc_ticks: JIT_GC_PROBE_INTERVAL,
        alloc_count: ctx.alloc_count,
        spec_step: u64::MAX,
        realm_intrinsic_bits: ctx.realm_intrinsic_bits,
        realm_apply_bits: ctx.realm_apply_bits,
        realm_call_bits: ctx.realm_call_bits,
        realm_string_bits: string_prototype_bits,
        lane_stats_on: ctx.lane_stats_on,
        body_stats_on: ctx.body_stats_on,
    };
    let callee_context = crate::context::ExecutionContext {
        function: Some(callee_value),
        realm: callee_realm,
        script_or_module: callee_script,
        lexical_environment: environment,
        variable_environment: environment,
        private_environment: callee_private,
        source: callee_source,
        annex_b_hoistable: Default::default(),
        arguments_object: Default::default(),
        position: None,
    };
    agent.roots.execution_context_stack.push(callee_context);
    agent.jit_depth += 1;
    lane_stats::lap(&mut mark, lane_stats::PH_CTX);
    if let Some(t0) = sample_t0 {
        lane_stats::note_pre(lane_stats::now().wrapping_sub(t0));
    }
    let body_stats_on = ctx.body_stats_on;
    if body_stats_on {
        body_stats::enter(
            function.body_site(),
            frame_len as u32,
            function.name.as_ref(),
            &body.steps,
        );
    }
    // SAFETY: `nested` is the live per-call context the entry expects.
    let result = unsafe {
        entry(
            frame_ptr,
            stack_ptr,
            (&mut nested as *mut JitCallContext) as *mut c_void,
        )
    };
    let restore_t0 = sample_t0.map(|_| lane_stats::now());
    agent.jit_depth -= 1;
    let popped_context = agent.roots.execution_context_stack.pop();
    debug_assert!(popped_context.is_some());
    if let Some(t0) = sample_t0 {
        lane_stats::note_whole(lane_stats::now().wrapping_sub(t0));
    }
    if body_stats_on {
        body_stats::leave();
    }
    unsafe {
        let vm = &mut *ctx.vm;
        let popped = vm.pop_frame();
        debug_assert_eq!(popped, Some(frame));
        if control_free && callee_control {
            vm.clear_control_state();
        }
        // A callee building an argument vector (`ArgsBase`/`ArgsPush`, a
        // `Call`, `Construct`, a tagged template) appends above the caller's
        // entries; `restore_scratch`'s watermark unwinds whatever an abrupt
        // exit left behind (and a caller mid-`ArgsSpread` keeps its own
        // half-built vector below them).
        vm.restore_scratch(scratch);
    }
    if let Some(t0) = restore_t0 {
        lane_stats::note_restore(lane_stats::now().wrapping_sub(t0));
    }
    if nested.pending {
        return Ok(Some(slow_error(
            ctx,
            nested.error.take().expect("a pending JIT error is present"),
        )));
    }
    debug_assert!(
        !nested.tail,
        "the certified-call gate excludes the tail steps that set ctx.tail"
    );
    debug_assert!(
        result != DISPATCH_SUSPEND,
        "the certified-call gate excludes the suspend steps"
    );
    // C2: a base constructor's return rule (spec 10.2.1 [[Construct]] steps
    // 15-21): an object/function return wins; anything else falls back to the
    // receiver the lane created. A call returns the value unchanged.
    if CONSTRUCT {
        let value = Value::from_bits(result);
        return Ok(Some(
            match value.kind() {
                ValueKind::Object(_) | ValueKind::Function(_) => value,
                _ => this_value.unwrap_or(Value::Undefined),
            }
            .bits(),
        ));
    }
    Ok(Some(result))
}

/// C1: the compiled call site's certified-callee fast path. The site gated on
/// the record's certified verdict (callee identity + code generation), so this
/// runs `certified_call_inline` with the verdict the probe cached — skipping
/// the `certified_callee_eligible` scan, the `globals_unshadowed` walk and the
/// `lookup_info` consult. Returns the result bits, or `u64::MAX` to fall back
/// to `call_slow` (the site then takes the interpreter funnel).
extern "C" fn certified_call(
    ctx: *mut c_void,
    callee: u64,
    this: u64,
    args: *mut u64,
    argc: u64,
    slot: u64,
) -> u64 {
    let ctx = unsafe { ctx_of(ctx) };
    let Some(function) = decode_lane_callee(callee) else {
        return u64::MAX;
    };
    let site = function.body_site();
    let record_slot = record_slot_from_site(slot, site);
    // Defense in depth: the machine code validated the record's identity, code
    // generation and `fill_ok` before branching here, and no JS runs between
    // that gate and this call.
    // SAFETY: `record_slot` masks below `LEAF_CALL_RECORDS`, and `leaf_records`
    // is the running agent's table, live for this run.
    let cache_entry = unsafe { &*ctx.leaf_records.add(record_slot) };
    if !record_body_matches_site(ctx, cache_entry, site)
        || cache_entry.certified.entry == 0
        || cache_entry.certified.fill_ok == 0
    {
        return u64::MAX;
    }
    // S7: this site has just resolved `callee` from its record, so the caller
    // body learns its per-step monomorphism here — the only place a body that
    // never runs interpreted can be measured. Crossing the threshold marks the
    // body for one recompile with the now-warm site map, and invalidating the
    // call-site records (`leaf_gen`) is what routes the next call through the
    // probe into `JitCache::lookup`, where the rebuild happens.
    if ctx.spec_step != u64::MAX && !ctx.body.is_null() {
        // SAFETY: `ctx.body` is the running body, held by its `Rc` for the run.
        let running = unsafe { &*ctx.body };
        if running.offer_spec_call(ctx.spec_step as usize, Value::from_bits(callee)) {
            running.jit_info.set(0);
            // SAFETY: the running agent is live for the run.
            unsafe { &mut *ctx.agent }.bump_leaf_gen();
        }
    }
    certified_lane_inline::<false>(
        ctx,
        callee,
        &function,
        this,
        args,
        argc,
        Some(&cache_entry.certified),
        record_matches(ctx, cache_entry, callee),
    )
    .ok()
    .flatten()
    .unwrap_or(u64::MAX)
}

/// C2: the construct-lane entry — run a certified base constructor's compiled
/// body as a nested frame on the caller's `Vm` (the construct mirror of the
/// call site's `certified_call`). `args` points at the construct arguments,
/// which the caller (`Vm::step_construct_impl`) roots on `vm.stack` for the
/// window; returns the constructed value's bits, or `Ok(None)` to fall back to
/// the general construct machinery (the caller then runs it). A pending error
/// is surfaced through `ctx` (the returned bits are the console-less sentinel).
pub(crate) fn certified_construct_lane(
    ctx: &mut JitCallContext,
    callee: u64,
    args: *const u64,
    argc: usize,
) -> Result<Option<u64>, JsError> {
    let Some(function) = decode_lane_callee(callee) else {
        return Ok(None);
    };
    certified_lane_inline::<true>(
        ctx,
        callee,
        &function,
        0,
        args as *mut u64,
        argc as u64,
        None,
        true,
    )
}

extern "C" fn call_apply(
    ctx: *mut c_void,
    resolved: u64,
    callee: u64,
    argc: u64,
    args: *mut u64,
    kind: u64,
) -> u64 {
    let ctx = unsafe { ctx_of(ctx) };
    let argc = argc as usize;
    let agent = unsafe { &mut *ctx.agent };
    let vm = unsafe { &mut *ctx.vm };
    let entry_len = vm.stack.len();
    // The `[f, apply/call, thisArg, arg1..argN]` layout `do_call_apply`
    // expects, pushed from the JIT buffer (see `call_slow` — the buffer is
    // stable for the synchronous helper).
    vm.stack.push(Value::from_bits(callee));
    vm.stack.push(Value::from_bits(resolved));
    for i in 0..argc {
        // SAFETY: the JIT passes a pointer into its own (live) stack buffer
        // with `argc` slots.
        vm.stack.push(Value::from_bits(unsafe { *args.add(i) }));
    }
    let kind = if kind == 0 {
        crate::ir::ApplyKind::Apply
    } else {
        crate::ir::ApplyKind::Call
    };
    match vm.do_call_apply(agent, argc, kind) {
        Ok(()) => {
            // The general path (a shadowed apply/call or a non-leaf callee)
            // withdrew the activation; complete it here (see `call_slow`).
            if vm.has_pending_call()
                && let Err(error) = vm.complete_pending_call(agent)
            {
                vm.stack.truncate(entry_len);
                return slow_error(ctx, error);
            }
            let result = match vm.stack.pop() {
                Some(value) => value,
                None => {
                    vm.stack.truncate(entry_len);
                    return slow_error(
                        ctx,
                        JsError::new(
                            ErrorKind::TypeError,
                            "the JIT apply call produced no result".into(),
                        ),
                    );
                }
            };
            debug_assert_eq!(vm.stack.len(), entry_len);
            result.bits()
        }
        Err(error) => {
            vm.stack.truncate(entry_len);
            slow_error(ctx, error)
        }
    }
}

/// M10: the compiled `Step::CallApply` fast path's dense-`argArray` element
/// fill — the one remaining heap read (the array's element buffer) the
/// machine code cannot do inline. When `arg_array` is a dense Array whose
/// whole `[0, length)` range is present, copies its element bits into the
/// JIT buffer at `dest` and returns the element count; `u64::MAX` when the
/// array is not a dense fast Array, is longer than `JIT_APPLY_MAX_ARGS`, or
/// would not fit before the buffer's end. Nothing is written on the reject
/// paths, so the caller's fallback (`call_apply` with the untouched region)
/// stays safe. Mirrors `do_call_apply`'s dense fast path (the machine code
/// is suspended for the synchronous helper, so the buffer is stable, and
/// the array itself roots the copied values).
extern "C" fn apply_args_fill(ctx: *mut c_void, arg_array: u64, dest: u64) -> u64 {
    let ctx = unsafe { ctx_of(ctx) };
    let arg_array = Value::from_bits(arg_array);
    let ValueKind::Object(obj) = arg_array.kind() else {
        return u64::MAX;
    };
    let crux::object::ObjectKind::Array(slots) = &obj.kind else {
        return u64::MAX;
    };
    if !slots.dense.get() {
        return u64::MAX;
    }
    let length = slots.length.get() as usize;
    if length > JIT_APPLY_MAX_ARGS {
        return u64::MAX;
    }
    let capacity = ((ctx.buf_end as usize).saturating_sub(dest as usize)) / 8;
    if length > capacity {
        return u64::MAX;
    }
    let elements = slots.elements();
    // The whole range must be present before any write: a hole discovered
    // mid-copy must not leave a partial region the slow path would read.
    if elements.len() < length || !elements[..length].iter().all(|value| !value.is_hole()) {
        return u64::MAX;
    }
    let dest = dest as *mut u64;
    for (index, element) in elements[..length].iter().enumerate() {
        // SAFETY: the capacity check above guarantees `length` slots fit.
        unsafe { *dest.add(index) = element.bits() };
    }
    length as u64
}

/// The per-slot TDZ source for a frame fill: the call record's mask (the
/// compiled hit path, which has no scope) or the scope's own store (the probe,
/// which can describe a frame wider than the mask).
enum TdzSource<'a> {
    Mask(u64),
    Store(&'a Vec<bool>),
}

impl TdzSource<'_> {
    #[inline]
    fn is_uninitialized(&self, slot: usize) -> bool {
        match self {
            TdzSource::Mask(mask) => mask >> slot & 1 == 1,
            TdzSource::Store(store) => store.get(slot).copied().unwrap_or(false),
        }
    }
}

/// Build the record's fill fields for `scope`: the `this` slot, strictness and
/// the TDZ mask. `fill_ok` is 0 when the frame is wider than `TDZ_MASK_SLOTS`,
/// which keeps the compiled hit path on the probe (the probe still fills such a
/// frame from the scope itself).
fn leaf_fill_info(
    scope: &ScopeInfo,
    strict: bool,
    entry: u64,
    stack_usage: usize,
    uses_env: bool,
) -> LeafInlineInfo {
    let this_slot = scope.this_slot.map_or(NO_THIS_SLOT, |slot| slot as u32);
    let (tdz_mask, fill_ok) = if scope.frame_size > TDZ_MASK_SLOTS {
        (0, 0)
    } else {
        let mut tdz_mask = 0;
        for slot in 0..scope.frame_size {
            if scope.tdz_store.get(slot).copied().unwrap_or(false) {
                tdz_mask |= 1u64 << slot;
            }
        }
        (tdz_mask, 1)
    };
    LeafInlineInfo {
        entry,
        stack_usage: stack_usage as u64,
        frame_size: scope.frame_size as u32,
        arity: scope.arity as u32,
        this_slot,
        strict: u32::from(strict),
        tdz_mask,
        fill_ok,
        uses_env: u32::from(uses_env),
        needs_env: 0,
    }
}

/// G14: rebuild a leaf's inline frame above the argument region — bind the
/// receiver per `OrdinaryCallBindThis` (a strict callee keeps the receiver, a
/// sloppy object keeps it too, a sloppy nullish one becomes the realm's global
/// object — `global_bits`, the ctx snapshot of the running realm's global — and
/// a sloppy primitive one BOXES, an allocation these synchronous helpers
/// cannot do, so it refuses), check the frame + working area fits in the
/// caller's buffer, then write the slots: params copied from the arguments
/// (missing ones `undefined`), `var` slots `undefined`, lexical slots the TDZ
/// marker, the `this` slot the bound receiver. The aliased frame IS the
/// argument region, so only its working area is checked and nothing is
/// written. Shared by `leaf_call_probe` (a site's first visit, which fills from
/// the scope) and `leaf_call_fill` (the compiled hit path, which fills from the
/// recorded descriptor), so both produce the identical frame and reject on the
/// identical conditions. Returns false when the receiver cannot be bound or the
/// area does not fit.
#[inline]
fn fill_leaf_frame(
    info: &LeafInlineInfo,
    tdz: &TdzSource<'_>,
    this: u64,
    args: *mut u64,
    argc: usize,
    buf_end: usize,
    global_bits: u64,
) -> bool {
    let frame_size = info.frame_size as usize;
    let arity = info.arity as usize;
    let bound_this = if info.this_slot == NO_THIS_SLOT {
        0
    } else {
        let receiver = Value::from_bits(this);
        if info.strict != 0 {
            receiver.bits()
        } else {
            match receiver.kind() {
                ValueKind::Object(_) | ValueKind::Function(_) => receiver.bits(),
                ValueKind::Undefined | ValueKind::Null => global_bits,
                _ => return false,
            }
        }
    };
    // The inline frame + working area must fit above the argument region's
    // top in the caller's working buffer: the aliased case (the frame IS the
    // arguments) needs only the working area; the built frame adds its
    // frame_size slots on top of the args.
    let aliased = frame_size == arity && argc >= frame_size;
    let args_top = (args as usize) + argc * 8;
    let needed = (if aliased { 0 } else { frame_size }) + info.stack_usage as usize;
    if args_top + needed * 8 > buf_end {
        return false;
    }
    // Fill the leaf's frame above the arguments (the aliased case is the
    // arguments themselves — no fill; missing arguments stay `undefined`,
    // var slots `undefined`, lexical slots the uninitialized marker). The
    // buffer is only written by the machine code, which is suspended for
    // the duration of these synchronous helpers.
    if !aliased {
        let frame = args_top as *mut u64;
        for slot in 0..frame_size {
            let value = if slot as u32 == info.this_slot {
                bound_this
            } else if slot < arity {
                if slot < argc {
                    // SAFETY: the caller passes a pointer into its own (live)
                    // stack buffer with `argc` slots.
                    unsafe { *args.add(slot) }
                } else {
                    Value::Undefined.bits()
                }
            } else if tdz.is_uninitialized(slot) {
                Value::uninitialized().bits()
            } else {
                Value::Undefined.bits()
            };
            // SAFETY: the room check above guarantees `frame_size` slots
            // fit past the argument region's top.
            unsafe { *frame.add(slot) = value };
        }
    }
    true
}

/// G15: the masked record index the compiled call site selected. The machine
/// code computed `leaf_record_slot(callee)`; the mask is defensive, so a
/// corrupted argument can never index out of bounds. A wrong slot is caught by
/// [`record_matches`], never applied.
#[inline]
fn record_slot_of(callee: u64, slot: u64) -> usize {
    record_slot_from_site(slot, callee_body_site(callee))
}

/// [`record_slot_of`] when the caller already decoded the callee's body site
/// (the hot certified lane decodes it once for both the record and its
/// identity checks).
#[inline]
fn record_slot_from_site(slot: u64, site: u64) -> usize {
    debug_assert_eq!(slot as usize, leaf_record_slot(site));
    (slot as usize) & (LEAF_CALL_RECORDS - 1)
}

/// G15: whether `record` still describes `callee` on this run — the code
/// generation matches (the callee's compiled entry was not evicted since the
/// probe) and the exact NaN-box identity matches. The helpers re-check what
/// the machine code already validated, so a stale or collided record is
/// rejected rather than applied.
#[inline]
fn record_matches(ctx: &JitCallContext, record: &LeafCallRecord, callee: u64) -> bool {
    record.code_gen == ctx.leaf_gen
        && record.callee_hi == (callee >> 44) as u32
        && record.callee_payload == callee & crux::PAYLOAD_MASK
}

/// Whether `record` describes the body the live `callee` runs.
#[inline]
fn record_body_matches(ctx: &JitCallContext, record: &LeafCallRecord, callee: u64) -> bool {
    record_body_matches_site(ctx, record, callee_body_site(callee))
}

/// [`record_body_matches`] when the caller already decoded the callee's body
/// site.
#[inline]
fn record_body_matches_site(ctx: &JitCallContext, record: &LeafCallRecord, site: u64) -> bool {
    record.code_gen == ctx.leaf_gen && record.body_site != u64::MAX && record.body_site == site
}

/// The record's certified descriptor for `callee`, when the record still
/// describes the callee's body, together with whether it is the probed closure.
fn record_certified(ctx: &mut JitCallContext, callee: u64) -> Option<(CertifiedInlineInfo, bool)> {
    let slot = leaf_record_slot(callee_body_site(callee)) & (LEAF_CALL_RECORDS - 1);
    // SAFETY: `leaf_records` is the running agent's table, live for this run.
    let record = unsafe { &mut *ctx.leaf_records.add(slot) };
    if !record_body_matches(ctx, record, callee) {
        return None;
    }
    if record.certified.entry == 0 || record.certified.fill_ok == 0 {
        let ValueKind::Function(function) = Value::from_bits(callee).kind() else {
            return None;
        };
        let agent = unsafe { &mut *ctx.agent };
        let core_active = crate::ir::core_jit_active();
        let compiled = agent
            .ecma_function(&function.id())
            .and_then(|data| {
                data.ir.as_ref().map(|ir| {
                    if core_active {
                        ir.core_body.jit_info().is_some_and(|info| info > 1)
                    } else {
                        ir.jit_info.get() > 1
                    }
                })
            })
            .unwrap_or(false);
        if !compiled {
            return None;
        }
        let verdict = certified_verdict(agent, &function);
        let environment = callee_environment(agent, &function);
        let code_gen = ctx.leaf_gen;
        // SAFETY: the table outlives this run.
        let record = unsafe { &mut *ctx.leaf_records.add(slot) };
        store_certified(
            agent,
            &agent.certified_bodies,
            record,
            slot,
            verdict,
            environment,
        );
        record.code_gen = code_gen;
    }
    if record.certified.entry == 0 || record.certified.fill_ok == 0 {
        return None;
    }
    Some((record.certified, record_matches(ctx, record, callee)))
}

/// G14: the compiled leaf-call *hit* path for a non-aliased frame. The
/// machine code calls this only after its record gate matched the callee's
/// identity, the code generation and the live leaf-eligibility epoch, so the
/// verdict is already known and the fill descriptor was recorded by the probe:
/// this rebuilds the callee's frame straight from the record — no
/// `leaf_lookup`, no `Rc` clone, no eligibility re-validation — and returns the
/// cached entry. Returns 0 when the frame no longer fits, so the site takes
/// `call_slow`.
extern "C" fn leaf_call_fill(
    ctx: *mut c_void,
    callee: u64,
    this: u64,
    args: *mut u64,
    argc: u64,
    slot: u64,
) -> u64 {
    let ctx = unsafe { ctx_of(ctx) };
    let cache_entry = unsafe { &*ctx.leaf_records.add(record_slot_of(callee, slot)) };
    let info = &cache_entry.leaf_inline;
    // Defense in depth: the machine code validated the record's generation and
    // the `fill_ok` gate before branching here, and no JS runs between that
    // gate and this call. The record is keyed by the callee's body site, so a
    // fresh closure of the same site (a per-iteration closure) is served too —
    // the fill descriptor is body-static.
    if !record_body_matches(ctx, cache_entry, callee) || info.entry == 0 || info.fill_ok == 0 {
        return 0;
    }
    if !fill_leaf_frame(
        info,
        &TdzSource::Mask(info.tdz_mask),
        this,
        args,
        argc as usize,
        ctx.buf_end as usize,
        ctx.global_bits,
    ) {
        return 0;
    }
    info.entry
}

/// The compiled `LoadIdent`/global-cell gate for a body run on this Vm. The
/// core interpreter's gate is `body.env_constant && unshadowed`, because its
/// run-entry flag can go stale when a body pushes envs mid-run; for compiled
/// code the only way an `IdentLoad` name can be shadowed mid-run is a dynamic
/// scope (`with`, which the lift refuses) or a direct eval introducing a
/// binding, so a lexical/block/per-iteration env (which binds only names the
/// compiler resolved statically to slots) does not disqualify the chain.
#[inline]
pub(crate) fn globals_unshadowed_for(body: &CompiledBody, environment: crate::env::EnvRef) -> bool {
    let unshadowed = Vm::global_reads_are_unshadowed(environment, &body.ident_names);
    if crate::ir::core_jit_active() {
        unshadowed && !body.has_direct_eval
    } else {
        unshadowed
    }
}

/// C1: the certified-callee verdict for `function`, or an empty descriptor
/// when it is not a lane target. Mirrors the gate in `certified_call_inline`
/// (minus the per-call `this`/realm checks, which the lane re-runs) and caches
/// the callee-static work — the `ecma_functions` facts, the eligibility scan,
/// the globals walk and the compiled entry — in the call-site record. S3-A:
/// also returns the compiled body so the caller can publish it to the side
/// table and the lane can skip the `ecma_functions` lookup on later visits.
fn certified_verdict(agent: &mut Agent, function: &crux::function::Function) -> CertifiedVerdict {
    let (Some(hook), depth) = (agent.jit_hook, agent.jit_depth) else {
        return CertifiedVerdict::empty();
    };
    // Resolve the callee-static facts in one scoped borrow. A generator/async
    // call produces an iterator or a promise rather than a run of the body, and
    // a class constructor cannot be called at all, so all three are refusals.
    let (ir, environment, strict) = match agent.ecma_function(&function.id()) {
        Some(data) if !data.is_generator && !data.is_async && !data.is_class_constructor => {
            match data.ir.clone() {
                Some(ir) => (ir, data.environment, data.strict),
                None => return CertifiedVerdict::empty(),
            }
        }
        _ => return CertifiedVerdict::empty(),
    };
    if !ir.certified_callee_eligible() {
        return CertifiedVerdict::empty();
    }
    let Some(scope) = ir.scope.as_ref() else {
        return CertifiedVerdict::empty();
    };
    if crate::ir::core_jit_active() && !ir.handlers.is_empty() {
        return CertifiedVerdict::empty();
    }
    let info_ptr = lookup_info_for(agent, hook, &ir, depth > 0);
    if info_ptr.is_null() {
        // Under the core-JIT seam the compiled-body fast pointer is the core
        // lane's `jit_info`, not the Step one (`CompiledBody::jit_info` stays
        // `1` to keep Step code off these bodies). A `0` mark means the body
        // is merely below its work-admission threshold: the verdict is
        // transient, so the call-site record must re-probe later instead of
        // caching "never certified".
        if crate::ir::core_jit_active()
            && ir
                .core_body
                .get_ref()
                .is_some_and(|core| core.jit_info.get() == 0)
        {
            return CertifiedVerdict::transient_empty();
        }
        return CertifiedVerdict::empty();
    }
    // SAFETY: `lookup_info` returned the cache's live entry.
    let compiled = unsafe { &*info_ptr };
    // A deopt-bearing callee must not be inlined by a compiled caller (the
    // caller's machine code has no deopt path); fall back to `call_slow`.
    if compiled.deopts {
        return CertifiedVerdict::empty();
    }
    let this_slot = scope.this_slot.map_or(NO_THIS_SLOT, |slot| slot as u32);
    let (tdz_mask, fill_ok) = if scope.frame_size > TDZ_MASK_SLOTS {
        (0, 0)
    } else {
        let mut tdz_mask = 0;
        for slot in 0..scope.frame_size {
            if scope.tdz_store.get(slot).copied().unwrap_or(false) {
                tdz_mask |= 1u64 << slot;
            }
        }
        (tdz_mask, 1)
    };
    let info = CertifiedInlineInfo {
        entry: compiled.entry as u64,
        stack_usage: compiled.stack_usage as u64,
        frame_size: scope.frame_size as u32,
        arity: scope.arity as u32,
        this_slot,
        strict: u32::from(strict),
        tdz_mask,
        fill_ok,
        globals_unshadowed: u32::from(globals_unshadowed_for(&ir, environment)),
        has_call_apply: u32::from(ir.has_call_apply),
        has_call_intrinsic: u32::from(ir.has_call_intrinsic),
        self_ok: u32::from(ir.self_call_eligible()),
        callee_id: function.id(),
        body_site: function.body_site(),
    };
    CertifiedVerdict {
        info,
        body: Some(ir),
        transient: false,
    }
}

/// Whether the `JIT_LEAF_TRACE` rejection diagnostic is on, read once per
/// process.
fn leaf_trace_on() -> bool {
    use std::sync::OnceLock;
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var("JIT_LEAF_TRACE").is_ok())
}

/// Whether the `SLAG_SLOW_TRACE` diagnostic is on, read once per process. The
/// slow-call path consults this on every builtin call, and `std::env::var_os`
/// costs ~140 ns, so it must not be re-read per call.
fn slow_trace_on() -> bool {
    use std::sync::OnceLock;
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("SLAG_SLOW_TRACE").is_some())
}

extern "C" fn leaf_call_probe(
    ctx: *mut c_void,
    callee: u64,
    this: u64,
    args: *mut u64,
    argc: u64,
    slot: u64,
) -> u64 {
    let ctx = unsafe { ctx_of(ctx) };
    let agent = unsafe { &mut *ctx.agent };
    let vm = unsafe { &mut *ctx.vm };
    // Diagnostic (`JIT_LEAF_TRACE`): print the first few rejection reasons a
    // compiled call site's probe hits (cached gate, so it costs one load on the
    // already-cold rejection path).
    macro_rules! reject {
        ($why:expr) => {{
            if leaf_trace_on() {
                use std::sync::atomic::{AtomicUsize, Ordering};
                static N: AtomicUsize = AtomicUsize::new(0);
                if N.fetch_add(1, Ordering::Relaxed) < 8 {
                    eprintln!("leaf-probe reject: {}", $why);
                }
            }
            return 0;
        }};
    }
    // SAFETY: `record_slot_of` masks below `LEAF_CALL_RECORDS`, and
    // `leaf_records` is the running agent's table, live for this run.
    let record_index = record_slot_of(callee, slot);
    let cache_entry = unsafe { &mut *ctx.leaf_records.add(record_index) };
    // Record the record identity up front, before any rejection: the compiled
    // code reuses this record only when its code generation, the live leaf
    // epoch, and the callee's full NaN-box identity all match — so a cached
    // zero entry skips the probe for a stable rejection, and a stale record is
    // simply re-probed. The one rejection that is not stable — a body the
    // tier-up policy has not compiled yet — clears the identity instead (see
    // `lookup_info`'s null arm below), so the next visit re-probes.
    *cache_entry = LeafCallRecord {
        callee_payload: callee & crux::PAYLOAD_MASK,
        body_site: callee_body_site(callee),
        leaf_inline: LeafInlineInfo::empty(),
        certified: CertifiedInlineInfo::empty(),
        epoch: ctx.leaf_epoch,
        code_gen: ctx.leaf_gen,
        callee_hi: (callee >> 44) as u32,
    };
    let callee = Value::from_bits(callee);
    // The eligibility mirrors `fast_call_core`'s leaf gate (the compiled
    // call site is inside a certified body, whose own stacks are the ones
    // `can_inline_leaf` checks). G12/G13 lifted the old `this`-slot and
    // environment refusals: a `this` slot is filled by `fill_leaf_frame` (the
    // probe binds the receiver here, the hit path rebuilds it from the
    // record), and an environment-reading leaf is recorded with `uses_env` so
    // the compiled hit path routes it to the env lane (`leaf_call_env`)
    // instead of calling it in-frame.
    //
    // Only the Vm stacks are required clear here, not the environment depth:
    // whether the environment matters is decided once `leaf_uses_env` is known
    // (an env leaf swaps it itself, so it is inlineable under a per-iteration
    // environment — the head-let shape).
    if !vm.leaf_stacks_clear() || agent.realm_count.get() != 1 {
        reject!("not-at-rest");
    }
    let ValueKind::Function(function) = callee.kind() else {
        reject!("not-a-function");
    };
    if !matches!(function.kind, crux::function::FunctionKind::EcmaScript) {
        reject!("not-ecmascript");
    }
    // C1: the certified verdict is cached here too (the caller is at rest, the
    // precondition both nested lanes share), so a leaf-refusing site can fall
    // to the certified helper without re-deriving it. S3-A: the compiled body
    // the verdict was derived from is cached alongside it in the side table.
    let verdict = certified_verdict(agent, &function);
    let transient = verdict.transient;
    let environment = callee_environment(agent, &function);
    store_certified(
        agent,
        &agent.certified_bodies,
        cache_entry,
        record_index,
        verdict,
        environment,
    );
    if transient {
        // The certified verdict is not settled yet (the core-JIT callee is
        // still deferred or will recompile guard-free after a deopt). Clear
        // the record so the next call re-probes; caching an empty certified
        // slot with a matching identity would otherwise pin the site to
        // `call_slow` for the body's whole life.
        *cache_entry = LeafCallRecord::empty();
        reject!("certified-transient");
    }
    let Some(entry) = agent.leaf_lookup(function.id()) else {
        reject!("leaf-lookup-miss")
    };
    // Copy the fields out before `ir` is cloned: `leaf_lookup` returns a borrow
    // of `agent`, and `strict` is needed much later (the `this` binding), so the
    // borrow must end here.
    let strict = entry.strict;
    let ir = entry.ir.clone();
    let Some(scope) = ir.scope.as_ref() else {
        reject!("no-scope");
    };
    // A body with a `this` slot is inlineable too — the slot is filled below
    // (see `bound_this`). Its `this` reads lower to `LoadLocal { this_slot }`
    // (a frame read, which is leaf-eligible); a body that reaches
    // `Step::ThisValue` instead is not leaf-certified at all.
    // The leaf must have compiled machine code (compiling on first use); a
    // body without compiled code falls back to `call_slow`, whose
    // interpreter leaf-inline path handles it. The in-flight flag keeps the
    // cache from evicting a frame running right now.
    let Some(hook) = agent.jit_hook else {
        reject!("no-jit-hook");
    };
    let info_ptr = lookup_info_for(agent, hook, &ir, agent.jit_depth > 0);
    if info_ptr.is_null() {
        // Two different nulls. A body the compile threshold has not promoted
        // yet still counts the consult above toward that threshold, so a later
        // visit can succeed; a body the policy has refused for good (over the
        // step cap, or an emitter refusal) is sticky, which `jit_info`'s `1`
        // marks. Only the first is transient, so only it must not leave a
        // cached rejection behind: the compiled call site would otherwise
        // reuse "not inlineable" forever and the threshold could never be
        // reached — the reason every straight-line leaf call stayed on
        // `call_slow`.
        let refused = if crate::ir::core_jit_active() {
            ir.core_body
                .get_ref()
                .is_some_and(|core| core.jit_info.get() == 1)
        } else {
            ir.jit_info.get() == 1
        };
        if !refused {
            *cache_entry = LeafCallRecord::empty();
        }
        reject!("no-compiled-code");
    }
    let compiled = unsafe { &*info_ptr };
    // A body whose machine code can deopt must not be inlined: the caller's
    // machine code has no deopt path, so a `DISPATCH_DEOPT` return would surface
    // as a bogus value. Clear the record (a stable rejection, like an
    // uncompilable body) and fall back to `call_slow`, whose leaf lane
    // (`run_jit_leaf`) can resume.
    if compiled.deopts {
        *cache_entry = LeafCallRecord::empty();
        reject!("deopts");
    }
    // G13: a body that reads its environment (context-slot steps, or the
    // per-iteration reads) is a certified leaf like any other — the
    // interpreter's own leaf gate (`fast_call_core`) has no env condition, and
    // `run_jit_leaf` performs the swap. The MACHINE code cannot: the
    // `body_context`/`lexical_env` swap would have to span the in-frame call,
    // including its error exit. So the probe records the descriptor with
    // `uses_env` set and refuses, and the compiled hit path's env lane
    // (`leaf_call_env`) owns the whole call.
    let uses_env = ir.leaf_uses_env;
    let needs_env = ir.leaf_needs_env;
    // A leaf that reads NO environment takes the in-frame lane, which runs its
    // frame in the caller's buffer under the probe's environment base — only
    // the body's own environment may be on the stack. An env leaf swaps
    // `body_context`/`lexical_env` for the callee's own environment, so it is
    // inlineable at any depth.
    if !uses_env && vm.env_stack.len() != 1 {
        reject!("env-not-at-rest");
    }
    let mut info = leaf_fill_info(
        scope,
        strict,
        compiled.entry as u64,
        compiled.stack_usage,
        uses_env,
    );
    info.needs_env = u32::from(needs_env);
    // The frame fill (bind `this`, room check, write slots) is identical to
    // the compiled hit path's (G14) — see `fill_leaf_frame`; a rejection there
    // is the same rejection here. The probe fills from the scope itself, and
    // records the descriptor the hit path fills from, so the two cannot drift.
    // An env leaf is not filled here: the env lane fills from the record
    // before it swaps the env in, so a wide frame (no usable mask) must not be
    // recorded as env-inlineable either, and neither must a leaf that would
    // build a context of its own (a leaf creates no closures, so that cannot
    // happen — the gate keeps the lane's `environment`-only swap honest if it
    // ever does).
    if uses_env {
        if info.fill_ok == 0 || !scope.context_names.is_empty() {
            info.entry = 0;
        }
    } else if !fill_leaf_frame(
        &info,
        &TdzSource::Store(&scope.tdz_store),
        this,
        args,
        argc as usize,
        ctx.buf_end as usize,
        ctx.global_bits,
    ) {
        reject!("fill-frame-failed");
    }
    cache_entry.leaf_inline = info;
    if uses_env {
        reject!("uses-env");
    }
    note_core_lane_probe(0);
    compiled.entry as u64
}

/// G13: run a certified leaf that READS ITS ENVIRONMENT on the caller's live
/// `JitCallContext` and working buffer. The machine code cannot: the
/// `body_context`/`lexical_env` swap has to span the in-frame call, including
/// its error exit, and the leaf runs on the caller's ctx, so both must be put
/// back before the caller resumes. The frame was already rebuilt in the
/// caller's buffer by `leaf_call_fill` (the compiler's env lane calls it
/// first), so this only re-derives the callee's environment, swaps it in,
/// calls the compiled entry and restores — mirroring `run_jit_leaf`'s env
/// handling and tail, in the same order, so the two cannot diverge. Returns
/// the result bits, or `u64::MAX` (which no `Value` encoding uses) when the
/// site must fall back to `call_slow`.
extern "C" fn leaf_call_env(
    ctx: *mut c_void,
    callee: u64,
    this: u64,
    args: *mut u64,
    argc: u64,
    slot: u64,
) -> u64 {
    let ctx = unsafe { ctx_of(ctx) };
    let agent = unsafe { &mut *ctx.agent };
    let vm = unsafe { &mut *ctx.vm };
    let cache_entry = unsafe { &*ctx.leaf_records.add(record_slot_of(callee, slot)) };
    let info = &cache_entry.leaf_inline;
    // Defense in depth: the machine code validated the record's generation and
    // the `uses_env` gate before branching here, and no JS runs between that
    // gate and this call. The record is keyed by the callee's body site, so a
    // fresh closure of the same site (a per-iteration closure) is served too.
    if !record_body_matches(ctx, cache_entry, callee)
        || info.entry == 0
        || info.uses_env == 0
        || info.fill_ok == 0
    {
        return u64::MAX;
    }
    // The callee's LIVE [[Environment]]: a per-iteration closure is a new box
    // each call, so the environment the probe recorded belonged to an earlier
    // closure of the same body site and is stale for this one. The box stores
    // the address word (0 = the realm's global environment, which the box
    // elides); everything else the lane needs is body-static in the record, so
    // there is still no `ecma_functions` lookup, no `Rc<CompiledBody>` clone
    // and no `new_body_context` (always `None` for a leaf — it creates no
    // closures).
    let ValueKind::Function(function) = Value::from_bits(callee).kind() else {
        return u64::MAX;
    };
    let environment_addr = function.environment_addr();
    if environment_addr == 0 {
        return u64::MAX;
    }
    // SAFETY: the word names the box's live [[Environment]] edge — the callee
    // handle keeps the closure, and the box's edge keeps the environment — and
    // the edge was registered from an `EnvRef`, so the payload is an
    // `EnvRecord`.
    let Some(environment) =
        (unsafe { crux::heap::GcAny::from_addr(environment_addr).cast::<crate::env::EnvRecord>() })
    else {
        return u64::MAX;
    };
    let entry = info.entry;
    let frame_size = info.frame_size as usize;
    let arity = info.arity as usize;
    if agent.jit_depth >= MAX_JIT_DEPTH {
        return u64::MAX;
    }
    // The frame is rebuilt here, in the same call: the env swap has to span
    // the invocation anyway, so a separate `leaf_call_fill` round trip would
    // only add an FFI boundary (the non-aliased in-frame lane still uses the
    // fill helper because its machine code calls the entry directly).
    if !fill_leaf_frame(
        info,
        &TdzSource::Mask(info.tdz_mask),
        this,
        args,
        argc as usize,
        ctx.buf_end as usize,
        ctx.global_bits,
    ) {
        return u64::MAX;
    }
    let argc = argc as usize;
    let aliased = frame_size == arity && argc >= frame_size;
    let frame_base = if aliased {
        args
    } else {
        // SAFETY: the caller's machine code pushed `argc` argument slots at
        // `args`, and `fill_leaf_frame` already checked the frame fits above
        // them (the room check the in-frame lane also relies on).
        unsafe { args.add(argc) }
    };
    let saved_body_context = vm.activation.body_context.replace(environment);
    let saved_lexical_env = if info.needs_env != 0 {
        Some(std::mem::replace(
            &mut vm.activation.lexical_env,
            environment,
        ))
    } else {
        None
    };
    // The frame lives in the caller's rooted working buffer, so a heap value it
    // holds only the buffer references survives a collection a helper inside
    // the leaf may trigger.
    let stack_len = vm.stack.len();
    let array_index_stack_len = vm.array_index_stack.len();
    let stack_ptr = unsafe { frame_base.add(frame_size) } as *mut c_void;
    let ctx_ptr = ctx as *mut JitCallContext as *mut c_void;
    // SAFETY: `entry` is the leaf's compiled entry (the probe recorded it) with
    // the `JitEntry` ABI; the frame and working area above `frame_base` were
    // sized and rooted by the caller's buffer.
    let entry: JitEntry = unsafe { std::mem::transmute(entry as usize) };
    agent.jit_depth += 1;
    let result = unsafe { (entry)(frame_base as *mut c_void, stack_ptr, ctx_ptr) };
    agent.jit_depth -= 1;
    // `run_jit_leaf`'s tail, in the same order: drop anything the leaf's
    // helpers left transient, put the caller's environment back, then let the
    // machine code's pending check surface a throw (the caller's ctx is the
    // one this leaf ran on, so `pending` is already its own).
    vm.stack.truncate(stack_len);
    vm.array_index_stack.truncate(array_index_stack_len);
    // Put the caller's environment back EXACTLY as it was: a caller with no
    // capture context of its own (`None`) must not be left holding the leaf's.
    vm.activation.body_context = saved_body_context;
    if let Some(saved_env) = saved_lexical_env {
        vm.activation.lexical_env = saved_env;
    }
    result
}

extern "C" fn get_global(ctx: *mut c_void, name: u64) -> u64 {
    let ctx = unsafe { ctx_of(ctx) };
    let agent = unsafe { &mut *ctx.agent };
    let vm = unsafe { &mut *ctx.vm };
    match vm.load_global_value(agent, name as crux::AtomId) {
        Ok(value) => value.bits(),
        Err(error) => slow_error(ctx, error),
    }
}

extern "C" fn set_global(ctx: *mut c_void, name: u64, value: u64) -> u64 {
    let ctx = unsafe { ctx_of(ctx) };
    let agent = unsafe { &mut *ctx.agent };
    let vm = unsafe { &mut *ctx.vm };
    let value = Value::from_bits(value);
    match vm.store_global_value(agent, name as crux::AtomId, value) {
        Ok(()) => value.bits(),
        Err(error) => slow_error(ctx, error),
    }
}

extern "C" fn set_global_slot(ctx: *mut c_void, name: u64, slot: u64, value: u64) -> u64 {
    let ctx = unsafe { ctx_of(ctx) };
    let value = Value::from_bits(value);
    let global = unsafe { &*ctx.global_object.cast::<crux::object::JsObject>() };
    // The compiled `StoreGlobal` fast path validated the cell (same global
    // identity, live generation, resolved slot), so the property at `slot`
    // is a writable data property of `name`. Defense in depth: any shape
    // mismatch falls back to the full machinery (which also mirrors the
    // cell, keeping the load fast path warm).
    // The stored value can be younger than the global object itself, which
    // the first minor promotes — an old->young edge the remembered set must
    // learn about, exactly as the interpreter's `try_global_cell_store` and
    // `JsObject::write_data_property` do. The slot write applies the barrier
    // and leaves the generation unchanged.
    let hit = global.write_dictionary_data_property_slot(
        &crux::property::PropertyKey::String(name as crux::AtomId),
        slot as usize,
        value,
    );
    if hit {
        // The write is in place (the generation stays put): refresh the
        // read-side member cell so a later `globalThis.name` read is not
        // served the pre-store value. Same discipline as
        // `JsObject::write_data_property_slot`.
        let agent = unsafe { &mut *ctx.agent };
        Vm::refresh_member_value_cell(
            agent,
            global.id(),
            global.generation(),
            name as crux::AtomId,
            value,
        );
        return value.bits();
    }
    let agent = unsafe { &mut *ctx.agent };
    let vm = unsafe { &mut *ctx.vm };
    match vm.store_global_value(agent, name as crux::AtomId, value) {
        Ok(()) => value.bits(),
        Err(error) => slow_error(ctx, error),
    }
}

extern "C" fn load_ident(ctx: *mut c_void, name: u64) -> u64 {
    let ctx = unsafe { ctx_of(ctx) };
    let agent = unsafe { &mut *ctx.agent };
    let vm = unsafe { &mut *ctx.vm };
    let name_atom = name as crux::AtomId;
    let name_string = crux::lookup(name_atom);
    let reference = match crate::context::resolve_binding_from_atom(
        vm.activation.lexical_env,
        name_atom,
        vm.activation.strict,
    ) {
        Ok(reference) => reference,
        Err(error) => return slow_error(ctx, error),
    };
    let value = match crate::context::get_value(agent, &reference) {
        Ok(value) => value,
        Err(error) => return slow_error(ctx, error),
    };
    // Warm the JIT's global fast cell when the resolved binding is a global
    // environment-record binding — the compiled `LoadIdent` probe then serves
    // the next read as a native load. An OBJECT-record binding
    // (var/function/undeclared) records with its property slot, so a compiled
    // `StoreGlobal` can write through the cell too; a DECLARATIVE-record
    // binding (a top-level `let`/`const`/`class`) records load-only and is
    // invalidated by the generation bump the global env performs on every
    // declarative mutation. Any other env never warms. Best-effort — a name
    // whose shape does not fit (an accessor, an absent property) stays
    // missing and the resolve path keeps running.
    if let ReferenceBase::Environment(env) = &reference.base
        && let EnvRecord::Global(global_env) = &**env
    {
        if env.has_lexical_declaration(&name_string) {
            if let Some(index) = global_env.declarative.index_of(&name_string) {
                vm.warm_global_cell(agent, name_atom, value, Some(index));
            }
        } else {
            vm.warm_global_cell(agent, name_atom, value, None);
        }
    }
    value.bits()
}

/// `Step::StoreIdent`: the certified body's environment-resolved write.
/// With the body's globals unshadowed the name resolves at the global
/// environment record, so the same store cell `StoreGlobal` uses applies;
/// otherwise resolve the producing environment and put. Returns the stored
/// value (the assignment's result).
extern "C" fn store_ident(ctx: *mut c_void, name: u64, value: u64) -> u64 {
    let ctx = unsafe { ctx_of(ctx) };
    let agent = unsafe { &mut *ctx.agent };
    let vm = unsafe { &mut *ctx.vm };
    let value = Value::from_bits(value);
    let name_atom = name as crux::AtomId;
    let result = if ctx.globals_unshadowed {
        vm.store_ident_value(agent, name_atom, value, true)
    } else {
        match vm.var_ref_stack.pop() {
            Some(reference) => crate::context::put_value(agent, &reference, value),
            // The pre-resolve is gated on the same flag and skipped the push
            // when the chain was clean, so a missing reference means the
            // global binding the resolve targeted.
            None => vm.store_ident_value(agent, name_atom, value, true),
        }
    };
    match result {
        Ok(()) => value.bits(),
        Err(error) => slow_error(ctx, error),
    }
}

/// `Step::TypeofIdent`: `typeof` of a name that resolves through the
/// environment chain — the `BindingLoc::Env` form `compile_expr` emits when the
/// name is neither a frame slot, a capture-context slot, the accumulator, nor a
/// global fast binding. Spec 13.5.3.2 step 1 is why this is its own helper
/// rather than `load_ident` + `typeof_top`: an UNRESOLVABLE reference must
/// answer `"undefined"` and not throw, and `load_ident` errors on it. Resolving
/// and reading can re-enter user code (an accessor on the global object), so a
/// failure reports through `slow_error` and the caller's leaf-epoch bump
/// applies. It deliberately does NOT warm the global-value cell the way
/// `load_ident` does: no compiled probe reads a `typeof` of a name, so there is
/// no cell to serve.
extern "C" fn typeof_ident(ctx: *mut c_void, name: u64) -> u64 {
    let ctx = unsafe { ctx_of(ctx) };
    let agent = unsafe { &mut *ctx.agent };
    let vm = unsafe { &mut *ctx.vm };
    let reference = match crate::context::resolve_binding_from_atom(
        vm.activation.lexical_env,
        name as crux::AtomId,
        vm.activation.strict,
    ) {
        Ok(reference) => reference,
        Err(error) => return slow_error(ctx, error),
    };
    let value = match &reference.base {
        ReferenceBase::Unresolvable => Value::Undefined,
        _ => match crate::context::get_value(agent, &reference) {
            Ok(value) => value,
            Err(error) => return slow_error(ctx, error),
        },
    };
    typeof_bits(agent, &value)
}

extern "C" fn resolve_var_ident(ctx: *mut c_void, name: u64) -> u64 {
    let ctx = unsafe { ctx_of(ctx) };
    let vm = unsafe { &mut *ctx.vm };
    match crate::context::resolve_binding_from_atom(
        vm.activation.lexical_env,
        name as crux::AtomId,
        vm.activation.strict,
    ) {
        Ok(reference) => {
            vm.var_ref_stack.push(reference);
            0
        }
        Err(error) => slow_error(ctx, error),
    }
}

extern "C" fn put_var_reference(ctx: *mut c_void, value: u64) -> u64 {
    let ctx = unsafe { ctx_of(ctx) };
    let agent = unsafe { &mut *ctx.agent };
    let vm = unsafe { &mut *ctx.vm };
    let value = Value::from_bits(value);
    let reference = match vm.var_ref_stack.pop() {
        Some(reference) => reference,
        None => {
            return slow_error(
                ctx,
                JsError::new(
                    ErrorKind::SyntaxError,
                    "PutVarReference without a resolution".into(),
                ),
            );
        }
    };
    match crate::context::put_value(agent, &reference, value) {
        Ok(()) => value.bits(),
        Err(error) => slow_error(ctx, error),
    }
}

extern "C" fn update_ident(ctx: *mut c_void, name: u64, op: u64, prefix: u64, old: u64) -> u64 {
    let ctx = unsafe { ctx_of(ctx) };
    let agent = unsafe { &mut *ctx.agent };
    let vm = unsafe { &mut *ctx.vm };
    let old = Value::from_bits(old);
    let op = UPDATE_OPS
        .get(op as usize)
        .copied()
        .unwrap_or(UpdateOp::Increment);
    let prefix = prefix != 0;
    let (old_numeric, new) = match crate::ir::update_value(agent, &op, &old) {
        Ok(result) => result,
        Err(error) => return slow_error(ctx, error),
    };
    let reference = match crate::context::resolve_binding_from_atom(
        vm.activation.lexical_env,
        name as crux::AtomId,
        vm.activation.strict,
    ) {
        Ok(reference) => reference,
        Err(error) => return slow_error(ctx, error),
    };
    match crate::context::put_value(agent, &reference, new) {
        Ok(()) => (if prefix { new } else { old_numeric }).bits(),
        Err(error) => slow_error(ctx, error),
    }
}

extern "C" fn update_member_name(
    raw: *mut c_void,
    op: u64,
    prefix: u64,
    object: u64,
    name: u64,
    old: u64,
) -> u64 {
    // The receiver's nullish check precedes the coercion (spec: the
    // PutValue-target check runs before ToNumeric), so an object `old` with a
    // user-code `valueOf` must not run when the receiver is nullish.
    let (old_numeric, new) = {
        let ctx = unsafe { ctx_of(raw) };
        let obj = Value::from_bits(object);
        if obj.is_undefined() || obj.is_null() {
            return slow_error(
                ctx,
                JsError::new(ErrorKind::TypeError, "Cannot set properties of null".into()),
            );
        }
        let agent = unsafe { &mut *ctx.agent };
        let old = Value::from_bits(old);
        let op = UPDATE_OPS
            .get(op as usize)
            .copied()
            .unwrap_or(UpdateOp::Increment);
        match crate::ir::update_value(agent, &op, &old) {
            Ok(result) => result,
            Err(error) => return slow_error(ctx, error),
        }
    };
    // Store through the shared named-store helper (it pops the assign result,
    // keeping the VM value stack balanced); a store error surfaces as pending.
    let _ = set_member_name(raw, object, name, new.bits());
    if prefix != 0 {
        new.bits()
    } else {
        old_numeric.bits()
    }
}

extern "C" fn update_member_computed(
    raw: *mut c_void,
    op: u64,
    prefix: u64,
    object: u64,
    key: u64,
    old: u64,
) -> u64 {
    let ctx = unsafe { ctx_of(raw) };
    let object = Value::from_bits(object);
    if object.is_undefined() || object.is_null() {
        return slow_error(
            ctx,
            JsError::new(ErrorKind::TypeError, "Cannot set properties of null".into()),
        );
    }
    let key = Value::from_bits(key);
    let old = Value::from_bits(old);
    let mut roots = crux::heap::RootScope::new();
    roots.root_value(object);
    roots.root_value(key);
    roots.root_value(old);
    let op = UPDATE_OPS
        .get(op as usize)
        .copied()
        .unwrap_or(UpdateOp::Increment);
    let (old_numeric, new) = {
        let agent = unsafe { &mut *ctx.agent };
        match crate::ir::update_value(agent, &op, &old) {
            Ok(result) => result,
            Err(error) => return slow_error(ctx, error),
        }
    };
    roots.root_value(old_numeric);
    roots.root_value(new);
    let agent = unsafe { &mut *ctx.agent };
    let vm = unsafe { &mut *ctx.vm };
    let key = match crate::context::to_property_key(agent, &key) {
        Ok(key) => key,
        Err(error) => return slow_error(ctx, error),
    };
    let reference =
        crate::ir::member_reference(&object, &PropertyKeyName::Key(key), vm.activation.strict);
    match crate::context::put_value(agent, &reference, new) {
        Ok(()) => (if prefix != 0 { new } else { old_numeric }).bits(),
        Err(error) => slow_error(ctx, error),
    }
}

extern "C" fn assign_member_name(
    ctx: *mut c_void,
    op: u64,
    object: u64,
    name: u64,
    old: u64,
    value: u64,
) -> u64 {
    let ctx = unsafe { ctx_of(ctx) };
    let agent = unsafe { &mut *ctx.agent };
    let vm = unsafe { &mut *ctx.vm };
    let object = Value::from_bits(object);
    let value = Value::from_bits(value);
    let op = ASSIGN_OPS
        .get(op as usize)
        .copied()
        .unwrap_or(AssignOp::Assign);
    if crate::ir::is_nullish(&object) {
        return slow_error(
            ctx,
            crate::ir::nullish_error("Cannot set properties of null"),
        );
    }
    let old = if crate::ir::is_compound_assign(&op) {
        Some(Value::from_bits(old))
    } else {
        None
    };
    match vm.assign_member(
        agent,
        object,
        crate::ir::PropertyKeyName::Name(name as crux::AtomId),
        old,
        value,
        op,
    ) {
        Ok(()) => match vm.stack.pop() {
            // `assign_member` pushed the result (the assignment's value).
            Some(result) => result.bits(),
            None => value.bits(),
        },
        Err(error) => slow_error(ctx, error),
    }
}

/// Whether the vector-only pinned-slot store is enabled
/// (`SLAG_STORE_PINNED=0` restores the two scans).
fn store_pinned_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("SLAG_STORE_PINNED").map_or(true, |v| v != "0"))
}

/// The O(1) pinned-slot write behind `set_member_slot`: the compiled shape
/// probe validated the shared `(map id, name)` read cell, whose `slot` is the
/// descriptor offset (a map id pins the descriptor layout).
///
/// A vector-free (deferred) receiver stores both its inline fields (below
/// `INLINE_FIELDS`) and its slot-value fields (at or above it) through
/// `deferred_field_write_at`, which re-validates the map, descriptor
/// writability, and that this instance's field is written (a constructor-
/// presize hole is absent, so the store is a define). A non-deferred
/// receiver's key at or above `INLINE_FIELDS` lives in the property vector at
/// exactly that offset, so `write_data_property_slot` indexes it directly
/// instead of the two scans `write_data_property` runs (the vector lookup and
/// the `map_set` mirror's descriptor scan, a no-op for a vector-only key); its
/// slot/key and writability checks are the backstop for a stale cell, a hole,
/// or a shifted vector. An inline non-deferred receiver (or a declined
/// deferred field) falls through to the caller's full store path.
fn store_pinned_slot(
    agent: &mut crate::agent::Agent,
    obj: &crux::object::JsObject,
    name: crux::AtomId,
    key: &crux::property::PropertyKey,
    value: Value,
) -> bool {
    if !store_pinned_enabled() {
        return false;
    }
    let Some(map) = obj.map.get() else {
        return false;
    };
    let index = ((map.id() as usize) ^ (name as usize)) & (MEMBER_CELLS - 1);
    let cell = agent.member_map_cells[index];
    if cell.map_id != map.id() || cell.name != name {
        return false;
    }
    if obj.deferred_field_write_at(cell.slot, value) {
        return true;
    }
    if obj.props_deferred.get() || cell.slot < crux::object::INLINE_FIELDS {
        return false;
    }
    obj.write_data_property_slot(key, cell.slot, value, Some((map.id(), cell.slot)))
}

extern "C" fn set_member_slot(ctx: *mut c_void, object: u64, name: u64, value: u64) -> u64 {
    let ctx = unsafe { ctx_of(ctx) };
    if member_stats::on() {
        member_stats::bump(member_stats::STORE_SLOT);
    }
    let agent = unsafe { &mut *ctx.agent };
    let vm = unsafe { &mut *ctx.vm };
    let object = Value::from_bits(object);
    let value = Value::from_bits(value);
    let name = name as crux::AtomId;
    let key = crux::property::PropertyKey::String(name);
    // The compiled `AssignMemberName` fast path validated the member value
    // cell (object id + name + generation), so the property is an own data
    // property; the writable check inside `write_data_property` is the
    // authoritative one (a read-warmed cell never checked it). The in-place
    // write does not bump the generation — the cell is refreshed here so
    // the compiled read probe stays warm. Any doubt (a non-writable
    // property, a shape change, an exotic receiver) falls back to the full
    // [[Set]] — which mirrors the cell on the paths that bump the
    // generation, keeping the fast path warm next time.
    if let Some(obj) = object.as_object() {
        let wrote = store_pinned_slot(agent, &obj, name, &key, value)
            || obj.write_data_property(&key, value);
        if wrote {
            agent.roots.member_value_cells
                [(obj.id() as usize ^ name as usize) & (MEMBER_CELLS - 1)]
                .set(MemberValueCell {
                    id: obj.id(),
                    name,
                    generation: obj.generation(),
                    value,
                });
            // A GLOBAL object is additionally read through the name-keyed
            // global-value cell, which validates by this same generation — the
            // one thing this in-place store deliberately does not bump (see
            // `Vm::refresh_global_read_cell`).
            Vm::refresh_global_read_cell(agent, &obj, name, value);
            return value.bits();
        }
    }
    // The narrow write declined. The common case on a FRESH constructor
    // `this` is a map-described hole (the shape gate hit pins the map, not
    // presence): the store is a fresh define, which the interpreter's lean
    // `fast_fresh_store` serves after the warm-store probe. Running the
    // full assign machinery here (not a straight [[Set]]) keeps that
    // constructor fill on the fast fresh-define route; the remaining
    // declines (a non-writable own property, an accessor-converted chain,
    // an exotic receiver) land in the same full [[Set]] the assign path
    // uses. `assign_member` pushed the result; pop it back so the value
    // stack stays balanced across the JIT body's helpers.
    match vm.assign_member(
        agent,
        object,
        crate::ir::PropertyKeyName::Name(name),
        None,
        value,
        syntax::ast::AssignOp::Assign,
    ) {
        Ok(()) => match vm.stack.pop() {
            Some(result) => result.bits(),
            None => value.bits(),
        },
        Err(error) => slow_error(ctx, error),
    }
}

extern "C" fn assign_member_computed(
    ctx: *mut c_void,
    op: u64,
    object: u64,
    key: u64,
    old: u64,
    value: u64,
) -> u64 {
    let ctx = unsafe { ctx_of(ctx) };
    let agent = unsafe { &mut *ctx.agent };
    let vm = unsafe { &mut *ctx.vm };
    let object = Value::from_bits(object);
    let key = Value::from_bits(key);
    let value = Value::from_bits(value);
    let op = ASSIGN_OPS
        .get(op as usize)
        .copied()
        .unwrap_or(AssignOp::Assign);
    if crate::ir::is_compound_assign(&op) {
        if crate::ir::is_nullish(&object) {
            return slow_error(
                ctx,
                crate::ir::nullish_error("Cannot set properties of null"),
            );
        }
        let key = match crate::context::to_property_key(agent, &key) {
            Ok(key) => key,
            Err(error) => return slow_error(ctx, error),
        };
        let old = Value::from_bits(old);
        match vm.assign_member(
            agent,
            object,
            crate::ir::PropertyKeyName::Key(key),
            Some(old),
            value,
            op,
        ) {
            Ok(()) => match vm.stack.pop() {
                Some(result) => result.bits(),
                None => value.bits(),
            },
            Err(error) => slow_error(ctx, error),
        }
    } else {
        match vm.assign_computed_plain(agent, object, key, value) {
            Ok(()) => match vm.stack.pop() {
                Some(result) => result.bits(),
                None => value.bits(),
            },
            Err(error) => slow_error(ctx, error),
        }
    }
}

extern "C" fn fast_array_element_write(
    _ctx: *mut c_void,
    object: u64,
    key: u64,
    value: u64,
) -> u64 {
    // The JIT's inline dense-array store: mirror exactly the fast path of
    // `assign_computed_plain` (the Array kind check, the canonical index
    // Number check, then `array_element_write`). 1 = stored, 0 = fall back
    // to the full `assign_member_computed` helper (which re-runs the checks
    // and the [[Set]] machinery, including the nullish error). The helper
    // never sets the pending byte: the chain walk bails on any link that
    // is not a plain Ordinary/Array object, so no proxy trap or getter can
    // run, and `array_element_write` on that shape cannot error.
    let object = Value::from_bits(object);
    let ValueKind::Object(obj) = object.kind() else {
        return 0;
    };
    let ValueKind::Number(number) = Value::from_bits(key).kind() else {
        return 0;
    };
    if number.fract() != 0.0 || !(0.0..4294967295.0).contains(&number) {
        return 0;
    }
    let value = Value::from_bits(value);
    // A typed array stores by numeric index through `typed_array_element_set`
    // (IntegerIndexedElementSet — the same path `assign_computed_plain`
    // takes), skipping the key-string conversion the general helper would
    // do. Only a PRIMITIVE value is accepted: the element coercion
    // (ToNumber/ToBigInt) of an object can run user code (toPrimitive), and
    // the helper must not set the pending byte. The fallback re-runs the
    // coercion and throws the identical TypeError for a wrong content type
    // (BigInt on a Number array, ...) — nothing observable ran on the fast
    // attempt, so re-running is safe.
    if let crux::object::ObjectKind::IntegerIndexed(slots) = &obj.kind {
        if matches!(value.kind(), ValueKind::Object(_) | ValueKind::Function(_)) {
            return 0;
        }
        return match obj.typed_array_element_set(slots, number as u64, value) {
            Ok(true) => 1,
            _ => 0,
        };
    }
    if !matches!(obj.kind, crux::object::ObjectKind::Array(_)) {
        return 0;
    }
    match obj.array_element_write(number as u64, value) {
        Ok(Some(())) => 1,
        _ => 0,
    }
}

extern "C" fn dense_array_append(_ctx: *mut c_void, object: u64, index: u64, value: u64) -> u64 {
    // The JIT-inline dense append (gap-close M1 C): the compiled gate
    // verified the receiver is a dense Array and the key a canonical index
    // Number equal to `slots.length`; re-verify the dense gate cheaply,
    // then delegate the append (extensibility, chain-clean, buffer push,
    // length write + mirror, generation bump) to the shared
    // `array_element_write` — index == length takes its append branch, and
    // any deviation returns 0 (the caller re-runs the full [[Set]]
    // machinery; nothing observable ran on the fast attempt, so the
    // fallback is correct). Never sets the pending byte.
    let object = Value::from_bits(object);
    let ValueKind::Object(obj) = object.kind() else {
        return 0;
    };
    if obj.array_dense.get().is_none() {
        return 0;
    }
    match obj.array_element_write(index, Value::from_bits(value)) {
        Ok(Some(())) => 1,
        _ => 0,
    }
}

extern "C" fn load_context(ctx: *mut c_void, depth: u64, index: u64) -> u64 {
    let ctx = unsafe { ctx_of(ctx) };
    let vm = unsafe { &mut *ctx.vm };
    match vm.context_chain_env(depth as usize) {
        Ok(env) => {
            // Refresh the run the compiled depth-0 read addresses inline; a
            // deeper chain position resolves from another env, so it leaves
            // the cache alone.
            if depth == 0 {
                vm.cache_context_run(&env);
            }
            match crate::ir::context_env(&env).slot_value(index as usize) {
                Some(value) => value.bits(),
                None => slow_error(
                    ctx,
                    JsError::new(
                        ErrorKind::ReferenceError,
                        "Cannot access a binding before initialization".into(),
                    ),
                ),
            }
        }
        Err(error) => slow_error(ctx, error),
    }
}

extern "C" fn store_context(ctx: *mut c_void, depth: u64, index: u64, value: u64) -> u64 {
    let ctx = unsafe { ctx_of(ctx) };
    let vm = unsafe { &mut *ctx.vm };
    let value = Value::from_bits(value);
    let env = match vm.context_chain_env(depth as usize) {
        Ok(env) => env,
        Err(error) => return slow_error(ctx, error),
    };
    let declarative = crate::ir::context_env(&env);
    if declarative.slot_value(index as usize).is_none() {
        return slow_error(
            ctx,
            JsError::new(
                ErrorKind::ReferenceError,
                "Cannot access a binding before initialization".into(),
            ),
        );
    }
    if !declarative.slot_mutable(index as usize) {
        return slow_error(
            ctx,
            JsError::new(
                ErrorKind::TypeError,
                "Assignment to constant variable".into(),
            ),
        );
    }
    env.set_slot(index as usize, value);
    value.bits()
}

/// Read a step out of the running compiled body by index: the closure/
/// RegExp helpers receive the step index as an immediate (the payload — the
/// function AST, enclosing chains, pattern/flags strings — is not marshalled
/// across the FFI boundary; it is read back from the body's step stream).
fn step_at(ctx: &JitCallContext, step: u64) -> Option<&crate::ir::Step> {
    // SAFETY: `ctx.body` points at the `Rc<CompiledBody>` the runtime holds
    // for the duration of the compiled call (see `JitCallContext::body`).
    let body = unsafe { &*ctx.body };
    body.steps.get(step as usize)
}

extern "C" fn create_function(ctx: *mut c_void, step: u64) -> u64 {
    let ctx = unsafe { ctx_of(ctx) };
    let agent = unsafe { &mut *ctx.agent };
    let vm = unsafe { &mut *ctx.vm };
    let Some(crate::ir::Step::CreateFunction {
        function,
        strict,
        named,
        outer_chain,
        per_iteration_chain,
        site,
    }) = step_at(ctx, step)
    else {
        // The compiled code passes its own step index; a mismatch is an
        // internal invariant violation.
        unreachable!("create_function on a non-CreateFunction step");
    };
    // The Vm's lexical env is the authoritative running environment during
    // a JIT run: the interpreter's per-step context-env sync (skipped by
    // the JIT) keeps the agent context current, so reading the context
    // here would capture a STALE env after a block/catch pushed one.
    let env = vm.activation.lexical_env;
    match crate::function::instantiate_function_expression(
        agent,
        function,
        env,
        *strict,
        outer_chain.clone(),
        per_iteration_chain.clone(),
        named.clone(),
        Some(site),
    ) {
        Ok(value) => value.bits(),
        Err(error) => slow_error(ctx, error),
    }
}

extern "C" fn create_arrow(ctx: *mut c_void, step: u64) -> u64 {
    let ctx = unsafe { ctx_of(ctx) };
    let agent = unsafe { &mut *ctx.agent };
    let vm = unsafe { &mut *ctx.vm };
    let Some(crate::ir::Step::CreateArrow {
        is_async,
        params,
        body,
        strict,
        named,
        outer_chain,
        per_iteration_chain,
        span,
        site,
    }) = step_at(ctx, step)
    else {
        unreachable!("create_arrow on a non-CreateArrow step");
    };
    let env = vm.activation.lexical_env;
    match crate::function::instantiate_arrow(
        agent,
        *is_async,
        params.as_slice(),
        body,
        env,
        *strict,
        outer_chain.clone(),
        per_iteration_chain.clone(),
        *span,
        named.clone(),
        Some(site),
    ) {
        Ok(value) => value.bits(),
        Err(error) => slow_error(ctx, error),
    }
}

extern "C" fn create_function_decl(ctx: *mut c_void, step: u64) -> u64 {
    let ctx = unsafe { ctx_of(ctx) };
    let agent = unsafe { &mut *ctx.agent };
    let vm = unsafe { &mut *ctx.vm };
    let Some(crate::ir::Step::FunctionDeclInit {
        function,
        frame_slot,
        context_slot,
        outer_chain,
        per_iteration_chain,
        ..
    }) = step_at(ctx, step)
    else {
        unreachable!("create_function_decl on a non-FunctionDeclInit step");
    };
    let env = vm.activation.lexical_env;
    let value = match crate::function::instantiate_function(
        agent,
        function,
        env,
        vm.activation.strict,
        outer_chain.clone(),
        per_iteration_chain.clone(),
        false,
        None,
        None,
    ) {
        Ok(value) => value,
        Err(error) => return slow_error(ctx, error),
    };
    // The declaration's binding is either a frame slot or a capture-context
    // slot — mirrors the interpreter's `Step::FunctionDeclInit` arm.
    if let Some(slot) = frame_slot {
        *vm.frame_get_mut(*slot) = value;
    } else if let Some(index) = context_slot {
        let env = match vm.context_chain_env(0) {
            Ok(env) => env,
            Err(error) => return slow_error(ctx, error),
        };
        env.set_slot(*index, value);
    } else {
        unreachable!("FunctionDeclInit without a binding slot (the scan allocated one)");
    }
    value.bits()
}

extern "C" fn new_target(ctx: *mut c_void) -> u64 {
    let ctx = unsafe { ctx_of(ctx) };
    let agent = unsafe { &mut *ctx.agent };
    let vm = unsafe { &mut *ctx.vm };
    // Cut 62: the certified path's `new.target` is the per-run Vm field
    // (the frame-slot model has no FunctionEnv); the env path reads the
    // running this-environment's binding.
    let value = if vm.activation.body_context.is_some() {
        vm.active_new_target()
    } else {
        match crate::context::get_new_target(agent) {
            Ok(value) => value,
            Err(error) => return slow_error(ctx, error),
        }
    };
    value.bits()
}

extern "C" fn regexp_literal(ctx: *mut c_void, step: u64) -> u64 {
    let ctx = unsafe { ctx_of(ctx) };
    let agent = unsafe { &mut *ctx.agent };
    let Some(crate::ir::Step::RegExpLiteral { pattern, flags }) = step_at(ctx, step) else {
        unreachable!("regexp_literal on a non-RegExpLiteral step");
    };
    match crate::expr::eval_regexp_literal(agent, pattern, flags) {
        Ok(value) => value.bits(),
        Err(error) => slow_error(ctx, error),
    }
}

extern "C" fn tagged_template(ctx: *mut c_void, tag: u64, this: u64, step: u64) -> u64 {
    let ctx = unsafe { ctx_of(ctx) };
    let agent = unsafe { &mut *ctx.agent };
    let vm = unsafe { &mut *ctx.vm };
    let Some(crate::ir::Step::TaggedTemplate(template)) = step_at(ctx, step) else {
        unreachable!("tagged_template on a non-TaggedTemplate step");
    };
    // Mirror the interpreter's `Step::TaggedTemplate` handler: pop the
    // argument boundary and split the substitutions (built by the compiled
    // ArgsBase/ArgsPush steps into the Vm's vector), then run the tag. The
    // substitution Vec is unrooted while the tag invocation allocates, so
    // `--gc-stress` is suppressed for the window (like the handler).
    let base = match vm.args_base_stack.pop() {
        Some(base) => base,
        None => {
            return slow_error(
                ctx,
                JsError::new(
                    ErrorKind::SyntaxError,
                    "TaggedTemplate without an argument boundary".into(),
                ),
            );
        }
    };
    let substitutions = vm.args.split_off(base);
    let mut roots = crux::heap::RootScope::new();
    roots.root(&substitutions);
    match crate::ir::tagged_template(
        agent,
        vm,
        Value::from_bits(this),
        Value::from_bits(tag),
        template,
        substitutions,
    ) {
        Ok(value) => value.bits(),
        Err(error) => slow_error(ctx, error),
    }
}

extern "C" fn tail_call(
    ctx: *mut c_void,
    callee: u64,
    this: u64,
    argc: u64,
    args: *mut u64,
    direct_eval: u64,
) -> u64 {
    let ctx = unsafe { ctx_of(ctx) };
    let agent = unsafe { &mut *ctx.agent };
    let vm = unsafe { &mut *ctx.vm };
    let callee = Value::from_bits(callee);
    let this = Value::from_bits(this);
    // The arguments live in the JIT's private buffer (helpers receive
    // `&mut Vm` and may reallocate `vm.stack`, so the machine code never
    // aliases it); copy them out like `tail_call_shared` does from the
    // interpreter stack.
    let args: Vec<Value> =
        unsafe { std::slice::from_raw_parts(args as *const Value, argc as usize) }.to_vec();
    // Direct eval in tail position (`return eval(x)`), mirroring
    // `tail_call_shared`'s eval arm: the eval'd script runs with the
    // caller's environment, so the frame replacement never applies.
    if direct_eval != 0
        && match crate::ir::is_eval_function(agent, &callee) {
            Ok(eval) => eval,
            Err(error) => return slow_error(ctx, error),
        }
    {
        let source = args.first().cloned().unwrap_or(Value::Undefined);
        if !matches!(source.kind(), ValueKind::String(_)) {
            return source.bits();
        }
        let source = match crux::convert::to_string(&source) {
            Ok(source) => source,
            Err(error) => return slow_error(ctx, error),
        };
        return match crate::script::perform_eval(agent, &source, vm.activation.strict, true) {
            Ok(result) => result.bits(),
            Err(error) => slow_error(ctx, error),
        };
    }
    // Frame replacement for an ordinary-callable ECMAScript callee in a
    // single realm; everything else takes the normal call path whose result
    // completes this body's return (mirrors `tail_call_shared`).
    let replaced = (|| -> Result<Option<std::rc::Rc<crate::ir::CompiledBody>>, JsError> {
        if let ValueKind::Function(function) = callee.kind()
            && matches!(function.kind, crux::function::FunctionKind::EcmaScript)
            && agent.realm_count.get() == 1
        {
            return vm.tail_prepare_ordinary(agent, &function, this, &args);
        }
        Ok(None)
    })();
    match replaced {
        Ok(Some(ir)) => {
            // The frame is replaced and the Vm is reset for `ir`; the
            // runtime loops on it (TCO semantics: bounded native stack).
            ctx.tail = true;
            vm.tail_replaced = Some(ir);
            0
        }
        Ok(None) => match crate::function::call_inner(agent, &callee, this, &args) {
            Ok(value) => value.bits(),
            Err(error) => slow_error(ctx, error),
        },
        Err(error) => slow_error(ctx, error),
    }
}

// ----- Cut 49: the vector call form (≥3 args or a spread) -----
//
// The compiler emits `ArgsBase`/`ArgsPush`/`ArgsSpread` to build the
// argument vector in `Vm::args` (the same channel the interpreter's
// `Step::Call`/`Step::TailCall` vector handlers read), then the vector
// `Call`/`TailCall` steps. The JIT lowers the vector-build steps to these
// helpers and bridges the work-buffer operands onto `vm.stack` for the
// existing vector handlers (mirroring `call_slow`).

extern "C" fn args_base(ctx: *mut c_void) -> u64 {
    let ctx = unsafe { ctx_of(ctx) };
    let vm = unsafe { &mut *ctx.vm };
    vm.args_base_stack.push(vm.args.len());
    0
}

/// Collect `iterable`'s elements (the spread protocol, spec 7.4), with the
/// for-of machinery's dense-Array fast path: a plain Array with the stock
/// `@@iterator` iterates via the generation-validated element cache instead
/// of creating the iterator object and calling `next()` per element
/// (observably identical — the stock iterator is empty and unobservable).
/// Mirrors `for_of_next`'s element read: a cache miss (a hole or structural
/// change) falls back to the full Get. The generic path is the existing
/// `get_iterator`/`iterator_step` loop, unchanged.
fn spread_elements(agent: &mut Agent, iterable: &Value) -> Result<Vec<Value>, JsError> {
    // The iterator record and every collected element are Rust locals (the
    // collection is a Rust-heap Vec the collector cannot see) across the
    // user-code `next` calls below.
    let mut roots = crux::heap::RootScope::new();
    roots.root_value(*iterable);
    match crate::expr::for_of_begin(agent, iterable)? {
        crate::expr::ForOfState::FastArray(array) => {
            roots.root_value(array);
            let length = Vm::array_length(agent, &array)?;
            let mut values = Vec::with_capacity(length as usize);
            for index in 0..length {
                let value = match Vm::array_element_get(agent, &array, index) {
                    Some(value) => value,
                    None => {
                        let key = crux::property::PropertyKey::from_utf8(&index.to_string());
                        crate::context::get_property_key(agent, &array, &key, array)?
                    }
                };
                roots.root_value(value);
                values.push(value);
            }
            Ok(values)
        }
        // The generic path: the full iterator protocol. The record comes
        // from `for_of_begin` — the `@@iterator` method was fetched exactly
        // once (re-fetching would fire a getter twice, an observable
        // divergence).
        crate::expr::ForOfState::Generic(record) => {
            roots.root(&record);
            let mut values = Vec::new();
            loop {
                match crate::expr::iterator_step(agent, &record) {
                    Ok(Some(value)) => {
                        roots.root_value(value);
                        values.push(value);
                    }
                    Ok(None) => return Ok(values),
                    Err(error) => return Err(error),
                }
            }
        }
    }
}

extern "C" fn args_push(ctx: *mut c_void, value: u64) -> u64 {
    let ctx = unsafe { ctx_of(ctx) };
    let vm = unsafe { &mut *ctx.vm };
    vm.args.push(Value::from_bits(value));
    0
}

extern "C" fn args_spread(ctx: *mut c_void, iterable: u64) -> u64 {
    let ctx = unsafe { ctx_of(ctx) };
    let agent = unsafe { &mut *ctx.agent };
    let vm = unsafe { &mut *ctx.vm };
    let iterable = Value::from_bits(iterable);
    let mut roots = crux::heap::RootScope::new();
    roots.root_value(iterable);
    match spread_elements(agent, &iterable) {
        Ok(values) => {
            roots.root(&values);
            vm.args.extend(values);
            0
        }
        Err(error) => slow_error(ctx, error),
    }
}

extern "C" fn call_vector(ctx: *mut c_void, this: u64, callee: u64, direct_eval: u64) -> u64 {
    let ctx = unsafe { ctx_of(ctx) };
    let agent = unsafe { &mut *ctx.agent };
    let vm = unsafe { &mut *ctx.vm };
    let entry_len = vm.stack.len();
    let base = match vm.args_base_stack.pop() {
        Some(base) => base,
        None => {
            return slow_error(
                ctx,
                JsError::new(
                    ErrorKind::SyntaxError,
                    "Call without an argument boundary".into(),
                ),
            );
        }
    };
    let argc = vm.args.len() - base;
    vm.stack.push(Value::from_bits(this));
    vm.stack.push(Value::from_bits(callee));
    for index in base..vm.args.len() {
        let value = vm.args[index];
        vm.stack.push(value);
    }
    vm.args.truncate(base);
    // The vector form now routes through the SAME fast-form core as a
    // `CallFast` site: `do_call_fast`'s `fast_call_core` handles the
    // certified-leaf inline run (JIT `run_jit_leaf` or the interpreter's
    // `run_inline_leaf` on this Vm — no pool round-trip, no execution-
    // context push), direct eval, the callable check, and the general call.
    match vm.do_call_fast(agent, argc, direct_eval != 0) {
        Ok(()) => {
            // The general path withdrew the activation; complete it here (see
            // `call_slow`).
            if vm.has_pending_call()
                && let Err(error) = vm.complete_pending_call(agent)
            {
                vm.stack.truncate(entry_len);
                return slow_error(ctx, error);
            }
            let result = match vm.stack.pop() {
                Some(value) => value,
                None => {
                    vm.stack.truncate(entry_len);
                    return slow_error(
                        ctx,
                        JsError::new(
                            ErrorKind::TypeError,
                            "the JIT vector call produced no result".into(),
                        ),
                    );
                }
            };
            debug_assert_eq!(vm.stack.len(), entry_len);
            result.bits()
        }
        Err(error) => {
            vm.stack.truncate(entry_len);
            slow_error(ctx, error)
        }
    }
}

extern "C" fn construct(ctx_raw: *mut c_void, callee: u64, sp: u64) -> u64 {
    let ctx = unsafe { ctx_of(ctx_raw) };
    let agent = unsafe { &mut *ctx.agent };
    let vm = unsafe { &mut *ctx.vm };
    // Mirror the interpreter's `Step::Construct`: pop the argument
    // boundary and run the construct-inline leaf fast path or the general
    // construct machinery, returning the constructed value (the machine
    // code pushes it onto the work stack). The caller's ctx + current
    // working `sp` ride along so an environment-free leaf body can run on
    // the caller's ctx with a frame carved from its buffer (no per-construct
    // ctx rebuild) — see `step_construct_shared`.
    match vm.step_construct_shared(agent, Value::from_bits(callee), ctx_raw, sp) {
        Ok(value) => value.bits(),
        Err(error) => slow_error(ctx, error),
    }
}

/// The fused plain-argument construct: the callee and `argc` arguments live in
/// the compiled body's working region (no VM argument vector). `sp` is the
/// construct's carve base: the per-step tier passes the result slot at the
/// bottom of the `[callee, args..]` region, the optimizing tier passes the end
/// of the argument run.
extern "C" fn construct_args(
    ctx_raw: *mut c_void,
    callee: u64,
    args: *mut u64,
    argc: u64,
    sp: u64,
) -> u64 {
    let ctx = unsafe { ctx_of(ctx_raw) };
    let agent = unsafe { &mut *ctx.agent };
    let vm = unsafe { &mut *ctx.vm };
    // The compiled caller writes `argc` NaN-boxed values into its working
    // region before the call. That region is a range of `vm.stack` (a
    // per-step carve base may sit at its bottom and overlap the arguments):
    // the shared construct core detects the stack range from the pointer and
    // consumes it in place (reading by index while the frame is written, each
    // write lagging its read), so no `[Value; FAST_CALL_MAX_ARGS]`/Vec copy is
    // made. A pointer outside `vm.stack` stays an external slice and is rooted
    // by the core.
    match vm.step_construct_from_raw_args(
        agent,
        Value::from_bits(callee),
        args as *const Value,
        argc as usize,
        Some((ctx_raw, sp as usize)),
    ) {
        Ok(value) => value.bits(),
        Err(error) => slow_error(ctx, error),
    }
}

extern "C" fn tail_call_vector(ctx: *mut c_void, this: u64, callee: u64, direct_eval: u64) -> u64 {
    let ctx = unsafe { ctx_of(ctx) };
    let agent = unsafe { &mut *ctx.agent };
    let vm = unsafe { &mut *ctx.vm };
    let base = match vm.args_base_stack.pop() {
        Some(base) => base,
        None => {
            return slow_error(
                ctx,
                JsError::new(
                    ErrorKind::SyntaxError,
                    "TailCall without an argument boundary".into(),
                ),
            );
        }
    };
    let args = vm.args.split_off(base);
    let this = Value::from_bits(this);
    let callee = Value::from_bits(callee);
    let mut roots = crux::heap::RootScope::new();
    roots.root(&args);
    roots.root_value(this);
    roots.root_value(callee);
    // Direct eval in tail position, mirroring `tail_call`'s eval arm: the
    // eval'd script runs with the caller's environment, so the frame
    // replacement never applies.
    if direct_eval != 0
        && match crate::ir::is_eval_function(agent, &callee) {
            Ok(eval) => eval,
            Err(error) => return slow_error(ctx, error),
        }
    {
        let source = args.first().cloned().unwrap_or(Value::Undefined);
        if !matches!(source.kind(), ValueKind::String(_)) {
            return source.bits();
        }
        let source = match crux::convert::to_string(&source) {
            Ok(source) => source,
            Err(error) => return slow_error(ctx, error),
        };
        return match crate::script::perform_eval(agent, &source, vm.activation.strict, true) {
            Ok(result) => result.bits(),
            Err(error) => slow_error(ctx, error),
        };
    }
    // Frame replacement for an ordinary-callable ECMAScript callee in a
    // single realm; everything else takes the normal call path whose result
    // completes this body's return (mirrors `tail_call`).
    let replaced = (|| -> Result<Option<std::rc::Rc<crate::ir::CompiledBody>>, JsError> {
        if let ValueKind::Function(function) = callee.kind()
            && matches!(function.kind, crux::function::FunctionKind::EcmaScript)
            && agent.realm_count.get() == 1
        {
            return vm.tail_prepare_ordinary(agent, &function, this, &args);
        }
        Ok(None)
    })();
    match replaced {
        Ok(Some(ir)) => {
            ctx.tail = true;
            vm.tail_replaced = Some(ir);
            0
        }
        Ok(None) => match crate::function::call_inner(agent, &callee, this, &args) {
            Ok(value) => value.bits(),
            Err(error) => slow_error(ctx, error),
        },
        Err(error) => slow_error(ctx, error),
    }
}

extern "C" fn tail_call_self_vector(ctx: *mut c_void) -> u64 {
    let ctx = unsafe { ctx_of(ctx) };
    let agent = unsafe { &mut *ctx.agent };
    let vm = unsafe { &mut *ctx.vm };
    // SAFETY: `ctx.body` points at the `Rc<CompiledBody>` the runtime holds
    // for the duration of the compiled call (see `JitCallContext::body`).
    let body = unsafe { &*ctx.body };
    let Some(scope) = body.scope.as_ref() else {
        return slow_error(
            ctx,
            JsError::new(
                ErrorKind::TypeError,
                "self-tail-call without a certified scope".into(),
            ),
        );
    };
    let base = match vm.args_base_stack.pop() {
        Some(base) => base,
        None => {
            return slow_error(
                ctx,
                JsError::new(
                    ErrorKind::SyntaxError,
                    "TailCall without an argument boundary".into(),
                ),
            );
        }
    };
    let args = vm.args.split_off(base);
    let argc = args.len();
    // Rebind the frame IN PLACE: the JIT's frame pointer stays live across
    // the jump, so a `reset`/`setup_frame` (which can reallocate the buffer)
    // is out — the machine code's re-entry block re-seeds the per-run
    // variables instead, exactly like the fast-form self jump. A nested
    // certified activation's frame is carved on `vm.stack` and addressed by
    // `leaf_frame_base`, so the rebind targets that segment instead of the
    // outer caller's `vm.frame`.
    let frame_len = scope.frame_size;
    let current_base = vm.current_frame().map(|current| current.base as usize);
    let frame = match current_base {
        Some(base) => base
            .checked_add(frame_len)
            .filter(|end| *end <= vm.stack.len())
            .and_then(|end| vm.stack.get_mut(base..end)),
        None => match &mut vm.frame {
            crate::ir::SlotFrame::Inline(buf) => buf.get_mut(..frame_len),
            crate::ir::SlotFrame::Heap(vec) => vec.get_mut(..frame_len),
        },
    };
    let Some(frame) = frame else {
        return slow_error(
            ctx,
            JsError::new(
                ErrorKind::TypeError,
                "self-tail-call frame is unavailable".into(),
            ),
        );
    };
    // The parameter slots copy straight from the argument vector; the
    // remaining slots go back to their entry state (tdz-aware).
    let params = scope.arity.min(argc);
    frame[..params].copy_from_slice(&args[..params]);
    for (slot, value) in frame.iter_mut().enumerate().skip(params) {
        *value = if scope.tdz_store.get(slot).copied().unwrap_or(false) {
            Value::uninitialized()
        } else {
            Value::Undefined
        };
    }
    let _ = agent;
    1
}

extern "C" fn array_begin(ctx: *mut c_void) -> u64 {
    let ctx = unsafe { ctx_of(ctx) };
    let agent = unsafe { &mut *ctx.agent };
    let vm = unsafe { &mut *ctx.vm };
    match crate::builtins::array::array_create(agent, 0.0) {
        Ok(array) => {
            vm.array_index_stack.push(0);
            Value::Object(array).bits()
        }
        Err(error) => slow_error(ctx, error),
    }
}

extern "C" fn array_element(ctx: *mut c_void, array: u64, value: u64) -> u64 {
    let ctx = unsafe { ctx_of(ctx) };
    let vm = unsafe { &mut *ctx.vm };
    let array = Value::from_bits(array);
    let value = Value::from_bits(value);
    // The define can grow the dense buffer, and the operands are only Rust
    // locals at this point.
    let mut roots = crux::heap::RootScope::new();
    roots.root_value(array);
    roots.root_value(value);
    let index = match vm.array_index_stack.last_mut() {
        Some(index) => *index,
        None => {
            return slow_error(
                ctx,
                JsError::new(
                    ErrorKind::SyntaxError,
                    "ArrayElement without an array".into(),
                ),
            );
        }
    };
    // The literal's own array is the fresh dense Array `array_begin`
    // created, so the index-native CreateDataProperty stores directly.
    let result = match array.kind() {
        ValueKind::Object(obj) => obj
            .create_data_property_index(index as u64, value)
            .map(|_| ()),
        _ => crate::ir::array_set(&array, &index.to_string(), value),
    };
    if let Err(error) = result {
        return slow_error(ctx, error);
    }
    *vm.array_index_stack.last_mut().expect("an array is open") = index + 1;
    array.bits()
}

extern "C" fn array_spread(ctx: *mut c_void, array: u64, iterable: u64) -> u64 {
    let ctx = unsafe { ctx_of(ctx) };
    let agent = unsafe { &mut *ctx.agent };
    let vm = unsafe { &mut *ctx.vm };
    let array = Value::from_bits(array);
    let iterable = Value::from_bits(iterable);
    // `spread_elements` runs user code and allocates while the array and the
    // source are only Rust locals; the collected values are a Rust-heap Vec.
    let mut roots = crux::heap::RootScope::new();
    roots.root_value(array);
    roots.root_value(iterable);
    let start = match vm.array_index_stack.last_mut() {
        Some(index) => *index,
        None => {
            return slow_error(
                ctx,
                JsError::new(
                    ErrorKind::SyntaxError,
                    "ArraySpread without an array".into(),
                ),
            );
        }
    };
    let values = match spread_elements(agent, &iterable) {
        Ok(values) => values,
        Err(error) => return slow_error(ctx, error),
    };
    roots.root(&values);
    let mut index = start;
    for value in values {
        let result = match array.kind() {
            ValueKind::Object(obj) => obj
                .create_data_property_index(index as u64, value)
                .map(|_| ()),
            _ => crate::ir::array_set(&array, &index.to_string(), value),
        };
        if let Err(error) = result {
            return slow_error(ctx, error);
        }
        index += 1;
    }
    *vm.array_index_stack.last_mut().expect("an array is open") = index;
    array.bits()
}

extern "C" fn array_hole(ctx: *mut c_void) -> u64 {
    let ctx = unsafe { ctx_of(ctx) };
    let vm = unsafe { &mut *ctx.vm };
    match vm.array_index_stack.last_mut() {
        Some(index) => {
            *index += 1;
            0
        }
        None => slow_error(
            ctx,
            JsError::new(ErrorKind::SyntaxError, "ArrayHole without an array".into()),
        ),
    }
}

extern "C" fn array_end(ctx: *mut c_void, array: u64) -> u64 {
    let ctx = unsafe { ctx_of(ctx) };
    let vm = unsafe { &mut *ctx.vm };
    let array = Value::from_bits(array);
    // Setting `length` can allocate.
    let mut roots = crux::heap::RootScope::new();
    roots.root_value(array);
    let length = match vm.array_index_stack.pop() {
        Some(length) => length,
        None => {
            return slow_error(
                ctx,
                JsError::new(ErrorKind::SyntaxError, "ArrayEnd without an array".into()),
            );
        }
    };
    let ValueKind::Object(obj) = array.kind() else {
        return slow_error(
            ctx,
            JsError::new(ErrorKind::TypeError, "not an object".into()),
        );
    };
    // A dense literal whose element defines already reached the element
    // count (no trailing holes) needs no [[Set]] of length — assigning the
    // own length its current value is unobservable, and the full
    // ArraySetLength path costs ~1us per literal.
    let needs_set = match obj.array_length_dense() {
        Some(current) => current as usize != length,
        None => true,
    };
    if needs_set {
        match obj.set(
            &crux::JsString::from_utf8("length"),
            Value::Number(length as f64),
            true,
        ) {
            Ok(_) => {}
            Err(error) => return slow_error(ctx, error),
        }
    }
    array.bits()
}

/// The compiled `Step::ArrayFast` fused whole-literal create. The machine
/// code pushed one value per element in source order below the working `sp`,
/// in the rooted JIT buffer, so the shared create (which allocates the array
/// and appends the values) is safe to run under them. The machine code drops
/// the consumed values and pushes the returned array.
extern "C" fn array_fast(ctx: *mut c_void, count: u64, sp: u64) -> u64 {
    let ctx = unsafe { ctx_of(ctx) };
    let agent = unsafe { &mut *ctx.agent };
    let n = count as usize;
    let base = (sp as usize).saturating_sub(n * 8);
    // SAFETY: `sp` points into the machine-code working region (the rooted
    // JIT buffer) with the n consumed values below it — the compiled
    // `ArrayFast` step pushed exactly one value per element in source order.
    let values: &[Value] = unsafe { std::slice::from_raw_parts(base as *const Value, n) };
    match crate::ir::array_fast_create(agent, values) {
        Ok(value) => value.bits(),
        Err(error) => slow_error(ctx, error),
    }
}

// ----- Cut 53: object literals -----
//
// One helper per step, mirroring the interpreter's handlers: `ObjectBegin`
// creates the plain object (the realm's Object.prototype), the init/method/
// accessor steps define the properties with the object riding the work
// stack, `ObjectSpread` copies an iterable's own enumerable properties. The
// method/accessor steps carry their function payloads in the running body
// and read them back via the step index (the Cut 44 pattern).

extern "C" fn object_begin(ctx: *mut c_void) -> u64 {
    let ctx = unsafe { ctx_of(ctx) };
    let agent = unsafe { &mut *ctx.agent };
    let proto = match agent
        .current_realm()
        .ok()
        .and_then(|realm| realm.intrinsics.object_prototype())
        .and_then(|value| crate::context::as_object(&value))
    {
        Some(proto) => proto,
        None => {
            return slow_error(
                ctx,
                JsError::new(ErrorKind::TypeError, "no realm Object.prototype".into()),
            );
        }
    };
    Value::Object(crux::object::JsObject::ordinary_object_create(Some(proto))).bits()
}

extern "C" fn object_fast(ctx: *mut c_void, step: u64, sp: u64) -> u64 {
    // Cut 72: the compiled `Step::ObjectFast` whole-literal fused create.
    // The names payload is read back from the running body; the n values
    // sit below the machine-code working `sp` in source order (v0 lowest),
    // in the rooted JIT buffer, so the shared create (which allocates the
    // object and forks the shape chain) is safe to run under them. The
    // machine code drops the consumed values and pushes the returned
    // object.
    let ctx = unsafe { ctx_of(ctx) };
    let agent = unsafe { &mut *ctx.agent };
    let Some(crate::ir::Step::ObjectFast { names }) = step_at(ctx, step) else {
        unreachable!("object_fast on a non-ObjectFast step");
    };
    let n = names.len();
    let base = (sp as usize).saturating_sub(n * 8);
    // SAFETY: `sp` points into the machine-code working region (the rooted
    // JIT buffer) with the n consumed values below it — the compiled
    // `ObjectFast` step pushed exactly one value per name in source order.
    let values: &[Value] = unsafe { std::slice::from_raw_parts(base as *const Value, n) };
    match crate::ir::object_fast_create(agent, names, values) {
        Ok(value) => value.bits(),
        Err(error) => slow_error(ctx, error),
    }
}

extern "C" fn object_init_name(
    ctx: *mut c_void,
    object: u64,
    name: u64,
    set_name: u64,
    shorthand: u64,
    value: u64,
) -> u64 {
    let ctx = unsafe { ctx_of(ctx) };
    let object = Value::from_bits(object);
    let value = Value::from_bits(value);
    match crate::ir::object_init(
        &object,
        &syntax::ast::PropertyName::Ident(name as crux::AtomId),
        value,
        set_name != 0,
        shorthand != 0,
    ) {
        Ok(()) => object.bits(),
        Err(error) => slow_error(ctx, error),
    }
}

extern "C" fn object_init_computed(
    ctx: *mut c_void,
    object: u64,
    key: u64,
    set_name: u64,
    value: u64,
) -> u64 {
    let ctx = unsafe { ctx_of(ctx) };
    let agent = unsafe { &mut *ctx.agent };
    let object = Value::from_bits(object);
    let key = Value::from_bits(key);
    let value = Value::from_bits(value);
    let ValueKind::Object(obj) = object.kind() else {
        return slow_error(
            ctx,
            JsError::new(ErrorKind::TypeError, "not an object".into()),
        );
    };
    let key = match crate::context::to_property_key(agent, &key) {
        Ok(key) => key,
        Err(error) => return slow_error(ctx, error),
    };
    match crate::ir::object_init_key(&obj, key, value, set_name != 0) {
        Ok(()) => object.bits(),
        Err(error) => slow_error(ctx, error),
    }
}

extern "C" fn object_key_to_property_key(ctx: *mut c_void, key: u64) -> u64 {
    let ctx = unsafe { ctx_of(ctx) };
    let agent = unsafe { &mut *ctx.agent };
    let key = Value::from_bits(key);
    match crate::context::to_property_key(agent, &key) {
        Ok(crux::property::PropertyKey::String(id)) => agent.atom_string_value(id).bits(),
        Ok(crux::property::PropertyKey::Symbol(symbol)) => Value::Symbol(symbol).bits(),
        Err(error) => slow_error(ctx, error),
    }
}

extern "C" fn object_method_name(ctx: *mut c_void, object: u64, step: u64) -> u64 {
    let ctx = unsafe { ctx_of(ctx) };
    let agent = unsafe { &mut *ctx.agent };
    let vm = unsafe { &mut *ctx.vm };
    let object = Value::from_bits(object);
    let Some(crate::ir::Step::ObjectMethodName { name, function }) = step_at(ctx, step) else {
        unreachable!("object_method_name on a non-ObjectMethodName step");
    };
    let strict = unsafe { &*ctx.body }.strict;
    match crate::ir::object_method(
        agent,
        vm.activation.lexical_env,
        &object,
        crux::property::PropertyKey::String(*name),
        function,
        strict,
    ) {
        Ok(()) => object.bits(),
        Err(error) => slow_error(ctx, error),
    }
}

extern "C" fn object_method_computed(ctx: *mut c_void, object: u64, key: u64, step: u64) -> u64 {
    let ctx = unsafe { ctx_of(ctx) };
    let agent = unsafe { &mut *ctx.agent };
    let vm = unsafe { &mut *ctx.vm };
    let object = Value::from_bits(object);
    let key = Value::from_bits(key);
    let Some(crate::ir::Step::ObjectMethodComputed { function }) = step_at(ctx, step) else {
        unreachable!("object_method_computed on a non-ObjectMethodComputed step");
    };
    let strict = unsafe { &*ctx.body }.strict;
    let key = match crate::context::to_property_key(agent, &key) {
        Ok(key) => key,
        Err(error) => return slow_error(ctx, error),
    };
    match crate::ir::object_method(
        agent,
        vm.activation.lexical_env,
        &object,
        key,
        function,
        strict,
    ) {
        Ok(()) => object.bits(),
        Err(error) => slow_error(ctx, error),
    }
}

extern "C" fn object_accessor_name(ctx: *mut c_void, object: u64, step: u64) -> u64 {
    let ctx = unsafe { ctx_of(ctx) };
    let agent = unsafe { &mut *ctx.agent };
    let vm = unsafe { &mut *ctx.vm };
    let object = Value::from_bits(object);
    let Some(crate::ir::Step::ObjectAccessorName {
        name,
        get,
        param,
        body,
        span,
    }) = step_at(ctx, step)
    else {
        unreachable!("object_accessor_name on a non-ObjectAccessorName step");
    };
    let strict = unsafe { &*ctx.body }.strict;
    match crate::ir::object_accessor(
        agent,
        vm.activation.lexical_env,
        &object,
        crux::property::PropertyKey::String(*name),
        *get,
        param.as_ref(),
        body,
        strict,
        *span,
    ) {
        Ok(()) => object.bits(),
        Err(error) => slow_error(ctx, error),
    }
}

extern "C" fn object_accessor_computed(ctx: *mut c_void, object: u64, key: u64, step: u64) -> u64 {
    let ctx = unsafe { ctx_of(ctx) };
    let agent = unsafe { &mut *ctx.agent };
    let vm = unsafe { &mut *ctx.vm };
    let object = Value::from_bits(object);
    let key = Value::from_bits(key);
    let Some(crate::ir::Step::ObjectAccessorComputed {
        get,
        param,
        body,
        span,
    }) = step_at(ctx, step)
    else {
        unreachable!("object_accessor_computed on a non-ObjectAccessorComputed step");
    };
    let strict = unsafe { &*ctx.body }.strict;
    let key = match crate::context::to_property_key(agent, &key) {
        Ok(key) => key,
        Err(error) => return slow_error(ctx, error),
    };
    match crate::ir::object_accessor(
        agent,
        vm.activation.lexical_env,
        &object,
        key,
        *get,
        param.as_ref(),
        body,
        strict,
        *span,
    ) {
        Ok(()) => object.bits(),
        Err(error) => slow_error(ctx, error),
    }
}

extern "C" fn object_spread(ctx: *mut c_void, object: u64, from: u64) -> u64 {
    let ctx = unsafe { ctx_of(ctx) };
    let agent = unsafe { &mut *ctx.agent };
    let object = Value::from_bits(object);
    let from = Value::from_bits(from);
    let ValueKind::Object(obj) = object.kind() else {
        return slow_error(
            ctx,
            JsError::new(ErrorKind::TypeError, "not an object".into()),
        );
    };
    match crate::expr::copy_data_properties(agent, &obj, &from) {
        Ok(()) => object.bits(),
        Err(error) => slow_error(ctx, error),
    }
}

// ----- Cut 54: string literals and template concat -----

extern "C" fn push_str(ctx: *mut c_void, step: u64) -> u64 {
    let ctx = unsafe { ctx_of(ctx) };
    let Some(crate::ir::Step::PushStr(text)) = step_at(ctx, step) else {
        unreachable!("push_str on a non-PushStr step");
    };
    Value::String(crux::Handle::new(text.clone())).bits()
}

extern "C" fn template_sub(ctx: *mut c_void, value: u64) -> u64 {
    let ctx = unsafe { ctx_of(ctx) };
    let agent = unsafe { &mut *ctx.agent };
    let value = Value::from_bits(value);
    match crate::ir::template_sub(agent, &value) {
        Ok(out) => out.bits(),
        Err(error) => slow_error(ctx, error),
    }
}

extern "C" fn template_join(ctx: *mut c_void, step: u64, sp: u64) -> u64 {
    // The compiled `Step::TemplateJoin` whole-literal assembly. The `quasis`
    // payload is read back from the running body; the substitution values sit
    // below the machine-code working `sp` in source order (they are rooted
    // there, in the JIT buffer). The machine code drops the consumed values
    // and pushes the returned string.
    let ctx = unsafe { ctx_of(ctx) };
    let agent = unsafe { &mut *ctx.agent };
    let Some(crate::ir::Step::TemplateJoin { quasis }) = step_at(ctx, step) else {
        unreachable!("template_join on a non-TemplateJoin step");
    };
    let n = quasis.len().saturating_sub(1);
    let base = (sp as usize).saturating_sub(n * 8);
    // SAFETY: `sp` points into the machine-code working region (the rooted
    // JIT buffer) with the n substitution values below it — the compiled
    // template steps pushed exactly one value per substitution, in source
    // order.
    let values: &[Value] = unsafe { std::slice::from_raw_parts(base as *const Value, n) };
    match crate::ir::template_join(agent, quasis, values) {
        Ok(out) => out.bits(),
        Err(error) => slow_error(ctx, error),
    }
}

extern "C" fn push_const(ctx: *mut c_void, step: u64) -> u64 {
    let ctx = unsafe { ctx_of(ctx) };
    let Some(crate::ir::Step::Push(value)) = step_at(ctx, step) else {
        unreachable!("push_const on a non-Push step");
    };
    value.bits()
}

extern "C" fn load_const(ctx: *mut c_void, step: u64, op: u64, field: u64) -> u64 {
    let ctx = unsafe { ctx_of(ctx) };
    let Some(crate::ir::Step::RunRegBody { ops }) = step_at(ctx, step) else {
        unreachable!("load_const on a non-RunRegBody step");
    };
    let Some(op) = ops.get(op as usize) else {
        unreachable!("load_const op index");
    };
    let value = match (op, field) {
        (crate::ir::LeafOp::LoadConst(value), 0)
        | (crate::ir::LeafOp::BinConst { value, .. }, 0) => *value,
        (crate::ir::LeafOp::StoreMemberName { value, .. }, 1) => reg_const(value),
        (crate::ir::LeafOp::GetMemberComputed { key, .. }, 2)
        | (crate::ir::LeafOp::GetMemberComputedLocal { key, .. }, 2) => reg_const(key),
        (crate::ir::LeafOp::StoreMemberComputed { key, .. }, 3) => reg_const(key),
        (crate::ir::LeafOp::StoreMemberComputed { value, .. }, 4) => reg_const(value),
        (crate::ir::LeafOp::StoreMemberComputedSlot { key, .. }, 3) => reg_const(key),
        (crate::ir::LeafOp::StoreMemberComputedSlot { value, .. }, 4) => reg_const(value),
        (crate::ir::LeafOp::StoreMemberComputedLocal { key, .. }, 5) => reg_const(key),
        (crate::ir::LeafOp::CompoundMemberComputedLocal { rhs, .. }, 5) => reg_const(rhs),
        (crate::ir::LeafOp::CompoundMemberComputedLocal { key, .. }, 6) => reg_const(key),
        (crate::ir::LeafOp::UpdateMemberComputedLocal { key, .. }, 5) => reg_const(key),
        (crate::ir::LeafOp::CompoundMemberNameLocal { rhs, .. }, 7) => reg_const(rhs),
        _ => unreachable!("load_const on a const-free op/field"),
    };
    value.bits()
}

fn reg_const(operand: &crate::ir::RegOperand) -> Value {
    match operand {
        crate::ir::RegOperand::Const(value) => *value,
        _ => unreachable!("load_const field is not a Const operand"),
    }
}

// ----- Cut 55: try/catch/finally and the control-transfer dispatch -----

/// The control-dispatch helpers' return encoding: a value below
/// `DISPATCH_PROPAGATE` is the step index the machine code jumps to; the
/// sentinels signal a body-completing outcome (`DISPATCH_DONE` carries the
/// result in `dispatch_value`, `DISPATCH_PROPAGATE` re-raises the pending
/// error — the compiled code returns and the runtime surfaces it).
const DISPATCH_PROPAGATE: u64 = u64::MAX;
const DISPATCH_DONE: u64 = u64::MAX - 1;
/// Cut 58: a compiled body's `Yield`/`Await` reached — the suspension
/// payload is in the ctx and the working region depth in `suspend_sp`;
/// `run_jit_body` returns the outcome and the driver resumes later.
const DISPATCH_SUSPEND: u64 = u64::MAX - 2;
/// Stage O: a compiled guard failed and the body bails to the interpreter
/// mid-run. The machine code set `vm.ip` to the step to resume at and
/// `suspend_sp` to the live working-region top; `run_jit_body` rebuilds
/// `vm.stack` from that region and returns `Interp`, so `run_compiled_body`
/// resumes the interpreter at `vm.ip`. A deopt is a resume, not an error:
/// the step is re-executed from scratch, so the guarded fast path must
/// leave the step's operands exactly as the interpreter expects them.
pub const DISPATCH_DEOPT: u64 = u64::MAX - 3;
/// A compiled core body returned to the core interpreter at the core
/// instruction `Vm::activation.ip` with the live operand stack mirrored into
/// the working region and its height in `ctx.suspend_sp` (a deliberate
/// interpreter transfer, not a failed speculation: no deopt is counted and the
/// compiled entry is kept).
pub const DISPATCH_RESUME: u64 = u64::MAX - 4;

/// A thrown value escaping the body becomes the same `JsError` the
/// interpreter's `body_completion_to_value` produces — the attached value
/// round-trips through the caller's `to_throwable`, so an enclosing catch
/// observes the original thrown value.
fn throw_value_error(value: Value) -> JsError {
    crate::flow::uncaught_error(value)
}

/// Interpret a `control_transfer`/`throw_machinery` result for the compiled
/// dispatch: `Continue` returns the step the machinery set `vm.ip` to; a
/// completing return/throw maps to `DISPATCH_DONE`/`DISPATCH_PROPAGATE`;
/// an internal error reports through the context.
fn dispatch_result(
    ctx: &mut JitCallContext,
    vm: &mut Vm,
    result: Result<crate::ir::CtlResult, JsError>,
) -> u64 {
    match result {
        Ok(crate::ir::CtlResult::Continue) => vm.activation.ip as u64,
        Ok(crate::ir::CtlResult::Done(crate::ir::VmOutcome::Completed(
            crate::flow::Completion::Return(value),
        ))) => {
            ctx.dispatch_value = value.bits();
            DISPATCH_DONE
        }
        Ok(crate::ir::CtlResult::Done(crate::ir::VmOutcome::Completed(
            crate::flow::Completion::Throw(value),
        ))) => {
            ctx.pending = true;
            ctx.error = Some(throw_value_error(value));
            DISPATCH_PROPAGATE
        }
        Ok(crate::ir::CtlResult::Done(_)) => {
            unreachable!("control transfer cannot suspend")
        }
        Err(error) => slow_error(ctx, error),
    }
}

extern "C" fn enter_block(ctx: *mut c_void, step: u64) -> u64 {
    let ctx = unsafe { ctx_of(ctx) };
    let agent = unsafe { &mut *ctx.agent };
    let vm = unsafe { &mut *ctx.vm };
    let body = unsafe { &*ctx.body };
    let Some(crate::ir::Step::EnterBlock { decls }) = step_at(ctx, step) else {
        unreachable!("enter_block on a non-EnterBlock step");
    };
    let env = crate::env::new_declarative_environment(Some(vm.activation.lexical_env));
    if let Err(error) =
        crate::eval::block_declaration_instantiation(agent, decls, &env, vm.activation.strict)
    {
        return slow_error(ctx, error);
    }
    // A certified body's closures resolve captures through the static
    // context chain (see the interpreter's `EnterBlock` arm): the block env
    // is scaffolding to them, so it is marked context-transparent.
    if body.scope.is_some()
        && let crate::env::EnvRecord::Declarative(declarative) = &*env
    {
        declarative.mark_context_transparent();
    }
    vm.activation.lexical_env = env;
    vm.env_stack.push(env);
    Value::Undefined.bits()
}

extern "C" fn leave_block(ctx: *mut c_void) -> u64 {
    let ctx = unsafe { ctx_of(ctx) };
    let agent = unsafe { &mut *ctx.agent };
    let vm = unsafe { &mut *ctx.vm };
    let Some(popped) = vm.env_stack.pop() else {
        return slow_error(
            ctx,
            JsError::new(ErrorKind::SyntaxError, "Environment stack underflow".into()),
        );
    };
    // A certified body contains no `using` declarations (those steps bail),
    // and the core lift refuses `for (using ...)` heads, so the popped env's
    // disposable resources are always empty.
    debug_assert!(
        popped.drain_disposable_resources().is_empty(),
        "a JIT body cannot contain using declarations"
    );
    vm.activation.lexical_env = popped.outer().unwrap_or(popped);
    crate::ir::sync_context_env(agent, vm);
    Value::Undefined.bits()
}

extern "C" fn enter_try(ctx: *mut c_void, handler: u64) -> u64 {
    let ctx = unsafe { ctx_of(ctx) };
    let vm = unsafe { &mut *ctx.vm };
    vm.try_stack.push(crate::ir::TryFrame {
        handler: handler as usize,
        saved_env: vm.activation.lexical_env,
        env_depth: vm.env_stack.len(),
        saved_strict: vm.activation.strict,
    });
    Value::Undefined.bits()
}

extern "C" fn exit_try(ctx: *mut c_void, ip: u64, after: u64, handler: u64) -> u64 {
    let ctx = unsafe { ctx_of(ctx) };
    let agent = unsafe { &mut *ctx.agent };
    let vm = unsafe { &mut *ctx.vm };
    let body = unsafe { &*control_body(ctx) };
    vm.activation.ip = ip as usize;
    // The common `try`/`finally` exit: this handler's frame is the only one on
    // the stack, so the transfer leaves exactly it and the finally runs next —
    // `control_transfer` would scan the stack, find the same frame and take the
    // same arm, then route the result back through the dispatch chain.
    let handler = handler as usize;
    if vm.try_stack.len() == 1
        && vm.try_stack[0].handler == handler
        && let Some(finally) = body.handlers.get(handler).and_then(|h| h.finally)
    {
        let frame = vm.try_stack.remove(0);
        vm.enter_finally(
            frame,
            finally,
            &crate::ir::Ctl::Normal {
                after: after as usize,
            },
        );
        return finally as u64;
    }
    let result = vm.control_transfer(
        agent,
        body,
        crate::ir::Ctl::Normal {
            after: after as usize,
        },
    );
    dispatch_result(ctx, vm, result)
}

extern "C" fn return_control(ctx: *mut c_void, ip: u64, value: u64) -> u64 {
    let ctx = unsafe { ctx_of(ctx) };
    let agent = unsafe { &mut *ctx.agent };
    let vm = unsafe { &mut *ctx.vm };
    let body = unsafe { &*control_body(ctx) };
    vm.activation.ip = ip as usize;
    let result = vm.control_transfer(
        agent,
        body,
        crate::ir::Ctl::Return {
            value: Value::from_bits(value),
        },
    );
    dispatch_result(ctx, vm, result)
}

extern "C" fn break_control(ctx: *mut c_void, ip: u64, target: u64) -> u64 {
    let ctx = unsafe { ctx_of(ctx) };
    let agent = unsafe { &mut *ctx.agent };
    let vm = unsafe { &mut *ctx.vm };
    let body = unsafe { &*control_body(ctx) };
    vm.activation.ip = ip as usize;
    let result = vm.control_transfer(
        agent,
        body,
        crate::ir::Ctl::Break {
            target: target as usize,
        },
    );
    dispatch_result(ctx, vm, result)
}

extern "C" fn continue_control(ctx: *mut c_void, ip: u64, target: u64) -> u64 {
    let ctx = unsafe { ctx_of(ctx) };
    let agent = unsafe { &mut *ctx.agent };
    let vm = unsafe { &mut *ctx.vm };
    let body = unsafe { &*control_body(ctx) };
    vm.activation.ip = ip as usize;
    let result = vm.control_transfer(
        agent,
        body,
        crate::ir::Ctl::Continue {
            target: target as usize,
        },
    );
    dispatch_result(ctx, vm, result)
}

extern "C" fn throw_control(ctx: *mut c_void, ip: u64, value: u64) -> u64 {
    let ctx = unsafe { ctx_of(ctx) };
    let agent = unsafe { &mut *ctx.agent };
    let vm = unsafe { &mut *ctx.vm };
    let body = unsafe { &*control_body(ctx) };
    vm.activation.ip = ip as usize;
    let result = vm.throw_machinery(agent, body, Value::from_bits(value));
    dispatch_result(ctx, vm, result)
}

extern "C" fn finally_end(ctx: *mut c_void, ip: u64) -> u64 {
    let ctx = unsafe { ctx_of(ctx) };
    let agent = unsafe { &mut *ctx.agent };
    let vm = unsafe { &mut *ctx.vm };
    let body = unsafe { &*control_body(ctx) };
    vm.activation.ip = ip as usize;
    // Mirrors the interpreter's `FinallyEnd` handler: pop the pending
    // control, restore to its recorded environment, then re-apply it
    // (a pending throw routes through `throw_machinery` so a covering catch
    // in the same body still runs).
    let Some(pending) = vm.pending.pop() else {
        return slow_error(
            ctx,
            JsError::new(
                ErrorKind::SyntaxError,
                "FinallyEnd without a pending control".into(),
            ),
        );
    };
    // The common case: the finally's try was the only frame and it is gone, so
    // re-applying a NORMAL control is the environment restore and the jump —
    // `control_transfer` would scan an empty stack and do exactly that.
    if vm.try_stack.is_empty()
        && let crate::ir::PendingControl::Normal {
            after, env, depth, ..
        } = pending
    {
        vm.restore_env(env, depth);
        vm.activation.ip = after;
        return after as u64;
    }
    match pending {
        crate::ir::PendingControl::Normal {
            after, env, depth, ..
        } => {
            vm.restore_env(env, depth);
            let result = vm.control_transfer(agent, body, crate::ir::Ctl::Normal { after });
            dispatch_result(ctx, vm, result)
        }
        crate::ir::PendingControl::Break {
            target, env, depth, ..
        } => {
            vm.restore_env(env, depth);
            let result = vm.control_transfer(agent, body, crate::ir::Ctl::Break { target });
            dispatch_result(ctx, vm, result)
        }
        crate::ir::PendingControl::Continue {
            target, env, depth, ..
        } => {
            vm.restore_env(env, depth);
            let result = vm.control_transfer(agent, body, crate::ir::Ctl::Continue { target });
            dispatch_result(ctx, vm, result)
        }
        crate::ir::PendingControl::Return {
            value, env, depth, ..
        } => {
            vm.restore_env(env, depth);
            let result = vm.control_transfer(agent, body, crate::ir::Ctl::Return { value });
            dispatch_result(ctx, vm, result)
        }
        crate::ir::PendingControl::Throw {
            value, env, depth, ..
        } => {
            vm.restore_env(env, depth);
            let result = vm.throw_machinery(agent, body, value);
            dispatch_result(ctx, vm, result)
        }
    }
}

extern "C" fn save_completion(ctx: *mut c_void, handler: u64) -> u64 {
    let ctx = unsafe { ctx_of(ctx) };
    let vm = unsafe { &mut *ctx.vm };
    // Mirrors the interpreter's `SaveCompletion`: the stack length plus the
    // record this finally is draining, keyed by the try statement's handler so
    // a nested finally's skipped restore cannot shadow an enclosing one.
    let handler = handler as usize;
    let saved_len = vm.pending.len();
    let saved_top = vm.pending.last().cloned();
    let cold = vm.ensure_cold();
    if let Some(entry) = cold
        .pending_saves
        .iter_mut()
        .find(|(key, _, _)| *key == handler)
    {
        entry.1 = saved_len;
        entry.2 = saved_top;
    } else {
        cold.pending_saves.push((handler, saved_len, saved_top));
    }
    Value::Undefined.bits()
}

extern "C" fn restore_completion(ctx: *mut c_void, handler: u64) -> u64 {
    let ctx = unsafe { ctx_of(ctx) };
    let vm = unsafe { &mut *ctx.vm };
    let handler = handler as usize;
    let removed = vm.cold_mut().and_then(|cold| {
        cold.pending_saves
            .iter()
            .position(|(key, _, _)| *key == handler)
            .map(|position| cold.pending_saves.swap_remove(position))
    });
    if let Some((_, saved_len, saved_top)) = removed {
        if vm.pending.len() > saved_len {
            vm.pending.truncate(saved_len);
        }
        if let Some(record) = saved_top
            && vm.pending.len() < saved_len
        {
            vm.pending.push(record);
        }
    }
    Value::Undefined.bits()
}

extern "C" fn catch_bind(ctx: *mut c_void, step: u64) -> u64 {
    let ctx = unsafe { ctx_of(ctx) };
    let agent = unsafe { &mut *ctx.agent };
    let vm = unsafe { &mut *ctx.vm };
    let body = unsafe { &*ctx.body };
    let Some(crate::ir::Step::CatchBind { param, decls }) = step_at(ctx, step) else {
        unreachable!("catch_bind on a non-CatchBind step");
    };
    // A caught throw discarded the try block's envs: restore to the try
    // entry state (a certified body's envs hold no `using` resources, so
    // there is nothing to dispose) before binding the parameter.
    if let Some((saved_env, depth)) = vm
        .cold_mut()
        .and_then(|cold| cold.pending_catch_disposal.take())
    {
        vm.restore_env(saved_env, depth);
    }
    let thrown = vm.thrown.take().unwrap_or(Value::Undefined);
    // The value left the traced `thrown` slot; catch-env creation, parameter
    // binding, and declaration instantiation all allocate before it is stored.
    let mut thrown_roots = crux::heap::RootScope::new();
    thrown_roots.root_value(thrown);
    let old_env = vm.activation.lexical_env;
    let env = crate::env::new_declarative_environment(Some(old_env));
    // A certified body's closures resolve captures through the static
    // context chain (see the interpreter's `CatchBind` arm): its catch envs
    // are scaffolding to them, so all three are marked context-transparent.
    if body.scope.is_some()
        && let crate::env::EnvRecord::Declarative(declarative) = &*env
    {
        declarative.mark_context_transparent();
    }
    let body_env = match param {
        Some(param) => {
            let param_env = crate::env::new_declarative_environment(Some(env));
            // Annex B.3.5: a direct eval's var-vs-lexical walk skips the
            // catch parameter's environment.
            param_env.mark_catch_param_env();
            if body.scope.is_some()
                && let crate::env::EnvRecord::Declarative(declarative) = &*param_env
            {
                declarative.mark_context_transparent();
            }
            vm.env_stack.push(env);
            let mut names = Vec::new();
            crate::script::bound_names(param, &mut names);
            for name in &names {
                if let Err(error) = param_env.create_mutable_binding(name, false) {
                    return slow_error(ctx, error);
                }
            }
            // The parameter environment is the running environment while
            // the default initializers run, so a closure captures the
            // parameter (spec 15.1.7 step 7).
            if let Ok(mut context) = agent.running_context_mut() {
                context.lexical_environment = param_env;
            }
            if let Err(error) = crate::binding::binding_initialization(
                agent,
                param,
                thrown,
                Some(&param_env),
                vm.activation.strict,
            ) {
                return slow_error(ctx, error);
            }
            vm.env_stack.push(param_env);
            crate::env::new_declarative_environment(Some(param_env))
        }
        None => env,
    };
    if body.scope.is_some()
        && let crate::env::EnvRecord::Declarative(declarative) = &*body_env
    {
        declarative.mark_context_transparent();
    }
    if let Err(error) =
        crate::eval::block_declaration_instantiation(agent, decls, &body_env, vm.activation.strict)
    {
        return slow_error(ctx, error);
    }
    vm.activation.lexical_env = body_env;
    vm.env_stack.push(body_env);
    // A certified body's catch parameter is a flat frame slot (the scope
    // scan allocates it): write the thrown value so the slot reads in the
    // catch body see it. A parameter the scan left UNBOUND (it shadows a live
    // same-name binding) is skipped: the slot belongs to the shadowed binding.
    if let Some(scope) = &body.scope
        && let Some(param) = param
        && let syntax::ast::BindingPattern::Ident(name) = param
        && !scope.shadowed_catch_params.contains(name)
        && let Some(slot) = scope.slots.get(name)
    {
        *vm.frame_get_mut(*slot) = thrown;
    }
    // C6-5: a captured catch parameter gets a fresh per-evaluation
    // environment holding the thrown value (mirrors the interpreter's
    // CatchBind arm).
    if let Some(scope) = &body.scope
        && let Some(param) = param
        && let syntax::ast::BindingPattern::Ident(name) = param
        && scope.captured_catch_params.contains(name)
    {
        let env_name = crux::lookup(*name);
        // See the interpreter's CatchBind arm: the outer is the pre-catch
        // environment so nested per-iteration depth walks chain directly.
        let env = crate::env::new_initialized_environment(
            Some(old_env),
            std::slice::from_ref(&env_name),
            std::slice::from_ref(&thrown),
        );
        if let crate::env::EnvRecord::Declarative(declarative) = &*env {
            declarative.mark_context_transparent();
        }
        vm.activation.lexical_env = env;
        vm.env_stack.push(env);
    }
    Value::Undefined.bits()
}

extern "C" fn dispatch_error(ctx: *mut c_void, ip: u64) -> u64 {
    let ctx = unsafe { ctx_of(ctx) };
    let agent = unsafe { &mut *ctx.agent };
    let vm = unsafe { &mut *ctx.vm };
    let body = unsafe { &*control_body(ctx) };

    // Consume the pending error (a covered error dispatches to the catch /
    // finally; an uncovered one re-sets the pending error and signals the
    // propagate sentinel so the machine code returns and the runtime
    // surfaces it). Mirrors `run_inner_impl`'s Err arm for a covered error.
    // Cut 59: a step error while a destructuring pattern is in progress
    // closes the not-done iterators first (regardless of coverage — the
    // pattern's iterator is broken mid-pattern; a `next()` error skips via
    // the flag), and a throwing `return` replaces the error (spec 7.4.11).
    if !vm.destructure_stack.is_empty()
        && !vm.destructure_stepping
        && let Err(error) = vm.close_destructures_throw(agent)
    {
        ctx.error = Some(error);
    }
    let error = ctx.error.take().expect("a pending JIT error is present");
    ctx.pending = false;
    let value = match crate::builtins::error::to_throwable(agent, &error) {
        Ok(value) => value,
        Err(_) => crate::ir::error_message_value(&error),
    };
    vm.activation.ip = ip as usize;
    let result = vm.throw_machinery(agent, body, value);
    dispatch_result(ctx, vm, result)
}

// ----- Cut 56: switch -----

extern "C" fn switch_disc(ctx: *mut c_void, value: u64) -> u64 {
    let ctx = unsafe { ctx_of(ctx) };
    let vm = unsafe { &mut *ctx.vm };
    vm.activation.switch_disc = Value::from_bits(value);
    vm.activation.switch_disc_set = true;
    Value::Undefined.bits()
}

extern "C" fn switch_test(ctx: *mut c_void, case: u64, test: u64) -> u64 {
    let ctx = unsafe { ctx_of(ctx) };
    let vm = unsafe { &mut *ctx.vm };
    let test = Value::from_bits(test);
    if !vm.activation.switch_disc_set {
        return slow_error(
            ctx,
            JsError::new(
                ErrorKind::SyntaxError,
                "SwitchTest without a discriminant".into(),
            ),
        );
    };
    if crux::ops::is_strictly_equal(&vm.activation.switch_disc, &test) {
        vm.activation.ip = case as usize;
        1
    } else {
        0
    }
}

// ----- Cut 57: for-in / for-of + per-iteration envs -----

extern "C" fn for_in_begin(ctx: *mut c_void, step: u64, value: u64) -> u64 {
    let ctx = unsafe { ctx_of(ctx) };
    let agent = unsafe { &mut *ctx.agent };
    let vm = unsafe { &mut *ctx.vm };
    let Some(crate::ir::Step::ForInBegin { top, end }) = step_at(ctx, step) else {
        unreachable!("for_in_begin on a non-ForInBegin step");
    };
    // The fixup-patched span drives `close_for_in_upto` on a transfer that
    // leaves the loop (the compiled `Break`/`Continue`/`Return` route through
    // the interpreter's control helpers, which run it).
    let rhs = Value::from_bits(value);
    match vm.for_in_begin(agent, *top, *end, rhs) {
        Ok(()) => Value::Undefined.bits(),
        Err(error) => slow_error(ctx, error),
    }
}

extern "C" fn for_in_next(ctx: *mut c_void, stack: u64) -> u64 {
    let ctx = unsafe { ctx_of(ctx) };
    let vm = unsafe { &mut *ctx.vm };
    let Some(state) = vm.for_in_stack.last_mut() else {
        return slow_error(
            ctx,
            JsError::new(ErrorKind::SyntaxError, "ForInNext without a for-in".into()),
        );
    };
    if state.fast && state.base.generation.get() == state.base_generation {
        // The base is an ordinary/array object and has not structurally
        // changed since the keys were enumerated (any delete/define/attr flip
        // bumps the generation), so every remaining level-0 key is still an
        // own enumerable property — yield it without the per-key check.
        if state.index < state.keys.len() {
            let key = state.keys[state.index].1;
            state.index += 1;
            // SAFETY: the machine code passes its live working-stack
            // pointer with room for one slot.
            unsafe { *(stack as *mut u64) = key.bits() };
            return 1;
        }
        vm.for_in_stack.pop();
        return 0;
    }
    while state.index < state.keys.len() {
        let (_, key) = state.keys[state.index];
        state.index += 1;
        // A key deleted during enumeration is skipped (spec
        // EnumerateObjectProperties step 5.a.v).
        match crate::eval::for_in_key_still_visited(&state.base, &key) {
            Ok(true) => {
                // SAFETY: the machine code passes its live working-stack
                // pointer with room for one slot.
                unsafe { *(stack as *mut u64) = key.bits() };
                return 1;
            }
            Ok(false) => {}
            Err(error) => return slow_error(ctx, error),
        }
    }
    vm.for_in_stack.pop();
    0
}

extern "C" fn for_of_begin(ctx: *mut c_void, step: u64, value: u64) -> u64 {
    let ctx = unsafe { ctx_of(ctx) };
    let agent = unsafe { &mut *ctx.agent };
    let vm = unsafe { &mut *ctx.vm };
    let Some(crate::ir::Step::ForOfBegin { top, end, cursor }) = step_at(ctx, step) else {
        unreachable!("for_of_begin on a non-ForOfBegin step");
    };
    let rhs = Value::from_bits(value);
    // The compiled fast cursor (G17): seed `(array_slot, index_slot)` with the
    // dense-Array Value (or `undefined` for every other receiver, so the
    // compiled advance takes the helper path) and index 0. A missing cursor
    // leaves the slots untouched.
    let cursor = (cursor.0 != usize::MAX).then_some((cursor.0, cursor.1));
    match vm.for_of_begin(agent, *top, *end, cursor, rhs) {
        Ok(()) => Value::Undefined.bits(),
        Err(error) => slow_error(ctx, error),
    }
}

/// The shared element write of the for-of protocol helpers: advance the
/// innermost entry and either write the element at `stack[0]` (returning 1)
/// or pop the entry and return 0 on exhaustion. A generic `next()` error
/// propagates via `slow_error` with `for_of_stepping` left set (the error
/// path then skips the iterator close).
fn for_of_fetch(ctx: &mut JitCallContext, stack: u64) -> u64 {
    let agent = unsafe { &mut *ctx.agent };
    let vm = unsafe { &mut *ctx.vm };
    match vm.for_of_advance(agent) {
        Ok(crate::ir::ForOfAdvance::Element(value)) => {
            // SAFETY: the machine code passes its live working-stack pointer
            // with room for one slot.
            unsafe { *(stack as *mut u64) = value.bits() };
            1
        }
        Ok(crate::ir::ForOfAdvance::Done) => 0,
        Err(error) => slow_error(ctx, error),
    }
}

extern "C" fn for_of_next(ctx: *mut c_void, stack: u64) -> u64 {
    let ctx = unsafe { ctx_of(ctx) };
    for_of_fetch(ctx, stack)
}

extern "C" fn for_of_next_bind_local(ctx: *mut c_void, slot: u64) -> u64 {
    let ctx = unsafe { ctx_of(ctx) };
    let agent = unsafe { &mut *ctx.agent };
    let vm = unsafe { &mut *ctx.vm };
    match vm.for_of_advance(agent) {
        Ok(crate::ir::ForOfAdvance::Element(value)) => {
            *vm.frame_get_mut(slot as usize) = value;
            1
        }
        Ok(crate::ir::ForOfAdvance::Done) => 0,
        Err(error) => slow_error(ctx, error),
    }
}

/// The compiled fast-array cursor's fallback advance (G17): the inline
/// `ForOfNextBindLocal` advances its own frame-slot cursor without touching the
/// Vm entry, so the first step that cannot be served inline (a hole, the end, a
/// receiver that stopped being dense) must hand the entry the index the inline
/// path reached before running the shared `for_of_advance`. Only a `Fast`
/// entry carries an index; a `Generic` one ignores it.
extern "C" fn for_of_fast_next(ctx: *mut c_void, slot: u64, index: u64) -> u64 {
    let ctx = unsafe { ctx_of(ctx) };
    let agent = unsafe { &mut *ctx.agent };
    let vm = unsafe { &mut *ctx.vm };
    if let Some(crate::ir::ForOfEntry::Fast {
        index: entry_index, ..
    }) = vm.for_of_stack.last_mut()
    {
        *entry_index = index as usize;
    }
    match vm.for_of_advance(agent) {
        Ok(crate::ir::ForOfAdvance::Element(value)) => {
            *vm.frame_get_mut(slot as usize) = value;
            1
        }
        Ok(crate::ir::ForOfAdvance::Done) => 0,
        Err(error) => slow_error(ctx, error),
    }
}

extern "C" fn for_of_close(ctx: *mut c_void) -> u64 {
    let ctx = unsafe { ctx_of(ctx) };
    let agent = unsafe { &mut *ctx.agent };
    let vm = unsafe { &mut *ctx.vm };
    vm.for_of_boundaries.pop();
    if let Some(crate::ir::ForOfEntry::Generic(iterator)) = vm.for_of_stack.pop()
        && let Err(error) = crate::expr::iterator_close(agent, &iterator)
    {
        return slow_error(ctx, error);
    }
    Value::Undefined.bits()
}

extern "C" fn for_of_close_all(ctx: *mut c_void) -> u64 {
    let ctx = unsafe { ctx_of(ctx) };
    let agent = unsafe { &mut *ctx.agent };
    let vm = unsafe { &mut *ctx.vm };
    // A generic `next()` error escapes with the iterator open (spec 14.7.6.2
    // uses `?` on the next call): mirror the interpreter's Err-arm skip
    // (`!covered && !for_of_stepping` — the flag stays set on the error
    // path of `for_of_advance`).
    if !vm.for_of_stepping {
        vm.close_for_of_throw(agent);
    }
    Value::Undefined.bits()
}

// ----- Cut 58: suspension -----

/// `Step::Yield` (Cut 58): record the suspension (the value plus the
/// delegate flag), the machine code's working-stack pointer (the depth of
/// the region the resume must restore), and the continuation step, then
/// signal `DISPATCH_SUSPEND`. The helper never errors — the yield just
/// suspends.
extern "C" fn yield_suspend(ctx: *mut c_void, sp: u64, value: u64, delegate: u64, ip: u64) -> u64 {
    let ctx = unsafe { ctx_of(ctx) };
    let vm = unsafe { &mut *ctx.vm };
    ctx.suspension = Some(crate::ir::Suspension::Yield {
        value: Value::from_bits(value),
        delegate: delegate != 0,
    });
    ctx.suspend_sp = sp;
    vm.activation.ip = ip as usize;
    DISPATCH_SUSPEND
}

/// `Step::Await` (Cut 58): like `yield_suspend`, with an `Await`
/// suspension (no delegate flag).
extern "C" fn await_suspend(ctx: *mut c_void, sp: u64, value: u64, ip: u64) -> u64 {
    let ctx = unsafe { ctx_of(ctx) };
    let vm = unsafe { &mut *ctx.vm };
    ctx.suspension = Some(crate::ir::Suspension::Await(Value::from_bits(value)));
    ctx.suspend_sp = sp;
    vm.activation.ip = ip as usize;
    DISPATCH_SUSPEND
}

// ----- Cut 59: destructuring -----

/// `Step::DestructureBegin` (Cut 59): GetIterator on the value and push the
/// record (not-done) on the destructure stack (spec 13.15.5.2 step 3).
extern "C" fn destructure_begin(ctx: *mut c_void, value: u64) -> u64 {
    let ctx = unsafe { ctx_of(ctx) };
    let agent = unsafe { &mut *ctx.agent };
    let vm = unsafe { &mut *ctx.vm };
    let value = Value::from_bits(value);
    match crate::expr::get_iterator(agent, &value) {
        Ok(iterator) => {
            vm.destructure_stack.push(iterator);
            vm.ensure_cold().destructure_done.push(false);
            Value::Undefined.bits()
        }
        Err(error) => slow_error(ctx, error),
    }
}

/// `Step::DestructureNext` (Cut 59): step the innermost destructure iterator,
/// returning the element bits. An exhausted iterator returns `undefined` and
/// marks itself done — a default initializer must run (and may suspend) even
/// after exhaustion (spec 13.15.5.2 step 5.d). A `next()` error propagates
/// with `destructure_stepping` left set (the error path then skips the
/// close).
extern "C" fn destructure_next(ctx: *mut c_void) -> u64 {
    let ctx = unsafe { ctx_of(ctx) };
    let agent = unsafe { &mut *ctx.agent };
    let vm = unsafe { &mut *ctx.vm };
    let Some(index) = vm.destructure_stack.len().checked_sub(1) else {
        return slow_error(
            ctx,
            JsError::new(
                ErrorKind::SyntaxError,
                "DestructureNext without a destructure".into(),
            ),
        );
    };
    // An exhausted iterator is not stepped again (spec 13.15.5.5 step 1);
    // the element still receives *undefined* so its default can run.
    if vm
        .cold()
        .and_then(|cold| cold.destructure_done.get(index))
        .copied()
        .unwrap_or(false)
    {
        return Value::Undefined.bits();
    }
    let iterator = vm.destructure_stack[index].clone();
    vm.destructure_stepping = true;
    match crate::expr::iterator_step(agent, &iterator) {
        Ok(Some(value)) => {
            vm.destructure_stepping = false;
            value.bits()
        }
        Ok(None) => {
            vm.destructure_stepping = false;
            vm.ensure_cold().destructure_done[index] = true;
            Value::Undefined.bits()
        }
        Err(error) => slow_error(ctx, error),
    }
}

/// `Step::DestructureRest` (Cut 59): collect the remaining values of the
/// innermost destructure iterator into a fresh array, pop the iterator (no
/// close), and return the array bits (spec 13.15.5.2 step 6). A `next()`
/// error during the collection leaves the iterator open (the flag stays set
/// on the error path).
extern "C" fn destructure_rest(ctx: *mut c_void) -> u64 {
    let ctx = unsafe { ctx_of(ctx) };
    let agent = unsafe { &mut *ctx.agent };
    let vm = unsafe { &mut *ctx.vm };
    let Some(index) = vm.destructure_stack.len().checked_sub(1) else {
        return slow_error(
            ctx,
            JsError::new(
                ErrorKind::SyntaxError,
                "DestructureRest without a destructure".into(),
            ),
        );
    };
    let iterator = vm.destructure_stack[index].clone();
    let mut collected = Vec::new();
    // An exhausted iterator collects nothing without stepping again (spec
    // 13.15.5.5 RestElement step 1).
    if !vm
        .cold()
        .and_then(|cold| cold.destructure_done.get(index))
        .copied()
        .unwrap_or(false)
    {
        vm.destructure_stepping = true;
        loop {
            match crate::expr::iterator_step(agent, &iterator) {
                Ok(Some(value)) => collected.push(value),
                Ok(None) => break,
                Err(error) => return slow_error(ctx, error),
            }
        }
    }
    vm.destructure_stepping = false;
    vm.destructure_stack.pop();
    if let Some(cold) = vm.cold_mut() {
        cold.destructure_done.pop();
    }
    match crate::builtins::array::array_from_values(agent, &collected) {
        Ok(value) => value.bits(),
        Err(error) => slow_error(ctx, error),
    }
}

/// `Step::DestructureObjCoercible` (Cut 59): RequireObjectCoercible of an
/// object pattern's value, pushing it on the object stack with a fresh
/// exclusion frame (spec 13.15.5.6 step 2).
extern "C" fn destructure_obj_coercible(ctx: *mut c_void, value: u64) -> u64 {
    let ctx = unsafe { ctx_of(ctx) };
    let vm = unsafe { &mut *ctx.vm };
    let value = Value::from_bits(value);
    if matches!(value.kind(), ValueKind::Undefined | ValueKind::Null) {
        return slow_error(
            ctx,
            JsError::new(
                ErrorKind::TypeError,
                "Cannot destructure null or undefined".into(),
            ),
        );
    }
    let cold = vm.ensure_cold();
    cold.destructure_obj_stack.push(value);
    cold.destructure_excluded.push(Vec::new());
    Value::Undefined.bits()
}

/// `Step::DestructureObjKey` (Cut 59): the object pattern's constant property
/// key (read from the step payload); returns the property value bits.
extern "C" fn destructure_obj_key(ctx: *mut c_void, step: u64) -> u64 {
    let ctx = unsafe { ctx_of(ctx) };
    let agent = unsafe { &mut *ctx.agent };
    let vm = unsafe { &mut *ctx.vm };
    let Some(crate::ir::Step::DestructureObjKey { key }) = step_at(ctx, step) else {
        return slow_error(
            ctx,
            JsError::new(
                ErrorKind::SyntaxError,
                "DestructureObjKey without a key".into(),
            ),
        );
    };
    let Some(object) = vm
        .cold()
        .and_then(|cold| cold.destructure_obj_stack.last())
        .cloned()
    else {
        return slow_error(
            ctx,
            JsError::new(
                ErrorKind::SyntaxError,
                "DestructureObjKey without an object".into(),
            ),
        );
    };
    match crate::context::get_property_key(agent, &object, key, object) {
        Ok(value) => value.bits(),
        Err(error) => slow_error(ctx, error),
    }
}

/// `Step::DestructureObjKeyComputed` (Cut 59): convert the popped key, record
/// it in the exclusion set, and return the property value bits.
extern "C" fn destructure_obj_key_computed(ctx: *mut c_void, key: u64) -> u64 {
    let ctx = unsafe { ctx_of(ctx) };
    let agent = unsafe { &mut *ctx.agent };
    let vm = unsafe { &mut *ctx.vm };
    let key = Value::from_bits(key);
    let Some(object) = vm
        .cold()
        .and_then(|cold| cold.destructure_obj_stack.last())
        .cloned()
    else {
        return slow_error(
            ctx,
            JsError::new(
                ErrorKind::SyntaxError,
                "DestructureObjKeyComputed without an object".into(),
            ),
        );
    };
    match crate::context::to_property_key(agent, &key) {
        Ok(key) => {
            if let Some(frame) = vm
                .cold_mut()
                .and_then(|cold| cold.destructure_excluded.last_mut())
            {
                frame.push(key.clone());
            }
            match crate::context::get_property_key(agent, &object, &key, object) {
                Ok(value) => value.bits(),
                Err(error) => slow_error(ctx, error),
            }
        }
        Err(error) => slow_error(ctx, error),
    }
}

/// `Step::DestructureObjKeyStore` (Cut 59): push the converted computed key
/// for the later `DestructureObjKeyGet` (the pattern's key evaluates before
/// the assignment target's reference; the property read runs after it — spec
/// 13.15.5.6).
extern "C" fn destructure_obj_key_store(ctx: *mut c_void, key: u64) -> u64 {
    let ctx = unsafe { ctx_of(ctx) };
    let vm = unsafe { &mut *ctx.vm };
    vm.ensure_cold()
        .destructure_assign_keys
        .push(Value::from_bits(key));
    Value::Undefined.bits()
}

/// `Step::DestructureObjKeyGet` (Cut 59): pop the stored computed key, convert
/// it, record it in the exclusion set, and return the property value bits.
extern "C" fn destructure_obj_key_get(ctx: *mut c_void) -> u64 {
    let ctx = unsafe { ctx_of(ctx) };
    let agent = unsafe { &mut *ctx.agent };
    let vm = unsafe { &mut *ctx.vm };
    let Some(key) = vm
        .cold_mut()
        .and_then(|cold| cold.destructure_assign_keys.pop())
    else {
        return slow_error(
            ctx,
            JsError::new(
                ErrorKind::SyntaxError,
                "DestructureObjKeyGet without a stored key".into(),
            ),
        );
    };
    let Some(object) = vm
        .cold()
        .and_then(|cold| cold.destructure_obj_stack.last())
        .cloned()
    else {
        return slow_error(
            ctx,
            JsError::new(
                ErrorKind::SyntaxError,
                "DestructureObjKeyGet without an object".into(),
            ),
        );
    };
    match crate::context::to_property_key(agent, &key) {
        Ok(key) => {
            if let Some(frame) = vm
                .cold_mut()
                .and_then(|cold| cold.destructure_excluded.last_mut())
            {
                frame.push(key.clone());
            }
            match crate::context::get_property_key(agent, &object, &key, object) {
                Ok(value) => value.bits(),
                Err(error) => slow_error(ctx, error),
            }
        }
        Err(error) => slow_error(ctx, error),
    }
}

/// `Step::DestructureObjRest` (Cut 59): CopyDataProperties into a fresh rest
/// object, excluding the pattern's static keys (read from the step payload)
/// plus the runtime-computed ones (the exclusion stack), and return the rest
/// object bits (spec 13.15.5.6 step 12).
extern "C" fn destructure_obj_rest(ctx: *mut c_void, step: u64) -> u64 {
    let ctx = unsafe { ctx_of(ctx) };
    let agent = unsafe { &mut *ctx.agent };
    let vm = unsafe { &mut *ctx.vm };
    let Some(crate::ir::Step::DestructureObjRest { excluded }) = step_at(ctx, step) else {
        return slow_error(
            ctx,
            JsError::new(
                ErrorKind::SyntaxError,
                "DestructureObjRest without an exclusion set".into(),
            ),
        );
    };
    let Some(object) = vm
        .cold()
        .and_then(|cold| cold.destructure_obj_stack.last())
        .cloned()
    else {
        return slow_error(
            ctx,
            JsError::new(
                ErrorKind::SyntaxError,
                "DestructureObjRest without an object".into(),
            ),
        );
    };
    let mut all = excluded.clone();
    if let Some(frame) = vm.cold().and_then(|cold| cold.destructure_excluded.last()) {
        all.extend(frame.iter().cloned());
    }
    match crate::binding::rest_object(agent) {
        Ok(rest) => {
            match crate::binding::copy_data_properties_excluding(agent, &rest, &object, &all) {
                Ok(()) => Value::Object(rest).bits(),
                Err(error) => slow_error(ctx, error),
            }
        }
        Err(error) => slow_error(ctx, error),
    }
}

/// `Step::DestructureClose` (Cut 59): pop the innermost destructure iterator
/// and close it when it was not exhausted. Pops BEFORE closing, so a throwing
/// `return` reaches the error path with an empty destructure stack and is not
/// closed a second time (spec 13.15.5.2 step 5 + 7.4.11).
extern "C" fn destructure_close(ctx: *mut c_void) -> u64 {
    let ctx = unsafe { ctx_of(ctx) };
    let agent = unsafe { &mut *ctx.agent };
    let vm = unsafe { &mut *ctx.vm };
    let Some(index) = vm.destructure_stack.len().checked_sub(1) else {
        return Value::Undefined.bits();
    };
    let done = vm
        .cold()
        .and_then(|cold| cold.destructure_done.get(index))
        .copied()
        .unwrap_or(false);
    let iterator = vm.destructure_stack.pop().unwrap();
    if let Some(cold) = vm.cold_mut() {
        cold.destructure_done.pop();
    }
    if !done && let Err(error) = crate::expr::iterator_close(agent, &iterator) {
        return slow_error(ctx, error);
    }
    Value::Undefined.bits()
}

/// `Step::DestructureObjEnd` (Cut 59): pop the object pattern's base and its
/// exclusion frame.
extern "C" fn destructure_obj_end(ctx: *mut c_void) -> u64 {
    let ctx = unsafe { ctx_of(ctx) };
    let vm = unsafe { &mut *ctx.vm };
    if let Some(cold) = vm.cold_mut() {
        cold.destructure_obj_stack.pop();
        cold.destructure_excluded.pop();
    }
    Value::Undefined.bits()
}

/// Cut 59: a compiled body's engine-error escape with a live destructure —
/// close all active not-done destructure iterators (mirroring `run_inner`'s
/// uncovered-error close, skipping when `destructure_stepping` — a `next()`
/// error) and clear the object-pattern stacks. A throwing `return` replaces
/// the pending error (spec 7.4.11). The caller is the machine code's error
/// block (the pending byte is already set — a raw call).
extern "C" fn destructure_close_all(ctx: *mut c_void) -> u64 {
    let ctx = unsafe { ctx_of(ctx) };
    let agent = unsafe { &mut *ctx.agent };
    let vm = unsafe { &mut *ctx.vm };
    if !vm.destructure_stack.is_empty()
        && !vm.destructure_stepping
        && let Err(error) = vm.close_destructures_throw(agent)
    {
        ctx.error = Some(error);
    }
    Value::Undefined.bits()
}

// ----- Cut 60: arguments objects -----

/// `Step::CreateArguments` (Cut 60): build the body's `arguments` object
/// from the call's arguments and store it into the frame slot. The sloppy
/// mapped form aliases the formal parameters through the capture context
/// (`vm.lexical_env` — the certified layout moved every param there) and
/// reads the running context's `function` for `callee`; the strict unmapped
/// form reads only the argument slice. Emitted once at body entry.
extern "C" fn create_arguments(ctx: *mut c_void, step: u64) -> u64 {
    let ctx = unsafe { ctx_of(ctx) };
    let agent = unsafe { &mut *ctx.agent };
    let vm = unsafe { &mut *ctx.vm };
    let Some(crate::ir::Step::CreateArguments { slot, mapped }) = step_at(ctx, step) else {
        return slow_error(
            ctx,
            JsError::new(
                ErrorKind::SyntaxError,
                "CreateArguments without a slot".into(),
            ),
        );
    };
    let args = vm.current_call_args();
    let value = match mapped {
        Some(formals) => {
            let func = match agent.running_context() {
                Ok(context) => context.function.unwrap_or(Value::Undefined),
                Err(error) => return slow_error(ctx, error),
            };
            let formals: Vec<crux::JsString> = formals.iter().map(|id| crux::lookup(*id)).collect();
            match crate::function::create_mapped_arguments_object(
                agent,
                func,
                args,
                &formals,
                vm.activation.lexical_env,
            ) {
                Ok(value) => value,
                Err(error) => return slow_error(ctx, error),
            }
        }
        None => match crate::function::create_unmapped_arguments_object(agent, args) {
            Ok(value) => value,
            Err(error) => return slow_error(ctx, error),
        },
    };
    *vm.frame_get_mut(*slot) = value;
    Value::Undefined.bits()
}

/// `Step::TypeofTop` (Cut 60): compute the `typeof` string of the popped
/// value (spec 13.5.3.2 — a value operand; the unresolvable-reference form
/// is `TypeofIdent`, which `typeof_ident` serves). Never errors.
extern "C" fn typeof_top(ctx: *mut c_void, value: u64) -> u64 {
    let ctx = unsafe { ctx_of(ctx) };
    let agent = unsafe { &*ctx.agent };
    typeof_bits(agent, &Value::from_bits(value))
}

/// `Step::CallIntrinsic` for `%String.prototype.charCodeAt%`: `this` is a String
/// primitive (the compiled guard ensures it) and `arg` is a Number. `charCodeAt`
/// needs no allocation, so this never triggers the collector (a rope's flatten
/// is a plain Rust allocation).
extern "C" fn char_code_at(ctx: *mut c_void, this: u64, arg: u64) -> u64 {
    let _ = ctx;
    let Some(string) = Value::from_bits(this).as_string() else {
        return Value::Number(f64::NAN).bits();
    };
    let position = crux::convert::to_integer_or_infinity(
        Value::from_bits(arg).as_number().unwrap_or(f64::NAN),
    );
    let size = string.len() as f64;
    if position < 0.0 || position >= size {
        return Value::Number(f64::NAN).bits();
    }
    Value::Number(string.code_unit(position as usize).unwrap_or(0) as f64).bits()
}

/// `Step::CallIntrinsic` for `%String.prototype.split%`: the receiver (a String
/// primitive per the compiled guard) and the String separator. Returns the
/// result array, or the hole sentinel when the runtime fast path declines (the
/// compiled site then takes the general call, which is the spec's own path).
extern "C" fn string_split(ctx: *mut c_void, this: u64, separator: u64) -> u64 {
    let ctx = unsafe { ctx_of(ctx) };
    let agent = unsafe { &mut *ctx.agent };
    match crate::builtins::string::split_intrinsic(
        agent,
        &Value::from_bits(this),
        &Value::from_bits(separator),
    ) {
        Ok(Some(value)) => value.bits(),
        Ok(None) => Value::hole().bits(),
        Err(error) => slow_error(ctx, error),
    }
}

/// `Step::CallIntrinsic` for `%Array.prototype.indexOf%`: `this` is the raw
/// receiver, `search` the search element, `from` the `fromIndex` (or
/// `undefined`). Returns the index as a Number, or `undefined` (never a valid
/// index) to signal that the compiled site must take the general call — a hole
/// or sparse/non-Array receiver, or a `from` that would need `ToNumber`.
extern "C" fn array_index_of(ctx: *mut c_void, this: u64, search: u64, from: u64) -> u64 {
    let _ = ctx;
    let n = match Value::from_bits(from).kind() {
        ValueKind::Number(x) => crux::convert::to_integer_or_infinity(x),
        ValueKind::Undefined => 0.0,
        _ => return Value::Undefined.bits(),
    };
    match crate::builtins::array::index_of_dense(
        &Value::from_bits(this),
        &Value::from_bits(search),
        n,
    ) {
        Some(index) => Value::Number(index).bits(),
        None => Value::Undefined.bits(),
    }
}

/// `Step::CallIntrinsic` for `%String.prototype.indexOf%`: the String receiver,
/// the String search, and `from` (a Number or `undefined`). Returns the index as
/// a Number, or `undefined` (never a valid index) to fall back — a non-String
/// receiver/search or a non-Number `from`.
extern "C" fn string_index_of(ctx: *mut c_void, this: u64, search: u64, from: u64) -> u64 {
    let _ = ctx;
    match crate::builtins::string::index_of_fast(
        &Value::from_bits(this),
        &Value::from_bits(search),
        &Value::from_bits(from),
    ) {
        Some(index) => Value::Number(index).bits(),
        None => Value::Undefined.bits(),
    }
}

/// `Step::CallIntrinsic` for `%String.prototype.slice%`: the String receiver and
/// the start/end bounds (Numbers or `undefined`). Returns the sliced String, or
/// `undefined` (never a valid slice result) to fall back.
extern "C" fn string_slice(ctx: *mut c_void, this: u64, start: u64, end: u64) -> u64 {
    let _ = ctx;
    match crate::builtins::string::slice_fast(
        &Value::from_bits(this),
        &Value::from_bits(start),
        &Value::from_bits(end),
    ) {
        Some(value) => value.bits(),
        None => Value::Undefined.bits(),
    }
}

/// `Step::CallIntrinsic` for `%Map.prototype.get%`: the receiver and the key;
/// returns the value (or `undefined` for a missing key), or the hole sentinel
/// (`Value::hole`, never a valid map value) when the receiver is not a Map — the
/// compiled site then takes the general call, which throws the exact TypeError.
extern "C" fn map_get(ctx: *mut c_void, this: u64, key: u64) -> u64 {
    let ctx = unsafe { ctx_of(ctx) };
    let agent = unsafe { &mut *ctx.agent };
    match crate::builtins::keyed::map_get_fast(
        agent,
        &Value::from_bits(this),
        &Value::from_bits(key),
    ) {
        Some(value) => value.bits(),
        None => Value::hole().bits(),
    }
}

/// `Step::CallIntrinsic` for `%Set.prototype.has%`: the receiver and the value;
/// returns a Boolean, or the hole sentinel when the receiver is not a Set (the
/// compiled site takes the general call, which throws).
extern "C" fn set_has(ctx: *mut c_void, this: u64, value: u64) -> u64 {
    let ctx = unsafe { ctx_of(ctx) };
    let agent = unsafe { &mut *ctx.agent };
    match crate::builtins::keyed::set_has_fast(
        agent,
        &Value::from_bits(this),
        &Value::from_bits(value),
    ) {
        Some(has) => Value::Boolean(has).bits(),
        None => Value::hole().bits(),
    }
}

/// `Step::CallIntrinsic` for `%Map.prototype.has%`: the receiver and the key;
/// returns a Boolean, or the hole sentinel when the receiver is not a Map.
extern "C" fn map_has(ctx: *mut c_void, this: u64, key: u64) -> u64 {
    let ctx = unsafe { ctx_of(ctx) };
    let agent = unsafe { &mut *ctx.agent };
    match crate::builtins::keyed::map_has_fast(
        agent,
        &Value::from_bits(this),
        &Value::from_bits(key),
    ) {
        Some(has) => Value::Boolean(has).bits(),
        None => Value::hole().bits(),
    }
}

/// `Step::CallIntrinsic` for `%Set.prototype.add%`: the receiver and the value;
/// returns the receiver, or the hole sentinel when the receiver is not a Set
/// (the compiled site takes the general call, which throws).
extern "C" fn set_add(ctx: *mut c_void, this: u64, value: u64) -> u64 {
    let ctx = unsafe { ctx_of(ctx) };
    let agent = unsafe { &mut *ctx.agent };
    match crate::builtins::keyed::set_add_fast(
        agent,
        &Value::from_bits(this),
        &Value::from_bits(value),
    ) {
        Some(set) => set.bits(),
        None => Value::hole().bits(),
    }
}

/// `Step::CallIntrinsic` for `%Map.prototype.set%`: the receiver, key and value;
/// returns the receiver, or the hole sentinel when the receiver is not a Map
/// (the compiled site takes the general call, which throws).
extern "C" fn map_set(ctx: *mut c_void, this: u64, key: u64, value: u64) -> u64 {
    let ctx = unsafe { ctx_of(ctx) };
    let agent = unsafe { &mut *ctx.agent };
    match crate::builtins::keyed::map_set_fast(
        agent,
        &Value::from_bits(this),
        &Value::from_bits(key),
        &Value::from_bits(value),
    ) {
        Some(map) => map.bits(),
        None => Value::hole().bits(),
    }
}

/// `Step::CallIntrinsic` for `%Array.prototype.at%`: the receiver and the index;
/// returns the element (or `undefined`), or the hole sentinel when the receiver
/// is not a dense Array (the compiled site takes the general call).
extern "C" fn array_at(ctx: *mut c_void, this: u64, index: u64) -> u64 {
    let _ = ctx;
    let n = match Value::from_bits(index).kind() {
        ValueKind::Number(x) => crux::convert::to_integer_or_infinity(x),
        _ => return Value::hole().bits(),
    };
    match crate::builtins::array::at_dense(&Value::from_bits(this), n) {
        Some(value) => value.bits(),
        None => Value::hole().bits(),
    }
}

/// `Step::CallIntrinsic` for `%Array.prototype.includes%`: the receiver, the
/// search element, and `fromIndex` (or `undefined`); returns a Boolean, or the
/// hole sentinel to fall back.
extern "C" fn array_includes(ctx: *mut c_void, this: u64, search: u64, from: u64) -> u64 {
    let _ = ctx;
    let n = match Value::from_bits(from).kind() {
        ValueKind::Number(x) => crux::convert::to_integer_or_infinity(x),
        ValueKind::Undefined => 0.0,
        _ => return Value::hole().bits(),
    };
    match crate::builtins::array::includes_dense(
        &Value::from_bits(this),
        &Value::from_bits(search),
        n,
    ) {
        Some(found) => Value::Boolean(found).bits(),
        None => Value::hole().bits(),
    }
}

/// `Step::CallIntrinsic` for `%Array.prototype.push%` (single element): the
/// receiver and the value; returns the new length, or the hole sentinel when the
/// receiver is not a dense Array with an appendable position (the compiled site
/// takes the general call).
extern "C" fn array_push(ctx: *mut c_void, this: u64, value: u64) -> u64 {
    let _ = ctx;
    match crate::builtins::array::push_fast(&Value::from_bits(this), Value::from_bits(value)) {
        Some(length) => Value::Number(length).bits(),
        None => Value::hole().bits(),
    }
}

/// `Step::CallIntrinsic` for `%Array.prototype.pop%`: the receiver; returns the
/// popped element (or `undefined`), or the hole sentinel when the receiver
/// needs the general call. Never errors.
extern "C" fn array_pop(ctx: *mut c_void, this: u64) -> u64 {
    let _ = ctx;
    match crate::builtins::array::pop_fast(&Value::from_bits(this)) {
        Some(value) => value.bits(),
        None => Value::hole().bits(),
    }
}

/// `Step::CallIntrinsic` for `%Array.prototype.reverse%`: the receiver; returns
/// it after an in-place dense reversal, or the hole sentinel when the receiver
/// needs the general call. Never errors.
extern "C" fn array_reverse(ctx: *mut c_void, this: u64) -> u64 {
    let _ = ctx;
    match crate::builtins::array::reverse_fast(&Value::from_bits(this)) {
        Some(()) => this,
        None => Value::hole().bits(),
    }
}

/// The `typeof` string for `value`, as the value's bits — the shape
/// `typeof_top` (a value operand, Cut 60) and `typeof_ident` (a name resolved
/// through the environment) both push. The string itself comes from the
/// agent's per-kind cache: `typeof` answers one of eight constants, and boxing
/// it per evaluation was an allocation per `typeof`.
fn typeof_bits(agent: &crate::agent::Agent, value: &Value) -> u64 {
    agent.type_of_value(value).bits()
}

/// The typed-array length probe: the slots length of an IntegerIndexed
/// receiver (spec 25.2.3.2 — the value the `%TypedArray%.prototype.length`
/// accessor serves; the own-`length` shadowing is handled by the interpreter
/// side, so a probe hit here is exact), or the canonical-NaN sentinel for
/// any other receiver. The compiled `GetMemberName` with the `length` atom
/// compares against the sentinel and falls back to the member-cell probe /
/// `get_member_name` helper on a miss. Pure: `typed_array_effective_length`
/// reads only the slots + shared buffer (no user code, no Vm mutation), so
/// the call never sets the pending byte.
extern "C" fn typed_array_length(_ctx: *mut c_void, object: u64) -> u64 {
    let ValueKind::Object(obj) = Value::from_bits(object).kind() else {
        return TYPED_ARRAY_LENGTH_SENTINEL;
    };
    if let crux::object::ObjectKind::IntegerIndexed(slots) = &obj.kind
        // An own `length` data property shadows the %TypedArray%.prototype
        // accessor (spec OrdinaryGet — a define-created own property wins),
        // so the probe must miss and let the general read serve the own
        // value — the mirror of the interpreter's `get_member_name`
        // shortcut gate (a plain, usually empty own-property scan).
        && !obj.has_own_property_atom(length_atom())
    {
        return Value::Number(crux::object::typed_array_effective_length(slots) as f64).bits();
    }
    TYPED_ARRAY_LENGTH_SENTINEL
}

/// The interned "length" atom, cached once (the length probe runs every
/// iteration of a byte-copy loop, so it must not re-intern per read).
fn length_atom() -> crux::AtomId {
    use std::sync::OnceLock;
    static LENGTH: OnceLock<crux::AtomId> = OnceLock::new();
    *LENGTH.get_or_init(|| crux::string::intern_utf8("length"))
}

/// The probe's miss sentinel: the canonical quiet-NaN value (`Value` boxes a
/// NaN with the reserved-tag bits to this pattern; a length is never NaN, so
/// the compiled comparison is exact). Shared with the compiler via
/// `JitHelpers`-independent constants below.
pub const TYPED_ARRAY_LENGTH_SENTINEL: u64 = 0x7FF9_0000_0000_0000;

/// The string-length probe: a String receiver's code-unit count as a Number, or
/// [`STRING_LENGTH_SENTINEL`] for any other receiver. A string's `length` is an
/// own virtual property served straight from the box, so a compiled `s.length`
/// does not need the general `get_member_name` — whose broad dispatch is most of
/// a string loop's per-read cost (`s.length` measured ~10.5 ns/iter against a
/// ~2.5 ns `+=`). The JIT enters this helper only behind an `is_string` tag
/// test, so the receiver is a string on every hot call; the sentinel is the
/// defensive answer for anything else. Pure: reads only the box, so it never
/// sets the pending-error byte.
extern "C" fn string_length(_ctx: *mut c_void, object: u64) -> u64 {
    let ValueKind::String(handle) = Value::from_bits(object).kind() else {
        return STRING_LENGTH_SENTINEL;
    };
    Value::Number(handle.len() as f64).bits()
}

/// [`string_length`]'s miss sentinel — the same canonical NaN the typed-array
/// probe uses (a length is never NaN).
pub const STRING_LENGTH_SENTINEL: u64 = TYPED_ARRAY_LENGTH_SENTINEL;

// ----- Cut 61: super property access -----

/// `Step::GetSuperBase` (Cut 61): the this-binding check, then the base —
/// the home object's [[Prototype]] for a certified body (the frame-slot
/// model creates no Function env), the env walk otherwise. Pushes the base.
extern "C" fn get_super_base(ctx: *mut c_void) -> u64 {
    let ctx = unsafe { ctx_of(ctx) };
    let agent = unsafe { &mut *ctx.agent };
    let vm = unsafe { &mut *ctx.vm };
    match vm
        .vm_this_binding(agent)
        .and_then(|_| vm.vm_super_base(agent))
    {
        Ok(base) => base.bits(),
        Err(error) => slow_error(ctx, error),
    }
}

/// `Step::ThisValue` (Cut 61): the current run's this binding — the
/// certified frame slot for a certified body, the Function env otherwise.
/// (`super.m()` calls push it as the receiver.)
extern "C" fn this_value(ctx: *mut c_void) -> u64 {
    let ctx = unsafe { ctx_of(ctx) };
    let agent = unsafe { &mut *ctx.agent };
    let vm = unsafe { &mut *ctx.vm };
    match vm.vm_this_binding(agent) {
        Ok(this) => this.bits(),
        Err(error) => slow_error(ctx, error),
    }
}

/// `Step::GetSuperName` (Cut 61): `base.name` with the this receiver
/// (spec 13.3.7.1). Returns the value bits.
extern "C" fn get_super_name(ctx: *mut c_void, base: u64, name: u64) -> u64 {
    let ctx = unsafe { ctx_of(ctx) };
    let agent = unsafe { &mut *ctx.agent };
    let vm = unsafe { &mut *ctx.vm };
    let base = Value::from_bits(base);
    match vm.vm_this_binding(agent) {
        Ok(this) => {
            let key = crux::property::PropertyKey::String(name as crux::AtomId);
            match crate::context::get_property_key(agent, &base, &key, this) {
                Ok(value) => value.bits(),
                Err(error) => slow_error(ctx, error),
            }
        }
        Err(error) => slow_error(ctx, error),
    }
}

/// `Step::GetSuperComputed` (Cut 61): convert the key, then `base[key]`
/// with the this receiver. Returns the value bits.
extern "C" fn get_super_computed(ctx: *mut c_void, base: u64, key: u64) -> u64 {
    let ctx = unsafe { ctx_of(ctx) };
    let agent = unsafe { &mut *ctx.agent };
    let vm = unsafe { &mut *ctx.vm };
    let base = Value::from_bits(base);
    let key = Value::from_bits(key);
    match crate::context::to_property_key(agent, &key) {
        Ok(key) => match vm.vm_this_binding(agent) {
            Ok(this) => match crate::context::get_property_key(agent, &base, &key, this) {
                Ok(value) => value.bits(),
                Err(error) => slow_error(ctx, error),
            },
            Err(error) => slow_error(ctx, error),
        },
        Err(error) => slow_error(ctx, error),
    }
}

/// `Step::GetSuperComputedKeep` (Cut 61): like `get_super_computed`, but the
/// CONVERTED key is written at `stack[0]` (the machine code advances its sp
/// past it, then pushes the returned value — the write copy). The base was
/// captured by GetSuperBase, so a key whose toString mutates the prototype
/// still sees the original base (spec 13.3.7.1, mirroring
/// `GetMemberComputedKeep`).
extern "C" fn get_super_computed_keep(ctx: *mut c_void, stack: u64, base: u64, key: u64) -> u64 {
    let ctx = unsafe { ctx_of(ctx) };
    let agent = unsafe { &mut *ctx.agent };
    let vm = unsafe { &mut *ctx.vm };
    let base = Value::from_bits(base);
    let key = Value::from_bits(key);
    let result = (|| -> Result<Value, JsError> {
        let key = crate::context::to_property_key(agent, &key)?;
        let this = vm.vm_this_binding(agent)?;
        let value = crate::context::get_property_key(agent, &base, &key, this)?;
        // The converted key's value form for the write (mirroring the
        // interpreter's pop + push of the converted key).
        let key_value = match key {
            crux::property::PropertyKey::String(id) => agent.atom_string_value(id),
            crux::property::PropertyKey::Symbol(symbol) => Value::Symbol(symbol),
        };
        // SAFETY: the machine code passed its live working-stack pointer
        // with the write-copy slot vacated.
        unsafe { *(stack as *mut u64) = key_value.bits() };
        Ok(value)
    })();
    match result {
        Ok(value) => value.bits(),
        Err(error) => slow_error(ctx, error),
    }
}

/// `Step::AssignSuperName` (Cut 61): `super.x = v` / `super.x op= v` — the
/// base, the cached old value (compound ops), and the value are popped by
/// the machine code. Returns the assigned value (the assignment expression's
/// result).
extern "C" fn assign_super_name(
    ctx: *mut c_void,
    op: u64,
    base: u64,
    name: u64,
    old: u64,
    value: u64,
) -> u64 {
    let ctx = unsafe { ctx_of(ctx) };
    let agent = unsafe { &mut *ctx.agent };
    let vm = unsafe { &mut *ctx.vm };
    let base = Value::from_bits(base);
    let value = Value::from_bits(value);
    let op = ASSIGN_OPS
        .get(op as usize)
        .copied()
        .unwrap_or(AssignOp::Assign);
    let old = if crate::ir::is_compound_assign(&op) {
        Some(Value::from_bits(old))
    } else {
        None
    };
    match vm.assign_super_value(
        agent,
        base,
        PropertyKeyName::Name(name as u32),
        old,
        value,
        op,
    ) {
        Ok(result) => result.bits(),
        Err(error) => slow_error(ctx, error),
    }
}

/// `Step::AssignSuperComputed` (Cut 61): like `assign_super_name` with a
/// converted key (the machine code pops value, old, key, base).
extern "C" fn assign_super_computed(
    ctx: *mut c_void,
    op: u64,
    base: u64,
    key: u64,
    old: u64,
    value: u64,
) -> u64 {
    let ctx = unsafe { ctx_of(ctx) };
    let agent = unsafe { &mut *ctx.agent };
    let vm = unsafe { &mut *ctx.vm };
    let base = Value::from_bits(base);
    let value = Value::from_bits(value);
    let key = Value::from_bits(key);
    let op = ASSIGN_OPS
        .get(op as usize)
        .copied()
        .unwrap_or(AssignOp::Assign);
    let old = if crate::ir::is_compound_assign(&op) {
        Some(Value::from_bits(old))
    } else {
        None
    };
    match crate::context::to_property_key(agent, &key) {
        Ok(key) => {
            match vm.assign_super_value(agent, base, PropertyKeyName::Key(key), old, value, op) {
                Ok(result) => result.bits(),
                Err(error) => slow_error(ctx, error),
            }
        }
        Err(error) => slow_error(ctx, error),
    }
}

/// `Step::UpdateSuperName` (Cut 61): `super.x++`/`--` — pop the old value
/// and the base, compute the update, put it through the super reference, and
/// push the prefix/postfix result.
extern "C" fn update_super_name(
    ctx: *mut c_void,
    op: u64,
    prefix: u64,
    base: u64,
    name: u64,
    old: u64,
) -> u64 {
    let ctx = unsafe { ctx_of(ctx) };
    let agent = unsafe { &mut *ctx.agent };
    let vm = unsafe { &mut *ctx.vm };
    let base = Value::from_bits(base);
    let old = Value::from_bits(old);
    let op = UPDATE_OPS
        .get(op as usize)
        .copied()
        .unwrap_or(UpdateOp::Increment);
    match crate::ir::update_value(agent, &op, &old) {
        Ok((old_numeric, new)) => {
            match vm.put_super_value(agent, base, PropertyKeyName::Name(name as u32), new) {
                Ok(()) => (if prefix != 0 { new } else { old_numeric }).bits(),
                Err(error) => slow_error(ctx, error),
            }
        }
        Err(error) => slow_error(ctx, error),
    }
}

/// `Step::UpdateSuperComputed` (Cut 61): like `update_super_name` with a
/// converted key (the machine code pops old, key, base).
extern "C" fn update_super_computed(
    ctx: *mut c_void,
    op: u64,
    prefix: u64,
    base: u64,
    key: u64,
    old: u64,
) -> u64 {
    let ctx = unsafe { ctx_of(ctx) };
    let agent = unsafe { &mut *ctx.agent };
    let vm = unsafe { &mut *ctx.vm };
    let base = Value::from_bits(base);
    let key = Value::from_bits(key);
    let old = Value::from_bits(old);
    let op = UPDATE_OPS
        .get(op as usize)
        .copied()
        .unwrap_or(UpdateOp::Increment);
    match crate::context::to_property_key(agent, &key) {
        Ok(key) => match crate::ir::update_value(agent, &op, &old) {
            Ok((old_numeric, new)) => {
                match vm.put_super_value(agent, base, PropertyKeyName::Key(key), new) {
                    Ok(()) => (if prefix != 0 { new } else { old_numeric }).bits(),
                    Err(error) => slow_error(ctx, error),
                }
            }
            Err(error) => slow_error(ctx, error),
        },
        Err(error) => slow_error(ctx, error),
    }
}

/// `Step::DeleteSuper` (Cut 61): `delete super.x` — a ReferenceError before
/// the key is even evaluated (spec 13.5.1.2 step 4.b).
extern "C" fn delete_super(ctx: *mut c_void) -> u64 {
    let ctx = unsafe { ctx_of(ctx) };
    slow_error(
        ctx,
        JsError::new(
            ErrorKind::ReferenceError,
            "Unsupported reference to 'super'".into(),
        ),
    )
}

/// `Step::ResolveSuperRefName` (Cut 61): build the super property reference
/// — the this binding, the base, the name — on the var_ref_stack (the
/// update/logical-assign paths share the reference helpers).
extern "C" fn resolve_super_ref_name(ctx: *mut c_void, name: u64) -> u64 {
    let ctx = unsafe { ctx_of(ctx) };
    let agent = unsafe { &mut *ctx.agent };
    let vm = unsafe { &mut *ctx.vm };
    match vm
        .vm_this_binding(agent)
        .and_then(|this| vm.vm_super_base(agent).map(|base| (this, base)))
    {
        Ok((this, base)) => {
            vm.var_ref_stack.push(crate::context::Reference {
                base: crate::context::ReferenceBase::Value(base),
                name: crux::property::PropertyKey::String(name as crux::AtomId),
                strict: vm.activation.strict,
                this_value: Some(this),
                private_name: None,
            });
            Value::Undefined.bits()
        }
        Err(error) => slow_error(ctx, error),
    }
}

/// `Step::ResolveSuperRefComputed` (Cut 61): like `resolve_super_ref_name`
/// with a converted key (the machine code pops base + key).
extern "C" fn resolve_super_ref_computed(ctx: *mut c_void, base: u64, key: u64) -> u64 {
    let ctx = unsafe { ctx_of(ctx) };
    let agent = unsafe { &mut *ctx.agent };
    let vm = unsafe { &mut *ctx.vm };
    let base = Value::from_bits(base);
    let key = Value::from_bits(key);
    match crate::context::to_property_key(agent, &key) {
        Ok(key) => match vm.vm_this_binding(agent) {
            Ok(this) => {
                vm.var_ref_stack.push(crate::context::Reference {
                    base: crate::context::ReferenceBase::Value(base),
                    name: key,
                    strict: vm.activation.strict,
                    this_value: Some(this),
                    private_name: None,
                });
                Value::Undefined.bits()
            }
            Err(error) => slow_error(ctx, error),
        },
        Err(error) => slow_error(ctx, error),
    }
}

/// Instantiate a fresh per-iteration env whose bindings copy `names` from
/// `source`, hanging off `outer` (both env-creation steps share the copy;
/// the caller decides the outer and whether the env joins the stack). The
/// env is marked context-transparent so a certified body's closures resolve
/// captures through the static context chain past it (the
/// `EnterPerIteration`/`PerIteration` interpreter handlers do the same).
fn per_iteration_env(
    names: &[crux::JsString],
    outer: crate::env::EnvRef,
    source: crate::env::EnvRef,
) -> Result<crate::env::EnvRef, JsError> {
    let env = crate::env::new_per_iteration_environment(Some(outer), &source, names)?;
    if let crate::env::EnvRecord::Declarative(declarative) = &*env {
        declarative.mark_context_transparent();
    }
    Ok(env)
}

extern "C" fn enter_per_iteration(ctx: *mut c_void, step: u64) -> u64 {
    let ctx = unsafe { ctx_of(ctx) };
    let vm = unsafe { &mut *ctx.vm };
    let Some(crate::ir::Step::EnterPerIteration { names }) = step_at(ctx, step) else {
        unreachable!("enter_per_iteration on a non-EnterPerIteration step");
    };
    // The first per-iteration env of a certified loop: fresh bindings
    // copied from the capture context's head slots, pushed on the env stack
    // so the loop's exit/break `LeaveBlock` pops it (later iterations
    // re-use `PerIteration`, whose copies come from the previous env).
    let source = vm
        .activation
        .body_context
        .unwrap_or(vm.activation.lexical_env);
    let env = match per_iteration_env(names, vm.activation.lexical_env, source) {
        Ok(env) => env,
        Err(error) => return slow_error(ctx, error),
    };
    vm.activation.lexical_env = env;
    vm.env_stack.push(env);
    Value::Undefined.bits()
}

extern "C" fn per_iteration(ctx: *mut c_void, step: u64) -> u64 {
    let ctx = unsafe { ctx_of(ctx) };
    let vm = unsafe { &mut *ctx.vm };
    let Some(crate::ir::Step::PerIteration { names }) = step_at(ctx, step) else {
        unreachable!("per_iteration on a non-PerIteration step");
    };
    // The per-iteration environment replaces the lexical environment
    // without joining the stack; the loop's exit restores the loop env
    // directly (spec 14.7.5.6 — the copies come from the previous env).
    let last = vm.activation.lexical_env;
    let outer = match last.outer() {
        Some(outer) => outer,
        None => {
            return slow_error(
                ctx,
                JsError::new(
                    ErrorKind::ReferenceError,
                    "No outer environment for per-iteration bindings".into(),
                ),
            );
        }
    };
    let env = match per_iteration_env(names, outer, last) {
        Ok(env) => env,
        Err(error) => return slow_error(ctx, error),
    };
    vm.activation.lexical_env = env;
    Value::Undefined.bits()
}

extern "C" fn init_context(ctx: *mut c_void, index: u64, value: u64) -> u64 {
    let ctx = unsafe { ctx_of(ctx) };
    let vm = unsafe { &mut *ctx.vm };
    let value = Value::from_bits(value);
    match vm.context_chain_env(0) {
        Ok(env) => {
            env.set_slot(index as usize, value);
            value.bits()
        }
        Err(error) => slow_error(ctx, error),
    }
}

extern "C" fn update_context(
    ctx: *mut c_void,
    depth: u64,
    index: u64,
    op: u64,
    prefix: u64,
) -> u64 {
    let ctx = unsafe { ctx_of(ctx) };
    let agent = unsafe { &mut *ctx.agent };
    let vm = unsafe { &mut *ctx.vm };
    let env = match vm.context_chain_env(depth as usize) {
        Ok(env) => env,
        Err(error) => return slow_error(ctx, error),
    };
    let declarative = crate::ir::context_env(&env);
    let old = match declarative.slot_value(index as usize) {
        Some(value) => value,
        None => {
            return slow_error(
                ctx,
                JsError::new(
                    ErrorKind::ReferenceError,
                    "Cannot access a binding before initialization".into(),
                ),
            );
        }
    };
    if !declarative.slot_mutable(index as usize) {
        return slow_error(
            ctx,
            JsError::new(
                ErrorKind::TypeError,
                "Assignment to constant variable".into(),
            ),
        );
    }
    let op = UPDATE_OPS
        .get(op as usize)
        .copied()
        .unwrap_or(UpdateOp::Increment);
    match crate::ir::update_value(agent, &op, &old) {
        Ok((old_numeric, new)) => {
            env.set_slot(index as usize, new);
            (if prefix != 0 { new } else { old_numeric }).bits()
        }
        Err(error) => slow_error(ctx, error),
    }
}

extern "C" fn load_per_iter(ctx: *mut c_void, depth: u64, index: u64) -> u64 {
    let ctx = unsafe { ctx_of(ctx) };
    let vm = unsafe { &mut *ctx.vm };
    match vm.per_iteration_env(depth as usize) {
        Ok(env) => {
            if depth == 0 {
                vm.cache_per_iteration_run(&env);
            }
            match crate::ir::context_env(&env).slot_value(index as usize) {
                Some(value) => value.bits(),
                None => slow_error(
                    ctx,
                    JsError::new(
                        ErrorKind::ReferenceError,
                        "Cannot access a binding before initialization".into(),
                    ),
                ),
            }
        }
        Err(error) => slow_error(ctx, error),
    }
}

extern "C" fn store_per_iter(ctx: *mut c_void, depth: u64, index: u64, value: u64) -> u64 {
    let ctx = unsafe { ctx_of(ctx) };
    let vm = unsafe { &mut *ctx.vm };
    let value = Value::from_bits(value);
    match vm.per_iteration_env(depth as usize) {
        Ok(env) => {
            env.set_slot(index as usize, value);
            value.bits()
        }
        Err(error) => slow_error(ctx, error),
    }
}

extern "C" fn update_per_iter(
    ctx: *mut c_void,
    depth: u64,
    index: u64,
    op: u64,
    prefix: u64,
) -> u64 {
    let ctx = unsafe { ctx_of(ctx) };
    let agent = unsafe { &mut *ctx.agent };
    let vm = unsafe { &mut *ctx.vm };
    let env = match vm.per_iteration_env(depth as usize) {
        Ok(env) => env,
        Err(error) => return slow_error(ctx, error),
    };
    let declarative = crate::ir::context_env(&env);
    let old = match declarative.slot_value(index as usize) {
        Some(value) => value,
        None => {
            return slow_error(
                ctx,
                JsError::new(
                    ErrorKind::ReferenceError,
                    "Cannot access a binding before initialization".into(),
                ),
            );
        }
    };
    let op = UPDATE_OPS
        .get(op as usize)
        .copied()
        .unwrap_or(UpdateOp::Increment);
    match crate::ir::update_value(agent, &op, &old) {
        Ok((old_numeric, new)) => {
            env.set_slot(index as usize, new);
            (if prefix != 0 { new } else { old_numeric }).bits()
        }
        Err(error) => slow_error(ctx, error),
    }
}

extern "C" fn get_var_reference(ctx: *mut c_void) -> u64 {
    let ctx = unsafe { ctx_of(ctx) };
    let agent = unsafe { &mut *ctx.agent };
    let vm = unsafe { &mut *ctx.vm };
    match vm.var_ref_stack.last() {
        Some(reference) => match crate::context::get_value(agent, reference) {
            Ok(value) => value.bits(),
            Err(error) => slow_error(ctx, error),
        },
        None => slow_error(
            ctx,
            JsError::new(
                ErrorKind::SyntaxError,
                "GetVarReference without a resolution".into(),
            ),
        ),
    }
}

extern "C" fn update_var_reference(ctx: *mut c_void, op: u64, prefix: u64, old: u64) -> u64 {
    let ctx = unsafe { ctx_of(ctx) };
    let agent = unsafe { &mut *ctx.agent };
    let vm = unsafe { &mut *ctx.vm };
    let old = Value::from_bits(old);
    let op = UPDATE_OPS
        .get(op as usize)
        .copied()
        .unwrap_or(UpdateOp::Increment);
    let (old_numeric, new) = match crate::ir::update_value(agent, &op, &old) {
        Ok(result) => result,
        Err(error) => return slow_error(ctx, error),
    };
    let reference = match vm.var_ref_stack.pop() {
        Some(reference) => reference,
        None => {
            return slow_error(
                ctx,
                JsError::new(
                    ErrorKind::SyntaxError,
                    "UpdateVarReference without a resolution".into(),
                ),
            );
        }
    };
    match crate::context::put_value(agent, &reference, new) {
        Ok(()) => (if prefix != 0 { new } else { old_numeric }).bits(),
        Err(error) => slow_error(ctx, error),
    }
}

extern "C" fn put_var_reference_op(ctx: *mut c_void, op: u64, old: u64, value: u64) -> u64 {
    let ctx = unsafe { ctx_of(ctx) };
    let agent = unsafe { &mut *ctx.agent };
    let vm = unsafe { &mut *ctx.vm };
    let old = Value::from_bits(old);
    let value = Value::from_bits(value);
    let op = ASSIGN_OPS
        .get(op as usize)
        .copied()
        .unwrap_or(AssignOp::Assign);
    let reference = match vm.var_ref_stack.pop() {
        Some(reference) => reference,
        None => {
            return slow_error(
                ctx,
                JsError::new(
                    ErrorKind::SyntaxError,
                    "PutVarReferenceOp without a resolution".into(),
                ),
            );
        }
    };
    let new = match crate::expr::apply_compound(agent, op, &old, &value) {
        Ok(new) => new,
        Err(error) => return slow_error(ctx, error),
    };
    match crate::context::put_value(agent, &reference, new) {
        Ok(()) => new.bits(),
        Err(error) => slow_error(ctx, error),
    }
}

extern "C" fn pop_var_reference(ctx: *mut c_void) -> u64 {
    let ctx = unsafe { ctx_of(ctx) };
    let vm = unsafe { &mut *ctx.vm };
    match vm.var_ref_stack.pop() {
        Some(_) => 0,
        None => slow_error(
            ctx,
            JsError::new(
                ErrorKind::SyntaxError,
                "PopVarReference without a resolution".into(),
            ),
        ),
    }
}

/// The lowered core body whose compiled machine code is running this helper.
/// The `CompiledBody` stays alive (and traces the cached `CoreBody`) for the
/// whole call, so a borrowed reference is always valid and costs no `Rc`
/// refcount traffic on the hot helper path.
fn core_tables(ctx: &JitCallContext) -> Option<&'static crate::ir::CoreBody> {
    // SAFETY: `ctx.body` points at the `CompiledBody` the runtime borrowed for
    // the duration of this compiled call, and the body's cached core body is
    // filled once and never replaced: it outlives the synchronous helper call
    // (the JIT cache holds the code's `Rc<CoreBody>` too), so borrowing it
    // costs no `Rc` refcount traffic on the hot helper path.
    let body: &'static crate::ir::CompiledBody = unsafe { &*ctx.body };
    body.core_body.get_ref().map(|core| core.as_ref())
}

extern "C" fn core_object_fast(ctx: *mut c_void, site: u64, sp: u64) -> u64 {
    let ctx = unsafe { ctx_of(ctx) };
    let agent = unsafe { &mut *ctx.agent };
    let Some(core) = core_tables(ctx) else {
        return slow_error(
            ctx,
            JsError::new(ErrorKind::Error, "core helper without a core body".into()),
        );
    };
    let Some(names) = core.side.name_slices.get(site as usize) else {
        return slow_error(
            ctx,
            JsError::new(
                ErrorKind::Error,
                "core object name slice out of range".into(),
            ),
        );
    };
    let n = names.len();
    let base = (sp as usize).saturating_sub(n * 8);
    // SAFETY: `sp` points into the machine-code working region (the traced JIT
    // buffer) with the n consumed values below it.
    let values: &[Value] = unsafe { std::slice::from_raw_parts(base as *const Value, n) };
    match crate::ir::object_fast_create(agent, names, values) {
        Ok(value) => value.bits(),
        Err(error) => slow_error(ctx, error),
    }
}

extern "C" fn core_closure(ctx: *mut c_void, site: u64, arg0: u64, arg1: u64) -> u64 {
    let ctx = unsafe { ctx_of(ctx) };
    let agent = unsafe { &mut *ctx.agent };
    let vm = unsafe { &mut *ctx.vm };
    let Some(core) = core_tables(ctx) else {
        return slow_error(
            ctx,
            JsError::new(ErrorKind::Error, "core closure without a core body".into()),
        );
    };
    let Some(site_ref) = core.side.closures.get(site as usize) else {
        return slow_error(
            ctx,
            JsError::new(ErrorKind::Error, "core closure site out of range".into()),
        );
    };
    crate::ir::sync_context_env(agent, vm);
    let env = vm.activation.lexical_env;
    let strict = vm.activation.strict;
    let arg0 = Value::from_bits(arg0);
    let arg1 = Value::from_bits(arg1);
    match site_ref {
        crate::ir::ClosureSite::Declaration {
            function,
            outer_chain,
            per_iteration_chain,
            ..
        } => match crate::function::instantiate_function(
            agent,
            function,
            env,
            strict,
            outer_chain.clone(),
            per_iteration_chain.clone(),
            false,
            None,
            None,
        ) {
            Ok(value) => value.bits(),
            Err(error) => slow_error(ctx, error),
        },
        crate::ir::ClosureSite::Function {
            function,
            strict: fn_strict,
            named,
            outer_chain,
            per_iteration_chain,
            site: cell,
        } => match crate::function::instantiate_function_expression(
            agent,
            function,
            env,
            *fn_strict,
            outer_chain.clone(),
            per_iteration_chain.clone(),
            named.clone(),
            Some(cell),
        ) {
            Ok(value) => value.bits(),
            Err(error) => slow_error(ctx, error),
        },
        crate::ir::ClosureSite::Arrow {
            is_async,
            params,
            body,
            strict: arrow_strict,
            named,
            outer_chain,
            per_iteration_chain,
            span,
            site: cell,
        } => match crate::function::instantiate_arrow(
            agent,
            *is_async,
            params,
            body,
            env,
            *arrow_strict,
            outer_chain.clone(),
            per_iteration_chain.clone(),
            *span,
            named.clone(),
            Some(cell),
        ) {
            Ok(value) => value.bits(),
            Err(error) => slow_error(ctx, error),
        },
        crate::ir::ClosureSite::MethodName { name, function } => {
            let mut roots = crux::heap::RootScope::new();
            roots.root_value(arg0);
            match crate::ir::object_method(
                agent,
                env,
                &arg0,
                crux::property::PropertyKey::String(*name),
                function,
                strict,
            ) {
                Ok(()) => arg0.bits(),
                Err(error) => slow_error(ctx, error),
            }
        }
        crate::ir::ClosureSite::MethodComputed { function } => {
            let mut roots = crux::heap::RootScope::new();
            roots.root_value(arg0);
            roots.root_value(arg1);
            let key = match crate::context::to_property_key(agent, &arg1) {
                Ok(key) => key,
                Err(error) => return slow_error(ctx, error),
            };
            match crate::ir::object_method(agent, env, &arg0, key, function, strict) {
                Ok(()) => arg0.bits(),
                Err(error) => slow_error(ctx, error),
            }
        }
        crate::ir::ClosureSite::AccessorName {
            name,
            get,
            param,
            body,
            span,
        } => {
            let mut roots = crux::heap::RootScope::new();
            roots.root_value(arg0);
            match crate::ir::object_accessor(
                agent,
                env,
                &arg0,
                crux::property::PropertyKey::String(*name),
                *get,
                param.as_ref(),
                body,
                strict,
                *span,
            ) {
                Ok(()) => arg0.bits(),
                Err(error) => slow_error(ctx, error),
            }
        }
        crate::ir::ClosureSite::AccessorComputed {
            get,
            param,
            body,
            span,
        } => {
            let mut roots = crux::heap::RootScope::new();
            roots.root_value(arg0);
            roots.root_value(arg1);
            let key = match crate::context::to_property_key(agent, &arg1) {
                Ok(key) => key,
                Err(error) => return slow_error(ctx, error),
            };
            match crate::ir::object_accessor(
                agent,
                env,
                &arg0,
                key,
                *get,
                param.as_ref(),
                body,
                strict,
                *span,
            ) {
                Ok(()) => arg0.bits(),
                Err(error) => slow_error(ctx, error),
            }
        }
    }
}

extern "C" fn core_enter_block(ctx: *mut c_void, site: u64) -> u64 {
    let ctx = unsafe { ctx_of(ctx) };
    let agent = unsafe { &mut *ctx.agent };
    let vm = unsafe { &mut *ctx.vm };
    let certified = unsafe { &*ctx.body }.scope.is_some();
    let Some(core) = core_tables(ctx) else {
        return slow_error(
            ctx,
            JsError::new(ErrorKind::Error, "core block without a core body".into()),
        );
    };
    let Some(site_ref) = core.side.declarations.get(site as usize) else {
        return slow_error(
            ctx,
            JsError::new(
                ErrorKind::Error,
                "core declaration site out of range".into(),
            ),
        );
    };
    crate::ir::sync_context_env(agent, vm);
    let result = match site_ref {
        crate::ir::DeclSite::Block(decls) => {
            crate::ir::enter_declaration_block(vm, agent, decls, certified)
        }
        crate::ir::DeclSite::Function(stmt) => {
            crate::ir::eval_declaration_function(vm, agent, stmt)
        }
        crate::ir::DeclSite::Loop { kind, decls } => {
            crate::ir::enter_loop_env(vm, agent, *kind, decls)
        }
        crate::ir::DeclSite::Catch { .. }
        | crate::ir::DeclSite::ClassBegin { .. }
        | crate::ir::DeclSite::ClassFinish { .. } => Err(JsError::new(
            ErrorKind::Error,
            "core JIT enter-block site is not lifted".into(),
        )),
    };
    match result {
        Ok(()) => {
            crate::ir::sync_context_env(agent, vm);
            Value::Undefined.bits()
        }
        Err(error) => slow_error(ctx, error),
    }
}

extern "C" fn core_per_iteration(ctx: *mut c_void, site: u64, mode: u64) -> u64 {
    let ctx = unsafe { ctx_of(ctx) };
    let agent = unsafe { &mut *ctx.agent };
    let vm = unsafe { &mut *ctx.vm };
    let Some(core) = core_tables(ctx) else {
        return slow_error(
            ctx,
            JsError::new(
                ErrorKind::Error,
                "core per-iteration without a core body".into(),
            ),
        );
    };
    let Some(names) = core.side.name_lists.get(site as usize) else {
        return slow_error(
            ctx,
            JsError::new(
                ErrorKind::Error,
                "core per-iteration site out of range".into(),
            ),
        );
    };
    let result = match mode {
        0 => {
            let last = vm.activation.lexical_env;
            match last.outer() {
                Some(outer) => {
                    match crate::env::new_per_iteration_environment(Some(outer), &last, names) {
                        Ok(env) => {
                            if let crate::env::EnvRecord::Declarative(declarative) = &*env {
                                declarative.mark_context_transparent();
                            }
                            vm.activation.lexical_env = env;
                            Ok(())
                        }
                        Err(error) => Err(error),
                    }
                }
                None => Err(JsError::new(
                    ErrorKind::ReferenceError,
                    "No outer environment for per-iteration bindings".into(),
                )),
            }
        }
        1 => {
            let source = vm
                .activation
                .body_context
                .unwrap_or(vm.activation.lexical_env);
            match crate::env::new_per_iteration_environment(
                Some(vm.activation.lexical_env),
                &source,
                names,
            ) {
                Ok(env) => {
                    if let crate::env::EnvRecord::Declarative(declarative) = &*env {
                        declarative.mark_context_transparent();
                    }
                    vm.activation.lexical_env = env;
                    vm.env_stack.push(env);
                    Ok(())
                }
                Err(error) => Err(error),
            }
        }
        2 => {
            let old_env = vm.activation.lexical_env;
            let env = crate::env::new_declarative_environment(Some(old_env));
            let created = (|| -> Result<(), JsError> {
                for name in names {
                    env.create_mutable_binding(name, false)?;
                }
                Ok(())
            })();
            match created {
                Ok(()) => {
                    vm.activation.lexical_env = env;
                    vm.env_stack.push(env);
                    Ok(())
                }
                Err(error) => Err(error),
            }
        }
        _ => Err(JsError::new(
            ErrorKind::Error,
            "unknown core per-iteration form".into(),
        )),
    };
    match result {
        Ok(()) => {
            crate::ir::sync_context_env(agent, vm);
            Value::Undefined.bits()
        }
        Err(error) => slow_error(ctx, error),
    }
}

extern "C" fn core_for_in_begin(ctx: *mut c_void, top: u64, end: u64, value: u64) -> u64 {
    let ctx = unsafe { ctx_of(ctx) };
    let agent = unsafe { &mut *ctx.agent };
    let vm = unsafe { &mut *ctx.vm };
    crate::ir::sync_context_env(agent, vm);
    match vm.for_in_begin(agent, top as usize, end as usize, Value::from_bits(value)) {
        Ok(()) => Value::Undefined.bits(),
        Err(error) => slow_error(ctx, error),
    }
}

extern "C" fn core_for_of_begin(
    ctx: *mut c_void,
    top: u64,
    end: u64,
    value: u64,
    cursor: u64,
) -> u64 {
    let ctx = unsafe { ctx_of(ctx) };
    let agent = unsafe { &mut *ctx.agent };
    let vm = unsafe { &mut *ctx.vm };
    crate::ir::sync_context_env(agent, vm);
    let cursor = if cursor == u64::MAX {
        None
    } else {
        Some((cursor as u32 as usize, (cursor >> 32) as u32 as usize))
    };
    match vm.for_of_begin(
        agent,
        top as usize,
        end as usize,
        cursor,
        Value::from_bits(value),
    ) {
        Ok(()) => Value::Undefined.bits(),
        Err(error) => slow_error(ctx, error),
    }
}

extern "C" fn core_for_binding(ctx: *mut c_void, site: u64, value: u64) -> u64 {
    let ctx = unsafe { ctx_of(ctx) };
    let agent = unsafe { &mut *ctx.agent };
    let vm = unsafe { &mut *ctx.vm };
    let Some(core) = core_tables(ctx) else {
        return slow_error(
            ctx,
            JsError::new(
                ErrorKind::Error,
                "core for-binding without a core body".into(),
            ),
        );
    };
    let Some(binding) = core.side.for_bindings.get(site as usize) else {
        return slow_error(
            ctx,
            JsError::new(
                ErrorKind::Error,
                "core for-binding site out of range".into(),
            ),
        );
    };
    crate::ir::sync_context_env(agent, vm);
    match vm.for_binding_put(agent, binding, Value::from_bits(value)) {
        Ok(()) => Value::Undefined.bits(),
        Err(error) => slow_error(ctx, error),
    }
}

extern "C" fn core_restore_per_iteration(ctx: *mut c_void) -> u64 {
    let ctx = unsafe { ctx_of(ctx) };
    let agent = unsafe { &mut *ctx.agent };
    let vm = unsafe { &mut *ctx.vm };
    crate::ir::sync_context_env(agent, vm);
    match vm.restore_per_iteration(agent) {
        Ok(()) => {
            crate::ir::sync_context_env(agent, vm);
            Value::Undefined.bits()
        }
        Err(error) => slow_error(ctx, error),
    }
}

extern "C" fn core_resolve_ident_store(ctx: *mut c_void, name: u64) -> u64 {
    let ctx = unsafe { ctx_of(ctx) };
    if ctx.globals_unshadowed {
        return 0;
    }
    let vm = unsafe { &mut *ctx.vm };
    match crate::context::resolve_binding_from_atom(
        vm.activation.lexical_env,
        name as crux::AtomId,
        vm.activation.strict,
    ) {
        Ok(reference) => {
            vm.var_ref_stack.push(reference);
            0
        }
        Err(error) => slow_error(ctx, error),
    }
}

extern "C" fn core_set_function_name(ctx: *mut c_void, name: u64, value: u64) -> u64 {
    let ctx = unsafe { ctx_of(ctx) };
    let agent = unsafe { &mut *ctx.agent };
    let value = Value::from_bits(value);
    match crate::ir::set_function_name_inferred(agent, value, name as crux::AtomId) {
        Ok(()) => value.bits(),
        Err(error) => slow_error(ctx, error),
    }
}

extern "C" fn core_bind_pattern(ctx: *mut c_void, site: u64, decl: u64, value: u64) -> u64 {
    let ctx = unsafe { ctx_of(ctx) };
    let agent = unsafe { &mut *ctx.agent };
    let vm = unsafe { &mut *ctx.vm };
    let Some(core) = core_tables(ctx) else {
        return slow_error(
            ctx,
            JsError::new(ErrorKind::Error, "core pattern without a core body".into()),
        );
    };
    let Some(pattern) = core.side.patterns.get(site as usize) else {
        return slow_error(
            ctx,
            JsError::new(ErrorKind::Error, "core pattern out of range".into()),
        );
    };
    let value = Value::from_bits(value);
    // The interpreter syncs the agent's running lexical environment at dispatch
    // top; a binding initialization without an explicit env resolves through
    // that context, so mirror the sync before the helper runs.
    crate::ir::sync_context_env(agent, vm);
    let env = (decl != 0).then_some(&vm.activation.lexical_env);
    match crate::binding::binding_initialization(agent, pattern, value, env, vm.activation.strict) {
        Ok(()) => value.bits(),
        Err(error) => slow_error(ctx, error),
    }
}

extern "C" fn core_regexp_literal(ctx: *mut c_void, site: u64) -> u64 {
    let ctx = unsafe { ctx_of(ctx) };
    let agent = unsafe { &mut *ctx.agent };
    let Some(core) = core_tables(ctx) else {
        return slow_error(
            ctx,
            JsError::new(ErrorKind::Error, "core regexp without a core body".into()),
        );
    };
    let Some(site) = core.side.regexps.get(site as usize) else {
        return slow_error(
            ctx,
            JsError::new(ErrorKind::Error, "core regexp site out of range".into()),
        );
    };
    match crate::expr::eval_regexp_literal(agent, &site.pattern, &site.flags) {
        Ok(value) => value.bits(),
        Err(error) => slow_error(ctx, error),
    }
}

extern "C" fn core_template_join(ctx: *mut c_void, site: u64, sp: u64) -> u64 {
    let ctx = unsafe { ctx_of(ctx) };
    let agent = unsafe { &mut *ctx.agent };
    let Some(core) = core_tables(ctx) else {
        return slow_error(
            ctx,
            JsError::new(
                ErrorKind::Error,
                "core template join without a core body".into(),
            ),
        );
    };
    let Some(quasis) = core.side.templates.get(site as usize) else {
        return slow_error(
            ctx,
            JsError::new(ErrorKind::Error, "core template site out of range".into()),
        );
    };
    let n = quasis.len().saturating_sub(1);
    let base = (sp as usize).saturating_sub(n * 8);
    // SAFETY: `sp` points into the machine-code working region (the traced JIT
    // buffer) with the n substitution values below it.
    let values: &[Value] = unsafe { std::slice::from_raw_parts(base as *const Value, n) };
    match crate::ir::template_join(agent, quasis, values) {
        Ok(out) => out.bits(),
        Err(error) => slow_error(ctx, error),
    }
}

extern "C" fn core_tagged_template(ctx: *mut c_void, tag: u64, this: u64, site: u64) -> u64 {
    let ctx = unsafe { ctx_of(ctx) };
    let agent = unsafe { &mut *ctx.agent };
    let vm = unsafe { &mut *ctx.vm };
    let Some(core) = core_tables(ctx) else {
        return slow_error(
            ctx,
            JsError::new(
                ErrorKind::Error,
                "core tagged template without a core body".into(),
            ),
        );
    };
    let Some(template) = core.side.template_literals.get(site as usize) else {
        return slow_error(
            ctx,
            JsError::new(
                ErrorKind::Error,
                "core template literal out of range".into(),
            ),
        );
    };
    let base = match vm.args_base_stack.pop() {
        Some(base) => base,
        None => {
            return slow_error(
                ctx,
                JsError::new(
                    ErrorKind::SyntaxError,
                    "TaggedTemplate without an argument boundary".into(),
                ),
            );
        }
    };
    let substitutions = vm.args.split_off(base);
    let mut roots = crux::heap::RootScope::new();
    roots.root(&substitutions);
    match crate::ir::tagged_template(
        agent,
        vm,
        Value::from_bits(this),
        Value::from_bits(tag),
        template,
        substitutions,
    ) {
        Ok(value) => value.bits(),
        Err(error) => slow_error(ctx, error),
    }
}

extern "C" fn core_completion_save(ctx: *mut c_void, handler: u64) -> u64 {
    let ctx = unsafe { ctx_of(ctx) };
    let vm = unsafe { &mut *ctx.vm };
    let handler = handler as usize;
    vm.completion_stack
        .push((vm.activation.completion, vm.activation.completion_is_empty));
    let saved_len = vm.pending.len();
    let saved_top = vm.pending.last().cloned();
    let cold = vm.ensure_cold();
    if let Some(entry) = cold
        .pending_saves
        .iter_mut()
        .find(|(key, _, _)| *key == handler)
    {
        entry.1 = saved_len;
        entry.2 = saved_top;
    } else {
        cold.pending_saves.push((handler, saved_len, saved_top));
    }
    Value::Undefined.bits()
}

extern "C" fn core_completion_restore(ctx: *mut c_void, handler: u64) -> u64 {
    let ctx = unsafe { ctx_of(ctx) };
    let vm = unsafe { &mut *ctx.vm };
    let handler = handler as usize;
    if let Some((value, empty)) = vm.completion_stack.pop() {
        vm.activation.completion = value;
        vm.activation.completion_is_empty = empty;
    }
    if let Some(position) = vm
        .ensure_cold()
        .pending_saves
        .iter()
        .position(|(key, _, _)| *key == handler)
    {
        let (_, saved_len, saved_top) = vm.ensure_cold().pending_saves.swap_remove(position);
        if vm.pending.len() > saved_len {
            vm.pending.truncate(saved_len);
        }
        if let Some(record) = saved_top
            && vm.pending.len() < saved_len
        {
            vm.pending.push(record);
        }
    }
    Value::Undefined.bits()
}

extern "C" fn core_completion_list_begin(ctx: *mut c_void) -> u64 {
    let ctx = unsafe { ctx_of(ctx) };
    let vm = unsafe { &mut *ctx.vm };
    let saved = (vm.activation.completion, vm.activation.completion_is_empty);
    vm.list_stack_mut().push(saved);
    vm.activation.completion = Value::Undefined;
    vm.activation.completion_is_empty = true;
    Value::Undefined.bits()
}

extern "C" fn core_completion_list_end(ctx: *mut c_void) -> u64 {
    let ctx = unsafe { ctx_of(ctx) };
    let vm = unsafe { &mut *ctx.vm };
    if let Some((value, empty)) = vm.list_stack_mut().pop()
        && vm.activation.completion_is_empty
    {
        vm.activation.completion = value;
        vm.activation.completion_is_empty = empty;
    }
    Value::Undefined.bits()
}

/// A callee resolved for the optimizing-tier inline pass
/// (`.notes/archive/perf/optimizing-tier-impl.md` I5c-2c-ii): its compiled body and the input
/// frame layout the splice binds.
pub struct ResolvedCallee {
    pub body: std::rc::Rc<CompiledBody>,
    pub arity: usize,
    pub this_slot: Option<usize>,
    /// Whether every identifier `body` reads resolves at the global environment
    /// from the callee's own `[[Environment]]` — the compile-time walk that lets
    /// a splice re-lower its `IdentLoad`s as env-independent global reads.
    pub globals_unshadowed: bool,
}

/// Resolve a call site's retained callee id through the agent on the
/// thread-local `with_agent` window — the window `Agent::run_script_mode` opens
/// around every run, so a JIT compile is always inside one. Returns `None`
/// outside an agent window or when the id no longer names a function with a
/// compiled body (a collected callee).
pub fn resolve_callee(id: u64) -> Option<ResolvedCallee> {
    let agent = crux::function::current_agent();
    if agent.is_null() {
        return None;
    }
    // SAFETY: `with_agent` guarantees a live `&mut Agent` for the duration of
    // the enclosing run, which is where every compile happens; this only reads.
    let agent = unsafe { &*(agent as *const crate::agent::Agent) };
    let (body, environment) = {
        let data = agent.ecma_function(&id)?;
        (data.ir.clone()?, data.environment)
    };
    let scope = body.scope.as_ref()?;
    // The callee's *own* chain is the one its ident reads resolve against, and
    // `CalleeEq` pins exactly this closure (a different box, hence a different
    // environment, fails the guard), so the verdict is stable for the code.
    let globals_unshadowed = body.ident_names.is_empty()
        || crate::ir::Vm::global_reads_are_unshadowed(environment, &body.ident_names);
    Some(ResolvedCallee {
        arity: scope.arity,
        this_slot: scope.this_slot,
        body,
        globals_unshadowed,
    })
}

/// The body's compiled-info pointer: the per-body fast cell when set (the
/// first successful lookup stores it; an eviction clears it, so a set
/// pointer is always valid), else a consult of the installed hook
/// (compiling on first use). `1` marks a known non-compilable body, so the
/// hook is not reconsulted. `in_flight` is forwarded to the cache — its
/// eviction policy must not free an entry a running frame holds. Returns
/// null when the body has no compiled code.
/// Record one entry into a compiled body, for the JIT cache's eviction policy
/// (see [`CompiledBody::jit_used`]). The cache never sees a warm call — a set
/// `jit_info` pointer short-circuits every consult — so the call path is the
/// only place that can say which bodies are still in use. The counter lives
/// in the body record, on the cache line the `jit_info` read has already
/// touched, and saturates rather than wrapping (the cache halves every
/// counter on each turnover, so saturation is not reachable in practice).
#[inline(always)]
fn note_body_use(body: &CompiledBody) {
    let used = body.jit_used.get();
    if used < u32::MAX {
        body.jit_used.set(used + 1);
    }
}

/// [`lookup_info`] with the debugger's rule in front of it: the gate every
/// caller that holds an `&Agent` uses.
///
/// §14.4 of `.notes/chromium-facade.md` states the rule: a stepping hook the
/// interpreter consults is skipped by every body compiled before the session,
/// so a session cannot filter afterwards; it has to prevent compilation. This is
/// the same reason V8 disables optimization under the debugger, and the rule
/// that makes the rest of the stepping protocol honest.
/// `SLAG_JIT_STATS`, read once: the tier-up consult path runs on every
/// interpreted call to a not-yet-compiled body, and ENVIRONMENT.md promises
/// each switch is read once at startup. 3 = deferred/compile lines, 2 = compile
/// lines only, anything else off (the original `level == "2" || level == "3"`
/// checks).
fn jit_stats_level() -> u8 {
    static LEVEL: std::sync::OnceLock<u8> = std::sync::OnceLock::new();
    *LEVEL.get_or_init(|| match std::env::var("SLAG_JIT_STATS").as_deref() {
        Ok("2") => 2,
        Ok("3") => 3,
        _ => 0,
    })
}

/// `JIT_DUMP_CLIF`, read once (the refusal paths are on the per-body consult
/// path; see `jit_stats_level`).
fn jit_dump_clif() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("JIT_DUMP_CLIF").is_ok())
}

pub(crate) fn lookup_info_for(
    agent: &crate::agent::Agent,
    hook: crate::jit::JitHook,
    ir: &std::rc::Rc<CompiledBody>,
    in_flight: bool,
) -> *const JitCompiledInfo {
    if agent.debug_attached.get() {
        if jit_dump_clif() {
            eprintln!("jit skip: debugger attached");
        }
        return std::ptr::null();
    }
    if crate::ir::core_jit_active() && agent.core_jit_hook.is_some() {
        return lookup_core_info_for(agent, ir, in_flight);
    }
    lookup_info(hook, ir, in_flight)
}

/// Whether a core body's fast pointer is known-not-compiled or still below
/// the work count at which admission should next be consulted. The common
/// interpreted call can return from the core-JIT entry paths without paying
/// the full lookup (stack-guard/leaf-generation bookkeeping, hook dispatch,
/// admission consult). A body not yet lowered (`core_body.get_ref()` is
/// `None`) is never deferred here — the lookup lowers it on first use.
#[inline]
pub(crate) fn core_jit_deferred(core: &crate::ir::CoreBody) -> bool {
    let known = core.jit_info.get();
    known == 1 || (known == 0 && core.jit_work() < core.jit_retry_work())
}

/// Shared core-JIT admission and lookup. A body below its work threshold is
/// deferred (fast pointer left `0`, never marked refused); an admitted body is
/// compiled by the cache and its pointer cached on the `CoreBody`. A null from
/// the cache is a sticky lift/lower/static-cap refusal (`jit_info = 1`).
fn core_jit_lookup_with(
    agent: &crate::agent::Agent,
    body: &CompiledBody,
    core: &std::rc::Rc<crate::ir::CoreBody>,
    in_flight: bool,
) -> *const JitCompiledInfo {
    let Some(hook) = agent.core_jit_hook else {
        return std::ptr::null();
    };
    let known = core.jit_info.get();
    if known > 1 {
        core.note_jit_use();
        return known as *const JitCompiledInfo;
    }
    if known == 1 {
        return std::ptr::null();
    }
    let work = core.jit_work();
    if work < core.jit_retry_work() {
        return std::ptr::null();
    }
    core.note_jit_consult();
    let (admitted, threshold) = core_jit_admitted_with_threshold(core);
    if !admitted {
        let retry = threshold.min(u64::from(u32::MAX)) as u32;
        core.set_jit_retry_work(retry);
        if core.note_jit_deferred() {
            record_core_jit_deferred();
        }
        if core_jit_detail_enabled() {
            eprintln!(
                "core-jit\tadmit-defer\tsite={}\tinsts={}\twork={}\tthreshold={}",
                body.body_site,
                core.code.len(),
                work,
                threshold
            );
        }
        return std::ptr::null();
    }
    if work < core.jit_budget_retry() {
        return std::ptr::null();
    }
    let est_ms = core_jit_estimate_compile_ms(core);
    if !core_jit_budget_allows(est_ms) {
        let advance = (work / 8).max(4_096);
        core.set_jit_budget_retry(work.saturating_add(advance));
        if core.note_jit_deferred() {
            record_core_jit_deferred();
        }
        record_core_jit_budget_declined();
        if core_jit_detail_enabled() {
            let spent_ms =
                CORE_JIT_COMPILE_NS.load(std::sync::atomic::Ordering::Relaxed) as f64 / 1e6;
            let allowed =
                (core_jit_elapsed_ms() + CORE_JIT_BUDGET_CREDIT_MS) * core_jit_budget_pct() / 100.0;
            eprintln!(
                "core-jit\tbudget\tdeclined\tsite={}\tinsts={}\twork={}\test={:.2}\telapsed={:.1}\tspent={:.2}\tallowed={:.2}",
                body.body_site,
                core.code.len(),
                work,
                est_ms,
                core_jit_elapsed_ms(),
                spent_ms,
                allowed
            );
        }
        return std::ptr::null();
    }
    core.set_jit_budget_retry(0);
    core.set_jit_retry_work(0);
    // SAFETY: `body` and `core` are live for the call; the cache clones the
    // `Rc<CoreBody>` (pinning the lowered program and its pools) and reads
    // `body` only while compiling.
    let ptr = unsafe {
        (hook.lookup_core)(
            hook.cache,
            core as *const std::rc::Rc<crate::ir::CoreBody> as *const c_void,
            body as *const CompiledBody as *const c_void,
            in_flight,
        )
    };
    if ptr.is_null() {
        core.jit_info.set(1);
        std::ptr::null()
    } else {
        core.jit_info.set(ptr as usize);
        core.note_jit_use();
        ptr as *const JitCompiledInfo
    }
}

/// Look up (and compile on first admitted use) the core-JIT entry for `ir`'s
/// lowered [`CoreBody`](crate::ir::CoreBody). Mirrors [`lookup_info`]'s per-body
/// fast pointer (`CoreBody::jit_info`: 0 unconsulted/deferred, 1 refused,
/// otherwise the live `JitCompiledInfo` pointer) so the leaf/certified call
/// lanes and the core-JIT runner share one compile and one cached entry.
pub(crate) fn lookup_core_info_for(
    agent: &crate::agent::Agent,
    ir: &std::rc::Rc<CompiledBody>,
    in_flight: bool,
) -> *const JitCompiledInfo {
    if agent.core_jit_hook.is_none() {
        return std::ptr::null();
    }
    // The hot path reads the cached CoreBody's fast pointer without cloning
    // the `Rc`: only the first compile needs the shared body.
    if let Some(core) = ir.core_body.get_ref() {
        let known = core.jit_info.get();
        if known > 1 {
            core.note_jit_use();
            return known as *const JitCompiledInfo;
        }
        if known == 1 {
            return std::ptr::null();
        }
        return core_jit_lookup_with(agent, ir, core, in_flight);
    }
    let core = crate::ir::core_body_for(ir);
    core_jit_lookup_with(agent, ir, &core, in_flight)
}

pub(crate) fn lookup_info(
    hook: crate::jit::JitHook,
    ir: &std::rc::Rc<CompiledBody>,
    in_flight: bool,
) -> *const JitCompiledInfo {
    let known = ir.jit_info.get();
    if known > 1 {
        note_body_use(ir);
        known as *const JitCompiledInfo
    } else if known == 0 {
        // The compile-size cap (Cut 92): a body this large is never compiled.
        // Compile cost is roughly linear in the step count, so a body above
        // the cap costs more to build than a pass over the workload repays;
        // the interpreter serves it, which is what the pre-`Unary` census did
        // for 111 of deno's biggest bodies anyway. The `1` mark is sticky
        // because the fact cannot change, and it is the same "known
        // non-compilable" state an unsupported step writes. An eviction
        // clears it, so a re-consult re-checks against the same constant.
        // A body with a self-tail-call is exempt: its iterations are unbounded
        // within ONE call (the step IS the interpreter's TCO loop, which
        // `body_has_loop` counts as a loop for the same reason), so the
        // compile amortizes inside a single call however large the body —
        // measured, the 65-argument vector self-jump of Cut 51/52 is well
        // above the cap and must compile (`installed_jit_runs_a_vector_self_
        // tail_call`).
        if ir.steps.len() > max_compile_steps() && !crate::ir::body_has_self_tail_call(&ir.steps) {
            // Observable through the same switch the emitter's refusals use
            // (`JIT_DUMP_CLIF`), so a census distinguishes "too large to
            // compile" from "a step the emitter cannot lower".
            if jit_dump_clif() {
                eprintln!("jit skip: body too large ({} steps)", ir.steps.len());
            }
            record_refused();
            ir.jit_info.set(1);
            return std::ptr::null();
        }
        // Tier-up: compile only after the interpreter has run the body long
        // enough for the compile to pay for itself. Two independent
        // evidences count. A consult contributes the body's straight-line
        // step count, so a frequently called small body promotes; every
        // interpreted loop back-edge contributes one more (`Vm::
        // note_loop_work`), so a body that runs a long loop inside a single
        // call promotes on its next call. Loop bodies used to compile on
        // their first consult, which made a program built from thousands of
        // short-lived loops pay a Cranelift compile for each.
        //
        // The one exception is a script/module top-level body with a loop: it
        // is entered once and runs the program's top-level loop, so it has no
        // second consult in which to earn a compile. It keeps the old
        // first-consult rule, which is bounded to one compile per script and
        // is what lets an interpreted top-level loop's call sites reach the
        // compiled lanes. A non-script first-consult loop body gets the same
        // treatment only while the bounded warm-up budget below remains.
        let entry_work = ir.steps.len().min(u32::MAX as usize) as u32;
        let first_consult = ir.jit_work.get() == 0 && ir.jit_calls.get() == 0;
        ir.jit_work
            .set(ir.jit_work.get().saturating_add(entry_work));
        let calls = ir.jit_calls.get();
        // A first-consult loop body may be the single-call shape above; spend
        // the bounded warm-up budget on it while any remains.
        let eager =
            first_consult && ir.has_loop && !ir.is_script && eager_compile_allowed(ir.steps.len());
        if !eager
            && !(ir.is_script && ir.has_loop)
            && ir.jit_work.get() < work_threshold_for(ir.steps.len())
        {
            if jit_stats_level() == 3 {
                use std::sync::atomic::{AtomicUsize, Ordering};
                static SEEN: AtomicUsize = AtomicUsize::new(0);
                if SEEN.fetch_add(1, Ordering::Relaxed) < 512 {
                    eprintln!(
                        "jit-defer site={} label={} steps={} work={} calls={} loop={} script={}",
                        ir.body_site,
                        crate::function::body_site_label(ir.body_site),
                        ir.steps.len(),
                        ir.jit_work.get(),
                        calls,
                        ir.has_loop,
                        ir.is_script
                    );
                }
            }
            ir.jit_calls.set(calls.saturating_add(1));
            return std::ptr::null();
        }
        // SAFETY: `hook.cache` is the installed cache and `ir` is alive for
        // the call.
        if matches!(jit_stats_level(), 2 | 3) {
            eprintln!(
                "jit-compile site={} label={} steps={} work={} calls={} loop={} script={}",
                ir.body_site,
                crate::function::body_site_label(ir.body_site),
                ir.steps.len(),
                ir.jit_work.get(),
                calls,
                ir.has_loop,
                ir.is_script
            );
        }
        let started = eager.then(std::time::Instant::now);
        let ptr = unsafe {
            (hook.lookup)(
                hook.cache,
                ir as *const std::rc::Rc<CompiledBody> as *const std::os::raw::c_void,
                in_flight,
            )
        };
        if let Some(started) = started {
            note_eager_compile(started.elapsed().as_nanos() as u64);
        }
        if ptr.is_null() {
            record_refused();
            ir.jit_info.set(1);
        } else {
            record_compiled();
            ir.jit_info.set(ptr as usize);
        }
        ptr as *const JitCompiledInfo
    } else {
        std::ptr::null()
    }
}

/// The general-path JIT run (the leaf path is `Vm::run_jit_leaf`): run
/// The outcome of a general-path JIT run (Cut 45): the caller
/// (`run_compiled_body`) either completes with the value, loops on the tail-
/// replaced body, or falls back to the interpreter.
pub(crate) enum JitRunOutcome {
    /// The body completed with this value.
    Value(Value),
    /// The machine code performed a tail-call frame replacement: the Vm's
    /// `tail_replaced` field holds the next body (its frame is already set
    /// up); the caller loops on it with the same Vm.
    TailReplaced,
    /// Cut 58: the compiled body suspended (a `yield`/`await`): the
    /// suspension payload plus the working region left on `vm.stack`
    /// (normalized to the bottom; `vm.ip` is set to the continuation) — the
    /// driver saves the Vm and resumes later via `run_jit_resume`.
    Suspended(crate::ir::Suspension),
    /// No hook installed or no compiled code — the interpreter runs the body.
    Interp,
}

/// Run `ir`'s compiled machine code for a body running on its own Vm — one
/// that may contain calls, since leaf bodies never do (`steps_are_leaf`
/// excludes every call step). The frame is `vm.frame` (the caller set it
/// up: params, `var`s, TDZ slots, this slot); the working area is a segment
/// of `vm.stack`. Returns `Interp` when no hook is installed or the body has
/// no compiled code — the caller falls back to the interpreter.
/// M10: the current realm's %Function.prototype.apply%/%call% intrinsic
/// bits for the compiled `CallApply` fast path's identity check. `(0, 0)`
/// when no realm is current or the intrinsic is not yet installed — the
/// machine code's check then never matches and the site falls back to the
/// `call_apply` slow path (always correct). The intrinsic functions are
/// installed once per realm at bootstrap and never reassigned, so the bits
/// stay valid for the whole run.
#[inline]
pub(crate) fn call_apply_intrinsic_bits(agent: &Agent) -> (u64, u64) {
    let Ok(realm) = agent.current_realm() else {
        return (0, 0);
    };
    (
        realm
            .intrinsics
            .apply_builtin()
            .map(|value| value.bits())
            .unwrap_or(0),
        realm
            .intrinsics
            .call_builtin()
            .map(|value| value.bits())
            .unwrap_or(0),
    )
}

/// The realm's %String.prototype% as a NaN-boxed `Value` word (0 when no realm
/// is current), the snapshot the compiled string member read keys its cell by.
/// See [`JitCallContext::string_prototype_bits`].
#[inline]
pub(crate) fn string_prototype_bits(agent: &Agent) -> u64 {
    agent
        .current_realm()
        .ok()
        .and_then(|realm| realm.intrinsics.string_prototype())
        .map(|value| value.bits())
        .unwrap_or(0)
}

/// A static all-zero intrinsic word array: the context pointer for a body with
/// no `CallIntrinsic` site (never dereferenced, but non-null).
static ZERO_INTRINSIC_BITS: [u64; INTRINSIC_COUNT] = [0; INTRINSIC_COUNT];

/// A pointer to the current realm's `intrinsic_bits` array (filled once per
/// realm), or the static zeros when no realm is current — the pointer the
/// compiled `CallIntrinsic` site dereferences at `kind as usize * 8`.
#[inline]
pub(crate) fn realm_intrinsic_bits_ptr(agent: &Agent) -> *const u64 {
    let Ok(realm) = agent.current_realm() else {
        return ZERO_INTRINSIC_BITS.as_ptr();
    };
    realm.intrinsics.intrinsic_bits_ptr()
}

/// C4a: the realm words a top-level JIT context snapshots once and nested
/// certified contexts inherit. The realm is invariant for the duration of a
/// top-level run, so resolving these at every nested call was redundant work.
#[derive(Clone, Copy)]
pub(crate) struct RealmSnapshot {
    pub realm_intrinsic_bits: *const u64,
    pub realm_apply_bits: u64,
    pub realm_call_bits: u64,
    pub realm_string_bits: u64,
}

impl RealmSnapshot {
    /// Resolve the running realm's intrinsic bits once. When no realm is
    /// current this preserves each field's existing fallback: `(0, 0)` apply
    /// bits, the static zero array for intrinsics, and `0` for the string
    /// prototype word.
    #[inline]
    pub(crate) fn capture(agent: &Agent) -> Self {
        let (realm_apply_bits, realm_call_bits) = call_apply_intrinsic_bits(agent);
        Self {
            realm_intrinsic_bits: realm_intrinsic_bits_ptr(agent),
            realm_apply_bits,
            realm_call_bits,
            realm_string_bits: string_prototype_bits(agent),
        }
    }
}

/// The static zeros pointer a context uses when the body has no
/// `CallIntrinsic` site (never dereferenced).
pub fn zero_intrinsic_bits_ptr() -> *const u64 {
    ZERO_INTRINSIC_BITS.as_ptr()
}

pub(crate) fn run_jit_body(
    agent: &mut Agent,
    vm: &mut Vm,
    ir: &std::rc::Rc<CompiledBody>,
    self_call_ok: bool,
) -> Result<JitRunOutcome, JsError> {
    init_deopt_probe_env();
    let Some(hook) = agent.jit_hook else {
        return Ok(JitRunOutcome::Interp);
    };
    let core_entry = crate::ir::core_jit_active() && agent.core_jit_hook.is_some();
    // Fast path for a deferred core body: the lookup below would return null
    // anyway, so skip the leaf-generation bump, stack guard and admission
    // consult on this interpreted call.
    if core_entry
        && let Some(core) = ir.core_body.get_ref()
        && core_jit_deferred(core)
    {
        return Ok(JitRunOutcome::Interp);
    }
    // The recursion guard (see `Vm::run_jit_leaf`): beyond the cap, fall
    // back to the interpreter. Each JIT activation is a native stack frame,
    // so the cap bounds native-stack use.
    if agent.jit_depth >= MAX_JIT_DEPTH {
        return Ok(JitRunOutcome::Interp);
    }
    // G15: a top-level run may start after a compile evicted code, freeing the
    // machine entries the agent's shared leaf-call record table still named
    // (records are keyed by callee identity, and the entry they hold would
    // dangle). Bump the code generation so this run re-probes rather than
    // jumping to a freed entry. A nested run shares the enclosing run's
    // generation: no eviction can happen while a frame is in flight.
    if agent.jit_depth == 0 {
        agent.leaf_gen = agent.leaf_gen.wrapping_add(1);
    }
    // The JIT side of the JS stack-exhaustion guard (the interpreter checks
    // in `run_inner`): refuse to start a compiled activation that would
    // descend into the reserved bottom margin, throwing a catchable
    // RangeError instead of overflowing the native stack.
    crate::stack::enter_js()?;
    let info_ptr = lookup_info_for(agent, hook, ir, agent.jit_depth > 0);
    if info_ptr.is_null() {
        return Ok(JitRunOutcome::Interp);
    }
    // The lowered core body's handler carrier is owned by the cached
    // `CoreBody` inside `ir`, which stays alive for the whole compiled call,
    // so the pointer needs no extra `Rc` clone on this hot path.
    let core_carrier_ptr = if core_entry {
        crate::ir::core_body_ref(ir).carrier.as_ref() as *const crate::ir::CompiledBody
    } else {
        std::ptr::null()
    };
    // SAFETY: the cache clears the per-body fast pointer on eviction, so a
    // pointer the caller just obtained (with no frame in flight to evict)
    // is into the cache's own live entry.
    let info = unsafe { &*info_ptr };
    // The value-stack side of the same guard (see `Vm::check_value_stack`).
    // The compiled working area is `info.stack_usage` (the optimizing tier's
    // GC-root spill slots included); the interpreter's `max_stack` is the
    // conservative estimate. Reserve the larger of the two so neither the
    // baseline nor the spilled optimizing body can overrun `vm.stack`.
    vm.check_value_stack(ir.max_stack.max(info.stack_usage))?;
    // SAFETY: `info.entry` is a code pointer the cache owns; a fn pointer
    // is pointer-sized, so the integer cast is exact.
    let entry: JitEntry = unsafe { std::mem::transmute(info.entry) };
    // The frame lives in `vm.frame` for a top-level run, or in a `vm.stack`
    // segment addressed by `leaf_frame_base` for a C3.2 nested interpreter
    // call (which carved the slots and installed the base); the working area
    // is a segment of `vm.stack` above it, which the run reserved to
    // `stack_cap` so a helper push cannot reallocate it under the baked region
    // pointer. The frame pointer is derived AFTER the working-region reserve:
    // the reserve may reallocate `vm.stack`, so a pointer taken before it could
    // dangle.
    let work_len = info.stack_usage + JIT_STACK_SLACK + JIT_INLINE_HEADROOM;
    // `SLAG_CALL_PHASES_SMALL` times the run of bodies at or below this many
    // steps only: a process-wide average mixes a harness's tiny loop with the
    // application's frame bodies, and neither number then means anything.
    let small = crate::function::phases::small_limit().is_some_and(|n| ir.steps.len() <= n);
    if small {
        crate::function::phases::count_small_call();
    }
    let _prep = if small {
        crate::function::phases::call_enter(crate::function::phases::BODY_PREP)
    } else {
        None
    };
    // C0a (mechanism 1): the working region is a segment of `vm.stack`, and
    // the stack is reserved to `stack_cap` here so no helper push during the
    // run can reallocate it — the baked region pointer stays valid, so the
    // compiled code needs no re-base.
    let work_base = vm.stack.len();
    vm.stack.resize(work_base + work_len, Value::Undefined);
    vm.stack
        .reserve(vm.stack_cap.saturating_sub(vm.stack.len()));
    // SAFETY: a current frame indexes a live `vm.stack` segment the nested call
    // carved below `work_base` (the reserve above pinned the backing
    // allocation); otherwise the legacy local-slot buffer is live on the Vm.
    let frame_ptr = vm.frame_ptr() as *mut c_void;
    let work_ptr = unsafe { vm.stack.as_mut_ptr().add(work_base) } as *mut c_void;
    // The live global for the compiled `LoadGlobal` fast path (resolved and
    // cached on this Vm; the machine code re-reads its id/generation in
    // place, so a mid-run mutation invalidates the value cells).
    let global = vm.global_object(agent)?;
    // A compiled `LoadIdent` hit serves the global-value cell for the name, and
    // that cell table is shared BY NAME across bodies — so the body's own reads
    // must be unshadowed, not merely "the chain is the global env" (a nested
    // body's wrapper could bind a name another body warmed the cell for).
    // `Vm::global_reads_are_unshadowed` walks the chain once for exactly the
    // names this body reads; a certified body adds no envs mid-run (no
    // `with`/`eval` in its own statements), so one walk at entry covers the run.
    let globals_unshadowed = {
        let current = agent.running_context()?.lexical_environment;
        globals_unshadowed_for(ir, current)
    };
    // M10/C4a: snapshot the realm once per top-level run (apply/call/intrinsic
    // words and %String.prototype%); nested certified contexts inherit these
    // instead of re-resolving the realm per call. A body with no apply/intrinsic
    // site still leaves the ctx fields at the identity-check-disabling values.
    let realm = RealmSnapshot::capture(agent);
    let (apply_builtin_bits, call_builtin_bits) = if ir.has_call_apply {
        (realm.realm_apply_bits, realm.realm_call_bits)
    } else {
        (0, 0)
    };
    let intrinsic_bits = if ir.has_call_intrinsic {
        realm.realm_intrinsic_bits
    } else {
        ZERO_INTRINSIC_BITS.as_ptr()
    };
    let lane_stats_on = lane_stats::on();
    let body_stats_on = body_stats::on();
    drop(_prep);
    let activation = vm.activation_ptr();
    let mut ctx = {
        let _p = if small {
            crate::function::phases::call_enter(crate::function::phases::BODY_CTX)
        } else {
            None
        };
        JitCallContext {
            pending: false,
            error: none_jit_error(),
            agent: agent as *mut Agent,
            vm: vm as *mut Vm,
            activation,
            global_object: global.as_ptr() as *mut c_void,
            global_value_cells: agent.roots.global_value_cell_base(),
            member_value_cells: agent.roots.member_value_cell_base(),
            computed_read_cells: agent.roots.computed_read_cell_base(),
            member_map_cells: agent.member_map_cells.as_ptr() as *mut c_void,
            member_chain_cells: agent.member_chain_cells.as_mut_ptr() as *mut c_void,
            member_chain_map_cells: agent.member_chain_map_cells.as_mut_ptr() as *mut c_void,
            globals_unshadowed,
            buf_end: (work_ptr as usize + work_len * std::mem::size_of::<Value>()) as *mut c_void,
            leaf_epoch: 0,
            leaf_records: agent.leaf_records.as_mut_ptr(),
            member_read_records: agent.member_read_records.as_mut_ptr(),
            member_store_records: agent.member_store_records.as_mut_ptr(),
            leaf_gen: agent.leaf_gen,
            body: std::rc::Rc::as_ptr(ir),
            carrier: core_carrier_ptr,
            tail: false,
            current_function: vm
                .activation
                .current_function
                .map(|value| value.bits())
                .unwrap_or(0),
            self_entry: if self_call_ok { info.entry as u64 } else { 0 },
            self_stack_usage: info.stack_usage as u64,
            self_inline_ok: self_call_ok && !info.deopts,
            apply_builtin_bits,
            call_builtin_bits,
            intrinsic_bits,
            string_prototype_bits: realm.realm_string_bits,
            dispatch_value: 0,
            suspension: None,
            suspend_sp: 0,
            global_bits: Value::Object(global).bits(),
            resume_kind: 0,
            resume_ip: 0,
            reg_resume: 0,
            resume_sp: 0,
            resume_value: 0,
            gc_ticks: JIT_GC_PROBE_INTERVAL,
            alloc_count: crux::heap::alloc_counter_ptr(),
            spec_step: u64::MAX,
            realm_intrinsic_bits: realm.realm_intrinsic_bits,
            realm_apply_bits: realm.realm_apply_bits,
            realm_call_bits: realm.realm_call_bits,
            realm_string_bits: realm.realm_string_bits,
            lane_stats_on,
            body_stats_on,
        }
    };
    // Register the vm (its trace covers `vm.frame` and `vm.stack`, which
    // carries the working region) for the call's duration: a helper can
    // allocate and trigger a collection, and a heap value only the region
    // references must survive until the JIT stores or returns it.
    agent.jit_depth += 1;
    let result = {
        let _p = if small {
            crate::function::phases::call_enter(crate::function::phases::BODY_ENTRY)
        } else {
            None
        };
        crate::ir::with_jit_run(vm, ir, || unsafe {
            (entry)(
                frame_ptr as *mut c_void,
                work_ptr,
                (&mut ctx as *mut JitCallContext) as *mut c_void,
            )
        })
    };
    agent.jit_depth -= 1;
    // C0a: release the working region back to the stack bottom. A tail-call
    // loop re-enters this `Vm` (the driver recalls `run_jit_body` on the same
    // Vm, so the region would otherwise accumulate across iterations).
    if ctx.pending {
        vm.stack.truncate(work_base);
        return Err(ctx.error.take().expect("a pending JIT error is present"));
    }
    if ctx.tail {
        // A nested activation's tail replacement re-carved the callee's frame
        // on `vm.stack` at the activation's preserve-floor (so a stack frame is
        // installed) and `reset_nested` already dropped the old frame and
        // working region; trimming to `work_base` (the OLD stack top) would cut
        // a wider new frame. A top-level replacement leaves the reset's legacy
        // argument prefix (or an empty stack) in place, so only trim an
        // argument-free legacy frame region.
        if vm.current_frame().is_none_or(|frame| frame.legacy)
            && vm.current_args_location() == crate::frame::FrameArgsLoc::None
        {
            vm.stack.truncate(work_base);
        }
        return Ok(JitRunOutcome::TailReplaced);
    }
    if result == DISPATCH_SUSPEND {
        // The machine code suspended: keep the live working region on
        // `vm.stack` so it stays traced with the Vm and `run_jit_resume`
        // re-derives its base — no copy into a side buffer. `vm.ip` was set by
        // the helper to the continuation step.
        let suspension = ctx
            .suspension
            .take()
            .expect("a DISPATCH_SUSPEND result carries a payload");
        let base = vm.stack.as_ptr() as usize + work_base * std::mem::size_of::<Value>();
        let depth = (ctx.suspend_sp as usize).saturating_sub(base) / std::mem::size_of::<Value>();
        normalize_suspended_stack(vm, work_base, depth);
        return Ok(JitRunOutcome::Suspended(suspension));
    }
    if result == DISPATCH_RESUME && core_entry {
        // A compiled core body deliberately transferred to the core
        // interpreter (a control transfer or op the interpreter owns).
        let base = vm.stack.as_ptr() as usize + work_base * std::mem::size_of::<Value>();
        let depth = (ctx.suspend_sp as usize).saturating_sub(base) / std::mem::size_of::<Value>();
        vm.stack.truncate(work_base + depth);
        vm.activation.core_deopt = true;
        return Ok(JitRunOutcome::Interp);
    }
    if result == DISPATCH_DEOPT {
        // Stage O: a compiled guard failed. The machine code already set
        // `vm.ip` to the step to resume at and `suspend_sp` to the live
        // working-region top. Rebuilding the operand stack from the region
        // (shifted to the bottom) leaves the interpreter exactly where the
        // guard was, and it re-executes that step from scratch.
        let base = vm.stack.as_ptr() as usize + work_base * std::mem::size_of::<Value>();
        let depth = (ctx.suspend_sp as usize).saturating_sub(base) / std::mem::size_of::<Value>();
        // The machine code mirrored the live operands at `work_base`, right
        // above the frame segment a nested certified call carved there. Drop the
        // slack above and leave the frame in place — `leaf_frame_base` addresses
        // it and `vm.start` re-runs the body through the interpreter. Shifting
        // the region to the stack bottom (the suspend shape) would destroy that
        // frame.
        vm.stack.truncate(work_base + depth);
        // A guard inside a fused register body also named the op its program
        // resumes at. Hand that to the interpreter: re-entering the step pops
        // the mirrored accumulator and continues the run from that op rather
        // than restarting the program (which would re-fire a getter or
        // re-apply a store).
        if core_entry {
            // The core tier's guard resumed at a core instruction index: mark
            // this activation so the driver stays on the core interpreter past
            // both the compiled entry and the shared register path, and retire
            // the speculated code for a guard-free rebuild.
            JIT_DEOPT_COUNT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            agent.note_jit_deopt();
            let core = crate::ir::core_body_ref(ir);
            core.note_deopt();
            vm.activation.core_deopt = true;
            if JIT_DEOPT_TRACE.load(std::sync::atomic::Ordering::Relaxed) {
                eprintln!(
                    "core-jit-deopt ip={} depth={} site={}",
                    vm.activation.ip, depth, ir.body_site
                );
            }
            return Ok(JitRunOutcome::Interp);
        }
        if ctx.reg_resume != 0 {
            vm.set_reg_resume((ctx.reg_resume - 1) as u32);
            ctx.reg_resume = 0;
        }
        JIT_DEOPT_COUNT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        agent.note_jit_deopt();
        // The speculation this guard carried was wrong for this body. Mark the
        // body and clear its fast pointer so the next consult rebuilds it with
        // the typer's read guards off (`opt::lift::lift`), keeping the remaining
        // iterations compiled instead of leaving them to the VM lane for the
        // rest of the run.
        ir.deopt_retries
            .set(ir.deopt_retries.get().saturating_add(1));
        ir.jit_info.set(0);
        // Rebuilds cost another whole compile: reset the tier-up work so the
        // body runs interpreted until it re-earns a compile, instead of
        // rebuilding on the very next consult after a failed speculation.
        ir.jit_work.set(0);
        ir.jit_calls.set(0);
        if JIT_DEOPT_TRACE.load(std::sync::atomic::Ordering::Relaxed) {
            eprintln!(
                "jit-deopt step={} depth={} caller_depth={} {}",
                vm.activation.ip,
                depth,
                agent.jit_depth,
                deopt_body_id(ir)
            );
        }
        return Ok(JitRunOutcome::Interp);
    }
    vm.stack.truncate(work_base);
    Ok(JitRunOutcome::Value(Value::from_bits(result)))
}

/// The outcome of a compiled core-JIT body run. The runtime uses this to
/// restore the Vm/stack exactly like the interpreter and to choose the next
/// execution route (completed value, replaced tail frame, core-interpreter
/// deopt resume, or no compiled entry at all).
pub(crate) enum CoreJitRun {
    /// The compiled body returned a value.
    Value(Value),
    /// The compiled body performed a proper tail call; `vm.tail_replaced`
    /// holds the replacement body the driver loops on.
    TailReplaced,
    /// A compiled core guard failed: `vm.stack` and `activation.ip` are
    /// restored for the core interpreter (`exec::run_core`).
    Deopt,
    /// A compiled core body deliberately transferred to the core interpreter
    /// at the restored `activation.ip` (a control transfer or op the core
    /// interpreter owns); `vm.stack` holds the mirrored live operands.
    Resume,
    /// The compiled core body suspended (`yield`/`await`); `vm.stack` holds the
    /// normalized live working region and `activation.ip` the core continuation.
    Suspended(crate::ir::Suspension),
    /// No hook/entry, or the body is already known non-compilable.
    NoEntry,
}

/// Run a lowered core body through the M4-A core-JIT tier when `SLAG_IR=core`
/// and `SLAG_CORE_JIT=1` are both active and the body has a compiled core
/// entry. Returns `Value` when the compiled body completed, `TailReplaced`
/// when it replaced the frame with a proper tail call, `Deopt` when a guard
/// resumed into the core interpreter, and `NoEntry` when there is no
/// hook/entry (the caller keeps the core interpreter / register path). `Err`
/// reports an error the compiled code raised through a helper (a TDZ check, a
/// coercing operator, ...). The caller owns the body's frame/layout, exactly
/// like `run_core`.
pub(crate) fn run_core_jit_body(
    agent: &mut Agent,
    vm: &mut Vm,
    body: &CompiledBody,
    core: &std::rc::Rc<crate::ir::CoreBody>,
) -> Result<CoreJitRun, JsError> {
    if agent.core_jit_hook.is_none() {
        return Ok(CoreJitRun::NoEntry);
    }
    if core_jit_deferred(core) {
        return Ok(CoreJitRun::NoEntry);
    }
    if agent.debug_attached.get() || agent.jit_depth >= MAX_JIT_DEPTH {
        return Ok(CoreJitRun::NoEntry);
    }
    if agent.jit_depth == 0 {
        agent.leaf_gen = agent.leaf_gen.wrapping_add(1);
    }
    let info_ptr = core_jit_lookup_with(agent, body, core, agent.jit_depth > 0);
    if info_ptr.is_null() {
        return Ok(CoreJitRun::NoEntry);
    }
    // Only a compiled entry needs the JIT side of the stack-exhaustion guard;
    // a deferred/refused body falls through to the interpreter's own check.
    crate::stack::enter_js()?;
    // SAFETY: the cache clears the `CoreBody` fast pointer before releasing an
    // evicted/retired entry and never evicts while a frame is in flight, so the
    // returned pointer into the cache's `Rc<Compiled>` stays live for the call.
    let info = unsafe { &*info_ptr };
    vm.check_value_stack(body.max_stack.max(info.stack_usage))?;
    // SAFETY: `info.entry` is a code pointer the cache owns; a function pointer
    // is pointer-sized, so the integer cast is exact.
    let entry: JitEntry = unsafe { std::mem::transmute(info.entry) };
    let global = vm.global_object(agent)?;
    // The core interpreter gates its global-cell fast path on BOTH
    // `env_constant` and the unshadowed-chain verdict, because its run-entry
    // flag can go stale when a body pushes envs mid-run. A compiled body can
    // only be shadowed mid-run by a dynamic scope (`with`, refused by the
    // lift) or a direct eval, so the shared compiled gate keeps the fast path
    // for lexical/per-iteration env bodies.
    let globals_unshadowed = {
        let current = agent.running_context()?.lexical_environment;
        globals_unshadowed_for(body, current)
    };
    let self_ok = body.self_call_eligible();
    let realm = RealmSnapshot::capture(agent);
    let (apply_builtin_bits, call_builtin_bits) = if body.has_call_apply {
        (realm.realm_apply_bits, realm.realm_call_bits)
    } else {
        (0, 0)
    };
    let intrinsic_bits = if body.has_call_intrinsic {
        realm.realm_intrinsic_bits
    } else {
        ZERO_INTRINSIC_BITS.as_ptr()
    };
    let lane_stats_on = lane_stats::on();
    let body_stats_on = body_stats::on();
    let work_len = info.stack_usage + JIT_STACK_SLACK + JIT_INLINE_HEADROOM;
    let work_base = vm.stack.len();
    vm.stack.resize(work_base + work_len, Value::Undefined);
    vm.stack
        .reserve(vm.stack_cap.saturating_sub(vm.stack.len()));
    // Derive the frame pointer after the reserve: the reserve can reallocate
    // `vm.stack`, and a carved frame addresses a segment of it.
    let frame_ptr = vm.frame_ptr() as *mut c_void;
    let work_ptr = unsafe { vm.stack.as_mut_ptr().add(work_base) } as *mut c_void;
    let activation = vm.activation_ptr();
    let mut ctx = JitCallContext {
        pending: false,
        error: none_jit_error(),
        agent: agent as *mut Agent,
        vm: vm as *mut Vm,
        activation,
        global_object: global.as_ptr() as *mut c_void,
        global_value_cells: agent.roots.global_value_cell_base(),
        member_value_cells: agent.roots.member_value_cell_base(),
        computed_read_cells: agent.roots.computed_read_cell_base(),
        member_map_cells: agent.member_map_cells.as_ptr() as *mut c_void,
        member_chain_cells: agent.member_chain_cells.as_mut_ptr() as *mut c_void,
        member_chain_map_cells: agent.member_chain_map_cells.as_mut_ptr() as *mut c_void,
        globals_unshadowed,
        buf_end: (work_ptr as usize + work_len * std::mem::size_of::<Value>()) as *mut c_void,
        leaf_epoch: 0,
        leaf_records: agent.leaf_records.as_mut_ptr(),
        member_read_records: agent.member_read_records.as_mut_ptr(),
        member_store_records: agent.member_store_records.as_mut_ptr(),
        leaf_gen: agent.leaf_gen,
        body: body as *const CompiledBody,
        carrier: core.carrier.as_ref() as *const crate::ir::CompiledBody,
        tail: false,
        current_function: vm
            .activation
            .current_function
            .map(|value| value.bits())
            .unwrap_or(0),
        self_entry: if self_ok { info.entry as u64 } else { 0 },
        self_stack_usage: info.stack_usage as u64,
        self_inline_ok: self_ok && !info.deopts,
        apply_builtin_bits,
        call_builtin_bits,
        intrinsic_bits,
        string_prototype_bits: realm.realm_string_bits,
        dispatch_value: 0,
        suspension: None,
        suspend_sp: 0,
        global_bits: Value::Object(global).bits(),
        resume_kind: 0,
        resume_ip: 0,
        reg_resume: 0,
        resume_sp: 0,
        resume_value: 0,
        gc_ticks: JIT_GC_PROBE_INTERVAL,
        alloc_count: crux::heap::alloc_counter_ptr(),
        spec_step: u64::MAX,
        realm_intrinsic_bits: realm.realm_intrinsic_bits,
        realm_apply_bits: realm.realm_apply_bits,
        realm_call_bits: realm.realm_call_bits,
        realm_string_bits: realm.realm_string_bits,
        lane_stats_on,
        body_stats_on,
    };
    agent.jit_depth += 1;
    let result = crate::ir::with_jit_run(vm, body, || unsafe {
        (entry)(
            frame_ptr,
            work_ptr,
            (&mut ctx as *mut JitCallContext) as *mut c_void,
        )
    });
    agent.jit_depth -= 1;
    if ctx.pending {
        vm.stack.truncate(work_base);
        return Err(ctx.error.take().expect("a pending JIT error is present"));
    }
    if ctx.tail {
        // A proper tail call replaced the frame: mirror `run_jit_body`'s
        // trimming condition and let the driver loop on `vm.tail_replaced`.
        if vm.current_frame().is_none_or(|frame| frame.legacy)
            && vm.current_args_location() == crate::frame::FrameArgsLoc::None
        {
            vm.stack.truncate(work_base);
        }
        return Ok(CoreJitRun::TailReplaced);
    }
    if result == DISPATCH_RESUME {
        // A compiled core body deliberately returned to the core interpreter:
        // `activation.ip` is already the core resume instruction and the live
        // operand stack was mirrored into the working region with `suspend_sp`
        // at its top. Restore `vm.stack` and let the caller run `exec::run_core`.
        let base = vm.stack.as_ptr() as usize + work_base * std::mem::size_of::<Value>();
        let depth = (ctx.suspend_sp as usize).saturating_sub(base) / std::mem::size_of::<Value>();
        vm.stack.truncate(work_base + depth);
        return Ok(CoreJitRun::Resume);
    }
    if result == DISPATCH_DEOPT {
        // A compiled core guard failed. The machine code wrote the core
        // instruction to resume at (`Imm::CoreResume` -> `Activation::ip`) and
        // mirrored the live operand stack into the working region, with
        // `suspend_sp` at its live top. Restore those operands onto `vm.stack`
        // at the working-region base and let the caller run `exec::run_core`,
        // which resumes at `activation.ip` (never into the Step interpreter).
        let base = vm.stack.as_ptr() as usize + work_base * std::mem::size_of::<Value>();
        let depth = (ctx.suspend_sp as usize).saturating_sub(base) / std::mem::size_of::<Value>();
        vm.stack.truncate(work_base + depth);
        JIT_DEOPT_COUNT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        agent.note_jit_deopt();
        core.note_deopt();
        vm.activation.core_deopt = true;
        if JIT_DEOPT_TRACE.load(std::sync::atomic::Ordering::Relaxed) {
            eprintln!(
                "core-jit-deopt ip={} depth={} site={}",
                vm.activation.ip, depth, body.body_site
            );
        }
        return Ok(CoreJitRun::Deopt);
    }
    if result == DISPATCH_SUSPEND {
        // Keep the live working region on `vm.stack`, normalized like the Step
        // JIT's suspension, so the driver can save the Vm and the core
        // interpreter can resume at the core continuation instruction.
        let suspension = ctx
            .suspension
            .take()
            .expect("a DISPATCH_SUSPEND result carries a payload");
        let base = vm.stack.as_ptr() as usize + work_base * std::mem::size_of::<Value>();
        let depth = (ctx.suspend_sp as usize).saturating_sub(base) / std::mem::size_of::<Value>();
        normalize_suspended_stack(vm, work_base, depth);
        return Ok(CoreJitRun::Suspended(suspension));
    }
    vm.stack.truncate(work_base);
    Ok(CoreJitRun::Value(Value::from_bits(result)))
}

/// The body-identity fields the deopt trace prints. A `CompiledBody` has no
/// name, so a storm is attributed by its shape: the step count, the frame size
/// and arity the scope analysis certified, and the binding names it recorded.
/// The names are sorted so two runs print the same line for the same body.
pub(crate) fn deopt_body_id(ir: &CompiledBody) -> String {
    match ir.scope.as_ref() {
        Some(scope) => {
            let mut names: Vec<String> = scope
                .slots
                .keys()
                .map(|id| crux::lookup(*id).to_string_lossy())
                .collect();
            names.sort_unstable();
            format!(
                "steps={} frame={} arity={} idents=[{}]",
                ir.steps.len(),
                scope.frame_size,
                scope.arity,
                names.join(",")
            )
        }
        None => format!("steps={} frame=- arity=- idents=[]", ir.steps.len()),
    }
}

/// Drive a certified resumable body (async function / generator) through
/// its compiled machine code from the START (Cut 58): loop on tail-call
/// frame replacements, convert the outcomes to the interpreter shape the
/// async/generator drivers match on, and fall back to `vm.start` when the
/// body has no compiled code.
/// Keep a suspended run's live state on `vm.stack`. A stack-carved frame (and
/// any recorded argument block below it) stays in place so its `Frame::args`
/// range and slot segment survive suspension; only the live working region is
/// kept, compacted to end at the frame. A legacy frame lives in `vm.frame`, so
/// its working region moves to the stack bottom as before.
fn normalize_suspended_stack(vm: &mut Vm, work_base: usize, depth: usize) {
    if let Some(frame) = vm.current_frame().filter(|frame| !frame.legacy) {
        let frame_end = frame.base as usize + frame.len as usize;
        debug_assert!(work_base >= frame_end);
        if work_base != frame_end {
            vm.stack
                .copy_within(work_base..work_base + depth, frame_end);
        }
        vm.stack.truncate(frame_end + depth);
    } else {
        vm.stack.copy_within(work_base..work_base + depth, 0);
        vm.stack.truncate(depth);
        vm.clear_legacy_call_args();
    }
}

pub(crate) fn run_jit_body_loop(
    agent: &mut Agent,
    vm: &mut Vm,
    ir: &mut std::rc::Rc<CompiledBody>,
) -> Result<crate::ir::VmOutcome, JsError> {
    loop {
        match run_jit_body(agent, vm, ir, false)? {
            JitRunOutcome::Value(value) => {
                return Ok(crate::ir::VmOutcome::Completed(
                    crate::flow::Completion::Return(value),
                ));
            }
            JitRunOutcome::TailReplaced => {
                *ir = vm
                    .tail_replaced
                    .take()
                    .expect("a tail replacement carries the next body");
            }
            JitRunOutcome::Suspended(suspension) => {
                return Ok(crate::ir::VmOutcome::Suspended(suspension));
            }
            JitRunOutcome::Interp => return vm.start(agent, ir),
        }
    }
}

/// Drive a certified resumable body's RESUME (Cut 58): re-derive the working
/// region left on `vm.stack` at the suspension, deliver the resume, and fall
/// back to the interpreter's `vm.run`/`vm.run_abrupt` (the abrupt-of-a-plain-
/// `yield`/`await` decision) when the body has no compiled code. A tail
/// replacement hands the rest of the run to `run_jit_body_loop` (the
/// replacement body starts fresh).
pub(crate) fn run_jit_resume_loop(
    agent: &mut Agent,
    vm: &mut Vm,
    ir: &mut std::rc::Rc<CompiledBody>,
    resume: crate::ir::Resume,
) -> Result<crate::ir::VmOutcome, JsError> {
    let suspended_at_delegate = crate::ir::suspended_at_yield_delegate(vm, ir);
    if crate::ir::core_jit_active() {
        // The core-JIT backend has no per-core-ip resume dispatch: a suspended
        // core body resumes in the core interpreter at the continuation core
        // instruction (the helper set `activation.ip`), keyed on the core
        // stream's delegate flag.
        return match &resume {
            crate::ir::Resume::Throw(_) | crate::ir::Resume::Return(_)
                if !suspended_at_delegate =>
            {
                vm.run_abrupt(agent, ir, resume)
            }
            _ => vm.run(agent, ir, resume),
        };
    }
    match run_jit_resume(agent, vm, ir, resume.clone(), suspended_at_delegate)? {
        JitRunOutcome::Value(value) => Ok(crate::ir::VmOutcome::Completed(
            crate::flow::Completion::Return(value),
        )),
        JitRunOutcome::TailReplaced => {
            *ir = vm
                .tail_replaced
                .take()
                .expect("a tail replacement carries the next body");
            // The replacement body runs from its own start (the tail
            // call consumed the resume and `tail_prepare_ordinary`
            // reset the Vm).
            run_jit_body_loop(agent, vm, ir)
        }
        JitRunOutcome::Suspended(suspension) => Ok(crate::ir::VmOutcome::Suspended(suspension)),
        JitRunOutcome::Interp => match &resume {
            crate::ir::Resume::Throw(_) | crate::ir::Resume::Return(_)
                if !suspended_at_delegate =>
            {
                vm.run_abrupt(agent, ir, resume)
            }
            _ => vm.run(agent, ir, resume),
        },
    }
}

/// Resume a suspended compiled body (Cut 58): re-derive the working region
/// left on `vm.stack` at the suspension, deliver the resume (a normal value
/// pushed on top; a throw/return routed through the control machinery by the
/// machine code's entry dispatch — or delivered to a `yield*` delegation's
/// resume step), and re-enter the machine code at the continuation step.
/// Returns `Interp` when the body has no compiled code — the caller falls back
/// to the interpreter's `vm.run`/`vm.run_abrupt`.
pub(crate) fn run_jit_resume(
    agent: &mut Agent,
    vm: &mut Vm,
    ir: &std::rc::Rc<CompiledBody>,
    resume: crate::ir::Resume,
    suspended_at_delegate: bool,
) -> Result<JitRunOutcome, JsError> {
    // A normal resume of a pending async-dispose continuation must go through
    // the interpreter's `Vm::run`, which drives the disposal; certified bodies
    // reject `using`, so this is a defensive gate only.
    if matches!(resume, crate::ir::Resume::Normal(_))
        && vm
            .cold()
            .is_some_and(|cold| cold.pending_disposal.is_some())
    {
        return Ok(JitRunOutcome::Interp);
    }
    let Some(hook) = agent.jit_hook else {
        return Ok(JitRunOutcome::Interp);
    };
    if agent.jit_depth >= MAX_JIT_DEPTH {
        return Ok(JitRunOutcome::Interp);
    }
    // G15: see `run_jit_body` — a resumed body is a fresh run, and its lookup
    // below may evict code a recorded entry named.
    if agent.jit_depth == 0 {
        agent.leaf_gen = agent.leaf_gen.wrapping_add(1);
    }
    let info_ptr = lookup_info_for(agent, hook, ir, agent.jit_depth > 0);
    if info_ptr.is_null() {
        return Ok(JitRunOutcome::Interp);
    }
    let info = unsafe { &*info_ptr };
    let entry: JitEntry = unsafe { std::mem::transmute(info.entry) };
    // The frame persists in its carved `vm.stack` segment (or the legacy
    // `vm.frame`), and the suspended working region sits above it, normalized
    // at the suspension, so the working base is derived from the live frame
    // (the end of its slot segment) — no side buffer to restore from. Extend
    // the region for the resume value and the machine code's own usage; the
    // entry block re-enters at `vm.ip`.
    let work_base = match vm.current_frame() {
        Some(frame) if !frame.legacy => frame.base as usize + frame.len as usize,
        _ => 0,
    };
    debug_assert!(vm.stack.len() >= work_base);
    let saved = vm.stack.len().saturating_sub(work_base);
    let work_len = saved + 1 + info.stack_usage + JIT_STACK_SLACK + JIT_INLINE_HEADROOM;
    // C0a (mechanism 1): the region is a segment of `vm.stack`, reserved to
    // `stack_cap` so it cannot reallocate mid-run (see `run_jit_body`).
    vm.stack.resize(work_base + work_len, Value::Undefined);
    vm.stack
        .reserve(vm.stack_cap.saturating_sub(vm.stack.len()));
    let work_ptr = unsafe { vm.stack.as_mut_ptr().add(work_base) } as *mut c_void;
    let frame_ptr: *mut Value = vm.frame_ptr();
    // An abrupt resume of a `yield*` delegation is delivered to the resume
    // step (spec 15.5.5): the value pushes and `resume_abrupt` carries the
    // kind (mirroring `vm.run`). A plain `yield`/`await` routes the abrupt
    // through the control machinery (mirroring `vm.run_abrupt`). The caller
    // already classified the suspension point.
    let (kind, resume_value, push) = match resume {
        crate::ir::Resume::Normal(value) => (0u8, value, true),
        crate::ir::Resume::Throw(value) if suspended_at_delegate => {
            vm.resume_abrupt = Some(crate::ir::ResumeAbrupt::Throw(value));
            (0, value, true)
        }
        crate::ir::Resume::Return(value) if suspended_at_delegate => {
            vm.resume_abrupt = Some(crate::ir::ResumeAbrupt::Return(value));
            (0, value, true)
        }
        crate::ir::Resume::Throw(value) => (1, value, false),
        crate::ir::Resume::Return(value) => (2, value, false),
    };
    // Cut 59: an abrupt resume of a `yield`/`await` inside a destructuring
    // pattern closes its iterators (spec 13.15.5.2 step 5 + 7.4.11,
    // mirroring `run_abrupt_inner` — a throwing `return` of a `return()`
    // resume replaces the completion with the close error).
    if kind == 1 {
        vm.close_destructures_abrupt(agent, false)?;
    } else if kind == 2 {
        vm.close_destructures_abrupt(agent, true)?;
    }
    let sp_offset = if push { saved + 1 } else { saved };
    if push {
        vm.stack[work_base + saved] = resume_value;
    }
    let global = vm.global_object(agent)?;
    // See `run_jit_body`: a `LoadIdent` hit serves the global-value cell, whose
    // table is shared by name across bodies, so the body's own reads must be
    // unshadowed (walked once here, for the names this body reads).
    let globals_unshadowed = {
        let current = agent.running_context()?.lexical_environment;
        globals_unshadowed_for(ir, current)
    };
    // M10/C4a: see `run_jit_body` — snapshot the realm once for the resumed
    // run; nested certified contexts inherit the same words.
    let realm = RealmSnapshot::capture(agent);
    let (apply_builtin_bits, call_builtin_bits) = if ir.has_call_apply {
        (realm.realm_apply_bits, realm.realm_call_bits)
    } else {
        (0, 0)
    };
    let intrinsic_bits = if ir.has_call_intrinsic {
        realm.realm_intrinsic_bits
    } else {
        ZERO_INTRINSIC_BITS.as_ptr()
    };
    let lane_stats_on = lane_stats::on();
    let body_stats_on = body_stats::on();
    let activation = vm.activation_ptr();
    let mut ctx = JitCallContext {
        pending: false,
        error: none_jit_error(),
        agent: agent as *mut Agent,
        vm: vm as *mut Vm,
        activation,
        global_object: global.as_ptr() as *mut c_void,
        global_value_cells: agent.roots.global_value_cell_base(),
        member_value_cells: agent.roots.member_value_cell_base(),
        computed_read_cells: agent.roots.computed_read_cell_base(),
        member_map_cells: agent.member_map_cells.as_ptr() as *mut c_void,
        member_chain_cells: agent.member_chain_cells.as_mut_ptr() as *mut c_void,
        member_chain_map_cells: agent.member_chain_map_cells.as_mut_ptr() as *mut c_void,
        globals_unshadowed,
        buf_end: (work_ptr as usize + work_len * std::mem::size_of::<Value>()) as *mut c_void,
        leaf_epoch: 0,
        leaf_records: agent.leaf_records.as_mut_ptr(),
        member_read_records: agent.member_read_records.as_mut_ptr(),
        member_store_records: agent.member_store_records.as_mut_ptr(),
        leaf_gen: agent.leaf_gen,
        body: std::rc::Rc::as_ptr(ir),
        carrier: std::ptr::null(),
        tail: false,
        current_function: vm
            .activation
            .current_function
            .map(|value| value.bits())
            .unwrap_or(0),
        self_entry: 0,
        self_stack_usage: 0,
        self_inline_ok: false,
        apply_builtin_bits,
        call_builtin_bits,
        intrinsic_bits,
        string_prototype_bits: realm.realm_string_bits,
        dispatch_value: 0,
        suspension: None,
        suspend_sp: 0,
        global_bits: Value::Object(global).bits(),
        resume_kind: kind,
        resume_ip: vm.activation.ip,
        reg_resume: 0,
        resume_sp: (work_ptr as usize + sp_offset * std::mem::size_of::<Value>()) as u64,
        resume_value: resume_value.bits(),
        gc_ticks: JIT_GC_PROBE_INTERVAL,
        alloc_count: crux::heap::alloc_counter_ptr(),
        spec_step: u64::MAX,
        realm_intrinsic_bits: realm.realm_intrinsic_bits,
        realm_apply_bits: realm.realm_apply_bits,
        realm_call_bits: realm.realm_call_bits,
        realm_string_bits: realm.realm_string_bits,
        lane_stats_on,
        body_stats_on,
    };
    agent.jit_depth += 1;
    let result = crate::ir::with_jit_run(vm, ir, || unsafe {
        (entry)(
            frame_ptr as *mut c_void,
            work_ptr,
            (&mut ctx as *mut JitCallContext) as *mut c_void,
        )
    });
    agent.jit_depth -= 1;
    // C0a: release the working region (see `run_jit_body`).
    if ctx.pending {
        vm.stack.truncate(work_base);
        return Err(ctx.error.take().expect("a pending JIT error is present"));
    }
    if ctx.tail {
        if vm.current_frame().is_none_or(|frame| frame.legacy)
            && vm.current_args_location() == crate::frame::FrameArgsLoc::None
        {
            vm.stack.truncate(work_base);
        }
        return Ok(JitRunOutcome::TailReplaced);
    }
    if result == DISPATCH_SUSPEND {
        // Keep the live region on `vm.stack` (see `run_jit_body`'s suspend
        // arm), so the next resume re-derives it from the frame.
        let suspension = ctx
            .suspension
            .take()
            .expect("a DISPATCH_SUSPEND result carries a payload");
        let base = vm.stack.as_ptr() as usize + work_base * std::mem::size_of::<Value>();
        let depth = (ctx.suspend_sp as usize).saturating_sub(base) / std::mem::size_of::<Value>();
        normalize_suspended_stack(vm, work_base, depth);
        return Ok(JitRunOutcome::Suspended(suspension));
    }
    vm.stack.truncate(work_base);
    Ok(JitRunOutcome::Value(Value::from_bits(result)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crux::handle::Handle;
    use crux::string::JsString;

    /// The compiled `EnterTry`/`Exit` fast paths read a `Vec`'s cursor fields
    /// (`VM_TRY_STACK_PTR_OFFSET`/`CAP_OFFSET`/`LEN_OFFSET`) from machine code.
    /// Those are private fields of `Vec`, so nothing else checks these offsets:
    /// a toolchain that lays `Vec` out differently must fail here rather than
    /// let a compiled body write a `TryFrame` through a misread pointer.
    #[test]
    fn vec_cursor_offsets_match_the_compiled_paths() {
        let mut frames: Vec<crate::ir::TryFrame> = Vec::with_capacity(7);
        let words = unsafe {
            std::slice::from_raw_parts(
                &frames as *const Vec<crate::ir::TryFrame> as *const usize,
                3,
            )
        };
        assert_eq!(
            words[VEC_CAP_OFFSET / std::mem::size_of::<usize>()],
            7,
            "capacity"
        );
        assert_eq!(
            words[VEC_PTR_OFFSET / std::mem::size_of::<usize>()],
            frames.as_ptr() as usize,
            "data pointer"
        );
        assert_eq!(
            words[VEC_LEN_OFFSET / std::mem::size_of::<usize>()],
            0,
            "length"
        );
        frames.push(crate::ir::TryFrame {
            handler: 3,
            saved_env: Handle::new(crate::env::EnvRecord::Declarative(
                crate::env::DeclarativeEnv::new(None),
            )),
            env_depth: 1,
            saved_strict: false,
        });
        let words = unsafe {
            std::slice::from_raw_parts(
                &frames as *const Vec<crate::ir::TryFrame> as *const usize,
                3,
            )
        };
        assert_eq!(
            words[VEC_LEN_OFFSET / std::mem::size_of::<usize>()],
            1,
            "length after push"
        );
    }

    fn scope_info(frame_size: usize) -> crate::ir::ScopeInfo {
        crate::ir::ScopeInfo {
            frame_size,
            arity: 0,
            slots: Default::default(),
            tdz_store: vec![false; frame_size],
            shadow_slots: Default::default(),
            shadowed_catch_params: Default::default(),
            context_names: Vec::new(),
            context_tdz: Vec::new(),
            context_const: Vec::new(),
            context_param: Vec::new(),
            context_slots: Default::default(),
            context_names_shared: std::cell::Cell::new(None),
            arguments_slot: None,
            arguments_formals: None,
            this_slot: None,
            captured_this: None,
            captured_arguments: None,
            captured_new_target: None,
            args_alias: false,
            captured_catch_params: Default::default(),
            annex_b: Vec::new(),
            statement_fns: Vec::new(),
        }
    }

    /// G14: the record's fill descriptor must describe the frame the probe
    /// actually fills — the `this` slot, strictness and the per-slot TDZ bits —
    /// and must clear `fill_ok` for a frame wider than the mask, where the
    /// compiled hit path falls back to the probe instead of mis-filling.
    #[test]
    fn leaf_fill_descriptor_matches_the_scope() {
        let mut scope = scope_info(3);
        scope.arity = 1;
        scope.tdz_store = vec![false, true, false];
        scope.this_slot = Some(2);
        let info = leaf_fill_info(&scope, false, 0x1234, 7, false);
        assert_eq!(info.entry, 0x1234);
        assert_eq!(info.stack_usage, 7);
        assert_eq!(info.frame_size, 3);
        assert_eq!(info.arity, 1);
        assert_eq!(info.this_slot, 2);
        assert_eq!(info.strict, 0);
        assert_eq!(info.tdz_mask, 1 << 1, "only slot 1 is lexical");
        assert_eq!(info.fill_ok, 1);
        assert_eq!(info.uses_env, 0);

        assert_eq!(leaf_fill_info(&scope, true, 0, 0, true).strict, 1);
        assert_eq!(
            leaf_fill_info(&scope, false, 0, 0, true).uses_env,
            1,
            "an env leaf must be recorded as such"
        );
        scope.this_slot = None;
        assert_eq!(
            leaf_fill_info(&scope, false, 0, 0, false).this_slot,
            NO_THIS_SLOT
        );

        let wide = scope_info(TDZ_MASK_SLOTS + 1);
        let info = leaf_fill_info(&wide, false, 0, 0, false);
        assert_eq!(
            info.fill_ok, 0,
            "a frame wider than the mask must fall back"
        );
        assert_eq!(info.tdz_mask, 0);
    }

    #[test]
    fn realm_snapshot_matches_the_per_site_reads() {
        let mut agent = Agent::new();
        // No realm current: every word keeps its existing fallback.
        let empty = RealmSnapshot::capture(&agent);
        assert_eq!(empty.realm_intrinsic_bits, ZERO_INTRINSIC_BITS.as_ptr());
        assert_eq!(empty.realm_apply_bits, 0);
        assert_eq!(empty.realm_call_bits, 0);
        assert_eq!(empty.realm_string_bits, 0);

        agent.initialize_host_defined_realm().unwrap();
        let snapshot = RealmSnapshot::capture(&agent);
        let (apply_bits, call_bits) = call_apply_intrinsic_bits(&agent);
        assert_eq!(snapshot.realm_apply_bits, apply_bits);
        assert_eq!(snapshot.realm_call_bits, call_bits);
        assert_eq!(
            snapshot.realm_intrinsic_bits,
            realm_intrinsic_bits_ptr(&agent)
        );
        assert_eq!(snapshot.realm_string_bits, string_prototype_bits(&agent));
        assert_ne!(
            snapshot.realm_string_bits, 0,
            "realm has %String.prototype%"
        );
    }

    #[test]
    fn the_slow_path_table_is_complete() {
        // Every helper is a real function pointer (the JIT bails on a None
        // helper, so a null here would silently drop bodies to the
        // interpreter).
        assert_ne!(JIT_SLOW_PATHS.binary_slow as usize, 0);
        assert_ne!(JIT_SLOW_PATHS.unary_slow as usize, 0);
        assert_ne!(JIT_SLOW_PATHS.concat_strings as usize, 0);
        assert_ne!(JIT_SLOW_PATHS.relational_slow as usize, 0);
        assert_ne!(JIT_SLOW_PATHS.update_value_slow as usize, 0);
        assert_ne!(JIT_SLOW_PATHS.update_value_slow_with_old as usize, 0);
        assert_ne!(JIT_SLOW_PATHS.to_boolean_slow as usize, 0);
        assert_ne!(JIT_SLOW_PATHS.tdz_error as usize, 0);
        assert_ne!(JIT_SLOW_PATHS.get_member_name as usize, 0);
        assert_ne!(JIT_SLOW_PATHS.get_member_computed as usize, 0);
        assert_ne!(JIT_SLOW_PATHS.set_member_name as usize, 0);
        assert_ne!(JIT_SLOW_PATHS.set_member_computed as usize, 0);
        assert_ne!(JIT_SLOW_PATHS.call_slow as usize, 0);
        assert_ne!(JIT_SLOW_PATHS.get_global as usize, 0);
        assert_ne!(JIT_SLOW_PATHS.set_global as usize, 0);
        assert_ne!(JIT_SLOW_PATHS.load_ident as usize, 0);
        assert_ne!(JIT_SLOW_PATHS.store_ident as usize, 0);
        assert_ne!(JIT_SLOW_PATHS.typeof_ident as usize, 0);
        assert_ne!(JIT_SLOW_PATHS.resolve_var_ident as usize, 0);
        assert_ne!(JIT_SLOW_PATHS.put_var_reference as usize, 0);
        assert_ne!(JIT_SLOW_PATHS.update_ident as usize, 0);
        assert_ne!(JIT_SLOW_PATHS.assign_member_name as usize, 0);
        assert_ne!(JIT_SLOW_PATHS.assign_member_computed as usize, 0);
        assert_ne!(JIT_SLOW_PATHS.fast_array_element_write as usize, 0);
        assert_ne!(JIT_SLOW_PATHS.set_member_slot as usize, 0);
        assert_ne!(JIT_SLOW_PATHS.load_context as usize, 0);
        assert_ne!(JIT_SLOW_PATHS.store_context as usize, 0);
        assert_ne!(JIT_SLOW_PATHS.init_context as usize, 0);
        assert_ne!(JIT_SLOW_PATHS.update_context as usize, 0);
        assert_ne!(JIT_SLOW_PATHS.load_per_iter as usize, 0);
        assert_ne!(JIT_SLOW_PATHS.store_per_iter as usize, 0);
        assert_ne!(JIT_SLOW_PATHS.update_per_iter as usize, 0);
        assert_ne!(JIT_SLOW_PATHS.get_var_reference as usize, 0);
        assert_ne!(JIT_SLOW_PATHS.update_var_reference as usize, 0);
        assert_ne!(JIT_SLOW_PATHS.put_var_reference_op as usize, 0);
        assert_ne!(JIT_SLOW_PATHS.pop_var_reference as usize, 0);
        assert_ne!(JIT_SLOW_PATHS.create_function as usize, 0);
        assert_ne!(JIT_SLOW_PATHS.create_arrow as usize, 0);
        assert_ne!(JIT_SLOW_PATHS.create_function_decl as usize, 0);
        assert_ne!(JIT_SLOW_PATHS.new_target as usize, 0);
        assert_ne!(JIT_SLOW_PATHS.regexp_literal as usize, 0);
        assert_ne!(JIT_SLOW_PATHS.tail_call as usize, 0);
        assert_ne!(JIT_SLOW_PATHS.args_base as usize, 0);
        assert_ne!(JIT_SLOW_PATHS.args_push as usize, 0);
        assert_ne!(JIT_SLOW_PATHS.args_spread as usize, 0);
        assert_ne!(JIT_SLOW_PATHS.call_vector as usize, 0);
        assert_ne!(JIT_SLOW_PATHS.construct as usize, 0);
        assert_ne!(JIT_SLOW_PATHS.tail_call_vector as usize, 0);
        assert_ne!(JIT_SLOW_PATHS.tail_call_self_vector as usize, 0);
        assert_ne!(JIT_SLOW_PATHS.array_begin as usize, 0);
        assert_ne!(JIT_SLOW_PATHS.array_element as usize, 0);
        assert_ne!(JIT_SLOW_PATHS.array_spread as usize, 0);
        assert_ne!(JIT_SLOW_PATHS.array_hole as usize, 0);
        assert_ne!(JIT_SLOW_PATHS.array_end as usize, 0);
        assert_ne!(JIT_SLOW_PATHS.array_fast as usize, 0);
        assert_ne!(JIT_SLOW_PATHS.object_begin as usize, 0);
        assert_ne!(JIT_SLOW_PATHS.object_fast as usize, 0);
        assert_ne!(JIT_SLOW_PATHS.object_init_name as usize, 0);
        assert_ne!(JIT_SLOW_PATHS.object_init_computed as usize, 0);
        assert_ne!(JIT_SLOW_PATHS.object_key_to_property_key as usize, 0);
        assert_ne!(JIT_SLOW_PATHS.object_method_name as usize, 0);
        assert_ne!(JIT_SLOW_PATHS.object_method_computed as usize, 0);
        assert_ne!(JIT_SLOW_PATHS.object_accessor_name as usize, 0);
        assert_ne!(JIT_SLOW_PATHS.object_accessor_computed as usize, 0);
        assert_ne!(JIT_SLOW_PATHS.object_spread as usize, 0);
        assert_ne!(JIT_SLOW_PATHS.push_str as usize, 0);
        assert_ne!(JIT_SLOW_PATHS.template_sub as usize, 0);
        assert_ne!(JIT_SLOW_PATHS.template_join as usize, 0);
        assert_ne!(JIT_SLOW_PATHS.push_const as usize, 0);
        assert_ne!(JIT_SLOW_PATHS.load_const as usize, 0);
        assert_ne!(JIT_SLOW_PATHS.create_arguments as usize, 0);
        assert_ne!(JIT_SLOW_PATHS.typeof_top as usize, 0);
        assert_ne!(JIT_SLOW_PATHS.typed_array_length as usize, 0);
        assert_ne!(JIT_SLOW_PATHS.get_super_base as usize, 0);
    }

    #[test]
    fn discriminant_tables_cover_the_enums() {
        assert_eq!(BINARY_OPS.len(), 22);
        assert_eq!(BINARY_OPS[BinaryOp::Add as usize], BinaryOp::Add);
        assert_eq!(BINARY_OPS[BinaryOp::In as usize], BinaryOp::In);
        assert_eq!(
            UPDATE_OPS[UpdateOp::Increment as usize],
            UpdateOp::Increment
        );
        assert_eq!(
            UPDATE_OPS[UpdateOp::Decrement as usize],
            UpdateOp::Decrement
        );
        assert_eq!(UNARY_OPS.len(), 7);
        assert_eq!(UNARY_OPS[UnaryOp::Plus as usize], UnaryOp::Plus);
        assert_eq!(UNARY_OPS[UnaryOp::BitNot as usize], UnaryOp::BitNot);
        assert_eq!(UNARY_OPS[UnaryOp::Not as usize], UnaryOp::Not);
        assert_eq!(ASSIGN_OPS.len(), 16);
        assert_eq!(ASSIGN_OPS[AssignOp::Assign as usize], AssignOp::Assign);
        assert_eq!(
            ASSIGN_OPS[AssignOp::AddAssign as usize],
            AssignOp::AddAssign
        );
        assert_eq!(
            ASSIGN_OPS[AssignOp::NullishAssign as usize],
            AssignOp::NullishAssign
        );
    }

    #[test]
    fn fast_array_element_write_stores_typed_array_elements() {
        // The JIT's inline store helper handles IntegerIndexed receivers
        // (previously only plain Arrays): a canonical Number index stores
        // through `typed_array_element_set`. Only primitive values are
        // accepted — an Object/Function value would run user code in the
        // coercion, which the helper must not do (0 falls back to the full
        // `assign_member_computed` helper that runs it on the VM).
        let mut agent = Agent::new();
        agent.initialize_host_defined_realm().unwrap();
        let ctx = std::ptr::null_mut();

        let number_array = agent.run_script("new Uint8Array(4)").unwrap();
        assert_eq!(
            fast_array_element_write(
                ctx,
                number_array.bits(),
                Value::Number(1.0).bits(),
                Value::Number(42.0).bits()
            ),
            1
        );
        let ValueKind::Object(number_obj) = number_array.kind() else {
            panic!("typed array is not an object");
        };
        let crux::object::ObjectKind::IntegerIndexed(slots) = &number_obj.kind else {
            panic!("not an IntegerIndexed object");
        };
        assert_eq!(
            number_obj.typed_array_element_get(slots, 1).unwrap(),
            Value::Number(42.0)
        );
        // A string value coerces through ToNumber without user code.
        assert_eq!(
            fast_array_element_write(
                ctx,
                number_array.bits(),
                Value::Number(2.0).bits(),
                Value::String(Handle::new(JsString::from_utf8("7"))).bits()
            ),
            1
        );
        assert_eq!(
            number_obj.typed_array_element_get(slots, 2).unwrap(),
            Value::Number(7.0)
        );
        // A BigInt on a Number array and an Object value fall back (the
        // fallback re-runs the coercion and throws/coerces on the VM).
        assert_eq!(
            fast_array_element_write(
                ctx,
                number_array.bits(),
                Value::Number(3.0).bits(),
                Value::BigInt(Handle::new(crux::BigInt::from(1u64))).bits()
            ),
            0
        );
        let object_value = agent.run_script("({})").unwrap();
        assert_eq!(
            fast_array_element_write(
                ctx,
                number_array.bits(),
                Value::Number(0.0).bits(),
                object_value.bits()
            ),
            0
        );
        // A BigInt array stores a BigInt value; a Number value falls back.
        let bigint_array = agent.run_script("new BigInt64Array(2)").unwrap();
        assert_eq!(
            fast_array_element_write(
                ctx,
                bigint_array.bits(),
                Value::Number(0.0).bits(),
                Value::BigInt(Handle::new(crux::BigInt::from(5u64))).bits()
            ),
            1
        );
        assert_eq!(
            fast_array_element_write(
                ctx,
                bigint_array.bits(),
                Value::Number(1.0).bits(),
                Value::Number(3.0).bits()
            ),
            0
        );
        // An out-of-bounds canonical index is a spec no-op that reports
        // success (10.4.7.6), matching `assign_computed_plain`.
        assert_eq!(
            fast_array_element_write(
                ctx,
                number_array.bits(),
                Value::Number(99.0).bits(),
                Value::Number(1.0).bits()
            ),
            1
        );
        // A non-integer / negative / non-Number key and a non-object
        // receiver still fall back.
        assert_eq!(
            fast_array_element_write(
                ctx,
                number_array.bits(),
                Value::Number(1.5).bits(),
                Value::Number(1.0).bits()
            ),
            0
        );
        assert_eq!(
            fast_array_element_write(
                ctx,
                number_array.bits(),
                Value::Number(-1.0).bits(),
                Value::Number(1.0).bits()
            ),
            0
        );
        assert_eq!(
            fast_array_element_write(
                ctx,
                Value::Number(1.0).bits(),
                Value::Number(0.0).bits(),
                Value::Number(1.0).bits()
            ),
            0
        );
    }

    #[test]
    fn typed_array_length_probe_serves_slots_or_the_sentinel() {
        // The compiled `GetMemberName`-with-length fast path: the helper
        // returns the slots length for an IntegerIndexed receiver and the
        // canonical-NaN sentinel for everything else (a length is never NaN,
        // so the machine code's equality test is exact). Pure — no ctx.
        let ctx = std::ptr::null_mut();
        let mut agent = Agent::new();
        agent.initialize_host_defined_realm().unwrap();

        let array = agent.run_script("new Uint8Array(7)").unwrap();
        assert_eq!(
            typed_array_length(ctx, array.bits()),
            Value::Number(7.0).bits()
        );
        // A subarray's length is its element count, not the buffer's.
        let sub = agent
            .run_script("new Uint8Array(new ArrayBuffer(16), 4, 3)")
            .unwrap();
        assert_eq!(
            typed_array_length(ctx, sub.bits()),
            Value::Number(3.0).bits()
        );
        // A detached view reads 0 (spec 25.2.3.1), matching the accessor.
        assert_eq!(
            typed_array_length(
                ctx,
                agent
                    .run_script("(function(){ var b = new ArrayBuffer(4); var t = new Uint8Array(b); b.transfer(); return t; })()")
                    .unwrap()
                    .bits()
            ),
            Value::Number(0.0).bits()
        );
        // Non-typed-array receivers miss to the sentinel (the fallback
        // `get_member_name` serves ordinary objects and strings).
        assert_eq!(
            typed_array_length(ctx, agent.run_script("({ length: 3 })").unwrap().bits()),
            TYPED_ARRAY_LENGTH_SENTINEL
        );
        assert_eq!(
            typed_array_length(
                ctx,
                Value::String(Handle::new(JsString::from_utf8("abc"))).bits()
            ),
            TYPED_ARRAY_LENGTH_SENTINEL
        );
        assert_eq!(
            typed_array_length(ctx, Value::Undefined.bits()),
            TYPED_ARRAY_LENGTH_SENTINEL
        );
    }

    /// A non-null info pointer (> 1 as usize — 1 is the sticky-unsupported
    /// sentinel); never dereferenced by these tests.
    const FAKE_INFO: usize = 0x1000;

    /// Separate counters per test: the tests run in parallel threads, so a
    /// shared static would leak one test's hook calls into the other's
    /// assertions.
    static FAKE_LOOKUP_CALLS: std::sync::atomic::AtomicUsize =
        std::sync::atomic::AtomicUsize::new(0);
    static FAKE_LOOP_LOOKUP_CALLS: std::sync::atomic::AtomicUsize =
        std::sync::atomic::AtomicUsize::new(0);
    static FAKE_CAP_LOOKUP_CALLS: std::sync::atomic::AtomicUsize =
        std::sync::atomic::AtomicUsize::new(0);
    static FAKE_EVICT_LOOKUP_CALLS: std::sync::atomic::AtomicUsize =
        std::sync::atomic::AtomicUsize::new(0);

    /// A fake cache lookup that always "compiles" (returns `FAKE_INFO`).
    unsafe extern "C" fn fake_lookup(
        _cache: *mut c_void,
        _body: *const c_void,
        _in_flight: bool,
    ) -> *const c_void {
        FAKE_LOOKUP_CALLS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        FAKE_INFO as *const c_void
    }

    unsafe extern "C" fn fake_loop_lookup(
        _cache: *mut c_void,
        _body: *const c_void,
        _in_flight: bool,
    ) -> *const c_void {
        FAKE_LOOP_LOOKUP_CALLS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        FAKE_INFO as *const c_void
    }

    unsafe extern "C" fn fake_cap_lookup(
        _cache: *mut c_void,
        _body: *const c_void,
        _in_flight: bool,
    ) -> *const c_void {
        FAKE_CAP_LOOKUP_CALLS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        FAKE_INFO as *const c_void
    }

    unsafe extern "C" fn fake_evict_lookup(
        _cache: *mut c_void,
        _body: *const c_void,
        _in_flight: bool,
    ) -> *const c_void {
        FAKE_EVICT_LOOKUP_CALLS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        FAKE_INFO as *const c_void
    }

    unsafe extern "C" fn fake_drop_cache(_cache: *mut c_void) {}

    fn fake_lookup_calls() -> usize {
        FAKE_LOOKUP_CALLS.load(std::sync::atomic::Ordering::Relaxed)
    }

    fn fake_cap_lookup_calls() -> usize {
        FAKE_CAP_LOOKUP_CALLS.load(std::sync::atomic::Ordering::Relaxed)
    }

    fn fake_evict_lookup_calls() -> usize {
        FAKE_EVICT_LOOKUP_CALLS.load(std::sync::atomic::Ordering::Relaxed)
    }

    fn make_body(steps: Vec<crate::ir::Step>, has_loop: bool) -> std::rc::Rc<CompiledBody> {
        let max_stack = crate::ir::max_stack_usage(&steps);
        std::rc::Rc::new(CompiledBody {
            steps,
            consts: Vec::new(),
            body_site: 0,
            handlers: Vec::new(),
            strict: false,
            script: std::cell::Cell::new(None),
            deopt_retries: std::cell::Cell::new(0),
            scope: None,
            env_constant: true,
            leaf: false,
            leaf_needs_env: false,
            leaf_uses_env: false,
            leaf_ops: None,
            reg_ops: None,
            script_globals: None,
            jit_info: std::cell::Cell::new(0),
            jit_calls: std::cell::Cell::new(0),
            jit_work: std::cell::Cell::new(0),
            jit_evictions: std::cell::Cell::new(0),
            jit_used: std::cell::Cell::new(0),
            ident_names: Vec::new(),
            has_loop,
            is_script: false,
            has_call_apply: false,
            has_call_intrinsic: false,
            has_direct_eval: false,
            max_stack,
            nested_gate: std::cell::Cell::new(None),
            construct_gate: std::cell::Cell::new(None),
            same_stack_gate: std::cell::Cell::new(None),
            certified_gate: std::cell::Cell::new(None),
            self_gate: std::cell::Cell::new(None),
            feedback: std::cell::RefCell::new(None),
            spec: std::cell::RefCell::new(None),
            respec: std::cell::Cell::new(0),
            respec_step: std::cell::Cell::new(u32::MAX),
            spec_budget: std::cell::Cell::new(u32::MAX),
            force_opt: std::cell::Cell::new(false),
            core_body: Default::default(),
        })
    }

    #[test]
    fn resolve_callee_is_none_outside_an_agent_window() {
        // A JIT compile runs inside `Agent::run_script_mode`'s `with_agent`
        // window; off that window (a bare test) there is no agent, so the
        // resolver declines rather than dereferencing a null pointer.
        assert!(resolve_callee(0).is_none());
    }

    #[test]
    fn a_warm_call_site_marks_its_body_for_one_rebuild() {
        // S7: the certified lane offers each call site's callee; the first one
        // to cross the threshold marks the body for exactly one recompile, and
        // the cell is per step, so a second step keeps counting. This is the
        // only test that moves the process-global switch, so it checks the
        // disabled path first.
        crate::feedback::force_inliner_wanted(false);
        let body = make_body(vec![crate::ir::Step::Return], false);
        for _ in 0..(crate::feedback::SPEC_REBUILD_HITS + 3) {
            assert!(!body.offer_spec_call(0, Value::Undefined));
        }
        assert_eq!(body.respec.get(), 0);
        assert!(
            body.spec.borrow().is_none(),
            "a disabled inliner allocates nothing"
        );
        crate::feedback::force_inliner_wanted(true);
        let body = make_body(
            vec![
                crate::ir::Step::Push(Value::Undefined),
                crate::ir::Step::Return,
            ],
            false,
        );
        let callee = Value::Undefined;
        let mut fired = 0;
        for _ in 0..(crate::feedback::SPEC_REBUILD_HITS + 3) {
            if body.offer_spec_call(0, callee) {
                fired += 1;
            }
        }
        assert_eq!(fired, 1, "one rebuild, then the body is frozen");
        assert_eq!(body.respec.get(), 1);
        assert!(!body.offer_spec_call(0, callee), "already re-specialized");
        assert!(!body.offer_spec_call(1, callee), "never a second rebuild");
        // A different identity at the same step is polymorphic: frozen, no
        // rebuild.
        let body = make_body(vec![crate::ir::Step::Return], false);
        let other = Value::Number(1.0);
        assert!(!body.offer_spec_call(0, callee));
        for _ in 0..(crate::feedback::SPEC_REBUILD_HITS + 3) {
            assert!(!body.offer_spec_call(0, other));
        }
        assert_eq!(body.respec.get(), 0, "a polymorphic site never rebuilds");
    }

    #[test]
    fn lookup_info_gates_straight_line_bodies_below_the_work_threshold() {
        // A straight-line body (`has_loop` false) runs interpreted until it
        // executes enough work. Repeated calls alone no longer promote it
        // early: `lookup_info` returns null without consulting the hook, and
        // the miss is not cached (`jit_info` stays 0) so every consult counts
        // work again. Once the work threshold is reached the next consult
        // compiles, and the set pointer then skips the hook.
        FAKE_LOOKUP_CALLS.store(0, std::sync::atomic::Ordering::Relaxed);
        let hook = JitHook {
            cache: std::ptr::null_mut(),
            lookup: fake_lookup,
            drop_cache: fake_drop_cache,
            helpers: &JIT_SLOW_PATHS as *const JitSlowPaths,
        };
        let body = make_body(vec![crate::ir::Step::Push(Value::Undefined)], false);
        let threshold = work_threshold_for(body.steps.len());
        for _ in 0..300 {
            assert!(lookup_info(hook, &body, false).is_null());
        }
        assert_eq!(body.jit_calls.get(), 300);
        assert_eq!(
            body.jit_info.get(),
            0,
            "below-threshold misses are not cached"
        );
        assert_eq!(
            fake_lookup_calls(),
            0,
            "the hook is not consulted below the threshold"
        );
        body.jit_work.set(threshold);
        let ptr = lookup_info(hook, &body, false);
        assert!(!ptr.is_null());
        assert_eq!(fake_lookup_calls(), 1);
        assert_eq!(body.jit_info.get(), FAKE_INFO);
        // A set pointer is returned directly; the hook is not re-consulted.
        let ptr2 = lookup_info(hook, &body, false);
        assert_eq!(ptr, ptr2);
        assert_eq!(fake_lookup_calls(), 1);
    }

    #[test]
    fn a_debug_session_refuses_compilation_and_cached_entries() {
        // §14.4 of `.notes/chromium-facade.md`: a stepping hook the interpreter
        // consults is skipped by code compiled before the session, so a session
        // prevents compilation instead of filtering after it.
        let agent = crate::agent::Agent::new();
        let hook = JitHook {
            cache: std::ptr::null_mut(),
            lookup: fake_loop_lookup,
            drop_cache: fake_drop_cache,
            helpers: &JIT_SLOW_PATHS as *const JitSlowPaths,
        };
        let body = make_body(vec![crate::ir::Step::Push(Value::Undefined)], true);
        body.jit_work.set(work_threshold());
        assert!(
            !lookup_info_for(&agent, hook, &body, false).is_null(),
            "a body compiles while no session is attached"
        );
        agent.set_debug_attached(true).unwrap();
        assert!(
            lookup_info_for(&agent, hook, &body, false).is_null(),
            "a session must not serve the entry compiled before it"
        );
        agent.set_debug_attached(false).unwrap();
        assert!(
            !lookup_info_for(&agent, hook, &body, false).is_null(),
            "the cached entry is served again once the session detaches"
        );
    }

    #[test]
    fn lookup_info_gates_loop_bodies_below_the_work_threshold() {
        // A loop body no longer bypasses tier-up: a body with a back edge but
        // only a few executed steps must stay interpreted, because a compile
        // costs more than the loop repays. Work, not shape, is the evidence.
        force_lazy_compilation_for_tests();
        FAKE_LOOP_LOOKUP_CALLS.store(0, std::sync::atomic::Ordering::Relaxed);
        let hook = JitHook {
            cache: std::ptr::null_mut(),
            lookup: fake_loop_lookup,
            drop_cache: fake_drop_cache,
            helpers: &JIT_SLOW_PATHS as *const JitSlowPaths,
        };
        let body = make_body(vec![crate::ir::Step::Push(Value::Undefined)], true);
        assert!(
            lookup_info(hook, &body, false).is_null(),
            "a short loop stays interpreted"
        );
        assert_eq!(body.jit_calls.get(), 1, "the consult is counted");
        assert_eq!(body.jit_work.get(), 1, "the entry's step work is counted");
        assert_eq!(
            FAKE_LOOP_LOOKUP_CALLS.load(std::sync::atomic::Ordering::Relaxed),
            0,
            "the hook is not consulted"
        );
        // Once the body has executed the work threshold it promotes, even
        // though its consult count is still one.
        body.jit_work.set(work_threshold());
        assert!(!lookup_info(hook, &body, false).is_null());
        assert_eq!(
            FAKE_LOOP_LOOKUP_CALLS.load(std::sync::atomic::Ordering::Relaxed),
            1,
            "the hot body compiles"
        );
    }

    #[test]
    fn a_declarative_global_read_warms_the_value_cell() {
        // A top-level `let`/`const` lives in the global env's DECLARATIVE
        // record; the cell records its binding-vector index (and the
        // `declarative` bit) so a `StoreIdent` can write it in place, and the
        // global env bumps the global object's generation on every
        // declarative mutation, which is exactly what the cell's validation
        // reads. The interpreter warms it here; the compiled `LoadIdent` probe
        // reads the same agent table.
        let mut agent = Agent::new();
        agent.initialize_host_defined_realm().unwrap();
        let name = crux::string::intern_utf8("K");
        let index = name as usize & (crate::ir::GLOBAL_CELLS - 1);
        agent
            .run_script("let K = 3; function read() { return K; } read();")
            .unwrap();
        let warmed = agent.roots.global_value_cells[index].get();
        assert_eq!(warmed.name, name, "the declarative read warmed the cell");
        assert_eq!(warmed.value.as_number(), Some(3.0));
        assert_eq!(
            warmed.declarative, 1,
            "the cell marks the binding as declarative"
        );
        assert_ne!(
            warmed.slot,
            u32::MAX,
            "a declarative cell carries the binding-vector index"
        );
        // A write to the binding must move the generation the cell captured, or
        // a compiled read would keep serving the pre-write value.
        agent.run_script("K = 4; read();").unwrap();
        let refreshed = agent.roots.global_value_cells[index].get();
        assert_eq!(
            refreshed.value.as_number(),
            Some(4.0),
            "the post-write read re-warmed the cell"
        );
        assert_ne!(
            refreshed.generation, warmed.generation,
            "the declarative write bumped the generation"
        );
    }

    #[test]
    fn global_reads_are_unshadowed_checks_each_name_against_the_chain() {
        use crate::env::{
            new_declarative_environment, new_global_environment, new_object_environment,
        };
        let object = crux::object::JsObject::ordinary_object_create(None);
        let global = new_global_environment(object, object);
        let x = crux::string::intern_utf8("x");
        let y = crux::string::intern_utf8("y");
        // The bare global record cannot shadow a read, and a body that reads no
        // global through the chain has nothing to admit.
        assert!(Vm::global_reads_are_unshadowed(global, &[x]));
        assert!(!Vm::global_reads_are_unshadowed(global, &[]));
        // A wrapper binding the name blocks THAT name's read, not another's.
        // (A declared enclosing binding is compiled as a CAPTURE — a context
        // slot — rather than a `LoadIdent`, so this shape does not actually
        // reach the probe; the walk is exercised here for the mechanism, and
        // the reachable shadow is a DYNAMIC one: an eval-injected `var`, or a
        // `with` object's property.)
        let wrapper = new_declarative_environment(Some(global));
        wrapper
            .create_mutable_binding(&crux::lookup(x), false)
            .unwrap();
        wrapper
            .initialize_binding(&crux::lookup(x), Value::Number(2.0))
            .unwrap();
        assert!(!Vm::global_reads_are_unshadowed(wrapper, &[x]));
        assert!(Vm::global_reads_are_unshadowed(wrapper, &[y]));
        assert!(!Vm::global_reads_are_unshadowed(wrapper, &[x, y]));
        // A `with` scope is refused even when it does not bind the name: its
        // object can gain the property later without moving the global's
        // generation, which is all the cell's validation reads.
        let with_object = crux::object::JsObject::ordinary_object_create(None);
        let with_env = new_object_environment(with_object, true, Some(wrapper));
        assert!(!Vm::global_reads_are_unshadowed(with_env, &[y]));
        // A chain that never reaches a global record is refused too.
        let detached = new_declarative_environment(None);
        assert!(!Vm::global_reads_are_unshadowed(detached, &[y]));
    }

    #[test]
    fn a_nested_global_read_warms_the_value_cell() {
        // A helper nested in another function is not on the bare global record,
        // but its chain cannot shadow the name it reads as a global — so the
        // gate has to admit it and the read has to warm the cell (it used to be
        // refused for every nested body, at a resolve per read).
        let mut agent = Agent::new();
        agent.initialize_host_defined_realm().unwrap();
        let name = crux::string::intern_utf8("Math");
        let index = name as usize & (crate::ir::GLOBAL_CELLS - 1);
        let value = agent
            .run_script(
                "function outer() { \
                   function inner() { var s = 0; \
                     for (var i = 0; i < 4; i++) { s += Math.PI; } \
                     return s; } \
                   return inner(); } \
                 outer();",
            )
            .unwrap();
        assert!(value.as_number().is_some(), "the nested loop ran");
        let cell = agent.roots.global_value_cells[index].get();
        assert_eq!(
            cell.name, name,
            "the nested read warmed the global-value cell"
        );
        assert_ne!(
            cell.slot,
            u32::MAX,
            "`Math` is an object-record binding, so the cell carries its slot"
        );
    }

    #[test]
    fn lookup_info_refuses_bodies_above_the_compile_size_cap() {
        // Cut 92: a body above the size cap is never compiled, whatever its
        // shape — a compile costs roughly linear in the step count, so a body
        // this large is not repaid by a pass over the workload. The refusal is
        // sticky (the same "known non-compilable" state an unsupported step
        // writes), so the hook is never consulted and the threshold count is
        // not spent.
        FAKE_CAP_LOOKUP_CALLS.store(0, std::sync::atomic::Ordering::Relaxed);
        let hook = JitHook {
            cache: std::ptr::null_mut(),
            lookup: fake_cap_lookup,
            drop_cache: fake_drop_cache,
            helpers: &JIT_SLOW_PATHS as *const JitSlowPaths,
        };
        let over = make_body(
            vec![crate::ir::Step::Push(Value::Undefined); JIT_MAX_COMPILE_STEPS + 1],
            true,
        );
        assert!(lookup_info(hook, &over, false).is_null());
        assert_eq!(over.jit_info.get(), 1, "the refusal is sticky");
        assert_eq!(over.jit_calls.get(), 0, "the threshold count is not spent");
        assert_eq!(
            fake_cap_lookup_calls(),
            0,
            "an oversized body never reaches the hook"
        );
        // A repeated consult stays refused through the sticky mark.
        assert!(lookup_info(hook, &over, false).is_null());
        assert_eq!(fake_cap_lookup_calls(), 0);
        // A body exactly at the cap compiles as usual once it has earned the
        // tier-up (the size test is about the cap, not the work gate).
        let at_cap = make_body(
            vec![crate::ir::Step::Push(Value::Undefined); JIT_MAX_COMPILE_STEPS],
            true,
        );
        at_cap.jit_work.set(work_threshold_for(at_cap.steps.len()));
        assert!(!lookup_info(hook, &at_cap, false).is_null());
        assert_eq!(fake_cap_lookup_calls(), 1);
        // A body with a self-tail-call is exempt whatever its size: its
        // per-call iterations are unbounded, so its compile always amortizes
        // inside one call. Without the exemption the 65-argument vector
        // self-jump (`installed_jit_runs_a_vector_self_tail_call`) lands on
        // the interpreter and the compiled-chain contract is lost.
        let mut oversized_tail_call =
            vec![crate::ir::Step::Push(Value::Undefined); JIT_MAX_COMPILE_STEPS + 1];
        oversized_tail_call.push(crate::ir::Step::TailCallSelf { argc: 1 });
        let tail_call = make_body(oversized_tail_call, true);
        tail_call
            .jit_work
            .set(work_threshold_for(tail_call.steps.len()));
        assert!(!lookup_info(hook, &tail_call, false).is_null());
        assert_eq!(fake_cap_lookup_calls(), 2);
    }

    #[test]
    fn lookup_info_waits_for_the_threshold_after_an_eviction() {
        // A body evicted from the cache does not recompile on its next call
        // however hot it is — it waits for the threshold again, which is what
        // keeps a once-per-frame body from paying a compile per frame. A loop
        // body bypasses the threshold only until it has been evicted once.
        // `fake_evict_lookup` and its own counter: the parallel
        // `..._gates_loop_bodies_below_the_work_threshold` test asserts an
        // absolute count on the shared `FAKE_LOOP_LOOKUP_CALLS`, so the two
        // could not share it.
        force_lazy_compilation_for_tests();
        FAKE_EVICT_LOOKUP_CALLS.store(0, std::sync::atomic::Ordering::Relaxed);
        let hook = JitHook {
            cache: std::ptr::null_mut(),
            lookup: fake_evict_lookup,
            drop_cache: fake_drop_cache,
            helpers: &JIT_SLOW_PATHS as *const JitSlowPaths,
        };
        let body = make_body(vec![crate::ir::Step::Push(Value::Undefined)], true);
        body.jit_work.set(work_threshold());
        assert!(
            !lookup_info(hook, &body, false).is_null(),
            "a body that has executed enough work compiles"
        );
        // The cache's eviction: fast pointer cleared, eviction counted, the
        // consult count restarted, and the work counter cleared (a body that
        // kept its work would immediately recompile, the eviction thrash the
        // reset exists to prevent).
        body.jit_info.set(0);
        body.jit_evictions.set(1);
        body.jit_calls.set(0);
        body.jit_work.set(0);
        let consulted = fake_evict_lookup_calls();
        for _ in 0..300 {
            assert!(lookup_info(hook, &body, false).is_null());
        }
        assert_eq!(
            fake_evict_lookup_calls(),
            consulted,
            "an evicted loop body waits for the work threshold"
        );
        body.jit_work.set(work_threshold_for(body.steps.len()));
        assert!(
            !lookup_info(hook, &body, false).is_null(),
            "re-earning the work threshold recompiles it"
        );
        assert_eq!(fake_evict_lookup_calls(), consulted + 1);
    }

    fn warm_map_cell(
        agent: &mut Agent,
        obj: &Handle<crux::object::JsObject>,
        key: &crux::PropertyKey,
    ) {
        let map = obj.map.get().expect("the object keeps its map");
        let name = match key {
            crux::PropertyKey::String(atom) => *atom,
            _ => panic!("test keys are string atoms"),
        };
        let ordinal = map.find_ordinal(key).expect("the map describes the key");
        let (_, slot, attrs) = map.descriptor_at(ordinal).expect("the descriptor");
        let index = ((map.id() as usize) ^ (name as usize)) & (MEMBER_CELLS - 1);
        agent.member_map_cells[index] = crate::ir::MemberMapCell {
            map_id: map.id(),
            name,
            slot,
            clean: 0,
            proto_id: 0,
            proto_gen: 0,
            writable: u32::from(attrs.writable()),
            count: map.descriptor_count() as u32,
        };
    }

    #[test]
    fn pinned_store_serves_deferred_inline_and_slot_value_fields() {
        let mut agent = Agent::new();
        let mut roots = crux::heap::RootScope::new();
        let obj = crux::object::JsObject::ordinary_object_create(None);
        roots.root_box(obj);
        let keys = ["a", "b", "c", "d", "e", "f", "g", "h"];
        let mut props = Vec::new();
        for key in keys {
            let property = crux::PropertyKey::from_utf8(key);
            assert!(obj.fresh_data_define(&property, Value::Number(0.0)));
            props.push(property);
        }
        assert!(obj.props_deferred.get(), "the receiver stays vector-free");
        let map = obj.map.get().expect("the object keeps its map");
        let overflow_ordinal = map.find_ordinal(&props[7]).expect("h is described");
        assert_eq!(
            map.descriptor_at(overflow_ordinal).map(|(_, slot, _)| slot),
            Some(crux::object::INLINE_FIELDS),
            "h occupies the first slot-value slot"
        );

        // Inline field (slot 0).
        let inline = &props[0];
        let inline_name = match inline {
            crux::PropertyKey::String(atom) => *atom,
            _ => panic!("string key"),
        };
        warm_map_cell(&mut agent, &obj, inline);
        let generation = obj.generation();
        assert!(store_pinned_slot(
            &mut agent,
            &obj,
            inline_name,
            inline,
            Value::Number(1.0)
        ));
        assert_eq!(obj.map_get(inline), Some(Value::Number(1.0)));
        assert_eq!(obj.generation(), generation, "no bump on a value write");
        assert!(obj.props_deferred.get(), "inline store kept deferred");
        assert!(obj.map.get().is_some(), "inline store kept the map");

        // Slot-value field (slot 7, at/above INLINE_FIELDS).
        let overflow = &props[7];
        let overflow_name = match overflow {
            crux::PropertyKey::String(atom) => *atom,
            _ => panic!("string key"),
        };
        warm_map_cell(&mut agent, &obj, overflow);
        assert!(store_pinned_slot(
            &mut agent,
            &obj,
            overflow_name,
            overflow,
            Value::Number(2.0)
        ));
        assert_eq!(obj.map_get(overflow), Some(Value::Number(2.0)));
        assert!(obj.props_deferred.get(), "slot-value store kept deferred");
        assert!(obj.map.get().is_some(), "slot-value store kept the map");

        // A constructor-presize hole declines and writes nothing.
        let map = crux::map::Map::new_empty(None);
        let mut map = map;
        let x = crux::PropertyKey::from_utf8("x");
        let y = crux::PropertyKey::from_utf8("y");
        let m1 = map
            .get_or_create_child(x.clone(), crux::map::MapAttrs::new(true, true, true))
            .unwrap();
        let mut m1 = m1;
        let m2 = m1
            .get_or_create_child(y.clone(), crux::map::MapAttrs::new(true, true, true))
            .unwrap();
        let hole_obj = crux::object::JsObject::ordinary_object_create_with_map(None, m2);
        roots.root_box(hole_obj);
        assert!(hole_obj.fresh_data_define(&y, Value::Number(9.0)));
        assert!(hole_obj.props_deferred.get());
        warm_map_cell(&mut agent, &hole_obj, &x);
        let x_name = match &x {
            crux::PropertyKey::String(atom) => *atom,
            _ => panic!("string key"),
        };
        assert!(
            !store_pinned_slot(&mut agent, &hole_obj, x_name, &x, Value::Number(7.0)),
            "a hole is absent, so the store is a define"
        );
        assert_eq!(hole_obj.map_get(&x), None);
        assert_eq!(hole_obj.get_key(&x).unwrap(), Value::Undefined);
        assert!(
            hole_obj.props_deferred.get(),
            "declined store kept deferred"
        );

        // A non-writable descriptor declines even when the shape cell claims
        // writable (the map attrs are the backstop).
        let ro_obj = crux::object::JsObject::ordinary_object_create(None);
        roots.root_box(ro_obj);
        let ro = crux::PropertyKey::from_utf8("ro");
        assert!(ro_obj.fresh_data_define_attrs(&ro, Value::Number(5.0), false, true, true));
        assert!(ro_obj.props_deferred.get());
        let ro_name = match &ro {
            crux::PropertyKey::String(atom) => *atom,
            _ => panic!("string key"),
        };
        let map = ro_obj.map.get().expect("ro map");
        let index = ((map.id() as usize) ^ (ro_name as usize)) & (MEMBER_CELLS - 1);
        agent.member_map_cells[index] = crate::ir::MemberMapCell {
            map_id: map.id(),
            name: ro_name,
            slot: 0,
            clean: 0,
            proto_id: 0,
            proto_gen: 0,
            writable: 1,
            count: map.descriptor_count() as u32,
        };
        assert!(!store_pinned_slot(
            &mut agent,
            &ro_obj,
            ro_name,
            &ro,
            Value::Number(6.0)
        ));
        assert_eq!(ro_obj.map_get(&ro), Some(Value::Number(5.0)));
        assert!(
            ro_obj.props_deferred.get(),
            "non-writable store kept deferred"
        );
    }

    #[test]
    fn body_has_loop_detects_back_edges_and_fused_loop_shapes() {
        use crate::ir::Step;
        // A forward jump is not a loop.
        assert!(!crate::ir::body_has_loop(&[
            Step::Push(Value::Undefined),
            Step::Jump(1)
        ]));
        // A jump to an earlier step is a back edge.
        assert!(crate::ir::body_has_loop(&[
            Step::Push(Value::Undefined),
            Step::Jump(0)
        ]));
        // The fused loop head and the register body are implicit loops.
        assert!(crate::ir::body_has_loop(&[Step::FastLoopHead {
            var: crate::ir::FastLoopVar::Counter,
            op: BinaryOp::Add,
            limit: crate::ir::RelLimit::Imm(0.0),
            inc: UpdateOp::Increment,
            body_start: 0,
            after: 0,
        }]));
        assert!(crate::ir::body_has_loop(&[Step::RunRegBody {
            ops: Box::new([])
        }]));
        // A self-tail-call re-enters the body's own entry (the interpreter's
        // TCO loop never re-consults the JIT), so it is a loop too.
        assert!(crate::ir::body_has_loop(&[Step::TailCallSelf { argc: 1 }]));
    }

    #[test]
    fn core_jit_cost_estimate_scales_with_units_and_budget_caps_spend() {
        let small = core_jit_estimate_ms(100, 0.25);
        let large = core_jit_estimate_ms(1_000, 0.25);
        assert!(
            large > small,
            "compile estimate must grow with body cost units"
        );
        assert!(
            core_jit_estimate_ms(1_000, 0.5) > core_jit_estimate_ms(1_000, 0.25),
            "the adaptive feedback rate must scale the estimate"
        );
        assert!(
            core_jit_budget_fits(1_000.0, 10.0, 20.0, 4.0),
            "4% of 1s allows 30ms of compile spend"
        );
        assert!(
            !core_jit_budget_fits(1_000.0, 30.0, 20.0, 4.0),
            "a compile that would push spend over 4% is deferred"
        );
        assert!(
            core_jit_budget_fits(1_000.0, 900.0, 900.0, 0.0),
            "pct=0 disables the budget"
        );
    }
}
