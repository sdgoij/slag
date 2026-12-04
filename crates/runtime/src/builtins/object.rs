//! The `%Object%` intrinsic (spec 20.1): the constructor, `%Object.prototype%`
//! methods, and the statics. Every body is a placeholder; the runtime
//! call/construct dispatchers recognize the methods by intrinsic identity
//! (the %eval% pattern), because the operations reach user code and the
//! agent.

use crux::error::{ErrorKind, JsError};
use crux::function::{Function, NativeFn};
use crux::handle::Handle;
use crux::object::JsObject;
use crux::ops::same_value;
use crux::property::{PropertyDescriptor, PropertyKey};
use crux::string::JsString;
use crux::value::{Value, ValueKind};

use crate::agent::Agent;
use crate::context::{as_object, get_property_key, to_object};
use crate::realm::Realm;

const OBJECT: &str = "%Object%";
const OBJECT_PROTO: &str = "%Object.prototype%";
const PROTO_TO_STRING: &str = "%Object.prototype.toString%";
const PROTO_VALUE_OF: &str = "%Object.prototype.valueOf%";
const PROTO_HAS_OWN: &str = "%Object.prototype.hasOwnProperty%";
const PROTO_IS_PROTO_OF: &str = "%Object.prototype.isPrototypeOf%";
const PROTO_PROP_IS_ENUM: &str = "%Object.prototype.propertyIsEnumerable%";
const PROTO_TO_LOCALE: &str = "%Object.prototype.toLocaleString%";
const PROTO_GET_PROTO: &str = "%Object.prototype.__proto__%";
const PROTO_SET_PROTO: &str = "%Object.prototype.__proto__set%";
const PROTO_DEFINE_GETTER: &str = "%Object.prototype.__defineGetter__%";
const PROTO_DEFINE_SETTER: &str = "%Object.prototype.__defineSetter__%";
const PROTO_LOOKUP_GETTER: &str = "%Object.prototype.__lookupGetter__%";
const PROTO_LOOKUP_SETTER: &str = "%Object.prototype.__lookupSetter__%";
const ASSIGN: &str = "%Object.assign%";
const CREATE: &str = "%Object.create%";
const DEFINE_PROPERTIES: &str = "%Object.defineProperties%";
const DEFINE_PROPERTY: &str = "%Object.defineProperty%";
const ENTRIES: &str = "%Object.entries%";
const FREEZE: &str = "%Object.freeze%";
const FROM_ENTRIES: &str = "%Object.fromEntries%";
const GET_OWN_DESC: &str = "%Object.getOwnPropertyDescriptor%";
const GET_OWN_DESCS: &str = "%Object.getOwnPropertyDescriptors%";
const GET_OWN_NAMES: &str = "%Object.getOwnPropertyNames%";
const GET_OWN_SYMBOLS: &str = "%Object.getOwnPropertySymbols%";
const GROUP_BY: &str = "%Object.groupBy%";
const GET_PROTO: &str = "%Object.getPrototypeOf%";
const HAS_OWN: &str = "%Object.hasOwn%";
const IS: &str = "%Object.is%";
const IS_EXTENSIBLE: &str = "%Object.isExtensible%";
const IS_FROZEN: &str = "%Object.isFrozen%";
const IS_SEALED: &str = "%Object.isSealed%";
const KEYS: &str = "%Object.keys%";
const PREVENT_EXTENSIONS: &str = "%Object.preventExtensions%";
const SEAL: &str = "%Object.seal%";
const SET_PROTO: &str = "%Object.setPrototypeOf%";
const VALUES: &str = "%Object.values%";

fn placeholder(name: &'static str) -> NativeFn {
    Box::new(move |_, _, _| {
        Err(JsError::new(
            ErrorKind::TypeError,
            format!("{name} must be called through the agent"),
        ))
    })
}

/// Install the Object intrinsics and the global `Object` binding (spec
/// 20.1.1-20.1.3), during SetDefaultGlobalBindings. Runs first so the other
/// built-ins can link their prototypes to `%Object.prototype%`.
pub fn install(realm: &Handle<Realm>) -> Result<(), JsError> {
    let object_proto = JsObject::ordinary_object_create(None);
    // Before either is defined into the (rooted) intrinsic table, the
    // prototype and constructor are only Rust locals across the other's
    // allocation.
    let mut roots = crux::heap::RootScope::new();
    roots.root_box(object_proto);
    // spec 20.1.3: %Object.prototype% is an immutable prototype exotic
    // object (9.4.7): its prototype is null and never changes.
    object_proto.mark_immutable_prototype();
    let object_proto_value = Value::Object(object_proto);

    let object_ctor = Function::create_builtin(
        Some(JsString::from_utf8("Object")),
        1,
        Box::new(placeholder("Object")),
        Some(Box::new(placeholder("Object"))),
        None,
    )?;
    roots.root_box(object_ctor);
    let object_ctor_value = Value::Function(object_ctor);

    realm.intrinsics.define(OBJECT, object_ctor_value);
    realm.intrinsics.define(OBJECT_PROTO, object_proto_value);

    // 20.1.1.2: Object.prototype is non-writable, non-enumerable,
    // non-configurable (the only such prototype property in the spec).
    object_ctor.define_property(
        &JsString::from_utf8("prototype"),
        &PropertyDescriptor {
            value: Some(object_proto_value),
            writable: Some(false),
            get: None,
            set: None,
            enumerable: Some(false),
            configurable: Some(false),
        },
    )?;
    // 20.1.3.1: the constructor back-reference.
    object_proto.define_property(
        &JsString::from_utf8("constructor"),
        &PropertyDescriptor {
            value: Some(object_ctor_value),
            writable: Some(true),
            get: None,
            set: None,
            enumerable: Some(false),
            configurable: Some(true),
        },
    )?;

    install_prototype_methods(realm, &object_proto)?;
    install_statics(realm, &object_ctor.object)?;

    realm.global_object.define_property_or_throw(
        &JsString::from_utf8("Object"),
        &PropertyDescriptor {
            value: Some(object_ctor_value),
            writable: Some(true),
            get: None,
            set: None,
            enumerable: Some(false),
            configurable: Some(true),
        },
    )?;
    Ok(())
}

/// A data method of %Object.prototype% or a static, registered by intrinsic
/// identity so the dispatcher can find it.
fn define_method(
    realm: &Handle<Realm>,
    owner: &JsObject,
    name: &str,
    length: u64,
    key: &'static str,
    enumerable: bool,
) -> Result<(), JsError> {
    let method = Function::create_builtin(
        Some(JsString::from_utf8(name)),
        length,
        placeholder(key),
        None,
        None,
    )?;
    realm.intrinsics.define(key, Value::Function(method));
    owner.define_property(
        &JsString::from_utf8(name),
        &PropertyDescriptor {
            value: Some(Value::Function(method)),
            writable: Some(true),
            get: None,
            set: None,
            enumerable: Some(enumerable),
            configurable: Some(true),
        },
    )?;
    Ok(())
}

fn install_prototype_methods(realm: &Handle<Realm>, proto: &JsObject) -> Result<(), JsError> {
    for (name, length, key) in [
        ("toString", 0, PROTO_TO_STRING),
        ("valueOf", 0, PROTO_VALUE_OF),
        ("hasOwnProperty", 1, PROTO_HAS_OWN),
        ("isPrototypeOf", 1, PROTO_IS_PROTO_OF),
        ("propertyIsEnumerable", 1, PROTO_PROP_IS_ENUM),
        ("toLocaleString", 0, PROTO_TO_LOCALE),
        // Annex B: the legacy accessor methods (spec B.2.2.2-B.2.2.5).
        ("__defineGetter__", 2, PROTO_DEFINE_GETTER),
        ("__defineSetter__", 2, PROTO_DEFINE_SETTER),
        ("__lookupGetter__", 1, PROTO_LOOKUP_GETTER),
        ("__lookupSetter__", 1, PROTO_LOOKUP_SETTER),
    ] {
        define_method(realm, proto, name, length, key, false)?;
    }
    // Annex B: the `__proto__` accessor pair (spec B.2.2.1).
    let getter = Function::create_builtin(
        Some(JsString::from_utf8("get __proto__")),
        0,
        placeholder(PROTO_GET_PROTO),
        None,
        None,
    )?;
    // The setter's creation allocates; the getter is only a Rust local until it
    // is defined into the intrinsic table.
    let mut roots = crux::heap::RootScope::new();
    roots.root_box(getter);
    let setter = Function::create_builtin(
        Some(JsString::from_utf8("set __proto__")),
        1,
        placeholder(PROTO_SET_PROTO),
        None,
        None,
    )?;
    roots.root_box(setter);
    realm
        .intrinsics
        .define(PROTO_GET_PROTO, Value::Function(getter));
    realm
        .intrinsics
        .define(PROTO_SET_PROTO, Value::Function(setter));
    proto.define_property(
        &JsString::from_utf8("__proto__"),
        &PropertyDescriptor {
            value: None,
            writable: None,
            get: Some(Value::Function(getter)),
            set: Some(Value::Function(setter)),
            enumerable: Some(false),
            configurable: Some(true),
        },
    )?;
    Ok(())
}

fn install_statics(realm: &Handle<Realm>, ctor: &JsObject) -> Result<(), JsError> {
    for (name, length, key) in [
        ("assign", 2, ASSIGN),
        ("create", 2, CREATE),
        ("defineProperties", 2, DEFINE_PROPERTIES),
        ("defineProperty", 3, DEFINE_PROPERTY),
        ("entries", 1, ENTRIES),
        ("freeze", 1, FREEZE),
        ("fromEntries", 1, FROM_ENTRIES),
        ("getOwnPropertyDescriptor", 2, GET_OWN_DESC),
        ("getOwnPropertyDescriptors", 1, GET_OWN_DESCS),
        ("getOwnPropertyNames", 1, GET_OWN_NAMES),
        ("getOwnPropertySymbols", 1, GET_OWN_SYMBOLS),
        ("getPrototypeOf", 1, GET_PROTO),
        ("groupBy", 2, GROUP_BY),
        ("hasOwn", 2, HAS_OWN),
        ("is", 2, IS),
        ("isExtensible", 1, IS_EXTENSIBLE),
        ("isFrozen", 1, IS_FROZEN),
        ("isSealed", 1, IS_SEALED),
        ("keys", 1, KEYS),
        ("preventExtensions", 1, PREVENT_EXTENSIONS),
        ("seal", 1, SEAL),
        ("setPrototypeOf", 2, SET_PROTO),
        ("values", 1, VALUES),
    ] {
        define_method(realm, ctor, name, length, key, false)?;
    }
    Ok(())
}

/// Whether `callee` is the intrinsic registered under `key`.
fn is_intrinsic(agent: &Agent, callee: &Value, key: &str) -> bool {
    agent
        .current_realm()
        .ok()
        .and_then(|realm| realm.intrinsics.get(key))
        .as_ref()
        == Some(callee)
}

fn arg(args: &[Value], index: usize) -> Value {
    args.get(index).cloned().unwrap_or(Value::Undefined)
}

fn str(value: &str) -> Value {
    Value::String(Handle::new(JsString::from_utf8(value)))
}

/// The own-property descriptor of a module namespace export: crux returns a
/// placeholder value (the live binding lives in the runtime), so substitute
/// the binding value through the module machinery (spec 10.4.6.8 step 4).
pub(crate) fn namespace_live_descriptor(
    agent: &mut Agent,
    obj: &Handle<JsObject>,
    key: &PropertyKey,
    prop: &crux::object::Property,
) -> Result<crux::property::PropertyDescriptor, JsError> {
    let PropertyKey::String(id) = key else {
        return Ok(prop.to_descriptor());
    };
    if !matches!(obj.kind, crux::object::ObjectKind::ModuleNamespace(_)) {
        return Ok(prop.to_descriptor());
    }
    // A deferred namespace triggers its module's evaluation on a
    // non-symbol-like descriptor read (import-defer).
    crate::module::ensure_deferred_namespace_evaluation_key(agent, obj, key)?;
    let Some(module) = agent
        .module_namespace(obj.id())
        .or_else(|| agent.deferred_namespace(obj.id()))
    else {
        return Ok(prop.to_descriptor());
    };
    let name = crux::lookup(*id);
    let value = crate::module::namespace_get(agent, &module, &name)?;
    Ok(crux::property::PropertyDescriptor {
        value: Some(value),
        writable: Some(true),
        get: None,
        set: None,
        enumerable: Some(true),
        configurable: Some(false),
    })
}

