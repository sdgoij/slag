//! WeakRef and FinalizationRegistry (spec 26.1, 26.2): the full API surface
//! with documented no-GC semantics — without a collector (PLAN §4.3),
//! WeakRef targets never die (so `deref()` always returns the target) and
//! FinalizationRegistry cells never clear, so `HostEnqueueFinalizationRegistryCleanupJob`
//! never fires. Bodies are placeholders; `runtime::function::call`/`construct`
//! dispatch by intrinsic identity (the %eval% pattern).

use std::cell::RefCell;
use std::rc::Rc;

use crux::error::{ErrorKind, JsError};
use crux::function::{Function, NativeFn};
use crux::handle::Handle;
use crux::heap::{GcAny, Trace};
use crux::object::JsObject;
use crux::ops::same_value;
use crux::property::{PropertyDescriptor, PropertyKey};
use crux::string::JsString;
use crux::value::{Value, ValueKind, is_callable};

use crate::agent::{Agent, preserve_weak_target};
use crate::context::as_object;
use crate::realm::Realm;

const WEAK_REF: &str = "%WeakRef%";
const WEAK_REF_PROTO: &str = "%WeakRef.prototype%";
const WEAK_REF_DEREF: &str = "%WeakRef.prototype.deref%";
const FINALIZATION_REGISTRY: &str = "%FinalizationRegistry%";
const FINALIZATION_REGISTRY_PROTO: &str = "%FinalizationRegistry.prototype%";
const FR_REGISTER: &str = "%FinalizationRegistry.prototype.register%";
const FR_UNREGISTER: &str = "%FinalizationRegistry.prototype.unregister%";

/// One FinalizationRegistry cell (spec 26.2.1.2): the weakly-held target's
/// identity, the held value, and the optional unregister token. Targets and
/// tokens are objects, functions, or symbols (symbols-as-weakmap-keys), so
/// they are stored by value and compared with SameValue.
#[derive(Debug, Clone)]
pub struct FrCell {
    pub target: Value,
    pub held_value: Value,
    pub unregister_token: Option<Value>,
}

/// [[Cells]] and [[CleanupCallback]] of a FinalizationRegistry instance.
#[derive(Debug)]
pub struct FinalizationData {
    pub callback: Value,
    pub cells: Vec<FrCell>,
}

impl Trace for FrCell {
    fn trace(&self, visit: &mut dyn FnMut(GcAny)) {
        self.target.trace(visit);
        self.held_value.trace(visit);
        self.unregister_token.trace(visit);
    }
}

impl Trace for FinalizationData {
    fn trace(&self, visit: &mut dyn FnMut(GcAny)) {
        self.callback.trace(visit);
        self.cells.trace(visit);
    }
}

fn placeholder(name: &'static str) -> NativeFn {
    Box::new(move |_, _, _| {
        Err(JsError::new(
            ErrorKind::TypeError,
            format!("{name} must be called through the agent"),
        ))
    })
}

/// Validates a weakly-holdable value: an object, a function, or a symbol
/// without a global-registry entry (spec 26.1.1 with symbols-as-weakmap-keys;
/// `Symbol.for` symbols lack language identity and are rejected).
fn weakly_holdable(agent: &Agent, value: &Value) -> Result<(), JsError> {
    if crate::builtins::keyed::can_be_held_weakly(agent, value) {
        Ok(())
    } else {
        Err(JsError::new(
            ErrorKind::TypeError,
            "WeakRef and FinalizationRegistry targets must be objects or symbols".into(),
        ))
    }
}

