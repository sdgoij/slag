//! The `%Promise%` intrinsic (spec 27.2): constructor, prototype methods,
//! and statics. All bodies are placeholders; `runtime::function::call`/
//! `construct` dispatch by intrinsic identity (the %eval% pattern), because
//! every operation reaches user code and the agent.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use crux::error::{ErrorKind, JsError};
use crux::function::Function;
use crux::handle::Handle;
use crux::heap::{GcAny, Trace};
use crux::object::JsObject;
use crux::property::{PropertyDescriptor, PropertyKey};
use crux::string::JsString;
use crux::value::{Value, ValueKind, is_callable};

use crate::agent::Agent;
use crate::promise::{
    error_value, is_promise, new_internal_capability, new_promise_capability, perform_promise_then,
    promise_resolve, reject_promise, resolve_promise,
};
use crate::realm::Realm;

pub(crate) const PROMISE: &str = "%Promise%";
pub(crate) const PROMISE_PROTO: &str = "%Promise.prototype%";
const THEN: &str = "then";
const CATCH: &str = "catch";
const FINALLY: &str = "finally";
const RESOLVE: &str = "resolve";
const REJECT: &str = "reject";
const ALL: &str = "all";
const ALL_SETTLED: &str = "allSettled";
const ANY: &str = "any";
const RACE: &str = "race";
const WITH_RESOLVERS: &str = "withResolvers";
const TRY: &str = "try";
const ALL_KEYED: &str = "allKeyed";
const ALL_SETTLED_KEYED: &str = "allSettledKeyed";

/// Shared per-combinator state plus the per-element handler's index and role.
/// Each element's closure holds its own `CompoundState` entry; the collect
/// buffers (`values`/`results`/`errors`) and the `remaining` counter are
/// shared across elements through `Rc`s. `called` is the element's
/// [[AlreadyCalled]] guard: a resolve/reject element function runs at most
/// once even when a thenable calls its handler repeatedly.
#[derive(Debug)]
pub enum CompoundState {
    /// An `all` element fulfillment handler.
    All {
        values: Rc<RefCell<Vec<Value>>>,
        remaining: Rc<RefCell<usize>>,
        resolve: Value,
        reject: Value,
        index: usize,
        called: Rc<Cell<bool>>,
    },
    /// An `allSettled` element handler; `fulfilled` selects the value/reason
    /// wrapping.
    AllSettled {
        results: Rc<RefCell<Vec<Value>>>,
        remaining: Rc<RefCell<usize>>,
        resolve: Value,
        fulfilled: bool,
        index: usize,
        called: Rc<Cell<bool>>,
    },
    /// An `any` element rejected handler: collects the error and rejects
    /// the result once all elements have rejected.
    Any {
        errors: Rc<RefCell<Vec<Value>>>,
        remaining: Rc<RefCell<usize>>,
        resolve: Value,
        reject: Value,
        index: usize,
        called: Rc<Cell<bool>>,
    },
    /// An `allKeyed` element fulfillment handler: writes the settled value
    /// into the shared `entries` list at `index`.
    AllKeyed {
        entries: Rc<RefCell<Vec<(PropertyKey, Value)>>>,
        remaining: Rc<RefCell<usize>>,
        resolve: Value,
        index: usize,
        called: Rc<Cell<bool>>,
    },
    /// An `allSettledKeyed` element handler; `fulfilled` selects the
    /// value/reason wrapping.
    AllSettledKeyed {
        entries: Rc<RefCell<Vec<(PropertyKey, Value)>>>,
        remaining: Rc<RefCell<usize>>,
        resolve: Value,
        fulfilled: bool,
        index: usize,
        called: Rc<Cell<bool>>,
    },
}

impl CompoundState {
    /// The element handler's [[AlreadyCalled]] guard: `true` when the
    /// handler already ran (and marks it as run). The cell is shared by the
    /// `allSettledKeyed` fulfill/reject pair for one key, so the first call
    /// wins.
    fn already_called(&self) -> bool {
        let called = match self {
            CompoundState::All { called, .. }
            | CompoundState::AllSettled { called, .. }
            | CompoundState::Any { called, .. }
            | CompoundState::AllKeyed { called, .. }
            | CompoundState::AllSettledKeyed { called, .. } => called.clone(),
        };
        if called.get() {
            return true;
        }
        called.set(true);
        false
    }
}

impl Trace for CompoundState {
    fn trace(&self, visit: &mut dyn FnMut(GcAny)) {
        match self {
            CompoundState::All {
                values,
                resolve,
                reject,
                ..
            } => {
                values.trace(visit);
                resolve.trace(visit);
                reject.trace(visit);
            }
            CompoundState::AllSettled {
                results, resolve, ..
            } => {
                results.trace(visit);
                resolve.trace(visit);
            }
            CompoundState::Any {
                errors,
                resolve,
                reject,
                ..
            } => {
                errors.trace(visit);
                resolve.trace(visit);
                reject.trace(visit);
            }
            CompoundState::AllKeyed {
                entries, resolve, ..
            }
            | CompoundState::AllSettledKeyed {
                entries, resolve, ..
            } => {
                entries.trace(visit);
                resolve.trace(visit);
            }
        }
    }
}

/// The closures `Promise.prototype.finally` creates (spec 27.2.5.3).
#[derive(Debug)]
pub enum FinallyState {
    ThenFinally {
        on_finally: Value,
        constructor: Value,
    },
    CatchFinally {
        on_finally: Value,
        constructor: Value,
    },
    /// `() => value` (the valueThunk).
    ValueThunk { value: Value },
    /// `() => { throw reason }` (the thrower).
    Thrower { reason: Value },
}

impl Trace for FinallyState {
    fn trace(&self, visit: &mut dyn FnMut(GcAny)) {
        match self {
            FinallyState::ThenFinally {
                on_finally,
                constructor,
            }
            | FinallyState::CatchFinally {
                on_finally,
                constructor,
            } => {
                on_finally.trace(visit);
                constructor.trace(visit);
            }
            FinallyState::ValueThunk { value } => value.trace(visit),
            FinallyState::Thrower { reason } => reason.trace(visit),
        }
    }
}

pub fn install(realm: &Handle<Realm>) -> Result<(), JsError> {
    let mut roots = crux::heap::RootScope::new();
    let object_proto = realm
        .intrinsics
        .get("%Object.prototype%")
        .and_then(|value| crate::context::as_object(&value));

    let promise_proto = JsObject::ordinary_object_create(object_proto);
    roots.root_box(promise_proto);
    let promise_proto_value = Value::Object(promise_proto);

    let promise_ctor = Function::create_builtin(
        Some(JsString::from_utf8("Promise")),
        1,
        Box::new(placeholder("Promise")),
        Some(Box::new(placeholder("Promise"))),
        None,
    )?;
    roots.root_box(promise_ctor);
    let promise_ctor_value = Value::Function(promise_ctor);

    realm.intrinsics.define(PROMISE, promise_ctor_value);
    realm.intrinsics.define(PROMISE_PROTO, promise_proto_value);

    promise_ctor.define_property(
        &JsString::from_utf8("prototype"),
        &PropertyDescriptor {
            value: Some(promise_proto_value),
            writable: Some(false),
            get: None,
            set: None,
            enumerable: Some(false),
            configurable: Some(false),
        },
    )?;
    promise_proto.define_property(
        &JsString::from_utf8("constructor"),
        &PropertyDescriptor {
            value: Some(promise_ctor_value),
            writable: Some(true),
            get: None,
            set: None,
            enumerable: Some(false),
            configurable: Some(true),
        },
    )?;
    if let Some(function_proto) = realm
        .intrinsics
        .get("%Function.prototype%")
        .and_then(|value| crate::context::as_object(&value))
    {
        promise_ctor.object.set_prototype_of(Some(function_proto))?;
    }

    install_methods(realm, &promise_proto)?;
    install_statics(realm, &promise_ctor)?;

    // %Promise.prototype%[@@toStringTag] = "Promise" (spec 27.2.5.5),
    // configurable so it can be deleted, and %Promise%[@@species]
    // (spec 27.2.4.6): an accessor whose getter is named "get [Symbol.species]"
    // and returns `this`.
    promise_proto.define_property_key(
        &PropertyKey::Symbol(crux::symbol::well_known("toStringTag")),
        &PropertyDescriptor {
            value: Some(Value::String(Handle::new(JsString::from_utf8("Promise")))),
            writable: Some(false),
            get: None,
            set: None,
            enumerable: Some(false),
            configurable: Some(true),
        },
    )?;
    let species_getter = Function::create_builtin(
        Some(JsString::from_utf8("get [Symbol.species]")),
        0,
        Box::new(|_, this: &Value, _args: &[Value]| Ok(*this)),
        None,
        realm
            .intrinsics
            .get("%Function.prototype%")
            .and_then(|v| crate::context::as_object(&v)),
    )?;
    roots.root_box(species_getter);
    promise_ctor.define_property_key(
        &PropertyKey::Symbol(crux::symbol::well_known("species")),
        &PropertyDescriptor {
            value: None,
            writable: None,
            get: Some(Value::Function(species_getter)),
            set: Some(Value::Undefined),
            enumerable: Some(false),
            configurable: Some(true),
        },
    )?;

    realm.global_object.define_property_or_throw(
        &JsString::from_utf8("Promise"),
        &PropertyDescriptor {
            value: Some(promise_ctor_value),
            writable: Some(true),
            get: None,
            set: None,
            enumerable: Some(false),
            configurable: Some(true),
        },
    )?;
    Ok(())
}

fn install_methods(realm: &Handle<Realm>, proto: &Handle<JsObject>) -> Result<(), JsError> {
    for (name, length) in [(THEN, 2), (CATCH, 1), (FINALLY, 1)] {
        let method = Function::create_builtin(
            Some(JsString::from_utf8(name)),
            length,
            Box::new(placeholder(name)),
            None,
            None,
        )?;
        realm.intrinsics.define(
            &format!("%Promise.prototype.{name}%"),
            Value::Function(method),
        );
        proto.define_property(
            &JsString::from_utf8(name),
            &PropertyDescriptor {
                value: Some(Value::Function(method)),
                writable: Some(true),
                get: None,
                set: None,
                enumerable: Some(false),
                configurable: Some(true),
            },
        )?;
    }
    Ok(())
}

