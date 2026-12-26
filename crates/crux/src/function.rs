//! Function objects (spec 10.2): callable and constructible values.
//!
//! Phase 5 gives functions the object machinery of ch. 10: an embedded
//! ordinary object holding `length`/`name`/`prototype` and any other own
//! properties, a [[Call]]/[[Construct]] dispatch over three kinds — native
//! built-ins backed by Rust closures, ECMAScript functions (body evaluation
//! joins with the Phase 6/7 evaluator), and bound functions (spec 10.4.1)
//! that delegate to a target with a fixed `this` and leading arguments.
//!
//! `Value::Function` stays separate from `Value::Object` (Phase 4 decision);
//! the embedded `JsObject` provides the object side of a function value.

use std::cell::{Cell, RefCell};
use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::error::{ErrorKind, JsError};
use crate::handle::Handle;
use crate::heap::Trace;
use crate::object::JsObject;
use crate::ops::same_value;
use crate::property::{PropertyDescriptor, PropertyKey};
use crate::string::JsString;
use crate::value::{Value, ValueKind, is_callable, is_constructor};

static NEXT_FUNCTION_ID: AtomicU64 = AtomicU64::new(1);

thread_local! {
    /// Function boxes the arena sweep dropped since the runtime last drained
    /// the queue. Each entry is a function id; the runtime (which registers
    /// the per-function records) takes the queue and releases the records
    /// whose closures are gone — dropping the [[Environment]] chain they
    /// anchored. Ids are process-global and never reused, so a stale id in
    /// the queue is a harmless no-op for an agent that never registered it.
    static DEAD_FUNCTION_IDS: RefCell<Vec<u64>> = const { RefCell::new(Vec::new()) };
}

/// Drain the ids of the function boxes the sweep dropped since the last
/// call ([`Agent::maybe_collect`] runs it at every collection trigger).
pub fn take_dead_function_ids() -> Vec<u64> {
    DEAD_FUNCTION_IDS.with(|slot| std::mem::take(&mut *slot.borrow_mut()))
}

/// The runtime's executor for ECMAScript function bodies. The bodies live in
/// the runtime's agent, so `call`/`construct` on `FunctionKind::EcmaScript`
/// route through this hook when the runtime has installed it; `agent` is the
/// pointer recorded by [`with_agent`]. `new_target` is `Some` for `construct`.
type EcmaHook = fn(
    agent: *mut (),
    callee: &Value,
    this: Value,
    args: &[Value],
    new_target: Option<&Value>,
) -> Result<Value, JsError>;

thread_local! {
    static CURRENT_AGENT: Cell<*mut ()> = const { Cell::new(std::ptr::null_mut()) };
}

/// The ECMAScript executor is a plain function pointer: process-global.
static ECMA_HOOK: std::sync::OnceLock<EcmaHook> = std::sync::OnceLock::new();

/// Install the ECMAScript executor (the runtime calls this once at startup).
pub fn install_ecma_hook(hook: EcmaHook) {
    let _ = ECMA_HOOK.set(hook);
}

/// The runtime's live-agent notifier: called whenever [`with_agent`] makes an
/// agent current that was not current before (a genuine window transition).
/// The runtime registers the agent as a GC root; crux only relays the pointer.
static AGENT_ENTER_HOOK: std::sync::OnceLock<fn(*mut ())> = std::sync::OnceLock::new();

/// Install the live-agent notifier (the runtime calls this once at startup).
pub fn install_agent_enter_hook(hook: fn(*mut ())) {
    let _ = AGENT_ENTER_HOOK.set(hook);
}

/// Run `body` with `agent` recorded as the current agent. Crux code that
/// invokes an ECMAScript function (proxy traps, object coercion) consults the
/// recorded pointer inside this window; `agent` must stay alive for the whole
/// of `body`, which is synchronous. A nested `run_inner` (a certified callee
/// run in the caller's Vm) re-enters with the same pointer, so the swap is
/// skipped when the agent is already current.
pub fn with_agent<T>(agent: *mut (), body: impl FnOnce() -> T) -> T {
    let already = CURRENT_AGENT.with(|slot| slot.get() == agent);
    if already {
        return body();
    }
    let previous = CURRENT_AGENT.with(|slot| slot.replace(agent));
    struct RestoreCurrent(*mut ());
    impl Drop for RestoreCurrent {
        fn drop(&mut self) {
            CURRENT_AGENT.with(|slot| slot.replace(self.0));
        }
    }
    let _restore = RestoreCurrent(previous);
    if let Some(hook) = AGENT_ENTER_HOOK.get() {
        hook(agent);
    }
    body()
}

/// The agent pointer recorded by the innermost active [`with_agent`] window,
/// or null outside any window.
///
/// It is for *reads* — the allocation-time collector, the JIT's callee lookup —
/// and for crux's own re-entry into an ECMAScript body, where no `&mut Agent`
/// is at hand. A native built-in body never derives `&mut Agent` from it: the
/// dispatch hands each body the live pointer it already holds, as [`NativeFn`]'s
/// first argument, because retagging from this slot can invalidate the borrow
/// tag of the frame that is still running.
pub fn current_agent() -> *mut () {
    CURRENT_AGENT.with(|slot| slot.get())
}

