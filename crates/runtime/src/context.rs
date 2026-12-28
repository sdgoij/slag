//! Execution contexts (spec 9.4) and the abstract operations that resolve
//! bindings and `this` from the running context.

use std::cell::RefCell;

use crux::error::{ErrorKind, JsError};
use crux::handle::Handle;
use crux::heap::{GcAny, Trace};
use crux::map::{Map, MapAttrs, canonical_empty_map};
use crux::object::JsObject;
use crux::property::PropertyKey;
use crux::string::{JsString, intern_utf8};
use crux::value::{Value, ValueKind};

use crate::agent::Agent;
use crate::env::{EnvRecord, EnvRef};
use crate::realm::Realm;
use crate::script::ScriptRecord;

/// The current agent, immutably (GC-2): the `--gc-stress` collector reads the
/// agent's roots through this. A mutable form does not exist: a native built-in
/// body receives its agent from the dispatch (`callback_agent`), and a second
/// `&mut Agent` derived from the TLS slot would alias the frame that passed it.
pub fn current_agent() -> Result<&'static Agent, JsError> {
    let agent = crux::function::current_agent();
    if agent.is_null() {
        return Err(JsError::new(
            ErrorKind::TypeError,
            "host global called outside an agent window".into(),
        ));
    }
    // SAFETY: `with_agent` guarantees a live agent for the duration of the
    // enclosing call; the stress collector only reads its roots.
    Ok(unsafe { &*(agent as *const Agent) })
}

/// The agent a native built-in body was handed by the dispatch.
///
/// `ptr` is the runtime's own live `&mut Agent` reborrow (see
/// `crate::function::call_inner`), never the `with_agent` TLS slot: deriving the
/// reference from it cannot invalidate the borrow tag of the frame that passed
/// it, which is exactly what the TLS route did. The reference is valid only for
/// the duration of the body; nothing may store it.
pub fn callback_agent(ptr: crux::function::AgentPtr) -> Result<&'static mut Agent, JsError> {
    if ptr.is_null() {
        return Err(JsError::new(
            ErrorKind::TypeError,
            "host global called outside an agent window".into(),
        ));
    }
    // SAFETY: the pointer comes from a live `&mut Agent` in the dispatching
    // frame, and the body runs synchronously inside that frame.
    Ok(unsafe { &mut *(ptr as *mut Agent) })
}

/// GetFunctionRealm (spec 10.2.6): the realm the function object was
/// created in — the creation realm for ECMAScript functions, the owning
/// realm for builtins, recursing through bound functions and proxy targets
/// (a revoked proxy throws).
pub fn get_function_realm(agent: &mut Agent, value: &Value) -> Result<Handle<Realm>, JsError> {
    match value.kind() {
        ValueKind::Function(function) => match &function.kind {
            crux::function::FunctionKind::EcmaScript => agent
                .ecma_function(&function.id())
                .map(|data| data.realm)
                .ok_or_else(|| {
                    JsError::new(
                        ErrorKind::TypeError,
                        "GetFunctionRealm: no realm for the ECMAScript function".into(),
                    )
                }),
            crux::function::FunctionKind::Bound { target, .. } => get_function_realm(agent, target),
            crux::function::FunctionKind::Builtin { .. } => {
                // A wrapped function exotic object's [[Realm]] is the realm it
                // was created for (spec 10.2.6 GetFunctionRealm step 3); a
                // realm builtin's is the realm whose intrinsic table holds it.
                if let Some(wrapped) = agent.roots.shadow_wrapped.borrow().get(&function.id()) {
                    return Ok(wrapped.caller_realm);
                }
                crate::function::owning_realm(agent, &function).ok_or_else(|| {
                    JsError::new(
                        ErrorKind::TypeError,
                        "GetFunctionRealm: no realm for the builtin".into(),
                    )
                })
            }
        },
        ValueKind::Object(obj) => match &obj.kind {
            crux::object::ObjectKind::Proxy(slots) => {
                let Some(target) = *slots.target.borrow() else {
                    return Err(JsError::new(
                        ErrorKind::TypeError,
                        "GetFunctionRealm: revoked proxy".into(),
                    ));
                };
                get_function_realm(agent, &target)
            }
            _ => Err(JsError::new(
                ErrorKind::TypeError,
                "GetFunctionRealm: not a function".into(),
            )),
        },
        _ => Err(JsError::new(
            ErrorKind::TypeError,
            "GetFunctionRealm: not a function".into(),
        )),
    }
}

/// The object side of a language value: ordinary objects directly, functions
/// through their embedded object part (functions are values distinct from
/// objects in this engine, but both carry a `Handle<JsObject>`).
pub fn as_object(value: &Value) -> Option<Handle<JsObject>> {
    match value.kind() {
        ValueKind::Object(obj) => Some(obj),
        ValueKind::Function(f) => f.object.handle(),
        _ => None,
    }
}

/// CreateIterResultObject (spec 7.3.17): a fresh `{ value, done }` object
/// inheriting `%Object.prototype%`.
///
/// The two `CreateDataProperty` calls dominate the cost on a fresh object
/// (~100-140 ns each). Fork the two-key shape once per realm and adopt it in
/// one step; fall back to the sequential defines if the shape cannot be
/// adopted. The fork's own base (the canonical empty map for
/// `%Object.prototype%`) is cached alongside it, so the object is created on
/// that map directly instead of resolving it through the canonical-empty-map
/// cache again (`mark_prototype` has already run when the shape was forked,
/// and it is idempotent).
#[derive(Clone, Copy)]
struct IterResultShape {
    empty: Handle<Map>,
    full: Handle<Map>,
}

pub fn create_iter_result_object(
    agent: &Agent,
    value: Value,
    done: bool,
) -> Result<Handle<JsObject>, JsError> {
    // The result object's own creation allocates before `value` is stored.
    let mut roots = crux::heap::RootScope::new();
    roots.root_value(value);
    let realm = agent.current_realm().ok();
    let shape = iter_result_shape(agent, realm);
    let object = match shape {
        Some(shape) => {
            JsObject::ordinary_object_create_with_map(shape.full.prototype(), shape.empty)
        }
        None => JsObject::ordinary_object_create(None),
    };
    if let Some(shape) = shape
        && object.adopt_vector_free_fields(shape.full, &[value, Value::Boolean(done)])
    {
        return Ok(object);
    }
    object.create_data_property(&JsString::from_utf8("value"), value)?;
    object.create_data_property(&JsString::from_utf8("done"), Value::Boolean(done))?;
    Ok(object)
}

/// The per-agent cached `{value, done}` shape. The shape links to a realm's
/// `%Object.prototype%`, so a realm switch refork. Keying on the realm handle
/// (rather than the resolved prototype) keeps the intrinsic-table lookup off
/// the hot path.
fn iter_result_shape(agent: &Agent, realm: Option<Handle<Realm>>) -> Option<IterResultShape> {
    let same_realm = match (agent.roots.iter_result_realm.get(), realm) {
        (Some(cached), Some(current)) => cached.ptr_eq(current),
        (None, None) => true,
        _ => false,
    };
    if same_realm
        && let (Some(empty), Some(full)) = (
            agent.roots.iter_result_empty.get(),
            agent.roots.iter_result_map.get(),
        )
    {
        return Some(IterResultShape { empty, full });
    }
    let proto = realm
        .and_then(|realm| realm.intrinsics.object_prototype())
        .and_then(|value| as_object(&value));
    let attrs = MapAttrs::new(true, true, true);
    let empty = canonical_empty_map(proto);
    let mut map = empty;
    map = map.get_or_create_child(PropertyKey::String(intern_utf8("value")), attrs)?;
    map = map.get_or_create_child(PropertyKey::String(intern_utf8("done")), attrs)?;
    agent.roots.iter_result_realm.set(realm);
    agent.roots.iter_result_empty.set(Some(empty));
    agent.roots.iter_result_map.set(Some(map));
    Some(IterResultShape { empty, full: map })
}

/// ToPrimitive (spec 7.1.1) with agent dispatch: an object's builtin
/// `toString`/`valueOf` are runtime-dispatched functions, so the crux-level
/// ordinary conversion (which calls native closures directly) would trip
/// their placeholders.
pub fn to_primitive(
    agent: &mut Agent,
    value: &Value,
    hint: crux::convert::ToPrimitiveHint,
) -> Result<Value, JsError> {
    if !matches!(value.kind(), ValueKind::Object(_) | ValueKind::Function(_)) {
        return Ok(*value);
    }
    // spec 7.1.1 step 1.a: the @@toPrimitive method runs first, and its
    // abrupt completion or object result decides. GetMethod semantics: only
    // undefined/null skip the hook; any other non-callable value throws.
    let exotic = get_property_key(
        agent,
        value,
        &PropertyKey::Symbol(crux::symbol::well_known("toPrimitive")),
        *value,
    )?;
    if !matches!(exotic.kind(), ValueKind::Undefined | ValueKind::Null) {
        if !crux::value::is_callable(&exotic) {
            return Err(JsError::new(
                ErrorKind::TypeError,
                "Symbol.toPrimitive is not a function".into(),
            ));
        }
        let hint_text = match hint {
            crux::convert::ToPrimitiveHint::String => "string",
            crux::convert::ToPrimitiveHint::Default => "default",
            crux::convert::ToPrimitiveHint::Number => "number",
        };
        let result = crate::function::call(
            agent,
            &exotic,
            *value,
            &[Value::String(Handle::new(JsString::from_utf8(hint_text)))],
        )?;
        if matches!(result.kind(), ValueKind::Object(_) | ValueKind::Function(_)) {
            return Err(JsError::new(
                ErrorKind::TypeError,
                "Cannot convert object to primitive value".into(),
            ));
        }
        return Ok(result);
    }
    // OrdinaryToPrimitive: only the string hint prefers toString; "default"
    // and "number" both try valueOf first.
    let (first, second) = match hint {
        crux::convert::ToPrimitiveHint::String => ("toString", "valueOf"),
        crux::convert::ToPrimitiveHint::Default | crux::convert::ToPrimitiveHint::Number => {
            ("valueOf", "toString")
        }
    };
    for name in [first, second] {
        let method = get_property_key(agent, value, &PropertyKey::from_utf8(name), *value)?;
        if crux::value::is_callable(&method) {
            let result = crate::function::call(agent, &method, *value, &[])?;
            if !matches!(result.kind(), ValueKind::Object(_) | ValueKind::Function(_)) {
                return Ok(result);
            }
        }
    }
    Err(JsError::new(
        ErrorKind::TypeError,
        "Cannot convert object to primitive value".into(),
    ))
}