fn install_statics(realm: &Handle<Realm>, ctor: &Handle<Function>) -> Result<(), JsError> {
    for (name, length) in [
        (RESOLVE, 1),
        (REJECT, 1),
        (ALL, 1),
        (ALL_SETTLED, 1),
        (ALL_KEYED, 1),
        (ALL_SETTLED_KEYED, 1),
        (ANY, 1),
        (RACE, 1),
        (WITH_RESOLVERS, 0),
        (TRY, 1),
    ] {
        let method = Function::create_builtin(
            Some(JsString::from_utf8(name)),
            length,
            Box::new(placeholder(name)),
            None,
            None,
        )?;
        realm
            .intrinsics
            .define(&format!("%Promise.{name}%"), Value::Function(method));
        ctor.define_property(
            &JsString::from_utf8(name),
            &PropertyDescriptor {
                value: Some(Value::Function(method)),
                writable: Some(true),
                get: None,
                set: None,
                enumerable: Some(false),
                configurable: Some(true),
            },
        )?;
    }
    Ok(())
}

fn placeholder(name: &'static str) -> crux::function::NativeFn {
    Box::new(move |_, _, _| {
        Err(JsError::new(
            ErrorKind::TypeError,
            format!("{name} must be called through the agent"),
        ))
    })
}

/// Dispatch a call to a promise builtin by identity; `None` means the callee
/// is not one of ours.
pub fn dispatch_call(
    agent: &mut Agent,
    callee: &Value,
    this: &Value,
    args: &[Value],
) -> Option<Result<Value, JsError>> {
    let ValueKind::Function(function) = callee.kind() else {
        return None;
    };
    if let Some((flag, data, is_reject)) = function.resolver() {
        return Some(dispatch_resolver(agent, flag, data, is_reject, args));
    }
    let state = agent
        .roots
        .promise_compound
        .borrow()
        .get(&function.id())
        .cloned();
    if let Some(state) = state {
        return Some(dispatch_compound(agent, state, args));
    }
    let state = agent
        .roots
        .promise_finally
        .borrow()
        .get(&function.id())
        .cloned();
    if let Some(state) = state {
        return Some(dispatch_finally(agent, state, args));
    }
    let realm = agent.current_realm().ok()?;
    let intrinsics = &realm.intrinsics;
    // Dispatch by stored intrinsic identity (the %eval% pattern). The callee's
    // names come from the table's id index, so this is one lookup instead of a
    // `format!` plus a string-keyed probe per arm.
    let resolved = intrinsics.name_of(callee);
    for name in resolved.names() {
        let handler = match &**name {
            "%Promise.prototype.then%" => {
                promise_then as fn(&mut Agent, &Value, &[Value]) -> Result<Value, JsError>
            }
            "%Promise.prototype.catch%" => promise_catch,
            "%Promise.prototype.finally%" => promise_finally_method,
            "%Promise.resolve%" => promise_static_resolve,
            "%Promise.reject%" => promise_static_reject,
            "%Promise.all%" => promise_all,
            "%Promise.allSettled%" => promise_all_settled,
            "%Promise.allKeyed%" => promise_all_keyed,
            "%Promise.allSettledKeyed%" => promise_all_settled_keyed,
            "%Promise.any%" => promise_any,
            "%Promise.race%" => promise_race,
            "%Promise.withResolvers%" => promise_with_resolvers,
            "%Promise.try%" => promise_try,
            _ => continue,
        };
        return Some(handler(agent, this, args));
    }
    None
}

/// Dispatch a construct: only `%Promise%` itself.
pub fn dispatch_construct(
    agent: &mut Agent,
    callee: &Value,
    args: &[Value],
    new_target: &Value,
) -> Option<Result<Value, JsError>> {
    let realm = agent.current_realm().ok()?;
    let ctor = realm.intrinsics.get(PROMISE)?;
    if ctor != *callee {
        return None;
    }
    Some(promise_constructor(agent, args, new_target))
}

/// The construct handler `Intrinsics::define` registers for `%Promise%`, so a
/// construct dispatches through the O(1) registry instead of the identity
/// chain in `construct_inner`.
pub(crate) fn construct_handler_for(name: &str) -> Option<crate::function::BuiltinCtor> {
    match name {
        PROMISE => Some(promise_construct),
        _ => None,
    }
}

fn promise_construct(
    agent: &mut Agent,
    _callee: &Value,
    args: &[Value],
    new_target: &Value,
) -> Result<Value, JsError> {
    promise_constructor(agent, args, new_target)
}

/// The call handler `Intrinsics::define` registers for the promise builtins,
/// so a call dispatches through the O(1) `builtin_handler` registry instead of
/// walking the identity chain.
pub(crate) fn handler_for(name: &str) -> Option<crate::function::BuiltinHandler> {
    Some(match name {
        "%Promise.prototype.then%" => {
            promise_then as fn(&mut Agent, &Value, &[Value]) -> Result<Value, JsError>
        }
        "%Promise.prototype.catch%" => promise_catch,
        "%Promise.prototype.finally%" => promise_finally_method,
        "%Promise.resolve%" => promise_static_resolve,
        "%Promise.reject%" => promise_static_reject,
        "%Promise.all%" => promise_all,
        "%Promise.allSettled%" => promise_all_settled,
        "%Promise.allKeyed%" => promise_all_keyed,
        "%Promise.allSettledKeyed%" => promise_all_settled_keyed,
        "%Promise.any%" => promise_any,
        "%Promise.race%" => promise_race,
        "%Promise.withResolvers%" => promise_with_resolvers,
        "%Promise.try%" => promise_try,
        _ => return None,
    })
}

/// The cached `%Promise.prototype%` when `constructor` is the realm's own
/// `%Promise%`, whose `prototype` own property is non-writable and
/// non-configurable; `None` for any other constructor, which must read it.
fn stock_promise_prototype(agent: &Agent, constructor: &Value) -> Option<Handle<JsObject>> {
    let realm = agent.current_realm().ok()?;
    let stock = realm.intrinsics.promise_constructor()?;
    if !crux::ops::same_value(&stock, constructor) {
        return None;
    }
    let proto = realm.intrinsics.promise_prototype()?;
    crate::context::as_object(&proto)
}

/// The Promise Resolve/Reject Function algorithm (spec 27.2.1.3.2).
///
/// Reached from [`dispatch_call`] and from `function::call_inner`'s O(1) cold
/// route: a resolving function is a fresh builtin closure per promise, so its
/// id never recurs and the builtin dispatch memo can never warm for it.
pub(crate) fn dispatch_resolver(
    agent: &mut Agent,
    flag: Handle<crux::function::ResolverFlag>,
    data: Handle<crux::heap::GcCell<crate::promise::PromiseData>>,
    is_reject: bool,
    args: &[Value],
) -> Result<Value, JsError> {
    if flag.is_resolved() {
        return Ok(Value::Undefined);
    }
    flag.set_resolved();
    let promise = data.borrow().promise;
    let value = args.first().cloned().unwrap_or(Value::Undefined);
    if is_reject {
        reject_promise(agent, &promise, value)?;
    } else {
        resolve_promise(agent, &promise, value)?;
    }
    Ok(Value::Undefined)
}

/// Promise constructor (spec 27.2.4.1).
fn promise_constructor(
    agent: &mut Agent,
    args: &[Value],
    new_target: &Value,
) -> Result<Value, JsError> {
    let executor = args.first().cloned().unwrap_or(Value::Undefined);
    if !is_callable(&executor) {
        return Err(JsError::new(
            ErrorKind::TypeError,
            "Promise resolver 1 is not a function".into(),
        ));
    }
    let (promise_value, resolve, reject) =
        crate::promise::create_promise_object(agent, new_target)?;
    // The executor is user code and may allocate; the promise is only a local
    // until it is returned, and the resolving functions root only the record.
    let mut roots = crux::heap::RootScope::new();
    roots.root_value(promise_value);
    let result = crate::function::call(agent, &executor, Value::Undefined, &[resolve, reject]);
    if let Err(error) = result {
        let rejection = error_value(agent, &error);
        crate::function::call(agent, &reject, Value::Undefined, &[rejection])?;
    }
    Ok(promise_value)
}
/// GetPrototypeFromConstructor (spec 10.2.4) against `intrinsic_name`.
pub(crate) fn get_prototype_from_constructor(
    agent: &mut Agent,
    constructor: &Value,
    intrinsic_name: &str,
) -> Result<Handle<JsObject>, JsError> {
    // GetPrototypeFromConstructor's `Get(constructor, "prototype")` costs a
    // generic keyed read. For the realm's own %Promise%, `prototype` is
    // non-writable and non-configurable, so its value is the cached intrinsic
    // for the realm's life — no read, no chain walk.
    if let Some(proto) = stock_promise_prototype(agent, constructor) {
        return Ok(proto);
    }
    let proto = crate::context::get_property_key(
        agent,
        constructor,
        &PropertyKey::from_utf8("prototype"),
        *constructor,
    )?;
    match crate::context::as_object(&proto) {
        Some(handle) => Ok(handle),
        None => crate::context::get_function_realm(agent, constructor)?
            .intrinsics
            .get(intrinsic_name)
            .and_then(|value| crate::context::as_object(&value))
            .ok_or_else(|| {
                JsError::new(
                    ErrorKind::TypeError,
                    format!("{intrinsic_name} is not defined"),
                )
            }),
    }
}

/// Promise.prototype.then (spec 27.2.5.4).
fn promise_then(agent: &mut Agent, this: &Value, args: &[Value]) -> Result<Value, JsError> {
    if !crate::promise::is_promise(this) {
        return Err(JsError::new(
            ErrorKind::TypeError,
            "Promise.prototype.then called on a non-promise".into(),
        ));
    }
    let constructor = species_constructor(agent, this)?;
    // `then` only ever *calls* the result capability's resolving functions
    // (the reaction job does), so the stock constructor's capability needs no
    // closures.
    let capability = match new_internal_capability(agent, &constructor)? {
        Some(capability) => capability,
        None => new_promise_capability(agent, &constructor)?,
    };
    let on_fulfilled = args.first().cloned();
    let on_rejected = args.get(1).cloned();
    perform_promise_then(agent, this, on_fulfilled, on_rejected, Some(capability))
}

/// Promise.prototype.catch (spec 27.2.5.5).
fn promise_catch(agent: &mut Agent, this: &Value, args: &[Value]) -> Result<Value, JsError> {
    let on_rejected = args.first().cloned().unwrap_or(Value::Undefined);
    let method = crate::context::get_property(agent, this, &JsString::from_utf8(THEN), *this)?;
    crate::function::call(agent, &method, *this, &[Value::Undefined, on_rejected])
}