/// Object.prototype.toString (spec 20.1.3.6): `[object Tag]` from the
/// value's kind, honoring the `@@toStringTag` override. Every value is
/// ToObject'd first; the built-in tag (steps 4-14) comes from IsArray, the
/// [[Call]]/[[ParameterMap]] slots, the boxed-primitive marker, the error/
/// RegExp brands, or the object kind, and a string @@toStringTag overrides it.
fn prototype_to_string(agent: &mut Agent, this: &Value) -> Result<Value, JsError> {
    let tag = match this.kind() {
        ValueKind::Undefined => "Undefined".to_string(),
        ValueKind::Null => "Null".to_string(),
        _ => {
            // spec step 3: ToObject. Function values pass through unchanged.
            let object = crate::context::to_object(agent, this)?;
            let builtin_tag = builtin_tag(agent, &object)?;
            // spec steps 15-16: an own or inherited @@toStringTag string
            // overrides the built-in tag.
            let tag = crate::context::get_property_key(
                agent,
                &object,
                &PropertyKey::Symbol(crux::symbol::well_known("toStringTag")),
                object,
            )?;
            match tag.kind() {
                ValueKind::String(text) => {
                    return Ok(str(&format!("[object {}]", text.to_string_lossy())));
                }
                _ => builtin_tag,
            }
        }
    };
    Ok(str(&format!("[object {tag}]")))
}

/// The built-in tag of a ToObject'd value (spec 20.1.3.6 steps 4-14). Note
/// that there is no BigInt built-in tag: BigInt wrappers fall to "Object".
///
/// `pub` because the embedding API answers a host with it
/// (`api::Object::builtin_tag`): the brands it reads are the engine's own.
pub fn builtin_tag(agent: &mut Agent, object: &Value) -> Result<String, JsError> {
    if is_array_for_to_string(object)? {
        return Ok("Array".to_string());
    }
    let ValueKind::Object(obj) = object.kind() else {
        return Ok("Function".to_string());
    };
    if matches!(obj.kind, crux::object::ObjectKind::Arguments(_)) {
        return Ok("Arguments".to_string());
    }
    // spec step 7: [[Call]] — functions and proxies over callables.
    if crux::value::is_callable(object) {
        return Ok("Function".to_string());
    }
    if let Some(boxed) = obj.boxed.get() {
        return Ok(match boxed {
            crux::object::BoxedPrimitive::Boolean(_) => "Boolean",
            crux::object::BoxedPrimitive::Number(_) => "Number",
            crux::object::BoxedPrimitive::BigInt(_) => "Object",
        }
        .to_string());
    }
    if agent.error_data.contains(&obj.id()) {
        return Ok("Error".to_string());
    }
    if agent.date_data.contains_key(&obj.id()) {
        // The [[DateValue]] slot (spec 20.1.3.6 step 12).
        return Ok("Date".to_string());
    }
    if agent.has_regexp(obj.id()) {
        // RegExp is branded via its [[RegExpMatcher]] slot (its @@toStringTag
        // was removed from the spec).
        return Ok("RegExp".to_string());
    }
    if matches!(
        obj.kind,
        crux::object::ObjectKind::Proxy(_) | crux::object::ObjectKind::Promise(_)
    ) {
        // Neither a proxy over a plain object nor a promise has a built-in tag
        // of its own (spec 20.1.3.6 steps 4-14 check O's own slots, and
        // [[PromiseState]] is not one of them), so a promise whose
        // `@@toStringTag` was deleted reads "Object".
        return Ok("Object".to_string());
    }
    Ok(obj.kind.name().to_string())
}

/// IsArray (spec 7.2.2) for the built-in tag: proxies recurse to their
/// target; a revoked proxy's target is empty.
fn is_array_for_to_string(value: &Value) -> Result<bool, JsError> {
    match value.kind() {
        ValueKind::Object(obj) => match &obj.kind {
            crux::object::ObjectKind::Array(_) => Ok(true),
            crux::object::ObjectKind::Proxy(slots) => {
                let Some(target) = slots.target.borrow().as_ref().cloned() else {
                    return Ok(false);
                };
                is_array_for_to_string(&target)
            }
            _ => Ok(false),
        },
        ValueKind::Function(f) => Ok(matches!(f.object.kind, crux::object::ObjectKind::Array(_))),
        _ => Ok(false),
    }
}

/// EnumerableOwnPropertyNames (spec 7.3.23) restricted to string keys.
fn enumerable_string_keys(agent: &mut Agent, value: &Value) -> Result<Vec<Value>, JsError> {
    let object = to_object(agent, value)?;
    let obj = as_object(&object)
        .ok_or_else(|| JsError::new(ErrorKind::TypeError, "value is not an object".into()))?;
    // The boxed keys accumulate in a native `Vec` while a box on a cache miss
    // allocates; root each as it is produced.
    let _stress = crate::ir::StressSuppress::new();
    let mut roots = crux::heap::RootScope::new();
    let mut out = Vec::new();
    for key in obj.own_property_keys()? {
        let PropertyKey::String(id) = key else {
            continue;
        };
        let Some(prop) = obj.get_own_property_key(&PropertyKey::String(id))? else {
            continue;
        };
        // A module namespace's descriptor reads the live binding (throwing
        // on an uninitialized one), so `Object.keys(ns)` surfaces the
        // ReferenceError (spec 9.4.6.4 step 4).
        let desc = namespace_live_descriptor(agent, &obj, &key, &prop)?;
        if desc.enumerable.unwrap_or(false) {
            let value = agent.atom_string_value(id);
            roots.root_value(value);
            out.push(value);
        }
    }
    Ok(out)
}

/// Build an Array of values linked to %Array.prototype%.
fn array_of(agent: &mut Agent, values: &[Value]) -> Result<Value, JsError> {
    crate::builtins::array::array_from_values(agent, values)
}

/// The GetOwnPropertyKeys machinery shared by getOwnPropertyNames and
/// getOwnPropertySymbols (spec 20.1.2.11.1): the own keys of one type.
fn own_keys_of(agent: &mut Agent, value: &Value, want_symbols: bool) -> Result<Value, JsError> {
    let object = to_object(agent, value)?;
    let obj = as_object(&object)
        .ok_or_else(|| JsError::new(ErrorKind::TypeError, "value is not an object".into()))?;
    // A deferred namespace's ownKeys triggers its module's evaluation
    // (import-defer [[OwnPropertyKeys]]).
    crate::module::ensure_deferred_namespace_evaluation(agent, &obj)?;
    // A function's pending `prototype` is a string own key, so the
    // name form must materialize it first (the symbol form cannot see
    // it).
    if !want_symbols {
        crate::function::materialize_deferred_own_value(agent, value)?;
    }
    let keys = obj.own_property_keys()?;
    // The boxed keys accumulate in a native `Vec`; root each as it is produced.
    let _stress = crate::ir::StressSuppress::new();
    let mut roots = crux::heap::RootScope::new();
    let mut values: Vec<Value> = Vec::with_capacity(keys.len());
    for key in keys {
        match (key, want_symbols) {
            (PropertyKey::String(id), false) => {
                let value = agent.atom_string_value(id);
                roots.root_value(value);
                values.push(value);
            }
            (PropertyKey::Symbol(sym), true) => {
                let value = Value::Symbol(sym);
                roots.root_value(value);
                values.push(value);
            }
            _ => {}
        }
    }
    crate::builtins::array::array_from_values(agent, &values)
}

/// Object.freeze/Object.seal (spec 20.1.2.7 / 20.1.2.20): a primitive
/// receiver is returned as-is; SetIntegrityLevel failure throws a TypeError.
fn freeze_or_seal(agent: &mut Agent, value: &Value, freeze: bool) -> Result<Value, JsError> {
    // spec step 1: Type(O) is not Object → return O unchanged.
    if !matches!(value.kind(), ValueKind::Object(_) | ValueKind::Function(_)) {
        return Ok(*value);
    }
    if !set_integrity_level(agent, value, freeze)? {
        return Err(JsError::new(
            ErrorKind::TypeError,
            if freeze {
                "Cannot freeze the object".into()
            } else {
                "Cannot seal the object".into()
            },
        ));
    }
    Ok(*value)
}

/// SetIntegrityLevel (spec 7.3.15): freeze (writable off too) or seal.
/// Returns the status; a failed [[PreventExtensions]] aborts with `false`.
///
/// `pub` so the bridge's `v8::Object::SetIntegrityLevel` reaches the same walk
/// the `Object.freeze`/`Object.seal` builtins use; the level a host names is the
/// `bool` this takes.
pub fn set_integrity_level(
    agent: &mut Agent,
    value: &Value,
    freeze: bool,
) -> Result<bool, JsError> {
    let obj = as_object(value)
        .ok_or_else(|| JsError::new(ErrorKind::TypeError, "value is not an object".into()))?;
    // A pending function `prototype` is a configurable-to-fix own key the
    // loop must see (freeze/seal set its [[Configurable]] false too) — and
    // it must be materialized BEFORE preventExtensions, which would block
    // the define.
    crate::function::materialize_deferred_own_value(agent, value)?;
    // spec steps 1-2: prevent extensions first; a false status returns false.
    if !obj.prevent_extensions()? {
        return Ok(false);
    }
    for key in obj.own_property_keys()? {
        let Some(current) = obj.get_own_property_key(&key)? else {
            continue;
        };
        // spec steps 4-5: seal sets only [[Configurable]] false; freeze also
        // sets [[Writable]] false on data properties. The descriptors are
        // partial, so a proxy defineProperty trap sees only those fields
        // (no value/enumerable/get/set).
        let desc = if current.is_accessor() {
            PropertyDescriptor {
                value: None,
                writable: None,
                get: None,
                set: None,
                enumerable: None,
                configurable: Some(false),
            }
        } else {
            PropertyDescriptor {
                value: None,
                writable: if freeze { Some(false) } else { None },
                get: None,
                set: None,
                enumerable: None,
                configurable: Some(false),
            }
        };
        // DefinePropertyOrThrow (spec steps 4.a.i / 5.b.iii).
        if !obj.define_property_key(&key, &desc)? {
            return Err(JsError::new(
                ErrorKind::TypeError,
                format!(
                    "Cannot define property {} on a non-extensible object",
                    key.display_string()
                ),
            ));
        }
    }
    Ok(true)
}

/// TestIntegrityLevel (spec 7.3.16).
fn test_integrity_level(agent: &mut Agent, value: &Value, freeze: bool) -> Result<bool, JsError> {
    // spec 20.1.2.12 step 1 / 20.1.2.14 step 1: a primitive is frozen and
    // sealed trivially (no own properties, not extensible).
    if !matches!(value.kind(), ValueKind::Object(_) | ValueKind::Function(_)) {
        return Ok(true);
    }
    let object = to_object(agent, value)?;
    let obj = match as_object(&object) {
        Some(obj) => obj,
        None => return Ok(false),
    };
    if !obj.is_extensible()? {
        for key in obj.own_property_keys()? {
            let Some(current) = obj.get_own_property_key(&key)? else {
                continue;
            };
            if current.configurable {
                return Ok(false);
            }
            if freeze && current.is_data() && current.writable().unwrap_or(true) {
                return Ok(false);
            }
        }
        return Ok(true);
    }
    Ok(false)
}