/// Run an ECMAScript function through the runtime's executor, or report the
/// Phase-6 stub error when no executor is installed.
fn ecma_call(
    callee: &Value,
    this: Value,
    args: &[Value],
    new_target: Option<&Value>,
) -> Result<Value, JsError> {
    let agent = CURRENT_AGENT.with(|slot| slot.get());
    let hook = ECMA_HOOK.get().copied();
    match hook {
        Some(hook) if !agent.is_null() => hook(agent, callee, this, args, new_target),
        _ => Err(JsError::new(
            ErrorKind::TypeError,
            "ECMAScript function bodies require the runtime".into(),
        )),
    }
}

/// Route a built-in closure through the runtime's dispatcher when one is
/// active: nested proxy/bound forwarding (spec 10.5.12 step 6.a) can reach
/// an agent-dispatched built-in (whose closure is a placeholder) from inside
/// a `with_agent` window, and only the runtime knows the intrinsic identity.
/// Outside any agent window the closure runs directly.
fn call_with_hook(
    callee: &Value,
    this: Value,
    args: &[Value],
    native: &NativeFn,
) -> Result<Value, JsError> {
    let agent = CURRENT_AGENT.with(|slot| slot.get());
    let hook = ECMA_HOOK.get().copied();
    match hook {
        Some(hook) if !agent.is_null() => hook(agent, callee, this, args, None),
        _ => native(agent, &this, args),
    }
}

/// The construct half of [`call_with_hook`] (spec 10.5.13 step 7.a).
fn construct_with_hook(
    callee: &Value,
    args: &[Value],
    new_target: &Value,
    ctor: &NativeCtor,
) -> Result<Value, JsError> {
    let agent = CURRENT_AGENT.with(|slot| slot.get());
    let hook = ECMA_HOOK.get().copied();
    match hook {
        Some(hook) if !agent.is_null() => {
            hook(agent, callee, Value::Undefined, args, Some(new_target))
        }
        _ => ctor(agent, new_target, args),
    }
}

/// A native function body: `(agent, this, args) -> result`.
///
/// `agent` is the [agent pointer](AgentPtr) the caller handed down: the runtime
/// passes its own live `&mut Agent` reborrow when it dispatches (see
/// `runtime::function::call_inner`), and `null` when crux runs a built-in
/// outside any agent window. A body that needs the agent must therefore receive
/// it here rather than recovering it from [`current_agent`]: that slot can hold
/// an ancestor of the live `&mut Agent`s, and retagging from it would pop their
/// borrow tags.
pub type NativeFn = Box<dyn Fn(AgentPtr, &Value, &[Value]) -> Result<Value, JsError>>;

/// A native constructor body: `(agent, newTarget, args) -> object`.
pub type NativeCtor = Box<dyn Fn(AgentPtr, &Value, &[Value]) -> Result<Value, JsError>>;

/// The runtime's agent, as handed to a native built-in body.
///
/// It is a raw pointer only because crux cannot name the runtime's `Agent`; the
/// value is an opaque handle the body casts back. A null pointer means the
/// built-in ran outside any agent window, where a body that needs the agent
/// must fail rather than fabricate one.
pub type AgentPtr = *mut ();

/// What happens when the function is called or constructed (spec 10.2.1).
pub enum FunctionKind {
    /// A built-in function with an optional [[Construct]].
    Builtin {
        call: Option<NativeFn>,
        construct: Option<NativeCtor>,
    },
    /// An ordinary ECMAScript function. The [[Environment]],
    /// [[FormalParameters]], [[ECMAScriptCode]], [[ThisMode]] and related
    /// slots join with the Phase 7 evaluator.
    EcmaScript,
    /// A bound function exotic (spec 10.4.1.1-10.4.1.3).
    Bound {
        target: Value,
        bound_this: Value,
        bound_args: Vec<Value>,
    },
}

impl fmt::Debug for FunctionKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            FunctionKind::Builtin { construct, .. } => {
                write!(f, "Builtin(constructor: {})", construct.is_some())
            }
            FunctionKind::EcmaScript => f.write_str("EcmaScript"),
            FunctionKind::Bound { .. } => f.write_str("Bound"),
        }
    }
}