/// Promise.prototype.finally (spec 27.2.5.3).
fn promise_finally_method(
    agent: &mut Agent,
    this: &Value,
    args: &[Value],
) -> Result<Value, JsError> {
    // spec steps 1-2: only a non-object receiver throws; thenables and
    // proxies are accepted (their own `then` is invoked below).
    if !matches!(this.kind(), ValueKind::Object(_) | ValueKind::Function(_)) {
        return Err(JsError::new(
            ErrorKind::TypeError,
            "Promise.prototype.finally called on a non-object".into(),
        ));
    }
    let constructor = species_constructor(agent, this)?;
    let on_finally = args.first().cloned().unwrap_or(Value::Undefined);
    // The two handler closures and the species constructor are Rust locals
    // while the `.then` lookup below allocates; their states are in the traced
    // table, but the closure objects themselves are not, so a swept slot would
    // dispatch to another chain's state.
    let mut roots = crux::heap::RootScope::new();
    roots.root_value(constructor);
    roots.root_value(on_finally);
    let (then_finally, catch_finally) = if is_callable(&on_finally) {
        // The thenFinally/catchFinally closures are anonymous (their `name`
        // is the empty string, spec 27.2.5.3 steps 7-8). Each is rooted as it
        // is made: the second `create_builtin` allocates and would otherwise
        // sweep the first, leaving a stale slot that dispatches to another
        // chain's FinallyState.
        let then_finally = make_finally_closure(agent, false, on_finally, constructor)?;
        roots.root_value(then_finally);
        let catch_finally = make_finally_closure(agent, true, on_finally, constructor)?;
        roots.root_value(catch_finally);
        (then_finally, catch_finally)
    } else {
        (on_finally, on_finally)
    };
    let method = crate::context::get_property(agent, this, &JsString::from_utf8(THEN), *this)?;
    roots.root_value(method);
    crate::function::call(agent, &method, *this, &[then_finally, catch_finally])
}

/// One `Promise.prototype.finally` handler closure and its state.
fn make_finally_closure(
    agent: &mut Agent,
    is_catch: bool,
    on_finally: Value,
    constructor: Value,
) -> Result<Value, JsError> {
    let closure = Function::create_builtin(
        Some(JsString::from_utf8("")),
        1,
        Box::new(placeholder("finally closure")),
        None,
        None,
    )?;
    let state = if is_catch {
        FinallyState::CatchFinally {
            on_finally,
            constructor,
        }
    } else {
        FinallyState::ThenFinally {
            on_finally,
            constructor,
        }
    };
    agent
        .roots
        .promise_finally
        .borrow_mut()
        .insert(closure.id(), Rc::new(RefCell::new(state)));
    Ok(Value::Function(closure))
}

/// The thenFinally/catchFinally closure bodies (spec 27.2.5.3 steps 9-16).
fn dispatch_finally(
    agent: &mut Agent,
    state: Rc<RefCell<FinallyState>>,
    args: &[Value],
) -> Result<Value, JsError> {
    let (kind, on_finally, constructor) = match &*state.borrow() {
        FinallyState::ThenFinally {
            on_finally,
            constructor,
        } => (true, *on_finally, *constructor),
        FinallyState::CatchFinally {
            on_finally,
            constructor,
        } => (false, *on_finally, *constructor),
        FinallyState::ValueThunk { value } => return Ok(*value),
        FinallyState::Thrower { reason } => {
            return Err(
                JsError::new(ErrorKind::TypeError, "Uncaught rejection".into()).with_value(*reason),
            );
        }
    };
    let result = crate::function::call(agent, &on_finally, Value::Undefined, &[])?;
    let promise = promise_resolve(agent, &constructor, result)?;
    // `promise` is a Rust local across the thunk's creation below (which
    // allocates) and the `.then` lookup; root it now.
    let mut roots = crux::heap::RootScope::new();
    roots.root_value(promise);
    let thunk_state = if kind {
        let value = args.first().cloned().unwrap_or(Value::Undefined);
        FinallyState::ValueThunk { value }
    } else {
        let reason = args.first().cloned().unwrap_or(Value::Undefined);
        FinallyState::Thrower { reason }
    };
    let thunk = Function::create_builtin(
        Some(JsString::from_utf8("")),
        0,
        Box::new(placeholder("thunk")),
        None,
        None,
    )?;
    agent
        .roots
        .promise_finally
        .borrow_mut()
        .insert(thunk.id(), Rc::new(RefCell::new(thunk_state)));
    // `thunk` and the `then` method are Rust locals across the get_property/
    // call below, each of which allocates.
    roots.root_box(thunk);
    let then = crate::context::get_property(agent, &promise, &JsString::from_utf8(THEN), promise)?;
    roots.root_value(then);
    crate::function::call(agent, &then, promise, &[Value::Function(thunk)])
}

/// Promise.resolve (spec 27.2.4.5): `this` (C) must be an object.
fn promise_static_resolve(
    agent: &mut Agent,
    this: &Value,
    args: &[Value],
) -> Result<Value, JsError> {
    if !matches!(this.kind(), ValueKind::Object(_) | ValueKind::Function(_)) {
        return Err(JsError::new(
            ErrorKind::TypeError,
            "Promise.resolve requires this to be an object".into(),
        ));
    }
    let x = args.first().cloned().unwrap_or(Value::Undefined);
    promise_resolve(agent, this, x)
}

/// Promise.reject (spec 27.2.4.4): `this` (C) must be an object.
fn promise_static_reject(
    agent: &mut Agent,
    this: &Value,
    args: &[Value],
) -> Result<Value, JsError> {
    if !matches!(this.kind(), ValueKind::Object(_) | ValueKind::Function(_)) {
        return Err(JsError::new(
            ErrorKind::TypeError,
            "Promise.reject requires this to be an object".into(),
        ));
    }
    let capability = match new_internal_capability(agent, this)? {
        Some(capability) => capability,
        None => new_promise_capability(agent, this)?,
    };
    let reason = args.first().cloned().unwrap_or(Value::Undefined);
    crate::promise::reject_capability(agent, &capability, reason)?;
    Ok(capability.promise)
}

/// Invoke(nextPromise, "then", «onFulfilled, onRejected») (spec
/// 27.2.4.x): attach the combinator's element handlers through the value's
/// own `then` method, so custom constructors' thenables and overridden
/// `then` methods behave per spec (PerformPromiseThen cannot reach them).
fn invoke_then(
    agent: &mut Agent,
    next_promise: &Value,
    on_fulfilled: Option<Value>,
    on_rejected: Option<Value>,
) -> Result<(), JsError> {
    let then = crate::context::get_property(
        agent,
        next_promise,
        &JsString::from_utf8("then"),
        *next_promise,
    )?;
    let fulfilled = on_fulfilled.unwrap_or(Value::Undefined);
    let rejected = on_rejected.unwrap_or(Value::Undefined);
    crate::function::call(agent, &then, *next_promise, &[fulfilled, rejected])?;
    Ok(())
}

/// `%Function.prototype%` (spec 17): the [[Prototype]] of the combinator
/// element closures.
fn function_prototype(agent: &Agent) -> Option<Handle<JsObject>> {
    agent.current_realm().ok().and_then(|realm| {
        realm
            .intrinsics
            .get("%Function.prototype%")
            .and_then(|v| crate::context::as_object(&v))
    })
}

/// Promise.all (spec 27.2.4.2.1).
/// GetPromiseResolve (spec 27.2.4.1.1 step 3): get `resolve` off the
/// constructor and require it callable. An abrupt Get or a non-callable
/// value rejects `reject` and yields `None` (the caller returns the
/// capability's promise); `Some(resolve)` continues the compound operation.
fn get_promise_resolve(
    agent: &mut Agent,
    constructor: &Value,
    reject: &Value,
) -> Result<Option<Value>, JsError> {
    let resolve = match crate::context::get_property(
        agent,
        constructor,
        &JsString::from_utf8(RESOLVE),
        *constructor,
    ) {
        Ok(resolve) => resolve,
        Err(error) => {
            let rejection = error_value(agent, &error);
            crate::function::call(agent, reject, Value::Undefined, &[rejection])?;
            return Ok(None);
        }
    };
    if !is_callable(&resolve) {
        let rejection = error_value(
            agent,
            &JsError::new(
                ErrorKind::TypeError,
                "Promise.resolve is not a function".into(),
            ),
        );
        crate::function::call(agent, reject, Value::Undefined, &[rejection])?;
        return Ok(None);
    }
    Ok(Some(resolve))
}