/// ObjectDefineProperties (spec 20.1.2.3.1): define every own enumerable
/// key of `properties` on `obj`.
fn object_define_properties(
    agent: &mut Agent,
    object: &Value,
    properties: &Value,
) -> Result<Value, JsError> {
    let props = to_object(agent, properties)?;
    // A primitive `properties` boxes to a fresh wrapper only this local names,
    // across the descriptor reads and defines below.
    let mut roots = crux::heap::RootScope::new();
    roots.root_value(props);
    let props_obj = as_object(&props)
        .ok_or_else(|| JsError::new(ErrorKind::TypeError, "value is not an object".into()))?;
    // spec 20.1.2.3 step 1: a primitive receiver throws (functions are
    // objects, so `as_object` accepts them).
    let target = as_object(object).ok_or_else(|| {
        JsError::new(
            ErrorKind::TypeError,
            "Object.defineProperties called on non-object".into(),
        )
    })?;
    // Defining `prototype` on a pending function must materialize it first
    // (the define below would otherwise create a fresh w/e/c property).
    crate::function::materialize_deferred_own_value(agent, object)?;
    for key in props_obj.own_property_keys()? {
        let Some(prop) = props_obj.get_own_property_key(&key)? else {
            continue;
        };
        if !prop.enumerable {
            continue;
        }
        let value = crate::context::get_property_key(agent, &props, &key, props)?;
        roots.root_value(value);
        let mut desc = crux::property::to_property_descriptor(&value)?;
        // ArraySetLength coerces an object [[Value]] through the agent
        // (spec 10.4.2.4 steps 3-4); crux cannot invoke user toString.
        if matches!(target.kind, crux::object::ObjectKind::Array(_))
            && key == PropertyKey::from_utf8("length")
            && let Some(length_value) = &desc.value
            && matches!(
                length_value.kind(),
                ValueKind::Object(_) | ValueKind::Function(_)
            )
        {
            desc.value = Some(Value::Number(crate::context::to_number(
                agent,
                length_value,
            )?));
        }
        if !target.define_property_key(&key, &desc)? {
            return Err(JsError::new(
                ErrorKind::TypeError,
                format!(
                    "Cannot define property {} on a non-extensible object",
                    key.display_string()
                ),
            ));
        }
    }
    Ok(*object)
}

/// Dispatch a %Object% static or %Object.prototype% method call.
pub fn dispatch_call(
    agent: &mut Agent,
    callee: &Value,
    this: &Value,
    args: &[Value],
) -> Option<Result<Value, JsError>> {
    let realm = agent.current_realm().ok()?;
    let intrinsics = &realm.intrinsics;
    if intrinsics.get(OBJECT).as_ref() == Some(callee) {
        return Some(object_constructor(agent, callee, args, &Value::Undefined));
    }
    if intrinsics.get(PROTO_TO_STRING).as_ref() == Some(callee) {
        return Some(prototype_to_string(agent, this));
    }
    if intrinsics.get(PROTO_VALUE_OF).as_ref() == Some(callee) {
        return Some(to_object(agent, this));
    }
    if intrinsics.get(PROTO_HAS_OWN).as_ref() == Some(callee) {
        return Some(prototype_has_own_property(agent, this, args));
    }
    if intrinsics.get(PROTO_IS_PROTO_OF).as_ref() == Some(callee) {
        return Some(prototype_is_prototype_of(agent, this, args));
    }
    if intrinsics.get(PROTO_PROP_IS_ENUM).as_ref() == Some(callee) {
        return Some(prototype_property_is_enumerable(agent, this, args));
    }
    if intrinsics.get(PROTO_TO_LOCALE).as_ref() == Some(callee) {
        return Some(prototype_to_locale_string(agent, this, args));
    }
    if intrinsics.get(PROTO_GET_PROTO).as_ref() == Some(callee) {
        return Some(get_prototype_of(agent, this));
    }
    if intrinsics.get(PROTO_SET_PROTO).as_ref() == Some(callee) {
        return Some(proto_setter(this, &arg(args, 0)));
    }
    if intrinsics.get(PROTO_DEFINE_GETTER).as_ref() == Some(callee) {
        return Some(define_legacy_accessor(agent, this, args, true));
    }
    if intrinsics.get(PROTO_DEFINE_SETTER).as_ref() == Some(callee) {
        return Some(define_legacy_accessor(agent, this, args, false));
    }
    if intrinsics.get(PROTO_LOOKUP_GETTER).as_ref() == Some(callee) {
        return Some(lookup_legacy_accessor(agent, this, &arg(args, 0), true));
    }
    if intrinsics.get(PROTO_LOOKUP_SETTER).as_ref() == Some(callee) {
        return Some(lookup_legacy_accessor(agent, this, &arg(args, 0), false));
    }
    if intrinsics.get(ASSIGN).as_ref() == Some(callee) {
        return Some(object_assign(agent, args));
    }
    if intrinsics.get(CREATE).as_ref() == Some(callee) {
        return Some(object_create(agent, args));
    }
    if intrinsics.get(DEFINE_PROPERTY).as_ref() == Some(callee) {
        return Some(object_define_property(agent, args));
    }
    if intrinsics.get(DEFINE_PROPERTIES).as_ref() == Some(callee) {
        return Some(object_define_properties(
            agent,
            &arg(args, 0),
            &arg(args, 1),
        ));
    }
    if intrinsics.get(ENTRIES).as_ref() == Some(callee) {
        return Some(object_entries(agent, args));
    }
    if intrinsics.get(VALUES).as_ref() == Some(callee) {
        return Some(object_values(agent, args));
    }
    if intrinsics.get(KEYS).as_ref() == Some(callee) {
        return Some(object_keys(agent, args));
    }
    if intrinsics.get(GET_OWN_NAMES).as_ref() == Some(callee) {
        return Some(own_keys_of(agent, &arg(args, 0), false));
    }
    if intrinsics.get(GET_OWN_SYMBOLS).as_ref() == Some(callee) {
        return Some(own_keys_of(agent, &arg(args, 0), true));
    }
    if intrinsics.get(GROUP_BY).as_ref() == Some(callee) {
        return Some(object_group_by(agent, args));
    }
    if intrinsics.get(GET_OWN_DESC).as_ref() == Some(callee) {
        return Some(object_get_own_property_descriptor(agent, args));
    }
    if intrinsics.get(GET_OWN_DESCS).as_ref() == Some(callee) {
        return Some(object_get_own_property_descriptors(agent, args));
    }
    if intrinsics.get(GET_PROTO).as_ref() == Some(callee) {
        return Some(get_prototype_of(agent, &arg(args, 0)));
    }
    if intrinsics.get(SET_PROTO).as_ref() == Some(callee) {
        return Some(set_prototype_of(agent, &arg(args, 0), &arg(args, 1)));
    }
    if intrinsics.get(HAS_OWN).as_ref() == Some(callee) {
        return Some(object_has_own(agent, args));
    }
    if intrinsics.get(IS).as_ref() == Some(callee) {
        return Some(Ok(Value::Boolean(same_value(&arg(args, 0), &arg(args, 1)))));
    }
    if intrinsics.get(IS_EXTENSIBLE).as_ref() == Some(callee) {
        return Some(object_is_extensible(agent, args));
    }
    if intrinsics.get(PREVENT_EXTENSIONS).as_ref() == Some(callee) {
        return Some(object_prevent_extensions(agent, args));
    }
    if intrinsics.get(FREEZE).as_ref() == Some(callee) {
        return Some(freeze_or_seal(agent, &arg(args, 0), true));
    }
    if intrinsics.get(SEAL).as_ref() == Some(callee) {
        return Some(freeze_or_seal(agent, &arg(args, 0), false));
    }
    if intrinsics.get(IS_FROZEN).as_ref() == Some(callee) {
        return Some(object_is_frozen(agent, args));
    }
    if intrinsics.get(IS_SEALED).as_ref() == Some(callee) {
        return Some(object_is_sealed(agent, args));
    }
    if intrinsics.get(FROM_ENTRIES).as_ref() == Some(callee) {
        return Some(from_entries(agent, &arg(args, 0)));
    }
    None
}

/// The O(1) dispatch table for the Object members that need the agent:
/// `Intrinsics::define` registers each builtin function's id against its
/// native handler so a warm call dispatches by function id instead of
/// scanning this module's ~40-intrinsic identity chain (`dispatch_call`
/// above — every `intrinsics.get` arm allocates a JsString + hash-lookup;
/// the probe measured Object.hasOwn ~5µs/call at arm ~35 and
/// hasOwnProperty ~950ns at arm ~3). The dispatch arms were inline
/// closures; this slice extracts each into a named `(agent, this, args)`
/// handler (the shape 4.2's pattern wants) so the chain and the table
/// share one implementation. See the String `handler_for` note (4.2) for
/// the measured cost the registration removes.
pub(crate) fn handler_for(name: &str) -> Option<crate::function::BuiltinHandler> {
    match name {
        OBJECT => Some(|agent, _this, args| {
            object_constructor(agent, &Value::Undefined, args, &Value::Undefined)
        }),
        PROTO_TO_STRING => Some(|agent, this, _args| prototype_to_string(agent, this)),
        PROTO_VALUE_OF => Some(|agent, this, _args| to_object(agent, this)),
        PROTO_HAS_OWN => Some(prototype_has_own_property),
        PROTO_IS_PROTO_OF => Some(prototype_is_prototype_of),
        PROTO_PROP_IS_ENUM => Some(prototype_property_is_enumerable),
        PROTO_TO_LOCALE => Some(prototype_to_locale_string),
        PROTO_GET_PROTO => Some(|agent, this, _args| get_prototype_of(agent, this)),
        PROTO_SET_PROTO => Some(|_agent, this, args| proto_setter(this, &arg(args, 0))),
        PROTO_DEFINE_GETTER => {
            Some(|agent, this, args| define_legacy_accessor(agent, this, args, true))
        }
        PROTO_DEFINE_SETTER => {
            Some(|agent, this, args| define_legacy_accessor(agent, this, args, false))
        }
        PROTO_LOOKUP_GETTER => {
            Some(|agent, this, args| lookup_legacy_accessor(agent, this, &arg(args, 0), true))
        }
        PROTO_LOOKUP_SETTER => {
            Some(|agent, this, args| lookup_legacy_accessor(agent, this, &arg(args, 0), false))
        }
        ASSIGN => Some(|agent, _this, args| object_assign(agent, args)),
        CREATE => Some(|agent, _this, args| object_create(agent, args)),
        DEFINE_PROPERTIES => {
            Some(|agent, _this, args| object_define_properties(agent, &arg(args, 0), &arg(args, 1)))
        }
        DEFINE_PROPERTY => Some(|agent, _this, args| object_define_property(agent, args)),
        ENTRIES => Some(|agent, _this, args| object_entries(agent, args)),
        FREEZE => Some(|agent, _this, args| freeze_or_seal(agent, &arg(args, 0), true)),
        FROM_ENTRIES => Some(|agent, _this, args| from_entries(agent, &arg(args, 0))),
        GET_OWN_DESC => Some(|agent, _this, args| object_get_own_property_descriptor(agent, args)),
        GET_OWN_DESCS => {
            Some(|agent, _this, args| object_get_own_property_descriptors(agent, args))
        }
        GET_OWN_NAMES => Some(|agent, _this, args| own_keys_of(agent, &arg(args, 0), false)),
        GET_OWN_SYMBOLS => Some(|agent, _this, args| own_keys_of(agent, &arg(args, 0), true)),
        GROUP_BY => Some(|agent, _this, args| object_group_by(agent, args)),
        GET_PROTO => Some(|agent, _this, args| get_prototype_of(agent, &arg(args, 0))),
        HAS_OWN => Some(|agent, _this, args| object_has_own(agent, args)),
        IS => {
            Some(|_agent, _this, args| Ok(Value::Boolean(same_value(&arg(args, 0), &arg(args, 1)))))
        }
        IS_EXTENSIBLE => Some(|agent, _this, args| object_is_extensible(agent, args)),
        IS_FROZEN => Some(|agent, _this, args| object_is_frozen(agent, args)),
        IS_SEALED => Some(|agent, _this, args| object_is_sealed(agent, args)),
        KEYS => Some(|agent, _this, args| object_keys(agent, args)),
        PREVENT_EXTENSIONS => Some(|agent, _this, args| object_prevent_extensions(agent, args)),
        SEAL => Some(|agent, _this, args| freeze_or_seal(agent, &arg(args, 0), false)),
        SET_PROTO => {
            Some(|agent, _this, args| set_prototype_of(agent, &arg(args, 0), &arg(args, 1)))
        }
        VALUES => Some(|agent, _this, args| object_values(agent, args)),
        _ => None,
    }
}

/// The registered construct handler for the module's constructible
/// intrinsic (the construct-side mirror of `handler_for`): %Object%'s
/// `new` dispatches O(1) from the construct fast path instead of the
/// `dispatch_construct` chain walk.
pub(crate) fn construct_handler_for(name: &str) -> Option<crate::function::BuiltinCtor> {
    match name {
        OBJECT => Some(object_constructor),
        _ => None,
    }
}