/// A function object. Equality is identity (like `Symbol` and `JsObject`).
///
/// The object part is inline and first: one arena allocation carries the
/// function and its `JsObject` instead of two. `#[repr(C)]` makes the box's
/// payload begin with the `JsObject`, and the heap's box header is fixed, so a
/// `Handle<JsObject>` built from this box's address
/// ([`Function::object_handle`]) reads exactly the field below — the same
/// arrangement `same_value` already assumes ("a Function value and its
/// underlying object are the same allocation").
#[repr(C)]
pub struct Function {
    /// The object part: [[Prototype]], [[Extensible]], and own properties.
    /// MUST stay the first field: see the type's note.
    pub object: JsObject,
    id: u64,
    pub name: Option<JsString>,
    pub kind: FunctionKind,
    /// Strong back-reference to the owning handle so `this`-receiver
    /// operations (accessor invocation, own-property creation on `set`)
    /// target the real function value instead of a copy. A self-cycle under
    /// the GC model (the Rc model's weak ref existed only to break it).
    /// A lock-free `Cell`: written once by `link_self_handle`, read on every
    /// `self_value` (the hot receiver path), and the handle is `Copy`.
    self_handle: Cell<Option<Handle<Function>>>,
    /// [[Environment]], as an erased heap edge. The `runtime` crate holds the
    /// typed handle in the per-function record, and the GC edge lives here so
    /// the environment is reachable exactly while the closure is: a record is
    /// an Agent root and outlives its closure by one collection (its id only
    /// reaches the death queue at the sweep that frees the closure), so an
    /// edge on the record kept every dead closure's environment - and its
    /// source string - alive for that extra collection, promoting them to the
    /// old generation where only a major could reclaim them.
    ///
    /// Kept as a bare box address (0 = none) rather than an `Option<GcAny>`:
    /// the address is one word the compiled env lane loads straight from a
    /// fresh closure (`ENVIRONMENT_OFFSET`), and a per-iteration closure is a
    /// new box every iteration, so a call-site record cannot cache its
    /// environment. `Option<GcAny>` is 16 bytes (a raw pointer has no niche).
    environment: Cell<usize>,
    /// [[HomeObject]], as an erased heap edge, for the same reason as
    /// `environment` but stronger: the home object roots the method (its
    /// property value is the closure), so a traced record edge formed a cycle
    /// the permanent record pinned forever — every method ever created
    /// retained its object literal and closure. The edge lives on the box so
    /// the cycle is collectable once the program drops the method.
    home_object: Cell<Option<crate::heap::GcAny>>,
    /// `(the pair's shared [[AlreadyResolved]] slot, the promise record the
    /// pair settles, reject arm)` for a promise resolving function (spec
    /// 27.2.1.3.1); `None` on every other function. Both live on this box so
    /// the edges die in the same collection that frees the function, and the
    /// record is the promise object's own payload, so a dispatch needs no side
    /// table.
    resolver: Cell<Option<ResolverRecord>>,
    /// Whether the boilerplate own properties (`length`, `name`, and for a
    /// sloppy ordinary function `caller`/`arguments`) are still deferred. Set
    /// by `runtime::function::register_function` for a plain ordinary function
    /// or arrow; the property funnels materialize them on the first own-property
    /// observation and the JIT's chain probe declines the receiver while it is
    /// set. `pub` so the compiled probe can read it by offset.
    pub props_pending: Cell<bool>,
    /// The compiled body's site id (0 = none). Every closure from one creation
    /// site carries the same id, which lets a call-site record serve a fresh
    /// closure of a known site (`slag-jit`'s `call-lanes.md` §26).
    pub body_site: Cell<u64>,
    /// Keeps the box in the 64-byte-aligned 512 B class: the fields total
    /// 472 B (the `index_keyed_verdict` stamp added 8 B to `JsObject`) + this
    /// 16 B pad = 488 B payload + 16 B header = 504 B, rounded to 512
    /// (8 x 64). An unpadded payload lands in class 496 and regressed
    /// `promise_churn` and closure corpus rows.
    _pad: [u8; 16],
}

// The object handle built from a function box reads the payload as a
// `JsObject`, so the two payloads must sit at the same offset in their boxes
// (true while the header is fixed and both alignments are equal).
const _: () =
    assert!(crate::heap::JSOBJECT_BOX_DATA_OFFSET == crate::heap::FUNCTION_BOX_DATA_OFFSET);
const _: () = assert!(std::mem::offset_of!(Function, object) == 0);

/// What a resolving function carries: the [[AlreadyResolved]] slot its pair
/// shares, the Promise Record the pair settles, and which arm it is
/// (spec 27.2.1.3.1).
pub type ResolverRecord = (
    Handle<ResolverFlag>,
    Handle<crate::heap::GcCell<crate::promise::PromiseData>>,
    bool,
);

/// One resolving-function pair's [[AlreadyResolved]] slot (spec 27.2.1.3.1),
/// shared by the resolve and reject functions it was created for.
///
/// A box per *pair*, not per promise: NewPromiseResolveThenableJob
/// (spec 27.2.1.8) creates a second pair for the same promise, and the two
/// pairs' flags are independent — the first call of each pair settles the
/// promise, and the pair created for a thenable must be able to call its
/// resolve. (The promise itself is reachable from the pair's function through
/// the record in `ObjectKind::Promise`, so the flag carries no value edge.)
pub struct ResolverFlag {
    resolved: Cell<bool>,
}

impl ResolverFlag {
    pub fn new() -> Handle<Self> {
        Handle::new(Self {
            resolved: Cell::new(false),
        })
    }

    pub fn is_resolved(&self) -> bool {
        self.resolved.get()
    }

    pub fn set_resolved(&self) {
        self.resolved.set(true);
    }
}

impl Trace for ResolverFlag {
    fn trace(&self, _visit: &mut dyn FnMut(crate::heap::GcAny)) {}
}