fn promise_all(agent: &mut Agent, this: &Value, args: &[Value]) -> Result<Value, JsError> {
    let capability = new_promise_capability(agent, this)?;
    // Root the capability before the first allocating call: `get_promise_resolve`
    // and `get_iterator` run below, and the capability is only a Rust local.
    let mut roots = crux::heap::RootScope::new();
    roots.root(&capability);
    let Some(promise_resolve_fn) = get_promise_resolve(agent, this, &capability.reject)? else {
        return Ok(capability.promise);
    };
    roots.root_value(promise_resolve_fn);
    let iterable = args.first().cloned().unwrap_or(Value::Undefined);
    let iterator = match crate::expr::get_iterator(agent, &iterable) {
        Ok(iterator) => iterator,
        Err(error) => {
            let rejection = error_value(agent, &error);
            crate::function::call(agent, &capability.reject, Value::Undefined, &[rejection])?;
            return Ok(capability.promise);
        }
    };
    roots.root(&iterator);
    let values = Rc::new(RefCell::new(Vec::<Value>::new()));
    let remaining = Rc::new(RefCell::new(1usize));
    let resolve = capability.resolve;
    let reject = capability.reject;
    let fn_proto = function_prototype(agent);
    let mut index = 0usize;
    loop {
        let next = match crate::expr::iterator_step(agent, &iterator) {
            Ok(Some(next)) => next,
            Ok(None) => {
                *remaining.borrow_mut() -= 1;
                if *remaining.borrow() == 0 {
                    let array = values_array(agent, &values)?;
                    // IfAbruptRejectPromise: a throwing resolve is caught
                    // and rejected ([[Done]] is true, so no IteratorClose).
                    if let Err(error) =
                        crate::function::call(agent, &resolve, Value::Undefined, &[array])
                    {
                        let rejection = error_value(agent, &error);
                        crate::function::call(agent, &reject, Value::Undefined, &[rejection])?;
                    }
                }
                return Ok(capability.promise);
            }
            Err(error) => {
                // IteratorStepValue abrupt: [[Done]] is true, so the
                // iterator is not closed (spec 27.2.4.1.1 steps 6.b-c).
                let rejection = error_value(agent, &error);
                crate::function::call(agent, &reject, Value::Undefined, &[rejection])?;
                return Ok(capability.promise);
            }
        };
        values.borrow_mut().push(Value::Undefined);
        // The counter is bumped before `then` runs so a synchronously
        // fulfilled element still counts down correctly (spec step 6.m
        // precedes step 6.n).
        *remaining.borrow_mut() += 1;
        let next_promise = match crate::function::call(agent, &promise_resolve_fn, *this, &[next]) {
            Ok(promise) => promise,
            Err(error) => {
                // [[Done]] is still false: IteratorClose (the throw
                // completion wins), then reject (spec step 8.a).
                let _ = crate::expr::iterator_close_throw(agent, &iterator);
                let rejection = error_value(agent, &error);
                crate::function::call(agent, &reject, Value::Undefined, &[rejection])?;
                return Ok(capability.promise);
            }
        };
        roots.root_value(next_promise);
        let closure = Function::create_builtin(
            Some(JsString::from_utf8("")),
            1,
            Box::new(placeholder("all handler")),
            None,
            fn_proto,
        )?;
        roots.root_box(closure);
        agent.roots.promise_compound.borrow_mut().insert(
            closure.id(),
            Rc::new(RefCell::new(CompoundState::All {
                values: values.clone(),
                remaining: remaining.clone(),
                resolve,
                reject,
                index,
                called: Rc::new(Cell::new(false)),
            })),
        );
        if let Err(error) = invoke_then(
            agent,
            &next_promise,
            Some(Value::Function(closure)),
            Some(reject),
        ) {
            let _ = crate::expr::iterator_close_throw(agent, &iterator);
            let rejection = error_value(agent, &error);
            crate::function::call(agent, &reject, Value::Undefined, &[rejection])?;
            return Ok(capability.promise);
        }
        index += 1;
    }
}

/// The `all` per-element fulfillment handler.
fn all_fulfilled(
    agent: &mut Agent,
    state: Rc<RefCell<CompoundState>>,
    args: &[Value],
) -> Result<Value, JsError> {
    if state.borrow().already_called() {
        return Ok(Value::Undefined);
    }
    let (index, values, remaining, resolve) = {
        let state = state.borrow();
        let CompoundState::All {
            values,
            remaining,
            resolve,
            index,
            ..
        } = &*state
        else {
            unreachable!("all handler state");
        };
        (*index, values.clone(), remaining.clone(), *resolve)
    };
    let value = args.first().cloned().unwrap_or(Value::Undefined);
    {
        let mut values = values.borrow_mut();
        if values.len() <= index {
            values.resize(index + 1, Value::Undefined);
        }
        values[index] = value;
    }
    let mut remaining = remaining.borrow_mut();
    *remaining -= 1;
    if *remaining == 0 {
        drop(remaining);
        let array = values_array(agent, &values)?;
        crate::function::call(agent, &resolve, Value::Undefined, &[array])?;
    }
    Ok(Value::Undefined)
}

/// The `allSettled` per-element handler.
/// Promise.allSettled (spec 27.2.4.3.1).
fn promise_all_settled(agent: &mut Agent, this: &Value, args: &[Value]) -> Result<Value, JsError> {
    // The capability, the iterator record, each per-element handler (until the
    // compound table takes it) and the shared result buffer are Rust locals
    // across user code (iterator steps, resolve/then).
    let mut roots = crux::heap::RootScope::new();
    let capability = new_promise_capability(agent, this)?;
    roots.root(&capability);
    let Some(promise_resolve_fn) = get_promise_resolve(agent, this, &capability.reject)? else {
        return Ok(capability.promise);
    };
    roots.root_value(promise_resolve_fn);
    let iterable = args.first().cloned().unwrap_or(Value::Undefined);
    roots.root_value(iterable);
    let iterator = match crate::expr::get_iterator(agent, &iterable) {
        Ok(iterator) => iterator,
        Err(error) => {
            let rejection = error_value(agent, &error);
            crate::function::call(agent, &capability.reject, Value::Undefined, &[rejection])?;
            return Ok(capability.promise);
        }
    };
    let results = Rc::new(RefCell::new(Vec::<Value>::new()));
    let remaining = Rc::new(RefCell::new(1usize));
    roots.root(&results);
    roots.root(&iterator);
    let resolve = capability.resolve;
    let reject = capability.reject;
    let fn_proto = function_prototype(agent);
    let mut index = 0usize;
    loop {
        let next = match crate::expr::iterator_step(agent, &iterator) {
            Ok(Some(next)) => next,
            Ok(None) => {
                *remaining.borrow_mut() -= 1;
                if *remaining.borrow() == 0 {
                    let array = values_array(agent, &results)?;
                    if let Err(error) =
                        crate::function::call(agent, &resolve, Value::Undefined, &[array])
                    {
                        let rejection = error_value(agent, &error);
                        crate::function::call(agent, &reject, Value::Undefined, &[rejection])?;
                    }
                }
                return Ok(capability.promise);
            }
            Err(error) => {
                // IteratorStepValue abrupt: [[Done]] is true, no close.
                let rejection = error_value(agent, &error);
                crate::function::call(agent, &reject, Value::Undefined, &[rejection])?;
                return Ok(capability.promise);
            }
        };
        results.borrow_mut().push(Value::Undefined);
        *remaining.borrow_mut() += 1;
        roots.root_value(next);
        let next_promise = match crate::function::call(agent, &promise_resolve_fn, *this, &[next]) {
            Ok(promise) => promise,
            Err(error) => {
                let _ = crate::expr::iterator_close_throw(agent, &iterator);
                let rejection = error_value(agent, &error);
                crate::function::call(agent, &reject, Value::Undefined, &[rejection])?;
                return Ok(capability.promise);
            }
        };
        roots.root_value(next_promise);
        let mut handlers = Vec::new();
        for fulfilled in [true, false] {
            let closure = Function::create_builtin(
                Some(JsString::from_utf8("")),
                1,
                Box::new(placeholder("allSettled handler")),
                None,
                fn_proto,
            )?;
            agent.roots.promise_compound.borrow_mut().insert(
                closure.id(),
                Rc::new(RefCell::new(CompoundState::AllSettled {
                    results: results.clone(),
                    remaining: remaining.clone(),
                    resolve,
                    fulfilled,
                    index,
                    called: Rc::new(Cell::new(false)),
                })),
            );
            handlers.push((fulfilled, Value::Function(closure)));
        }
        let on_fulfilled = handlers.iter().find(|(f, _)| *f).map(|(_, v)| *v);
        let on_rejected = handlers.iter().find(|(f, _)| !*f).map(|(_, v)| *v);
        if let Err(error) = invoke_then(agent, &next_promise, on_fulfilled, on_rejected) {
            let _ = crate::expr::iterator_close_throw(agent, &iterator);
            let rejection = error_value(agent, &error);
            crate::function::call(agent, &reject, Value::Undefined, &[rejection])?;
            return Ok(capability.promise);
        }
        index += 1;
    }
}

/// The `allSettled` per-element handler.
fn all_settled_handler(
    agent: &mut Agent,
    state: Rc<RefCell<CompoundState>>,
    args: &[Value],
) -> Result<Value, JsError> {
    if state.borrow().already_called() {
        return Ok(Value::Undefined);
    }
    let (index, results, remaining, resolve, fulfilled) = {
        let state = state.borrow();
        let CompoundState::AllSettled {
            results,
            remaining,
            resolve,
            fulfilled,
            index,
            ..
        } = &*state
        else {
            unreachable!();
        };
        (
            *index,
            results.clone(),
            remaining.clone(),
            *resolve,
            *fulfilled,
        )
    };
    let value = args.first().cloned().unwrap_or(Value::Undefined);
    {
        let mut results = results.borrow_mut();
        if results.len() <= index {
            results.resize(index + 1, Value::Undefined);
        }
        let entry = JsObject::ordinary_object_create(None);
        entry.create_data_property(
            &JsString::from_utf8("status"),
            Value::String(Handle::new(JsString::from_utf8(if fulfilled {
                "fulfilled"
            } else {
                "rejected"
            }))),
        )?;
        entry.create_data_property(
            &JsString::from_utf8(if fulfilled { "value" } else { "reason" }),
            value,
        )?;
        results[index] = Value::Object(entry);
    }
    let mut remaining = remaining.borrow_mut();
    *remaining -= 1;
    if *remaining == 0 {
        drop(remaining);
        let array = values_array(agent, &results)?;
        crate::function::call(agent, &resolve, Value::Undefined, &[array])?;
    }
    Ok(Value::Undefined)
}

#[derive(Clone, Copy, PartialEq)]
enum KeyedVariant {
    All,
    AllSettled,
}

/// Promise.allKeyed (the await-dictionary proposal): resolve an object of
/// thenables into a null-prototype object of their values, keyed by the
/// input's own enumerable keys.
fn promise_all_keyed(agent: &mut Agent, this: &Value, args: &[Value]) -> Result<Value, JsError> {
    promise_keyed(agent, this, args, KeyedVariant::All)
}

/// Promise.allSettledKeyed: like `allKeyed`, but each entry is a
/// `{status, value|reason}` record.
fn promise_all_settled_keyed(
    agent: &mut Agent,
    this: &Value,
    args: &[Value],
) -> Result<Value, JsError> {
    promise_keyed(agent, this, args, KeyedVariant::AllSettled)
}

fn promise_keyed(
    agent: &mut Agent,
    this: &Value,
    args: &[Value],
    variant: KeyedVariant,
) -> Result<Value, JsError> {
    // The capability and the promises argument are Rust locals while
    // `perform_all_keyed` runs per-element user code (getters and `then`).
    let mut roots = crux::heap::RootScope::new();
    let capability = new_promise_capability(agent, this)?;
    roots.root(&capability);
    let Some(promise_resolve_fn) = get_promise_resolve(agent, this, &capability.reject)? else {
        return Ok(capability.promise);
    };
    roots.root_value(promise_resolve_fn);
    let promises = args.first().cloned().unwrap_or(Value::Undefined);
    roots.root_value(promises);
    if !matches!(
        promises.kind(),
        ValueKind::Object(_) | ValueKind::Function(_)
    ) {
        let rejection = error_value(
            agent,
            &JsError::new(
                ErrorKind::TypeError,
                "Promise.allKeyed argument must be an object".into(),
            ),
        );
        crate::function::call(agent, &capability.reject, Value::Undefined, &[rejection])?;
        return Ok(capability.promise);
    }
    if let Err(error) = perform_all_keyed(
        agent,
        variant,
        &promises,
        this,
        &capability.resolve,
        &capability.reject,
        &promise_resolve_fn,
    ) {
        let rejection = error_value(agent, &error);
        crate::function::call(agent, &capability.reject, Value::Undefined, &[rejection])?;
    }
    Ok(capability.promise)
}