/// HasOwnProperty(O, P) (spec 7.3.13) with the deferred-namespace, function
/// prototype, and module-namespace live-binding handling. `pub` so the
/// embedding ABI reuses the same path as `Object.prototype.hasOwnProperty`.
pub fn has_own_property(
    agent: &mut Agent,
    object: &Handle<JsObject>,
    key: &PropertyKey,
) -> Result<bool, JsError> {
    // A deferred namespace evaluates on a non-symbol-like own-key check
    // (import-defer).
    crate::module::ensure_deferred_namespace_evaluation_key(agent, object, key)?;
    // A function's pending `prototype` is an own property.
    crate::function::maybe_materialize_deferred_own(agent, object, key)?;
    if matches!(object.kind, crux::object::ObjectKind::ModuleNamespace(_)) {
        // [[GetOwnProperty]] reads the live binding: an uninitialized export
        // throws a ReferenceError (spec 9.4.6.4 step 4).
        return match object.get_own_property_key(key)? {
            Some(property) => {
                namespace_live_descriptor(agent, object, key, &property)?;
                Ok(true)
            }
            None => Ok(false),
        };
    }
    object.has_own_property_key(key)
}

/// Object.prototype.hasOwnProperty (spec 20.1.3.4): HasOwnProperty on the
/// ToObject'd receiver.
fn prototype_has_own_property(
    agent: &mut Agent,
    this: &Value,
    args: &[Value],
) -> Result<Value, JsError> {
    let key = crate::context::to_property_key(agent, &arg(args, 0))?;
    let object = to_object(agent, this)?;
    let obj = as_object(&object)
        .ok_or_else(|| JsError::new(ErrorKind::TypeError, "value is not an object".into()))?;
    let present = has_own_property(agent, &obj, &key)?;
    Ok(Value::Boolean(present))
}

/// Object.prototype.isPrototypeOf (spec 20.1.3.5): walk `candidate`'s
/// prototype chain for the receiver.
fn prototype_is_prototype_of(
    agent: &mut Agent,
    this: &Value,
    args: &[Value],
) -> Result<Value, JsError> {
    let candidate = arg(args, 0);
    let Some(candidate_obj) = crate::context::as_object(&candidate) else {
        return Ok(Value::Boolean(false));
    };
    let object = to_object(agent, this)?;
    let Some(this_obj) = crate::context::as_object(&object) else {
        return Ok(Value::Boolean(false));
    };
    let mut proto = candidate_obj.get_prototype_of()?;
    while let Some(p) = proto {
        if Handle::ptr_eq(p, this_obj) {
            return Ok(Value::Boolean(true));
        }
        proto = p.get_prototype_of()?;
    }
    Ok(Value::Boolean(false))
}

/// Object.prototype.propertyIsEnumerable (spec 20.1.3.8).
fn prototype_property_is_enumerable(
    agent: &mut Agent,
    this: &Value,
    args: &[Value],
) -> Result<Value, JsError> {
    let key = crate::context::to_property_key(agent, &arg(args, 0))?;
    let object = to_object(agent, this)?;
    let obj = as_object(&object)
        .ok_or_else(|| JsError::new(ErrorKind::TypeError, "value is not an object".into()))?;
    // A deferred namespace's [[GetOwnProperty]] triggers for
    // non-symbol-like keys (import-defer).
    crate::module::ensure_deferred_namespace_evaluation_key(agent, &obj, &key)?;
    let enumerable = match obj.get_own_property_key(&key)? {
        Some(prop) => {
            // A module namespace descriptor reads the live binding
            // (throwing on uninitialized exports, spec 9.4.6.4 step 4).
            let desc = namespace_live_descriptor(agent, &obj, &key, &prop)?;
            desc.enumerable.unwrap_or(false)
        }
        None => false,
    };
    Ok(Value::Boolean(enumerable))
}

/// Object.prototype.toLocaleString (spec 20.1.3.7): call `toString`.
fn prototype_to_locale_string(
    agent: &mut Agent,
    this: &Value,
    _args: &[Value],
) -> Result<Value, JsError> {
    let method =
        crate::context::get_property(agent, this, &JsString::from_utf8("toString"), *this)?;
    crate::function::call(agent, &method, *this, &[])
}

/// Object.create (spec 20.1.2.2): an ordinary object with the given
/// prototype, optionally with Properties defined.
fn object_create(agent: &mut Agent, args: &[Value]) -> Result<Value, JsError> {
    // A FUNCTION is an Object (`as_object` recovers its object part), so only
    // a non-object, non-null argument is the TypeError spec 20.1.2.2 step 2
    // asks for.
    let proto_value = arg(args, 0);
    let proto = if matches!(proto_value.kind(), ValueKind::Null) {
        None
    } else if let Some(obj) = as_object(&proto_value) {
        Some(obj)
    } else {
        return Err(JsError::new(
            ErrorKind::TypeError,
            "Object prototype may only be an Object or null".into(),
        ));
    };
    let obj = JsObject::ordinary_object_create(proto);
    let value = Value::Object(obj);
    // `value` is a Rust local across the properties define below.
    let mut roots = crux::heap::RootScope::new();
    roots.root_value(value);
    // spec 20.1.2.2 step 3: undefined Properties are skipped.
    if args.len() > 1 {
        let properties = arg(args, 1);
        if !matches!(properties.kind(), ValueKind::Undefined) {
            object_define_properties(agent, &value, &properties)?;
        }
    }
    Ok(value)
}

/// Object.defineProperty (spec 20.1.2.4).
fn object_define_property(agent: &mut Agent, args: &[Value]) -> Result<Value, JsError> {
    // spec 20.1.2.4 step 1: a primitive receiver throws (functions
    // are objects, so `as_object` accepts them).
    let receiver = arg(args, 0);
    let obj = as_object(&receiver).ok_or_else(|| {
        JsError::new(
            ErrorKind::TypeError,
            "Object.defineProperty called on non-object".into(),
        )
    })?;
    let key = crate::context::to_property_key(agent, &arg(args, 1))?;
    // A deferred namespace's [[DefineOwnProperty]] triggers its
    // module's evaluation for non-symbol-like keys (import-defer).
    crate::module::ensure_deferred_namespace_evaluation_key(agent, &obj, &key)?;
    crate::function::maybe_materialize_deferred_own(agent, &obj, &key)?;
    // A define ADDS an own property when the key is new, and a deferred
    // function must place it after its boilerplate.
    crate::function::ensure_deferred_before_structural(agent, &obj)?;
    let mut desc = crux::property::to_property_descriptor(&arg(args, 2))?;
    // ArraySetLength coerces an object [[Value]] twice (ToUint32 and
    // ToNumber, spec 10.4.2.4 steps 3-4) before the descriptor
    // validation; crux cannot invoke user valueOf, so both coercions
    // run here through the agent (their side effects are observable,
    // define-own-prop-length-coercion-order.js).
    if matches!(obj.kind, crux::object::ObjectKind::Array(_))
        && key == PropertyKey::from_utf8("length")
        && let Some(value) = &desc.value
        && matches!(value.kind(), ValueKind::Object(_) | ValueKind::Function(_))
    {
        let number = crate::context::to_number(agent, value)?;
        let _ = crate::context::to_number(agent, value)?;
        desc.value = Some(Value::Number(number));
    }
    if !obj.define_property_key(&key, &desc)? {
        return Err(JsError::new(
            ErrorKind::TypeError,
            format!(
                "Cannot define property {} on a non-extensible object",
                key.display_string()
            ),
        ));
    }
    Ok(receiver)
}

/// EnumerableOwnProperties (spec 7.3.26) for one own string key: `Some(value)`
/// when the key is still an enumerable own property, `None` when it is not.
///
/// The descriptor read and the value read are one operation for the shape that
/// dominates: an own **data** property of an ordinary object or an Array. Get
/// on that property cannot run user code and cannot consult the prototype
/// chain, so the descriptor's value IS the answer — which removes a second
/// full `[[Get]]` (proxy check, chain walk, getter dispatch) per key, the
/// reason `Object.entries` over a plain object cost 2.3 µs for six keys.
///
/// Every other shape keeps the general `get_property`: an accessor runs its
/// getter, and an exotic receiver's own descriptor is not its `[[Get]]` answer
/// (a module namespace's reads the live binding, a Proxy's the trap, a mapped
/// `arguments` index its parameter). A function with deferred boilerplate
/// cannot reach the fast path with an enumerable key: every structural
/// operation that adds one materializes the boilerplate first.
fn enumerable_own_value(
    agent: &mut Agent,
    object: &Value,
    obj: &Handle<crux::object::JsObject>,
    id: crux::AtomId,
) -> Result<Option<Value>, JsError> {
    let key = PropertyKey::String(id);
    // EnumerableOwnProperties re-reads each descriptor, so a getter for an
    // earlier key can hide a later one.
    let Some(property) = obj.get_own_property_key(&key)? else {
        return Ok(None);
    };
    if !property.enumerable {
        return Ok(None);
    }
    let plain = matches!(
        obj.kind,
        crux::object::ObjectKind::Ordinary | crux::object::ObjectKind::Array(_)
    );
    if plain && let crux::object::PropertyKind::Data { value, .. } = property.kind {
        return Ok(Some(value));
    }
    let text = crux::lookup(id);
    Ok(Some(crate::context::get_property(
        agent, object, &text, *object,
    )?))
}

/// Object.entries (spec 20.1.2.5): the enumerable string-keyed [key, value]
/// pairs as an array.
fn object_entries(agent: &mut Agent, args: &[Value]) -> Result<Value, JsError> {
    let object = to_object(agent, &arg(args, 0))?;
    let obj = as_object(&object)
        .ok_or_else(|| JsError::new(ErrorKind::TypeError, "value is not an object".into()))?;
    // The freshly-created pair objects accumulate in a local Vec; root each
    // as it is built (the next pair's creation allocates).
    let _stress = crate::ir::StressSuppress::new();
    let mut roots = crux::heap::RootScope::new();
    let mut entries = Vec::new();
    for key in crate::ir::own_keys_cached(agent, &obj)?.iter() {
        // EnumerableOwnProperties (spec 7.3.26): the descriptor's
        // enumerability is re-read for every key, so a getter hit for
        // an earlier key can hide a later key (getter-making-future-
        // key-nonenumerable.js).
        let PropertyKey::String(id) = key else {
            continue;
        };
        let Some(value) = enumerable_own_value(agent, &object, &obj, *id)? else {
            continue;
        };
        // CreateArrayFromList: one dense extend, not two per-element defines
        // (each pays the store's write barrier, length mirror and generation
        // bump — `slag-dense-arrays` 9). Nothing observes a fresh pair between
        // its creation and the fill, so the two are the same array.
        let pair = crate::builtins::array::array_from_values(
            agent,
            &[agent.atom_string_value(*id), value],
        )?;
        roots.root_value(pair);
        entries.push(pair);
    }
    array_of(agent, &entries)
}

/// Object.values (spec 20.1.2.24): the enumerable string-keyed values.
fn object_values(agent: &mut Agent, args: &[Value]) -> Result<Value, JsError> {
    let object = to_object(agent, &arg(args, 0))?;
    let obj = as_object(&object)
        .ok_or_else(|| JsError::new(ErrorKind::TypeError, "value is not an object".into()))?;
    let mut values = Vec::new();
    // The values (freshly-boxed for a primitive-string receiver) accumulate in
    // a local Vec; root each as it is read.
    let _stress = crate::ir::StressSuppress::new();
    let mut roots = crux::heap::RootScope::new();
    for key in crate::ir::own_keys_cached(agent, &obj)?.iter() {
        // EnumerableOwnProperties re-reads each descriptor, so a
        // getter for an earlier key can hide a later one.
        let PropertyKey::String(id) = key else {
            continue;
        };
        if let Some(value) = enumerable_own_value(agent, &object, &obj, *id)? {
            roots.root_value(value);
            values.push(value);
        }
    }
    array_of(agent, &values)
}

/// Object.keys (spec 20.1.2.18): the enumerable own string keys.
fn object_keys(agent: &mut Agent, args: &[Value]) -> Result<Value, JsError> {
    let object = to_object(agent, &arg(args, 0))?;
    // A plain object's key list is its property vector, so a generation-checked
    // cache can hand back the same key values and skip the enumeration and its
    // per-key string allocations (see `Agent::enumerable_key_values`).
    if let Some(obj) = as_object(&object)
        && let Some(keys) = agent.enumerable_key_values(&obj)
    {
        return array_of(agent, &keys);
    }
    let keys = enumerable_string_keys(agent, &object)?;
    array_of(agent, &keys)
}