impl Trace for Function {
    fn trace(&self, visit: &mut dyn FnMut(crate::heap::GcAny)) {
        // The object part is a forward edge (a function keeps its object
        // alive); `name` may be a rope; `self_handle` is a self-cycle.
        self.object.trace(visit);
        if let Some(name) = &self.name {
            name.trace(visit);
        }
        // [[Environment]]: the closure keeps its captured chain alive, so the
        // edge is on the closure rather than on the record (see the field).
        let environment = self.environment.get();
        if environment != 0 {
            visit(crate::heap::GcAny::from_addr(environment));
        }
        // [[HomeObject]]: same reason as the environment (see the field).
        if let Some(home_object) = self.home_object.get() {
            visit(home_object);
        }
        // A resolving function's [[Promise]] is reachable exactly while the
        // function is (see the field).
        if let Some((flag, data, _)) = self.resolver.get() {
            flag.trace(visit);
            data.trace(visit);
        }
        // A bound function's target, bound `this`, and bound argument list
        // are Values — heap edges (GC-2; a swept target turned `extends`
        // heritage reads into "not a constructor" under `--gc-stress`).
        if let FunctionKind::Bound {
            target,
            bound_this,
            bound_args,
        } = &self.kind
        {
            target.trace(visit);
            bound_this.trace(visit);
            bound_args.trace(visit);
        }
    }
}

impl Drop for Function {
    fn drop(&mut self) {
        // `try_with`: a heap teardown can run this at thread exit, after the
        // queue's own TLS slot is gone. A dead id nobody will drain is harmless.
        let _ = DEAD_FUNCTION_IDS.try_with(|slot| slot.borrow_mut().push(self.id));
    }
}

impl PartialEq for Function {
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id
    }
}
impl Eq for Function {}

impl fmt::Debug for Function {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.name {
            Some(name) => write!(f, "Function({})", name.to_string_lossy()),
            None => f.write_str("Function"),
        }
    }
}

thread_local! {
    /// The interned `length`/`name` keys of a builtin's boilerplate own
    /// properties. `intern` takes the thread-local memo and can fall through
    /// to the global interner, and every per-call builtin closure (a promise
    /// resolver, an engine resume handler) defines both properties. Atoms are
    /// never collected, so caching the id is sound.
    static LENGTH_ATOM: Cell<Option<u32>> = const { Cell::new(None) };
    static NAME_ATOM: Cell<Option<u32>> = const { Cell::new(None) };
}

/// The property key for one of the fixed builtin boilerplate names, interned
/// once per thread and cached in `slot`.
fn boilerplate_key(
    slot: &'static std::thread::LocalKey<Cell<Option<u32>>>,
    text: &str,
) -> PropertyKey {
    PropertyKey::String(slot.with(|cell| {
        cell.get().unwrap_or_else(|| {
            let id = crate::string::intern_utf8(text);
            cell.set(Some(id));
            id
        })
    }))
}

impl Function {
    /// The stable identity of this function (used by the runtime to look up
    /// the ECMAScript body, spec 10.2.1 slots).
    pub fn id(&self) -> u64 {
        self.id
    }

    /// The byte offset of the `environment` word, for the compiled env lane's
    /// load of a fresh closure's [[Environment]].
    pub const ENVIRONMENT_OFFSET: usize = std::mem::offset_of!(Self, environment);

    /// Record the closure's [[Environment]] as this box's GC edge (see the
    /// field's note). The runtime calls it once at registration, from the
    /// record's `environment`.
    pub fn set_environment_edge(&self, environment: Option<crate::heap::GcAny>) {
        // The box may already be old here: under `--gc-stress`, `Function::new`
        // collects (and promotes it) before this edge is stored, and the
        // environment is a fresh young box. Without the barrier a minor never
        // walks the edge — the `Function -> EnvRecord` audit miss.
        if let Some(any) = environment {
            crate::heap::write_barrier_any(self, any);
        }
        self.environment
            .set(environment.map_or(0, |any| any.addr()));
    }

    /// The raw [[Environment]] box address (0 = none). The runtime's
    /// `leaf_call_env` reads it here; the compiled lane loads the word itself.
    pub fn environment_addr(&self) -> usize {
        self.environment.get()
    }

    /// Whether the boilerplate own properties are still deferred (see the
    /// `props_pending` field).
    pub fn props_pending(&self) -> bool {
        self.props_pending.get()
    }

    /// Set or clear the deferral flag (see the `props_pending` field).
    pub fn set_props_pending(&self, pending: bool) {
        self.props_pending.set(pending);
    }

    /// Record the closure's [[HomeObject]] as this box's GC edge (see the
    /// field's note). The runtime calls it from `make_method`.
    pub fn set_home_object_edge(&self, home_object: Option<crate::heap::GcAny>) {
        if let Some(any) = home_object {
            crate::heap::write_barrier_any(self, any);
        }
        self.home_object.set(home_object);
    }