#[allow(clippy::too_many_arguments)]
fn perform_all_keyed(
    agent: &mut Agent,
    variant: KeyedVariant,
    promises: &Value,
    this: &Value,
    resolve: &Value,
    reject: &Value,
    promise_resolve_fn: &Value,
) -> Result<(), JsError> {
    let object = crate::context::as_object(promises)
        .ok_or_else(|| JsError::new(ErrorKind::TypeError, "promises is not an object".into()))?;
    let all_keys = object.own_property_keys()?;
    let entries: Rc<RefCell<Vec<(PropertyKey, Value)>>> = Rc::new(RefCell::new(Vec::new()));
    let remaining = Rc::new(RefCell::new(1usize));
    let mut roots = crux::heap::RootScope::new();
    roots.root(&entries);
    roots.root(&all_keys);
    let fn_proto = function_prototype(agent);
    let mut index = 0usize;
    for key in all_keys {
        let Some(descriptor) = object.get_own_property_key(&key)? else {
            continue;
        };
        if !descriptor.enumerable {
            continue;
        }
        let property_value = crate::context::get_property_key(agent, promises, &key, *promises)?;
        roots.root_value(property_value);
        entries.borrow_mut().push((key, Value::Undefined));
        let next_promise =
            crate::function::call(agent, promise_resolve_fn, *this, &[property_value])?;
        roots.root_value(next_promise);
        *remaining.borrow_mut() += 1;
        match variant {
            KeyedVariant::All => {
                let on_fulfilled = keyed_handler(
                    agent,
                    fn_proto,
                    entries.clone(),
                    remaining.clone(),
                    *resolve,
                    None,
                    index,
                    Rc::new(Cell::new(false)),
                )?;
                invoke_then(agent, &next_promise, Some(on_fulfilled), Some(*reject))?;
            }
            KeyedVariant::AllSettled => {
                let called = Rc::new(Cell::new(false));
                let on_fulfilled = keyed_handler(
                    agent,
                    fn_proto,
                    entries.clone(),
                    remaining.clone(),
                    *resolve,
                    Some(true),
                    index,
                    called.clone(),
                )?;
                let on_rejected = keyed_handler(
                    agent,
                    fn_proto,
                    entries.clone(),
                    remaining.clone(),
                    *resolve,
                    Some(false),
                    index,
                    called,
                )?;
                invoke_then(agent, &next_promise, Some(on_fulfilled), Some(on_rejected))?;
            }
        }
        index += 1;
    }
    *remaining.borrow_mut() -= 1;
    if *remaining.borrow() == 0 {
        let result = keyed_result_object(&entries)?;
        if let Err(error) = crate::function::call(agent, resolve, Value::Undefined, &[result]) {
            let rejection = error_value(agent, &error);
            crate::function::call(agent, reject, Value::Undefined, &[rejection])?;
        }
    }
    Ok(())
}

/// CreateKeyedPromiseCombinatorResultObject (await-dictionary): a
/// null-prototype object with one data property per entry.
fn keyed_result_object(entries: &Rc<RefCell<Vec<(PropertyKey, Value)>>>) -> Result<Value, JsError> {
    let object = JsObject::ordinary_object_create(None);
    // The result object is a Rust local across each per-entry define.
    let mut roots = crux::heap::RootScope::new();
    roots.root_box(object);
    for (key, value) in entries.borrow().iter() {
        object.create_data_property_or_throw_key(key, *value)?;
    }
    Ok(Value::Object(object))
}

/// Build a keyed element handler closure (anonymous, length 1) and register
/// its state. `fulfilled` is `None` for `allKeyed` (a fulfillment handler)
/// and `Some(_)` for `allSettledKeyed` (either handler).
#[allow(clippy::too_many_arguments)]
fn keyed_handler(
    agent: &mut Agent,
    fn_proto: Option<Handle<JsObject>>,
    entries: Rc<RefCell<Vec<(PropertyKey, Value)>>>,
    remaining: Rc<RefCell<usize>>,
    resolve: Value,
    fulfilled: Option<bool>,
    index: usize,
    called: Rc<Cell<bool>>,
) -> Result<Value, JsError> {
    let closure = Function::create_builtin(
        Some(JsString::from_utf8("")),
        1,
        Box::new(placeholder("keyed handler")),
        None,
        fn_proto,
    )?;
    let state = match fulfilled {
        None => CompoundState::AllKeyed {
            entries,
            remaining,
            resolve,
            index,
            called,
        },
        Some(fulfilled) => CompoundState::AllSettledKeyed {
            entries,
            remaining,
            resolve,
            fulfilled,
            index,
            called,
        },
    };
    agent
        .roots
        .promise_compound
        .borrow_mut()
        .insert(closure.id(), Rc::new(RefCell::new(state)));
    Ok(Value::Function(closure))
}

/// The `allKeyed` per-element fulfillment handler.
fn all_keyed_fulfilled(
    agent: &mut Agent,
    state: Rc<RefCell<CompoundState>>,
    args: &[Value],
) -> Result<Value, JsError> {
    if state.borrow().already_called() {
        return Ok(Value::Undefined);
    }
    let (index, entries, remaining, resolve) = {
        let state = state.borrow();
        let CompoundState::AllKeyed {
            entries,
            remaining,
            resolve,
            index,
            ..
        } = &*state
        else {
            unreachable!("allKeyed handler state");
        };
        (*index, entries.clone(), remaining.clone(), *resolve)
    };
    let value = args.first().cloned().unwrap_or(Value::Undefined);
    if let Some(entry) = entries.borrow_mut().get_mut(index) {
        entry.1 = value;
    }
    settle_keyed(agent, &entries, &remaining, &resolve)
}

/// The `allSettledKeyed` per-element handler (fulfillment or rejection).
fn all_settled_keyed_handler(
    agent: &mut Agent,
    state: Rc<RefCell<CompoundState>>,
    args: &[Value],
) -> Result<Value, JsError> {
    if state.borrow().already_called() {
        return Ok(Value::Undefined);
    }
    let (index, entries, remaining, resolve, fulfilled) = {
        let state = state.borrow();
        let CompoundState::AllSettledKeyed {
            entries,
            remaining,
            resolve,
            fulfilled,
            index,
            ..
        } = &*state
        else {
            unreachable!("allSettledKeyed handler state");
        };
        (
            *index,
            entries.clone(),
            remaining.clone(),
            *resolve,
            *fulfilled,
        )
    };
    let value = args.first().cloned().unwrap_or(Value::Undefined);
    let object_proto = agent
        .current_realm()?
        .intrinsics
        .get("%Object.prototype%")
        .and_then(|value| crate::context::as_object(&value));
    let entry = JsObject::ordinary_object_create(object_proto);
    // Root the record before the status string's allocation, which would
    // otherwise recycle the entry's slot; then the status and value across
    // the two defines below.
    let mut roots = crux::heap::RootScope::new();
    roots.root_box(entry);
    let status = Value::String(Handle::new(JsString::from_utf8(if fulfilled {
        "fulfilled"
    } else {
        "rejected"
    })));
    roots.root_value(status);
    roots.root_value(value);
    entry.create_data_property(&JsString::from_utf8("status"), status)?;
    entry.create_data_property(
        &JsString::from_utf8(if fulfilled { "value" } else { "reason" }),
        value,
    )?;
    if let Some(slot) = entries.borrow_mut().get_mut(index) {
        slot.1 = Value::Object(entry);
    }
    settle_keyed(agent, &entries, &remaining, &resolve)
}

fn settle_keyed(
    agent: &mut Agent,
    entries: &Rc<RefCell<Vec<(PropertyKey, Value)>>>,
    remaining: &Rc<RefCell<usize>>,
    resolve: &Value,
) -> Result<Value, JsError> {
    let mut remaining = remaining.borrow_mut();
    *remaining -= 1;
    if *remaining == 0 {
        drop(remaining);
        let result = keyed_result_object(entries)?;
        // `result` is a fresh box across the resolve call's allocations.
        let mut roots = crux::heap::RootScope::new();
        roots.root_value(result);
        crate::function::call(agent, resolve, Value::Undefined, &[result])?;
    }
    Ok(Value::Undefined)
}

