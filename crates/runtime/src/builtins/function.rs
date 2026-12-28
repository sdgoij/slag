//! The Function constructor and %Function.prototype% (spec 20.2).

use crux::convert::{to_integer_or_infinity, to_length, to_number};
use crux::error::{ErrorKind, JsError};
use crux::function::Function;
use crux::handle::Handle;
use crux::object::JsObject;
use crux::property::{PropertyDescriptor, PropertyKey};
use crux::string::JsString;
use crux::value::{Value, ValueKind, is_callable};

use crate::agent::Agent;
use crate::context::{as_object, get_property_key};
use crate::realm::Realm;

/// Intrinsic registry keys. The methods and the constructor are
/// agent-dependent (their crux closures cannot reach the agent), so the
/// runtime call/construct dispatchers recognize them by these identities.
const FUNCTION: &str = "%Function%";
const FUNCTION_PROTO: &str = "%Function.prototype%";
const APPLY: &str = "%Function.prototype.apply%";
const CALL: &str = "%Function.prototype.call%";
const BIND: &str = "%Function.prototype.bind%";
const TO_STRING: &str = "%Function.prototype.toString%";
const HAS_INSTANCE: &str = "%Function.prototype.@@hasInstance%";
pub(crate) const LEGACY_ARGUMENTS: &str = "%Function.prototype.arguments%";
pub(crate) const LEGACY_ARGUMENTS_SET: &str = "%Function.prototype.arguments.set%";
pub(crate) const LEGACY_CALLER: &str = "%Function.prototype.caller%";
pub(crate) const LEGACY_CALLER_SET: &str = "%Function.prototype.caller.set%";

/// Install the Function intrinsics and the global `Function` binding
/// (spec 20.2.1-20.2.3), during SetDefaultGlobalBindings.
pub fn install(realm: &Handle<Realm>) -> Result<(), JsError> {
    // %Function.prototype% (20.2.3): a built-in function object with no
    // [[Construct]] and no `prototype` property. Its [[Prototype]] is
    // %Object.prototype% once the Phase 8 object intrinsics exist; null now.
    let function_proto = Function::create_builtin(
        Some(JsString::from_utf8("")),
        0,
        Box::new(|_, _, _| Ok(Value::Undefined)),
        None,
        None,
    )?;
    // The prototype and constructor are only Rust locals until they are
    // defined into the intrinsic table; the set_prototype/constructor steps
    // between them allocate.
    let mut roots = crux::heap::RootScope::new();
    roots.root_box(function_proto);
    let object_proto = realm
        .intrinsics
        .get("%Object.prototype%")
        .and_then(|value| as_object(&value));
    function_proto.object.set_prototype_of(object_proto)?;
    let function_proto_value = Value::Function(function_proto);

    // %Function% (20.2.1): call and construct both run CreateDynamicFunction.
    let function_ctor = Function::create_builtin(
        Some(JsString::from_utf8("Function")),
        1,
        Box::new(placeholder("Function")),
        Some(Box::new(placeholder("Function"))),
        None,
    )?;
    roots.root_box(function_ctor);
    let function_ctor_value = Value::Function(function_ctor);

    realm
        .intrinsics
        .define(FUNCTION_PROTO, function_proto_value);
    realm.intrinsics.define(FUNCTION, function_ctor_value);

    // 20.2.2 Function.prototype: non-writable and non-configurable.
    function_ctor.define_property(
        &JsString::from_utf8("prototype"),
        &PropertyDescriptor {
            value: Some(function_proto_value),
            writable: Some(false),
            get: None,
            set: None,
            enumerable: Some(false),
            configurable: Some(false),
        },
    )?;
    // 20.2.3.1 constructor back-reference.
    function_proto.define_property(
        &JsString::from_utf8("constructor"),
        &PropertyDescriptor {
            value: Some(function_ctor_value),
            writable: Some(true),
            get: None,
            set: None,
            enumerable: Some(false),
            configurable: Some(true),
        },
    )?;
    // The constructor's own [[Prototype]] is %Function.prototype%.
    let proto_handle = function_proto.object.handle().ok_or_else(|| {
        JsError::new(
            ErrorKind::TypeError,
            "%Function.prototype% has no object handle".into(),
        )
    })?;
    function_ctor.object.set_prototype_of(Some(proto_handle))?;

    install_methods(realm, &function_proto)?;

    // The global `Function` property (20.2.1).
    realm.global_object.define_property_or_throw(
        &JsString::from_utf8("Function"),
        &PropertyDescriptor {
            value: Some(function_ctor_value),
            writable: Some(true),
            get: None,
            set: None,
            enumerable: Some(false),
            configurable: Some(true),
        },
    )?;
    Ok(())
}

/// The `%Function.prototype%` methods (20.2.3.2-20.2.3.7). All bodies are
/// placeholders; `runtime::function::call` dispatches by intrinsic identity.
fn install_methods(
    realm: &Handle<Realm>,
    function_proto: &Handle<Function>,
) -> Result<(), JsError> {
    let proto = function_proto.object.handle().ok_or_else(|| {
        JsError::new(
            ErrorKind::TypeError,
            "%Function.prototype% has no object handle".into(),
        )
    })?;
    let methods = [
        (
            APPLY,
            "apply",
            2,
            PropertyDescriptor {
                value: None,
                writable: Some(true),
                get: None,
                set: None,
                enumerable: Some(false),
                configurable: Some(true),
            },
        ),
        (
            CALL,
            "call",
            1,
            PropertyDescriptor {
                value: None,
                writable: Some(true),
                get: None,
                set: None,
                enumerable: Some(false),
                configurable: Some(true),
            },
        ),
        (
            BIND,
            "bind",
            1,
            PropertyDescriptor {
                value: None,
                writable: Some(true),
                get: None,
                set: None,
                enumerable: Some(false),
                configurable: Some(true),
            },
        ),
        (
            TO_STRING,
            "toString",
            0,
            PropertyDescriptor {
                value: None,
                writable: Some(true),
                get: None,
                set: None,
                enumerable: Some(false),
                configurable: Some(true),
            },
        ),
    ];
    for (intrinsic, name, length, mut desc) in methods {
        let method = Function::create_builtin(
            Some(JsString::from_utf8(name)),
            length,
            Box::new(placeholder(name)),
            None,
            Some(proto),
        )?;
        realm.intrinsics.define(intrinsic, Value::Function(method));
        desc.value = Some(Value::Function(method));
        function_proto.define_property(&JsString::from_utf8(name), &desc)?;
    }

    // 20.2.3.6 Function.prototype[@@hasInstance]: non-writable and
    // non-configurable so `instanceof` stays tamper-proof.
    let has_instance = Function::create_builtin(
        Some(JsString::from_utf8("[Symbol.hasInstance]")),
        1,
        Box::new(placeholder("Function.prototype[@@hasInstance]")),
        None,
        Some(proto),
    )?;
    realm
        .intrinsics
        .define(HAS_INSTANCE, Value::Function(has_instance));
    function_proto.define_property_key(
        &PropertyKey::Symbol(crux::symbol::well_known("hasInstance")),
        &PropertyDescriptor {
            value: Some(Value::Function(has_instance)),
            writable: Some(false),
            get: None,
            set: None,
            enumerable: Some(false),
            configurable: Some(false),
        },
    )?;

    // 20.2.3.1 Function.prototype.caller/arguments: own accessor properties
    // whose get and set are %ThrowTypeError% (spec 10.2.2) — the built-ins
    // `prop-desc` fixtures require that getter/setter identity, and a strict,
    // arrow, method, async, generator, class, bound or builtin function must
    // throw. The web-legacy values live on each SLOPPY ordinary function's own
    // accessors instead (`function::ensure_function_properties` installs
    // them): `f.arguments` is then the live arguments object of the running
    // activation, or null.
    let thrower = crux::function::throw_type_error(Some(proto))?;
    let thrower_value = Value::Function(thrower);
    realm
        .intrinsics
        .define("%ThrowTypeError%", Value::Function(thrower));
    for name in ["caller", "arguments"] {
        function_proto.define_property(
            &JsString::from_utf8(name),
            &PropertyDescriptor {
                value: None,
                writable: None,
                get: Some(thrower_value),
                set: Some(thrower_value),
                enumerable: Some(false),
                configurable: Some(true),
            },
        )?;
    }
    // The magic getter/setter pair a sloppy ordinary function carries as its
    // own `caller`/`arguments` (see `define_legacy_accessors`). Not installed
    // on the prototype: only the intrinsic identities are needed.
    for (name, get_key, set_key) in [
        ("arguments", LEGACY_ARGUMENTS, LEGACY_ARGUMENTS_SET),
        ("caller", LEGACY_CALLER, LEGACY_CALLER_SET),
    ] {
        let getter = Function::create_builtin(
            Some(JsString::from_utf8(&format!("get {name}"))),
            0,
            Box::new(placeholder("Function.prototype legacy accessor")),
            None,
            Some(proto),
        )?;
        // The setter's creation below allocates; the getter is only a Rust
        // local until it is defined into the intrinsic table.
        let mut roots = crux::heap::RootScope::new();
        roots.root_box(getter);
        let setter = Function::create_builtin(
            Some(JsString::from_utf8(&format!("set {name}"))),
            1,
            Box::new(placeholder("Function.prototype legacy accessor")),
            None,
            Some(proto),
        )?;
        roots.root_box(setter);
        realm.intrinsics.define(get_key, Value::Function(getter));
        realm.intrinsics.define(set_key, Value::Function(setter));
    }
    Ok(())
}

/// A placeholder body for the agent-dispatched Function built-ins; the
/// runtime dispatcher intercepts calls before the closure can run.
fn placeholder(name: &str) -> crux::function::NativeFn {
    let name = name.to_string();
    Box::new(move |_, _, _| {
        Err(JsError::new(
            ErrorKind::TypeError,
            format!("{name} must be dispatched by the runtime"),
        ))
    })
}

/// The native handler for a Function prototype builtin, so a warm call
/// dispatches in O(1) instead of running the identity chain in
/// [`dispatch_call`]. Registered at `Intrinsics::define` time like the other
/// builtins' handlers. `%Function%` itself has none: the handler ABI passes
/// `this`, not the callee, and the constructor reads the callee. The chain
/// stays as the fallback for a name with no handler (the legacy accessors).
pub(crate) fn handler_for(name: &str) -> Option<crate::function::BuiltinHandler> {
    match name {
        APPLY => Some(apply),
        CALL => Some(call_method),
        BIND => Some(bind),
        TO_STRING => Some(|agent, this, _| function_to_string(agent, this)),
        HAS_INSTANCE => Some(|agent, this, args| {
            let value = args.first().cloned().unwrap_or(Value::Undefined);
            crate::expr::ordinary_has_instance(agent, this, &value)
        }),
        _ => None,
    }
}

/// Route a call to the Function built-ins by intrinsic identity.
pub fn dispatch_call(
    agent: &mut Agent,
    callee: &Value,
    this: &Value,
    args: &[Value],
) -> Option<Result<Value, JsError>> {
    let realm = agent.current_realm().ok()?;
    let intrinsics = &realm.intrinsics;
    if intrinsics.get(FUNCTION).as_ref() == Some(callee) {
        let (params, body) = split_dynamic_args(args);
        return Some(create_dynamic_function(
            agent,
            callee,
            &Value::Undefined,
            params,
            body,
        ));
    }
    if intrinsics.get(APPLY).as_ref() == Some(callee) {
        return Some(apply(agent, this, args));
    }
    if intrinsics.get(CALL).as_ref() == Some(callee) {
        return Some(call_method(agent, this, args));
    }
    if intrinsics.get(BIND).as_ref() == Some(callee) {
        return Some(bind(agent, this, args));
    }
    if intrinsics.get(TO_STRING).as_ref() == Some(callee) {
        return Some(function_to_string(agent, this));
    }
    if intrinsics.get(HAS_INSTANCE).as_ref() == Some(callee) {
        let value = args.first().cloned().unwrap_or(Value::Undefined);
        return Some(crate::expr::ordinary_has_instance(agent, this, &value));
    }
    if intrinsics.get(LEGACY_ARGUMENTS).as_ref() == Some(callee) {
        return Some(legacy_arguments_getter(agent, this));
    }
    if intrinsics.get(LEGACY_CALLER).as_ref() == Some(callee) {
        return Some(legacy_caller_getter(agent, this));
    }
    if intrinsics.get(LEGACY_ARGUMENTS_SET).as_ref() == Some(callee)
        || intrinsics.get(LEGACY_CALLER_SET).as_ref() == Some(callee)
    {
        return Some(legacy_restricted_setter(agent, this));
    }
    None
}

fn restricted_error() -> JsError {
    JsError::new(
        ErrorKind::TypeError,
        "'caller', 'callee', and 'arguments' properties may not be accessed on strict mode functions or the arguments objects for calls to them".into(),
    )
}

/// Whether the legacy `caller`/`arguments` accessors serve `this`: a sloppy
/// ordinary function — not a method, arrow, async, generator, class
/// constructor, bound function, or builtin (those have no `EcmaFunction`
/// record at all). Matches the predicate that used to decide which functions
/// got their own restricted properties.
fn legacy_eligible(agent: &Agent, this: &Value) -> bool {
    let ValueKind::Function(function) = this.kind() else {
        return false;
    };
    agent.ecma_function(&function.id()).is_some_and(|data| {
        data.this_mode == crate::function::ThisMode::Sloppy
            && !data.is_method
            && !data.is_async
            && !data.is_generator
    })
}