/// Object.getOwnPropertyDescriptor (spec 20.1.2.8).
fn object_get_own_property_descriptor(agent: &mut Agent, args: &[Value]) -> Result<Value, JsError> {
    let object = to_object(agent, &arg(args, 0))?;
    let key = crate::context::to_property_key(agent, &arg(args, 1))?;
    own_property_descriptor(agent, &object, &key)
}

/// The own-property descriptor of `object` for `key`, as a plain descriptor
/// object, or `undefined` when the property is absent (spec 10.4.6.8).
///
/// `pub` so the bridge's `v8::Object::GetOwnPropertyDescriptor` answers through
/// the builtin's own path — the deferred-namespace trigger, the pending
/// `prototype` materialization, and the live-binding substitution a module
/// namespace's placeholder value needs — rather than a second spelling of them.
pub fn own_property_descriptor(
    agent: &mut Agent,
    object: &Value,
    key: &PropertyKey,
) -> Result<Value, JsError> {
    let obj = as_object(object)
        .ok_or_else(|| JsError::new(ErrorKind::TypeError, "value is not an object".into()))?;
    // A deferred namespace's [[GetOwnProperty]] triggers for
    // non-symbol-like keys (import-defer).
    crate::module::ensure_deferred_namespace_evaluation_key(agent, &obj, key)?;
    crate::function::maybe_materialize_deferred_own(agent, &obj, key)?;
    let Some(prop) = obj.get_own_property_key(key)? else {
        return Ok(Value::Undefined);
    };
    let desc = namespace_live_descriptor(agent, &obj, key, &prop)?;
    let realm = agent.current_realm()?;
    crux::property::from_property_descriptor(
        &desc,
        realm
            .intrinsics
            .get(OBJECT_PROTO)
            .and_then(|v| as_object(&v)),
    )
}

/// Object.getOwnPropertyDescriptors (spec 20.1.2.10).
fn object_get_own_property_descriptors(
    agent: &mut Agent,
    args: &[Value],
) -> Result<Value, JsError> {
    let object = to_object(agent, &arg(args, 0))?;
    // A primitive argument boxes to a fresh wrapper only this local names,
    // across the deferred-own materialization and the result's creation.
    let mut roots = crux::heap::RootScope::new();
    roots.root_value(object);
    let obj = as_object(&object)
        .ok_or_else(|| JsError::new(ErrorKind::TypeError, "value is not an object".into()))?;
    crate::function::materialize_deferred_own_value(agent, &arg(args, 0))?;
    let realm = agent.current_realm()?;
    let result = JsObject::ordinary_object_create(
        realm
            .intrinsics
            .get(OBJECT_PROTO)
            .and_then(|v| as_object(&v)),
    );
    // The result and each descriptor object are Rust locals across the next
    // descriptor build/define, which allocate.
    roots.root_box(result);
    for key in obj.own_property_keys()? {
        if let Some(prop) = obj.get_own_property_key(&key)? {
            let desc = crux::property::from_property_descriptor(
                &namespace_live_descriptor(agent, &obj, &key, &prop)?,
                realm
                    .intrinsics
                    .get(OBJECT_PROTO)
                    .and_then(|v| as_object(&v)),
            )?;
            roots.root_value(desc);
            result.create_data_property_key(&key, desc)?;
        }
    }
    Ok(Value::Object(result))
}

/// Object.hasOwn (spec 20.1.2.11).
fn object_has_own(agent: &mut Agent, args: &[Value]) -> Result<Value, JsError> {
    let object = to_object(agent, &arg(args, 0))?;
    let key = crate::context::to_property_key(agent, &arg(args, 1))?;
    let obj = as_object(&object)
        .ok_or_else(|| JsError::new(ErrorKind::TypeError, "value is not an object".into()))?;
    crate::function::maybe_materialize_deferred_own(agent, &obj, &key)?;
    let present = if matches!(obj.kind, crux::object::ObjectKind::ModuleNamespace(_)) {
        // The descriptor reads the live binding: an uninitialized
        // export throws a ReferenceError (spec 9.4.6.4 step 4).
        match obj.get_own_property_key(&key)? {
            Some(prop) => {
                namespace_live_descriptor(agent, &obj, &key, &prop)?;
                true
            }
            None => false,
        }
    } else {
        obj.has_own_property_key(&key)?
    };
    Ok(Value::Boolean(present))
}

/// Object.isExtensible (spec 20.1.2.15).
fn object_is_extensible(_agent: &mut Agent, args: &[Value]) -> Result<Value, JsError> {
    // spec 20.1.2.13 step 1: a non-object is trivially not extensible
    // (undefined/null included — no RequireObjectCoercible).
    let Some(obj) = as_object(&arg(args, 0)) else {
        return Ok(Value::Boolean(false));
    };
    Ok(Value::Boolean(obj.is_extensible()?))
}

/// Object.preventExtensions (spec 20.1.2.19).
fn object_prevent_extensions(agent: &mut Agent, args: &[Value]) -> Result<Value, JsError> {
    // spec 20.1.2.18 step 1: a non-object is returned unchanged.
    let value = arg(args, 0);
    let Some(obj) = as_object(&value) else {
        return Ok(value);
    };
    // A function's deferred own properties (the boilerplate and `prototype`)
    // must exist before it becomes non-extensible, or their later define fails
    // (the definition is a new own property `[[PreventExtensions]]` alone does
    // not create).
    crate::function::materialize_deferred_own_value(agent, &value)?;
    // spec step 4: a failed [[PreventExtensions]] (e.g. a proxy trap
    // returning false) is a TypeError.
    if !obj.prevent_extensions()? {
        return Err(JsError::new(
            ErrorKind::TypeError,
            "Cannot prevent extensions of the object".into(),
        ));
    }
    Ok(value)
}

/// Object.isFrozen (spec 20.1.2.14).
fn object_is_frozen(agent: &mut Agent, args: &[Value]) -> Result<Value, JsError> {
    Ok(Value::Boolean(test_integrity_level(
        agent,
        &arg(args, 0),
        true,
    )?))
}

/// Object.isSealed (spec 20.1.2.16).
fn object_is_sealed(agent: &mut Agent, args: &[Value]) -> Result<Value, JsError> {
    Ok(Value::Boolean(test_integrity_level(
        agent,
        &arg(args, 0),
        false,
    )?))
}

/// Construct `new Object(...)` (spec 20.1.1.1): same wrapping behaviour as
/// the call form, except a derived NewTarget builds an empty object with the
/// new target's prototype (subclass-object-arg.js).
pub fn dispatch_construct(
    agent: &mut Agent,
    callee: &Value,
    args: &[Value],
    new_target: &Value,
) -> Option<Result<Value, JsError>> {
    if is_intrinsic(agent, callee, OBJECT) {
        return Some(object_constructor(agent, callee, args, new_target));
    }
    None
}

/// Object(value) (spec 20.1.1.1): undefined/null make a fresh object,
/// otherwise ToObject; a derived NewTarget builds an empty object with the
/// new target's prototype and ignores the value.
fn object_constructor(
    agent: &mut Agent,
    callee: &Value,
    args: &[Value],
    new_target: &Value,
) -> Result<Value, JsError> {
    let realm = agent.current_realm()?;
    // spec step 1: NewTarget is neither undefined nor the active function —
    // OrdinaryCreateFromConstructor(NewTarget, "%Object.prototype%"). The
    // active function is %Object% itself, so any other new target (a derived
    // constructor or Reflect.construct's target) builds an empty object with
    // its own prototype and ignores the value argument. `object_constructor`
    // is only ever reached with `callee` = %Object% (the construct/call
    // dispatch arms match the intrinsic by identity) or the call-form
    // placeholder, so "new_target is %Object%" is exactly `callee ==
    // new_target` — no per-construct `intrinsics.get("%Object%")` lookup
    // (a JsString alloc + HashMap hit).
    let active = callee == new_target;
    if !matches!(new_target.kind(), ValueKind::Undefined) && !active {
        let proto = get_prototype_from_constructor(agent, new_target, OBJECT_PROTO)?;
        return Ok(Value::Object(JsObject::ordinary_object_create(Some(proto))));
    }
    match args.first() {
        None => {
            let proto = realm
                .intrinsics
                .object_prototype()
                .and_then(|v| as_object(&v));
            Ok(Value::Object(JsObject::ordinary_object_create(proto)))
        }
        Some(value) if value.is_undefined() || value.is_null() => {
            let proto = realm
                .intrinsics
                .object_prototype()
                .and_then(|v| as_object(&v));
            Ok(Value::Object(JsObject::ordinary_object_create(proto)))
        }
        Some(value) => to_object(agent, value),
    }
}

/// GetPrototypeFromConstructor (spec 10.1.14): `newTarget.prototype`, or the
/// default intrinsic prototype when it is not an object.
fn get_prototype_from_constructor(
    agent: &mut Agent,
    constructor: &Value,
    default_name: &str,
) -> Result<Handle<JsObject>, JsError> {
    let proto = get_property_key(
        agent,
        constructor,
        &PropertyKey::from_utf8("prototype"),
        *constructor,
    )?;
    match as_object(&proto) {
        Some(object) => Ok(object),
        None => {
            let default = crate::context::get_function_realm(agent, constructor)?
                .intrinsics
                .get(default_name)
                .and_then(|value| as_object(&value))
                .ok_or_else(|| {
                    JsError::new(
                        ErrorKind::TypeError,
                        format!("{default_name} is not defined"),
                    )
                })?;
            Ok(default)
        }
    }
}

fn get_prototype_of(agent: &mut Agent, value: &Value) -> Result<Value, JsError> {
    let object = to_object(agent, value)?;
    let obj = as_object(&object)
        .ok_or_else(|| JsError::new(ErrorKind::TypeError, "value is not an object".into()))?;
    match obj.get_prototype_of()? {
        Some(proto) => Ok(proto
            .function_value()
            .unwrap_or_else(|| Value::Object(proto))),
        None => Ok(Value::Null),
    }
}

fn set_prototype_of(
    _agent: &mut Agent,
    value: &Value,
    proto_value: &Value,
) -> Result<Value, JsError> {
    // spec 20.1.2.22 step 1: RequireObjectCoercible (undefined/null throw).
    if matches!(value.kind(), ValueKind::Undefined | ValueKind::Null) {
        return Err(JsError::new(
            ErrorKind::TypeError,
            "Cannot convert undefined or null to object".into(),
        ));
    }
    let proto = match proto_value.kind() {
        ValueKind::Object(obj) => Some(obj),
        ValueKind::Function(f) => Some(f.object_handle()),
        ValueKind::Null => None,
        _ => {
            return Err(JsError::new(
                ErrorKind::TypeError,
                "Object prototype may only be an Object or null".into(),
            ));
        }
    };
    // spec step 3: a non-object O is returned unchanged.
    let Some(obj) = as_object(value) else {
        return Ok(*value);
    };
    // No "same prototype" short-circuit: spec 20.1.2.22 calls
    // [[SetPrototypeOf]] unconditionally, so its trap side effects (a trap
    // that revokes the proxy, for instance) stay observable.
    if !obj.set_prototype_of(proto)? {
        return Err(JsError::new(
            ErrorKind::TypeError,
            "Cannot set prototype of a non-extensible object".into(),
        ));
    }
    Ok(*value)
}

/// Object.prototype.__proto__ setter (spec B.2.2.1.3): a silent no-op for
/// non-object receivers and non-object prototypes, throwing only when the
/// object's own [[SetPrototypeOf]] rejects the change.
fn proto_setter(this: &Value, proto_value: &Value) -> Result<Value, JsError> {
    // step 1: RequireObjectCoercible(this value).
    if matches!(this.kind(), ValueKind::Undefined | ValueKind::Null) {
        return Err(JsError::new(
            ErrorKind::TypeError,
            "Cannot convert undefined or null to object".into(),
        ));
    }
    // step 2: a prototype that is neither an Object nor null is ignored. A
    // FUNCTION is an Object — `as_object` recovers its object part — so
    // matching only `ValueKind::Object` here silently dropped it.
    let proto = if matches!(proto_value.kind(), ValueKind::Null) {
        None
    } else if let Some(obj) = as_object(proto_value) {
        Some(obj)
    } else {
        return Ok(Value::Undefined);
    };
    // step 3: a non-object receiver is ignored.
    let Some(obj) = as_object(this) else {
        return Ok(Value::Undefined);
    };
    // steps 4-5: [[SetPrototypeOf]] failure throws a TypeError.
    if !obj.set_prototype_of(proto)? {
        return Err(JsError::new(
            ErrorKind::TypeError,
            "Cannot set prototype of an immutable or non-extensible object".into(),
        ));
    }
    Ok(Value::Undefined)
}