/// ToString (spec 7.1.17) with agent dispatch for object receivers.
pub fn to_string(agent: &mut Agent, value: &Value) -> Result<JsString, JsError> {
    match value.kind() {
        ValueKind::Object(_) | ValueKind::Function(_) => {
            let prim = to_primitive(agent, value, crux::convert::ToPrimitiveHint::String)?;
            to_string(agent, &prim)
        }
        _ => crux::convert::to_string(value),
    }
}

/// ToNumber (spec 7.1.4) with agent dispatch for object receivers.
pub fn to_number(agent: &mut Agent, value: &Value) -> Result<f64, JsError> {
    match value.kind() {
        ValueKind::Object(_) | ValueKind::Function(_) => {
            let prim = to_primitive(agent, value, crux::convert::ToPrimitiveHint::Number)?;
            to_number(agent, &prim)
        }
        _ => crux::convert::to_number(value),
    }
}

/// ToPropertyKey (spec 7.1.20) with agent dispatch for object receivers.
pub fn to_property_key(agent: &mut Agent, value: &Value) -> Result<PropertyKey, JsError> {
    // Primitives need no ToPrimitive and only a narrow ToString, so the common
    // key kinds skip both: a String key resolves through the agent's string-box
    // -> atom cell (the same table the compiled computed-read probe reads;
    // strings are immutable and the interner append-only, so the cell never
    // goes stale), a canonical Number index uses the memoized index atom
    // without formatting the number, and the remaining literal keys are
    // interned directly instead of building a `JsString` first.
    match value.kind() {
        ValueKind::String(s) => {
            let bits = value.bits();
            if let Some(cell) = agent
                .roots
                .computed_read_cells
                .get(crate::ir::computed_read_cell_index(bits))
            {
                let cached = cell.get();
                if cached.key.bits() == bits {
                    return Ok(PropertyKey::String(cached.atom));
                }
                let atom = crux::intern(s.as_slice());
                cell.set(crate::ir::ComputedReadCell { key: *value, atom });
                return Ok(PropertyKey::String(atom));
            }
            return Ok(PropertyKey::String(crux::intern(s.as_slice())));
        }
        ValueKind::Number(number) => {
            if let Some(index) = crux::convert::canonical_index(number) {
                return Ok(PropertyKey::String(crux::string::index_atom(index)));
            }
        }
        ValueKind::Symbol(sym) => return Ok(PropertyKey::Symbol(sym)),
        ValueKind::Undefined => {
            return Ok(PropertyKey::String(intern_utf8("undefined")));
        }
        ValueKind::Null => return Ok(PropertyKey::String(intern_utf8("null"))),
        ValueKind::Boolean(true) => return Ok(PropertyKey::String(intern_utf8("true"))),
        ValueKind::Boolean(false) => return Ok(PropertyKey::String(intern_utf8("false"))),
        _ => {}
    }
    let key = to_primitive(agent, value, crux::convert::ToPrimitiveHint::String)?;
    match key.kind() {
        ValueKind::Symbol(sym) => Ok(PropertyKey::Symbol(sym)),
        _ => {
            let text = to_string(agent, &key)?;
            Ok(PropertyKey::String(crux::intern(text.as_slice())))
        }
    }
}

/// ToIndex (spec 7.1.5) with the agent-aware ToNumber, so an object offset
/// reaches its valueOf/toString through the agent's dispatch (crux cannot
/// invoke the default built-in methods).
pub fn to_index(agent: &mut Agent, value: &Value) -> Result<u64, JsError> {
    let number = to_number(agent, value)?;
    crux::convert::to_index(&Value::Number(number))
}

/// ToBigInt (spec 7.1.16) with agent dispatch for object receivers.
pub fn to_big_int(agent: &mut Agent, value: &Value) -> Result<crux::BigInt, JsError> {
    let prim = to_primitive(agent, value, crux::convert::ToPrimitiveHint::Number)?;
    match prim.kind() {
        ValueKind::Undefined | ValueKind::Null => Err(JsError::new(
            ErrorKind::TypeError,
            "Cannot convert undefined or null to a BigInt".into(),
        )),
        ValueKind::Boolean(true) => Ok(crux::BigInt::from(1u64)),
        ValueKind::Boolean(false) => Ok(crux::BigInt::from(0u64)),
        ValueKind::BigInt(b) => Ok(b.as_ref().clone()),
        ValueKind::String(_) => crux::convert::to_big_int(&prim),
        // spec 7.1.17 ToBigInt: a Number throws a TypeError (the integral
        // NumberToBigInt case belongs to the BigInt() constructor and the
        // TypedArray constructor paths, which special-case Numbers).
        ValueKind::Number(_) => Err(JsError::new(
            ErrorKind::TypeError,
            "Cannot convert a Number to a BigInt".into(),
        )),
        ValueKind::Symbol(_) => Err(JsError::new(
            ErrorKind::TypeError,
            "Cannot convert a Symbol to a BigInt".into(),
        )),
        ValueKind::Object(_) | ValueKind::Function(_) => Err(JsError::new(
            ErrorKind::TypeError,
            "Cannot convert an object to a BigInt".into(),
        )),
    }
}

/// ToObject (spec 7.1.19): box a primitive; null/undefined throw. Boolean
/// and Symbol boxes carry their wrapped value in the agent tables so
/// `valueOf`/`toString`/`description` read it back; the Number/BigInt
/// wrappers arrive with their phases, until then the value rides in a plain
/// %Object.prototype% object.
pub fn to_object(agent: &mut Agent, value: &Value) -> Result<Value, JsError> {
    let realm = agent.current_realm()?;
    match value.kind() {
        ValueKind::Object(obj) => Ok(Value::Object(obj)),
        ValueKind::Function(function) => Ok(Value::Function(function)),
        ValueKind::Null | ValueKind::Undefined => Err(JsError::new(
            ErrorKind::TypeError,
            "Cannot convert undefined or null to object".into(),
        )),
        ValueKind::String(s) => {
            let proto = realm
                .intrinsics
                .get("%String.prototype%")
                .and_then(|v| as_object(&v));
            Ok(Value::Object(JsObject::string_create(
                s.as_ref().clone(),
                proto,
            )?))
        }
        ValueKind::Boolean(b) => {
            let proto = realm
                .intrinsics
                .get("%Boolean.prototype%")
                .and_then(|v| as_object(&v));
            let object = JsObject::ordinary_object_create(proto);
            // The wrapper is only a Rust local across `insert`/boxing work.
            let mut roots = crux::heap::RootScope::new();
            roots.root_box(object);
            object.set_boxed_primitive(crux::object::BoxedPrimitive::Boolean(b));
            agent.boolean_data.insert(object.id(), b);
            Ok(Value::Object(object))
        }
        ValueKind::Symbol(symbol) => {
            let proto = realm
                .intrinsics
                .get("%Symbol.prototype%")
                .and_then(|v| as_object(&v));
            let object = JsObject::ordinary_object_create(proto);
            let mut roots = crux::heap::RootScope::new();
            roots.root_box(object);
            agent.register_symbol(object.id(), symbol.as_ref().clone());
            Ok(Value::Object(object))
        }
        ValueKind::Number(n) => {
            let proto = realm
                .intrinsics
                .get("%Number.prototype%")
                .and_then(|v| as_object(&v));
            let object = JsObject::ordinary_object_create(proto);
            let mut roots = crux::heap::RootScope::new();
            roots.root_box(object);
            object.set_boxed_primitive(crux::object::BoxedPrimitive::Number(n));
            agent.number_data.insert(object.id(), n);
            Ok(Value::Object(object))
        }
        ValueKind::BigInt(b) => {
            let proto = realm
                .intrinsics
                .get("%BigInt.prototype%")
                .and_then(|v| as_object(&v));
            let object = JsObject::ordinary_object_create(proto);
            // Boxing the primitive allocates a BigInt box, which would
            // otherwise sweep the fresh wrapper before `register_bigint`
            // reads its id.
            let mut roots = crux::heap::RootScope::new();
            roots.root_box(object);
            object.set_boxed_primitive(crux::object::BoxedPrimitive::BigInt(Handle::new(
                b.as_ref().clone(),
            )));
            agent.register_bigint(object.id(), b.as_ref().clone());
            Ok(Value::Object(object))
        }
    }
}

/// The Annex-B hoistable spans an activation has recorded, allocated on the
/// first one — nearly no activation records any.
pub type AnnexBHoistable = std::cell::RefCell<Option<Box<std::collections::HashSet<(u32, u32)>>>>;

/// A shared handle to a call's argument values: the activation's `call_args`
/// slice and a deferred arguments-object marker can both point at the same
/// allocation without copying. Empty arguments use `None`, so the common
/// no-argument call allocates nothing (an `Rc<[Value]>` would have to allocate
/// even for length zero).
#[derive(Debug, Clone, Default)]
pub struct CallArgs(Option<std::rc::Rc<[Value]>>);

impl CallArgs {
    /// One allocation for a non-empty argument list; none for an empty one.
    pub fn from_slice(args: &[Value]) -> Self {
        if args.is_empty() {
            Self(None)
        } else {
            Self(Some(std::rc::Rc::from(args)))
        }
    }

    pub fn as_slice(&self) -> &[Value] {
        self.0.as_deref().unwrap_or(&[])
    }

    pub fn clear(&mut self) {
        self.0 = None;
    }
}

impl std::ops::Deref for CallArgs {
    type Target = [Value];

    fn deref(&self) -> &[Value] {
        self.as_slice()
    }
}

impl Trace for CallArgs {
    fn trace(&self, visit: &mut dyn FnMut(GcAny)) {
        if let Some(args) = &self.0 {
            for value in args.iter() {
                value.trace(visit);
            }
        }
    }
}

/// The activation's arguments-object state (spec 10.4.4 and the legacy
/// `Function.prototype.arguments` accessor). `Unset` is the common case: no
/// object has been materialized (or the activation never exposes one). `Live`
/// holds the object once built. `Deferred` marks a body whose `arguments`
/// object was elided at entry; the legacy accessor materializes the exact
/// object on demand from the activation's shared argument values. The state is
/// allocation-free in the steady state: `Deferred` only clones the `CallArgs`
/// handle.
#[derive(Debug, Clone, Default)]
pub enum ArgumentsState {
    #[default]
    Unset,
    Live(Value),
    Deferred(CallArgs),
}

impl Trace for ArgumentsState {
    fn trace(&self, visit: &mut dyn FnMut(GcAny)) {
        match self {
            ArgumentsState::Unset => {}
            ArgumentsState::Live(value) => value.trace(visit),
            ArgumentsState::Deferred(args) => args.trace(visit),
        }
    }
}

/// The active script or module (spec 9.4.2): what the running code came from.
#[derive(Debug, Clone)]
pub enum ScriptOrModule {
    Script(Handle<ScriptRecord>),
    Module(Handle<crate::module::SourceTextModule>),
}