/// `Function.prototype.arguments` getter: the live arguments object of the
/// innermost running activation of `this`, or null when it is not running.
fn legacy_arguments_getter(agent: &mut Agent, this: &Value) -> Result<Value, JsError> {
    if !legacy_eligible(agent, this) {
        return Err(restricted_error());
    }
    Ok(running_arguments(agent, this).unwrap_or(Value::Null))
}

/// `Function.prototype.caller` getter. The web-legacy value is the function
/// that called the current activation, but only when it is itself a sloppy
/// ordinary function: a strict, arrow, async, generator, method, or native
/// caller is censored to null (and a top-level caller has none).
fn legacy_caller_getter(agent: &mut Agent, this: &Value) -> Result<Value, JsError> {
    if !legacy_eligible(agent, this) {
        return Err(restricted_error());
    }
    let caller = agent
        .caller_of_activation(this)
        .filter(|caller| legacy_eligible(agent, caller));
    Ok(caller.unwrap_or(Value::Null))
}

/// The legacy setters. V8's own slot is a non-writable data property, so a
/// sloppy assignment is ignored; every other receiver throws.
fn legacy_restricted_setter(agent: &mut Agent, this: &Value) -> Result<Value, JsError> {
    if !legacy_eligible(agent, this) {
        return Err(restricted_error());
    }
    Ok(Value::Undefined)
}

/// The activation's arguments object, recorded on its execution context when
/// materialized. A body that never names `arguments` still exposes it to the
/// legacy `f.arguments` accessor.
fn running_arguments(agent: &mut Agent, function: &Value) -> Option<Value> {
    let value = agent.activation_arguments(function)?;
    is_arguments_object(&value).then_some(value)
}

fn is_arguments_object(value: &Value) -> bool {
    match value.kind() {
        ValueKind::Object(object) => matches!(object.kind, crux::object::ObjectKind::Arguments(_)),
        _ => false,
    }
}

/// Route `new` on the Function constructor to CreateDynamicFunction.
pub fn dispatch_construct(
    agent: &mut Agent,
    callee: &Value,
    args: &[Value],
    new_target: &Value,
) -> Option<Result<Value, JsError>> {
    let realm = agent.current_realm().ok()?;
    if realm.intrinsics.get(FUNCTION).as_ref() == Some(callee) {
        let (params, body) = split_dynamic_args(args);
        return Some(create_dynamic_function(
            agent, callee, new_target, params, body,
        ));
    }
    None
}

/// The last argument is the body, the rest are parameters.
fn split_dynamic_args(args: &[Value]) -> (&[Value], Option<&Value>) {
    match args.split_last() {
        Some((body, params)) => (params, Some(body)),
        None => (&[], None),
    }
}

/// CreateDynamicFunction (spec 20.2.1.1), kind ~normal~: assemble the source
/// `function anonymous(params\n) {\nbody\n}`, parse it, and instantiate an
/// ordinary function with the GetPrototypeFromConstructor prototype.
fn create_dynamic_function(
    agent: &mut Agent,
    ctor: &Value,
    new_target: &Value,
    param_args: &[Value],
    body_arg: Option<&Value>,
) -> Result<Value, JsError> {
    let new_target = if matches!(new_target.kind(), ValueKind::Undefined) {
        *ctor
    } else {
        *new_target
    };
    let mut param_strings = Vec::new();
    for arg in param_args {
        param_strings.push(crate::context::to_string(agent, arg)?);
    }
    let body_string = match body_arg {
        Some(arg) => crate::context::to_string(agent, arg)?,
        None => crux::string::JsString::from_utf8(""),
    };
    // HostEnsureCanCompileStrings (spec 20.2.1.1 step 3): the Function
    // constructor compiles a string like `eval` does, and the same policy — a
    // host hook and the realm's own permission — applies to it.
    let realm = agent.current_realm()?;
    crate::host::ensure_can_compile_strings(agent, &realm, &param_strings, &body_string, false)?;
    let param_string = param_strings
        .iter()
        .map(crux::string::JsString::to_string_lossy)
        .collect::<Vec<_>>()
        .join(",");
    // The parameter text must be a complete FormalParameters on its own (a
    // comment it opens must not be closed by the body).
    parser::parse_dynamic_parameters(&param_string)?;
    let body_string = body_string.to_string_lossy();
    let source = format!("function anonymous({param_string}\n) {{\n{body_string}\n}}");
    let function_ast = parser::parse_function(&source)?;
    let func_proto = get_prototype_from_constructor(agent, &new_target)?;
    let environment = agent.current_realm()?.global_env();
    crate::function::instantiate_dynamic_function(
        agent,
        &function_ast,
        environment,
        func_proto,
        Some(crux::string::JsString::from_utf8(&source)),
    )
}

/// GetPrototypeFromConstructor (spec 10.2.4): `constructor.prototype` when it
/// is an object, else the realm's %Function.prototype% (GetFunctionRealm).
fn get_prototype_from_constructor(
    agent: &mut Agent,
    constructor: &Value,
) -> Result<Handle<JsObject>, JsError> {
    let proto = get_property_key(
        agent,
        constructor,
        &PropertyKey::from_utf8("prototype"),
        *constructor,
    )?;
    match as_object(&proto) {
        Some(handle) => Ok(handle),
        None => crate::context::get_function_realm(agent, constructor)?
            .intrinsics
            .get(FUNCTION_PROTO)
            .and_then(|value| as_object(&value))
            .ok_or_else(|| {
                JsError::new(
                    ErrorKind::TypeError,
                    format!("{FUNCTION_PROTO} is not defined"),
                )
            }),
    }
}

/// Function.prototype.apply (spec 20.2.3.2).
fn apply(agent: &mut Agent, this: &Value, args: &[Value]) -> Result<Value, JsError> {
    let func = *this;
    if !is_callable(&func) {
        return Err(JsError::new(
            ErrorKind::TypeError,
            "Apply must be called on a function".into(),
        ));
    }
    let this_arg = args.first().cloned().unwrap_or(Value::Undefined);
    let arg_array = args.get(1).cloned().unwrap_or(Value::Undefined);
    if matches!(arg_array.kind(), ValueKind::Undefined | ValueKind::Null) {
        return match try_fast_call(agent, &func, this_arg, &[]) {
            Some(result) => result,
            None => {
                crate::call_census::mark_call_origin(crate::call_census::ORIGIN_APPLY);
                crate::function::call(agent, &func, this_arg, &[])
            }
        };
    }
    let arg_list = create_list_from_array_like(agent, &arg_array)?;
    // The list is a Rust local across the callee's allocation.
    let mut roots = crux::heap::RootScope::new();
    roots.root_slice(&arg_list);
    match try_fast_call(agent, &func, this_arg, &arg_list) {
        Some(result) => result,
        None => {
            crate::call_census::mark_call_origin(crate::call_census::ORIGIN_APPLY);
            crate::function::call(agent, &func, this_arg, &arg_list)
        }
    }
}

/// Function.prototype.call (spec 20.2.3.4).
fn call_method(agent: &mut Agent, this: &Value, args: &[Value]) -> Result<Value, JsError> {
    let func = *this;
    if !is_callable(&func) {
        return Err(JsError::new(
            ErrorKind::TypeError,
            "Call must be called on a function".into(),
        ));
    }
    let this_arg = args.first().cloned().unwrap_or(Value::Undefined);
    let rest = args.get(1..).unwrap_or(&[]);
    match try_fast_call(agent, &func, this_arg, rest) {
        Some(result) => result,
        None => {
            crate::call_census::mark_call_origin(crate::call_census::ORIGIN_APPLY);
            crate::function::call(agent, &func, this_arg, rest)
        }
    }
}

/// A loop-scoped leaf Vm for a builtin that dispatches a caller-supplied
/// callback per element.
///
/// Every `try_leaf_call` pays two pool round trips plus `return_vm`'s full
/// reset (~45 field stores and ~25 stack clears). A successful leaf run
/// restores every persistent field it touched — the value stack to the call
/// site, `leaf_frame_base`/`offset`, `body_context`, `lexical_env`, and (on
/// the step path) `ip`, `strict`, `chain_short`, `loop_counter` and the
/// array-index/call-args stacks — so one Vm can serve a whole callback loop
/// and needs only [`Vm::rebind`] between calls. `forEach`/`map`-style builtins
/// therefore hold this guard across their loop instead of taking a Vm per
/// element.
#[derive(Default)]
pub(crate) struct CallbackVm {
    vm: Option<Box<crate::ir::Vm>>,
    leaf: CallbackLeaf,
}

/// A callback loop's reusable leaf state. Every element dispatches the same
/// callee value with the same running environment, so the entry the leaf probe
/// would re-derive is kept here, and the loop's GC registration (which roots
/// the pooled Vm and its body for a collection) stays open across elements
/// instead of being pushed and popped per call.
#[derive(Default)]
struct CallbackLeaf {
    entry: Option<(u64, crate::ir::LeafEntry)>,
    run: Option<crate::ir::LeafRunGuard>,
}

impl CallbackVm {
    /// Dispatch one callback: a certified leaf runs on the loop's Vm, a native
    /// callee runs its own handler/closure, and anything else takes the general
    /// `crate::function::call`.
    pub(crate) fn call(
        &mut self,
        agent: &mut Agent,
        callee: &Value,
        this: Value,
        args: &[Value],
    ) -> Result<Value, JsError> {
        // The leaf probe comes first: it is the lane every JS callback takes,
        // so the native probe stays off that path. A builtin callee pays it
        // once and fails on the `EcmaScript` gate.
        match try_leaf_call_cached(agent, &mut self.vm, &mut self.leaf, callee, this, args) {
            Some(result) => result,
            None => match try_builtin_call(agent, callee, this, args) {
                Some(result) => result,
                None => {
                    crate::call_census::mark_call_origin(crate::call_census::ORIGIN_CALLBACK);
                    crate::function::call(agent, callee, this, args)
                }
            },
        }
    }

    /// Run `body` with a loop-scoped leaf Vm, returning the Vm to the pool on
    /// both the completion and the error path.
    pub(crate) fn with<R>(
        agent: &mut Agent,
        body: impl FnOnce(&mut Agent, &mut Self) -> Result<R, JsError>,
    ) -> Result<R, JsError> {
        let mut callback = Self::default();
        let result = body(agent, &mut callback);
        callback.finish(agent);
        result
    }

    /// Hand the Vm back to the pool. Dropping the guard without finishing is
    /// memory-safe and correct (the Vm is deallocated rather than pooled), so
    /// an error path may simply unwind; this keeps the pool's capacity for
    /// the common completion. The slot only ever holds a Vm whose last leaf
    /// run completed, so the cheap cleanup applies.
    pub(crate) fn finish(&mut self, agent: &mut Agent) {
        // Drop the loop's registration before the Vm returns to the pool: a
        // pooled Vm is not an active run, and the tracer follows both pointers.
        self.leaf = CallbackLeaf::default();
        if let Some(vm) = self.vm.take() {
            agent.return_leaf_vm(vm);
        }
    }
}

/// The callback lane's native arm: a builtin callee's registered handler (or
/// its own crux-native closure) is the whole call, so none of `call_inner`'s
/// scaffolding is needed — no `ecma_functions` lookup, no dispatch-chain
/// resolution, no `with_agent` frame round trip. The warm verdict comes from
/// the agent's direct-mapped cell (`Agent::builtin_call_lookup`), which is
/// what makes a caller-supplied native callback (`forEach(Math.abs)`) cost a
/// cell probe rather than the two hash lookups and the chain walk the general
/// path pays per call.
///
/// `None` for anything this lane does not cover (a non-builtin callee, a
/// builtin whose dispatch is not registered or not yet memoized, or a
/// multi-realm run, where the callee's own realm must become current).
/// Re-entrancy needs no special case here: a host callback marked re-entrant
/// may run JS, and a nested run takes its own Vm through `call_inner`, which
/// is exactly what the general path does for it today.
pub(crate) fn try_builtin_call(
    agent: &mut Agent,
    callee: &Value,
    this: Value,
    args: &[Value],
) -> Option<Result<Value, JsError>> {
    if agent.realm_count.get() != 1 {
        return None;
    }
    let ValueKind::Function(function) = callee.kind() else {
        return None;
    };
    let crux::function::FunctionKind::Builtin { call, .. } = &function.kind else {
        return None;
    };
    // A termination request stops the next call (the general path checks it in
    // `call_inner`); a builtin dispatch must not start once it is up.
    if agent.is_terminating() {
        return Some(Err(crate::agent::termination_error()));
    }
    match agent.builtin_call_lookup(function.id(), call.is_some(), function.resolver().is_some()) {
        crate::function::BuiltinCall::Handler { handler, .. } => Some(crux::function::with_agent(
            agent as *mut Agent as *mut (),
            || handler(agent, &this, args),
        )),
        crate::function::BuiltinCall::Resolver => {
            let (flag, data, is_reject) = function.resolver()?;
            Some(crux::function::with_agent(
                agent as *mut Agent as *mut (),
                || crate::builtins::promise::dispatch_resolver(agent, flag, data, is_reject, args),
            ))
        }
        crate::function::BuiltinCall::Native { .. } => {
            let native = call.as_ref()?;
            Some(crux::function::with_agent(
                agent as *mut Agent as *mut (),
                || native(agent as *mut Agent as *mut (), &this, args),
            ))
        }
        crate::function::BuiltinCall::Other => None,
    }
}