/// Object.prototype.__defineGetter__/__defineSetter__ (spec B.2.2.2.1 /
/// B.2.2.3.1): define an enumerable, configurable accessor for `P`.
fn define_legacy_accessor(
    agent: &mut Agent,
    this: &Value,
    args: &[Value],
    getter: bool,
) -> Result<Value, JsError> {
    // step 1: ToObject(this value).
    let object = to_object(agent, this)?;
    let obj = as_object(&object)
        .ok_or_else(|| JsError::new(ErrorKind::TypeError, "value is not an object".into()))?;
    // step 2: the accessor must be callable, checked before ToPropertyKey.
    let accessor = arg(args, 1);
    if !crux::value::is_callable(&accessor) {
        return Err(JsError::new(
            ErrorKind::TypeError,
            if getter {
                "Getter must be a function".into()
            } else {
                "Setter must be a function".into()
            },
        ));
    }
    // steps 3-4: the descriptor and the property key.
    let key = crate::context::to_property_key(agent, &arg(args, 0))?;
    crate::function::maybe_materialize_deferred_own(agent, &obj, &key)?;
    let desc = if getter {
        PropertyDescriptor::accessor(Some(accessor), None)
    } else {
        PropertyDescriptor::accessor(None, Some(accessor))
    };
    // step 5: DefinePropertyOrThrow.
    if !obj.define_property_key(&key, &desc)? {
        return Err(JsError::new(
            ErrorKind::TypeError,
            format!(
                "Cannot define property {} on a non-extensible object",
                key.display_string()
            ),
        ));
    }
    Ok(Value::Undefined)
}

/// Object.prototype.__lookupGetter__/__lookupSetter__ (spec B.2.2.4.1 /
/// B.2.2.5.1): walk the prototype chain for the first accessor named `P` and
/// return its getter/setter (or undefined for a data property / miss).
fn lookup_legacy_accessor(
    agent: &mut Agent,
    this: &Value,
    key_value: &Value,
    getter: bool,
) -> Result<Value, JsError> {
    let object = to_object(agent, this)?;
    let mut obj = as_object(&object)
        .ok_or_else(|| JsError::new(ErrorKind::TypeError, "value is not an object".into()))?;
    let key = crate::context::to_property_key(agent, key_value)?;
    loop {
        let Some(property) = obj.get_own_property_key(&key)? else {
            // The chain walk dispatches through proxies, whose
            // [[GetPrototypeOf]] trap may throw.
            match obj.get_prototype_of()? {
                Some(next) => obj = next,
                None => return Ok(Value::Undefined),
            }
            continue;
        };
        if property.is_accessor() {
            let accessor = if getter {
                property.getter()
            } else {
                property.setter()
            };
            return Ok(accessor.unwrap_or(Value::Undefined));
        }
        return Ok(Value::Undefined);
    }
}

/// Object.groupBy (spec 20.1.2.9): GroupBy with ~property~ key coercion,
/// returned as an ordinary object with a null prototype whose own data
/// properties are the group arrays.
fn object_group_by(agent: &mut Agent, args: &[Value]) -> Result<Value, JsError> {
    let items = arg(args, 0);
    let callback = arg(args, 1);
    let groups = crate::builtins::keyed::group_by(agent, &items, &callback, |agent, key| {
        let key = crate::context::to_property_key(agent, &key)?;
        Ok(match key {
            PropertyKey::String(id) => Value::String(Handle::new(crux::string::lookup(id))),
            PropertyKey::Symbol(symbol) => Value::Symbol(symbol),
        })
    })?;
    // The collected groups are a local Vec once `group_by` returns; root every
    // key and element across the result-object build below.
    let _stress = crate::ir::StressSuppress::new();
    let mut roots = crux::heap::RootScope::new();
    for (key, elements) in &groups {
        roots.root_value(*key);
        roots.root_slice(elements);
    }
    // spec 20.1.2.9 steps 2-4: OrdinaryObjectCreate(null), then one
    // CreateDataPropertyOrThrow per group.
    let obj = JsObject::ordinary_object_create(None);
    roots.root_box(obj);
    for (key, elements) in groups {
        let array = crate::builtins::array::array_from_values(agent, &elements)?;
        roots.root_value(array);
        let key = match key.kind() {
            ValueKind::String(text) => PropertyKey::String(crux::intern(text.as_slice())),
            ValueKind::Symbol(symbol) => PropertyKey::Symbol(symbol),
            _ => continue,
        };
        obj.create_data_property_key(&key, array)?;
    }
    Ok(Value::Object(obj))
}

/// Object.assign (spec 20.1.2.1): copy the own enumerable properties of each
/// source onto the target, in source order.
///
/// A **function** is an object in both roles, so each end goes through the
/// engine's coercion rather than a `ValueKind::Object` match: a function target
/// takes the copies (its object part is where its properties live) and a
/// function source has its own enumerable properties copied. Matching the kind
/// directly made `Object.assign(function () {}, { tag: 7 })` throw "assign target
/// is not an object" — `to_object` answers `Value::Function` for a function —
/// and skipped a function source's properties entirely.
fn object_assign(agent: &mut Agent, args: &[Value]) -> Result<Value, JsError> {
    let target_value = to_object(agent, &arg(args, 0))?;
    // `target_value` is a Rust local across every copy below.
    let mut roots = crux::heap::RootScope::new();
    roots.root_value(target_value);
    // `to_object` answers an object for every input it does not throw on, so the
    // only way to reach the error is a `to_object` that changes shape.
    let target = as_object(&target_value).ok_or_else(|| {
        JsError::new(
            ErrorKind::TypeError,
            "assign target is not an object".into(),
        )
    })?;
    // A function target holds its own properties on its object part, so its
    // deferred boilerplate must be in place before anything is copied onto it
    // (the fresh-destination fast path below would otherwise adopt the source's
    // shape in place of it).
    crate::function::ensure_deferred_before_structural(agent, &target)?;
    // The snapshot fast path roots each copied value in the KeepDuringJob set
    // (a plain source's values are already rooted by the source, but a String
    // wrapper mints fresh char boxes); release the extra roots after the loop.
    let root_len = agent.roots.kept_during_job.borrow().len();
    for source_value in &args[1..] {
        if matches!(source_value.kind(), ValueKind::Null | ValueKind::Undefined) {
            continue;
        }
        let source_value = to_object(agent, source_value)?;
        roots.root_value(source_value);
        let Some(source) = as_object(&source_value) else {
            continue;
        };
        let keys = crate::ir::own_keys_cached(agent, &source)?;
        let ordinary_source = matches!(source.kind, crux::object::ObjectKind::Ordinary);
        // Fast path: a plain-data source into a fresh destination on the
        // realm's %Object.prototype% — `Object.assign({}, o)`, the spread
        // idiom. `[[Set]]` and `CreateDataProperty` agree here: the
        // destination has no own property to conflict with, and the only
        // accessor on %Object.prototype% is `__proto__`, which the key filter
        // excludes (assign uses [[Set]], unlike object spread's
        // CreateDataProperty). One shape lookup then covers every key.
        if ordinary_source
            && !keys.is_empty()
            && target_is_fresh_plain(&target, agent)
            && let Some(snapshot) = crate::expr::plain_data_snapshot(agent, &source, &keys)?
            && !snapshot.atoms().is_empty()
            && !snapshot
                .atoms()
                .iter()
                .any(|atom| *atom == crux::proto_atom())
            && target.adopt_fresh_data_properties(snapshot.atoms(), snapshot.values())
        {
            continue;
        }
        for key in keys.iter() {
            if let Some(prop) = source.get_own_property_key(key)?
                && prop.enumerable
            {
                // The receiver is the coerced source, so a getter sees the
                // function rather than its object part.
                let value =
                    crate::context::get_property_key(agent, &source_value, key, source_value)?;
                roots.root_value(value);
                target.set_key(key, value, true)?;
            }
        }
    }
    agent.roots.kept_during_job.borrow_mut().truncate(root_len);
    Ok(target_value)
}

/// Whether `target` is a fresh ordinary object on `null` or the realm's
/// `%Object.prototype%` — the destination shape `Object.assign`'s batch path
/// can copy into. `[[Set]]` would otherwise fire an inherited setter instead
/// of creating an own property.
fn target_is_fresh_plain(target: &crux::handle::Handle<JsObject>, agent: &Agent) -> bool {
    if !target.is_fresh_plain_object() {
        return false;
    }
    let object_prototype = agent
        .current_realm()
        .ok()
        .and_then(|realm| realm.intrinsics.object_prototype())
        .and_then(|value| as_object(&value));
    match (target.get_prototype_of().ok().flatten(), object_prototype) {
        (None, _) => true,
        (Some(prototype), Some(expected)) => prototype.id() == expected.id(),
        _ => false,
    }
}