impl Trace for ScriptOrModule {
    fn trace(&self, visit: &mut dyn FnMut(GcAny)) {
        match self {
            ScriptOrModule::Script(script) => script.trace(visit),
            ScriptOrModule::Module(module) => module.trace(visit),
        }
    }
}

/// An execution context (spec 9.4 tables): the Function, Realm,
/// ScriptOrModule, LexicalEnvironment, VariableEnvironment, and
/// PrivateEnvironment components.
#[derive(Debug, Clone)]
pub struct ExecutionContext {
    pub function: Option<Value>,
    pub realm: Handle<Realm>,
    pub script_or_module: Option<ScriptOrModule>,
    pub lexical_environment: EnvRef,
    pub variable_environment: EnvRef,
    pub private_environment: Option<Handle<PrivateEnvironment>>,
    /// The source text of the code currently running, when known — used to
    /// capture exact function sources for `Function.prototype.toString`.
    /// Shared (`Rc`) because this field rides on every call's context: by value
    /// a `JsString` is 48 bytes of inline small-string buffer, so four words of
    /// every context copy.
    pub source: Option<std::rc::Rc<JsString>>,
    /// The site the code in this context is at: the call that entered the
    /// callee running now, or the throw it raised. Published by the running
    /// body (a `Step::Site`, emitted at every call and throw the compiler
    /// lowers), and read by the stack a host's error reports, which is why it
    /// is the *caller's* site that a callee's frame reports. Resolved against
    /// this context's own `source`, so a frame's `line:column` needs no other
    /// record.
    pub position: Option<crux::Span>,
    /// Annex B: the declarations whose block-level function hoist (B.3.3.x)
    /// is applicable in this execution, keyed by function span, consulted by
    /// B.3.2.1 at block entry. Lazily allocated: nearly every activation never
    /// records one, and as an inline `HashSet` it was 48 bytes of the 208-byte
    /// context that every call and every resume copies.
    pub annex_b_hoistable: AnnexBHoistable,
    /// The activation's arguments-object state: recorded when materialized —
    /// by function instantiation (environment path) or `Step::CreateArguments`
    /// (certified path) — or deferred by `Step::DeferArguments` so the legacy
    /// `Function.prototype.arguments` accessor can materialize it on demand.
    /// The accessor serves it while this activation runs, so a body that never
    /// names `arguments` still exposes the object to `f.arguments`.
    pub arguments_state: std::cell::RefCell<ArgumentsState>,
}

impl ExecutionContext {
    /// Whether the block-level function at `(start, end)` may Annex-B hoist in
    /// this execution (B.3.3.x, consulted at block entry).
    pub(crate) fn annex_b_hoists(&self, span: (u32, u32)) -> bool {
        self.annex_b_hoistable
            .borrow()
            .as_ref()
            .is_some_and(|set| set.contains(&span))
    }

    /// Record that the block-level function at `(start, end)` may Annex-B
    /// hoist in this execution.
    pub(crate) fn note_annex_b_hoist(&self, span: (u32, u32)) {
        self.annex_b_hoistable
            .borrow_mut()
            .get_or_insert_with(Default::default)
            .insert(span);
    }
}

impl Trace for ExecutionContext {
    fn trace(&self, visit: &mut dyn FnMut(GcAny)) {
        self.function.trace(visit);
        self.realm.trace(visit);
        self.script_or_module.trace(visit);
        self.lexical_environment.trace(visit);
        self.variable_environment.trace(visit);
        self.private_environment.trace(visit);
        self.source.trace(visit);
        self.arguments_state.trace(visit);
    }
}

/// A PrivateEnvironment Record (spec 9.2.1): the Private Names declared by
/// the nearest containing class. Used by class evaluation (Phase 7).
#[derive(Debug, Default)]
pub struct PrivateEnvironment {
    pub outer: Option<Handle<PrivateEnvironment>>,
    pub names: RefCell<Vec<PrivateName>>,
}

impl Trace for PrivateEnvironment {
    fn trace(&self, visit: &mut dyn FnMut(GcAny)) {
        if let Some(outer) = &self.outer {
            outer.trace(visit);
        }
        // `names` is a RefCell: `RefCell<T>`'s trace skips a cell that is
        // mutably borrowed mid-collection (per-allocation `--gc-stress`) and
        // aborts the sweep instead of panicking.
        self.names.trace(visit);
    }
}

/// A Private Name (spec 9.2.1 table): a unique id plus its description.
#[derive(Debug, Clone)]
pub struct PrivateName {
    pub id: u64,
    pub description: JsString,
}

impl Trace for PrivateName {
    fn trace(&self, visit: &mut dyn FnMut(GcAny)) {
        // A PrivateName description is a JsString by value; a rope description
        // has heap edges.
        self.description.trace(visit);
    }
}

static NEXT_PRIVATE_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

/// A fresh Private Name for a class body (unique per class definition).
pub fn new_private_name(description: JsString) -> PrivateName {
    PrivateName {
        id: NEXT_PRIVATE_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
        description,
    }
}

/// A Private Name whose id a blob carried.
///
/// A restored instance's `[[PrivateElements]]` are keyed by the id the writing
/// class declared, so a restored method's by-description resolution has to
/// answer that same id rather than a fresh one — see
/// [`reserve_private_ids`] for why the two cannot collide afterwards.
pub fn carried_private_name(description: JsString, id: u64) -> PrivateName {
    PrivateName { id, description }
}

/// Raise the private-name counter above `id`.
///
/// Ids are process-wide ([`NEXT_PRIVATE_ID`] starts at 1 in every process), so a
/// carried id and a freshly minted one can name different classes. Called for
/// every id a blob carries, before the load mints any of its own.
pub fn reserve_private_ids(above: u64) {
    NEXT_PRIVATE_ID.fetch_max(above, std::sync::atomic::Ordering::Relaxed);
}

/// NewPrivateEnvironment (spec 9.2.1.1).
pub fn new_private_environment(
    outer: Option<Handle<PrivateEnvironment>>,
) -> Handle<PrivateEnvironment> {
    Handle::new(PrivateEnvironment {
        outer,
        names: RefCell::new(Vec::new()),
    })
}

/// ResolvePrivateIdentifier (spec 9.2.1.2): the Private Name with the given
/// description, searching outer private environments.
pub fn resolve_private_identifier(
    private_env: &Handle<PrivateEnvironment>,
    identifier: &JsString,
) -> Result<PrivateName, JsError> {
    let mut current: Option<&Handle<PrivateEnvironment>> = Some(private_env);
    while let Some(env) = current {
        if let Some(name) = env
            .names
            .borrow()
            .iter()
            .find(|n| &n.description == identifier)
        {
            return Ok(name.clone());
        }
        current = env.outer.as_ref();
    }
    Err(JsError::new(
        ErrorKind::SyntaxError,
        format!(
            "Private field {:?} is not declared",
            identifier.to_string_lossy()
        ),
    ))
}

/// The base of a Reference Record (spec 6.2.5): an Environment Record, an
/// object value (member-expression references), or the unresolvable
/// sentinel.
#[derive(Debug, Clone)]
pub enum ReferenceBase {
    Environment(EnvRef),
    /// A property reference: the receiver of the [[Get]]/[[Set]].
    Value(Value),
    Unresolvable,
}

/// A Reference Record (spec 6.2.5). The referenced name is a property key
/// (a String for identifier bindings, a String or Symbol for member
/// accesses).
#[derive(Debug, Clone)]
pub struct Reference {
    pub base: ReferenceBase,
    pub name: crux::property::PropertyKey,
    pub strict: bool,
    /// [[ThisValue]]: present only for `super` property references, so
    /// method calls through `super` receive the current `this` instead of
    /// the super base (spec 13.3.6.2).
    pub this_value: Option<Value>,
    /// The Private Name's id for `this.#x` references; `name` is unused
    /// when set (private access is not a property reference).
    pub private_name: Option<u64>,
}

impl Trace for ReferenceBase {
    fn trace(&self, visit: &mut dyn FnMut(GcAny)) {
        match self {
            ReferenceBase::Environment(env) => env.trace(visit),
            ReferenceBase::Value(value) => value.trace(visit),
            ReferenceBase::Unresolvable => {}
        }
    }
}

impl Trace for Reference {
    fn trace(&self, visit: &mut dyn FnMut(GcAny)) {
        self.base.trace(visit);
        self.name.trace(visit);
        if let Some(value) = &self.this_value {
            value.trace(visit);
        }
    }
}

/// The property key of a reference.
pub fn reference_key(reference: &Reference) -> &crux::property::PropertyKey {
    &reference.name
}

/// The string name of a String-keyed reference (environment bindings are
/// always String-keyed).
fn string_name(key: &crux::property::PropertyKey) -> JsString {
    match key {
        crux::property::PropertyKey::String(id) => crux::lookup(*id),
        crux::property::PropertyKey::Symbol(_) => JsString::from_utf8(""),
    }
}

fn reference_key_for(atom: Option<crux::AtomId>, name: &JsString) -> crux::property::PropertyKey {
    match atom {
        Some(id) => crux::property::PropertyKey::String(id),
        None => crux::property::PropertyKey::from_js_string(name),
    }
}

fn identifier_reference(
    env: Option<EnvRef>,
    name: &JsString,
    atom: Option<crux::AtomId>,
    strict: bool,
) -> Result<Reference, JsError> {
    let mut current = env;
    loop {
        let Some(env_record) = current else {
            return Ok(Reference {
                base: ReferenceBase::Unresolvable,
                name: reference_key_for(atom, name),
                strict,
                this_value: None,
                private_name: None,
            });
        };
        if env_record.has_binding(name)? {
            return Ok(Reference {
                base: ReferenceBase::Environment(env_record),
                name: reference_key_for(atom, name),
                strict,
                this_value: None,
                private_name: None,
            });
        }
        current = env_record.outer();
    }
}

/// GetIdentifierReference (spec 9.2.7.1): walks the environment chain from
/// `env` looking for a binding of `name`.
pub fn get_identifier_reference(
    env: Option<EnvRef>,
    name: &JsString,
    strict: bool,
) -> Result<Reference, JsError> {
    identifier_reference(env, name, None, strict)
}

/// spec 6.2.5.4 GetValue on a Reference Record. Accessor properties whose
/// getter is an ECMAScript function dispatch through the agent, and private
/// member references resolve through PrivateGet.
pub fn get_value(agent: &mut Agent, reference: &Reference) -> Result<Value, JsError> {
    if let Some(name_id) = reference.private_name {
        let ReferenceBase::Value(base) = &reference.base else {
            unreachable!("private references are property references")
        };
        return private_get(agent, base, name_id);
    }
    match &reference.base {
        ReferenceBase::Environment(env) => {
            env.get_binding_value(&string_name(&reference.name), reference.strict)
        }
        ReferenceBase::Value(base) => {
            // super references carry the receiver in [[ThisValue]] (spec
            // 13.3.6.2): a getter sees the current `this`, not the super
            // base.
            get_property_key(agent, base, &reference.name, get_this_value(reference))
        }
        ReferenceBase::Unresolvable => Err(undefined_error(&string_name(&reference.name))),
    }
}