/// The cheap lane for a Rust-initiated call: a certified leaf runs on a pooled
/// Vm, a builtin callee runs its own handler or closure, and `None` leaves the
/// caller on the general `crate::function::call`. The leaf probe comes first
/// so a JS callback does not pay the native probe.
pub(crate) fn try_fast_call(
    agent: &mut Agent,
    callee: &Value,
    this: Value,
    args: &[Value],
) -> Option<Result<Value, JsError>> {
    if let Some(result) = try_leaf_call(agent, callee, this, args) {
        return Some(result);
    }
    try_builtin_call(agent, callee, this, args)
}

/// The apply/call builtins' leaf fast path, shared with `function::call_callback`:
/// a certified-leaf callee runs through the leaf machinery on a pooled Vm — the
/// register-op (or JIT) body execution with no execution-context push, mirroring
/// how the vector-call steps route a `f(...args)` call through `do_call_fast`.
/// `None` when the callee is not a leaf-inlineable ES function (the caller falls
/// back to the general `crate::function::call`).
pub(crate) fn try_leaf_call(
    agent: &mut Agent,
    func: &Value,
    this_arg: Value,
    arg_list: &[Value],
) -> Option<Result<Value, JsError>> {
    let mut slot = None;
    let mut leaf = CallbackLeaf::default();
    let result = try_leaf_call_cached(agent, &mut slot, &mut leaf, func, this_arg, arg_list);
    // Release the run registration before the Vm goes back to the pool.
    leaf.run = None;
    if let Some(vm) = slot.take() {
        agent.return_leaf_vm(vm);
    }
    result
}

/// `try_leaf_call` with the Vm and the resolved entry held by the caller: `slot`
/// carries a Vm across calls and a successful run leaves it in `slot` again, and
/// `leaf` carries the entry for the callee the previous call used. On an error
/// the Vm goes back to the pool through the full reset, because an unwind may
/// leave the value stack past the call site.
#[allow(clippy::too_many_arguments)]
fn try_leaf_call_cached(
    agent: &mut Agent,
    slot: &mut Option<Box<crate::ir::Vm>>,
    leaf: &mut CallbackLeaf,
    func: &Value,
    this_arg: Value,
    arg_list: &[Value],
) -> Option<Result<Value, JsError>> {
    // Mirror `fast_call_core`'s leaf gate: a single realm (the leaf runs
    // with the current realm), an EcmaScript function, and a warm leaf
    // cache entry. `leaf_lookup` may populate the cache, so clone the
    // entry fields before the agent is reborrowed by the run below.
    if agent.realm_count.get() != 1 {
        return None;
    }
    let ValueKind::Function(function) = func.kind() else {
        return None;
    };
    if !matches!(function.kind, crux::function::FunctionKind::EcmaScript) {
        return None;
    }
    // A loop's callee is one function value, so the previous element's entry
    // is the answer here: the probe, the `Rc` bump and the entry clone are
    // paid once per loop instead of once per element.
    let id = function.id();
    let entry = match &leaf.entry {
        Some((cached_id, entry)) if *cached_id == id => entry.clone(),
        _ => {
            let entry = agent.leaf_lookup(id)?;
            let entry = crate::ir::LeafEntry {
                ir: entry.ir,
                strict: entry.strict,
                environment: entry.environment,
                construct_inline: false,
            };
            leaf.entry = Some((id, entry.clone()));
            entry
        }
    };
    let interpreted = entry.ir.steps.len() <= crate::ir::CALLBACK_INTERPRET_AT_MOST_STEPS;
    if slot.is_none()
        && let Some(vm) = crate::ir::current_active_vm()
        && let Some(result) = crate::ir::Vm::try_host_leaf_entry(
            vm,
            agent,
            &entry,
            func,
            this_arg,
            arg_list,
            interpreted,
        )
    {
        return Some(result);
    }
    let env = {
        let Ok(context) = agent.running_context() else {
            return None;
        };
        context.lexical_environment
    };
    let mut vm = match slot.take() {
        Some(mut vm) => {
            vm.rebind(env, entry.strict);
            vm
        }
        None => {
            crate::call_census::count(crate::call_census::POOL_LEAF);
            agent.take_vm(env, entry.strict)
        }
    };
    // GC-2: the leaf's arguments and result live on this pooled Vm's
    // stack, which the precise tracer cannot see — register the Vm as an
    // active run for the whole leaf window (the pushes and the body), so
    // a budget collection inside the body traces it exactly like
    // `run_inner`. A loop keeps the registration open across elements (the
    // stack is empty between them), and only re-points it when the callee
    // changes.
    let body = std::rc::Rc::as_ptr(&entry.ir);
    match &mut leaf.run {
        Some(run) => run.retarget(body),
        none => *none = Some(crate::ir::LeafRunGuard::open(&mut *vm, body)),
    }
    let argc = arg_list.len();
    // A small leaf callee runs faster interpreted than through the compiled
    // lane: from a Rust caller the JIT entry point pays `lookup_info`, the
    // `leaf_gen` bump and the `run_jit_leaf` prologue per element, which a
    // three-step body does not repay (21.0 ms against 18.1 ms on
    // `opcost/array_for_each`'s shape). Above the threshold the compiled body
    // is the winner and keeps the lane.
    let result = {
        vm.stack.push(this_arg);
        vm.stack.push(*func);
        vm.stack.extend_from_slice(arg_list);
        // The entry is already resolved: run its leaf arm directly instead of
        // `do_call_fast`, which would re-derive the same entry (a second
        // `leaf_lookup`) and re-run the call-site gate on every element.
        if interpreted {
            vm.run_leaf_entry_interpreted(agent, argc, this_arg, entry, 2)
        } else {
            vm.run_leaf_entry(agent, argc, this_arg, entry, 2)
        }
    }
    .and_then(|()| {
        vm.stack.pop().ok_or_else(|| {
            JsError::new(
                ErrorKind::TypeError,
                "the leaf call produced no result".into(),
            )
        })
    });
    match &result {
        Ok(_) => *slot = Some(vm),
        Err(_) => {
            // The Vm goes back to the pool through the full reset, and a
            // pooled Vm must not stay registered as an active run.
            leaf.entry = None;
            leaf.run = None;
            agent.return_vm(vm);
        }
    }
    Some(result)
}

/// Function.prototype.bind (spec 20.2.3.3).
fn bind(agent: &mut Agent, this: &Value, args: &[Value]) -> Result<Value, JsError> {
    let target = *this;
    if !is_callable(&target) {
        return Err(JsError::new(
            ErrorKind::TypeError,
            "Bind must be called on a function".into(),
        ));
    }
    let this_arg = args.first().cloned().unwrap_or(Value::Undefined);
    let bound_args = args.get(1..).unwrap_or(&[]).to_vec();
    // BoundFunctionCreate (spec 10.4.1.3 step 1): the bound function's
    // [[Prototype]] is the TARGET's, not %Function.prototype% — that is what
    // makes `instanceof` and a subclassed constructor's bind work.
    let proto = match target.kind() {
        ValueKind::Function(function) => function.get_prototype_of()?,
        ValueKind::Object(object) => object.get_prototype_of()?,
        _ => None,
    };
    let bound = Function::bound_function_create(target, this_arg, bound_args.clone(), proto)?;
    // `bound` is a Rust local across the target's own-property reads and the
    // `length`/`name` defines below, all of which allocate. Its own allocation
    // collect promotes it to old under `--gc-stress`, so the next major would
    // sweep it here — the `__join` bound function `test262/harness/
    // propertyHelper.js` assigns to the global (`JsObject -> Function`).
    let mut bound_roots = crux::heap::RootScope::new();
    bound_roots.root_box(bound);

    // SetFunctionLength (spec steps 4-7): always an own `length`, computed
    // from the target's when it is a Number. A deferred target has no own
    // `length` yet, so the HasOwnProperty below would answer false.
    if let ValueKind::Function(function) = target.kind() {
        crate::function::ensure_function_properties(agent, &function)?;
    }
    let mut length = 0.0;
    let has_length = match target.kind() {
        ValueKind::Function(f) => f.has_own_property(&JsString::from_utf8("length"))?,
        ValueKind::Object(obj) => obj.has_own_property(&JsString::from_utf8("length"))?,
        _ => false,
    };
    if has_length {
        let target_length =
            get_property_key(agent, &target, &PropertyKey::from_utf8("length"), target)?;
        if let ValueKind::Number(number) = target_length.kind() {
            let int = to_integer_or_infinity(number);
            length = if int == f64::INFINITY {
                f64::INFINITY
            } else if int == f64::NEG_INFINITY {
                0.0
            } else {
                (int - bound_args.len() as f64).max(0.0)
            };
        }
    }
    bound.define_property(
        &JsString::from_utf8("length"),
        &PropertyDescriptor {
            value: Some(Value::Number(length)),
            writable: Some(false),
            get: None,
            set: None,
            enumerable: Some(false),
            configurable: Some(true),
        },
    )?;

    // SetFunctionName with the "bound " prefix (spec steps 8-10).
    let target_name = get_property_key(agent, &target, &PropertyKey::from_utf8("name"), target)?;
    let target_name = match target_name.kind() {
        ValueKind::String(text) => text.as_ref().clone(),
        _ => JsString::from_utf8(""),
    };
    crate::function::set_function_name(&bound.self_value(), &target_name, Some("bound"))?;
    Ok(bound.self_value())
}

/// Function.prototype.toString (spec 20.2.3.5): the exact source text of an
/// ECMAScript function, or the native form when no source is tracked
/// (HostHasSourceTextAvailable).
fn function_to_string(agent: &mut Agent, this: &Value) -> Result<Value, JsError> {
    if !is_callable(this) {
        return Err(JsError::new(
            ErrorKind::TypeError,
            "Function.prototype.toString requires a callable this".into(),
        ));
    }
    if let ValueKind::Function(function) = this.kind()
        && let Some(data) = agent.ecma_function(&function.id())
        && let Some(source) = data.source()
    {
        return Ok(Value::String(Handle::new(source.clone())));
    }
    let name = get_property_key(agent, this, &PropertyKey::from_utf8("name"), *this)?;
    let name = match name.kind() {
        ValueKind::String(text) => text.to_string_lossy(),
        _ => String::new(),
    };
    Ok(Value::String(Handle::new(JsString::from_utf8(&format!(
        "function {name}() {{ [native code] }}"
    )))))
}