/// Install WeakRef and FinalizationRegistry (spec 26.1, 26.2) during
/// SetDefaultGlobalBindings.
pub fn install(realm: &Handle<Realm>) -> Result<(), JsError> {
    let mut roots = crux::heap::RootScope::new();
    let object_proto = realm
        .intrinsics
        .get("%Object.prototype%")
        .and_then(|value| as_object(&value));

    // %WeakRef% (26.1.1) and %WeakRef.prototype% (26.1.3).
    let weak_ref_proto = JsObject::ordinary_object_create(object_proto);
    roots.root_box(weak_ref_proto);
    let weak_ref_proto_value = Value::Object(weak_ref_proto);
    let weak_ref_ctor = Function::create_builtin(
        Some(JsString::from_utf8("WeakRef")),
        1,
        Box::new(placeholder("WeakRef")),
        Some(Box::new(placeholder("WeakRef"))),
        None,
    )?;
    roots.root_box(weak_ref_ctor);
    let weak_ref_ctor_value = Value::Function(weak_ref_ctor);
    realm.intrinsics.define(WEAK_REF, weak_ref_ctor_value);
    realm
        .intrinsics
        .define(WEAK_REF_PROTO, weak_ref_proto_value);
    weak_ref_ctor.define_property(
        &JsString::from_utf8("prototype"),
        &PropertyDescriptor {
            value: Some(weak_ref_proto_value),
            writable: Some(false),
            get: None,
            set: None,
            enumerable: Some(false),
            configurable: Some(false),
        },
    )?;
    weak_ref_proto.define_property(
        &JsString::from_utf8("constructor"),
        &PropertyDescriptor {
            value: Some(weak_ref_ctor_value),
            writable: Some(true),
            get: None,
            set: None,
            enumerable: Some(false),
            configurable: Some(true),
        },
    )?;
    let deref = Function::create_builtin(
        Some(JsString::from_utf8("deref")),
        0,
        Box::new(placeholder("WeakRef.prototype.deref")),
        None,
        None,
    )?;
    roots.root_box(deref);
    realm
        .intrinsics
        .define(WEAK_REF_DEREF, Value::Function(deref));
    weak_ref_proto.define_property(
        &JsString::from_utf8("deref"),
        &PropertyDescriptor {
            value: Some(Value::Function(deref)),
            writable: Some(true),
            get: None,
            set: None,
            enumerable: Some(false),
            configurable: Some(true),
        },
    )?;
    weak_ref_proto.define_property_key(
        &PropertyKey::Symbol(crux::symbol::well_known("toStringTag")),
        &PropertyDescriptor {
            value: Some(Value::String(Handle::new(JsString::from_utf8("WeakRef")))),
            writable: Some(false),
            get: None,
            set: None,
            enumerable: Some(false),
            configurable: Some(true),
        },
    )?;

    // %FinalizationRegistry% (26.2.1) and %FinalizationRegistry.prototype%
    // (26.2.3).
    let fr_proto = JsObject::ordinary_object_create(object_proto);
    roots.root_box(fr_proto);
    let fr_proto_value = Value::Object(fr_proto);
    let fr_ctor = Function::create_builtin(
        Some(JsString::from_utf8("FinalizationRegistry")),
        1,
        Box::new(placeholder("FinalizationRegistry")),
        Some(Box::new(placeholder("FinalizationRegistry"))),
        None,
    )?;
    roots.root_box(fr_ctor);
    let fr_ctor_value = Value::Function(fr_ctor);
    realm
        .intrinsics
        .define(FINALIZATION_REGISTRY, fr_ctor_value);
    realm
        .intrinsics
        .define(FINALIZATION_REGISTRY_PROTO, fr_proto_value);
    fr_ctor.define_property(
        &JsString::from_utf8("prototype"),
        &PropertyDescriptor {
            value: Some(fr_proto_value),
            writable: Some(false),
            get: None,
            set: None,
            enumerable: Some(false),
            configurable: Some(false),
        },
    )?;
    fr_proto.define_property(
        &JsString::from_utf8("constructor"),
        &PropertyDescriptor {
            value: Some(fr_ctor_value),
            writable: Some(true),
            get: None,
            set: None,
            enumerable: Some(false),
            configurable: Some(true),
        },
    )?;
    for (name, length, key) in [
        ("register", 2, FR_REGISTER),
        ("unregister", 1, FR_UNREGISTER),
    ] {
        let method = Function::create_builtin(
            Some(JsString::from_utf8(name)),
            length,
            Box::new(placeholder(key)),
            None,
            None,
        )?;
        roots.root_box(method);
        realm.intrinsics.define(key, Value::Function(method));
        fr_proto.define_property(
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
    fr_proto.define_property_key(
        &PropertyKey::Symbol(crux::symbol::well_known("toStringTag")),
        &PropertyDescriptor {
            value: Some(Value::String(Handle::new(JsString::from_utf8(
                "FinalizationRegistry",
            )))),
            writable: Some(false),
            get: None,
            set: None,
            enumerable: Some(false),
            configurable: Some(true),
        },
    )?;

    for (name, value) in [
        ("WeakRef", weak_ref_ctor_value),
        ("FinalizationRegistry", fr_ctor_value),
    ] {
        realm.global_object.define_property_or_throw(
            &JsString::from_utf8(name),
            &PropertyDescriptor {
                value: Some(value),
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

/// GetPrototypeFromConstructor (spec 10.1.14): `newTarget.prototype`.
fn instance_proto(
    agent: &mut Agent,
    new_target: &Value,
    intrinsic: &str,
) -> Result<Handle<JsObject>, JsError> {
    // GetPrototypeFromConstructor (spec 10.2.4): newTarget.prototype when it
    // is an object, else the realm's intrinsic (newtarget-prototype-is-not-
    // object.js passes undefined/null/primitives as the prototype).
    let proto = crate::context::get_property(
        agent,
        new_target,
        &JsString::from_utf8("prototype"),
        *new_target,
    )?;
    match as_object(&proto) {
        Some(object) => Ok(object),
        None => crate::context::get_function_realm(agent, new_target)?
            .intrinsics
            .get(intrinsic)
            .and_then(|value| as_object(&value))
            .ok_or_else(|| {
                JsError::new(ErrorKind::TypeError, format!("{intrinsic} is not defined"))
            }),
    }
}

pub fn dispatch_call(
    agent: &mut Agent,
    callee: &Value,
    this: &Value,
    args: &[Value],
) -> Option<Result<Value, JsError>> {
    let realm = agent.current_realm().ok()?;
    let intrinsics = &realm.intrinsics;
    // Both constructors reject bare calls (spec 26.1.1.1 / 26.2.1.1).
    if intrinsics.get(WEAK_REF).as_ref() == Some(callee)
        || intrinsics.get(FINALIZATION_REGISTRY).as_ref() == Some(callee)
    {
        return Some(Err(JsError::new(
            ErrorKind::TypeError,
            "must be called with new".into(),
        )));
    }
    if intrinsics.get(WEAK_REF_DEREF).as_ref() == Some(callee) {
        return Some((|| {
            // spec 26.1.3.2: a TypeError unless `this` has a [[Target]] slot.
            let ValueKind::Object(obj) = this.kind() else {
                return Err(JsError::new(
                    ErrorKind::TypeError,
                    "WeakRef.prototype.deref requires a WeakRef".into(),
                ));
            };
            let target = agent
                .roots
                .weak_ref_targets
                .borrow()
                .get(&obj.id())
                .cloned()
                .ok_or_else(|| {
                    JsError::new(
                        ErrorKind::TypeError,
                        "WeakRef.prototype.deref requires a WeakRef".into(),
                    )
                })?;
            // GC-4 KeepDuringJob: the returned target stays alive until the
            // end of the current job (spec 26.1.1) — a deref result that is
            // discarded immediately must still keep its target through a
            // same-job `$262.gc()`.
            if crate::agent::value_box_addr(&target).is_some() {
                agent.roots.kept_during_job.borrow_mut().push(target);
            }
            Ok(target)
        })());
    }
    if intrinsics.get(FR_REGISTER).as_ref() == Some(callee) {
        return Some(finalization_register(agent, this, args));
    }
    if intrinsics.get(FR_UNREGISTER).as_ref() == Some(callee) {
        return Some(finalization_unregister(agent, this, args));
    }
    None
}

pub fn dispatch_construct(
    agent: &mut Agent,
    callee: &Value,
    args: &[Value],
    new_target: &Value,
) -> Option<Result<Value, JsError>> {
    let realm = agent.current_realm().ok()?;
    let intrinsics = &realm.intrinsics;
    if intrinsics.get(WEAK_REF).as_ref() == Some(callee) {
        return Some((|| {
            let target = args.first().cloned().unwrap_or(Value::Undefined);
            weakly_holdable(agent, &target)?;
            preserve_weak_target(&target);
            let proto = instance_proto(agent, new_target, WEAK_REF_PROTO)?;
            let object = JsObject::ordinary_object_create(Some(proto));
            agent
                .roots
                .weak_ref_targets
                .borrow_mut()
                .insert(object.id(), target);
            Ok(Value::Object(object))
        })());
    }
    if intrinsics.get(FINALIZATION_REGISTRY).as_ref() == Some(callee) {
        return Some((|| {
            let callback = args.first().cloned().unwrap_or(Value::Undefined);
            if !is_callable(&callback) {
                return Err(JsError::new(
                    ErrorKind::TypeError,
                    "FinalizationRegistry requires a callable callback".into(),
                ));
            }
            let proto = instance_proto(agent, new_target, FINALIZATION_REGISTRY_PROTO)?;
            let object = JsObject::ordinary_object_create(Some(proto));
            agent.roots.finalization_registries.borrow_mut().insert(
                object.id(),
                Rc::new(RefCell::new(FinalizationData {
                    callback,
                    cells: Vec::new(),
                })),
            );
            Ok(Value::Object(object))
        })());
    }
    None
}

/// FinalizationRegistry.prototype.register (spec 26.2.3.2).
fn finalization_register(
    agent: &mut Agent,
    this: &Value,
    args: &[Value],
) -> Result<Value, JsError> {
    let ValueKind::Object(obj) = this.kind() else {
        return Err(JsError::new(
            ErrorKind::TypeError,
            "FinalizationRegistry.prototype.register requires a registry".into(),
        ));
    };
    let Some(data) = agent.finalization_registry(obj.id()) else {
        return Err(JsError::new(
            ErrorKind::TypeError,
            "FinalizationRegistry.prototype.register requires a registry".into(),
        ));
    };
    let target = args.first().cloned().unwrap_or(Value::Undefined);
    weakly_holdable(agent, &target)?;
    preserve_weak_target(&target);
    let held_value = args.get(1).cloned().unwrap_or(Value::Undefined);
    if same_value(&target, &held_value) {
        return Err(JsError::new(
            ErrorKind::TypeError,
            "heldValue must not be the target".into(),
        ));
    }
    let token = args.get(2).cloned().unwrap_or(Value::Undefined);
    let token = match token {
        v if v.is_undefined() => None,
        _ => {
            weakly_holdable(agent, &token)?;
            preserve_weak_target(&token);
            Some(token)
        }
    };
    data.borrow_mut().cells.push(FrCell {
        target,
        held_value,
        unregister_token: token,
    });
    Ok(Value::Undefined)
}

/// FinalizationRegistry.prototype.unregister (spec 26.2.3.3).
fn finalization_unregister(
    agent: &mut Agent,
    this: &Value,
    args: &[Value],
) -> Result<Value, JsError> {
    let ValueKind::Object(obj) = this.kind() else {
        return Err(JsError::new(
            ErrorKind::TypeError,
            "FinalizationRegistry.prototype.unregister requires a registry".into(),
        ));
    };
    let Some(data) = agent.finalization_registry(obj.id()) else {
        return Err(JsError::new(
            ErrorKind::TypeError,
            "FinalizationRegistry.prototype.unregister requires a registry".into(),
        ));
    };
    let token = args.first().cloned().unwrap_or(Value::Undefined);
    weakly_holdable(agent, &token)?;
    let mut data = data.borrow_mut();
    let before = data.cells.len();
    data.cells.retain(|cell| {
        !cell
            .unregister_token
            .as_ref()
            .is_some_and(|held| same_value(held, &token))
    });
    Ok(Value::Boolean(data.cells.len() != before))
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

    #[test]
    fn weak_ref_holds_its_target() {
        // No GC: deref always returns the target.
        assert_eq!(
            run("let t = {}; let w = new WeakRef(t); w.deref() === t").unwrap(),
            Value::Boolean(true)
        );
        assert_eq!(
            run("new WeakRef({}).deref() instanceof Object").unwrap(),
            Value::Boolean(true)
        );
        // Non-object targets throw.
        assert!(run("new WeakRef(42)").is_err());
        assert!(run("new WeakRef('s')").is_err());
        // Bare calls throw.
        assert!(run("WeakRef({})").is_err());
    }

    #[test]
    fn finalization_registry_register_and_unregister() {
        assert_eq!(
            run("let fr = new FinalizationRegistry(function () {}); \
                 let t = {}; let token = {}; \
                 fr.register(t, 'held', token); fr.unregister(token)")
            .unwrap(),
            Value::Boolean(true)
        );
        // Unregistering twice reports nothing was removed.
        assert_eq!(
            run("let fr = new FinalizationRegistry(function () {}); \
                 let t = {}; let token = {}; \
                 fr.register(t, 'held', token); fr.unregister(token); fr.unregister(token)")
            .unwrap(),
            Value::Boolean(false)
        );
        // register without a token leaves no token to unregister with.
        assert_eq!(
            run("let fr = new FinalizationRegistry(function () {}); \
                 let t = {}; fr.register(t, 'held'); fr.unregister(t)")
            .unwrap(),
            Value::Boolean(false)
        );
    }

    #[test]
    fn finalization_registry_validations() {
        // The callback must be callable.
        assert!(run("new FinalizationRegistry({})").is_err());
        // The target must be an object.
        assert!(
            run("let fr = new FinalizationRegistry(function () {}); fr.register(1, 'x')").is_err()
        );
        // heldValue must differ from the target.
        assert!(
            run("let fr = new FinalizationRegistry(function () {}); let t = {}; fr.register(t, t)")
                .is_err()
        );
        // Bare calls throw.
        assert!(run("FinalizationRegistry(function () {})").is_err());
    }

    #[test]
    fn prototype_surface() {
        assert_eq!(
            run("new WeakRef({}) instanceof WeakRef").unwrap(),
            Value::Boolean(true)
        );
        assert_eq!(
            run("new FinalizationRegistry(function () {}) instanceof FinalizationRegistry")
                .unwrap(),
            Value::Boolean(true)
        );
        assert_eq!(
            run("WeakRef.prototype.deref.length").unwrap(),
            Value::Number(0.0)
        );
        assert_eq!(
            run("FinalizationRegistry.prototype.register.length").unwrap(),
            Value::Number(2.0)
        );
        assert_eq!(
            run("Object.prototype.toString.call(new WeakRef({}))").unwrap(),
            str("[object WeakRef]")
        );
    }

    #[test]
    fn weak_ref_target_dies_after_collection() {
        // GC-4: a WeakRef holds its target weakly — a target reachable only
        // through the ref is swept, and deref then returns undefined.
        let mut agent = Agent::new();
        agent.initialize_host_defined_realm().unwrap();
        agent.run_script("globalThis.w = new WeakRef({});").unwrap();
        agent.collect_garbage();
        let value = agent.run_script("w.deref()").unwrap();
        assert!(matches!(value.kind(), ValueKind::Undefined));
    }

    #[test]
    fn weak_ref_keep_during_job() {
        // GC-4 KeepDuringJob (spec 26.1.1): a deref result stays alive until
        // the end of the current job — a discarded deref keeps its target
        // through a same-window collection, then the target dies once the
        // window closes (a later job clears the set).
        let mut agent = Agent::new();
        agent.initialize_host_defined_realm().unwrap();
        agent
            .run_script(
                "(function () { let t = {}; globalThis.w = new WeakRef(t); w.deref(); })();",
            )
            .unwrap();
        agent.collect_garbage();
        let value = agent.run_script("w.deref() instanceof Object").unwrap();
        assert!(matches!(value.kind(), ValueKind::Boolean(true)));
        // Close the job window, then the target is swept.
        agent.enqueue_generic_job(None, |_| Ok(Value::Undefined));
        agent.run_jobs().unwrap();
        agent.collect_garbage();
        let value = agent.run_script("w.deref() === undefined").unwrap();
        assert!(matches!(value.kind(), ValueKind::Boolean(true)));
    }

    #[test]
    fn finalization_registry_cleanup_job_runs() {
        // GC-4: a dead target's cell is removed and its held value captured
        // into a cleanup job; draining the job queue invokes the callback
        // with the held value.
        let mut agent = Agent::new();
        agent.initialize_host_defined_realm().unwrap();
        agent
            .run_script(
                "globalThis.saw = null; \
                 globalThis.fr = new FinalizationRegistry(function (held) { saw = held; }); \
                 fr.register({}, 'held');",
            )
            .unwrap();
        agent.collect_garbage();
        agent.run_jobs().unwrap();
        let value = agent.run_script("saw").unwrap();
        assert!(matches!(value.kind(), ValueKind::String(s) if s.to_string_lossy() == "held"));
    }

    #[test]
    fn finalization_registry_unregister_prevents_cleanup() {
        // GC-4: unregister removes the cell, so a dead target enqueues no
        // cleanup job and the callback never fires.
        let mut agent = Agent::new();
        agent.initialize_host_defined_realm().unwrap();
        agent
            .run_script(
                "globalThis.saw = null; \
                 globalThis.fr = new FinalizationRegistry(function (held) { saw = held; }); \
                 let token = {}; fr.register({}, 'held', token); fr.unregister(token);",
            )
            .unwrap();
        agent.collect_garbage();
        agent.run_jobs().unwrap();
        let value = agent.run_script("saw").unwrap();
        assert!(matches!(value.kind(), ValueKind::Null));
    }

    #[test]
    fn weak_ref_target_dies_after_minor_collection() {
        // A4: a young target reachable only through the ref is swept by a
        // minor, and its entry is cleared with it.
        let mut agent = Agent::new();
        agent.initialize_host_defined_realm().unwrap();
        agent.run_script("globalThis.w = new WeakRef({});").unwrap();
        agent.collect_minor_garbage_with(None);
        let value = agent.run_script("w.deref()").unwrap();
        assert!(matches!(value.kind(), ValueKind::Undefined));
    }

    #[test]
    fn weak_ref_keep_during_job_under_minor() {
        // A4: the KeepDuringJob set is traced by a minor too, so a discarded
        // deref keeps its young target across a minor in the same job window.
        let mut agent = Agent::new();
        agent.initialize_host_defined_realm().unwrap();
        agent
            .run_script(
                "(function () { let t = {}; globalThis.w = new WeakRef(t); w.deref(); })();",
            )
            .unwrap();
        agent.collect_minor_garbage_with(None);
        let value = agent.run_script("w.deref() instanceof Object").unwrap();
        assert!(matches!(value.kind(), ValueKind::Boolean(true)));
        // The minor promoted the kept target, so only a major reclaims it once
        // the job window closes.
        agent.enqueue_generic_job(None, |_| Ok(Value::Undefined));
        agent.run_jobs().unwrap();
        agent.collect_garbage();
        let value = agent.run_script("w.deref() === undefined").unwrap();
        assert!(matches!(value.kind(), ValueKind::Boolean(true)));
    }

    #[test]
    fn finalization_registry_cleanup_job_runs_under_minor() {
        // A4: a young target that dies in a minor collection enqueues its
        // cleanup job, so the callback still fires with the held value.
        let mut agent = Agent::new();
        agent.initialize_host_defined_realm().unwrap();
        agent
            .run_script(
                "globalThis.saw = null; \
                 globalThis.fr = new FinalizationRegistry(function (held) { saw = held; }); \
                 fr.register({}, 'held');",
            )
            .unwrap();
        agent.collect_minor_garbage_with(None);
        agent.run_jobs().unwrap();
        let value = agent.run_script("saw").unwrap();
        assert!(matches!(value.kind(), ValueKind::String(s) if s.to_string_lossy() == "held"));
    }
}