    /// Mark this function as a promise resolving function: the pair's
    /// [[AlreadyResolved]] slot, the promise record it settles, and which arm
    /// it is.
    pub fn set_resolver(
        &self,
        flag: Handle<ResolverFlag>,
        data: Handle<crate::heap::GcCell<crate::promise::PromiseData>>,
        is_reject: bool,
    ) {
        // A resolving function is often created old (the promise machinery
        // allocates it after the promise record), and the flag/record it holds
        // can be young on a later re-set; the barrier keeps a minor from
        // sweeping them out from under the old function.
        crate::heap::write_barrier_handle(self, flag);
        crate::heap::write_barrier_handle(self, data);
        self.resolver.set(Some((flag, data, is_reject)));
    }

    /// `(flag, record, is_reject)` when this function is a resolving function.
    pub fn resolver(&self) -> Option<ResolverRecord> {
        self.resolver.get()
    }

    /// A bare ECMAScript function value: identity and name only, used until
    /// the Phase 7 evaluator fills in the callable body. The object starts
    /// with a null prototype.
    pub fn new(name: Option<JsString>) -> Handle<Function> {
        Self::new_with_prototype(name, None)
    }

    /// [`Function::new`] with the ECMAScript function's `[[Prototype]]` set
    /// at creation (Cut 74: the runtime resolves the %Function.prototype% /
    /// generator / async intrinsic before registering the body), so the
    /// fresh, unobservable object never needs a later `set_prototype_of`
    /// with its generic cycle scan.
    pub fn new_with_prototype(
        name: Option<JsString>,
        prototype: Option<Handle<JsObject>>,
    ) -> Handle<Function> {
        Self::allocate(name, FunctionKind::EcmaScript, prototype)
    }

    /// Allocate a function box: the inline object part plus the function's own
    /// slots in one arena slot (see the type's note). `link_self_handle`
    /// installs the self-references afterwards, once the box address exists.
    fn allocate(
        name: Option<JsString>,
        kind: FunctionKind,
        prototype: Option<Handle<JsObject>>,
    ) -> Handle<Function> {
        // Resolved before the heap borrow: a first use of this prototype
        // allocates the canonical empty map, which `new_in_place` forbids.
        let map = crate::map::canonical_empty_map(prototype);
        let id = NEXT_FUNCTION_ID.fetch_add(1, Ordering::Relaxed);
        let function = Handle::new_in_place(|ptr: *mut Self| {
            // SAFETY: the slot is uninitialized; `init_ordinary` writes every
            // `JsObject` field and the writes below cover the rest of `Self`.
            unsafe {
                JsObject::init_ordinary(std::ptr::addr_of_mut!((*ptr).object), prototype, map);
                std::ptr::write(std::ptr::addr_of_mut!((*ptr).id), id);
                std::ptr::write(std::ptr::addr_of_mut!((*ptr).name), name);
                std::ptr::write(std::ptr::addr_of_mut!((*ptr).kind), kind);
                std::ptr::write(std::ptr::addr_of_mut!((*ptr).self_handle), Cell::new(None));
                std::ptr::write(std::ptr::addr_of_mut!((*ptr).environment), Cell::new(0));
                std::ptr::write(std::ptr::addr_of_mut!((*ptr).home_object), Cell::new(None));
                std::ptr::write(std::ptr::addr_of_mut!((*ptr).resolver), Cell::new(None));
                std::ptr::write(
                    std::ptr::addr_of_mut!((*ptr).props_pending),
                    Cell::new(false),
                );
                std::ptr::write(std::ptr::addr_of_mut!((*ptr).body_site), Cell::new(0));
                std::ptr::write(std::ptr::addr_of_mut!((*ptr)._pad), [0; 16]);
            }
        });
        Self::link_self_handle(&function);
        function
    }

    /// The compiled body's site id (0 until the runtime registers a body).
    pub fn body_site(&self) -> u64 {
        self.body_site.get()
    }

    /// See [`Self::body_site`].
    pub fn set_body_site(&self, site: u64) {
        self.body_site.set(site);
    }

    fn link_self_handle(function: &Handle<Function>) {
        function.self_handle.set(Some(*function));
        let object = function.object_handle();
        JsObject::link_self_handle(&object);
        function.object.function_self.set(Some(*function));
    }

    /// The object part's handle: the same box, read as a `JsObject` (see the
    /// type's note). Always available — the object is this box's payload.
    pub fn object_handle(&self) -> Handle<JsObject> {
        // SAFETY: `object` is the box payload's first field and the two box
        // payload offsets are asserted equal at the top of this file.
        unsafe { Handle::<JsObject>::from_payload(&self.object) }
    }

    /// The function as a language value, recovering the original handle.
    pub fn self_value(&self) -> Value {
        self.self_handle
            .get()
            .map(Value::Function)
            .unwrap_or(Value::Undefined)
    }