/// GetValue restricted to callable values (spec 7.3.12 GetValue): used by
/// call evaluation to reject non-callable callees.
pub fn get_value_callable(agent: &mut Agent, reference: &Reference) -> Result<Value, JsError> {
    let value = get_value(agent, reference)?;
    if crux::value::is_callable(&value) {
        Ok(value)
    } else {
        Err(JsError::new(
            ErrorKind::TypeError,
            format!("{} is not a function", crux::value::type_of(&value)),
        ))
    }
}

/// `base.[[Get]](P, receiver)` through a language value.
pub fn get_property(
    agent: &mut Agent,
    base: &Value,
    key: &crux::string::JsString,
    receiver: Value,
) -> Result<Value, JsError> {
    get_property_key(
        agent,
        base,
        &crux::property::PropertyKey::from_js_string(key),
        receiver,
    )
}

/// `base.[[Get]](P, receiver)` for any property key (string or symbol).
pub fn get_property_key(
    agent: &mut Agent,
    base: &Value,
    key: &crux::property::PropertyKey,
    receiver: Value,
) -> Result<Value, JsError> {
    // Module namespace objects read their exported bindings through the
    // module environment (spec 10.4.6.1). A deferred namespace triggers its
    // module's synchronous evaluation first (import-defer).
    if let ValueKind::Object(obj) = base.kind()
        && matches!(obj.kind, crux::object::ObjectKind::ModuleNamespace(_))
    {
        crate::module::ensure_deferred_namespace_evaluation_key(agent, &obj, key)?;
        let Some(module) = agent
            .module_namespace(obj.id())
            .or_else(|| agent.deferred_namespace(obj.id()))
        else {
            return Ok(Value::Undefined);
        };
        // Symbol.toStringTag (spec 28.3.1): a data property on the namespace.
        if let crux::property::PropertyKey::Symbol(symbol) = key
            && symbol.id == crux::symbol::well_known("toStringTag").id
        {
            let tag = if agent
                .roots
                .deferred_namespaces
                .borrow()
                .contains_key(&obj.id())
            {
                "Deferred Module"
            } else {
                "Module"
            };
            return Ok(Value::String(Handle::new(JsString::from_utf8(tag))));
        }
        let crux::property::PropertyKey::String(id) = key else {
            return Ok(Value::Undefined);
        };
        let name = crux::lookup(*id);
        if name == JsString::from_utf8("Symbol.toStringTag") {
            return Ok(Value::Undefined);
        }
        return crate::module::namespace_get(agent, &module, &name);
    }
    match base.kind() {
        ValueKind::Object(obj) => {
            let plain = matches!(
                obj.kind,
                crux::object::ObjectKind::Ordinary | crux::object::ObjectKind::Array(_)
            );
            // Fast path: an own data property on a plain object — nothing on
            // the prototype chain can fire, so skip the accessor scan and the
            // exotic dispatch. The receiver is only meaningful to accessors
            // and the arguments mapping, both excluded here.
            if plain {
                match obj.get_own_property_key(key)? {
                    Some(property) => match property.kind {
                        crux::object::PropertyKind::Data { value, .. } => return Ok(value),
                        // An own accessor is authoritative: nothing on the chain can
                        // shadow it, so the getter runs without the
                        // `find_ecma_accessor` walk (which would look the same
                        // property up again). A missing or non-callable getter is
                        // left to the general path below, which answers exactly.
                        crux::object::PropertyKind::Accessor { get, .. } => {
                            if !get.is_undefined() && crux::value::is_callable(&get) {
                                return crate::function::call_callback(agent, &get, receiver, &[]);
                            }
                        }
                    },
                    // Fast path: on an own miss, an immediate plain prototype
                    // holding an own data property answers OrdinaryGet on its
                    // own — the receiver is irrelevant, no accessor can fire,
                    // and nothing further up the chain can shadow it. Covers
                    // the common inherited-method read (e.g. `re.exec`) in one
                    // walk instead of the accessor scan plus a second walk.
                    None => {
                        if let Some(proto) = obj.get_prototype_of()?
                            && matches!(
                                proto.kind,
                                crux::object::ObjectKind::Ordinary
                                    | crux::object::ObjectKind::Array(_)
                            )
                            && let Some(property) = proto.get_own_property_key(key)?
                            && let crux::object::PropertyKind::Data { value, .. } = property.kind
                        {
                            return Ok(value);
                        }
                    }
                }
            }
            // Accessors whose getter is an ECMAScript function cannot be
            // invoked by the crux layer (the body lives in the agent);
            // dispatch them through the evaluator (spec 8.12.2 step 6.b). The
            // Integer-Indexed exotic [[Get]] intercepts canonical numeric
            // index keys, so the dispatch must not run for them (the prototype
            // chain is not consulted).
            let typed_array_index = matches!(obj.kind, crux::object::ObjectKind::IntegerIndexed(_))
                && crux::object::is_canonical_index_key(key);
            if !typed_array_index
                && let Some(getter) = find_ecma_accessor(agent, &obj, key, AccessorKind::Get)?
            {
                return crate::function::call_callback(agent, &getter, receiver, &[]);
            }
            obj.get_with_receiver_key(key, receiver)
        }
        ValueKind::Function(f) => {
            // Lazy `prototype`: a pending function's own `prototype` property
            // is materialized on first observation (every full-get read of a
            // function property funnels here when the member cells miss —
            // user `f.prototype`, `instanceof`, species paths, the construct
            // fallback).
            crate::function::maybe_materialize_deferred_own(agent, &f.object, key)?;
            if let Some(getter) = find_ecma_accessor(agent, &f.object, key, AccessorKind::Get)? {
                return crate::function::call_callback(agent, &getter, receiver, &[]);
            }
            f.object.get_with_receiver_key(key, receiver)
        }
        _ => {
            // Primitive bases are boxed for the property read (spec 7.3.2
            // step 5.b), but the receiver stays the primitive: accessors see
            // `this` as the primitive (spec 10.4.3.4 StringExoticObject.
            // [[Get]] passes Receiver through to OrdinaryGet). The interpreter
            // does not reach this arm for a primitive member read —
            // `Vm::get_primitive_member` (ir.rs) serves those without the
            // wrapper — so this is the exact, boxed fallback for direct
            // callers of this operation.
            let object = to_object(agent, base)?;
            get_property_key(agent, &object, key, receiver)
        }
    }
}

/// Which half of an accessor property the runtime dispatches for.
#[derive(Clone, Copy)]
enum AccessorKind {
    Get,
    Set,
}

/// The first accessor on the prototype chain for `key` whose getter/setter
/// is an ECMAScript function. `None` when the chain holds no such accessor,
/// so the crux [[Get]]/[[Set]] handles data and builtin-accessor properties.
/// The first accessor on the prototype chain for `key` whose getter/setter
/// is callable. `None` when the chain holds no such accessor, so the crux
/// [[Get]]/[[Set]] handles plain data properties. Both ECMAScript accessors
/// and agent-dispatched builtins are returned; the caller runs them through
/// `runtime::function::call`, which handles either kind.
fn find_ecma_accessor(
    agent: &mut Agent,
    object: &crux::object::JsObject,
    key: &crux::property::PropertyKey,
    which: AccessorKind,
) -> Result<Option<Value>, JsError> {
    // The starting object may be an owned JsObject (a Function's object
    // part); prototype links are Handles.
    let mut prototype: Option<Handle<crux::object::JsObject>> = None;
    loop {
        let obj = match &prototype {
            None => object,
            Some(handle) => handle,
        };
        // A deferred namespace in the chain triggers its module's evaluation
        // on a non-symbol-like access (import-defer [[GetOwnProperty]]).
        crate::module::ensure_deferred_namespace_evaluation_key(agent, obj, key)?;
        // A proxy's [[Get]]/[[Set]] runs the handler's trap exactly once
        // (spec 10.5.8/10.5.9 step 2), and the crux path can invoke an
        // ECMAScript getter/setter itself, so the pre-walk must not look the
        // trap up (a handler that is itself a proxy or has an accessor for
        // the trap name would observe the second lookup). The crux [[Get]]
        // also forwards to the target when the trap is absent.
        if matches!(obj.kind, crux::object::ObjectKind::Proxy(_)) {
            return Ok(None);
        }
        // The Integer-Indexed exotic intercepts canonical numeric index keys
        // (its [[Get]]/[[Set]] do not consult the prototype chain), so
        // neither its own nor any inherited accessor fires for them.
        if matches!(obj.kind, crux::object::ObjectKind::IntegerIndexed(_))
            && crux::object::is_canonical_index_key(key)
        {
            return Ok(None);
        }
        if let Some(property) = obj.get_own_property_key(key)? {
            let crux::object::PropertyKind::Accessor { get, set } = property.kind else {
                return Ok(None);
            };
            let accessor = match which {
                AccessorKind::Get => get,
                AccessorKind::Set => set,
            };
            // The comment above promises a *callable* accessor; a stored
            // `undefined` getter/setter (an accessor redefine with
            // `get: undefined`) must fall through to the crux [[Get]]/[[Set]],
            // which returns undefined / ignores the write.
            if accessor.is_undefined() || !crux::value::is_callable(&accessor) {
                return Ok(None);
            }
            return Ok(Some(accessor));
        }
        match obj.get_prototype_of()? {
            Some(proto) => prototype = Some(proto),
            None => return Ok(None),
        }
    }
}