/// Object.fromEntries (spec 20.1.2.7): walk an iterable of [key, value]
/// pairs and define each on a fresh object.
fn from_entries(agent: &mut Agent, iterable: &Value) -> Result<Value, JsError> {
    let iterator = crate::expr::get_iterator(agent, iterable)?;
    // Root the record immediately: the result object's creation below
    // allocates, and the iterator object is not otherwise reachable.
    let mut roots = crux::heap::RootScope::new();
    roots.root(&iterator);
    let realm = agent.current_realm()?;
    let proto = realm
        .intrinsics
        .get(OBJECT_PROTO)
        .and_then(|v| as_object(&v));
    let obj = JsObject::ordinary_object_create(proto);
    // The growing object is a Rust local across every step; each entry and its
    // key/value likewise across the reads and define.
    roots.root_box(obj);
    while let Some(entry) = crate::expr::iterator_step(agent, &iterator)? {
        roots.root_value(entry);
        // AddEntriesFromIterable (spec 10.1.4.3 step 4.d): a non-object
        // entry closes the iterator with a TypeError.
        if !matches!(entry.kind(), ValueKind::Object(_) | ValueKind::Function(_)) {
            let _ = crate::expr::iterator_close(agent, &iterator);
            return Err(JsError::new(
                ErrorKind::TypeError,
                "Object.fromEntries requires object entries".into(),
            ));
        }
        // IfAbruptCloseIterator around the key read, the value read, and
        // the key coercion.
        let key_value =
            match crate::context::get_property(agent, &entry, &JsString::from_utf8("0"), entry) {
                Ok(key) => key,
                Err(error) => {
                    let _ = crate::expr::iterator_close(agent, &iterator);
                    return Err(error);
                }
            };
        roots.root_value(key_value);
        let value =
            match crate::context::get_property(agent, &entry, &JsString::from_utf8("1"), entry) {
                Ok(value) => value,
                Err(error) => {
                    let _ = crate::expr::iterator_close(agent, &iterator);
                    return Err(error);
                }
            };
        roots.root_value(value);
        let key = match crate::context::to_property_key(agent, &key_value) {
            Ok(key) => key,
            Err(error) => {
                let _ = crate::expr::iterator_close(agent, &iterator);
                return Err(error);
            }
        };
        roots.root(&key);
        obj.define_property_key(&key, &PropertyDescriptor::data(value))?;
    }
    Ok(Value::Object(obj))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::evaluate;

    fn run(source: &str) -> Result<Value, JsError> {
        evaluate(source)
    }

    fn str(value: &str) -> Value {
        Value::String(Handle::new(JsString::from_utf8(value)))
    }

    /// `has_own_property` (the shared HasOwnProperty path the embedding ABI
    /// reuses) sees own but not inherited keys, a function's pending
    /// `prototype`, and a proxy's `getOwnPropertyDescriptor` trap.
    #[test]
    fn has_own_property_matches_the_own_key_rules() {
        let observed = run("function f() {}\
             var proto = { inherited: 1 };\
             var o = Object.create(proto); o.own = 2;\
             var proxy = new Proxy({}, { getOwnPropertyDescriptor: function (t, k) {\
                 return k === 'ghost' ? { value: 1, configurable: true } : undefined; } });\
             JSON.stringify([\
               Object.prototype.hasOwnProperty.call(o, 'own'),\
               Object.prototype.hasOwnProperty.call(o, 'inherited'),\
               Object.prototype.hasOwnProperty.call(f, 'prototype'),\
               Object.prototype.hasOwnProperty.call(proxy, 'ghost'),\
               Object.prototype.hasOwnProperty.call(proxy, 'missing')])")
        .unwrap();
        assert_eq!(observed, str("[true,false,true,true,false]"));
    }

    /// `Object.keys` serves a plain object's keys from a generation-checked
    /// cache, so every mutation that can change the list has to invalidate it,
    /// and every kind whose keys are not its stored property vector has to miss
    /// the cache entirely.
    #[test]
    fn object_keys_reflects_mutation_and_refuses_exotic_kinds() {
        let observed = run(
            "var o = { b: 1, 2: 2, a: 3, 10: 4 };\
             var first = Object.keys(o).join();\
             o.c = 5;\
             var added = Object.keys(o).join();\
             delete o.b;\
             var deleted = Object.keys(o).join();\
             Object.defineProperty(o, 'a', { enumerable: false });\
             var hidden = Object.keys(o).join();\
             Object.defineProperty(o, 'a', { enumerable: true });\
             var shown = Object.keys(o).join();\
             var proxy = Object.keys(new Proxy({ x: 1, y: 2 }, { ownKeys: function () { return ['y']; } })).join();\
             JSON.stringify([first, added, deleted, hidden, shown, proxy,\
               Object.keys('abc').join(), Object.keys([7, 8, 9]).join(),\
               Object.keys(new Int32Array(3)).join(), Object.keys(Object.create({ k: 1 })).join()])",
        )
        .unwrap();
        assert_eq!(
            observed,
            str(
                "[\"2,10,b,a\",\"2,10,b,a,c\",\"2,10,a,c\",\"2,10,c\",\"2,10,a,c\",\"y\",\"0,1,2\",\"0,1,2\",\"0,1,2\",\"\"]"
            )
        );
    }

    /// The own-key list `CopyDataProperties` / `Object.assign` / `Object.values`
    /// take is now cached per SHAPE, so a second object on the same map reuses
    /// the first one's list. Everything that is not a plain own enumerable
    /// string-or-symbol key has to keep behaving: inherited and non-enumerable
    /// properties are not copied, symbols are (for the copying consumers) and
    /// are not (for the string-key consumers), and a structural change between
    /// two copies is seen by the second.
    #[test]
    fn a_shape_cached_own_key_list_reflects_every_property_rule() {
        let observed = run(
            "var proto = { inherited: 1 };\
             var sym = Symbol('s');\
             var out = [];\
             for (var i = 0; i < 2; i++) {\
               var o = Object.create(proto);\
               o.a = i;\
               o.b = i + 1;\
               Object.defineProperty(o, 'hidden', { value: 9, enumerable: false });\
               o[sym] = i + 2;\
               var spread = { ...o };\
               out.push(Object.keys(spread).join(','));\
               out.push(spread[sym]);\
               out.push(spread.hidden);\
               out.push(spread.inherited);\
               out.push(Object.values(o).join(','));\
               out.push(Object.entries(o).length);\
               out.push(Object.assign({}, o)[sym]);\
             }\
             var m = { x: 1, y: 2 };\
             var firstRest = (function () { var { x, ...rest } = m; return Object.keys(rest).join(','); })();\
             delete m.y;\
             var secondRest = (function () { var { x, ...rest } = m; return Object.keys(rest).join(','); })();\
             JSON.stringify([out, firstRest, secondRest, Object.keys({ 2: 1, b: 2, 1: 3, a: 4 }).join()])",
        )
        .unwrap();
        assert_eq!(
            observed,
            str(
                "[[\"a,b\",2,null,null,\"0,1\",2,2,\"a,b\",3,null,null,\"1,2\",2,3],\"y\",\"\",\"1,2,b,a\"]"
            )
        );
    }

    /// `Object.keys` serves a plain object's key list from a cache keyed on the
    /// object's SHAPE too, so a fresh object on a known shape must get its own
    /// keys — not the previous object's — including the enumerability and
    /// index-order rules, and a function's non-enumerable own keys must not
    /// leak in.
    #[test]
    fn a_shape_cached_object_keys_list_serves_a_fresh_object() {
        let observed = run("var proto = { inherited: 1 };\
             var sym = Symbol('s');\
             var out = [];\
             for (var i = 0; i < 2; i++) {\
               var o = Object.create(proto);\
               o.a = i;\
               o.b = i + 1;\
               o[sym] = 1;\
               Object.defineProperty(o, 'hidden', { value: 1, enumerable: false });\
               out.push(Object.keys(o).join(','));\
             }\
             var p1 = { x: 1, y: 2 };\
             var p2 = { x: 3, y: 4 };\
             out.push(Object.keys(p1).join(','));\
             out.push(Object.keys(p2).join(','));\
             delete p2.y;\
             out.push(Object.keys(p2).join(','));\
             p1.z = 5;\
             out.push(Object.keys(p1).join(','));\
             function f1() {}\
             function f2() {}\
             f1.a = 1;\
             f2.a = 2;\
             out.push(Object.keys(f1).join(','));\
             out.push(Object.keys(f2).join(','));\
             out.push(Object.keys({ 2: 'a', b: 1, 1: 'c' }).join());\
             JSON.stringify(out)")
        .unwrap();
        assert_eq!(
            observed,
            str("[\"a,b\",\"a,b\",\"x,y\",\"x,y\",\"x\",\"x,y,z\",\"a\",\"a\",\"1,2,b\"]")
        );
    }

    #[test]
    fn constructor_makes_fresh_objects_and_boxes() {
        // `Object()` and `Object(null/undefined)` make fresh objects; an
        // existing object passes through unchanged.
        assert_eq!(
            run("Object() instanceof Object").unwrap(),
            Value::Boolean(true)
        );
        assert_eq!(
            run("Object(null) instanceof Object").unwrap(),
            Value::Boolean(true)
        );
        assert_eq!(
            run("Object({ x: 1 }) === Object({ x: 1 })").unwrap(),
            Value::Boolean(false)
        );
        assert_eq!(
            run("let o = {}; Object(o) === o").unwrap(),
            Value::Boolean(true)
        );
        // String boxing keeps the value reachable through the string object.
        assert_eq!(run("Object('abc').length").unwrap(), Value::Number(3.0));
    }

    #[test]
    fn object_literals_inherit_from_object_prototype() {
        assert_eq!(run("({}).toString()").unwrap(), str("[object Object]"));
        assert_eq!(
            run("({}).hasOwnProperty('x')").unwrap(),
            Value::Boolean(false)
        );
    }

    #[test]
    fn prototype_to_string_tags_primitives() {
        assert_eq!(
            run("Object.prototype.toString.call(null)").unwrap(),
            str("[object Null]")
        );
        assert_eq!(
            run("Object.prototype.toString.call(42)").unwrap(),
            str("[object Number]")
        );
        assert_eq!(
            run("Object.prototype.toString.call('s')").unwrap(),
            str("[object String]")
        );
        assert_eq!(
            run("Object.prototype.toString.call(true)").unwrap(),
            str("[object Boolean]")
        );
        assert_eq!(
            run("Object.prototype.toString.call(function () {})").unwrap(),
            str("[object Function]")
        );
        assert_eq!(
            run("Object.prototype.toString.call([])").unwrap(),
            str("[object Array]")
        );
    }

    #[test]
    fn keys_values_entries() {
        // Array.prototype methods arrive with Phase 12; inspect arrays by
        // index and length here.
        assert_eq!(
            run("Object.keys({ a: 1, b: 2 }).length").unwrap(),
            Value::Number(2.0)
        );
        assert_eq!(run("Object.keys({ a: 1, b: 2 })[1]").unwrap(), str("b"));
        assert_eq!(
            run("Object.values({ a: 1, b: 2 })[1]").unwrap(),
            Value::Number(2.0)
        );
        assert_eq!(
            run("Object.entries({ a: 1 })[0][0] + Object.entries({ a: 1 })[0][1]").unwrap(),
            str("a1")
        );
        // Non-enumerable and inherited properties are excluded.
        assert_eq!(
            run("Object.keys(Object.defineProperty({}, 'x', { value: 1, enumerable: false })).length")
                .unwrap(),
            Value::Number(0.0)
        );
    }

    #[test]
    fn values_and_entries_read_own_data_properties_and_run_accessors() {
        // The fast path answers an own data property from the descriptor it
        // already has; an accessor must still run, a non-enumerable property
        // must still be skipped, and a dense Array's elements are data
        // properties of the array itself.
        assert_eq!(
            run("Object.values({ a: 1, b: 2 }).join()").unwrap(),
            str("1,2")
        );
        assert_eq!(
            run("var calls = 0; var o = {}; \
                 Object.defineProperty(o, 'g', { enumerable: true, get: function () { calls++; return 7; } }); \
                 var v = Object.values(o)[0]; v + '|' + calls")
            .unwrap(),
            str("7|1")
        );
        assert_eq!(
            run(
                "var o = Object.defineProperty({ a: 1 }, 'h', { value: 2, enumerable: false }); \
                 Object.values(o).join()"
            )
            .unwrap(),
            str("1")
        );
        assert_eq!(
            run("Object.values([10, 20, 30]).join() + '|' + Object.entries([10, 20]).length")
                .unwrap(),
            str("10,20,30|2")
        );
        // A getter that hides a later key while an earlier one is read still
        // hides it: the descriptor is re-read per key.
        assert_eq!(
            run("var o = {}; \
                 Object.defineProperty(o, 'a', { enumerable: true, get: function () { \
                   Object.defineProperty(o, 'b', { value: 2, enumerable: false }); return 1; } }); \
                 o.b = 2; \
                 Object.values(o).join()")
            .unwrap(),
            str("1")
        );
        // An Arguments object's mapped index reflects its parameter.
        assert_eq!(
            run("(function (x) { x = 5; return Object.values(arguments).join(); })(1)").unwrap(),
            str("5")
        );
    }

    #[test]
    fn keys_and_entries_preserve_lone_surrogate_keys() {
        // Object.keys/entries box the interned key string directly rather
        // than a lossy UTF-8 round-trip, which would replace an unpaired
        // surrogate with U+FFFD: a lone-surrogate computed key must survive.
        assert_eq!(
            run("var k = '\\ud800'; var o = {}; o[k] = 1; \
                 Object.keys(o)[0] === k")
            .unwrap(),
            Value::Boolean(true)
        );
        assert_eq!(
            run("var k = '\\ud800'; var o = {}; o[k] = 1; \
                 Object.entries(o)[0][0] === k && Object.entries(o)[0][1] === 1")
            .unwrap(),
            Value::Boolean(true)
        );
        assert_eq!(
            run("var k = '\\ud800'; var o = {}; o[k] = 1; \
                 Object.keys(o)[0].charCodeAt(0)")
            .unwrap(),
            Value::Number(0xD800 as f64)
        );
    }

    #[test]
    fn get_own_property_operations() {
        assert_eq!(
            run("let o = { a: 1 }; \
                 let d = Object.getOwnPropertyDescriptor(o, 'a'); \
                 d.value + '|' + d.writable + '|' + d.enumerable + '|' + d.configurable")
            .unwrap(),
            str("1|true|true|true")
        );
        assert_eq!(
            run("Object.getOwnPropertyDescriptor({}, 'missing')").unwrap(),
            Value::Undefined
        );
        assert_eq!(
            run("Object.getOwnPropertyNames({ a: 1 }).length").unwrap(),
            Value::Number(1.0)
        );
        assert_eq!(
            run("Object.getOwnPropertySymbols({}).length").unwrap(),
            Value::Number(0.0)
        );
        assert_eq!(
            run("Object.hasOwn({ a: 1 }, 'a')").unwrap(),
            Value::Boolean(true)
        );
        assert_eq!(
            run("Object.hasOwn({}, 'toString')").unwrap(),
            Value::Boolean(false)
        );
    }

    #[test]
    fn define_property_and_define_properties() {
        assert_eq!(
            run("let o = {}; \
                 Object.defineProperty(o, 'x', { value: 9, writable: false }); \
                 o.x + '|' + o.hasOwnProperty('x')")
            .unwrap(),
            str("9|true")
        );
        assert_eq!(
            run("let o = {}; \
                 Object.defineProperties(o, { a: { value: 1 }, b: { value: 2 } }); \
                 o.a + o.b")
            .unwrap(),
            Value::Number(3.0)
        );
        // A non-writable property rejects writes in strict code.
        assert!(run("'use strict'; let o = {}; Object.defineProperty(o, 'x', { value: 1, writable: false }); o.x = 2").is_err());
    }

    #[test]
    fn dense_array_length_redefine_with_configurable_true_throws() {
        // The dense ArraySlots representation must not let a length redefine
        // bypass the non-configurable length invariant (spec 10.4.2.4 step 8
        // is OrdinaryDefineOwnProperty; test262
        // redefine-length-with-various-values-and-configurable-true.js).
        assert!(
            run("let a = [1]; Object.defineProperty(a, 'length', { configurable: true })").is_err()
        );
        assert!(
            run(
                "let a = [1]; Object.defineProperty(a, 'length', { value: 1, configurable: true })"
            )
            .is_err()
        );
        assert!(
            run(
                "let a = [1]; Object.defineProperty(a, 'length', { value: 2, configurable: true })"
            )
            .is_err()
        );
        assert!(
            run(
                "let a = [1]; Object.defineProperty(a, 'length', { value: 0, configurable: true })"
            )
            .is_err()
        );
        // The compatible fast paths still work (value-only grows).
        assert_eq!(
            run("let a = [1]; a.length = 3; a.length").unwrap(),
            Value::Number(3.0)
        );
    }

    #[test]
    fn create_and_prototypes() {
        assert_eq!(
            run("let proto = { greet: function () { return 'hi'; } }; \
                 let o = Object.create(proto); \
                 o.greet() + '|' + (Object.getPrototypeOf(o) === proto)")
            .unwrap(),
            str("hi|true")
        );
        assert_eq!(
            run("Object.getPrototypeOf({}) === Object.prototype").unwrap(),
            Value::Boolean(true)
        );
        assert_eq!(
            run("let o = Object.create(null); Object.getPrototypeOf(o) === null").unwrap(),
            Value::Boolean(true)
        );
    }

    #[test]
    fn assign_copies_enumerable_properties() {
        assert_eq!(
            run("let t = { a: 0 }; Object.assign(t, { a: 1, b: 2 }); t.a + ',' + t.b").unwrap(),
            str("1,2")
        );
        assert_eq!(
            run("let t = { a: 0 }; Object.assign(t, null, { b: 3 }); t.a + t.b").unwrap(),
            Value::Number(3.0)
        );
    }

    /// A function is an object in **both** roles: as a target it takes the copies
    /// and the answer is the function itself, and as a source its own enumerable
    /// properties are copied. Matching `ValueKind::Object` directly made the first
    /// role throw "assign target is not an object" (`to_object` answers
    /// `Value::Function` for a function) and skipped the second's properties.
    #[test]
    fn assign_treats_a_function_as_an_object() {
        assert_eq!(
            run("let f = function () {}; Object.assign(f, { a: 1, b: 2 }); f.a + ',' + f.b")
                .unwrap(),
            str("1,2")
        );
        assert_eq!(
            run("let f = function () {}; Object.assign(f, { a: 1 }) === f").unwrap(),
            Value::Boolean(true)
        );
        assert_eq!(
            run("let s = function () {}; s.tag = 7; Object.assign({}, s).tag").unwrap(),
            Value::Number(7.0)
        );
        // Only the *enumerable* own properties of a function source travel: its
        // `name`/`length`/`prototype` are non-enumerable.
        assert_eq!(
            run("let s = function () {}; Object.assign({}, s).name").unwrap(),
            Value::Undefined
        );
    }

    #[test]
    fn object_is_uses_same_value() {
        assert_eq!(run("Object.is(1, 1)").unwrap(), Value::Boolean(true));
        assert_eq!(run("Object.is(0, -0)").unwrap(), Value::Boolean(false));
        assert_eq!(run("Object.is(NaN, NaN)").unwrap(), Value::Boolean(true));
        assert_eq!(run("Object.is('a', 'a')").unwrap(), Value::Boolean(true));
    }

    #[test]
    fn integrity_levels() {
        assert_eq!(
            run("Object.isExtensible({})").unwrap(),
            Value::Boolean(true)
        );
        assert_eq!(
            run("let o = {}; Object.preventExtensions(o); Object.isExtensible(o)").unwrap(),
            Value::Boolean(false)
        );
        assert_eq!(
            run("let o = { a: 1 }; Object.freeze(o); Object.isFrozen(o) && !Object.isSealed(o)")
                .unwrap(),
            Value::Boolean(false)
        );
        assert_eq!(
            run("let o = { a: 1 }; Object.freeze(o); Object.isSealed(o)").unwrap(),
            Value::Boolean(true)
        );
        assert_eq!(
            run("let o = { a: 1 }; Object.seal(o); Object.isSealed(o) && !Object.isFrozen(o)")
                .unwrap(),
            Value::Boolean(true)
        );
    }

    #[test]
    fn prototype_methods() {
        assert_eq!(
            run("({ x: 1 }).hasOwnProperty('x')").unwrap(),
            Value::Boolean(true)
        );
        assert_eq!(
            run("({ x: 1 }).propertyIsEnumerable('x')").unwrap(),
            Value::Boolean(true)
        );
        assert_eq!(
            run(
                "let p = { a: 1 }; let o = Object.create(p); p.isPrototypeOf(o) && !o.isPrototypeOf(p)"
            )
            .unwrap(),
            Value::Boolean(true)
        );
        assert_eq!(
            run("({}).toLocaleString()").unwrap(),
            str("[object Object]")
        );
        // The __proto__ accessor reads and sets the prototype.
        assert_eq!(
            run("({}).__proto__ === Object.prototype").unwrap(),
            Value::Boolean(true)
        );
        assert_eq!(
            run("let o = {}; o.__proto__ = null; Object.getPrototypeOf(o) === null").unwrap(),
            Value::Boolean(true)
        );
    }

    #[test]
    fn from_entries_builds_an_object() {
        let mut agent = Agent::new();
        agent.initialize_host_defined_realm().unwrap();
        let pairs = [("a", 1.0), ("b", 2.0)];
        let index = std::cell::Cell::new(0);
        let next = Function::create_builtin(
            Some(JsString::from_utf8("next")),
            0,
            Box::new(move |_, _, _| {
                let i = index.get();
                let result = JsObject::ordinary_object_create(None);
                if i < pairs.len() {
                    index.set(i + 1);
                    let pair = JsObject::array_create(None, 2.0)?;
                    pair.create_data_property(&JsString::from_utf8("0"), str(pairs[i].0))?;
                    pair.create_data_property(
                        &JsString::from_utf8("1"),
                        Value::Number(pairs[i].1),
                    )?;
                    result
                        .create_data_property(&JsString::from_utf8("value"), Value::Object(pair))?;
                    result.create_data_property(
                        &JsString::from_utf8("done"),
                        Value::Boolean(false),
                    )?;
                } else {
                    result
                        .create_data_property(&JsString::from_utf8("done"), Value::Boolean(true))?;
                }
                Ok(Value::Object(result))
            }),
            None,
            None,
        )
        .unwrap();
        let iterator = JsObject::ordinary_object_create(None);
        iterator
            .create_data_property(&JsString::from_utf8("next"), Value::Function(next))
            .unwrap();
        let iterable = JsObject::ordinary_object_create(None);
        let iterator_for_method = iterator;
        iterable
            .define_property_key(
                &PropertyKey::Symbol(crux::symbol::well_known("iterator")),
                &crux::property::PropertyDescriptor::data(Value::Function(
                    Function::create_builtin(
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
        let global = agent.running_context().unwrap().realm.global_object;
        global
            .create_data_property(&JsString::from_utf8("iter"), Value::Object(iterable))
            .unwrap();
        assert_eq!(
            agent
                .run_script("let o = Object.fromEntries(iter); o.a + ',' + o.b")
                .unwrap(),
            str("1,2")
        );
    }

    #[test]
    fn is_extensible_and_prevent_extensions_accept_primitives() {
        // spec 20.1.2.13/20.1.2.18: non-objects are trivially not
        // extensible (isExtensible → false) and pass through unchanged.
        assert_eq!(
            run("Object.isExtensible(undefined)").unwrap(),
            Value::Boolean(false)
        );
        assert_eq!(
            run("Object.isExtensible(true)").unwrap(),
            Value::Boolean(false)
        );
        assert_eq!(
            run("Object.preventExtensions(undefined)").unwrap(),
            Value::Undefined
        );
        assert_eq!(
            run("Object.preventExtensions('s') === 's'").unwrap(),
            Value::Boolean(true)
        );
        assert_eq!(
            run("Object.isExtensible(Object.preventExtensions({}))").unwrap(),
            Value::Boolean(false)
        );
    }

    #[test]
    fn set_prototype_of_returns_primitives_unchanged() {
        // spec 20.1.2.22 step 3: a non-object O is returned unchanged (no
        // boxing), while undefined/null still throw.
        assert_eq!(
            run("Object.setPrototypeOf(true, null) === true").unwrap(),
            Value::Boolean(true)
        );
        assert_eq!(
            run("Object.setPrototypeOf('s', null) === 's'").unwrap(),
            Value::Boolean(true)
        );
        assert!(matches!(
            run("Object.setPrototypeOf(undefined, null)"),
            Err(e) if e.kind == ErrorKind::TypeError
        ));
        assert!(matches!(
            run("Object.setPrototypeOf({}, 1)"),
            Err(e) if e.kind == ErrorKind::TypeError
        ));
        assert_eq!(
            run("Object.getPrototypeOf(Object.setPrototypeOf({}, null)) === null").unwrap(),
            Value::Boolean(true)
        );
    }

    #[test]
    fn assign_to_non_extensible_target_throws() {
        // OrdinarySetWithOwnDescriptor 3.e.ii: creating a property on a
        // non-extensible target with Throw true is a TypeError.
        assert!(matches!(
            run(concat!(
                "(function(){\n",
                "  var t = Object.preventExtensions({ foo: 1 });\n",
                "  Object.assign(t, { get bar() {} });\n",
                "})()",
            )),
            Err(e) if e.kind == ErrorKind::TypeError
        ));
        assert!(matches!(
            run(concat!(
                "(function(){\n",
                "  var t = {};\n",
                "  Object.preventExtensions(t);\n",
                "  Object.assign(t, { [Symbol()]: 1 });\n",
                "})()",
            )),
            Err(e) if e.kind == ErrorKind::TypeError
        ));
    }

    #[test]
    fn entries_values_recheck_enumerability_per_key() {
        // EnumerableOwnProperties re-reads each descriptor, so a getter for
        // an earlier key can hide a later one mid-iteration.
        assert_eq!(
            run(concat!(
                "(function(){\n",
                "  var o = {\n",
                "    a: 'A',\n",
                "    get b() { Object.defineProperty(this, 'c', { enumerable: false }); return 'B'; },\n",
                "    c: 'C'\n",
                "  };\n",
                "  var entries = Object.entries(o);\n",
                "  return entries.length + '|' + entries[0][0] + entries[0][1] + '|' + entries[1][0] + entries[1][1];\n",
                "})()",
            ))
            .unwrap(),
            str("2|aA|bB")
        );
        assert_eq!(
            run(concat!(
                "(function(){\n",
                "  var o = {\n",
                "    a: 'A',\n",
                "    get b() { delete this.c; return 'B'; },\n",
                "    c: 'C'\n",
                "  };\n",
                "  return Object.values(o).length;\n",
                "})()",
            ))
            .unwrap(),
            Value::Number(2.0)
        );
    }

    #[test]
    fn object_constructor_respects_derived_new_target() {
        // spec 20.1.1.1 step 1: a derived new target builds an empty object
        // with its own prototype, ignoring the value argument.
        assert_eq!(
            run(concat!(
                "(function(){\n",
                "  class O extends Object {}\n",
                "  var o1 = new O({ a: 1 });\n",
                "  var o2 = Reflect.construct(Object, [{ b: 2 }], O);\n",
                "  return (o1.a === undefined) + '|' + (o2.b === undefined) + '|' +\n",
                "    (Object.getPrototypeOf(o1) === O.prototype) + '|' +\n",
                "    (Object.getPrototypeOf(o2) === O.prototype);\n",
                "})()",
            ))
            .unwrap(),
            str("true|true|true|true")
        );
        // A direct new target (Object itself) still boxes the value.
        assert_eq!(
            run("new Object(5) instanceof Number").unwrap(),
            Value::Boolean(true)
        );
    }
}