    /// CreateBuiltinFunction (spec 10.2.3) with `length`/`name` own data
    /// properties (writable false, enumerable false, configurable true).
    pub fn create_builtin(
        name: Option<JsString>,
        length: u64,
        call: NativeFn,
        construct: Option<NativeCtor>,
        prototype: Option<Handle<JsObject>>,
    ) -> Result<Handle<Function>, JsError> {
        let function = Self::allocate(
            name.clone(),
            FunctionKind::Builtin {
                call: Some(call),
                construct,
            },
            prototype,
        );
        // The two boilerplate defines below can allocate (property vector, the
        // name string box); the function is only a Rust local until they land.
        let mut roots = crate::heap::RootScope::new();
        roots.root_box(function);
        function.define_property_key(
            &boilerplate_key(&LENGTH_ATOM, "length"),
            &PropertyDescriptor {
                value: Some(Value::Number(length as f64)),
                writable: Some(false),
                get: None,
                set: None,
                enumerable: Some(false),
                configurable: Some(true),
            },
        )?;
        if let Some(name) = name {
            function.define_property_key(
                &boilerplate_key(&NAME_ATOM, "name"),
                &PropertyDescriptor {
                    value: Some(Value::String(Handle::new(name))),
                    writable: Some(false),
                    get: None,
                    set: None,
                    enumerable: Some(false),
                    configurable: Some(true),
                },
            )?;
        }
        Ok(function)
    }

    /// CreateBuiltinFunction for a callback only the engine ever calls: no
    /// `length`/`name` own properties are materialized, so creation is the box
    /// allocation alone instead of the box plus two property vectors. Use it
    /// for an internal callback (an await resume handler, an async-iterator
    /// continuation) that script can never observe. Reading `length`/`name`
    /// still answers the prototype's defaults (`0` and `""`), so even a host
    /// probe sees nothing surprising.
    pub fn create_internal_builtin(
        call: NativeFn,
        prototype: Option<Handle<JsObject>>,
    ) -> Handle<Function> {
        Self::allocate(
            None,
            FunctionKind::Builtin {
                call: Some(call),
                construct: None,
            },
            prototype,
        )
    }

    /// BoundFunctionCreate (spec 10.4.1.3). The bound function's [[Prototype]]
    /// is `%Function.prototype%` per spec step 5; the caller (the runtime
    /// `bind` builtin) supplies it, `None` leaves the prototype null.
    pub fn bound_function_create(
        target: Value,
        bound_this: Value,
        bound_args: Vec<Value>,
        prototype: Option<Handle<JsObject>>,
    ) -> Result<Handle<Function>, JsError> {
        if !is_callable(&target) {
            return Err(JsError::new(
                ErrorKind::TypeError,
                "Cannot bind a non-callable value".into(),
            ));
        }
        let function = Self::allocate(
            None,
            FunctionKind::Bound {
                target,
                bound_this,
                bound_args,
            },
            prototype,
        );
        Ok(function)
    }

    /// Whether this function has a [[Construct]] internal method.
    pub fn is_constructor(&self) -> bool {
        match &self.kind {
            FunctionKind::Builtin {
                construct: Some(_), ..
            } => true,
            FunctionKind::Builtin {
                construct: None, ..
            } => false,
            // Non-arrow ECMAScript functions are constructors; Phase 7
            // distinguishes arrows and methods.
            FunctionKind::EcmaScript => true,
            FunctionKind::Bound { target, .. } => is_constructor(target),
        }
    }

    /// The object side of a function value: [[GetPrototypeOf]].
    pub fn get_prototype_of(&self) -> Result<Option<Handle<JsObject>>, JsError> {
        self.object.get_prototype_of()
    }

    /// OrdinaryGet (spec 10.1.8.3) over the function's own object part,
    /// with the function value as receiver.
    pub fn get(&self, key: &JsString) -> Result<Value, JsError> {
        self.get_key(&PropertyKey::from_js_string(key))
    }

    pub fn get_key(&self, key: &PropertyKey) -> Result<Value, JsError> {
        self.object.get_with_receiver_key(key, self.self_value())
    }

    /// OrdinarySet (spec 10.1.9.3) with the function as receiver.
    pub fn set(&self, key: &JsString, value: Value, throw: bool) -> Result<bool, JsError> {
        self.set_key(&PropertyKey::from_js_string(key), value, throw)
    }

    pub fn set_key(&self, key: &PropertyKey, value: Value, throw: bool) -> Result<bool, JsError> {
        self.object
            .set_with_receiver_key(key, value, self.self_value(), throw)
    }

    /// spec 7.3.13 HasProperty over the function's own object part.
    pub fn has_property(&self, key: &JsString) -> Result<bool, JsError> {
        self.object.has_property(key)
    }

    pub fn has_own_property(&self, key: &JsString) -> Result<bool, JsError> {
        self.object.has_own_property(key)
    }

    pub fn get_own_property(
        &self,
        key: &JsString,
    ) -> Result<Option<crate::object::Property>, JsError> {
        self.object.get_own_property(key)
    }

    /// OrdinaryDefineOwnProperty (spec 10.1.6.3) on the function object.
    pub fn define_property(
        &self,
        key: &JsString,
        desc: &PropertyDescriptor,
    ) -> Result<bool, JsError> {
        self.object.define_property(key, desc)
    }

    pub fn define_property_key(
        &self,
        key: &PropertyKey,
        desc: &PropertyDescriptor,
    ) -> Result<bool, JsError> {
        self.object.define_property_key(key, desc)
    }