/// spec 6.2.5.6 PutValue: strict mode throws on unresolvable references and
/// failed object writes; sloppy mode creates a global property instead.
/// Accessor properties with ECMAScript-function setters and private member
/// references dispatch through the evaluator.
pub fn put_value(agent: &mut Agent, reference: &Reference, value: Value) -> Result<(), JsError> {
    if let Some(name_id) = reference.private_name {
        let ReferenceBase::Value(base) = &reference.base else {
            unreachable!("private references are property references")
        };
        return private_set(agent, base, name_id, value);
    }
    match &reference.base {
        ReferenceBase::Environment(env) => {
            // Creating the binding allocates (a global object record's property),
            // and `value` is held in a Rust local across it. A bare `Value` is
            // not a root under precise roots, so register it for the store.
            let mut roots = crux::heap::RootScope::new();
            roots.root_value(value);
            env.set_mutable_binding(&string_name(&reference.name), value, reference.strict)
        }
        ReferenceBase::Value(base) => {
            let key = &reference.name;
            // L1a warm-store fast path: a member write to a plain
            // object/function whose own `name` is a writable data property
            // (validated by the store cell's (id, name, generation) match)
            // stores directly into the property vector — an own writable
            // data property shadows the entire chain (spec 7.3.3 step 3
            // consults the chain only when the own property is absent), so
            // the namespace/receiver probes, the primitive boxing, the
            // accessor chain walk, and the descriptor machinery below are
            // all skipped. Only for receiver == base (a plain member
            // reference) on an Ordinary object/function.
            if let PropertyKey::String(atom) = key
                && reference.this_value.is_none()
                && crate::ir::Vm::warm_store_put(agent, base, *atom, value)
            {
                return Ok(());
            }
            // ModuleNamespace [[Set]] (spec 10.4.6.5): a direct write returns
            // false without consulting the exports or the prototype chain —
            // a (deferred) namespace never triggers evaluation on `[[Set]]`,
            // and the write fails (TypeError in strict mode).
            let base_is_namespace = match base.kind() {
                ValueKind::Object(obj) => {
                    matches!(obj.kind, crux::object::ObjectKind::ModuleNamespace(_))
                }
                ValueKind::Function(f) => {
                    matches!(f.object.kind, crux::object::ObjectKind::ModuleNamespace(_))
                }
                _ => false,
            };
            if base_is_namespace {
                return if reference.strict {
                    Err(JsError::new(
                        ErrorKind::TypeError,
                        format!(
                            "Cannot assign to read only property {:?}",
                            key.display_string()
                        ),
                    ))
                } else {
                    Ok(())
                };
            }
            // OrdinarySetWithOwnDescriptor (spec 7.3.3 step 2.c) reads the
            // receiver's own descriptor when the property is a data descriptor
            // or absent from the chain. A module-namespace receiver's
            // descriptor reads the live binding: an uninitialized export
            // throws a ReferenceError. An accessor in the chain runs its
            // setter instead (no receiver read), so it is not pre-empted.
            if let ValueKind::Object(obj) = get_this_value(reference).kind()
                && matches!(obj.kind, crux::object::ObjectKind::ModuleNamespace(_))
                && let PropertyKey::String(id) = key
                && let Some(module) = agent
                    .module_namespace(obj.id())
                    .or_else(|| agent.deferred_namespace(obj.id()))
            {
                // A deferred namespace's [[Set]] returns false without
                // consulting the exports (import-defer): a direct write does
                // not trigger evaluation.
                let mut probe =
                    if matches!(base.kind(), ValueKind::Object(_) | ValueKind::Function(_)) {
                        Some(*base)
                    } else {
                        to_object(agent, base).ok()
                    };
                let mut accessor_in_chain = false;
                while let Some(obj) = probe
                    && let Some(obj) = obj.as_object()
                {
                    match obj.get_own_property_key(key)? {
                        Some(prop) if prop.is_accessor() => {
                            accessor_in_chain = true;
                            break;
                        }
                        Some(_) | None => {
                            probe = obj.get_prototype_of()?.map(Value::Object);
                        }
                    }
                }
                if !accessor_in_chain {
                    // The receiver's own-descriptor read
                    // (OrdinarySetWithOwnDescriptor step 2.c.vii) triggers a
                    // deferred namespace's evaluation for non-symbol-like keys
                    // (import-defer [[GetOwnProperty]]).
                    crate::module::ensure_deferred_namespace_evaluation_key(agent, &obj, key)?;
                    crate::module::namespace_get(agent, &module, &crux::lookup(*id))?;
                }
            }
            // Primitive bases are boxed for the write (spec 7.3.6 step 5.b),
            // but the receiver stays the primitive: an inherited accessor
            // setter sees `this` as the primitive, and a write that reaches
            // the end of the chain fails (strict) instead of landing on the
            // ephemeral wrapper.
            // Lazy `prototype`: a write of a pending function's `prototype`
            // property must materialize it first — the define below would
            // otherwise create a fresh w/e/c property instead of updating the
            // fixed spec descriptor (writable, non-enumerable,
            // non-configurable) in place.
            crate::function::maybe_materialize_deferred_value(agent, base, key)?;
            // A write may CREATE an own property, which a deferred function
            // must place after its boilerplate (own-key order is observable).
            if let ValueKind::Function(function) = base.kind() {
                crate::function::ensure_function_properties(agent, &function)?;
            }
            let receiver = get_this_value(reference);
            let base = if matches!(base.kind(), ValueKind::Object(_) | ValueKind::Function(_)) {
                *base
            } else {
                to_object(agent, base)?
            };
            let result = match base.kind() {
                ValueKind::Object(obj) => {
                    let typed_array_index =
                        matches!(obj.kind, crux::object::ObjectKind::IntegerIndexed(_))
                            && crux::object::is_canonical_index_key(key);
                    if !typed_array_index
                        && let Some(setter) =
                            find_ecma_accessor(agent, &obj, key, AccessorKind::Set)?
                    {
                        crate::function::call_callback(agent, &setter, receiver, &[value])?;
                        return Ok(());
                    }
                    obj.set_with_receiver_key(key, value, receiver, reference.strict)
                }
                ValueKind::Function(f) => {
                    if let Some(setter) =
                        find_ecma_accessor(agent, &f.object, key, AccessorKind::Set)?
                    {
                        crate::function::call_callback(agent, &setter, receiver, &[value])?;
                        return Ok(());
                    }
                    f.object
                        .set_with_receiver_key(key, value, receiver, reference.strict)
                }
                _ => {
                    return Err(JsError::new(
                        ErrorKind::TypeError,
                        "to_object returned a function".into(),
                    ));
                }
            };
            // spec step 5: a failed [[Set]] is a TypeError in strict mode.
            if !result? && reference.strict {
                return Err(JsError::new(
                    ErrorKind::TypeError,
                    format!(
                        "Cannot assign to read only property {:?}",
                        key.display_string()
                    ),
                ));
            }
            // L1a: the store cell missed or was cold, so the write ran the
            // full [[Set]] above — when it left `name` an own writable data
            // property (an in-place update or a fresh define), record the
            // store cell so the next write to the same property takes the
            // warm-store fast path.
            if reference.this_value.is_none()
                && let PropertyKey::String(atom) = key
            {
                crate::ir::Vm::warm_store_record(agent, &base, *atom);
            }
            Ok(())
        }
        ReferenceBase::Unresolvable => {
            if reference.strict {
                return Err(undefined_error(&string_name(&reference.name)));
            }
            // Sloppy: Set on the global object (spec 6.2.5.6 step 3.a.ii).
            let global_env = agent.running_context()?.realm.global_env();
            global_env.set_mutable_binding(&string_name(&reference.name), value, false)
        }
    }
}

/// spec 7.3.8 DeletePropertyOrThrow.
pub fn delete_property_or_throw(agent: &mut Agent, reference: &Reference) -> Result<bool, JsError> {
    match &reference.base {
        ReferenceBase::Environment(env) => env.delete_binding(&string_name(&reference.name)),
        ReferenceBase::Value(base) => {
            let key = &reference.name;
            let deleted = match base.kind() {
                ValueKind::Object(obj) => {
                    // A deferred namespace triggers its module's evaluation on
                    // a non-symbol-like delete (import-defer).
                    crate::module::ensure_deferred_namespace_evaluation_key(agent, &obj, key)?;
                    // Lazy `prototype`: deleting a pending function's own
                    // `prototype` must see the non-configurable property (so
                    // the delete reports false, not the absent-property true).
                    crate::function::maybe_materialize_deferred_own(agent, &obj, key)?;
                    obj.delete_key(key)?
                }
                ValueKind::Function(f) => {
                    crate::function::maybe_materialize_deferred_own(agent, &f.object, key)?;
                    f.object.delete_key(key)?
                }
                // spec 13.5.1.2 step 4: DeletePropertyOrThrow wraps a
                // primitive base with ToObject first, so `delete "foo".length`
                // reports the String exotic's non-configurable property
                // (false, and a TypeError under strict mode).
                _ => {
                    let object = crate::context::to_object(agent, base)?;
                    match object.kind() {
                        ValueKind::Object(obj) => obj.delete_key(key)?,
                        _ => true,
                    }
                }
            };
            if !deleted && reference.strict {
                return Err(JsError::new(
                    ErrorKind::TypeError,
                    format!("Cannot delete property {:?}", key.display_string()),
                ));
            }
            Ok(deleted)
        }
        ReferenceBase::Unresolvable => Ok(true),
    }
}

/// spec 6.2.5.8 InitializeReferencedBinding.
pub fn initialize_referenced_binding(reference: &Reference, value: Value) -> Result<(), JsError> {
    match &reference.base {
        ReferenceBase::Environment(env) => {
            env.initialize_binding(&string_name(&reference.name), value)
        }
        ReferenceBase::Value(_) => Err(JsError::new(
            ErrorKind::ReferenceError,
            format!(
                "Cannot initialize property reference {:?}",
                reference.name.display_string()
            ),
        )),
        ReferenceBase::Unresolvable => Err(undefined_error(&string_name(&reference.name))),
    }
}

/// spec 6.2.5.10 GetThisValue: the base value of a property reference, or
/// the [[ThisValue]] carried by `super` references.
/// GetThisValue of a reference (spec 6.2.5.7): a `super` reference carries
/// its own receiver, a property reference's base is the receiver, and an
/// environment reference is the environment's WithBaseObject — the binding
/// object of a `with` environment, *undefined* otherwise (spec 13.3.6.1
/// step 4.b.ii).
pub fn get_this_value(reference: &Reference) -> Value {
    if let Some(this) = &reference.this_value {
        return *this;
    }
    match &reference.base {
        ReferenceBase::Value(base) => *base,
        ReferenceBase::Environment(env) => env.with_base_object(),
        ReferenceBase::Unresolvable => Value::Undefined,
    }
}

fn undefined_error(name: &JsString) -> JsError {
    JsError::new(
        ErrorKind::ReferenceError,
        format!("{:?} is not defined", name.to_string_lossy()),
    )
}

/// spec 9.4.1 GetActiveScriptOrModule: the topmost execution context whose
/// ScriptOrModule is not null, if any.
pub fn get_active_script_or_module(agent: &Agent) -> Option<ScriptOrModule> {
    agent.roots.execution_context_stack.with(|stack| {
        stack
            .iter()
            .rev()
            .find_map(|context| context.script_or_module.clone())
    })
}

/// spec 9.4.2 ResolveBinding.
pub fn resolve_binding(agent: &Agent, name: &JsString, strict: bool) -> Result<Reference, JsError> {
    let env = agent.running_context()?.lexical_environment;
    get_identifier_reference(Some(env), name, strict)
}

/// [`resolve_binding`] for a name already held as an atom: the reference keeps
/// the atom instead of re-interning its text.
pub fn resolve_binding_atom(
    agent: &Agent,
    name: crux::AtomId,
    strict: bool,
) -> Result<Reference, JsError> {
    let env = agent.running_context()?.lexical_environment;
    resolve_binding_from_atom(env, name, strict)
}