/// CreateListFromArrayLike (spec 7.3.19): `length` then indexed `Get`s.
pub(crate) fn create_list_from_array_like(
    agent: &mut Agent,
    value: &Value,
) -> Result<Vec<Value>, JsError> {
    if !matches!(value.kind(), ValueKind::Object(_) | ValueKind::Function(_)) {
        return Err(JsError::new(
            ErrorKind::TypeError,
            "CreateListFromArrayLike called on non-object".into(),
        ));
    }
    // `apply(this, arguments)` is a common ES5 forwarding shape; an arguments
    // object without mapped parameter bindings has its indices as own data
    // properties, so read them directly instead of boxing an index string and
    // walking the exotic [[Get]] hooks per element.
    if let ValueKind::Object(obj) = value.kind()
        && let Some(values) = obj.arguments_fast_list()
    {
        return Ok(values);
    }
    let length = get_property_key(agent, value, &PropertyKey::from_utf8("length"), *value)?;
    let length = to_length(to_number(&length)?);
    // The list is built before the call; a `ToLength`-sized preallocation
    // aborts the process on allocation failure, so cap it at a host-sane
    // count instead.
    if length > (1 << 20) {
        return Err(JsError::new(
            ErrorKind::RangeError,
            "too many arguments".into(),
        ));
    }
    // Fast path: a dense Array's elements are own data properties in the
    // linear property store, so per-index [[Get]] would be O(n²) (the
    // property-escape fixtures call `String.fromCodePoint.apply(null, …)`
    // on 10k-element arrays). Read the store once; any accessor or hole
    // falls back to the spec [[Get]] loop.
    if let ValueKind::Object(obj) = value.kind()
        && matches!(obj.kind, crux::object::ObjectKind::Array(_))
    {
        // Dense: the elements are the buffer slots (index = position) — a
        // direct read with no per-index [[Get]]. A hole (or a length past
        // the buffer end) falls back to the [[Get]] loop below.
        if let crux::object::ObjectKind::Array(slots) = &obj.kind
            && slots.dense.get()
        {
            let elements = slots.elements();
            let mut values = Vec::with_capacity(length as usize);
            for index in 0..length {
                match elements.get(index as usize) {
                    Some(item) if !item.is_hole() => values.push(*item),
                    _ => break,
                }
            }
            if values.len() == length as usize {
                return Ok(values);
            }
        }
        let props = obj.properties.borrow();
        if (length as usize) <= props.len() {
            let mut values: Vec<Option<Value>> = vec![None; length as usize];
            let mut dense = true;
            for (key, prop) in props.iter() {
                let Some(index) = crux::object::array_index_of(key) else {
                    continue;
                };
                if index >= length {
                    continue;
                }
                match &prop.kind {
                    crux::object::PropertyKind::Data { value: item, .. } => {
                        values[index as usize] = Some(*item);
                    }
                    crux::object::PropertyKind::Accessor { .. } => {
                        dense = false;
                        break;
                    }
                }
            }
            if dense && values.iter().all(Option::is_some) {
                return Ok(values.into_iter().map(Option::unwrap).collect());
            }
        }
    }
    // The collected elements sit in a local Vec while the next indexed `Get`
    // allocates (a TypedArray element read boxes a fresh value; `to_string`
    // boxes a key); root each as it is collected.
    let mut roots = crux::heap::RootScope::new();
    let mut list = Vec::new();
    for index in 0..length {
        let item = get_property_key(
            agent,
            value,
            &PropertyKey::from_utf8(&index.to_string()),
            *value,
        )?;
        roots.root_value(item);
        list.push(item);
    }
    Ok(list)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn value(source: &str) -> Value {
        let mut agent = Agent::new();
        agent.initialize_host_defined_realm().unwrap();
        agent
            .run_script(source)
            .unwrap_or_else(|e| panic!("{source}: {:?} {e}", e.kind))
    }

    fn errors(source: &str) {
        let mut agent = Agent::new();
        agent.initialize_host_defined_realm().unwrap();
        assert!(
            agent.run_script(source).is_err(),
            "{source} should have thrown"
        );
    }

    /// Test seam for slice A: production still emits `Step::CreateArguments`,
    /// so swap that step for `Step::DeferArguments` in the named function's
    /// compiled body before its first call. The body must be certified and
    /// contain an arguments step.
    fn defer_arguments_for(agent: &mut Agent, name: &str) {
        let id = agent
            .with_ecma_functions(|table| {
                table
                    .iter()
                    .find(|(_, data)| {
                        data.name
                            .as_ref()
                            .is_some_and(|data_name| data_name.to_string_lossy() == name)
                    })
                    .map(|(id, _)| id)
            })
            .unwrap_or_else(|| panic!("{name} is not a registered function"));
        let mut data = agent.ecma_function_mut(&id).expect("function record");
        let old = data.ir.clone().expect("compiled body");
        let mut body = (*old).clone();
        assert!(
            body.scope.is_some(),
            "{name} must be a certified body for the deferred arguments test"
        );
        let mut replaced = false;
        for step in &mut body.steps {
            if matches!(step, crate::ir::Step::CreateArguments { .. }) {
                *step = crate::ir::Step::DeferArguments;
                replaced = true;
            }
        }
        assert!(replaced, "{name} must have a CreateArguments step to defer");
        body.self_gate.set(None);
        body.certified_gate.set(None);
        body.same_stack_gate.set(None);
        body.nested_gate.set(None);
        body.construct_gate.set(None);
        body.jit_info.set(0);
        data.leaf_inline = false;
        data.construct_inline = false;
        data.ir = Some(std::rc::Rc::new(body));
    }

    fn run_with_deferred_arguments(define: &str, name: &str, call: &str) -> Value {
        let mut agent = Agent::new();
        agent.initialize_host_defined_realm().unwrap();
        agent
            .run_script(define)
            .unwrap_or_else(|e| panic!("{define}: {:?} {e}", e.kind));
        defer_arguments_for(&mut agent, name);
        agent
            .run_script(call)
            .unwrap_or_else(|e| panic!("{call}: {:?} {e}", e.kind))
    }

    #[test]
    fn deferred_arguments_materialize_mapped_and_alias_formals() {
        let source = "function f(a, b) { \
            if (a === 'never') return arguments; \
            var args = f.arguments; \
            var again = f.arguments; \
            var d0 = Object.getOwnPropertyDescriptor(args, '0'); \
            var dl = Object.getOwnPropertyDescriptor(args, 'length'); \
            var dc = Object.getOwnPropertyDescriptor(args, 'callee'); \
            var di = Object.getOwnPropertyDescriptor(args, Symbol.iterator); \
            var names = Object.getOwnPropertyNames(args).join(','); \
            var it = (di.value === Array.prototype.values) + ':' + [di.writable, di.enumerable, di.configurable].join(':'); \
            var d0s = [d0.value, d0.writable, d0.enumerable, d0.configurable].join(':'); \
            var dls = [dl.value, dl.writable, dl.enumerable, dl.configurable].join(':'); \
            var dcs = [dc.value === f, dc.writable, dc.enumerable, dc.configurable].join(':'); \
            a = 42; var aliased_get = args[0]; \
            args[1] = 99; var aliased_set = b; \
            return [args === again, names, d0s, dls, dcs, it, Object.getPrototypeOf(args) === Object.prototype, aliased_get, aliased_set].join(';'); \
        }";
        assert_eq!(
            run_with_deferred_arguments(source, "f", "f(7, 8)")
                .as_string()
                .unwrap()
                .to_string_lossy(),
            "true;0,1,length,callee;7:true:true:true;2:true:false:true;true:true:false:true;true:true:false:true;true;42;99"
        );
    }

    #[test]
    fn deferred_arguments_materialize_zero_formal_shared_shape() {
        let source = "function z() { \
            if (z === 'never') return arguments; \
            var args = z.arguments; \
            var di = Object.getOwnPropertyDescriptor(args, Symbol.iterator); \
            return [args.length, Object.getOwnPropertyNames(args).join(','), \
                di.value === Array.prototype.values, di.writable, di.enumerable, di.configurable, \
                z.arguments === args].join(';'); \
        }";
        assert_eq!(
            run_with_deferred_arguments(source, "z", "z(1, 2, 3)")
                .as_string()
                .unwrap()
                .to_string_lossy(),
            "3;0,1,2,length,callee;true;true;false;true;true"
        );
    }

    #[test]
    fn deferred_arguments_materialize_from_inner_activation_and_vanish_after_return() {
        let source = "function outer(a) { \
            if (a === 'never') return arguments; \
            var r = inner(); \
            return r + ':' + a; \
        } \
        function inner() { \
            var args = outer.arguments; \
            var same = args === outer.arguments; \
            args[0] = 55; \
            return same + ':' + args.length + ':' + args[0]; \
        }";
        assert_eq!(
            run_with_deferred_arguments(source, "outer", "outer(13)")
                .as_string()
                .unwrap()
                .to_string_lossy(),
            "true:1:55:55"
        );
        assert_eq!(
            run_with_deferred_arguments(
                "function outer(a) { if (a === 'never') return arguments; return a; }",
                "outer",
                "var r = outer(1); r + ':' + (outer.arguments === null)",
            )
            .as_string()
            .unwrap()
            .to_string_lossy(),
            "1:true"
        );
    }

    #[test]
    fn defer_arguments_record_without_writing_the_frame_slot() {
        let source = "function probe(a) { \
            if (a === 'never') { \
                var live = probe.arguments; \
                return [arguments === undefined, live.length, live[0], Object.prototype.toString.call(live)].join(','); \
            } \
            return 'ok'; \
        }";
        assert_eq!(
            run_with_deferred_arguments(source, "probe", "probe('never')")
                .as_string()
                .unwrap()
                .to_string_lossy(),
            "true,1,never,[object Arguments]"
        );
    }

    #[test]
    fn deferred_arguments_materialize_survives_gc_stress() {
        let mut agent = Agent::new();
        agent.initialize_host_defined_realm().unwrap();
        agent
            .run_script(
                "function f(a, b) { \
                   if (a === 'never') return arguments; \
                   var args = f.arguments; \
                   var d = Object.getOwnPropertyDescriptor(args, Symbol.iterator); \
                   a = 'changed'; \
                   args[1] = 'set'; \
                   return [args.length, args[0], b, d.value === Array.prototype.values, f.arguments === args].join(','); \
                 }",
            )
            .unwrap();
        defer_arguments_for(&mut agent, "f");
        agent.set_gc_stress(true);
        let result = agent
            .run_script("f('alpha', 'beta')")
            .unwrap_or_else(|e| panic!("{:?} {e}", e.kind));
        agent.set_gc_stress(false);
        assert_eq!(
            result.as_string().expect("string result").to_string_lossy(),
            "2,changed,set,true,true"
        );
    }

    #[test]
    fn deferred_arguments_materialize_unmapped_for_strict_function() {
        use crate::context::{ArgumentsState, CallArgs, ExecutionContext};
        use crux::object::ObjectKind;

        let mut agent = Agent::new();
        agent.initialize_host_defined_realm().unwrap();
        let function = agent
            .run_script("(function s(a) { 'use strict'; return a; })")
            .unwrap();
        let realm = agent.current_realm().unwrap();
        let env = realm.global_env;
        agent.roots.execution_context_stack.push(ExecutionContext {
            function: Some(function),
            realm,
            script_or_module: None,
            lexical_environment: env,
            variable_environment: env,
            private_environment: None,
            source: None,
            annex_b_hoistable: Default::default(),
            arguments_state: std::cell::RefCell::new(ArgumentsState::Deferred(
                CallArgs::from_slice(&[Value::Number(5.0), Value::Number(6.0)]),
            )),
            position: None,
        });
        let value = agent
            .activation_arguments(&function)
            .expect("the strict activation's arguments materialize");
        let again = agent
            .activation_arguments(&function)
            .expect("the cached live object is returned again");
        assert_eq!(
            value.bits(),
            again.bits(),
            "repeated reads share the object"
        );
        let ValueKind::Object(object) = value.kind() else {
            panic!("an arguments object");
        };
        let ObjectKind::Arguments(slots) = &object.kind else {
            panic!("an arguments exotic");
        };
        assert!(!slots.mapped, "a strict function's arguments are unmapped");
        let zero = crate::context::get_property_key(
            &mut agent,
            &value,
            &crux::property::PropertyKey::from_index(0),
            value,
        )
        .unwrap();
        assert_eq!(zero.as_number(), Some(5.0));
        let length = crate::context::get_property_key(
            &mut agent,
            &value,
            &crux::property::PropertyKey::from_utf8("length"),
            value,
        )
        .unwrap();
        assert_eq!(length.as_number(), Some(2.0));
        agent.roots.execution_context_stack.pop();
    }

    #[test]
    fn function_constructor_creates_callable_functions() {
        assert_eq!(
            value("Function('a', 'b', 'return a + b')(2, 3)"),
            Value::Number(5.0)
        );
        assert_eq!(
            value("new Function('return 40 + 2')()"),
            Value::Number(42.0)
        );
        assert_eq!(value("Function()()"), Value::Undefined);
        assert_eq!(
            value("Function('x', 'return x * 2')(21)"),
            Value::Number(42.0)
        );
        // Parameters and body are strings; a single argument is the body.
        assert_eq!(
            value("Function('return this')() === globalThis"),
            Value::Boolean(true)
        );
    }

    #[test]
    fn dynamic_function_bad_syntax_throws() {
        errors("new Function('a b', 'return a')");
        errors("Function('return 1 +')");
        errors("Function('{')");
    }

    #[test]
    fn apply_and_call_dispatch_this_and_arguments() {
        assert_eq!(
            value("(function (a, b) { return a + b; }).call(null, 2, 3)"),
            Value::Number(5.0)
        );
        assert_eq!(
            value("(function (a, b) { return a + b; }).apply(null, [4, 5])"),
            Value::Number(9.0)
        );
        assert_eq!(
            value("(function () { return this.x; }).call({ x: 7 })"),
            Value::Number(7.0)
        );
        // apply with undefined/null argArray forwards no arguments.
        let result = value("(function (a, b) { return a + b; }).apply(null, undefined)");
        assert!(matches!(result.kind(), ValueKind::Number(n) if n.is_nan()));
        // apply with a non-object argArray is a TypeError.
        errors("(function () {}).apply(null, 'x')");
        errors("Function.prototype.call.call(1)");
    }

    #[test]
    fn arguments_objects_adopt_the_realm_iterator_in_the_shared_shape() {
        // Mapped zero-formal fast path: indices, length, callee, and
        // @@iterator with exact descriptors and identity.
        assert_eq!(
            value(
                "(function () { \
                 var it = Symbol.iterator; \
                 var d0 = Object.getOwnPropertyDescriptor(arguments, '0'); \
                 var dl = Object.getOwnPropertyDescriptor(arguments, 'length'); \
                 var dc = Object.getOwnPropertyDescriptor(arguments, 'callee'); \
                 var di = Object.getOwnPropertyDescriptor(arguments, it); \
                 var syms = Object.getOwnPropertySymbols(arguments); \
                 return [ \
                   Object.getOwnPropertyNames(arguments).join(','), \
                   d0.value + ':' + [d0.writable, d0.enumerable, d0.configurable].join(','), \
                   dl.value + ':' + [dl.writable, dl.enumerable, dl.configurable].join(','), \
                   (dc.value === arguments.callee) + ':' + [dc.writable, dc.enumerable, dc.configurable].join(','), \
                   (di.value === Array.prototype.values) + ':' + [di.writable, di.enumerable, di.configurable].join(','), \
                   arguments[it] === Array.prototype.values, \
                   syms.length === 1 && syms[0] === it, \
                   Array.from(arguments).join('|') \
                 ].join(';'); \
                 })(7, 8)"
            )
            .as_string()
            .unwrap()
            .to_string_lossy(),
            "0,1,length,callee;7:true,true,true;2:true,false,true;true:true,false,true;true:true,false,true;true;true;7|8"
        );
        // An over-inline-fields mapped arguments count falls back and the
        // runtime still joins @@iterator.
        assert_eq!(
            value(
                "(function () { \
                 var it = Symbol.iterator; \
                 var di = Object.getOwnPropertyDescriptor(arguments, it); \
                 return [ \
                   arguments.length, \
                   Object.getOwnPropertyNames(arguments).join(','), \
                   di.value === Array.prototype.values, \
                   [di.writable, di.enumerable, di.configurable].join(','), \
                   Array.from(arguments).join(',') \
                 ].join(';'); \
                 })(1, 2, 3, 4, 5, 6, 7, 8)"
            )
            .as_string()
            .unwrap()
            .to_string_lossy(),
            "8;0,1,2,3,4,5,6,7,length,callee;true;true,false,true;1,2,3,4,5,6,7,8"
        );
        // The zero-formal wrapper's apply fast read still forwards all args.
        assert_eq!(
            value(
                "(function () { return (function (a, b) { return a * 10 + b; }).apply(null, arguments); })(4, 5)"
            )
            .as_number(),
            Some(45.0)
        );
    }

    #[test]
    fn apply_forwards_arguments_objects() {
        assert_eq!(
            value(
                "var f = function () { return (function (a, b) { return a * 10 + b; }).apply(null, arguments); }; f(4, 5)"
            )
            .as_number(),
            Some(45.0)
        );
        // A sloppy mapped arguments object (formals present): the mapping
        // still aliases the parameters while apply forwards the values.
        assert_eq!(
            value(
                "var g = function (a, b) { var r = (function (x, y) { return x * 10 + y; }).apply(null, arguments); a = 7; return r + arguments[0] * 100; }; g(6, 7)"
            )
            .as_number(),
            Some(767.0)
        );
        assert_eq!(
            value(
                "var h = function () { 'use strict'; return (function (a, b) { return a + b; }).apply(null, arguments); }; h(8, 9)"
            )
            .as_number(),
            Some(17.0)
        );
        assert_eq!(
            value(
                "var k = function () { arguments[1] = 9; return (function (a, b) { return a * 10 + b; }).apply(null, arguments); }; k(4, 5)"
            )
            .as_number(),
            Some(49.0)
        );
    }

    #[test]
    fn own_arguments_forwarding_matches_apply_semantics() {
        // Values, this, return value, zero/one/many arguments, and a
        // statement-position wrapper (the raytrace shape).
        let text = |source: &str| {
            value(source)
                .as_string()
                .expect("string result")
                .to_string_lossy()
        };
        assert_eq!(
            text(
                "var init = function (a, b, c) { \
                   return [this === obj, arguments.length, a, b, c].join(','); \
                 }; \
                 var obj = { initialize: init }; \
                 function wrapper() { return this.initialize.apply(this, arguments); } \
                 [wrapper.call(obj), \
                  wrapper.call(obj, 7), \
                  wrapper.call(obj, 1, 2, 3, 4, 5)].join('|')"
            ),
            "true,0,,,|true,1,7,,|true,5,1,2,3"
        );
        assert_eq!(
            text(
                "var got = ''; \
                 var o = { initialize: function (a, b) { got = (this === o) + ':' + a + ':' + b; } }; \
                 function stmt() { this.initialize.apply(this, arguments); } \
                 stmt.call(o, 4, 5); got"
            ),
            "true:4:5"
        );
        // Recursion of the wrapper still forwards its own arguments.
        assert_eq!(
            text(
                "var init = function (n, acc) { return n + ':' + acc; }; \
                 var obj = { initialize: init }; \
                 function rec(n, acc) { \
                   if (n <= 0) return this.initialize.apply(this, arguments); \
                   return rec.call(this, n - 1, acc + n); \
                 } \
                 rec.call(obj, 3, 0)"
            ),
            "0:6"
        );
        // The wrapper works through `new` (the construct path fills
        // `vm.call_args` too).
        assert_eq!(
            value(
                "function W() { this.initialize.apply(this, arguments); } \
                 W.prototype.initialize = function (a) { this.a = a; }; \
                 var w = new W(5); w.a"
            ),
            Value::Number(5.0)
        );
    }

    #[test]
    fn own_arguments_shadowed_apply_materializes_mapped_object() {
        let text = value(
            "var target = function () { return 'intrinsic'; }; \
             target.apply = function (thisArg, args) { \
               var d0 = Object.getOwnPropertyDescriptor(args, '0'); \
               var di = Object.getOwnPropertyDescriptor(args, Symbol.iterator); \
               var info = [ \
                 this === target, \
                 Object.prototype.toString.call(args) === '[object Arguments]', \
                 args.callee === wrapper, \
                 args.length, \
                 args[0], \
                 args[1], \
                 [d0.writable, d0.enumerable, d0.configurable].join(','), \
                 di.value === Array.prototype.values \
               ].join(':'); \
               args[0] = 9; \
               return info; \
             }; \
             var obj = { initialize: target }; \
             function wrapper(a, b) { \
               var r = this.initialize.apply(this, arguments); \
               return r + '|' + a; \
             } \
             wrapper.call(obj, 1, 2)",
        )
        .as_string()
        .expect("string")
        .to_string_lossy();
        assert_eq!(text, "true:true:true:2:1:2:true,true,true:true|9");
    }

    #[test]
    fn own_arguments_shadowed_prototype_apply_and_non_callable() {
        let text = value(
            "var original = Function.prototype.apply; \
             var target = function () {}; \
             var seen = ''; \
             Function.prototype.apply = function (thisArg, args) { \
               seen = [this === target, args.length, args[0], args[1]].join(':'); \
               return 'shadow'; \
             }; \
             var obj = { initialize: target }; \
             function wrapper(a, b) { return this.initialize.apply(this, arguments); } \
             var result = wrapper.call(obj, 3, 4); \
             Function.prototype.apply = original; \
             result + '|' + seen",
        )
        .as_string()
        .expect("string")
        .to_string_lossy();
        assert_eq!(text, "shadow|true:2:3:4");
        // Non-callable receiver with the intrinsic apply: the same TypeError
        // as `X.apply(...)` today.
        let mut agent = Agent::new();
        agent.initialize_host_defined_realm().unwrap();
        let result = agent.run_script(
            "var fake = Object.create(Function.prototype); \
             var obj = { initialize: fake }; \
             function wrapper() { return this.initialize.apply(null, arguments); } \
             wrapper.call(obj, 1)",
        );
        assert!(
            matches!(
                result,
                Err(error) if error.kind == ErrorKind::TypeError
                    && error.message == "Apply must be called on a function"
            ),
            "non-callable apply receiver must throw the intrinsic Apply TypeError"
        );
    }

    #[test]
    fn own_arguments_legacy_accessor_sees_the_live_mapped_object() {
        let text = value(
            "var target = function (a, b) { this.got = [a, b]; return probe(); }; \
             var obj = { initialize: target }; \
             var probe = function () { \
               var a1 = wrapper.arguments; \
               var a2 = wrapper.arguments; \
               var d0 = Object.getOwnPropertyDescriptor(a1, '0'); \
               var di = Object.getOwnPropertyDescriptor(a1, Symbol.iterator); \
               var info = [ \
                 a1 === a2, \
                 a1.length, \
                 a1[0], \
                 a1[1], \
                 [d0.writable, d0.enumerable, d0.configurable].join(','), \
                 di.value === Array.prototype.values \
               ].join(':'); \
               a1[0] = 42; \
               return info; \
             }; \
             function wrapper(a, b) { \
               var r = this.initialize.apply(this, arguments); \
               return r + '|' + a + '|' + this.got.join(','); \
             } \
             wrapper.call(obj, 7, 8)",
        )
        .as_string()
        .expect("string")
        .to_string_lossy();
        assert_eq!(text, "true:2:7:8:true,true,true:true|42|7,8");
    }

    #[test]
    fn own_arguments_disqualifications_keep_the_real_mapped_object() {
        let text = |source: &str| {
            value(source)
                .as_string()
                .expect("string result")
                .to_string_lossy()
        };
        assert_eq!(
            value("function w(a){ return arguments.length; } w(1, 2)"),
            Value::Number(2.0)
        );
        assert_eq!(
            value("function w(a){ return arguments[0] + a; } w(3)"),
            Value::Number(6.0)
        );
        assert_eq!(
            value("function w(){ return arguments.callee === w; } w()"),
            Value::Boolean(true)
        );
        assert_eq!(
            text("function w(){ return typeof arguments; } w()"),
            "object"
        );
        assert_eq!(
            value("function w(){ arguments = 1; return arguments; } w()"),
            Value::Number(1.0)
        );
        assert_eq!(
            value("function w(){ return eval('arguments[0]'); } w(8)"),
            Value::Number(8.0)
        );
        assert_eq!(
            value("function w(){ return w.arguments[0]; } w(9)"),
            Value::Number(9.0)
        );
        assert_eq!(
            value("function w(){ var g = () => arguments[0]; return g(); } w(6)"),
            Value::Number(6.0)
        );
        assert_eq!(
            value("function w(){ var arguments = 42; return arguments; } w()"),
            Value::Number(42.0)
        );
        // A mapped formal assignment must remain visible to the callee.
        assert_eq!(
            value(
                "function w(a){ a = 5; return ((function(x){ return x; }).apply(null, arguments)); } w(1)"
            ),
            Value::Number(5.0)
        );
        // A disqualifying member read still gives a shadowed apply the real
        // mapped object (and sees the mapped value).
        assert_eq!(
            text(
                "var target = function () {}; \
                 var seen = ''; \
                 target.apply = function (t, args) { seen = [args.length, args[0]].join(':'); return seen; }; \
                 var obj = { initialize: target }; \
                 function w(a) { var n = arguments.length; return this.initialize.apply(this, arguments); } \
                 w.call(obj, 5) + '|' + seen"
            ),
            "1:5|1:5"
        );
    }

    #[test]
    fn own_arguments_forwarding_survives_gc_stress() {
        let mut agent = Agent::new();
        agent.initialize_host_defined_realm().unwrap();
        agent
            .run_script(
                "var target = function (a, b) { return this.tag + ':' + a + ':' + b; }; \
                 var obj = { initialize: target, tag: 'T' }; \
                 function wrapper(a, b) { return this.initialize.apply(this, arguments); } \
                 var shadowTarget = function () {}; \
                 shadowTarget.apply = function (t, args) { args[0] = 's'; return args.length + ':' + args[0]; }; \
                 var obj2 = { initialize: shadowTarget }; \
                 function shadow(a, b) { \
                   var r = this.initialize.apply(this, arguments); \
                   return r + ':' + a; \
                 }",
            )
            .unwrap();
        agent.set_gc_stress(true);
        let result = agent
            .run_script(
                "var out = []; \
                 for (var i = 0; i < 10; i++) { \
                   out.push(wrapper.call(obj, 'a' + i, 'b' + i)); \
                   out.push(shadow.call(obj2, 'a' + i, 'b' + i)); \
                 } \
                 out.join('|')",
            )
            .unwrap_or_else(|e| panic!("{:?} {e}", e.kind));
        agent.set_gc_stress(false);
        let text = result.as_string().expect("string result").to_string_lossy();
        assert_eq!(
            text,
            "T:a0:b0|2:s:s|T:a1:b1|2:s:s|T:a2:b2|2:s:s|T:a3:b3|2:s:s|T:a4:b4|2:s:s|T:a5:b5|2:s:s|T:a6:b6|2:s:s|T:a7:b7|2:s:s|T:a8:b8|2:s:s|T:a9:b9|2:s:s"
        );
    }

    #[test]
    fn deleting_mapped_arguments_properties_before_any_set() {
        let text = |source: &str| value(source).as_string().map(|text| text.to_string_lossy());
        assert_eq!(
            text(
                "(function f(a){ delete arguments[0]; return [String(arguments[0]), '0' in arguments].join(','); })(1)"
            ),
            Some("undefined,false".to_string())
        );
        assert_eq!(
            text("(function f(){ delete arguments.length; return String(arguments.length); })()"),
            Some("undefined".to_string())
        );
        assert_eq!(
            text("(function f(a){ delete arguments[0]; a = 5; return String(arguments[0]); })(1)"),
            Some("undefined".to_string())
        );
    }

    #[test]
    fn apply_call_leaf_fast_path_preserves_semantics() {
        // A certified-leaf callee takes the leaf fast path (apply/call
        // route through `do_call_fast` on a pooled Vm): the leaf body's
        // frame binds the argument list exactly like the general call
        // (a spread argArray still routes through the vector form, whose
        // beyond-`FAST_CALL_MAX_ARGS` count falls back to a Vec).
        assert_eq!(
            value(
                "(function (a, b, c, d, e, g, h, k, l) { return a + b + c + d + e + g + h + k + l; }).apply(null, [1, 2, 3, 4, 5, 6, 7, 8, 9])"
            ),
            Value::Number(45.0)
        );
        assert_eq!(
            value(
                "(function (a, b, c, d, e, g, h, k, l) { return a + b + c + d + e + g + h + k + l; }).call(null, 1, 2, 3, 4, 5, 6, 7, 8, 9)"
            ),
            Value::Number(45.0)
        );
        // Missing arguments stay `undefined` (spec 10.2.11), matching the
        // general call.
        assert_eq!(
            value("(function (a, b) { return a + (b === undefined ? 100 : b); }).apply(null, [1])"),
            Value::Number(101.0)
        );
        // A capturing leaf reads its closure environment through the
        // fast-path body context.
        assert_eq!(
            value(
                "(function () { var x = 5; return (function (a) { return a + x; }).apply(null, [7]); })()"
            ),
            Value::Number(12.0)
        );
        // `this` binds through OrdinaryCallBindThis on the leaf path.
        assert_eq!(
            value("(function () { return this.x; }).call({ x: 7 })"),
            Value::Number(7.0)
        );
        assert_eq!(
            value("(function () { 'use strict'; return this; }).apply(3) === 3"),
            Value::Boolean(true)
        );
        // A throwing leaf propagates the error.
        errors("(function () { throw new RangeError('boom'); }).apply(null, [])");
        errors("(function (a) { return a.missing.deep; }).apply(null, [null])");
        // The vector-form call (`f(...)`) takes the same leaf-inline path
        // on the interpreter.
        assert_eq!(
            value(
                "(function (a, b, c, d, e, g, h, k, l) { return a + l; })(1, 2, 3, 4, 5, 6, 7, 8, 9)"
            ),
            Value::Number(10.0)
        );
        assert_eq!(
            value(
                "var f = function (a, b, c, d, e, g, h, k, l) { return a * l; }; f(...[1, 2, 3, 4, 5, 6, 7, 8, 9])"
            ),
            Value::Number(9.0)
        );
    }

    #[test]
    fn bind_fixes_this_and_prefixes_arguments() {
        assert_eq!(
            value("(function (a, b) { return a + b; }).bind(null, 2)(3)"),
            Value::Number(5.0)
        );
        assert_eq!(
            value("(function () { return this.x; }).bind({ x: 9 })()"),
            Value::Number(9.0)
        );
        // Bound length and name follow the target (spec steps 4-10).
        assert_eq!(
            value("(function (a, b, c) {}).bind(null).length"),
            Value::Number(3.0)
        );
        assert_eq!(
            value("(function (a, b, c) {}).bind(null, 1, 2).length"),
            Value::Number(1.0)
        );
        let bound_name = value("(function myFn() {}).bind(null).name");
        assert!(
            matches!(bound_name.kind(), ValueKind::String(s) if s.to_string_lossy() == "bound myFn")
        );
        errors("Function.prototype.bind.call(1)");
    }

    #[test]
    fn functions_inherit_from_function_prototype() {
        assert_eq!(
            value("(function () {}) instanceof Function"),
            Value::Boolean(true)
        );
        assert_eq!(value("Function instanceof Function"), Value::Boolean(true));
        assert_eq!(
            value("Function.prototype instanceof Function"),
            Value::Boolean(false)
        );
        assert_eq!(
            value("(function () {}).apply instanceof Function"),
            Value::Boolean(true)
        );
        assert_eq!(
            value("new Function('return 1') instanceof Function"),
            Value::Boolean(true)
        );
        assert_eq!(value("({}) instanceof Function"), Value::Boolean(false));
    }

    #[test]
    fn custom_has_instance_overrides_instanceof() {
        // The global `Symbol` constructor is Phase 8; install the well-known
        // @@hasInstance property from Rust to exercise the dispatch.
        let mut agent = Agent::new();
        agent.initialize_host_defined_realm().unwrap();
        agent.run_script("function C() {}").unwrap();
        let ctor = match agent.run_script("C").unwrap().kind() {
            ValueKind::Function(f) => f,
            other => panic!("C should be a function, got {other:?}"),
        };
        let key = PropertyKey::Symbol(crux::symbol::well_known("hasInstance"));
        let override_with = |result: bool| {
            let method = Function::create_builtin(
                Some(JsString::from_utf8("[Symbol.hasInstance]")),
                1,
                Box::new(move |_, _, _| Ok(Value::Boolean(result))),
                None,
                None,
            )
            .unwrap();
            ctor.define_property_key(&key, &PropertyDescriptor::data(Value::Function(method)))
                .unwrap();
        };
        override_with(true);
        assert_eq!(
            agent.run_script("({}) instanceof C").unwrap(),
            Value::Boolean(true)
        );
        override_with(false);
        assert_eq!(
            agent.run_script("({}) instanceof C").unwrap(),
            Value::Boolean(false)
        );
        // The inherited default still walks the prototype chain.
        assert_eq!(
            value("function C() {} let c = new C(); c instanceof C"),
            Value::Boolean(true)
        );
    }

    #[test]
    fn function_prototype_is_callable_without_construct() {
        assert_eq!(value("Function.prototype()"), Value::Undefined);
        assert_eq!(value("Function.prototype.length"), Value::Number(0.0));
        let name = value("Function.prototype.name");
        assert!(matches!(name.kind(), ValueKind::String(s) if s.to_string_lossy() == ""));
        // Not a constructor.
        errors("new Function.prototype()");
    }

    #[test]
    fn function_to_string_renders_source_or_native() {
        // User functions render their exact source text (spec 20.2.3.5).
        let text = value("(function named() { return 1; }).toString()");
        assert!(
            matches!(text.kind(), ValueKind::String(s) if s.to_string_lossy() == "function named() { return 1; }")
        );
        // Function expressions with whitespace round-trip exactly.
        let text = value("var f = function (a, b) {\n  return a + b;\n}; f.toString()");
        assert!(
            matches!(text.kind(), ValueKind::String(s) if s.to_string_lossy() == "function (a, b) {\n  return a + b;\n}")
        );
        // Arrow functions render their source too: the ArrowFunction
        // production's text is `[[SourceText]]` (spec 15.3.3), the same slot a
        // function expression's is, so the native form was a gap rather than a
        // limit — this test used to pin that gap.
        let text = value("var g = (x) => x; g.toString()");
        assert!(matches!(text.kind(), ValueKind::String(s) if s.to_string_lossy() == "(x) => x"));
        // A getter and a setter render their definition's text on the same rule:
        // spec 15.4.3 gives the accessor the MethodDefinition's source, so the
        // native form was a gap rather than a limit — this test used to pin it,
        // and the snapshot format's own refusal test carried the accessor as the
        // last source-less function kind until the instantiation captured one.
        let text =
            value("Object.getOwnPropertyDescriptor({ get b() { return 2; } }, 'b').get.toString()");
        assert!(
            matches!(text.kind(), ValueKind::String(s) if s.to_string_lossy() == "get b() { return 2; }")
        );
        let text = value(
            "Object.getOwnPropertyDescriptor({ set b(v) { this.v = v; } }, 'b').set.toString()",
        );
        assert!(
            matches!(text.kind(), ValueKind::String(s) if s.to_string_lossy() == "set b(v) { this.v = v; }")
        );
        // A class's accessor carries its own definition's text as well.
        let text = value(
            "Object.getOwnPropertyDescriptor(class { get c() { return 3; } }.prototype, 'c').get.toString()",
        );
        assert!(
            matches!(text.kind(), ValueKind::String(s) if s.to_string_lossy() == "get c() { return 3; }")
        );
        // A `Function`-built body has no compiled IR, so it runs on the walker,
        // where the accessor's source comes from its AST span instead of the
        // compiled step. Same text either way.
        let text = value(
            "new Function(\"return Object.getOwnPropertyDescriptor({ get d() { return 4; } }, 'd').get.toString();\")()",
        );
        assert!(
            matches!(text.kind(), ValueKind::String(s) if s.to_string_lossy() == "get d() { return 4; }")
        );
        // %Function.prototype% has an empty name.
        let text = value("Function.prototype.toString()");
        assert!(
            matches!(text.kind(), ValueKind::String(s) if s.to_string_lossy() == "function () { [native code] }")
        );
        errors("Function.prototype.toString.call({})");
    }

    #[test]
    fn function_constructor_properties() {
        assert_eq!(value("Function.length"), Value::Number(1.0));
        assert_eq!(
            value("Function.name"),
            Value::String(Handle::new(JsString::from_utf8("Function")))
        );
        assert_eq!(
            value("Function.prototype.constructor === Function"),
            Value::Boolean(true)
        );
        assert_eq!(
            value("typeof Function.prototype"),
            Value::String(Handle::new(JsString::from_utf8("function")))
        );
    }

    #[test]
    fn dynamic_functions_capture_global_scope() {
        assert_eq!(
            value("var g = 10; Function('return g')()"),
            Value::Number(10.0)
        );
        assert_eq!(
            value("let g = 20; Function('return typeof g')()"),
            Value::String(Handle::new(JsString::from_utf8("number")))
        );
    }

    #[test]
    fn restricted_caller_arguments_properties() {
        // A sloppy ordinary function's own `caller`/`arguments` are the
        // web-legacy accessors, not fixed data properties: `arguments` is the
        // live arguments object of the running activation and null once it
        // returns, `caller` is null.
        assert_eq!(
            value(
                "(function () { var d = Object.getOwnPropertyDescriptor(arguments.callee, 'arguments'); return typeof d.get === 'function' && typeof d.set === 'function' && d.enumerable === false && d.configurable === false && arguments.callee.arguments === arguments && arguments.callee.caller === null; })()"
            ),
            Value::Boolean(true)
        );
        assert_eq!(
            value(
                "(function () { function f() {} return f.arguments === null && f.caller === null; })()"
            ),
            Value::Boolean(true)
        );
        // The caller is the calling sloppy ordinary function ...
        assert_eq!(
            value(
                "(function () { function inner() { var o = Object.keys({}); return inner.caller === outer; } function outer() { var o = Object.keys({}); var r = inner(); return r; } return outer(); })()"
            ),
            Value::Boolean(true)
        );
        // ... and is censored to null from a strict or native caller.
        assert_eq!(
            value(
                "(function () { function inner() { var o = Object.keys({}); return inner.caller === null; } function outer() { 'use strict'; var o = Object.keys({}); var r = inner(); return r; } return outer(); })()"
            ),
            Value::Boolean(true)
        );
        assert_eq!(
            value("[0].map(function () { return arguments.callee.caller === null; })[0]"),
            Value::Boolean(true)
        );
        // %Function.prototype% carries own caller/arguments accessors whose
        // get and set are the same function, non-enumerable, configurable.
        assert_eq!(
            value(
                "(function () { var d = Object.getOwnPropertyDescriptor(Function.prototype, 'caller'); var a = Object.getOwnPropertyDescriptor(Function.prototype, 'arguments'); return typeof d.get === 'function' && d.get === d.set && d.get === a.get && d.enumerable === false && d.configurable === true; })()"
            ),
            Value::Boolean(true)
        );
        // Strict functions have no own properties; reads and writes throw.
        assert_eq!(
            value(
                "(function () { 'use strict'; function f() {} return f.hasOwnProperty('caller') === false && f.hasOwnProperty('arguments') === false; })()"
            ),
            Value::Boolean(true)
        );
        errors("(function () { 'use strict'; function f() {} f.caller; })()");
        errors("(function () { 'use strict'; function f() {} f.caller = {}; })()");
        errors("(function () { 'use strict'; function f() {} f.arguments; })()");
        // Bound functions have no own properties; reads and writes throw.
        errors("(function () { var b = (function () {}).bind(null); return b.caller; })()");
        errors("(function () { var b = (function () {}).bind(null); b.arguments = 1; })()");
    }

    #[test]
    fn apply_call_box_non_nullish_this_arg() {
        // spec 20.2.3.2/20.2.3.4: a non-nullish thisArg is ToObject'd, so
        // the callee sees a Number wrapper with the property set.
        assert_eq!(
            value("Function('this.touched = true; return this;').apply(1) instanceof Number"),
            Value::Boolean(true)
        );
        assert_eq!(
            value("Function('this.touched = true; return this;').call('s').touched"),
            Value::Boolean(true)
        );
    }

    #[test]
    fn apply_call_compiled_step_preserves_shadowing_and_order() {
        // The compiler recognizes `f.apply(x, arr)` / `f.call(x, ...)`
        // member calls (.notes/archive/perf/perf.md "remaining apply floor") and emits the
        // `CallApply` step: the member read still resolves a shadowed
        // `apply`/`call`, and the intrinsic's is-callable check still runs
        // before any argument-list user code.
        assert_eq!(
            value(
                "var f = function (a, b, c) { return this.x + a + b + c; }; \
                 var o = { x: 10 }; var arr = [1, 2, 3]; \
                 f.apply(o, arr) + f.call(o, 1, 2, 3)"
            ),
            Value::Number(32.0)
        );
        // A shadowed `apply` on the receiver wins (the resolved function is
        // called with the original argument list).
        assert_eq!(
            value(
                "var g = function () { return 'real'; }; \
                 var h = g; \
                 Object.defineProperty(h, 'apply', { value: function () { return 'shadow'; } }); \
                 g.apply(null, [])"
            ),
            Value::String(Handle::new(JsString::from_utf8("shadow")))
        );
        // The is-callable check runs before the argArray is read: a
        // non-callable receiver throws with the getter unrun.
        let mut agent = Agent::new();
        agent.initialize_host_defined_realm().unwrap();
        assert!(
            agent
                .run_script(
                    "var ran = false; \
                 try { (5).apply(null, { get 0() { ran = true; return 1; } }); } \
                 catch (e) { if (!(e instanceof TypeError) || ran) throw e; }"
                )
                .is_ok()
        );
        // An array-like (not an Array) still forwards its elements, and a
        // getter element runs at call time.
        assert_eq!(
            value(
                "var f = function (a, b) { return a + b; }; \
                 f.apply(null, { length: 2, 0: 7, 1: 8 })"
            ),
            Value::Number(15.0)
        );
        assert_eq!(
            value(
                "var f = function (a) { return a; }; \
                 var seen = 0; \
                 var r = f.apply(null, { length: 1, get 0() { seen = 1; return 9; } }); \
                 r + seen"
            ),
            Value::Number(10.0)
        );
        // `f.apply()` / `f.call()` (no arguments) forward nothing.
        assert_eq!(
            value("var f = function () { return arguments.length; }; f.apply() + f.call()"),
            Value::Number(0.0)
        );
    }

    #[test]
    fn apply_dense_array_fast_path_preserves_spec_semantics() {
        // The `CallApply` handler's dense fast path pushes a dense Array's
        // elements straight onto the stack (no per-call Vec, no
        // length/`[[Get]]` round trip). It must fire ONLY on a dense Array
        // with every element present — a hole, a length past the buffer, a
        // non-Array, or a getter falls back to the general paths, which are
        // unchanged.
        assert_eq!(
            value(
                "var f = function (a, b, c) { return a * 100 + b * 10 + c; }; \
                 f.apply(null, [1, 2, 3])"
            ),
            Value::Number(123.0)
        );
        // A 9-arg leaf (the bench shape).
        assert_eq!(
            value(
                "var f = function (a, b, c, d, e, g, h, k, m) { return a + 1; }; \
                 f.apply(null, [1, 2, 3, 4, 5, 6, 7, 8, 9])"
            ),
            Value::Number(2.0)
        );
        // A hole in the array becomes an undefined argument (join renders
        // it empty), and a length past the buffer end stays undefined.
        assert_eq!(
            value(
                "var f = function (a, b, c) { return [a, b, c].join('|'); }; \
                 f.apply(null, [1, , 3])"
            ),
            Value::String(Handle::new(JsString::from_utf8("1||3")))
        );
        assert_eq!(
            value(
                "var f = function (a, b, c) { return [a, b, c].join('|'); }; \
                 f.apply(null, new Array(3))"
            ),
            Value::String(Handle::new(JsString::from_utf8("||")))
        );
        // A re-entrant callee mutating the argument array must not trip the
        // buffer borrow (the fast path copies the elements out before the
        // call).
        assert_eq!(
            value(
                "var a = [1, 2, 3]; var f = function () { a.push(99); return a.length; }; \
                 f.apply(null, a)"
            ),
            Value::Number(4.0)
        );
        // A 10k-element array (the buildString harness shape) forwards every
        // element.
        assert_eq!(
            value(
                "var big = []; for (var i = 0; i < 10000; i++) { big[i] = i; } \
                 var sum = function () { var s = 0; for (var i = 0; i < arguments.length; i++) { s += arguments[i]; } return s; }; \
                 sum.apply(null, big)"
            ),
            Value::Number(49995000.0)
        );
        // Non-Array array-likes and getters still route through the general
        // path unchanged.
        assert_eq!(
            value(
                "var f = function (a, b, c) { return a + b + c; }; \
                 f.apply(null, { length: 3, 0: 7, 1: 8, 2: 9 })"
            ),
            Value::Number(24.0)
        );
        assert_eq!(
            value(
                "var f = function (a) { return a; }; \
                 var seen = 0; \
                 var r = f.apply(null, { length: 1, get 0() { seen = 1; return 9; } }); \
                 r + seen"
            ),
            Value::Number(10.0)
        );
    }

    #[test]
    fn wide_fast_form_calls_stay_spec_exact() {
        // `FAST_CALL_MAX_ARGS` covers plain calls up to 64 arguments
        // (gap-close M2): the fast `[this, callee, a1..aN]` layout passes
        // every argument, a 65+-arg call or a spread stays on the vector
        // form.
        assert_eq!(
            value(
                "var f = function (a, b, c, d, e, g, h, k, l) { return a + b + c + d + e + g + h + k + l; }; \
                 f(1, 2, 3, 4, 5, 6, 7, 8, 9)"
            ),
            Value::Number(45.0)
        );
        assert_eq!(
            value(
                "var f = function (a, b, c, d, e, g, h, k, l, m, n, o, p, q, r, t) { \
                   return a + b + c + d + e + g + h + k + l + m + n + o + p + q + r + t; }; \
                 f(1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16)"
            ),
            Value::Number(136.0)
        );
        // The fast form at width (33 args — inside the cap since M2).
        assert_eq!(
            value(
                "var f = function (a, b, c, d, e, g, h, k, l, m, n, o, p, q, r, t, u, v, w, x, y, z, A, B, C, D, E, F, G, H, I, J, K) { \
                   return a + b + c + d + e + g + h + k + l + m + n + o + p + q + r + t + u + v + w + x + y + z + A + B + C + D + E + F + G + H + I + J + K; }; \
                 f(1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22, 23, 24, 25, 26, 27, 28, 29, 30, 31, 32, 33)"
            ),
            Value::Number(561.0)
        );
        // The vector form above the cap (65 plain args).
        assert_eq!(
            value(
                "var f = function (a, b, c, d, e, f, g, h, i, j, k, l, m, n, o, p, q, r, s, t, u, v, w, x, y, z, A, B, C, D, E, F, G, H, I, J, K, L, M, N, O, P, Q, R, S, T, U, V, W, X, Y, Z, a0, a1, a2, a3, a4, a5, a6, a7, a8, a9, a10, a11, a12) { return a + b + c + d + e + f + g + h + i + j + k + l + m + n + o + p + q + r + s + t + u + v + w + x + y + z + A + B + C + D + E + F + G + H + I + J + K + L + M + N + O + P + Q + R + S + T + U + V + W + X + Y + Z + a0 + a1 + a2 + a3 + a4 + a5 + a6 + a7 + a8 + a9 + a10 + a11 + a12; }; f(1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22, 23, 24, 25, 26, 27, 28, 29, 30, 31, 32, 33, 34, 35, 36, 37, 38, 39, 40, 41, 42, 43, 44, 45, 46, 47, 48, 49, 50, 51, 52, 53, 54, 55, 56, 57, 58, 59, 60, 61, 62, 63, 64, 65)"
            ),
            Value::Number(2145.0)
        );
        // Missing args stay undefined and the arguments object sees every
        // fast-form argument.
        assert_eq!(
            value("var f = function (a, b, c) { return [a, b, c].join('|'); }; f(1)"),
            Value::String(Handle::new(JsString::from_utf8("1||")))
        );
        assert_eq!(
            value(
                "var f = function () { return arguments.length; }; \
                 f(1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16)"
            ),
            Value::Number(16.0)
        );
    }

    #[test]
    fn chain_member_cache_stays_spec_exact_under_invalidation() {
        // The prototype-chain read cache serves `f.apply`/`arr.push`-style
        // method reads (the property lives on a prototype, so the
        // own-property member cells never serve them) by re-validating the
        // walked links' (id, generation). Every mutation that could change
        // the resolved value must invalidate: an own property appearing on
        // the receiver, a link's own mutation, a proto replacement, and an
        // accessor anywhere in the resolution must never be cached.
        assert_eq!(
            value(
                "var o = {}; var r = o.toString; \
                 Object.defineProperty(o, 'toString', { value: function () { return 'own'; } }); \
                 o.toString()"
            ),
            Value::String(Handle::new(JsString::from_utf8("own")))
        );
        assert_eq!(
            value(
                "var o = {}; var before = o.toString; \
                 Object.defineProperty(Object.prototype, 'toString', { value: function () { return 'patched'; } }); \
                 var r = o.toString(); \
                 Object.defineProperty(Object.prototype, 'toString', { value: before, configurable: true }); \
                 r + '|' + (o.toString === before)"
            ),
            Value::String(Handle::new(JsString::from_utf8("patched|true")))
        );
        // An own accessor on the receiver runs per read (never cached).
        assert_eq!(
            value(
                "var count = 0; var o = {}; \
                 Object.defineProperty(o, 'hasOwnProperty', { get: function () { count++; return Object.prototype.hasOwnProperty; } }); \
                 o.hasOwnProperty; o.hasOwnProperty; count"
            ),
            Value::Number(2.0)
        );
        // A getter on a prototype link runs per read (never cached).
        assert_eq!(
            value(
                "var count = 0; var p = {}; \
                 Object.defineProperty(p, 'greet', { get: function () { count++; return 'hi'; } }); \
                 var o = Object.create(p); o.greet; o.greet; count"
            ),
            Value::Number(2.0)
        );
        // A two-link chain read, then a proto replacement on the receiver.
        assert_eq!(
            value(
                "var p1 = {}; var p2 = { deep: function () { return 'deep'; } }; \
                 Object.setPrototypeOf(p1, p2); var o = Object.create(p1); \
                 var a = o.deep(); \
                 Object.setPrototypeOf(o, null); var b = o.deep; \
                 Object.setPrototypeOf(o, Object.prototype); \
                 a + '|' + (b === undefined)"
            ),
            Value::String(Handle::new(JsString::from_utf8("deep|true")))
        );
        // Mutating Function.prototype.apply invalidates the apply-path cache.
        assert_eq!(
            value(
                "var f = function (a, b) { return a + b; }; var arr = [1, 2]; \
                 var real = Function.prototype.apply; \
                 Object.defineProperty(Function.prototype, 'apply', { value: function () { return 'patched'; } }); \
                 var r = f.apply(null, arr); \
                 Object.defineProperty(Function.prototype, 'apply', { value: real, configurable: true }); \
                 r + '|' + f.apply(null, arr)"
            ),
            Value::String(Handle::new(JsString::from_utf8("patched|3")))
        );
    }

    #[test]
    fn certified_body_global_read_fast_path_stays_spec_exact() {
        // The `LoadIdent` fast path (Cut 36 mirror): a certified body whose
        // env chain is exactly the global env serves a warmed global-value
        // cell instead of walking the env chain per read. The warm gate must
        // stay spec-exact — accessor globals re-run their getter, top-level
        // lexical declarations are never cached, enclosing locals shadow,
        // and the global object's generation re-validates mutations.
        assert_eq!(
            value("var g = 1; var f = function () { return g; }; f()"),
            Value::Number(1.0)
        );
        // A getter on the global runs on every read (never cached).
        assert_eq!(
            value(
                "var n = 0; \
                 Object.defineProperty(globalThis, 'gx', { get() { return ++n; }, configurable: true }); \
                 var f = function () { var s = 0; for (var i = 0; i < 3; i++) { s += gx; } return s; }; \
                 f() + n"
            ),
            Value::Number(9.0)
        );
        // A top-level `let` is a lexical declaration — never warmed.
        assert_eq!(
            value("let lv = 7; var f = function () { return lv; }; f()"),
            Value::Number(7.0)
        );
        // An enclosing function's local shadows the same-named global (the
        // body's env chain is not clean, so the fast path never fires).
        assert_eq!(
            value(
                "var g = 1; \
                 var f = function () { var g = 5; return function () { return g; }(); }; \
                 f()"
            ),
            Value::Number(5.0)
        );
        // A mutation from another function between reads is observed (the
        // store mirrors the cell).
        assert_eq!(
            value(
                "var n = 10; \
                 var bump = function () { n = 99; }; \
                 var f = function () { var s = 0; for (var i = 0; i < 3; i++) { bump(); s += n; } return s; }; \
                 f()"
            ),
            Value::Number(297.0)
        );
        // A body that writes the global it reads keeps the cell fresh.
        assert_eq!(
            value(
                "var g = 0; \
                 var f = function () { var s = 0; for (var i = 0; i < 3; i++) { g += 1; s += g; } return s; }; \
                 f()"
            ),
            Value::Number(6.0)
        );
        // A catch param shadows the global (env-changing body — no probe).
        assert_eq!(
            value(
                "var g = 1; \
                 var f = function (x) { try { throw 5; } catch (g) { return g + x; } }; \
                 f(1)"
            ),
            Value::Number(6.0)
        );
        // An inherited member reads through the global env, never the cell.
        assert_eq!(
            value("var f = function () { return typeof toString; }; f()"),
            Value::String(Handle::new(JsString::from_utf8("function")))
        );
    }

    #[test]
    fn register_post_inc_member_store_stays_spec_exact() {
        // The per-op floor shape `a[l++] = i` lowers to a register body
        // (LoadReg + StoreMemberComputed with a PostInc key and the loop
        // counter as the value): the key is the OLD `l`, the slot is
        // written back at load time, and the counter reads the loop value.
        assert_eq!(
            value(
                "var a = []; var l = 0; for (var i = 0; i < 5; i++) { a[l++] = i; } \
                 a.join(',') + '|' + l"
            ),
            Value::String(Handle::new(JsString::from_utf8("0,1,2,3,4|5")))
        );
        // The value reads the slot AFTER the post-increment (`a[l++] = l`:
        // the operand load order — key first, then value — matches JS).
        assert_eq!(
            value(
                "var a = []; var l = 0; for (var i = 0; i < 3; i++) { a[l++] = l; } \
                 a.join(',')"
            ),
            Value::String(Handle::new(JsString::from_utf8("1,2,3")))
        );
        // A non-Number `l` coerces through the general update machinery
        // (ToNumeric) inside the operand load.
        assert_eq!(
            value(
                "var a = []; var l = '0'; for (var i = 0; i < 3; i++) { a[l++] = i; } \
                 a.join(',') + '|' + typeof l"
            ),
            Value::String(Handle::new(JsString::from_utf8("0,1,2|number")))
        );
        // A statement-position update (`a[l] = i; l++;`) and a prefix form
        // (`a[++l] = i`) stay on the step path — the write-back survives.
        assert_eq!(
            value(
                "var a = []; var l = 0; for (var i = 0; i < 3; i++) { a[l] = i; l++; } \
                 a.join(',') + '|' + l"
            ),
            Value::String(Handle::new(JsString::from_utf8("0,1,2|3")))
        );
        assert_eq!(
            value(
                "var a = []; var l = 0; for (var i = 0; i < 3; i++) { a[++l] = i; } \
                 a.join(',') + '|' + l"
            ),
            Value::String(Handle::new(JsString::from_utf8(",0,1,2|3")))
        );
    }

    #[test]
    fn post_inc_key_number_fast_path_matches_update_value() {
        // A PostInc key whose slot already holds a Number updates on the raw
        // f64 in `leaf_operand_value` (skipping the ToNumeric/ToPrimitive
        // dispatch of the general `update_value`). Number is closed under
        // `++`/`--`, so the edge values must land exactly as the general path
        // would: NaN and the infinities stay put, -0 is a canonical index 0,
        // and a fractional or over-2^32 key writes a plain (non-index)
        // property. These are certified scripts — no calls — so the loop
        // body runs on the register executor and resolves the key through
        // the fast path.
        assert_eq!(
            value(
                "var a = []; var l = NaN; for (var i = 0; i < 2; i++) { a[l++] = i; } \
                 a.NaN + '|' + l"
            ),
            Value::String(Handle::new(JsString::from_utf8("1|NaN")))
        );
        assert_eq!(
            value(
                "var a = []; var l = Infinity; for (var i = 0; i < 1; i++) { a[l++] = 5; } \
                 a.Infinity + '|' + l"
            ),
            Value::String(Handle::new(JsString::from_utf8("5|Infinity")))
        );
        assert_eq!(
            value(
                "var a = []; var l = 2.5; for (var i = 0; i < 1; i++) { a[l++] = 7; } \
                 a['2.5'] + '|' + l"
            ),
            Value::String(Handle::new(JsString::from_utf8("7|3.5")))
        );
        assert_eq!(
            value(
                "var a = [0]; var l = -0; for (var i = 0; i < 1; i++) { a[l++] = 9; } \
                 a[0] + '|' + l"
            ),
            Value::String(Handle::new(JsString::from_utf8("9|1")))
        );
        // A post-DECREMENT key takes the same fast path with delta -1.
        assert_eq!(
            value(
                "var a = []; var l = 2; for (var i = 0; i < 3; i++) { a[l--] = i; } \
                 a[0] + a[1] + a[2] + '|' + l"
            ),
            Value::String(Handle::new(JsString::from_utf8("3|-1")))
        );
        // A key past the array-index maximum is a plain property, not an
        // element; the array length stays untouched.
        assert_eq!(
            value(
                "var a = []; var l = 4294967296; for (var i = 0; i < 1; i++) { a[l++] = 3; } \
                 a.length + '|' + a[4294967296] + '|' + l"
            ),
            Value::String(Handle::new(JsString::from_utf8("0|3|4294967297")))
        );
        // A non-Number slot (a BigInt) still resolves through the general
        // `update_value` machinery: the write-back lands at 2n and the key
        // (old 1n) defines the array element "1", growing the length to 2.
        assert_eq!(
            value(
                "var a = []; var l = 1n; for (var i = 0; i < 1; i++) { a[l++] = 9; } \
                 a.length + '|' + a[1] + '|' + typeof l"
            ),
            Value::String(Handle::new(JsString::from_utf8("2|9|bigint")))
        );
    }

    #[test]
    fn register_counter_member_operands_stay_spec_exact() {
        // The register loop body's counter serves as a member store's value
        // or key (`a[l++] = i`, `b[j] = j * 10`). Since Cut 35 slice 21 the
        // counter lives in the dedicated `loop_counter` field, so the
        // operand reads the field directly — the committed slice-16 entry
        // pop regressed this in the interpreter (it popped a stale value /
        // undefined off the value stack). These shapes are certified
        // scripts, so they run the interpreter's register executor.
        assert_eq!(
            value(
                "var a = []; var l = 0; for (var i = 0; i < 5; i++) { a[l++] = i; } \
                 l"
            ),
            Value::Number(5.0)
        );
        assert_eq!(
            value(
                "var a = []; var l = 0; for (var i = 0; i < 5; i++) { a[l++] = i; } \
                 a[0] + a[1] + a[2] + a[3] + a[4]"
            ),
            Value::Number(10.0)
        );
        // A plain slot key with the counter as the value.
        assert_eq!(
            value(
                "var a = []; var m = 0; for (var i = 0; i < 3; i++) { a[m] = i; m += 1; } \
                 a[0] + a[1] + a[2]"
            ),
            Value::Number(3.0)
        );
        // The counter as a computed read key.
        assert_eq!(
            value(
                "var a = [10, 20, 30]; var s = 0; for (var i = 0; i < 3; i++) { s += a[i]; } \
                 s"
            ),
            Value::Number(60.0)
        );
    }

    #[test]
    fn segmented_loop_body_keeps_list_wrappers_balanced() {
        // `lower_leaf_ops_segmented` splits a loop body into register runs
        // around control-flow statements. The `ListBegin`/`ListEnd` that
        // wrap the body (and each block) must stay on the step path — an
        // absorbed `ListBegin` with a step-path `ListEnd` would pop the
        // ENCLOSING block's completion entry. The engine's established
        // completion model: a control statement (`for`/`if`) normalizes its
        // empty completion to `Normal(undefined)` (NormalizeCompletion sets
        // the register non-empty), so the enclosing block's ListEnd does
        // NOT restore the running value — each shape below must complete
        // undefined, exactly like the non-segmented equivalent. The last
        // shape is the corruption probe: the buggy segmentation restored
        // the pre-block value `1` here (the loop body's step-path ListEnd
        // popped the enclosing block's entry on the first iteration).
        assert_eq!(
            value("var a = []; var l = 0; 1; { for (var i = 0; i < 2; i++) { a[l++] = i; } }"),
            Value::Undefined
        );
        assert_eq!(
            value("var a = []; var l = 0; { 1; { for (var i = 0; i < 2; i++) { a[l++] = i; } } }"),
            Value::Undefined
        );
        assert_eq!(
            value("var a = []; var l = 0; { for (var i = 0; i < 2; i++) { a[l++] = i; } }"),
            Value::Undefined
        );
        assert_eq!(
            value(
                "var a = []; var l = 0; 1; \
                 { for (var i = 0; i < 2; i++) { a[l++] = i; if (i === 1) { } } }"
            ),
            Value::Undefined
        );
        // The buildString shape: a register store followed by a guard `if`
        // (with a nested block) stays spec-exact.
        assert_eq!(
            value(
                "var a = []; var l = 0; var c = 0; \
                 for (var i = 0; i < 20; i++) { a[l++] = i; if (l === 10) { c++; a.length = l = 0; } } \
                 c + a.length + l"
            ),
            Value::Number(2.0)
        );
        // The same loop without the array reset: `l` rewinds to 0 at 5, so
        // the second chunk overwrites indices 0-4 (35 = 5+6+7+8+9) and the
        // final `l` is 0.
        assert_eq!(
            value(
                "var a = []; var l = 0; \
                 for (var i = 0; i < 10; i++) { a[l++] = i; if (l === 5) { l = 0; } } \
                 a[0] + a[1] + a[2] + a[3] + a[4] + l"
            ),
            Value::Number(35.0)
        );
    }

    #[test]
    fn register_run_ops_are_rooted_under_gc_stress() {
        // The register ops' literal values (a member store's `Const` key) are
        // traced with the compiled body — an unrooted box is swept by the
        // per-allocation collector mid-run and the key reads back as garbage
        // (the `b['x'] = i` shape's store landed on a recycled string).
        let mut agent = Agent::new();
        agent.initialize_host_defined_realm().unwrap();
        agent.set_gc_stress(true);
        let value = agent
            .run_script(
                "function f(n) { var o = {}; var b = []; \
                 for (var i = 0; i < n; i++) { o[i] = i; b['x'] = i; } \
                 return o[n - 1] + b.x; } f(1000)",
            )
            .unwrap_or_else(|e| panic!("gc-stress: {:?} {e}", e.kind));
        assert_eq!(value.as_number(), Some(1998.0));
    }

    #[test]
    fn fused_fast_binding_limit_loop_stays_spec_exact() {
        // The fused relational loop test with a fast-binding limit (`i < n`
        // where `n` is a frame slot): the head re-reads the limit every
        // iteration (a body can mutate it), non-Number limits coerce through
        // the general binary evaluator, and the TDZ checks match LoadLocal.
        assert_eq!(
            value(
                "var f = function (n) { var s = 0; for (var i = 0; i < n; i++) { s += i; } return s; }; \
                 f(5) + f(0) + f(-2)"
            ),
            Value::Number(10.0)
        );
        // A body that mutates the limit is observed (re-read each pass).
        assert_eq!(
            value(
                "var f = function (n) { var s = 0; for (var i = 0; i < n; i++) { s += 1; if (s > 3) { n = 3; } } return s + '-' + n; }; \
                 f(10)"
            ),
            Value::String(Handle::new(JsString::from_utf8("4-3")))
        );
        // A non-Number limit coerces (a string limit, and one that changes
        // type mid-loop).
        assert_eq!(
            value(
                "var f = function (n) { var s = 0; for (var i = 0; i < n; i++) { s += 1; } return s; }; \
                 f('3')"
            ),
            Value::Number(3.0)
        );
        assert_eq!(
            value(
                "var f = function (n) { var s = 0; for (var i = 0; i < n; i++) { s += 1; if (i === 1) { n = '1'; } } return s; }; \
                 f(5)"
            ),
            Value::Number(2.0)
        );
        // NaN and descending (`>=`/`--`) limits.
        assert_eq!(
            value(
                "var f = function (n) { var s = 0; for (var i = 0; i < n; i++) { s += 1; } return s; }; f(NaN)"
            ),
            Value::Number(0.0)
        );
        assert_eq!(
            value(
                "var f = function (n) { var s = 0; for (var i = n; i >= 0; i--) { s += i; } return s; }; \
                 f(5)"
            ),
            Value::Number(15.0)
        );
        // break/continue inside the fused loop.
        assert_eq!(
            value(
                "var f = function (n) { var s = 0; for (var i = 0; i < n; i++) { if (i === 3) { break; } if (i === 1) { continue; } s += i; } return s; }; \
                 f(10)"
            ),
            Value::Number(2.0)
        );
        // Nested fused loops.
        assert_eq!(
            value(
                "var f = function (n) { var s = 0; for (var i = 0; i < n; i++) { for (var j = 0; j < n; j++) { s += i * j; } } return s; }; \
                 f(4)"
            ),
            Value::Number(36.0)
        );
        // A global limit in a top-level script (the script path knows the
        // declared globals).
        assert_eq!(
            value("var g = 4; var s = 0; for (var i = 0; i < g; i++) { s += i; } s"),
            Value::Number(6.0)
        );
    }

    #[test]
    fn function_values_work_as_prototypes_in_construct() {
        // OrdinaryCreateFromConstructor accepts a function-valued prototype:
        // new objects inherit through it to %Function.prototype%.
        assert_eq!(
            value(
                "var p = Function(); function F() {} F.prototype = p; var o = new F; typeof o.apply"
            ),
            Value::String(Handle::new(JsString::from_utf8("function")))
        );
    }

    #[test]
    fn bound_functions_delegate_instanceof() {
        // OrdinaryHasInstance (spec 7.3.19 step 2): a bound function unwraps
        // to its target.
        assert_eq!(
            value(
                "var BC = function () {}; var bc = new BC(); var bound = BC.bind(); bound[Symbol.hasInstance](bc)"
            ),
            Value::Boolean(true)
        );
        assert_eq!(
            value(
                "var BC = function () {}; var bound = BC.bind(); var other = {}; other instanceof bound"
            ),
            Value::Boolean(false)
        );
    }

    #[test]
    fn dynamic_function_string_coercion_and_private_identifiers() {
        // ToString runs through the agent: new Function({}) parses
        // "[object Object]" and throws a SyntaxError.
        errors("new Function({})");
        // CreateDynamicFunction: private identifiers in the body are a
        // SyntaxError (AllPrivateIdentifiersValid with no enclosing class).
        errors("new Function('o.#f')");
        errors("new Function('return #f in o')");
    }
}