    /// spec 7.3.8 DeletePropertyOrThrow on the function object.
    pub fn delete(&self, key: &JsString) -> Result<bool, JsError> {
        self.object.delete(key)
    }

    pub fn own_property_keys(&self) -> Result<Vec<PropertyKey>, JsError> {
        self.object.own_property_keys()
    }
}

/// Call (spec 7.3.13): invoke a callable value with a `this` value and an
/// argument list. Proxies over callable targets dispatch through the apply
/// trap (spec 10.5.12).
pub fn call(callee: &Value, this: Value, args: &[Value]) -> Result<Value, JsError> {
    match callee.kind() {
        ValueKind::Function(function) => match &function.kind {
            FunctionKind::Builtin {
                call: Some(native), ..
            } => call_with_hook(callee, this, args, native),
            FunctionKind::Builtin { call: None, .. } => Err(JsError::new(
                ErrorKind::TypeError,
                "value is not a function".into(),
            )),
            FunctionKind::EcmaScript => ecma_call(callee, this, args, None),
            FunctionKind::Bound {
                target,
                bound_this,
                bound_args,
            } => {
                let mut all = bound_args.clone();
                all.extend_from_slice(args);
                call(target, *bound_this, &all)
            }
        },
        ValueKind::Object(obj) => match &obj.kind {
            crate::object::ObjectKind::IsHTMLDDA => Ok(Value::Null),
            crate::object::ObjectKind::Proxy(slots) => crate::proxy::apply(slots, this, args),
            crate::object::ObjectKind::Host(ops) => match ops.call(obj.as_ref(), &this, args) {
                Some(result) => result,
                None => Err(JsError::new(
                    ErrorKind::TypeError,
                    "value is not a function".into(),
                )),
            },
            _ => Err(JsError::new(
                ErrorKind::TypeError,
                "value is not a function".into(),
            )),
        },
        _ => Err(JsError::new(
            ErrorKind::TypeError,
            "value is not a function".into(),
        )),
    }
}

/// Construct (spec 7.3.14): invoke a constructor with an argument list and a
/// `newTarget` (defaulting to `callee` itself). Proxies over constructible
/// targets dispatch through the construct trap (spec 10.5.13).
pub fn construct(callee: &Value, args: &[Value], new_target: &Value) -> Result<Value, JsError> {
    match callee.kind() {
        ValueKind::Function(function) => match &function.kind {
            FunctionKind::Builtin {
                construct: Some(ctor),
                ..
            } => construct_with_hook(callee, args, new_target, ctor),
            FunctionKind::Builtin {
                construct: None, ..
            } => Err(not_constructible(callee)),
            FunctionKind::EcmaScript => ecma_call(callee, Value::Undefined, args, Some(new_target)),
            FunctionKind::Bound {
                target, bound_args, ..
            } => {
                let mut all = bound_args.clone();
                all.extend_from_slice(args);
                let target_value = *target;
                let new_target = if same_value(&Value::Function(function), new_target) {
                    &target_value
                } else {
                    new_target
                };
                construct(target, &all, new_target)
            }
        },
        ValueKind::Object(obj) => match &obj.kind {
            crate::object::ObjectKind::Proxy(slots) => {
                crate::proxy::construct(slots, args, new_target)
            }
            crate::object::ObjectKind::Host(ops) => {
                match ops.construct(obj.as_ref(), args, new_target) {
                    Some(result) => result,
                    None => Err(not_constructible(callee)),
                }
            }
            _ => Err(not_constructible(callee)),
        },
        _ => Err(not_constructible(callee)),
    }
}

fn not_constructible(callee: &Value) -> JsError {
    JsError::new(
        ErrorKind::TypeError,
        format!("{} is not a constructor", crate::value::type_of(callee)),
    )
}