/// [`resolve_binding`] against an explicit lexical environment, for the
/// compiled slow paths: they must resolve from the *running body's* env
/// (`Vm::lexical_env`), not the current `ExecutionContext`'s. A nested compiled
/// run on a shared `Vm` (the self-call and certified-callee lanes) sets
/// `vm.lexical_env` to the callee's env while the current context still belongs
/// to the caller, so resolving through the context would read the caller's
/// chain.
pub fn resolve_binding_from(
    env: EnvRef,
    name: &JsString,
    strict: bool,
) -> Result<Reference, JsError> {
    get_identifier_reference(Some(env), name, strict)
}

/// [`resolve_binding_from`] for a name already held as an atom.
pub fn resolve_binding_from_atom(
    env: EnvRef,
    name: crux::AtomId,
    strict: bool,
) -> Result<Reference, JsError> {
    let text = crux::lookup(name);
    identifier_reference(Some(env), &text, Some(name), strict)
}

/// spec 9.4.3 GetThisEnvironment: the innermost environment with a `this`
/// binding.
pub fn get_this_environment(agent: &Agent) -> Result<EnvRef, JsError> {
    let mut env = agent.running_context()?.lexical_environment;
    loop {
        if env.has_this_binding() {
            return Ok(env);
        }
        let Some(outer) = env.outer() else {
            return Err(JsError::new(
                ErrorKind::ReferenceError,
                "No this binding".into(),
            ));
        };
        env = outer;
    }
}

/// spec 9.4.4 ResolveThisBinding.
pub fn resolve_this_binding(agent: &Agent) -> Result<Value, JsError> {
    let env = get_this_environment(agent)?;
    env.get_this_binding()
}

/// spec 9.4.5 GetNewTarget.
pub fn get_new_target(agent: &Agent) -> Result<Value, JsError> {
    let env = get_this_environment(agent)?;
    env.get_new_target()
}

/// spec 9.4.6 GetGlobalObject.
pub fn get_global_object(agent: &Agent) -> Result<Handle<crux::object::JsObject>, JsError> {
    Ok(agent.running_context()?.realm.global_object)
}

/// Resolve a `#name` in the running context's PrivateEnvironment (spec
/// 9.2.1.2 ResolvePrivateIdentifier).
pub fn resolve_private_name(
    agent: &Agent,
    atom: crux::string::AtomId,
) -> Result<PrivateName, JsError> {
    let private_env = agent
        .running_context()?
        .private_environment
        .ok_or_else(|| {
            JsError::new(
                ErrorKind::SyntaxError,
                "Private field access is only valid inside a class".into(),
            )
        })?;
    let description = JsString::from_utf8(&format!("#{}", crux::lookup(atom).to_string_lossy()));
    resolve_private_identifier(&private_env, &description)
}

/// PrivateGet (spec 10.2.9): read a private field/method/accessor from an
/// object's [[PrivateElements]].
pub fn private_get(agent: &mut Agent, obj: &Value, name_id: u64) -> Result<Value, JsError> {
    let Some(receiver) = private_object(obj) else {
        return Err(private_access_error(name_id, "Cannot read private member"));
    };
    let Some(element) = receiver.private_element(name_id) else {
        return Err(private_access_error(name_id, "Cannot read private member"));
    };
    match element.kind {
        crux::object::PrivateElementKind::Field(value)
        | crux::object::PrivateElementKind::Method(value) => Ok(value),
        crux::object::PrivateElementKind::Accessor {
            get: Some(getter), ..
        } => crate::function::call_callback(agent, &getter, *obj, &[]),
        // spec 10.2.9 step 6.b: a private accessor with no getter throws on
        // read (e.g. a setter-only accessor, possibly shadowing a getter in
        // an outer class).
        crux::object::PrivateElementKind::Accessor { .. } => {
            Err(private_access_error(name_id, "Cannot read private member"))
        }
    }
}

/// PrivateSet (spec 10.2.11): write a private field, or invoke a private
/// accessor's setter.
pub fn private_set(
    agent: &mut Agent,
    obj: &Value,
    name_id: u64,
    value: Value,
) -> Result<(), JsError> {
    let Some(receiver) = private_object(obj) else {
        return Err(private_access_error(name_id, "Cannot write private member"));
    };
    let Some(element) = receiver.private_element(name_id) else {
        return Err(private_access_error(name_id, "Cannot write private member"));
    };
    match element.kind {
        crux::object::PrivateElementKind::Field(_) => {
            // A private field's value is an own slot like any other, so the
            // write records the object: a young value stored into an object
            // the collector has promoted must be remembered, or a minor sweeps
            // it out from under the live object (the A2 verifier's miss).
            // `private_element_add` does this on the install path; this one
            // replaces an element in place and has to do it too (the barrier
            // targets the extension box that owns the vector).
            receiver.replace_private_field(name_id, value);
            Ok(())
        }
        crux::object::PrivateElementKind::Method(_) => {
            Err(private_access_error(name_id, "Cannot write private member"))
        }
        crux::object::PrivateElementKind::Accessor {
            set: Some(setter), ..
        } => {
            crate::function::call_callback(agent, &setter, *obj, &[value])?;
            Ok(())
        }
        crux::object::PrivateElementKind::Accessor { .. } => {
            Err(private_access_error(name_id, "Cannot write private member"))
        }
    }
}

/// The object part holding [[PrivateElements]] of a language value.
fn private_object(obj: &Value) -> Option<Handle<crux::object::JsObject>> {
    if let Some(obj) = obj.as_object() {
        Some(obj)
    } else {
        obj.as_function().map(|f| f.object_handle())
    }
}

/// PrivateIn (spec 13.11.1): whether the object carries the private brand.
pub fn private_in(obj: &Value, name_id: u64) -> Result<bool, JsError> {
    match obj.kind() {
        ValueKind::Object(obj) => Ok(obj.has_private_element(name_id)),
        ValueKind::Function(function) => Ok(function.object.has_private_element(name_id)),
        _ => Ok(false),
    }
}

fn private_access_error(name_id: u64, what: &str) -> JsError {
    JsError::new(
        ErrorKind::TypeError,
        format!(
            "{what} #{} from an object whose class did not declare it",
            name_id
        ),
    )
}

/// GetSuperConstructor (spec 9.2.4.6): the active constructor's current
/// [[Prototype]] — `Object.setPrototypeOf` can change it after the class
/// definition — restricted to derived constructors.
pub fn get_super_constructor(agent: &Agent) -> Result<Value, JsError> {
    let env = get_this_environment(agent)?;
    let EnvRecord::Function(function_env) = &*env else {
        return Err(JsError::new(
            ErrorKind::TypeError,
            "super() is only valid inside a derived constructor".into(),
        ));
    };
    let ValueKind::Function(function) = function_env.function_object.get().kind() else {
        return Err(JsError::new(
            ErrorKind::TypeError,
            "super() is only valid inside a derived constructor".into(),
        ));
    };
    let derived = agent
        .ecma_function(&function.id())
        .is_some_and(|data| data.super_constructor().is_some());
    if !derived {
        return Err(JsError::new(
            ErrorKind::TypeError,
            "super() is only valid inside a derived constructor".into(),
        ));
    }
    match function.object.get_prototype_of()? {
        // The prototype may be a function's object part (a superclass
        // constructor): recover the function value so IsConstructor keeps
        // working (e.g. `class C extends B {}` with `super()`).
        Some(proto) => Ok(proto.function_value().unwrap_or(Value::Object(proto))),
        None => Err(JsError::new(
            ErrorKind::TypeError,
            "super() is only valid inside a derived constructor".into(),
        )),
    }
}

