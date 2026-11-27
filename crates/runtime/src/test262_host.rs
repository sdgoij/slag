//! The test262 `$262` host object.
//!
//! test262's `INTERPRETING.md` defines a host object the fixtures use for
//! operations a script cannot express: evaluating another Script in the same
//! realm, forcing a collection, creating a fresh realm, detaching an
//! ArrayBuffer, and the Annex B.3.7 `IsHTMLDDA` object. The engine's own
//! conformance runner installs it before every fixture; this module is the one
//! implementation, so a plain `slag file.js` with `--test262-object` gets the
//! same object without duplicating the closures in the runner.

use crux::error::{ErrorKind, JsError};
use crux::function::Function;
use crux::object::JsObject;
use crux::string::JsString;
use crux::value::{Value, ValueKind};

use crate::agent::Agent;

/// Install `$262` on the agent's current realm, creating the object when the
/// host has not defined one. Idempotent: a second call addresses the same
/// object and re-installs the native members.
pub fn install(agent: &mut Agent) -> Result<(), JsError> {
    let realm = agent.current_realm()?;
    let global = realm.global_object;
    let dollar_two_six_two = JsString::from_utf8("$262");
    let object = match global.get(&dollar_two_six_two)?.kind() {
        ValueKind::Object(object) => object,
        _ => {
            let object = JsObject::ordinary_object_create(
                realm
                    .intrinsics
                    .get("%Object.prototype%")
                    .and_then(|value| value.as_object()),
            );
            global.create_data_property_or_throw(&dollar_two_six_two, Value::Object(object))?;
            object
        }
    };
    object.set(
        &JsString::from_utf8("global"),
        Value::Object(realm.global_object),
        true,
    )?;

    // `$262.evalScript` evaluates its source as a Script (test262 host spec):
    // global declaration instantiation, not direct eval. The native closure
    // cannot reach the agent, so `crate::function` dispatches the intrinsic by
    // identity (the `%eval%` pattern).
    let eval_script = Function::create_builtin(
        Some(JsString::from_utf8("evalScript")),
        1,
        Box::new(|_agent, _, _| {
            Err(JsError::new(
                ErrorKind::TypeError,
                "evalScript must be called through the agent".into(),
            ))
        }),
        None,
        None,
    )?;
    realm
        .intrinsics
        .define("%evalScript%", Value::Function(eval_script));
    object.set(
        &JsString::from_utf8("evalScript"),
        Value::Function(eval_script),
        true,
    )?;

    // `$262.gc()` (test262 host spec): force a full collection, making the
    // WeakMap/WeakSet ephemeron and WeakRef/FinalizationRegistry semantics
    // observable.
    let gc = Function::create_builtin(
        Some(JsString::from_utf8("gc")),
        0,
        Box::new(|_agent, _, _| {
            let agent = crate::context::callback_agent(_agent)?;
            agent.collect_garbage();
            Ok(Value::Undefined)
        }),
        None,
        None,
    )?;
    object.set(&JsString::from_utf8("gc"), Value::Function(gc), true)?;

    // `$262.createRealm` (test262 host spec): a fresh realm with its own
    // intrinsics and global object, returned as `{ global, evalScript }`. The
    // record's `evalScript` evaluates as a Script in that realm; the closure
    // captures the realm, and the agent comes from the enclosing callback
    // window.
    let create_realm = Function::create_builtin(
        Some(JsString::from_utf8("createRealm")),
        0,
        Box::new(|_agent, _, _| {
            let agent = crate::context::callback_agent(_agent)?;
            let new_realm = crate::realm::initialize_host_defined_realm(agent)?;
            let record = JsObject::ordinary_object_create(None);
            record.create_data_property_or_throw(
                &JsString::from_utf8("global"),
                Value::Object(new_realm.global_object),
            )?;
            let eval_script = Function::create_builtin(
                Some(JsString::from_utf8("evalScript")),
                1,
                Box::new(move |_agent, _, args| {
                    let agent = crate::context::callback_agent(_agent)?;
                    let source = args.first().cloned().unwrap_or(Value::Undefined);
                    let text = crate::context::to_string(agent, &source)?;
                    agent.push_bootstrap_context(new_realm);
                    let result = agent.run_script(&text.to_string_lossy());
                    agent.pop_bootstrap_context();
                    result
                }),
                None,
                None,
            )?;
            record.create_data_property_or_throw(
                &JsString::from_utf8("evalScript"),
                Value::Function(eval_script),
            )?;
            Ok(Value::Object(record))
        }),
        None,
        None,
    )?;
    object.set(
        &JsString::from_utf8("createRealm"),
        Value::Function(create_realm),
        true,
    )?;

    // `$262.IsHTMLDDA` (Annex B.3.7): the host object with an
    // [[IsHTMLDDA]] internal slot — `typeof` "undefined", falsy, callable
    // (returns null), and loosely equal to null/undefined.
    let is_htmldda = Value::Object(JsObject::is_htmldda_object_create(
        realm
            .intrinsics
            .get("%Object.prototype%")
            .and_then(|value| value.as_object()),
    ));
    object.set(&JsString::from_utf8("IsHTMLDDA"), is_htmldda, true)?;

    // `$262.AbstractModuleSource` (source-phase-imports): the
    // `%AbstractModuleSource%` constructor, for the `instanceof` checks in the
    // source-phase fixtures.
    if let Some(abstract_module_source) = realm.intrinsics.get("%AbstractModuleSource%") {
        object.set(
            &JsString::from_utf8("AbstractModuleSource"),
            abstract_module_source,
            true,
        )?;
    }

    // A host detach bypasses `ArrayBuffer.prototype.transfer`'s detach-key
    // check and is idempotent, which is what the test262 host hook promises.
    // The JS prelude some hosts write for the same member is only a fallback:
    // it cannot detach a buffer that carries a key.
    let detach_key = JsString::from_utf8("detachArrayBuffer");
    if object.get(&detach_key)?.is_undefined() {
        let detach_array_buffer = Function::create_builtin(
            Some(JsString::from_utf8("detachArrayBuffer")),
            1,
            Box::new(|_agent, _, args| {
                let agent = crate::context::callback_agent(_agent)?;
                let value = args.first().cloned().unwrap_or(Value::Undefined);
                let ValueKind::Object(buffer) = value.kind() else {
                    return Err(detach_error());
                };
                let is_shared = match agent.buffer_state(buffer.id()) {
                    Some(state) => state.is_shared,
                    None => return Err(detach_error()),
                };
                if is_shared {
                    return Err(detach_error());
                }
                crate::builtins::array_buffer::detach_array_buffer(agent, buffer.id());
                Ok(Value::Undefined)
            }),
            None,
            None,
        )?;
        object.set(&detach_key, Value::Function(detach_array_buffer), true)?;
    }

    Ok(())
}