/// %ThrowTypeError% (spec 10.2.2): the anonymous built-in that always throws,
/// with non-extensible [[Extensible]] and fully restricted `length`/`name`.
/// Created once per realm by the runtime; the intrinsic table owns it. The
/// `prototype` is %Function.prototype% (spec 8.2.2 steps 6-11).
pub fn throw_type_error(proto: Option<Handle<JsObject>>) -> Result<Handle<Function>, JsError> {
    let function = Function::create_builtin(
        Some(JsString::from_utf8("")),
        0,
        Box::new(|_, _, _| {
            Err(JsError::new(
                ErrorKind::TypeError,
                "Invalid operation performed on a restricted property".into(),
            ))
        }),
        None,
        proto,
    )?;
    // Restricted attributes: length and name are non-configurable.
    let restricted = PropertyDescriptor {
        value: None,
        writable: Some(false),
        get: None,
        set: None,
        enumerable: Some(false),
        configurable: Some(false),
    };
    for key in [JsString::from_utf8("length"), JsString::from_utf8("name")] {
        function.define_property(&key, &restricted)?;
    }
    // [[Extensible]] is false.
    function.object.prevent_extensions()?;
    Ok(function)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::object::PropertyKind;

    #[test]
    fn functions_are_identity_equal() {
        let a = Function::new(Some(JsString::from_utf8("f")));
        let b = Function::new(Some(JsString::from_utf8("f")));
        assert_eq!(a, a);
        assert_ne!(a, b);
    }

    #[test]
    fn carries_the_binding_name() {
        let f = Function::new(Some(JsString::from_utf8("fib")));
        assert_eq!(f.name.clone().unwrap().to_string_lossy(), "fib");
        assert!(Function::new(None).name.is_none());
    }

    #[test]
    fn builtin_functions_are_callable_and_have_length_and_name() {
        let f = Function::create_builtin(
            Some(JsString::from_utf8("add")),
            2,
            Box::new(|_, _, args| {
                let a = args.first().cloned().unwrap_or(Value::Undefined);
                let b = args.get(1).cloned().unwrap_or(Value::Undefined);
                match (a.kind(), b.kind()) {
                    (ValueKind::Number(x), ValueKind::Number(y)) => Ok(Value::Number(x + y)),
                    _ => Ok(Value::Undefined),
                }
            }),
            None,
            None,
        )
        .unwrap();
        assert!(is_callable(&Value::Function(f)));
        assert!(!is_constructor(&Value::Function(f)));
        let value = call(
            &Value::Function(f),
            Value::Undefined,
            &[Value::Number(2.0), Value::Number(3.0)],
        )
        .unwrap();
        assert_eq!(value, Value::Number(5.0));
        let length = f.get(&JsString::from_utf8("length")).unwrap();
        assert_eq!(length, Value::Number(2.0));
        let name = f.get(&JsString::from_utf8("name")).unwrap();
        assert_eq!(name, Value::String(Handle::new(JsString::from_utf8("add"))));
        let length_prop = f
            .get_own_property(&JsString::from_utf8("length"))
            .unwrap()
            .unwrap();
        match length_prop.kind {
            PropertyKind::Data { writable, .. } => assert!(!writable),
            _ => panic!("length must be a data property"),
        }
    }

    #[test]
    fn constructors_are_detected() {
        let ctor = Function::create_builtin(
            Some(JsString::from_utf8("C")),
            0,
            Box::new(|_, _, _| Ok(Value::Undefined)),
            Some(Box::new(|_, _, _| {
                Ok(Value::Object(JsObject::ordinary_object_create(None)))
            })),
            None,
        )
        .unwrap();
        let value = Value::Function(ctor);
        assert!(is_constructor(&value));
        let obj = construct(&value, &[], &value).unwrap();
        assert!(obj.is_object());
    }

    #[test]
    fn bound_functions_delegate_call_with_fixed_this_and_args() {
        let calls = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let recorded = calls.clone();
        let target = Function::create_builtin(
            Some(JsString::from_utf8("f")),
            2,
            Box::new(move |_, this, args| {
                recorded.borrow_mut().push((*this, args.to_vec()));
                Ok(Value::Number(args.len() as f64))
            }),
            None,
            None,
        )
        .unwrap();
        let bound = Function::bound_function_create(
            Value::Function(target),
            Value::Number(7.0),
            vec![Value::Boolean(true)],
            None,
        )
        .unwrap();
        let result = call(
            &Value::Function(bound),
            Value::Undefined,
            &[Value::Number(1.0)],
        )
        .unwrap();
        assert_eq!(result, Value::Number(2.0));
        let (this, args) = &calls.borrow()[0];
        assert_eq!(this, &Value::Number(7.0));
        assert_eq!(args, &[Value::Boolean(true), Value::Number(1.0)]);
        // Bound functions are callable but inherit constructor-ness.
        assert!(is_callable(&Value::Function(bound)));
        assert!(!is_constructor(&Value::Function(bound)));
    }

    #[test]
    fn bound_function_requires_a_callable_target() {
        assert!(
            Function::bound_function_create(Value::Undefined, Value::Undefined, vec![], None)
                .is_err()
        );
    }

    #[test]
    fn set_creates_own_properties_on_the_real_function() {
        let f = Function::create_builtin(
            Some(JsString::from_utf8("f")),
            0,
            Box::new(|_, _, _| Ok(Value::Undefined)),
            None,
            None,
        )
        .unwrap();
        // The receiver for a receiver-less set is the function itself, so the
        // write lands on the real function's own properties.
        assert!(
            f.set(&JsString::from_utf8("x"), Value::Number(1.0), false)
                .unwrap()
        );
        assert_eq!(
            f.get(&JsString::from_utf8("x")).unwrap(),
            Value::Number(1.0)
        );
        assert_eq!(
            f.get_own_property(&JsString::from_utf8("length"))
                .unwrap()
                .unwrap()
                .value(),
            Some(Value::Number(0.0))
        );
    }

    #[test]
    fn throw_type_error_always_throws_and_is_restricted() {
        let thrower = throw_type_error(None).unwrap();
        assert!(call(&Value::Function(thrower), Value::Undefined, &[]).is_err());
        assert!(!thrower.object.is_extensible().unwrap());
        for key in ["length", "name"] {
            let prop = thrower
                .get_own_property(&JsString::from_utf8(key))
                .unwrap()
                .unwrap();
            assert!(!prop.configurable);
            assert_eq!(prop.writable(), Some(false));
        }
    }
}