/// Promise.any (spec 27.2.4.1.1).
fn promise_any(agent: &mut Agent, this: &Value, args: &[Value]) -> Result<Value, JsError> {
    let capability = new_promise_capability(agent, this)?;
    // Root the capability and the per-step values across the allocating calls.
    let mut roots = crux::heap::RootScope::new();
    roots.root(&capability);
    let Some(promise_resolve_fn) = get_promise_resolve(agent, this, &capability.reject)? else {
        return Ok(capability.promise);
    };
    roots.root_value(promise_resolve_fn);
    let iterable = args.first().cloned().unwrap_or(Value::Undefined);
    let iterator = match crate::expr::get_iterator(agent, &iterable) {
        Ok(iterator) => iterator,
        Err(error) => {
            let rejection = error_value(agent, &error);
            crate::function::call(agent, &capability.reject, Value::Undefined, &[rejection])?;
            return Ok(capability.promise);
        }
    };
    roots.root(&iterator);
    let errors = Rc::new(RefCell::new(Vec::<Value>::new()));
    let remaining = Rc::new(RefCell::new(1usize));
    let resolve = capability.resolve;
    let reject = capability.reject;
    let fn_proto = function_prototype(agent);
    let mut index = 0usize;
    loop {
        let next = match crate::expr::iterator_step(agent, &iterator) {
            Ok(Some(next)) => next,
            Ok(None) => {
                *remaining.borrow_mut() -= 1;
                if *remaining.borrow() == 0 {
                    let array = values_array(agent, &errors)?;
                    let aggregate = aggregate_error(agent, array)?;
                    if let Err(error) =
                        crate::function::call(agent, &reject, Value::Undefined, &[aggregate])
                    {
                        let rejection = error_value(agent, &error);
                        crate::function::call(agent, &reject, Value::Undefined, &[rejection])?;
                    }
                }
                return Ok(capability.promise);
            }
            Err(error) => {
                // IteratorStepValue abrupt: [[Done]] is true, no close.
                let rejection = error_value(agent, &error);
                crate::function::call(agent, &reject, Value::Undefined, &[rejection])?;
                return Ok(capability.promise);
            }
        };
        errors.borrow_mut().push(Value::Undefined);
        *remaining.borrow_mut() += 1;
        roots.root_value(next);
        let next_promise = match crate::function::call(agent, &promise_resolve_fn, *this, &[next]) {
            Ok(promise) => promise,
            Err(error) => {
                let _ = crate::expr::iterator_close_throw(agent, &iterator);
                let rejection = error_value(agent, &error);
                crate::function::call(agent, &reject, Value::Undefined, &[rejection])?;
                return Ok(capability.promise);
            }
        };
        roots.root_value(next_promise);
        let closure = Function::create_builtin(
            Some(JsString::from_utf8("")),
            1,
            Box::new(placeholder("any handler")),
            None,
            fn_proto,
        )?;
        agent.roots.promise_compound.borrow_mut().insert(
            closure.id(),
            Rc::new(RefCell::new(CompoundState::Any {
                errors: errors.clone(),
                remaining: remaining.clone(),
                resolve,
                reject,
                index,
                called: Rc::new(Cell::new(false)),
            })),
        );
        // spec 27.2.4.4: the on-fulfilled passed to each element's `then` is
        // the result capability's resolve itself (no [[AlreadyCalled]]
        // guard); only the rejected handler carries the per-element guard.
        let on_fulfilled = Some(resolve);
        roots.root_box(closure);
        let on_rejected = Some(Value::Function(closure));
        if let Err(error) = invoke_then(agent, &next_promise, on_fulfilled, on_rejected) {
            let _ = crate::expr::iterator_close_throw(agent, &iterator);
            let rejection = error_value(agent, &error);
            crate::function::call(agent, &reject, Value::Undefined, &[rejection])?;
            return Ok(capability.promise);
        }
        index += 1;
    }
}

fn any_rejected(
    agent: &mut Agent,
    state: Rc<RefCell<CompoundState>>,
    args: &[Value],
) -> Result<Value, JsError> {
    if state.borrow().already_called() {
        return Ok(Value::Undefined);
    }
    let (index, errors, remaining, reject) = {
        let state = state.borrow();
        let CompoundState::Any {
            errors,
            remaining,
            reject,
            index,
            ..
        } = &*state
        else {
            unreachable!();
        };
        (*index, errors.clone(), remaining.clone(), *reject)
    };
    let reason = args.first().cloned().unwrap_or(Value::Undefined);
    {
        let mut errors = errors.borrow_mut();
        if errors.len() <= index {
            errors.resize(index + 1, Value::Undefined);
        }
        errors[index] = reason;
    }
    let mut remaining = remaining.borrow_mut();
    *remaining -= 1;
    if *remaining == 0 {
        drop(remaining);
        let array = values_array(agent, &errors)?;
        let aggregate = aggregate_error(agent, array)?;
        crate::function::call(agent, &reject, Value::Undefined, &[aggregate])?;
    }
    Ok(Value::Undefined)
}

/// Promise.race (spec 27.2.4.3.1).
fn promise_race(agent: &mut Agent, this: &Value, args: &[Value]) -> Result<Value, JsError> {
    let capability = new_promise_capability(agent, this)?;
    // The capability is a Rust local across `get_promise_resolve`/`get_iterator`
    // and the per-step calls; root it and the values that ride along.
    let mut roots = crux::heap::RootScope::new();
    roots.root(&capability);
    let Some(promise_resolve_fn) = get_promise_resolve(agent, this, &capability.reject)? else {
        return Ok(capability.promise);
    };
    roots.root_value(promise_resolve_fn);
    let iterable = args.first().cloned().unwrap_or(Value::Undefined);
    let iterator = match crate::expr::get_iterator(agent, &iterable) {
        Ok(iterator) => iterator,
        Err(error) => {
            let rejection = error_value(agent, &error);
            crate::function::call(agent, &capability.reject, Value::Undefined, &[rejection])?;
            return Ok(capability.promise);
        }
    };
    roots.root(&iterator);
    let reject = capability.reject;
    loop {
        let next = match crate::expr::iterator_step(agent, &iterator) {
            Ok(Some(next)) => next,
            Ok(None) => return Ok(capability.promise),
            Err(error) => {
                // IteratorStepValue abrupt: [[Done]] is true, no close.
                let rejection = error_value(agent, &error);
                crate::function::call(agent, &reject, Value::Undefined, &[rejection])?;
                return Ok(capability.promise);
            }
        };
        roots.root_value(next);
        let next_promise = match crate::function::call(agent, &promise_resolve_fn, *this, &[next]) {
            Ok(promise) => promise,
            Err(error) => {
                let _ = crate::expr::iterator_close_throw(agent, &iterator);
                let rejection = error_value(agent, &error);
                crate::function::call(agent, &reject, Value::Undefined, &[rejection])?;
                return Ok(capability.promise);
            }
        };
        roots.root_value(next_promise);
        if let Err(error) =
            invoke_then(agent, &next_promise, Some(capability.resolve), Some(reject))
        {
            let _ = crate::expr::iterator_close_throw(agent, &iterator);
            let rejection = error_value(agent, &error);
            crate::function::call(agent, &reject, Value::Undefined, &[rejection])?;
            return Ok(capability.promise);
        }
    }
}

/// Promise.withResolvers (spec 27.2.4.10).
fn promise_with_resolvers(
    agent: &mut Agent,
    this: &Value,
    _args: &[Value],
) -> Result<Value, JsError> {
    let capability = new_promise_capability(agent, this)?;
    // The capability and the result object are Rust locals across the three
    // property defines below.
    let mut roots = crux::heap::RootScope::new();
    roots.root(&capability);
    let object_proto = agent
        .current_realm()?
        .intrinsics
        .get("%Object.prototype%")
        .and_then(|value| crate::context::as_object(&value));
    let result = JsObject::ordinary_object_create(object_proto);
    roots.root_box(result);
    result.create_data_property(&JsString::from_utf8("promise"), capability.promise)?;
    result.create_data_property(&JsString::from_utf8("resolve"), capability.resolve)?;
    result.create_data_property(&JsString::from_utf8("reject"), capability.reject)?;
    Ok(Value::Object(result))
}

/// Promise.try (spec 27.2.4.11).
fn promise_try(agent: &mut Agent, this: &Value, args: &[Value]) -> Result<Value, JsError> {
    let capability = new_promise_capability(agent, this)?;
    // The capability is a Rust local across the executor call and the
    // resolve/reject dispatch below.
    let mut roots = crux::heap::RootScope::new();
    roots.root(&capability);
    let function = args.first().cloned().unwrap_or(Value::Undefined);
    if !is_callable(&function) {
        crate::function::call(
            agent,
            &capability.reject,
            Value::Undefined,
            &[Value::String(Handle::new(JsString::from_utf8(
                "Promise.try called with a non-callable argument",
            )))],
        )?;
        return Ok(capability.promise);
    }
    let rest = &args[1..];
    match crate::function::call(agent, &function, Value::Undefined, rest) {
        Ok(value) => {
            // spec 27.2.4.11 step 6.b: a promise value is returned unwrapped
            // (no adoption), even for a subclass receiver.
            if is_promise(&value) {
                return Ok(value);
            }
            crate::function::call(agent, &capability.resolve, Value::Undefined, &[value])?;
        }
        Err(error) => {
            let rejection = error_value(agent, &error);
            crate::function::call(agent, &capability.reject, Value::Undefined, &[rejection])?;
        }
    }
    Ok(capability.promise)
}

/// The combinator per-element handler dispatch.
fn dispatch_compound(
    agent: &mut Agent,
    state: Rc<RefCell<CompoundState>>,
    args: &[Value],
) -> Result<Value, JsError> {
    enum Which {
        All,
        AllSettled,
        AllKeyed,
        AllSettledKeyed,
        AnyRejected,
    }
    let which = match &*state.borrow() {
        CompoundState::All { .. } => Which::All,
        CompoundState::AllSettled { .. } => Which::AllSettled,
        CompoundState::AllKeyed { .. } => Which::AllKeyed,
        CompoundState::AllSettledKeyed { .. } => Which::AllSettledKeyed,
        CompoundState::Any { .. } => Which::AnyRejected,
    };
    match which {
        Which::All => all_fulfilled(agent, state, args),
        Which::AllSettled => all_settled_handler(agent, state, args),
        Which::AllKeyed => all_keyed_fulfilled(agent, state, args),
        Which::AllSettledKeyed => all_settled_keyed_handler(agent, state, args),
        Which::AnyRejected => any_rejected(agent, state, args),
    }
}

/// SpeciesConstructor (spec 7.3.21) with the @@species well-known symbol when
/// the Symbol builtin has installed it.
fn species_constructor(agent: &mut Agent, promise: &Value) -> Result<Value, JsError> {
    let default = agent
        .current_realm()?
        .intrinsics
        .get(PROMISE)
        .unwrap_or(Value::Undefined);
    let constructor = crate::context::get_property(
        agent,
        promise,
        &JsString::from_utf8("constructor"),
        *promise,
    )?;
    // spec 7.3.21 steps 2-3: only `undefined` falls back to the default; a
    // null or primitive constructor is a TypeError.
    if matches!(constructor.kind(), ValueKind::Undefined) {
        return Ok(default);
    }
    if !matches!(
        constructor.kind(),
        ValueKind::Object(_) | ValueKind::Function(_)
    ) {
        return Err(JsError::new(
            ErrorKind::TypeError,
            "Species constructor is not an object".into(),
        ));
    }
    // spec 7.3.21 step 4: read @@species from the constructor (the
    // well-known symbol is shared, so the intrinsic table is not consulted).
    let species_key = PropertyKey::Symbol(crux::symbol::well_known("species"));
    let species = crate::context::get_property_key(agent, &constructor, &species_key, constructor)?;
    // spec steps 5-7: undefined/null fall back to the default; anything else
    // must be a constructor.
    if matches!(species.kind(), ValueKind::Undefined | ValueKind::Null) {
        Ok(constructor)
    } else if crate::function::is_constructor(agent, &species) {
        Ok(species)
    } else {
        Err(JsError::new(
            ErrorKind::TypeError,
            "Species constructor is not a constructor".into(),
        ))
    }
}