fn detach_error() -> JsError {
    JsError::new(
        ErrorKind::TypeError,
        "detachArrayBuffer expects an ArrayBuffer".into(),
    )
}

#[cfg(test)]
mod tests {
    use crate::embed::Context;

    fn installed() -> Context {
        let mut context = Context::new().unwrap();
        context.install_test262_host().unwrap();
        context
    }

    fn text(context: &mut Context, source: &str) -> Option<String> {
        context.eval(source).unwrap().as_string()
    }

    #[test]
    fn installs_the_host_object_members() {
        let mut context = installed();
        assert_eq!(
            context
                .eval("$262.global === globalThis")
                .unwrap()
                .as_boolean(),
            Some(true)
        );
        for member in ["evalScript", "gc", "createRealm", "detachArrayBuffer"] {
            assert_eq!(
                text(&mut context, &format!("typeof $262.{member}")),
                Some("function".into()),
                "$262.{member}"
            );
        }
        assert_eq!(
            context
                .eval("$262.IsHTMLDDA == null && !$262.IsHTMLDDA")
                .unwrap()
                .as_boolean(),
            Some(true)
        );
    }

    #[test]
    fn eval_script_runs_as_a_script() {
        let mut context = installed();
        context
            .eval("$262.evalScript('var test262HostScoped = 42;')")
            .unwrap();
        assert_eq!(
            context.eval("test262HostScoped").unwrap().as_number(),
            Some(42.0)
        );
    }

    #[test]
    fn create_realm_has_its_own_global() {
        let mut context = installed();
        assert_eq!(
            context
                .eval("var realm = $262.createRealm(); realm.global === globalThis")
                .unwrap()
                .as_boolean(),
            Some(false)
        );
        assert_eq!(
            context
                .eval("$262.createRealm().evalScript('40 + 2')")
                .unwrap()
                .as_number(),
            Some(42.0)
        );
    }

    #[test]
    fn detaches_an_array_buffer_and_rejects_a_shared_one() {
        let mut context = installed();
        context
            .eval("var buffer = new ArrayBuffer(8); $262.detachArrayBuffer(buffer);")
            .unwrap();
        assert_eq!(
            context.eval("buffer.detached").unwrap().as_boolean(),
            Some(true)
        );
        assert_eq!(
            context.eval("buffer.byteLength").unwrap().as_number(),
            Some(0.0)
        );
        assert_eq!(
            text(
                &mut context,
                "try { $262.detachArrayBuffer(new SharedArrayBuffer(8)); 'no' } catch (e) { e instanceof TypeError ? 'TypeError' : 'other' }"
            ),
            Some("TypeError".into())
        );
    }

    #[test]
    fn gc_is_callable() {
        let mut context = installed();
        assert_eq!(text(&mut context, "$262.gc(), 'ok'"), Some("ok".into()));
    }
}