/// GetSuperBase (spec 9.2.4.5): the prototype of the nearest method's
/// [[HomeObject]]. `get_this_environment` skips arrow environments, so
/// arrows inside a method share its HomeObject.
pub fn get_super_base(agent: &Agent) -> Result<Value, JsError> {
    let env = get_this_environment(agent)?;
    if !env.has_super_binding(agent) {
        return Err(JsError::new(
            ErrorKind::ReferenceError,
            "super is only valid inside methods".into(),
        ));
    }
    let EnvRecord::Function(function_env) = &*env else {
        return Err(JsError::new(
            ErrorKind::ReferenceError,
            "super is only valid inside methods".into(),
        ));
    };
    let ValueKind::Function(function) = function_env.function_object.get().kind() else {
        return Ok(Value::Undefined);
    };
    let Some(home) = agent
        .ecma_function(&function.id())
        .and_then(|data| data.home_object)
    else {
        return Ok(Value::Undefined);
    };
    // The home object of a static method/accessor/static-block is the class
    // constructor (a Function); instance members use the class prototype.
    let home_object = match home.kind() {
        ValueKind::Object(obj) => obj,
        ValueKind::Function(f) => f.object_handle(),
        _ => return Ok(Value::Undefined),
    };
    Ok(home_object
        .get_prototype_of()?
        .map(|proto| proto.function_value().unwrap_or(Value::Object(proto)))
        .unwrap_or(Value::Undefined))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::Agent;
    use crate::env::new_declarative_environment;
    use crate::realm::initialize_host_defined_realm;

    fn name(text: &str) -> JsString {
        JsString::from_utf8(text)
    }

    /// The context is copied on every call (`execution_context_stack`) and four
    /// times per generator/async resume, so its size is a hot-path property.
    /// Both cold fields are lazy/shared: `source` is an `Rc` and the Annex-B
    /// set is absent until an activation records one. Keep it under 20 words.
    #[test]
    fn the_execution_context_stays_small() {
        let size = std::mem::size_of::<ExecutionContext>();
        assert!(
            size <= 160,
            "ExecutionContext grew to {size} bytes; it is copied per call and \
             per resume, so move any new cold field behind an Rc or a lazy Box"
        );
    }

    /// A carried id is never handed out again: `reserve_private_ids` raises the
    /// counter past it, so a name this process mints after a load cannot take an
    /// id a carried instance's brand already uses.
    #[test]
    fn a_reserved_private_id_is_never_minted_again() {
        let reserved = 1_000_000_000;
        reserve_private_ids(reserved);
        assert!(
            new_private_name(name("#probe")).id >= reserved,
            "the next minted id is past every reserved one"
        );
    }

    /// A private field write is a store like any other: a young value written
    /// into an object the collector has promoted must be recorded in the
    /// remembered set, or a minor sweeps it out from under the live object.
    /// The A2 write-barrier verifier (`verify_barrier`, on in debug) is what
    /// catches the missing call, and this is the shape it fires on.
    ///
    /// Deliberately *not* the stress collector: a per-allocation collection
    /// promotes the fresh value by its own allocation, so the store it exists
    /// to find is `old -> old` and nothing is missed. The default nursery
    /// beside two long allocation runs is what leaves the value young while
    /// the box has been promoted.
    #[test]
    fn a_private_field_write_records_a_young_value_on_an_old_object() {
        let mut agent = Agent::new();
        agent.initialize_host_defined_realm().unwrap();
        let value = agent
            .run_script(
                "class Box { #held = null; set(v) { this.#held = v; } get() { return this.#held; } } \
                 const box = new Box(); \
                 for (let i = 0; i < 200000; i++) { const junk = { i }; } \
                 box.set({ tag: 42 }); \
                 for (let i = 0; i < 200000; i++) { const junk = { i }; } \
                 box.get().tag",
            )
            .unwrap_or_else(|e| panic!("private-field barrier: {:?} {e}", e.kind));
        assert_eq!(value.as_number(), Some(42.0));
    }

    /// A property **key** is a store like any other: a young symbol added as a key
    /// to an object the collector has promoted must be recorded in the remembered
    /// set, or a minor sweeps the `Symbol` box out of a live property table. The
    /// A2 verifier is what catches the missing call — this is the sibling of the
    /// private-field test above, for the other place a value reaches an object's
    /// own storage, and it needs the same default-nursery shape for the same
    /// reason (a per-allocation collection would promote the symbol by its own
    /// allocation and never produce an `old -> young` edge).
    ///
    /// The define path and the set path are two different stores and each needs
    /// its own shape: a plain `holder[Symbol()] = 1` does *not* fire (an ordinary
    /// object's fresh data define records the key already), while the descriptor
    /// path below and a set on a long-lived builtin both do. Both were measured
    /// against a symbolic-keyed probe over ten shapes, of which exactly four
    /// missed — these two are the arms they exercised.
    #[test]
    fn a_symbol_key_defined_on_a_promoted_object_records_the_barrier() {
        let mut agent = Agent::new();
        agent.initialize_host_defined_realm().unwrap();
        let value = agent
            .run_script(
                "const holder = {}; \
                 for (let i = 0; i < 200000; i++) { const junk = { i }; } \
                 Object.defineProperty(holder, Symbol(), { value: 42, enumerable: true }); \
                 for (let i = 0; i < 200000; i++) { const junk = { i }; } \
                 Object.getOwnPropertySymbols(holder).length",
            )
            .unwrap_or_else(|e| panic!("symbol-key define barrier: {:?} {e}", e.kind));
        assert_eq!(value.as_number(), Some(1.0));
    }

    /// The same defect at the other store that adds a key: a symbol-keyed `[[Set]]`
    /// on an object that has been old since the bootstrap (the global object, a
    /// builtin's prototype), where the define path a fresh object takes is not the
    /// one that runs.
    #[test]
    fn a_symbol_key_set_on_a_promoted_builtin_records_the_barrier() {
        let mut agent = Agent::new();
        agent.initialize_host_defined_realm().unwrap();
        let value = agent
            .run_script(
                "for (let i = 0; i < 200000; i++) { const junk = { i }; } \
                 Object.prototype[Symbol()] = 1; \
                 for (let i = 0; i < 200000; i++) { const junk = { i }; } \
                 Object.getOwnPropertySymbols(Object.prototype).length",
            )
            .unwrap_or_else(|e| panic!("symbol-key set barrier: {:?} {e}", e.kind));
        assert_eq!(value.as_number(), Some(1.0));
    }

    #[test]
    fn identifier_reference_walks_the_chain() {
        let mut agent = Agent::new();
        let outer = new_declarative_environment(None);
        outer.create_mutable_binding(&name("a"), false).unwrap();
        outer
            .initialize_binding(&name("a"), Value::Number(1.0))
            .unwrap();
        let inner = new_declarative_environment(Some(outer));
        inner.create_mutable_binding(&name("b"), false).unwrap();
        inner
            .initialize_binding(&name("b"), Value::Number(2.0))
            .unwrap();

        let a = get_identifier_reference(Some(inner), &name("a"), true).unwrap();
        assert!(matches!(a.base, ReferenceBase::Environment(_)));
        assert_eq!(get_value(&mut agent, &a).unwrap(), Value::Number(1.0));

        let b = get_identifier_reference(Some(inner), &name("b"), true).unwrap();
        assert_eq!(get_value(&mut agent, &b).unwrap(), Value::Number(2.0));

        let missing = get_identifier_reference(None, &name("nope"), true).unwrap();
        assert!(matches!(missing.base, ReferenceBase::Unresolvable));
        assert!(get_value(&mut agent, &missing).is_err());
    }

    #[test]
    fn atom_binding_resolution_keeps_the_atom_key() {
        let outer = new_declarative_environment(None);
        let binding = "atom_binding_probe";
        let atom = crux::string::intern_utf8(binding);
        outer.create_mutable_binding(&name(binding), false).unwrap();
        outer
            .initialize_binding(&name(binding), Value::Number(7.0))
            .unwrap();

        let reference = resolve_binding_from_atom(outer, atom, true).unwrap();
        assert!(matches!(reference.base, ReferenceBase::Environment(_)));
        assert_eq!(reference.name, crux::property::PropertyKey::String(atom));
        let mut agent = Agent::new();
        assert_eq!(
            get_value(&mut agent, &reference).unwrap(),
            Value::Number(7.0)
        );

        let missing_atom = crux::string::intern_utf8("atom_binding_missing");
        let missing = resolve_binding_from_atom(outer, missing_atom, true).unwrap();
        assert!(matches!(missing.base, ReferenceBase::Unresolvable));
        assert_eq!(
            missing.name,
            crux::property::PropertyKey::String(missing_atom)
        );
    }

    #[test]
    fn put_value_on_unresolvable_obeys_strictness() {
        let mut agent = Agent::new();
        let realm = initialize_host_defined_realm(&agent).unwrap();
        agent.push_bootstrap_context(realm);

        let sloppy = get_identifier_reference(None, &name("x"), false).unwrap();
        put_value(&mut agent, &sloppy, Value::Number(5.0)).unwrap();
        // The sloppy write created a property on the global object.
        let global = agent.running_context().unwrap().realm.global_object;
        assert_eq!(global.get(&name("x")).unwrap(), Value::Number(5.0));

        let strict = get_identifier_reference(None, &name("y"), true).unwrap();
        assert!(put_value(&mut agent, &strict, Value::Number(6.0)).is_err());
    }

    #[test]
    fn this_and_global_object_resolve_from_the_bootstrap_context() {
        let mut agent = Agent::new();
        let realm = initialize_host_defined_realm(&agent).unwrap();
        agent.push_bootstrap_context(realm);
        let this = resolve_this_binding(&agent).unwrap();
        let global = get_global_object(&agent).unwrap();
        assert_eq!(this, Value::Object(global));
        assert!(get_active_script_or_module(&agent).is_none());
    }

    #[test]
    fn private_identifier_resolution() {
        let inner = new_private_environment(None);
        inner.names.borrow_mut().push(PrivateName {
            id: 1,
            description: name("#x"),
        });
        let resolved = resolve_private_identifier(&inner, &name("#x")).unwrap();
        assert_eq!(resolved.id, 1);
        assert!(resolve_private_identifier(&inner, &name("#y")).is_err());

        // Outer environments are searched too.
        let outer = new_private_environment(None);
        outer.names.borrow_mut().push(PrivateName {
            id: 2,
            description: name("#z"),
        });
        let nested = new_private_environment(Some(outer));
        assert_eq!(
            resolve_private_identifier(&nested, &name("#z")).unwrap().id,
            2
        );
    }

    #[test]
    fn get_super_constructor_returns_the_function_value() {
        // GetSuperConstructor recovers the superclass as a Function value
        // (not its bare object part), so `super()` in a derived constructor
        // constructs it (statements/class/super/in-constructor.js).
        let value = crate::agent::evaluate(
            "class B {} class C extends B { constructor() { super(); } } new C() instanceof B",
        )
        .unwrap();
        assert_eq!(value, Value::Boolean(true));
    }

    #[test]
    fn relational_operators_to_primitive_the_left_operand_first() {
        // `>`/`<=` swap the operands for IsLessThan with leftFirst=false, but
        // the *source-left* operand's valueOf still runs first
        // (S11.8.2_A2.3_T1 / S11.8.3_A2.3_T1).
        let value = crate::agent::evaluate(
            "var x = { valueOf: function () { return 'x'; } }; \
             var y = { valueOf: function () { return 'y'; } }; \
             var log = []; \
             var a = { valueOf: function () { log.push('a'); return 1; } }; \
             var b = { valueOf: function () { log.push('b'); return 2; } }; \
             a > b; log.join(',')",
        )
        .unwrap();
        assert_eq!(
            value,
            Value::String(Handle::new(JsString::from_utf8("a,b")))
        );
    }

    fn text(value: &Value) -> String {
        value
            .as_string()
            .expect("the script answers a string")
            .to_string_lossy()
    }

    /// A property read through a primitive has one answer, whichever path
    /// serves it: `GetV` (spec 7.3.2) is `ToObject(V).[[Get]](P, V)`. This is
    /// the differential the primitive read is held to — every receiver and key
    /// below must read the same through the primitive and through `Object(V)`.
    /// It is the pin that fails if `length` is answered from
    /// `String.prototype.length` instead of the value, because a String
    /// wrapper's own `length` shadows that `0`.
    #[test]
    fn reading_through_a_primitive_agrees_with_reading_through_its_wrapper() {
        let value = crate::agent::evaluate(
            "function show(v) { return typeof v === 'symbol' ? 'symbol' : String(v); } \
             const receivers = ['abc', '', '\\u{1F600}', 5, 0, -1.5, true, false, 10n, Symbol('d')]; \
             const keys = ['length', '0', '1', '2', '5', '-1', '01', '1.5', 'NaN', 'foo', \
                           'toString', 'constructor', 'description', 'valueOf']; \
             const differing = []; \
             for (const receiver of receivers) { \
               const boxed = Object(receiver); \
               for (const key of keys) { \
                 const a = receiver[key]; \
                 const b = boxed[key]; \
                 if (a !== b) differing.push(typeof receiver + '/' + key + ': ' + show(a) + ' vs ' + show(b)); \
               } \
             } \
             differing.join('; ')",
        )
        .unwrap();
        assert_eq!(text(&value), "");
    }

    /// The receiver reached through the chain stays the primitive: a *strict*
    /// accessor's `this` is the primitive, never a wrapper — `ToObject` is
    /// only the base of the lookup (spec 10.4.3), not the receiver. The
    /// getters are strict on purpose: a sloppy one boxes `this` itself in
    /// `OrdinaryCallBindThis`, which would hide what this pins.
    #[test]
    fn an_accessor_read_through_a_primitive_sees_the_primitive() {
        let value = crate::agent::evaluate(
            "Object.defineProperty(Object.prototype, 'inherited', { \
               configurable: true, \
               get() { 'use strict'; return typeof this + ':' + (this instanceof Object); } }); \
             ['ab'.inherited, (7).inherited, (true).inherited, (5n).inherited, \
              Symbol('s').inherited, (7).__proto__ === Number.prototype].join('|')",
        )
        .unwrap();
        assert_eq!(
            text(&value),
            "string:false|number:false|boolean:false|bigint:false|symbol:false|true"
        );
    }

    /// The fast path must not turn `null.x` into `undefined`: Null and
    /// Undefined have no wrapper, so the boxed path is entered and its
    /// `ToObject` TypeError still raised.
    #[test]
    fn a_read_through_null_or_undefined_still_raises() {
        for script in ["null.x", "undefined.x", "null[0]", "undefined['length']"] {
            let error = crate::agent::evaluate(script).expect_err(script);
            assert_eq!(error.kind, ErrorKind::TypeError, "{script}");
        }
    }

    /// A String's own properties are `length` and the canonical numeric index
    /// properties, and nothing else (spec 10.4.3.1). `'ab'.length` must not be
    /// answered from `String.prototype.length` (which is 0), and an
    /// out-of-range or non-canonical key must reach `undefined` rather than a
    /// virtual index.
    #[test]
    fn a_string_read_distinguishes_length_from_an_index() {
        let value = crate::agent::evaluate(
            "['ab'.length, 'ab'[2], 'ab'['length'], 'ab'['2'], 'ab'[2.0], 'ab'[-0], \
              ''[0], '\\u{1F600}'.length, '\\u{1F600}'[0].length, 'ab'['01'], \
              'ab'[NaN], 'ab'[1.5], 'ab'[-1]].map(String).join('|')",
        )
        .unwrap();
        assert_eq!(
            text(&value),
            "2|undefined|2|undefined|undefined|a|undefined|2|1|undefined|undefined|undefined|undefined"
        );
    }

    /// The builtins a method read finds through a primitive receive the
    /// primitive as `this`: every `%<Type>Prototype%` method that unboxes its
    /// receiver must see the value, not a wrapper.
    #[test]
    fn a_method_read_through_a_primitive_reaches_its_builtin() {
        let value = crate::agent::evaluate(
            "[(5).toString(), (5).toFixed(2), (255).toString(16), (true).valueOf(), \
              (!true).valueOf(), (10n).toString(), (10n).toString(2), Symbol('d').description, \
              'abc'.toUpperCase(), 'abc'.slice(1), 'abc'.charCodeAt(0), \
              'abc'[0].toUpperCase(), 'abc'.constructor === String].map(String).join('|')",
        )
        .unwrap();
        assert_eq!(
            text(&value),
            "5|5.00|ff|true|false|10|1010|d|ABC|bc|97|A|true"
        );
    }

    /// The prototype a primitive read lands on is the *current* intrinsic,
    /// consulted live: adding an accessor to `String.prototype` changes what a
    /// later read answers and deleting it changes it back. A fast path that
    /// captured the chain, or answered from the value alone, would not see
    /// either. The getter is strict, so its `this.length` is another
    /// primitive read of the receiver itself.
    #[test]
    fn a_primitive_read_consults_its_prototype_live() {
        let value = crate::agent::evaluate(
            "const before = 'abc'.shape; \
             Object.defineProperty(String.prototype, 'shape', { \
               configurable: true, get() { 'use strict'; return this.length * 2; } }); \
             const during = 'abc'.shape; \
             delete String.prototype.shape; \
             const after = 'abc'.shape; \
             [String(before), during, String(after)].join('|')",
        )
        .unwrap();
        assert_eq!(text(&value), "undefined|6|undefined");
    }

    /// The object path is unchanged: `Object('ab')` is still a real String
    /// wrapper whose own properties are `length` and the enumerable index
    /// properties.
    #[test]
    fn the_string_wrapper_object_path_is_unchanged() {
        let value = crate::agent::evaluate(
            "[Object('ab').length, Object('ab')[1], Object.keys(Object('ab')).join(','), \
              Object('ab') instanceof String].join('|')",
        )
        .unwrap();
        assert_eq!(text(&value), "2|b|0,1|true");
    }

    fn direct_read(agent: &mut Agent, base: &Value, key: &str) -> Value {
        get_property_key(agent, base, &PropertyKey::from_utf8(key), *base)
            .unwrap_or_else(|e| panic!("{key}: {:?} {e}", e.kind))
    }

    /// A direct caller of this operation (the interpreter's member reads go
    /// through `Vm::get_primitive_member` instead) gets the boxed answers, and
    /// `null`/`undefined` get the `ToObject` TypeError rather than a value.
    #[test]
    fn a_direct_primitive_read_boxes_the_base() {
        let mut agent = Agent::new();
        agent.initialize_host_defined_realm().unwrap();
        let string = Value::String(Handle::new(JsString::from_utf8("abc")));
        assert_eq!(
            direct_read(&mut agent, &string, "length").as_number(),
            Some(3.0)
        );
        assert_eq!(
            direct_read(&mut agent, &string, "1")
                .as_string()
                .map(|s| s.to_string_lossy()),
            Some("b".to_string())
        );
        assert!(direct_read(&mut agent, &string, "nope").is_undefined());
        assert!(matches!(
            direct_read(&mut agent, &Value::Number(5.0), "toFixed").kind(),
            ValueKind::Function(_)
        ));
        for base in [Value::Null, Value::Undefined] {
            let error = get_property_key(&mut agent, &base, &PropertyKey::from_utf8("x"), base)
                .expect_err("a nullish base has no wrapper");
            assert_eq!(error.kind, ErrorKind::TypeError);
        }
    }

    /// An inherited data property on an ordinary prototype answers the read
    /// directly, whatever receiver the caller passed: a data property never
    /// consults the receiver (spec 10.1.8.3 step 3.a.i).
    #[test]
    fn an_inherited_data_property_read_returns_the_prototype_value() {
        let mut agent = Agent::new();
        agent.initialize_host_defined_realm().unwrap();
        let base = agent
            .run_script(
                "globalThis.inheritedProto = { inherited: 42 }; \
                 Object.create(globalThis.inheritedProto)",
            )
            .unwrap();
        let mut roots = crux::heap::RootScope::new();
        roots.root_value(base);
        let receiver = agent.run_script("({ tag: 'receiver' })").unwrap();
        roots.root_value(receiver);
        let key = PropertyKey::from_utf8("inherited");
        assert_eq!(
            get_property_key(&mut agent, &base, &key, receiver).unwrap(),
            Value::Number(42.0)
        );
        assert_eq!(
            get_property_key(&mut agent, &base, &key, base).unwrap(),
            Value::Number(42.0)
        );
    }

    /// An Array prototype's own-property lookup answers both an element (the
    /// dense buffer) and `length` (the exotic length cell), and the fast path
    /// returns those data values unchanged.
    #[test]
    fn an_array_prototype_data_property_answers_an_own_miss() {
        let mut agent = Agent::new();
        agent.initialize_host_defined_realm().unwrap();
        let base = agent.run_script("Object.create([10, 20])").unwrap();
        assert_eq!(direct_read(&mut agent, &base, "0"), Value::Number(10.0));
        assert_eq!(direct_read(&mut agent, &base, "length"), Value::Number(2.0));
    }

    /// An own accessor without a getter still shadows an inherited data
    /// property and answers `undefined`: the inherited fast path is reached
    /// only when the own lookup returns `None`.
    #[test]
    fn an_own_accessor_without_a_getter_does_not_fall_through() {
        let mut agent = Agent::new();
        agent.initialize_host_defined_realm().unwrap();
        let base = agent
            .run_script(
                "const proto = { inherited: 42 }; \
                 const base = Object.create(proto); \
                 Object.defineProperty(base, 'inherited', { get: undefined }); \
                 base",
            )
            .unwrap();
        assert!(direct_read(&mut agent, &base, "inherited").is_undefined());
    }

    /// An accessor on the prototype still runs with the base as `this`: the
    /// inherited fast path declines an accessor and the general path serves it.
    #[test]
    fn an_inherited_accessor_getter_still_sees_the_base_as_this() {
        let mut agent = Agent::new();
        agent.initialize_host_defined_realm().unwrap();
        let base = agent
            .run_script(
                "globalThis.base = Object.create({ \
                   get inherited() { 'use strict'; return this === globalThis.base; } \
                 }); \
                 globalThis.base",
            )
            .unwrap();
        assert_eq!(
            direct_read(&mut agent, &base, "inherited"),
            Value::Boolean(true)
        );
    }

    /// A data property on the immediate prototype shadows a getter further up
    /// the chain: the data value answers and the getter never runs.
    #[test]
    fn an_inherited_data_property_shadows_a_further_up_accessor() {
        let mut agent = Agent::new();
        agent.initialize_host_defined_realm().unwrap();
        let base = agent
            .run_script(
                "globalThis.triggered = false; \
                 const grand = { get inherited() { globalThis.triggered = true; return 99; } }; \
                 const proto = Object.create(grand); \
                 Object.defineProperty(proto, 'inherited', { \
                   value: 7, writable: true, enumerable: true, configurable: true \
                 }); \
                 globalThis.base = Object.create(proto); \
                 globalThis.base",
            )
            .unwrap();
        assert_eq!(
            direct_read(&mut agent, &base, "inherited"),
            Value::Number(7.0)
        );
        let triggered = agent.run_script("globalThis.triggered").unwrap();
        assert_eq!(triggered, Value::Boolean(false));
    }

    /// A Proxy prototype is not a plain object: its `get` trap must still win
    /// over the target's data property, so the fast path declines it and the
    /// general chain dispatch runs the trap.
    #[test]
    fn a_proxy_prototype_get_trap_still_wins() {
        let mut agent = Agent::new();
        agent.initialize_host_defined_realm().unwrap();
        let base = agent
            .run_script(
                "globalThis.trap = false; \
                 const target = { inherited: 7 }; \
                 const proto = new Proxy(target, { \
                   get(t, k, r) { \
                     if (k === 'inherited') { globalThis.trap = true; return 11; } \
                     return Reflect.get(t, k, r); \
                   } \
                 }); \
                 globalThis.base = Object.create(proto); \
                 globalThis.base",
            )
            .unwrap();
        let key = PropertyKey::from_utf8("inherited");
        let read = crux::function::with_agent(&mut agent as *mut Agent as *mut (), || {
            get_property_key(&mut agent, &base, &key, base)
        })
        .unwrap();
        assert_eq!(read, Value::Number(11.0));
        let trapped = agent.run_script("globalThis.trap").unwrap();
        assert_eq!(trapped, Value::Boolean(true));
    }
}