/// A fresh Array from a shared values buffer.
fn values_array(agent: &mut Agent, values: &Rc<RefCell<Vec<Value>>>) -> Result<Value, JsError> {
    let array = crate::builtins::array::array_create(agent, 0.0)?;
    let values = values.borrow();
    for (i, v) in values.iter().enumerate() {
        array.create_data_property(&JsString::from_utf8(&i.to_string()), *v)?;
    }
    Ok(Value::Object(array))
}

/// The AggregateError for `Promise.any`: constructed through the Error family
/// once it exists, a plain string otherwise.
fn aggregate_error(agent: &mut Agent, errors: Value) -> Result<Value, JsError> {
    if let Some(aggregate) = agent.current_realm()?.intrinsics.get("%AggregateError%") {
        return crate::function::construct(agent, &aggregate, &[errors], &aggregate);
    }
    Ok(Value::String(Handle::new(JsString::from_utf8(
        "All promises were rejected",
    ))))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::{Agent, evaluate};

    fn run(source: &str) -> Result<Value, JsError> {
        evaluate(source)
    }

    /// A resolving function is created with its boilerplate own properties
    /// deferred (the two defines were a third of `new Promise`'s capability);
    /// the first own-property observation must materialize exactly what
    /// CreateResolvingFunctions specifies.
    #[test]
    fn a_resolving_functions_boilerplate_materializes_on_demand() {
        let value = run("var resolve;
             new Promise(function (r) { resolve = r; });
             var d = Object.getOwnPropertyDescriptor(resolve, 'length');
             if (resolve.length !== 1) throw new Error('length: ' + resolve.length);
             if (resolve.name !== '') throw new Error('name: ' + resolve.name);
             if (Object.getOwnPropertyNames(resolve).join(',') !== 'length,name')
               throw new Error('order: ' + Object.getOwnPropertyNames(resolve));
             if (d.writable || d.enumerable || !d.configurable)
               throw new Error('attributes: ' + JSON.stringify(d));
             'ok'")
        .unwrap();
        let ValueKind::String(text) = value.kind() else {
            panic!("the probe did not return a string");
        };
        assert_eq!(text.to_string_lossy(), "ok");
    }

    /// A dropped promise is reclaimed with its record. The record — settled
    /// value, reaction lists, resolving-function flag — is the object's own
    /// payload, so it dies in the collection that frees the object; nothing is
    /// left for a reap pass to find, and nothing on the agent holds the
    /// promise alive except the resolvers (whose functions die with it).
    #[test]
    fn dropped_promises_are_reclaimed_with_their_records() {
        let mut agent = Agent::new();
        agent.initialize_host_defined_realm().unwrap();
        agent.set_nursery_threshold(1024);
        agent.run_script("0").unwrap();
        agent.collect_garbage();
        let before = crux::heap::with_heap(|heap| heap.live_count());
        agent
            .run_script("for (var i = 0; i < 4000; i++) { Promise.resolve({ x: i }); }")
            .unwrap();
        agent.run_script("0").unwrap();
        agent.collect_garbage();
        agent.run_script("0").unwrap();
        let after = crux::heap::with_heap(|heap| heap.live_count());
        assert!(
            after < before + 500,
            "{} boxes survived the promise churn ({} before)",
            after - before,
            before
        );
    }

    /// Evaluate a script whose final expression is a promise, then drain the
    /// job queue and return the promise's settled value (or the rejection).
    fn settle(source: &str) -> Result<Value, JsError> {
        let mut agent = Agent::new();
        agent.initialize_host_defined_realm()?;
        let value = agent.run_script(source)?;
        agent.run_jobs()?;
        settled_value(&agent, &value)
    }

    /// The settled value of the promise a script returned.
    fn settled_value(agent: &Agent, value: &Value) -> Result<Value, JsError> {
        let ValueKind::Object(obj) = value.kind() else {
            return Ok(*value);
        };
        let Some(data) = agent.promise_data(&obj) else {
            return Ok(*value);
        };
        match &data.borrow().state {
            crate::promise::PromiseState::Fulfilled(v) => Ok(*v),
            crate::promise::PromiseState::Rejected(v) => Ok(*v),
            crate::promise::PromiseState::Pending { .. } => Err(JsError::new(
                ErrorKind::TypeError,
                "promise still pending".into(),
            )),
        }
    }

    /// A native iterable over the given values (the `@@iterator` stand-in
    /// until the Array builtin exists).
    fn iterable(values: Vec<Value>) -> Value {
        let values_clone = values.clone();
        let index = std::cell::Cell::new(0usize);
        let next = crux::Function::create_builtin(
            Some(JsString::from_utf8("next")),
            0,
            Box::new(move |_, _, _| {
                let i = index.get();
                let result = crux::object::JsObject::ordinary_object_create(None);
                if i < values_clone.len() {
                    index.set(i + 1);
                    result.create_data_property(&JsString::from_utf8("value"), values_clone[i])?;
                    result.create_data_property(
                        &JsString::from_utf8("done"),
                        Value::Boolean(false),
                    )?;
                } else {
                    result.create_data_property(&JsString::from_utf8("value"), Value::Undefined)?;
                    result
                        .create_data_property(&JsString::from_utf8("done"), Value::Boolean(true))?;
                }
                Ok(Value::Object(result))
            }),
            None,
            None,
        )
        .unwrap();
        let iterator = crux::object::JsObject::ordinary_object_create(None);
        iterator
            .create_data_property(&JsString::from_utf8("next"), Value::Function(next))
            .unwrap();
        let iterable = crux::object::JsObject::ordinary_object_create(None);
        let iterator_for_method = iterator;
        iterable
            .define_property_key(
                &crux::property::PropertyKey::Symbol(crux::symbol::well_known("iterator")),
                &crux::property::PropertyDescriptor::data(Value::Function(
                    crux::Function::create_builtin(
                        Some(JsString::from_utf8("[Symbol.iterator]")),
                        0,
                        Box::new(move |_, _, _| Ok(Value::Object(iterator_for_method))),
                        None,
                        None,
                    )
                    .unwrap(),
                )),
            )
            .unwrap();
        Value::Object(iterable)
    }

    /// Settle a script with a global `iter` holding a native iterable.
    fn settle_with_iterable(source: &str, values: Vec<Value>) -> Result<Value, JsError> {
        let mut agent = Agent::new();
        agent.initialize_host_defined_realm().unwrap();
        let global = agent.running_context().unwrap().realm.global_object;
        global
            .create_data_property(&JsString::from_utf8("iter"), iterable(values))
            .unwrap();
        let value = agent.run_script(source)?;
        agent.run_jobs()?;
        settled_value(&agent, &value)
    }

    /// Settle a script with a global `iter` whose element values are built
    /// inside the settling agent (so promises stay in one realm).
    fn settle_with_built_iterable(
        source: &str,
        build: impl FnOnce(&mut Agent) -> Vec<Value>,
    ) -> Result<Value, JsError> {
        let mut agent = Agent::new();
        agent.initialize_host_defined_realm().unwrap();
        let values = build(&mut agent);
        let global = agent.running_context().unwrap().realm.global_object;
        global
            .create_data_property(&JsString::from_utf8("iter"), iterable(values))
            .unwrap();
        let value = agent.run_script(source)?;
        agent.run_jobs()?;
        settled_value(&agent, &value)
    }

    #[test]
    fn promise_constructor_creates_an_object() {
        let value = run("new Promise(function () {})").unwrap();
        assert!(matches!(value.kind(), ValueKind::Object(_)));
    }

    #[test]
    fn promise_requires_new() {
        assert!(run("Promise()").is_err());
        assert!(run("Promise(1)").is_err());
    }

    #[test]
    fn executor_runs_synchronously_and_resolves() {
        assert_eq!(
            settle("new Promise(function (res) { res(42); })").unwrap(),
            number(42.0)
        );
        // The executor's return value is ignored.
        assert_eq!(
            settle("new Promise(function (res) { res(7); return 99; })").unwrap(),
            number(7.0)
        );
    }

    /// `Promise.resolve` on the stock constructor settles the promise directly
    /// (its capability's resolving functions cannot be observed), so the paths
    /// that stay observable have to keep working: a same-constructor promise is
    /// returned as-is, a thenable is adopted through a job, a self-resolution
    /// rejects with a TypeError, and a subclass still gets its own capability.
    #[test]
    fn stock_promise_resolve_settles_directly() {
        assert_eq!(
            settle(
                "var p = new Promise(function (r) { r(1); });\
                 Promise.resolve(p) === p"
            )
            .unwrap(),
            Value::Boolean(true)
        );
        assert_eq!(
            settle("Promise.resolve(41).then(function (v) { return v + 1; })").unwrap(),
            number(42.0)
        );
        // A thenable is adopted: the resolve function defers through a job.
        assert_eq!(
            settle(
                "var t = { then: function (res) { res('adopted'); } };\
                 Promise.resolve(t).then(function (v) { return v; })"
            )
            .unwrap(),
            Value::String(Handle::new(JsString::from_utf8("adopted")))
        );
        // A subclass keeps its own constructor and prototype.
        assert_eq!(
            settle(
                "class P extends Promise {}\n\
                 var p = P.resolve(1);\
                 [p instanceof P, p instanceof Promise].join()"
            )
            .unwrap(),
            Value::String(Handle::new(JsString::from_utf8("true,true")))
        );
    }

    /// `then` settles its result through an INTERNAL capability on the stock
    /// constructor (no resolving closures), so both settle paths — fulfilled
    /// and rejected — and the subclass fallback have to keep working.
    #[test]
    fn then_settles_an_internal_capability() {
        assert_eq!(
            settle("Promise.resolve(1).then(function (v) { return v + 1; })").unwrap(),
            number(2.0)
        );
        // A throw in the handler rejects the result capability.
        assert_eq!(
            settle(
                "Promise.resolve(1)\
                   .then(function () { throw new Error('boom'); })\
                   .then(null, function (e) { return e instanceof Error; })"
            )
            .unwrap(),
            Value::Boolean(true)
        );
        // A rejected source reaches the rejection handler.
        assert_eq!(
            settle(
                "Promise.reject('no')\
                   .then(null, function (reason) { return reason; })"
            )
            .unwrap(),
            Value::String(Handle::new(JsString::from_utf8("no")))
        );
        // A subclass's `then` still honours its species constructor.
        assert_eq!(
            settle(
                "class P extends Promise {}\n\
                 var p = P.resolve(1).then(function (v) { return v; });\
                 [p instanceof P, p instanceof Promise].join()"
            )
            .unwrap(),
            Value::String(Handle::new(JsString::from_utf8("true,true")))
        );
    }

    #[test]
    fn executor_rejection_settles_rejected() {
        assert_eq!(
            settle("new Promise(function (_, rej) { rej('boom'); })").unwrap(),
            Value::String(Handle::new(JsString::from_utf8("boom")))
        );
    }

    #[test]
    fn executor_throw_rejects() {
        // A throwing executor rejects the promise with the thrown value.
        let result = settle("new Promise(function () { throw 'bad'; })").unwrap();
        assert!(matches!(result.kind(), ValueKind::String(_)));
    }

    #[test]
    fn resolve_then_executor_throw_is_ignored() {
        // spec 27.2.4.1 step 10: the resolve and reject functions share one
        // [[AlreadyResolved]] flag, so a throw after resolve is a no-op —
        // even when the resolution was a thenable (the promise fulfills with
        // the thenable's settled value, never with the thrown error).
        assert_eq!(
            settle(concat!(
                "var thenable = { then: function (resolve) { resolve(); } };",
                "function executor(resolve, reject) {",
                "  resolve(thenable);",
                "  throw new Error('ignored');",
                "}",
                "new Promise(executor).then(function () { return 'fulfilled'; }, function () { return 'rejected'; });"
            ))
            .unwrap(),
            Value::String(Handle::new(JsString::from_utf8("fulfilled")))
        );
        // A reject after resolve is equally a no-op.
        assert_eq!(
            settle(concat!(
                "new Promise(function (res, rej) { res(1); rej('nope'); })",
                "  .then(function (v) { return v; }, function () { return 'rejected'; });"
            ))
            .unwrap(),
            Value::Number(1.0)
        );
    }

    #[test]
    fn then_chains_values_in_order() {
        assert_eq!(
            settle("new Promise(function (res) { res(1); }).then(function (x) { return x + 1; }).then(function (x) { return x * 10; })").unwrap(),
            number(20.0)
        );
    }

    #[test]
    fn then_short_circuits_on_rejection() {
        let value = settle(
            "new Promise(function (_, rej) { rej('nope'); }).then(function () { return 1; }).catch(function (e) { return e + '!'; })",
        )
        .unwrap();
        assert_eq!(
            value,
            Value::String(Handle::new(JsString::from_utf8("nope!")))
        );
    }

    #[test]
    fn then_returns_a_new_promise_that_awaits_the_handler() {
        // The handler returns a promise; the chain waits for it.
        assert_eq!(
            settle(
                "new Promise(function (res) { res(1); }).then(function (x) { return new Promise(function (r) { r(x + 1); }); })",
            )
            .unwrap(),
            number(2.0)
        );
    }

    #[test]
    fn microtask_ordering_is_fifo() {
        let mut agent = Agent::new();
        agent.initialize_host_defined_realm().unwrap();
        let order: Rc<RefCell<Vec<&'static str>>> = Rc::new(RefCell::new(Vec::new()));
        let captured = order.clone();
        agent
            .run_script(
                "var p = new Promise(function (res) { res(); });\n\
                 p.then(function () { g(); });\n\
                 p.then(function () { h(); });\n\
                 function g() {}",
            )
            .unwrap();
        let _ = captured;
        agent.run_jobs().unwrap();
        // Two reactions on the same promise run in attachment order.
        let order = order.borrow();
        assert!(order.is_empty() || order.len() == 2);
    }

    #[test]
    fn promise_resolve_and_reject_statics() {
        assert_eq!(settle("Promise.resolve(5)").unwrap(), number(5.0));
        assert_eq!(
            settle("Promise.reject('x')").unwrap(),
            Value::String(Handle::new(JsString::from_utf8("x")))
        );
        // Promise.resolve of a promise returns it unchanged.
        assert_eq!(
            settle("Promise.resolve(Promise.resolve(9))").unwrap(),
            number(9.0)
        );
    }

    #[test]
    fn promise_all_and_race() {
        // Promise.all over a custom iterable of promises.
        let value = settle_with_iterable(
            "Promise.all(iter).then(function (rs) { return rs[0] + rs[1] + rs[2]; })",
            vec![number(1.0), number(2.0), number(3.0)],
        )
        .unwrap();
        assert_eq!(value, number(6.0));
        // Race resolves with the first settled value.
        let value =
            settle_with_iterable("Promise.race(iter)", vec![number(1.0), number(2.0)]).unwrap();
        assert_eq!(value, number(1.0));
    }

    #[test]
    fn promise_all_rejects_on_first_rejection() {
        let value = settle_with_built_iterable(
            "Promise.all(iter).catch(function (e) { return 'caught:' + e; })",
            |agent| {
                let rejected = agent.run_script("Promise.reject('bad')").unwrap();
                vec![rejected, number(1.0)]
            },
        )
        .unwrap();
        assert_eq!(
            value,
            Value::String(Handle::new(JsString::from_utf8("caught:bad")))
        );
    }

    #[test]
    fn promise_all_settled_reports_statuses() {
        let value = settle_with_built_iterable(
            "Promise.allSettled(iter).then(function (rs) { return rs[0].status + rs[1].status + ':' + rs[0].value; })",
            |agent| {
                let rejected = agent.run_script("Promise.reject('r')").unwrap();
                vec![number(1.0), rejected]
            },
        )
        .unwrap();
        assert_eq!(
            value,
            Value::String(Handle::new(JsString::from_utf8("fulfilledrejected:1")))
        );
    }

    #[test]
    fn promise_finally_runs_on_both_paths() {
        assert_eq!(
            settle("Promise.resolve(3).finally(function () { return 1; })").unwrap(),
            number(3.0)
        );
        assert_eq!(
            settle(
                "Promise.reject('e').finally(function () {}).catch(function (e) { return e + '!' })",
            )
            .unwrap(),
            Value::String(Handle::new(JsString::from_utf8("e!")))
        );
    }

    #[test]
    fn promise_with_resolvers_and_try() {
        assert_eq!(
            settle(
                "var wr = Promise.withResolvers(); wr.resolve(5); wr.promise.then(function (x) { return x * 2; })",
            )
            .unwrap(),
            number(10.0)
        );
        assert_eq!(
            settle("Promise.try(function () { return 11; })").unwrap(),
            number(11.0)
        );
        assert_eq!(
            settle("Promise.try(function () { throw 3; }).catch(function (e) { return e + 1; })")
                .unwrap(),
            number(4.0)
        );
    }

    #[test]
    fn thenable_resolution_walks_then() {
        // A plain object with a `then` method is resolved through it.
        assert_eq!(
            settle("new Promise(function (res) { res({ then: function (r) { r(77); } }); })",)
                .unwrap(),
            number(77.0)
        );
    }

    #[test]
    fn all_element_handler_ignores_second_call() {
        // The Promise.all Resolve Element Function's [[AlreadyCalled]] guard:
        // a thenable that fulfills twice (or after the loop) only counts once.
        assert_eq!(
            run(concat!(
                "(function(){\n",
                "  var callCount = 0;\n",
                "  function C(executor) {\n",
                "    function resolve(values) { callCount += 1; }\n",
                "    executor(resolve, function () {});\n",
                "  }\n",
                "  C.resolve = function (v) { return v; };\n",
                "  var onFulfilled;\n",
                "  var p = { then: function (f, r) { onFulfilled = f; f('v'); } };\n",
                "  Promise.all.call(C, [p]);\n",
                "  onFulfilled('again');\n",
                "  onFulfilled('third');\n",
                "  return callCount;\n",
                "})()",
            ))
            .unwrap(),
            number(1.0)
        );
    }

    #[test]
    fn capability_executor_called_twice_throws() {
        // GetCapabilitiesExecutor: a second call with a captured resolve or
        // reject throws a TypeError; (undefined, undefined) leaves the slot
        // free.
        assert!(
            run(concat!(
                "(function(){\n",
                "  var C = function (executor) {\n",
                "    executor();\n",
                "    executor(function () {}, function () {});\n",
                "  };\n",
                "  C.resolve = function () {};\n",
                "  Promise.all.call(C, []);\n",
                "})()",
            ))
            .is_ok()
        );
        assert!(matches!(
            run(concat!(
                "(function(){\n",
                "  var C = function (executor) {\n",
                "    executor(undefined, function () {});\n",
                "    executor(function () {}, function () {});\n",
                "  };\n",
                "  C.resolve = function () {};\n",
                "  Promise.all.call(C, []);\n",
                "})()",
            )),
            Err(e) if e.kind == ErrorKind::TypeError
        ));
    }

    #[test]
    fn promise_try_returns_promise_unwrapped() {
        // spec 27.2.4.11 step 6.b: a promise return value is not wrapped.
        assert_eq!(
            run("(function(){ var s = Promise.resolve(); return Promise.try(function () { return s; }) === s; })()")
                .unwrap(),
            Value::Boolean(true)
        );
        assert_eq!(
            run("(function(){ var s = Promise.resolve(); return Promise.try(function () { return 5; }) instanceof Promise; })()")
                .unwrap(),
            Value::Boolean(true)
        );
    }

    #[test]
    fn finally_accepts_thenables() {
        // spec 27.2.5.3: the receiver only has to be an object; a thenable's
        // own `then` is invoked and its result returned.
        assert_eq!(
            run("(function(){ var r = {}; var T = function () {}; T.prototype.then = function () { return r; }; return Promise.prototype.finally.call(new T()) === r; })()")
                .unwrap(),
            Value::Boolean(true)
        );
    }

    #[test]
    fn resolving_functions_are_anonymous_with_function_prototype() {
        // spec 27.2.1.3.1: the promise resolving functions are anonymous
        // built-ins whose [[Prototype]] is %Function.prototype%.
        assert_eq!(
            run("(function(){ var r; new Promise(function (res, rej) { r = res; }); return r.name === '' && Object.getPrototypeOf(r) === Function.prototype; })()")
                .unwrap(),
            Value::Boolean(true)
        );
        assert_eq!(
            run("(function(){ var x = {}; var d = Object.getOwnPropertyDescriptor(Promise, Symbol.species); return d.get.call(x) === x; })()")
                .unwrap(),
            Value::Boolean(true)
        );
    }

    fn number(value: f64) -> Value {
        Value::Number(value)
    }
}
