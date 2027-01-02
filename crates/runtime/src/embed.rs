//! Embedding API: host-facing [`Context`], value handles, and callbacks.
//!
//! A [`Context`] wraps an [`Agent`] with an initialized realm plus the
//! host-defined globals the spec leaves to the host: `console`, the timer
//! functions (`setTimeout`/`setInterval`/`clearTimeout`/`clearInterval`), a
//! `Math.random` override point, and (for the CLI) `process.argv` and a
//! minimal `fs`. The host
//! configures these through [`HostCallbacks`]; [`JsValue`] and [`JsObject`]
//! are the host-facing handle types for values and objects.
//!
//! ```
//! use runtime::embed::{Context, JsValue};
//!
//! let mut ctx = Context::new().unwrap();
//! let value = ctx.eval("1 + 2").unwrap();
//! assert_eq!(value.as_number(), Some(3.0));
//! ```

use std::cell::RefCell;
use std::collections::HashMap;
use std::fmt;
#[cfg(feature = "fs")]
use std::path::{Path, PathBuf};
use std::rc::Rc;

use crux::error::{ErrorKind, JsError};
use crux::function::{Function, NativeCtor, NativeFn};
use crux::handle::Handle;
use crux::object::{
    JsObject as CruxObject, ObjectKind, PropertyKind, typed_array_effective_length,
};
use crux::property::{PropertyDescriptor, PropertyKey};
use crux::string::JsString;
use crux::typed_array::SharedBuffer;
use crux::value::{Value, ValueKind};

use crate::agent::Agent;
#[cfg(feature = "wasm")]
use crate::api::CompiledWasmModule;
use crate::context::to_string as js_to_string;
use crate::host::HostHooks;
use crate::module::SourceTextModule;
use crate::realm::Realm;

pub use crate::eval::PausedScopeKind;
pub use crate::ir::{PauseInfo, PauseReason, StepMode};

/// One scope of a halted activation, as a debugger reads it
/// (`Debugger.paused`'s `scopeChain`).
#[derive(Debug, Clone)]
pub struct ScopeView {
    pub kind: crate::eval::PausedScopeKind,
    pub name: Option<String>,
    pub bindings: Vec<BindingView>,
}

/// One binding inside a [`ScopeView`].
#[derive(Debug, Clone)]
pub struct BindingView {
    pub name: String,
    /// `None` while the binding is in its temporal dead zone.
    pub value: Option<JsValue>,
}

/// One own property of a value, as `Runtime.getProperties` answers it.
#[derive(Debug, Clone)]
pub struct OwnPropertyView {
    /// The property's name, for a string key.
    pub name: Option<String>,
    /// The property's symbol, by description, for a symbol key.
    pub symbol: Option<String>,
    /// The data value. `None` for an accessor, which a listing never invokes.
    pub value: Option<JsValue>,
    pub accessor: bool,
    pub enumerable: bool,
    pub writable: bool,
    pub configurable: bool,
}

/// A console or rejection callback: receives the rendered text.
pub type OutputFn = Box<dyn Fn(&str)>;

/// A `Math.random` replacement source.
pub type RandomFn = Box<dyn Fn() -> f64>;

/// A native (host) function body: receives the call's `this` and arguments and
/// returns a value, or an error the engine throws.
pub type HostFn = Box<dyn Fn(&FunctionCall<'_>) -> Result<JsValue, JsError> + 'static>;

/// The invocation a host function receives: `this`, the arguments, and — for
/// a function created by [`Context::create_constructor`] — the construct
/// context.
///
/// `args` is a zero-copy view over the engine's argument slice, so a host
/// function observes the exact values the call passed without allocating.
pub struct FunctionCall<'a> {
    /// The live agent the dispatch handed the built-in body (see
    /// `crux::function::NativeFn`); the methods below run on it rather than
    /// recovering one from the `with_agent` slot.
    agent: crux::function::AgentPtr,
    this: &'a Value,
    args: &'a [Value],
    new_target: Option<&'a Value>,
}

impl FunctionCall<'_> {
    /// The `this` value of the call: the receiver, or the freshly created
    /// instance when [`is_construct`](Self::is_construct) is true.
    pub fn this(&self) -> JsValue {
        JsValue(*self.this)
    }

    /// The engine's current async-context id for the running agent.
    pub fn current_async_context(&self) -> Result<usize, JsError> {
        let agent = crate::context::callback_agent(self.agent)?;
        Ok(agent.current_async_context())
    }

    /// Set the engine's current async-context id, returning the previous one.
    pub fn set_async_context(&self, context: usize) -> Result<usize, JsError> {
        let agent = crate::context::callback_agent(self.agent)?;
        Ok(agent.set_async_context(context))
    }

    /// The live agent, for a callback that has to act on the engine itself
    /// rather than through the JS API. Test-only with
    /// [`Agent::request_pause`], which is the only caller today.
    #[cfg(test)]
    pub(crate) fn agent_ptr(&self) -> crux::function::AgentPtr {
        self.agent
    }

    /// The number of arguments.
    pub fn length(&self) -> usize {
        self.args.len()
    }

    /// Whether this invocation is a `new` (construct) call. Always `false` for
    /// a plain [`Context::create_function`] function.
    pub fn is_construct(&self) -> bool {
        self.new_target.is_some()
    }

    /// The `new.target` of the invocation: the constructor `new` was called
    /// on, or *undefined* for a plain call.
    pub fn new_target(&self) -> JsValue {
        JsValue(self.new_target.copied().unwrap_or(Value::Undefined))
    }

    /// The argument at `index`, or `None` past the last one.
    pub fn arg(&self, index: usize) -> Option<JsValue> {
        self.args.get(index).copied().map(JsValue)
    }

    /// All arguments.
    pub fn args(&self) -> &[JsValue] {
        // SAFETY: `JsValue` is `#[repr(transparent)]` over `Value`, so the two
        // element types have identical size and alignment and the slice can be
        // reinterpreted in place. The layout equality is asserted in the tests.
        unsafe { std::slice::from_raw_parts(self.args.as_ptr() as *const JsValue, self.args.len()) }
    }

    /// ToNumber coercion (spec 7.1.3) of a value passed to the host function.
    pub fn to_number(&self, value: &JsValue) -> Result<f64, JsError> {
        let agent = crate::context::callback_agent(self.agent)?;
        let prim =
            crate::context::to_primitive(agent, &value.0, crux::convert::ToPrimitiveHint::Number)?;
        crux::convert::to_number(&prim)
    }

    /// ToString coercion (spec 7.1.12) of a value passed to the host function.
    pub fn to_string(&self, value: &JsValue) -> Result<String, JsError> {
        let agent = crate::context::callback_agent(self.agent)?;
        Ok(crate::context::to_string(agent, &value.0)?.to_string_lossy())
    }

    /// Call a JS function synchronously and return its result. The engine state
    /// the host function runs on is re-entered (the enclosing script/call is
    /// suspended for the duration), so a thrown value propagates out of the
    /// host function exactly as if the argument had thrown.
    pub fn call(
        &self,
        function: &JsValue,
        this: &JsValue,
        args: &[JsValue],
    ) -> Result<JsValue, JsError> {
        let values: Vec<Value> = args.iter().map(|arg| arg.0).collect();
        let agent = crate::context::callback_agent(self.agent)?;
        let result = crate::function::call(agent, &function.0, this.0, &values)?;
        Ok(JsValue(result))
    }

    /// Construct an object from a JS constructor (spec `new`), returning the
    /// constructed instance.
    pub fn construct(&self, constructor: &JsValue, args: &[JsValue]) -> Result<JsValue, JsError> {
        let values: Vec<Value> = args.iter().map(|arg| arg.0).collect();
        let agent = crate::context::callback_agent(self.agent)?;
        let result = crate::function::construct(agent, &constructor.0, &values, &constructor.0)?;
        Ok(JsValue(result))
    }

    /// Evaluate a Script in the current realm and return its completion value.
    /// Unlike [`Context::eval`], queued jobs are not drained — the host
    /// function is itself running inside the job/script it would drain.
    pub fn eval(&self, source: &str) -> Result<JsValue, JsError> {
        let agent = crate::context::callback_agent(self.agent)?;
        Ok(JsValue(agent.run_script(source)?))
    }

    /// Create an ordinary object in the running realm (the re-entrant
    /// counterpart of [`Context::create_object`]).
    pub fn create_object(&self) -> Result<JsObject, JsError> {
        Ok(JsObject(CruxObject::ordinary_object_create(
            realm_object_prototype(crate::context::callback_agent(self.agent)?)?,
        )))
    }

    /// Create an array in the running realm (the re-entrant counterpart of
    /// [`Context::create_array`]).
    pub fn create_array(&self, values: &[JsValue]) -> Result<JsValue, JsError> {
        // SAFETY: `JsValue` is `#[repr(transparent)]` over `Value`, so the two
        // element types share size and alignment and the slice is
        // reinterpreted in place (the same cast `args` makes).
        // `array_from_values` consumes it before returning, so no handle is
        // held across a collection.
        let values =
            unsafe { std::slice::from_raw_parts(values.as_ptr() as *const Value, values.len()) };
        Ok(JsValue(crate::builtins::array::array_from_values(
            crate::context::callback_agent(self.agent)?,
            values,
        )?))
    }

    /// Create a SharedArrayBuffer over a block the host already holds (the
    /// re-entrant counterpart of [`Context::shared_array_buffer_from_shared`]),
    /// for a host function that hands a shared block it received from another
    /// call back to JavaScript.
    pub fn shared_array_buffer_from_shared(
        &self,
        shared: SharedBuffer,
        byte_length: usize,
    ) -> Result<JsValue, JsError> {
        let agent = crate::context::callback_agent(self.agent)?;
        let value = crate::builtins::array_buffer::shared_array_buffer_from_block(
            agent,
            shared,
            byte_length,
        )?;
        Ok(JsValue(value))
    }

    /// Create a host function in the running realm (the re-entrant counterpart
    /// of [`Context::create_function`]), for a host function that must build
    /// the functions it returns.
    pub fn create_function(
        &self,
        name: &str,
        length: u32,
        callback: HostFn,
    ) -> Result<JsValue, JsError> {
        let function = build_host_fn(
            realm_function_prototype(crate::context::callback_agent(self.agent)?)?,
            Some(JsString::from_utf8(name)),
            length as u64,
            callback,
        )?;
        Ok(JsValue(Value::Function(function)))
    }

    /// Define an accessor property on `target` (the re-entrant counterpart of
    /// [`Context::define_accessor`]), for a host function that must build the
    /// objects it returns.
    pub fn define_accessor(
        &self,
        target: &JsObject,
        key: &str,
        get: Option<HostFn>,
        set: Option<HostFn>,
    ) -> Result<(), JsError> {
        let property = PropertyKey::from_js_string(&JsString::from_utf8(key));
        define_accessor_with(
            realm_function_prototype(crate::context::callback_agent(self.agent)?)?,
            target,
            &property,
            key,
            get,
            set,
            0,
        )
    }

    /// Open the property-callback window this call runs in: the property-callback
    /// form of the agent [`FunctionCall`] is handed. The facade installs an
    /// accessor's getter and setter as host functions, and this is what makes the
    /// token a `v8::PropertyCallbackInfo` publishes name a running window.
    pub fn enter_callback_window(&self) -> CallbackGuard {
        CallbackWindow::enter(self.agent)
    }
}

/// A re-entrant window for a host callback that is not a function call: the
/// property handlers' getter, setter, descriptor, definer, and enumerator
/// callbacks, and an accessor's getter and setter.
///
/// [`FunctionCall`] is the same window for a function call. What both provide is
/// an agent to allocate through: the operation that called the callback holds
/// the context, so the callback cannot borrow it and has no other way to build
/// the values it answers with. The window is published as it opens, so a flat C
/// ABI can name it with an opaque token (`FunctionCallbackInfo::call` is the
/// function-call form); a token names only the window that published it, so one
/// used after its callback returned is refused rather than re-entering an
/// operation that is no longer running.
pub struct CallbackWindow {
    agent: crux::function::AgentPtr,
}

thread_local! {
    /// The agent of the innermost running host property callback, or null.
    static CALLBACK_WINDOW: std::cell::Cell<crux::function::AgentPtr> =
        const { std::cell::Cell::new(std::ptr::null_mut()) };
}

/// Restores the window that was running when a callback opened its own.
pub struct CallbackGuard {
    previous: crux::function::AgentPtr,
}

impl Drop for CallbackGuard {
    fn drop(&mut self) {
        CALLBACK_WINDOW.with(|slot| slot.set(self.previous));
    }
}

impl CallbackWindow {
    /// Publish `agent` as this thread's live callback agent until the returned
    /// guard drops.
    pub fn enter(agent: crux::function::AgentPtr) -> CallbackGuard {
        let previous = CALLBACK_WINDOW.with(|slot| slot.replace(agent));
        CallbackGuard { previous }
    }

    /// The window `token` names, or `None` when no such window is running.
    pub fn admit(token: *const std::ffi::c_void) -> Option<Self> {
        let agent = CALLBACK_WINDOW.with(|slot| slot.get());
        (!agent.is_null() && agent as *const std::ffi::c_void == token).then_some(Self { agent })
    }

    /// The token of the window running on this thread, or null outside one.
    pub fn token() -> *const std::ffi::c_void {
        CALLBACK_WINDOW.with(|slot| slot.get()) as *const std::ffi::c_void
    }

    /// The agent whose window this is. A reading helper that needs the agent
    /// (a stack capture) reads it here rather than borrowing the context, which
    /// is what the operation that entered the window holds.
    pub fn agent(&self) -> crux::function::AgentPtr {
        self.agent
    }

    /// An ordinary object in the running realm (the re-entrant counterpart of
    /// [`Context::create_object`]).
    pub fn create_object(&self) -> Result<JsObject, JsError> {
        Ok(JsObject(CruxObject::ordinary_object_create(
            realm_object_prototype(crate::context::callback_agent(self.agent)?)?,
        )))
    }

    /// An array holding `values` (the re-entrant counterpart of
    /// [`Context::create_array`]).
    pub fn create_array(&self, values: &[JsValue]) -> Result<JsValue, JsError> {
        // SAFETY: `JsValue` is `#[repr(transparent)]` over `Value`, so the two
        // element types share size and alignment and the slice is reinterpreted
        // in place (the same cast `FunctionCall::args` makes).
        let values =
            unsafe { std::slice::from_raw_parts(values.as_ptr() as *const Value, values.len()) };
        Ok(JsValue(crate::builtins::array::array_from_values(
            crate::context::callback_agent(self.agent)?,
            values,
        )?))
    }

    /// An array of `length` holes.
    pub fn create_array_with_length(&self, length: u32) -> Result<JsValue, JsError> {
        Ok(JsValue(Value::Object(
            crate::builtins::array::array_create(
                crate::context::callback_agent(self.agent)?,
                f64::from(length),
            )?,
        )))
    }

    /// [[Set]] a property by the key value a host built, throwing on failure as
    /// V8's throwing mode does (the re-entrant counterpart of
    /// [`Context::set_property`]).
    pub fn set_property(
        &self,
        object: JsValue,
        key: JsValue,
        value: JsValue,
    ) -> Result<(), JsError> {
        let key_value = key.into_value();
        let agent = crate::context::callback_agent(self.agent)?;
        let key = crate::context::to_property_key(agent, &key_value)?;
        let Some(object) = object.as_object() else {
            return Err(JsError::new(
                ErrorKind::TypeError,
                "value is not an object".into(),
            ));
        };
        object.0.set_key(&key, value.into_value(), true)?;
        Ok(())
    }

    /// ToNumber (the re-entrant counterpart of [`Context::to_number`]).
    pub fn to_number(&self, value: JsValue) -> Result<f64, JsError> {
        crate::context::to_number(
            crate::context::callback_agent(self.agent)?,
            &value.into_value(),
        )
    }

    /// [[Get]] a property by the key value a host built (the re-entrant
    /// counterpart of [`Context::get_property`]).
    pub fn get_property(&self, object: JsValue, key: JsValue) -> Result<JsValue, JsError> {
        let base = object.into_value();
        let key_value = key.into_value();
        let agent = crate::context::callback_agent(self.agent)?;
        let key = crate::context::to_property_key(agent, &key_value)?;
        crate::context::get_property_key(agent, &base, &key, base).map(JsValue)
    }

    /// [[HasProperty]] by the key value a host built (the re-entrant counterpart
    /// of [`Context::has_property`]).
    pub fn has_property(&self, object: JsValue, key: JsValue) -> Result<bool, JsError> {
        let key_value = key.into_value();
        let agent = crate::context::callback_agent(self.agent)?;
        let key = crate::context::to_property_key(agent, &key_value)?;
        let Some(object) = object.as_object() else {
            return Err(JsError::new(
                ErrorKind::TypeError,
                "value is not an object".into(),
            ));
        };
        object.0.has_property_key(&key)
    }

    /// [[Delete]] by the key value a host built (the re-entrant counterpart of
    /// [`Context::delete_property`]).
    pub fn delete_property(&self, object: JsValue, key: JsValue) -> Result<bool, JsError> {
        let key_value = key.into_value();
        let agent = crate::context::callback_agent(self.agent)?;
        let key = crate::context::to_property_key(agent, &key_value)?;
        let Some(object) = object.as_object() else {
            return Err(JsError::new(
                ErrorKind::TypeError,
                "value is not an object".into(),
            ));
        };
        object.0.delete_key(&key)
    }

    /// The object's own property with no interceptor and no prototype walk (the
    /// re-entrant counterpart of [`Context::get_own_property`]).
    pub fn get_own_property(
        &self,
        object: JsValue,
        key: JsValue,
    ) -> Result<Option<JsValue>, JsError> {
        get_own_property_with(crate::context::callback_agent(self.agent)?, object, key)
    }

    /// The kind of the object's own property (the re-entrant counterpart of
    /// [`Context::own_property_kind`]).
    pub fn own_property_kind(
        &self,
        object: JsValue,
        key: JsValue,
    ) -> Result<Option<OwnProperty>, JsError> {
        own_property_kind_with(crate::context::callback_agent(self.agent)?, object, key)
    }

    /// A fresh capability in the running realm (the re-entrant counterpart of
    /// [`Context::promise_capability`]).
    pub fn promise_capability(&self) -> Result<PromiseHandles, JsError> {
        promise_capability(crate::context::callback_agent(self.agent)?)
    }

    /// A derived promise (the re-entrant counterpart of
    /// [`Context::promise_then`]).
    pub fn promise_then(
        &self,
        promise: JsValue,
        on_fulfilled: JsValue,
        on_rejected: JsValue,
    ) -> Result<JsValue, JsError> {
        promise_then(
            crate::context::callback_agent(self.agent)?,
            promise,
            on_fulfilled,
            on_rejected,
        )
    }

    /// Settle a resolver (the re-entrant counterpart of
    /// [`Context::promise_settle`]).
    pub fn promise_settle(&self, function: JsValue, value: JsValue) -> Result<bool, JsError> {
        promise_settle(crate::context::callback_agent(self.agent)?, function, value)
    }

    /// `Promise.resolve(value)` in the running realm (the re-entrant counterpart
    /// of [`Context::promise_resolved`]).
    pub fn promise_resolved(&self, value: JsValue) -> Result<JsValue, JsError> {
        promise_resolved(crate::context::callback_agent(self.agent)?, value)
    }

    /// `Promise.reject(reason)` in the running realm (the re-entrant counterpart
    /// of [`Context::promise_rejected`]).
    pub fn promise_rejected(&self, reason: JsValue) -> Result<JsValue, JsError> {
        promise_rejected(crate::context::callback_agent(self.agent)?, reason)
    }

    /// A promise's state (the re-entrant counterpart of
    /// [`Context::promise_state`]).
    pub fn promise_state(&self, promise: JsValue) -> Result<PromiseState, JsError> {
        promise_state(crate::context::callback_agent(self.agent)?, promise)
    }

    /// A promise's result (the re-entrant counterpart of
    /// [`Context::promise_result`]).
    pub fn promise_result(&self, promise: JsValue) -> Result<JsValue, JsError> {
        promise_result(crate::context::callback_agent(self.agent)?, promise)
    }

    /// Mark a promise handled (the re-entrant counterpart of
    /// [`Context::promise_mark_handled`]).
    pub fn promise_mark_handled(&self, promise: JsValue) -> Result<(), JsError> {
        promise_mark_handled(crate::context::callback_agent(self.agent)?, promise)
    }

    /// Whether a receiver is on `prototype`'s chain (the re-entrant counterpart of
    /// [`Context::has_prototype_in_chain`]).
    pub fn has_prototype_in_chain(
        &self,
        value: JsValue,
        prototype: JsValue,
    ) -> Result<bool, JsError> {
        has_prototype_in_chain(value, prototype)
    }
}

/// The three values a capability is made of (`v8::Promise::Resolver`): the
/// promise and the two resolving functions. The engine keys a pair by the
/// functions' identity, so a host that holds only the resolving one can still
/// name the other through this.
pub struct PromiseHandles {
    pub promise: JsValue,
    pub resolve: JsValue,
    pub reject: JsValue,
}

/// A promise's state (`v8::PromiseState`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PromiseState {
    Pending,
    Fulfilled,
    Rejected,
}

/// NewPromiseCapability (spec 27.2.1.5) over the realm's `%Promise%`, which is
/// what `v8::Promise::Resolver::New` builds: the engine's own constructor makes
/// the promise and the pair that settles it.
pub fn promise_capability(agent: &mut Agent) -> Result<PromiseHandles, JsError> {
    let constructor = agent
        .current_realm()?
        .intrinsics
        .get("%Promise%")
        .ok_or_else(no_promise)?;
    let capability = crate::promise::new_promise_capability(agent, &constructor)?;
    Ok(PromiseHandles {
        promise: JsValue(capability.promise),
        resolve: JsValue(capability.resolve),
        reject: JsValue(capability.reject),
    })
}

/// A derived promise (`v8::Promise::Then2`) through the engine's
/// PerformPromiseThen (spec 27.2.5.4), so a script that replaced
/// `Promise.prototype.then` cannot change what a host's call does.
pub fn promise_then(
    agent: &mut Agent,
    promise: JsValue,
    on_fulfilled: JsValue,
    on_rejected: JsValue,
) -> Result<JsValue, JsError> {
    let constructor = agent
        .current_realm()?
        .intrinsics
        .get("%Promise%")
        .ok_or_else(no_promise)?;
    let capability = crate::promise::new_promise_capability(agent, &constructor)?;
    let derived = crate::promise::perform_promise_then(
        agent,
        &promise.into_value(),
        Some(on_fulfilled.into_value()),
        Some(on_rejected.into_value()),
        Some(capability),
    )?;
    Ok(JsValue(derived))
}

/// Call a resolving function, answering whether *this* call settled the promise:
/// the pair shares one [[AlreadyResolved]] flag (spec 27.2.1.3.1), so a second
/// call is a no-op.
pub fn promise_settle(
    agent: &mut Agent,
    function: JsValue,
    value: JsValue,
) -> Result<bool, JsError> {
    let resolver = function.value().as_function().ok_or_else(|| {
        JsError::new(
            ErrorKind::TypeError,
            "a promise resolver is a function".into(),
        )
    })?;
    let flag = resolver.resolver().map(|(flag, _, _)| flag);
    let fired_before = flag.is_some_and(|flag| flag.is_resolved());
    let args = [value.into_value()];
    crate::function::call(agent, function.value(), Value::Undefined, &args)?;
    Ok(!fired_before)
}

/// The promise's [[PromiseState]] (`v8::Promise::State`).
pub fn promise_state(agent: &Agent, promise: JsValue) -> Result<PromiseState, JsError> {
    let data = promise_data(agent, promise)?;
    Ok(match &data.borrow().state {
        crate::promise::PromiseState::Pending { .. } => PromiseState::Pending,
        crate::promise::PromiseState::Fulfilled(_) => PromiseState::Fulfilled,
        crate::promise::PromiseState::Rejected(_) => PromiseState::Rejected,
    })
}

/// The promise's [[PromiseResult]] (`v8::Promise::Result`), *undefined* while
/// pending.
pub fn promise_result(agent: &Agent, promise: JsValue) -> Result<JsValue, JsError> {
    let data = promise_data(agent, promise)?;
    Ok(match &data.borrow().state {
        crate::promise::PromiseState::Fulfilled(value)
        | crate::promise::PromiseState::Rejected(value) => JsValue(*value),
        crate::promise::PromiseState::Pending { .. } => JsValue::undefined(),
    })
}

/// [[IsHandled]] (`v8::Promise::MarkAsHandled`): the bookkeeping a host does
/// when it takes a rejection it is not reacting to.
pub fn promise_mark_handled(agent: &Agent, promise: JsValue) -> Result<(), JsError> {
    promise_data(agent, promise)?.borrow().is_handled.set(true);
    Ok(())
}

/// The agent's Promise Record for `promise`.
fn promise_data(
    agent: &Agent,
    promise: JsValue,
) -> Result<Handle<crux::heap::GcCell<crate::promise::PromiseData>>, JsError> {
    let object = promise.as_object().ok_or_else(not_a_promise)?;
    agent.promise_data(&object.0).ok_or_else(not_a_promise)
}

fn no_promise() -> JsError {
    JsError::new(
        ErrorKind::Error,
        "the realm has no Promise constructor".into(),
    )
}

fn not_a_promise() -> JsError {
    JsError::new(ErrorKind::TypeError, "value is not a promise".into())
}

fn missing_intrinsic(name: &str) -> JsError {
    JsError::new(
        ErrorKind::Error,
        format!("the realm has no {name} intrinsic"),
    )
}

/// `Promise.resolve(value)` (`v8::Promise::Resolve`): the value itself when it is
/// already a promise of this realm, and a new fulfilled promise otherwise.
pub fn promise_resolved(agent: &mut Agent, value: JsValue) -> Result<JsValue, JsError> {
    let constructor = agent
        .current_realm()?
        .intrinsics
        .get("%Promise%")
        .ok_or_else(no_promise)?;
    crate::promise::promise_resolve(agent, &constructor, value.into_value()).map(JsValue)
}

/// `Promise.reject(reason)` (`v8::Promise::Reject`): a new rejected promise.
pub fn promise_rejected(agent: &mut Agent, reason: JsValue) -> Result<JsValue, JsError> {
    let handles = promise_capability(agent)?;
    crate::promise::reject_promise(
        agent,
        &handles.promise.clone().into_value(),
        reason.into_value(),
    )?;
    Ok(handles.promise)
}

/// A fresh `Map` (`v8::Map::New`) from the realm's `%Map%`.
pub fn new_map(agent: &mut Agent) -> Result<JsValue, JsError> {
    construct_intrinsic(agent, "%Map%", &[])
}

/// `map.set(key, value)` through the engine's own intrinsic, so a script cannot
/// intercept what a host's call does (`v8::Map::Set`).
pub fn map_set(
    agent: &mut Agent,
    map: JsValue,
    key: JsValue,
    value: JsValue,
) -> Result<(), JsError> {
    call_intrinsic(agent, "%Map.prototype.set%", map, &[key, value]).map(|_| ())
}

/// `map.get(key)` (`v8::Map::Get`).
pub fn map_get(agent: &mut Agent, map: JsValue, key: JsValue) -> Result<JsValue, JsError> {
    call_intrinsic(agent, "%Map.prototype.get%", map, &[key])
}

/// `map.has(key)` (`v8::Map::Has`).
pub fn map_has(agent: &mut Agent, map: JsValue, key: JsValue) -> Result<bool, JsError> {
    let answer = call_intrinsic(agent, "%Map.prototype.has%", map, &[key])?;
    Ok(answer.as_boolean().unwrap_or(false))
}

/// `map.delete(key)` (`v8::Map::Delete`).
pub fn map_delete(agent: &mut Agent, map: JsValue, key: JsValue) -> Result<bool, JsError> {
    let answer = call_intrinsic(agent, "%Map.prototype.delete%", map, &[key])?;
    Ok(answer.as_boolean().unwrap_or(false))
}

/// `map.clear()` (`v8::Map::Clear`).
pub fn map_clear(agent: &mut Agent, map: JsValue) -> Result<(), JsError> {
    call_intrinsic(agent, "%Map.prototype.clear%", map, &[]).map(|_| ())
}

/// The live entry count of the map's `[[MapData]]` (`v8::Map::Size`).
pub fn map_size(agent: &Agent, map: JsValue) -> Result<u32, JsError> {
    let entries = map_entries(agent, map)?;
    Ok(entries.iter().filter(|entry| entry.is_some()).count() as u32)
}

/// The map's entries flattened to `[key, value, ...]` (`v8::Map::AsArray`).
pub fn map_as_array(agent: &mut Agent, map: JsValue) -> Result<JsValue, JsError> {
    let entries = map_entries(agent, map)?;
    let mut flat = Vec::with_capacity(entries.len() * 2);
    for (key, value) in entries.iter().flatten() {
        flat.push(*key);
        flat.push(*value);
    }
    // The map's own list is what keeps these alive across the allocation below.
    Ok(JsValue(crate::builtins::array::array_from_values(
        agent, &flat,
    )?))
}

/// A fresh `Set` (`v8::Set::New`) from the realm's `%Set%`.
pub fn new_set(agent: &mut Agent) -> Result<JsValue, JsError> {
    construct_intrinsic(agent, "%Set%", &[])
}

/// `set.add(value)` through the engine's own intrinsic (`v8::Set::Add`).
pub fn set_add(agent: &mut Agent, set: JsValue, value: JsValue) -> Result<(), JsError> {
    call_intrinsic(agent, "%Set.prototype.add%", set, &[value]).map(|_| ())
}

/// `set.has(value)` (`v8::Set::Has`).
pub fn set_has(agent: &mut Agent, set: JsValue, value: JsValue) -> Result<bool, JsError> {
    let answer = call_intrinsic(agent, "%Set.prototype.has%", set, &[value])?;
    Ok(answer.as_boolean().unwrap_or(false))
}

/// `set.delete(value)` (`v8::Set::Delete`).
pub fn set_delete(agent: &mut Agent, set: JsValue, value: JsValue) -> Result<bool, JsError> {
    let answer = call_intrinsic(agent, "%Set.prototype.delete%", set, &[value])?;
    Ok(answer.as_boolean().unwrap_or(false))
}

/// `set.clear()` (`v8::Set::Clear`).
pub fn set_clear(agent: &mut Agent, set: JsValue) -> Result<(), JsError> {
    call_intrinsic(agent, "%Set.prototype.clear%", set, &[]).map(|_| ())
}

/// The live element count of the set's `[[SetData]]` (`v8::Set::Size`).
pub fn set_size(agent: &Agent, set: JsValue) -> Result<u32, JsError> {
    let entries = set_entries(agent, set)?;
    Ok(entries.iter().filter(|entry| entry.is_some()).count() as u32)
}

/// The set's elements as an array (`v8::Set::AsArray`).
pub fn set_as_array(agent: &mut Agent, set: JsValue) -> Result<JsValue, JsError> {
    let entries = set_entries(agent, set)?;
    let values: Vec<Value> = entries.iter().flatten().copied().collect();
    // As in `map_as_array`: the set's own list is what keeps these alive.
    Ok(JsValue(crate::builtins::array::array_from_values(
        agent, &values,
    )?))
}

/// `name` constructed with `args` in the current realm.
fn construct_intrinsic(
    agent: &mut Agent,
    name: &str,
    args: &[JsValue],
) -> Result<JsValue, JsError> {
    let constructor = agent
        .current_realm()?
        .intrinsics
        .get(name)
        .ok_or_else(|| missing_intrinsic(name))?;
    let values: Vec<Value> = args.iter().map(|arg| *arg.value()).collect();
    let constructed = crate::function::construct(agent, &constructor, &values, &constructor)?;
    Ok(JsValue(constructed))
}

/// `name` called with `this` and `args`: the engine's own method, not the
/// property a script could replace.
fn call_intrinsic(
    agent: &mut Agent,
    name: &str,
    this: JsValue,
    args: &[JsValue],
) -> Result<JsValue, JsError> {
    let function = agent
        .current_realm()?
        .intrinsics
        .get(name)
        .ok_or_else(|| missing_intrinsic(name))?;
    let values: Vec<Value> = args.iter().map(|arg| *arg.value()).collect();
    let computed = crate::function::call(agent, &function, this.into_value(), &values)?;
    Ok(JsValue(computed))
}

/// The map's `[[MapData]]`, and the refusal V8's Map surface makes for a value
/// that is not a map.
fn map_entries(agent: &Agent, map: JsValue) -> Result<Vec<crate::agent::MapEntry>, JsError> {
    let object = map.as_object().ok_or_else(not_a_map)?;
    agent.map_entries(object.id()).ok_or_else(not_a_map)
}

fn set_entries(agent: &Agent, set: JsValue) -> Result<Vec<crate::agent::SetEntry>, JsError> {
    let object = set.as_object().ok_or_else(not_a_set)?;
    agent.set_entries(object.id()).ok_or_else(not_a_set)
}

fn not_a_map() -> JsError {
    JsError::new(ErrorKind::TypeError, "value is not a Map".into())
}

fn not_a_set() -> JsError {
    JsError::new(ErrorKind::TypeError, "value is not a Set".into())
}

/// A callable template instance (`ObjectTemplate::SetCallAsFunctionHandler`):
/// the value is a builtin function whose body runs the host's callback, and its
/// object part is where the instance's properties and internal fields go.
///
/// V8 makes the instance itself callable; here the value that is callable is a
/// function whose object part is the instance, which is the same thing from the
/// language's side: `typeof instance` is `"function"`, properties live on it,
/// and a call runs the host's handler. Two narrowings come with it: the builtin
/// carries its `length` property (`create_builtin` always installs one, so a
/// template member named `length` replaces it), and the instance's `[[Prototype]]`
/// is `%Object.prototype%` rather than `%Function.prototype%`, as V8's callable
/// instance has.
pub fn create_callable_instance(agent: &mut Agent, callback: HostFn) -> Result<JsValue, JsError> {
    let prototype = realm_object_prototype(agent)?;
    let call: crux::function::NativeFn = Box::new(move |agent, this, args| {
        // The host trampoline publishes the running window as its token, so the
        // callback has to be inside one.
        let _window = CallbackWindow::enter(agent);
        callback(&FunctionCall {
            agent,
            this,
            args,
            new_target: None,
        })
        .map(JsValue::into_value)
    });
    let function = crux::function::Function::create_builtin(None, 0, call, None, prototype)?;
    Ok(JsValue(Value::Function(function)))
}

/// Whether `prototype` is on `value`'s prototype chain, which is the receiver
/// check `v8::Signature` declares: a method installed with one may only run on
/// an instance of the type the signature names. The walk starts at the value's
/// prototype, so a prototype object is not an instance of itself.
///
/// The chain is the one the engine stores (a proxy's `[[GetPrototypeOf]]`
/// included), so a host object's prototype is what a script would see.
pub fn has_prototype_in_chain(value: JsValue, prototype: JsValue) -> Result<bool, JsError> {
    let Some(prototype) = crate::context::as_object(&prototype.into_value()) else {
        return Ok(false);
    };
    let Some(value) = crate::context::as_object(&value.into_value()) else {
        return Ok(false);
    };
    let mut current = value.get_prototype_of()?;
    while let Some(object) = current {
        if object.ptr_eq(prototype) {
            return Ok(true);
        }
        current = object.get_prototype_of()?;
    }
    Ok(false)
}

/// Host-defined behavior the embedding API exposes. Each callback is
/// optional; `None` falls back to a sensible default (console output to
/// stdout/stderr, the built-in PRNG, no rejection reporting).
#[derive(Default)]
pub struct HostCallbacks {
    /// `console.log` output; defaults to stdout.
    pub console_log: Option<OutputFn>,
    /// `console.info` output; defaults to stdout.
    pub console_info: Option<OutputFn>,
    /// `console.warn` output; defaults to stderr.
    pub console_warn: Option<OutputFn>,
    /// `console.error` output; defaults to stderr.
    pub console_error: Option<OutputFn>,
    /// `console.debug` output; defaults to stdout.
    pub console_debug: Option<OutputFn>,
    /// Replacement source for `Math.random`; `None` keeps the built-in PRNG.
    pub random: Option<RandomFn>,
    /// Called with a description of the rejection when a promise is rejected
    /// without a handler (and again when its first handler is attached).
    pub promise_rejection: Option<OutputFn>,
}

/// Which console method a built-in closure dispatches to.
#[derive(Debug, Clone, Copy)]
enum ConsoleSlot {
    Log,
    Info,
    Warn,
    Error,
    Debug,
}

/// Timer bookkeeping shared between the timer globals and their jobs.
#[derive(Default)]
struct TimerState {
    next_id: u64,
    cancelled: HashMap<u64, bool>,
}

/// The embedding context: an initialized agent plus host globals.
/// A per-file read cap for the host `fs` global.
#[cfg(feature = "fs")]
const MAX_FS_READ_BYTES: u64 = 1 << 28;
/// A per-directory entry cap for `readdirSync`.
#[cfg(feature = "fs")]
const MAX_FS_ENTRIES: usize = 1 << 20;

#[cfg(feature = "fs")]
fn fs_error(path: &str, reason: impl std::fmt::Display) -> JsError {
    JsError::new(ErrorKind::TypeError, format!("fs: {path}: {reason}"))
}

/// Resolve a read/stat/readdir path, requiring it to stay inside `root` when
/// one was granted. Canonicalization resolves symlinks and `..`, so a link
/// pointing outside the root is rejected rather than followed.
#[cfg(feature = "fs")]
fn resolve_fs_read(root: Option<&Path>, path: &str) -> Result<PathBuf, JsError> {
    let Some(root) = root else {
        return Ok(PathBuf::from(path));
    };
    let candidate = if Path::new(path).is_absolute() {
        PathBuf::from(path)
    } else {
        root.join(path)
    };
    let canonical = candidate.canonicalize().map_err(|e| fs_error(path, e))?;
    if !canonical.starts_with(root) {
        return Err(fs_error(path, "outside the allowed root"));
    }
    Ok(canonical)
}

/// Resolve a write path. The parent directory must canonicalize inside the
/// root; an existing target (including a symlink) must also resolve there.
#[cfg(feature = "fs")]
fn resolve_fs_write(root: Option<&Path>, path: &str) -> Result<PathBuf, JsError> {
    let Some(root) = root else {
        return Ok(PathBuf::from(path));
    };
    let candidate = if Path::new(path).is_absolute() {
        PathBuf::from(path)
    } else {
        root.join(path)
    };
    if let Ok(existing) = candidate.canonicalize() {
        if !existing.starts_with(root) {
            return Err(fs_error(path, "outside the allowed root"));
        }
        return Ok(existing);
    }
    let parent = candidate.parent().unwrap_or(root);
    let parent = parent.canonicalize().map_err(|e| fs_error(path, e))?;
    if !parent.starts_with(root) {
        return Err(fs_error(path, "outside the allowed root"));
    }
    let name = candidate
        .file_name()
        .ok_or_else(|| fs_error(path, "not a file path"))?;
    Ok(parent.join(name))
}

/// Which namespace `v8::Module::GetModuleNamespace` asks for
/// (`v8::ModuleImportPhase`). V8 accepts only these two; the source phase
/// answers a Module Source object, which is not a namespace.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModuleNamespacePhase {
    Evaluation,
    Defer,
}

pub struct Context {
    /// Boxed so the agent's address is stable. The GC registers a live agent
    /// by its address (see `Agent::initialize_host_defined_realm`), and this
    /// constructor registers before moving the agent into the context and
    /// returning it by value — an inline agent would leave the registry
    /// pointing at a dead stack slot, so a sibling context's collection would
    /// trace a stale address (use-after-free). `api::Isolate::new` boxes for
    /// the same reason.
    agent: Box<Agent>,
    callbacks: Rc<RefCell<HostCallbacks>>,
    timers: Rc<RefCell<TimerState>>,
}

impl Context {
    /// Create a fresh agent, initialize its realm, and install the
    /// host-defined globals (`console`, timers, the `Math.random` override).
    pub fn new() -> Result<Self, JsError> {
        let mut agent = Box::new(Agent::new());
        agent.initialize_host_defined_realm()?;
        let callbacks = Rc::new(RefCell::new(HostCallbacks::default()));
        agent.host_hooks = Some(Box::new(RejectionHooks {
            callbacks: callbacks.clone(),
            inner: Box::new(NoHooks),
        }));
        let mut context = Context {
            agent,
            callbacks,
            timers: Rc::new(RefCell::new(TimerState::default())),
        };
        context.install_console()?;
        context.install_timers()?;
        context.install_random_override()?;
        Ok(context)
    }

    /// Replace the host callbacks. The console closures read the callbacks
    /// at call time, so changes apply to subsequent calls.
    pub fn set_host_callbacks(&mut self, callbacks: HostCallbacks) {
        *self.callbacks.borrow_mut() = callbacks;
    }

    /// The current callbacks.
    pub fn host_callbacks(&self) -> std::cell::Ref<'_, HostCallbacks> {
        self.callbacks.borrow()
    }

    /// The engine's current async-context id (AsyncLocalStorage/async_hooks).
    pub fn current_async_context(&self) -> usize {
        self.agent.current_async_context()
    }

    /// Set the engine's current async-context id, returning the previous one.
    pub fn set_async_context(&mut self, context: usize) -> usize {
        self.agent.set_async_context(context)
    }

    /// Install custom host hooks; promise-rejection tracking still routes to
    /// [`HostCallbacks::promise_rejection`] before delegating to `hooks`.
    pub fn set_host_hooks(&mut self, hooks: Box<dyn HostHooks>) {
        let rejection = RejectionHooks {
            callbacks: self.callbacks.clone(),
            inner: hooks,
        };
        self.agent.host_hooks = Some(Box::new(rejection));
    }

    /// The underlying agent (advanced use; the spec state lives here).
    pub fn agent(&self) -> &Agent {
        &self.agent
    }

    /// The identity of the realm this context's objects are created in: the
    /// answer `JsObject::realm` gives for one of them. A host compares it with
    /// a value's realm to tell a cross-context access from its own. 0 when the
    /// context has no realm, which only a partly built one can.
    pub fn realm_signifier(&self) -> u32 {
        self.agent.first_realm().map_or(0, |realm| realm.signifier)
    }

    /// The underlying agent, mutably.
    pub fn agent_mut(&mut self) -> &mut Agent {
        &mut self.agent
    }

    /// Attach or detach a debug session (`.notes/chromium-facade.md` section
    /// 14.4).
    ///
    /// The flag is a compile input: the engine emits a debug point per statement
    /// and per loop back edge only under a session, and recompiles its bytecode
    /// on the transition, so a normal run pays nothing for the points.
    pub fn set_debug_attached(&mut self, attached: bool) -> Result<(), JsError> {
        self.agent.set_debug_attached(attached)
    }

    /// Replace the session's breakpoints: source offsets into the text the
    /// running script's spans index.
    ///
    /// An offset alone is ambiguous across scripts, because every script's spans
    /// start at zero; a host with more than one script uses
    /// [`Context::set_script_breakpoints`].
    pub fn set_breakpoints(&mut self, offsets: &[u32]) {
        self.agent.set_breakpoints(offsets);
    }

    /// Replace the session's breakpoints with ones that name their script, as
    /// returned by [`Context::script_identity`].
    pub fn set_script_breakpoints(&mut self, breakpoints: &[(u64, u32)]) {
        self.agent.set_script_breakpoints(breakpoints);
    }

    /// The engine's identity for a piece of source text: what a breakpoint
    /// names so it cannot fire in another script. Derived from the text, so the
    /// host needs no registry of its own.
    pub fn script_identity(&self, source: &str) -> u64 {
        Agent::script_identity(source)
    }

    /// The debug points a script's body carries, as `(start, end)` source
    /// offsets: what resolving a line-and-column breakpoint needs, since the
    /// engine matches a point by its own offset exactly.
    pub fn debug_points(&self, source: &str) -> Result<Vec<(u32, u32)>, JsError> {
        crate::eval::debug_points(&self.agent, source)
    }

    /// Ask the run to stop at its next debug point (`Debugger.pause`).
    pub fn request_pause(&mut self) {
        self.agent.request_pause();
    }

    /// The parked run's reason and position, when a session stopped one.
    pub fn paused(&self) -> Option<PauseInfo> {
        let reason = self.agent.paused_reason()?;
        Some(PauseInfo {
            reason,
            position: self.agent.paused_position(),
        })
    }

    /// Ask the next resume to stop after one step (`Debugger.stepOver`,
    /// `stepInto`, `stepOut`). The resume is what performs it.
    pub fn request_step(&mut self, mode: StepMode) {
        self.agent.request_step(mode);
    }

    /// Continue the parked run, answering the value its script completes with.
    pub fn resume_paused(&mut self) -> Result<JsValue, JsError> {
        crate::eval::resume_paused(&mut self.agent).map(JsValue)
    }

    /// Evaluate `source` at the stopped position
    /// (`Debugger.evaluateOnCallFrame`): a direct eval under the paused run's
    /// own context and strictness, against the innermost parked activation.
    pub fn evaluate_paused(&mut self, source: &str) -> Result<JsValue, JsError> {
        crate::eval::evaluate_paused(&mut self.agent, source).map(JsValue)
    }

    /// Evaluate `source` at the `level`-th parked activation, innermost first:
    /// the frame a protocol client names when it asks for one that is not the
    /// halted one. A caller's locals are its own, and an assignment writes back
    /// into that activation's frame.
    pub fn evaluate_paused_at(&mut self, level: usize, source: &str) -> Result<JsValue, JsError> {
        crate::eval::evaluate_paused_at(&mut self.agent, level, source).map(JsValue)
    }

    /// The scopes of the parked run's `level`-th activation, innermost first:
    /// the bindings a debugger's scope panel lists (`Debugger.paused`'s
    /// `scopeChain`). Empty when nothing is parked.
    pub fn paused_scopes(&self, level: usize) -> Result<Vec<ScopeView>, JsError> {
        let scopes = crate::eval::paused_scopes(&self.agent, level)?;
        Ok(scopes
            .into_iter()
            .map(|scope| ScopeView {
                kind: scope.kind,
                name: scope.name,
                bindings: scope
                    .bindings
                    .into_iter()
                    .map(|binding| BindingView {
                        name: binding.name.to_string_lossy(),
                        value: binding.value.map(JsValue),
                    })
                    .collect(),
            })
            .collect())
    }

    /// `value`'s own properties, in the engine's own-property order: what
    /// `Runtime.getProperties` answers. An accessor reports no value, because a
    /// listing must not run code.
    pub fn own_properties(&self, value: JsValue) -> Result<Vec<OwnPropertyView>, JsError> {
        let properties = crate::eval::own_properties(&value.0)?;
        Ok(properties
            .into_iter()
            .map(|property| OwnPropertyView {
                name: property.name.map(|name| name.to_string_lossy()),
                symbol: property.symbol,
                value: property.value.map(JsValue),
                accessor: property.accessor,
                enumerable: property.enumerable,
                writable: property.writable,
                configurable: property.configurable,
            })
            .collect())
    }

    /// Write this realm's state as a snapshot blob.
    ///
    /// The blob carries the realm's global bindings (`realm_global`), which is
    /// where `eval`'s top-level `const`/`let`/function declarations live. It
    /// carries no host callbacks: this narrow entry point passes no
    /// `snapshot::HostCallbacks` table, so a realm holding a Rust callback
    /// refuses the write and names it.
    pub fn write_snapshot(&mut self) -> Result<Vec<u8>, String> {
        self.write_snapshot_with_modules(&[])
    }

    /// Write this realm's state and the given module records as a snapshot
    /// blob.
    ///
    /// The realm's state is written as [`Context::write_snapshot`] writes it;
    /// each module in `modules` is written as an item in the order given, so
    /// [`read_snapshot_with_modules`](Self::read_snapshot_with_modules) hands
    /// them back in the same order. A module travels with its source, the name
    /// it was compiled under, its status, its environment and its evaluation
    /// error: an evaluated module comes back evaluated, with its exports in the
    /// environment they live in, and the name is the key it can be registered
    /// under with [`register_module`](Self::register_module). Compile modules
    /// with the specifier as their name (`compile_module(specifier,
    /// Some(specifier), source)`) for that to be the specifier a host resolves.
    ///
    /// No host callbacks travel, as with [`Context::write_snapshot`]: a realm
    /// holding a Rust callback (or a global holding a module namespace, which
    /// is not a carryable value) refuses the write and names the offending
    /// value.
    pub fn write_snapshot_with_modules(&mut self, modules: &[JsModule]) -> Result<Vec<u8>, String> {
        let realm = self
            .agent
            .current_realm()
            .map_err(|error| error.to_string())?;
        let items: Vec<crate::snapshot::SnapshotItem> = modules
            .iter()
            .map(|module| crate::snapshot::SnapshotItem::Module(module.as_api_module()))
            .collect();
        let slots = [crate::snapshot::Slot {
            index: 0,
            realm,
            items: &items,
            realm_global: true,
        }];
        let agent = &mut *self.agent;
        crux::function::with_agent(agent as *mut Agent as *mut (), || {
            crate::snapshot::encode_slots(agent, &slots, &[], None)
                .map_err(|error| error.to_string())
        })
    }

    /// Restore a blob written by [`Context::write_snapshot`] onto this realm's
    /// global. A blob for another realm's builtins or word size is refused.
    pub fn read_snapshot(&mut self, bytes: &[u8]) -> Result<(), String> {
        let modules = self.read_snapshot_with_modules(bytes)?;
        if modules.is_empty() {
            Ok(())
        } else {
            Err("the snapshot carries module records; use `read_snapshot_with_modules`".to_owned())
        }
    }

    /// The module records this realm has loaded, keyed by the specifier that
    /// resolved them, ordered by specifier and de-duplicated by record
    /// identity. [`write_snapshot_with_modules`](Self::write_snapshot_with_modules)
    /// takes this list to carry a realm's module graph; the order is
    /// deterministic, so identical graphs write identical blobs.
    pub fn loaded_modules(&self) -> Result<Vec<JsModule>, String> {
        let realm = self
            .agent
            .current_realm()
            .map_err(|error| error.to_string())?;
        let entries: Vec<(String, Handle<SourceTextModule>)> = realm
            .loaded_modules
            .borrow()
            .iter()
            .map(|(key, module)| (key.to_string_lossy(), *module))
            .collect();
        let mut entries = entries;
        entries.sort_by(|left, right| {
            left.0
                .cmp(&right.0)
                .then_with(|| left.1.as_any().addr().cmp(&right.1.as_any().addr()))
        });
        let mut seen = std::collections::HashSet::new();
        let mut modules = Vec::with_capacity(entries.len());
        for (_, module) in entries {
            if seen.insert(module.as_any().addr()) {
                modules.push(JsModule::new(module));
            }
        }
        Ok(modules)
    }

    /// Restore a blob written by [`Context::write_snapshot_with_modules`] onto
    /// this realm: its global state is applied and the module records the blob
    /// carries are rebuilt and handed back in the order they were written. A
    /// blob for another realm's builtins or word size is refused.
    ///
    /// Each rebuilt module keeps the state it was captured in (its status,
    /// environment and evaluation error) and the name it was written under
    /// ([`JsModule::name`]). Register a module under that specifier with
    /// [`register_module`](Self::register_module) for later imports to resolve
    /// to it; a module captured evaluated answers its namespace from the
    /// environment it carries.
    pub fn read_snapshot_with_modules(&mut self, bytes: &[u8]) -> Result<Vec<JsModule>, String> {
        let realm = self
            .agent
            .current_realm()
            .map_err(|error| error.to_string())?;
        let agent = &mut *self.agent;
        let items = crux::function::with_agent(agent as *mut Agent as *mut (), || {
            crate::snapshot::decode_slot(agent, &realm, bytes, 0, &[], None)
        })
        .map_err(|error| error.to_string())?
        .ok_or_else(|| "the snapshot carries no state for this realm's slot".to_owned())?;
        let mut modules = Vec::with_capacity(items.len());
        for item in items {
            match item {
                crate::snapshot::SnapshotItem::Module(module) => {
                    modules.push(JsModule::new(module.handle()));
                }
                crate::snapshot::SnapshotItem::Value(_) => {
                    return Err(
                        "the snapshot carries a value item where a module was expected".to_owned(),
                    );
                }
            }
        }
        Ok(modules)
    }

    /// Toggle `--gc-stress`: collect at every safe point (script boundary /
    /// job-queue drain) instead of only on heap growth (.notes/gc-plan.md
    /// GC-1 slice 3; GC-2 hardens the root audit under it).
    pub fn set_gc_stress(&mut self, enabled: bool) {
        self.agent.set_gc_stress(enabled);
    }

    /// Toggle `--gc-verify`: run a full precise mark after every minor
    /// collection and fail loudly if anything it would sweep is reachable
    /// (A3's self-check; `--gc-stress` implies it).
    pub fn set_gc_verify(&mut self, enabled: bool) {
        self.agent.set_gc_verify(enabled);
    }

    /// A5 `--nursery-threshold N`: the young-cohort size that paces a minor
    /// collection at a safe point (nursery sizing).
    pub fn set_nursery_threshold(&mut self, threshold: usize) {
        self.agent.set_nursery_threshold(threshold);
    }

    /// A5 `--nursery-stress`: a minor collection at every safe point, the mode
    /// that exercises the barrier's old->young edges (and turns both verifiers
    /// on).
    pub fn set_nursery_stress(&mut self, enabled: bool) {
        self.agent.set_nursery_stress(enabled);
    }

    /// A5 `--gc-trace`: per-collection telemetry (level, pause, live/young/
    /// remembered counts, swept) printed per collection and summarized at exit.
    /// Zero cost when off.
    pub fn set_gc_trace(&mut self, enabled: bool) {
        crux::heap::set_gc_trace(enabled);
    }

    /// `--precise-roots`: retained for command-line compatibility. Precise
    /// roots are now the only mode — the conservative native-stack scan has
    /// been removed — so this is a no-op. See `.notes/gc-redesign.md`.
    pub fn set_precise_roots(&mut self, enabled: bool) {
        crux::heap::set_precise_roots(enabled);
    }

    /// `--max-old-space N`: bound the truthfully accounted heap (arena boxes
    /// plus out-of-line payload). A collection that leaves it above the ceiling
    /// terminates the run.
    pub fn set_max_old_space(&mut self, bytes: usize) {
        self.agent.set_max_old_space(bytes);
    }

    /// Set the young generation's byte ceiling (`worker_threads`'
    /// `resourceLimits.maxYoungGenerationSizeMb`): the minor-collection byte
    /// threshold scales from this instead of the default 16 MiB; `0` restores
    /// the default. Exceeding it paces a minor collection, it is not a hard
    /// out-of-memory.
    pub fn set_max_young_space(&mut self, bytes: usize) {
        self.agent.set_young_generation_limit(bytes);
    }

    /// Set the realm's `[[CanBlock]]`: whether `Atomics.wait` may suspend this
    /// agent on a shared buffer (`false` by default, the main thread's value;
    /// true for an agent that runs on its own thread, like Slag's own worker
    /// agents). `Atomics.notify` on another agent wakes a blocked waiter
    /// through the process-wide waiter registry.
    pub fn set_can_block(&mut self, can_block: bool) {
        self.agent.can_block = can_block;
    }

    /// The realm's global object.
    pub fn global(&self) -> Result<JsObject, JsError> {
        Ok(JsObject(self.agent.current_realm()?.global_object))
    }

    /// Define an own data property on the global object.
    pub fn set_global(&mut self, name: &str, value: JsValue) -> Result<(), JsError> {
        let global = self.agent.current_realm()?.global_object;
        global.create_data_property_or_throw(&JsString::from_utf8(name), value.into_value())?;
        Ok(())
    }

    /// CreateBuiltinFunction (spec 10.2.3) over a Rust closure: a
    /// non-constructible callable value linked to this realm's
    /// `%Function.prototype%`.
    ///
    /// The result is rooted only by the host's own frame until it is defined on
    /// a reachable object, so a host that stores it in native heap memory must
    /// install it (via [`Context::set_global`], [`Context::register_fn`], or
    /// [`JsObject::set`]) before the next evaluation.
    pub fn create_function(
        &self,
        name: &str,
        length: u32,
        callback: HostFn,
    ) -> Result<JsValue, JsError> {
        let function = build_host_fn(
            realm_function_prototype(&self.agent)?,
            Some(JsString::from_utf8(name)),
            length as u64,
            callback,
        )?;
        Ok(JsValue(Value::Function(function)))
    }

    /// CreateBuiltinFunction (spec 10.2.3) over a Rust closure with a
    /// [[Construct]]: a host constructor. `new C(...)` creates an instance
    /// inheriting from the constructor's `.prototype` and passes it as the
    /// callback's `this` ([`FunctionCall::is_construct`] is then true). A plain
    /// `C(...)` call runs the same callback with the caller's `this`.
    ///
    /// `.prototype` follows MakeConstructor (spec 10.2.5): writable and
    /// non-enumerable on the constructor, with a `constructor` link back on the
    /// prototype object. Returning an object from the callback replaces the
    /// instance, matching ordinary `[[Construct]]`.
    pub fn create_constructor(
        &self,
        name: &str,
        length: u32,
        callback: HostFn,
    ) -> Result<JsValue, JsError> {
        let function_prototype = realm_function_prototype(&self.agent)?;
        let object_prototype = realm_object_prototype(&self.agent)?;
        let prototype_object = CruxObject::ordinary_object_create(object_prototype);

        let callback = Rc::new(callback);
        let call_callback = Rc::clone(&callback);
        let call: NativeFn = Box::new(move |agent, this, args| {
            call_callback(&FunctionCall {
                agent,
                this,
                args,
                new_target: None,
            })
            .map(JsValue::into_value)
        });
        let construct_callback = Rc::clone(&callback);
        let construct: NativeCtor = Box::new(move |agent, new_target, args| {
            let instance = match prototype_of(new_target) {
                Some(prototype) => {
                    Value::Object(CruxObject::ordinary_object_create(Some(prototype)))
                }
                None => {
                    return Err(JsError::new(
                        ErrorKind::TypeError,
                        "host constructor has no .prototype".into(),
                    ));
                }
            };
            let result = construct_callback(&FunctionCall {
                agent,
                this: &instance,
                args,
                new_target: Some(new_target),
            })?;
            let raw = result.into_value();
            // OrdinaryConstruct (spec 10.2.2): an object result replaces the
            // instance, a primitive result yields the instance.
            Ok(if raw.is_object() || raw.is_function() {
                raw
            } else {
                instance
            })
        });

        let function = Function::create_builtin(
            Some(JsString::from_utf8(name)),
            length as u64,
            call,
            Some(construct),
            function_prototype,
        )?;
        function.define_property(
            &JsString::from_utf8("prototype"),
            &PropertyDescriptor {
                value: Some(Value::Object(prototype_object)),
                writable: Some(true),
                get: None,
                set: None,
                enumerable: Some(false),
                configurable: Some(false),
            },
        )?;
        prototype_object.define_property_or_throw(
            &JsString::from_utf8("constructor"),
            &PropertyDescriptor {
                value: Some(Value::Function(function)),
                writable: Some(true),
                get: None,
                set: None,
                enumerable: Some(false),
                configurable: Some(true),
            },
        )?;
        Ok(JsValue(Value::Function(function)))
    }

    /// Like [`create_constructor`](Self::create_constructor), but the instance
    /// shape is the host's: `prototype` is the object `new` inherits from
    /// (`v8::FunctionTemplate::InstanceTemplate`'s instance), and each instance
    /// carries `internal_fields` and the API-wrapper bit before the callback
    /// runs.
    pub fn create_template_constructor(
        &self,
        name: &str,
        length: u32,
        instance: TemplateInstance,
        callback: HostFn,
    ) -> Result<JsValue, JsError> {
        let TemplateInstance {
            prototype,
            internal_fields,
            api_wrapper,
            allow_construction,
        } = instance;
        let prototype = prototype.0;
        let function_prototype = realm_function_prototype(&self.agent)?;
        let callback = Rc::new(callback);
        let call_callback = Rc::clone(&callback);
        let call: NativeFn = Box::new(move |agent, this, args| {
            call_callback(&FunctionCall {
                agent,
                this,
                args,
                new_target: None,
            })
            .map(JsValue::into_value)
        });
        let construct: Option<NativeCtor> = if allow_construction {
            let construct_callback = Rc::clone(&callback);
            Some(Box::new(move |agent, new_target, args| {
                let instance = CruxObject::ordinary_object_create(Some(prototype));
                if internal_fields > 0 || api_wrapper {
                    instance.set_internal_fields(internal_fields, api_wrapper);
                }
                let this = Value::Object(instance);
                let result = construct_callback(&FunctionCall {
                    agent,
                    this: &this,
                    args,
                    new_target: Some(new_target),
                })?;
                let raw = result.into_value();
                Ok(if raw.is_object() || raw.is_function() {
                    raw
                } else {
                    this
                })
            }))
        } else {
            None
        };

        let function = Function::create_builtin(
            Some(JsString::from_utf8(name)),
            length as u64,
            call,
            construct,
            function_prototype,
        )?;
        function.define_property(
            &JsString::from_utf8("prototype"),
            &PropertyDescriptor {
                value: Some(Value::Object(prototype)),
                writable: Some(true),
                get: None,
                set: None,
                enumerable: Some(false),
                configurable: Some(false),
            },
        )?;
        prototype.define_property_or_throw(
            &JsString::from_utf8("constructor"),
            &PropertyDescriptor {
                value: Some(Value::Function(function)),
                writable: Some(true),
                get: None,
                set: None,
                enumerable: Some(false),
                configurable: Some(true),
            },
        )?;
        Ok(JsValue(Value::Function(function)))
    }

    /// The object's prototype (`Object::GetPrototype`).
    pub fn object_prototype(&self, value: &JsValue) -> Result<Option<JsValue>, JsError> {
        let Some(object) = value.0.as_object() else {
            return Err(JsError::new(ErrorKind::TypeError, "not an object".into()));
        };
        object
            .get_prototype_of()
            .map(|proto| proto.map(|proto| JsValue(Value::Object(proto))))
    }

    /// Set the object's prototype (`Object::SetPrototype`); a null prototype
    /// detaches it. Answers whether the change took.
    pub fn set_object_prototype(
        &self,
        value: &JsValue,
        prototype: &JsValue,
    ) -> Result<bool, JsError> {
        let Some(object) = value.0.as_object() else {
            return Ok(false);
        };
        object.set_prototype_of(prototype.0.as_object())
    }

    /// A plain object inheriting `%Object.prototype%` — a namespace to hang
    /// host functions on (no `eval("({})")` needed).
    pub fn create_object(&self) -> Result<JsObject, JsError> {
        Ok(JsObject(CruxObject::ordinary_object_create(
            realm_object_prototype(&self.agent)?,
        )))
    }

    /// An array of `length` holes.
    pub fn create_array_with_length(&self, length: u32) -> Result<JsValue, JsError> {
        Ok(JsValue(Value::Object(
            crate::builtins::array::array_create(&self.agent, f64::from(length))?,
        )))
    }

    /// An object whose internal methods go to `ops` with ordinary fallback
    /// (`v8::ObjectTemplate::NewInstance` for a template with a handler): a
    /// property read, a `Has`, a set, a delete, or a key walk consults the host
    /// first and runs the ordinary method when it answers "not intercepted".
    /// The object inherits `%Object.prototype%`, and `ops` is shared with any
    /// other object built from it.
    pub fn create_host_object(
        &self,
        ops: Rc<dyn crux::host::HostOps>,
    ) -> Result<JsObject, JsError> {
        Ok(JsObject(CruxObject::host_object_create(
            ops,
            realm_object_prototype(&self.agent)?,
        )))
    }

    /// A capability in this realm (`v8::Promise::Resolver::New`): the promise
    /// plus the resolving and rejecting functions the engine keeps a pair for.
    pub fn promise_capability(&mut self) -> Result<PromiseHandles, JsError> {
        promise_capability(self.agent_mut())
    }

    /// `promise.then(on_fulfilled, on_rejected)` through the engine's own
    /// PerformPromiseThen, answering the derived promise (`v8::Promise::Then2`).
    /// A side the host did not give is *undefined*, which the engine reads as
    /// "no handler".
    pub fn promise_then(
        &mut self,
        promise: JsValue,
        on_fulfilled: JsValue,
        on_rejected: JsValue,
    ) -> Result<JsValue, JsError> {
        promise_then(self.agent_mut(), promise, on_fulfilled, on_rejected)
    }

    /// Call a resolving function (`v8::Promise::Resolver::Resolve`/`Reject`),
    /// answering whether this call settled the promise.
    pub fn promise_settle(&mut self, function: JsValue, value: JsValue) -> Result<bool, JsError> {
        promise_settle(self.agent_mut(), function, value)
    }

    /// The promise's state (`v8::Promise::State`).
    pub fn promise_state(&self, promise: JsValue) -> Result<PromiseState, JsError> {
        promise_state(&self.agent, promise)
    }

    /// The promise's result value (`v8::Promise::Result`): the settled value,
    /// or *undefined* while pending.
    pub fn promise_result(&self, promise: JsValue) -> Result<JsValue, JsError> {
        promise_result(&self.agent, promise)
    }

    /// A callable instance (`ObjectTemplate::SetCallAsFunctionHandler`): a
    /// builtin whose body is `callback`, with its object part carrying the
    /// instance's members.
    pub fn create_callable_instance(&mut self, callback: HostFn) -> Result<JsValue, JsError> {
        create_callable_instance(self.agent_mut(), callback)
    }

    /// `Promise.resolve(value)` in this realm (`v8::Promise::Resolve`).
    pub fn promise_resolved(&mut self, value: JsValue) -> Result<JsValue, JsError> {
        promise_resolved(self.agent_mut(), value)
    }

    /// `Promise.reject(reason)` in this realm (`v8::Promise::Reject`).
    pub fn promise_rejected(&mut self, reason: JsValue) -> Result<JsValue, JsError> {
        promise_rejected(self.agent_mut(), reason)
    }

    /// Mark the promise handled (`v8::Promise::MarkAsHandled`).
    pub fn promise_mark_handled(&self, promise: JsValue) -> Result<(), JsError> {
        promise_mark_handled(&self.agent, promise)
    }

    /// Whether `prototype` is on `value`'s prototype chain (`v8::Signature`'s
    /// receiver check).
    pub fn has_prototype_in_chain(
        &self,
        value: JsValue,
        prototype: JsValue,
    ) -> Result<bool, JsError> {
        has_prototype_in_chain(value, prototype)
    }

    /// A fresh `Map` in this realm (`v8::Map::New`).
    pub fn new_map(&mut self) -> Result<JsValue, JsError> {
        new_map(self.agent_mut())
    }

    /// `map.set(key, value)` (`v8::Map::Set`).
    pub fn map_set(&mut self, map: JsValue, key: JsValue, value: JsValue) -> Result<(), JsError> {
        map_set(self.agent_mut(), map, key, value)
    }

    /// `map.get(key)` (`v8::Map::Get`).
    pub fn map_get(&mut self, map: JsValue, key: JsValue) -> Result<JsValue, JsError> {
        map_get(self.agent_mut(), map, key)
    }

    /// `map.has(key)` (`v8::Map::Has`).
    pub fn map_has(&mut self, map: JsValue, key: JsValue) -> Result<bool, JsError> {
        map_has(self.agent_mut(), map, key)
    }

    /// `map.delete(key)` (`v8::Map::Delete`).
    pub fn map_delete(&mut self, map: JsValue, key: JsValue) -> Result<bool, JsError> {
        map_delete(self.agent_mut(), map, key)
    }

    /// `map.clear()` (`v8::Map::Clear`).
    pub fn map_clear(&mut self, map: JsValue) -> Result<(), JsError> {
        map_clear(self.agent_mut(), map)
    }

    /// The map's live entry count (`v8::Map::Size`).
    pub fn map_size(&self, map: JsValue) -> Result<u32, JsError> {
        map_size(&self.agent, map)
    }

    /// The map's entries flattened to `[key, value, ...]` (`v8::Map::AsArray`).
    pub fn map_as_array(&mut self, map: JsValue) -> Result<JsValue, JsError> {
        map_as_array(self.agent_mut(), map)
    }

    /// A fresh `Set` in this realm (`v8::Set::New`).
    pub fn new_set(&mut self) -> Result<JsValue, JsError> {
        new_set(self.agent_mut())
    }

    /// `set.add(value)` (`v8::Set::Add`).
    pub fn set_add(&mut self, set: JsValue, value: JsValue) -> Result<(), JsError> {
        set_add(self.agent_mut(), set, value)
    }

    /// `set.has(value)` (`v8::Set::Has`).
    pub fn set_has(&mut self, set: JsValue, value: JsValue) -> Result<bool, JsError> {
        set_has(self.agent_mut(), set, value)
    }

    /// `set.delete(value)` (`v8::Set::Delete`).
    pub fn set_delete(&mut self, set: JsValue, value: JsValue) -> Result<bool, JsError> {
        set_delete(self.agent_mut(), set, value)
    }

    /// `set.clear()` (`v8::Set::Clear`).
    pub fn set_clear(&mut self, set: JsValue) -> Result<(), JsError> {
        set_clear(self.agent_mut(), set)
    }

    /// The set's live element count (`v8::Set::Size`).
    pub fn set_size(&self, set: JsValue) -> Result<u32, JsError> {
        set_size(&self.agent, set)
    }

    /// The set's elements as an array (`v8::Set::AsArray`).
    pub fn set_as_array(&mut self, set: JsValue) -> Result<JsValue, JsError> {
        set_as_array(self.agent_mut(), set)
    }

    /// [[Get]] a property by the key value a host built (`v8::Object::Get`):
    /// ToPropertyKey runs through the agent, so a numeric or object key reads the
    /// property the language would.
    pub fn get_property(&mut self, object: JsValue, key: JsValue) -> Result<JsValue, JsError> {
        let base = object.into_value();
        let key_value = key.into_value();
        let key = crate::context::to_property_key(self.agent_mut(), &key_value)?;
        crate::context::get_property_key(self.agent_mut(), &base, &key, base).map(JsValue)
    }

    /// [[Set]] a property by the key value a host built (`v8::Object::Set`),
    /// throwing on failure as V8's throwing mode does.
    pub fn set_property(
        &mut self,
        object: JsValue,
        key: JsValue,
        value: JsValue,
    ) -> Result<(), JsError> {
        let key_value = key.into_value();
        let key = crate::context::to_property_key(self.agent_mut(), &key_value)?;
        let Some(object) = object.as_object() else {
            return Err(JsError::new(
                ErrorKind::TypeError,
                "value is not an object".into(),
            ));
        };
        object.0.set_key(&key, value.into_value(), true)?;
        Ok(())
    }

    /// [[HasProperty]] by the key value a host built (`v8::Object::Has`): the
    /// own property, then the prototype chain.
    pub fn has_property(&mut self, object: JsValue, key: JsValue) -> Result<bool, JsError> {
        let key_value = key.into_value();
        let key = crate::context::to_property_key(self.agent_mut(), &key_value)?;
        let Some(object) = object.as_object() else {
            return Err(JsError::new(
                ErrorKind::TypeError,
                "value is not an object".into(),
            ));
        };
        object.0.has_property_key(&key)
    }

    /// [[Delete]] by the key value a host built (`v8::Object::Delete`): `true`
    /// once the property is gone, including when it was never there.
    pub fn delete_property(&mut self, object: JsValue, key: JsValue) -> Result<bool, JsError> {
        let key_value = key.into_value();
        let key = crate::context::to_property_key(self.agent_mut(), &key_value)?;
        let Some(object) = object.as_object() else {
            return Err(JsError::new(
                ErrorKind::TypeError,
                "value is not an object".into(),
            ));
        };
        object.0.delete_key(&key)
    }

    /// The object's own named property, with no interceptor and no prototype
    /// walk, and an own accessor's getter run on this object
    /// (`v8::Object::GetRealNamedProperty`). `None` when the object has no such
    /// own property.
    pub fn get_own_property(
        &mut self,
        object: JsValue,
        key: JsValue,
    ) -> Result<Option<JsValue>, JsError> {
        get_own_property_with(self.agent_mut(), object, key)
    }

    /// The kind of `object`'s own property named by `key`, `None` when it has no
    /// own property there (`v8::Object::HasRealNamedProperty` and its siblings).
    /// No interceptor and no prototype is consulted. An array-index key is
    /// reported as indexed: the engine keeps one own-property store, so the
    /// split follows the key's shape rather than which store V8 keeps it in.
    pub fn own_property_kind(
        &mut self,
        object: JsValue,
        key: JsValue,
    ) -> Result<Option<OwnProperty>, JsError> {
        own_property_kind_with(self.agent_mut(), object, key)
    }

    /// A fresh dense array inheriting `%Array.prototype%` with one own data
    /// property per value — `Array.isArray` is true and `length` is
    /// `values.len()` (no `eval("[]")` needed; the array and its elements are
    /// the only allocations).
    pub fn create_array(&self, values: &[JsValue]) -> Result<JsValue, JsError> {
        // SAFETY: `JsValue` is `#[repr(transparent)]` over `Value`, so the slice
        // shares a layout; `array_from_values` consumes it before returning.
        let values =
            unsafe { std::slice::from_raw_parts(values.as_ptr() as *const Value, values.len()) };
        Ok(JsValue(crate::builtins::array::array_from_values(
            &self.agent,
            values,
        )?))
    }

    /// Define an accessor property on `target` whose getter and/or setter are
    /// host functions (spec 7.3.6, an own accessor descriptor).
    ///
    /// Each callback receives the receiver of the property access as `this`;
    /// a setter receives the assigned value as its first argument, and a
    /// getter's return value is the property's value. The property is
    /// enumerable and configurable (the [`JsObject::set`] attribute analogue).
    pub fn define_accessor(
        &self,
        target: &JsObject,
        key: &str,
        get: Option<HostFn>,
        set: Option<HostFn>,
    ) -> Result<(), JsError> {
        let property = PropertyKey::from_js_string(&JsString::from_utf8(key));
        self.define_accessor_key(target, &property, key, get, set, 0)
    }

    /// The key-value form of [`define_accessor`](Self::define_accessor), for a
    /// symbol key or a name a host holds as a value
    /// (`v8::ObjectTemplate::SetAccessor`).
    pub fn define_accessor_key(
        &self,
        target: &JsObject,
        key: &PropertyKey,
        label: &str,
        get: Option<HostFn>,
        set: Option<HostFn>,
        attributes: u8,
    ) -> Result<(), JsError> {
        define_accessor_with(
            realm_function_prototype(&self.agent)?,
            target,
            key,
            label,
            get,
            set,
            attributes,
        )
    }

    /// Create a host function and define it on the global object (the
    /// [`Context::set_global`] attribute choice). The function is rooted before
    /// this returns.
    pub fn register_fn(
        &mut self,
        name: &str,
        length: u32,
        callback: HostFn,
    ) -> Result<JsValue, JsError> {
        let function = self.create_function(name, length, callback)?;
        self.set_global(name, function.clone())?;
        Ok(function)
    }

    /// Evaluate a Script in the global scope (spec 16.1.4-16.1.6) and drain
    /// the job queues, returning the script's completion value.
    pub fn eval(&mut self, source: &str) -> Result<JsValue, JsError> {
        let value = self.agent.run_script(source)?;
        self.drain_jobs_keeping(value)?;
        Ok(JsValue(value))
    }

    /// Drain every queued job (`Isolate::PerformMicrotaskCheckpoint`), answering
    /// whether anything was queued: a microtask, a promise reaction, or a due
    /// timer. What `Platform::PumpMessageLoop` reports as "ran a task".
    pub fn drain_jobs(&mut self) -> Result<bool, JsError> {
        let queued = !self.agent.job_queues_empty();
        self.agent.run_jobs()?;
        Ok(queued)
    }

    /// Whether a job is queued. Reads only, so a caller that cannot borrow the
    /// context (a callback) can still ask.
    pub fn has_pending_jobs(&self) -> bool {
        !self.agent.job_queues_empty()
    }

    /// Give this context's realm its own microtask queue
    /// (`v8::ContextOptions::microtask_queue`). The id is a host queue's
    /// (`Agent::new_microtask_queue`), so this context's promise jobs stop going
    /// to the isolate's default queue and the host drains them itself.
    pub fn set_microtask_queue(&self, id: u32) -> Result<(), JsError> {
        let realm = self.agent.current_realm()?;
        realm.microtask_queue.set(Some(id));
        Ok(())
    }

    /// A queue the host drains itself (`v8::MicrotaskQueue::New`).
    pub fn new_microtask_queue(&mut self, policy: crate::api::MicrotasksPolicy) -> u32 {
        self.agent.new_microtask_queue(policy)
    }

    /// Release a host queue (`v8::MicrotaskQueue`'s destructor).
    pub fn release_microtask_queue(&mut self, id: u32) {
        self.agent.release_microtask_queue(id);
    }

    /// Run one queue's jobs to completion (`v8::MicrotaskQueue::PerformCheckpoint`):
    /// only that queue, leaving the isolate's other jobs where they are.
    pub fn run_microtask_queue(&mut self, id: u32) -> Result<(), JsError> {
        self.agent.run_microtask_queue(id)
    }

    /// Evaluate a Script WITHOUT draining the job queues. Pending microtasks
    /// and timers stay queued until the caller runs [`Context::run_jobs`]; a
    /// host binding that stringifies the completion before the drain avoids
    /// holding a live value across the jobs' GC points.
    pub fn eval_script(&mut self, source: &str) -> Result<JsValue, JsError> {
        Ok(JsValue(self.agent.run_script(source)?))
    }

    /// Parse `source` without running it (`v8::Script::Compile`). A syntax error
    /// is returned here, which is what lets a host report a compile failure
    /// separately from a runtime one.
    pub fn compile_script(&self, source: &str) -> Result<CompiledScript, JsError> {
        self.compile_script_named(source, None)
    }

    /// [`compile_script`](Self::compile_script) for a script the host named:
    /// `name` is `ScriptOrigin::ResourceName`, which the run keeps so a frame
    /// of this script answers it (`v8::StackFrame::GetScriptName`) and so an
    /// `import()` written here has a referrer.
    pub fn compile_script_named(
        &self,
        source: &str,
        name: Option<&str>,
    ) -> Result<CompiledScript, JsError> {
        // A compile is a context-scoped operation (`v8::Script::Compile`), so a
        // context without a realm still fails here rather than at the run.
        self.agent.current_realm()?;
        Ok(CompiledScript {
            code: Some(parser::parse_script(source)?),
            source: source.to_string(),
            name: name.filter(|name| !name.is_empty()).map(str::to_string),
        })
    }

    /// Run a script [`compile_script`](Self::compile_script) parsed
    /// (`v8::Script::Run`). The parse is not repeated: the artifact keeps the
    /// program `compile_script` produced, so the run only builds the script
    /// record and evaluates. A syntax error was already reported at compile, so
    /// a failure here is a runtime one — unless the parse was released by
    /// [`CompiledScript::compact`], in which case it is parsed again here.
    pub fn run_compiled_script(&mut self, script: &CompiledScript) -> Result<JsValue, JsError> {
        let name = script.name.as_deref().map(JsString::from_utf8);
        let code = match &script.code {
            Some(code) => code.clone(),
            None => parser::parse_script(&script.source)?,
        };
        let value = self.agent.run_parsed_script(code, &script.source, name)?;
        Ok(JsValue(value))
    }

    /// Like [`Context::eval`], parsing with the JSX extension enabled: JSX
    /// elements desugar to `rlx.h(...)` calls at parse time.
    pub fn eval_jsx(&mut self, source: &str) -> Result<JsValue, JsError> {
        let value = self.agent.run_script_jsx(source)?;
        self.drain_jobs_keeping(value)?;
        Ok(JsValue(value))
    }

    /// Like [`Context::eval`], parsing with the JSX extension enabled and the
    /// given lowering configuration (for example `React.createElement`).
    pub fn eval_with_jsx(
        &mut self,
        source: &str,
        config: &parser::JsxConfig,
    ) -> Result<JsValue, JsError> {
        let value = self.agent.run_script_with_jsx(source, config)?;
        self.drain_jobs_keeping(value)?;
        Ok(JsValue(value))
    }

    /// Set the JSX configuration used for new script and module compiles on
    /// this context's agent; `None` disables JSX.
    pub fn set_jsx_config(&mut self, config: Option<parser::JsxConfig>) {
        self.agent.set_jsx_config(config);
    }

    /// The JSX configuration currently set on this context's agent.
    pub fn jsx_config(&self) -> Option<&parser::JsxConfig> {
        self.agent.jsx_config()
    }

    /// Call a function value with a `this` and arguments, then drain jobs.
    pub fn call(
        &mut self,
        function: &JsValue,
        this: &JsValue,
        args: &[JsValue],
    ) -> Result<JsValue, JsError> {
        let values: Vec<Value> = args.iter().map(JsValue::value).cloned().collect();
        let result =
            crate::function::call(&mut self.agent, function.value(), *this.value(), &values)?;
        self.drain_jobs_keeping(result)?;
        Ok(JsValue(result))
    }

    /// Construct an object from a constructor value, then drain jobs.
    pub fn construct(
        &mut self,
        constructor: &JsValue,
        args: &[JsValue],
    ) -> Result<JsValue, JsError> {
        let values: Vec<Value> = args.iter().map(JsValue::value).cloned().collect();
        let result = crate::function::construct(
            &mut self.agent,
            constructor.value(),
            &values,
            constructor.value(),
        )?;
        self.drain_jobs_keeping(result)?;
        Ok(JsValue(result))
    }

    /// Drain the job queues (promise, timeout, then generic jobs).
    pub fn run_jobs(&mut self) -> Result<(), JsError> {
        self.agent.run_jobs()
    }

    /// Drain the job queues with `value` kept reachable across the drain.
    ///
    /// A completion value lives in a Rust local until the host reads it, and a
    /// Rust local is not a root the collector knows about. The drain is a GC
    /// point, so a result that only this frame holds would be freed before the
    /// caller can copy it — and the allocator may hand the buffer back zeroed.
    /// Holding the value in [[KeptAlive]] keeps the jobs the drain runs from
    /// collecting it.
    fn drain_jobs_keeping(&mut self, value: Value) -> Result<(), JsError> {
        let roots = self.agent.roots.clone();
        let mark = roots.kept_alive.borrow().len();
        roots.kept_alive.borrow_mut().push(value);
        let jobs = self.agent.run_jobs();
        roots.kept_alive.borrow_mut().truncate(mark);
        jobs
    }

    /// Milliseconds until the earliest pending timeout fires, or `None` when
    /// no timeout jobs are queued. Hosts use it to schedule the next drain.
    pub fn next_timeout_ms(&self) -> Option<f64> {
        self.agent.next_timeout_delay_ns().map(|ns| ns as f64 / 1e6)
    }

    // ── buffer / typed-array access (Phase 0.1: embedding API) ──────────────
    // Host-facing byte access so an embedder can exchange raw bytes with JS:
    // read bytes out of a TypedArray/ArrayBuffer, write bytes back in, and
    // create an ArrayBuffer from bytes. This is what JSBuffer (Node `Buffer`)
    // and `fs`/`fetch` byte paths will be built on.

    /// Copy the bytes of an ArrayBuffer or TypedArray value.
    ///
    /// - TypedArray: the view's bytes (`byteOffset .. byteOffset+byteLength`).
    /// - ArrayBuffer (or SharedArrayBuffer): all its bytes.
    /// - Anything else, or a detached buffer: `None`.
    pub fn as_bytes(&self, value: &JsValue) -> Option<Vec<u8>> {
        match value.0.kind() {
            ValueKind::Object(obj) => match &obj.kind {
                ObjectKind::IntegerIndexed(slots) => {
                    if slots.buffer.is_detached() {
                        return None;
                    }
                    let len = typed_array_effective_length(slots) * slots.element_type.size();
                    slots.buffer.read(slots.byte_offset, len).ok()
                }
                _ => {
                    // ArrayBuffer/SharedArrayBuffer: the storage is agent-side.
                    let state = self.agent.buffer_state(obj.id())?;
                    if state.detached {
                        return None;
                    }
                    state.shared.read(0, state.byte_length).ok()
                }
            },
            _ => None,
        }
    }

    /// Write `bytes` into an ArrayBuffer or TypedArray value.
    ///
    /// Errors when the value is neither, is detached, or the bytes don't fit
    /// the view/buffer.
    pub fn set_bytes(&self, value: &JsValue, bytes: &[u8]) -> Result<(), JsError> {
        match value.0.kind() {
            ValueKind::Object(obj) => match &obj.kind {
                ObjectKind::IntegerIndexed(slots) => {
                    let len = typed_array_effective_length(slots) * slots.element_type.size();
                    if bytes.len() > len {
                        return Err(JsError::new(
                            ErrorKind::TypeError,
                            format!(
                                "set_bytes: {} bytes do not fit a {}-byte TypedArray",
                                bytes.len(),
                                len
                            ),
                        ));
                    }
                    slots
                        .buffer
                        .write(slots.byte_offset, bytes)
                        .map_err(JsError::from)
                }
                _ => {
                    let state = self.agent.buffer_state(obj.id()).ok_or_else(|| {
                        JsError::new(
                            ErrorKind::TypeError,
                            "set_bytes: not an ArrayBuffer or TypedArray".into(),
                        )
                    })?;
                    if state.detached {
                        return Err(JsError::new(
                            ErrorKind::TypeError,
                            "set_bytes: detached ArrayBuffer".into(),
                        ));
                    }
                    if bytes.len() > state.byte_length {
                        return Err(JsError::new(
                            ErrorKind::TypeError,
                            format!(
                                "set_bytes: {} bytes do not fit a {}-byte ArrayBuffer",
                                bytes.len(),
                                state.byte_length
                            ),
                        ));
                    }
                    state.shared.write(0, bytes).map_err(JsError::from)
                }
            },
            _ => Err(JsError::new(
                ErrorKind::TypeError,
                "set_bytes: expected an ArrayBuffer or TypedArray".into(),
            )),
        }
    }

    /// Create an ArrayBuffer from bytes (spec 25.1.2.2 with a supplied
    /// [[ArrayBufferData]]).
    pub fn array_buffer_from_bytes(&mut self, bytes: &[u8]) -> Result<JsValue, JsError> {
        let shared = SharedBuffer::new(bytes.len());
        shared.write(0, bytes)?;
        let value = crate::builtins::array_buffer::array_buffer_from_block(
            self.agent_mut(),
            shared,
            bytes.len(),
        )?;
        Ok(JsValue(value))
    }

    /// Create an ArrayBuffer over a block the host already holds (spec
    /// 25.1.2.2 with a supplied [[ArrayBufferData]]). The block is cloned, so
    /// the host's own handle and the buffer share the same bytes.
    pub fn array_buffer_from_shared(
        &mut self,
        shared: SharedBuffer,
        byte_length: usize,
    ) -> Result<JsValue, JsError> {
        let value = crate::builtins::array_buffer::array_buffer_from_block(
            self.agent_mut(),
            shared,
            byte_length,
        )?;
        Ok(JsValue(value))
    }

    /// Create a SharedArrayBuffer over a block the host already holds (spec
    /// 25.3.2.1 with a supplied [[ArrayBufferData]]).
    pub fn shared_array_buffer_from_shared(
        &mut self,
        shared: SharedBuffer,
        byte_length: usize,
    ) -> Result<JsValue, JsError> {
        let value = crate::builtins::array_buffer::shared_array_buffer_from_block(
            self.agent_mut(),
            shared,
            byte_length,
        )?;
        Ok(JsValue(value))
    }

    /// The bytes behind an ArrayBuffer or SharedArrayBuffer, or `None` when the
    /// value is not a buffer. Nothing is copied: the returned block is a second
    /// handle to the same storage.
    pub fn buffer_info(&self, value: &JsValue) -> Option<BufferInfo> {
        buffer_info_with(&self.agent, value)
    }

    /// The bytes the agent's live buffers hold plus the host's own account,
    /// floored at zero (`v8::Isolate::GetHeapStatistics`'s `external_memory`).
    /// The buffer part is the engine's own walk; the account is the host's,
    /// which the ABI keeps on the isolate.
    pub fn external_memory(&self, host_account: i64) -> i64 {
        crate::api::external_memory_of(&self.agent, host_account)
    }

    /// Register an observer of this agent's collections
    /// (`v8::Isolate::AddGCPrologueCallback` and its epilogue sibling). It runs
    /// around every collection the agent drives, including the ones its own
    /// growth policy starts.
    pub fn add_collection_observer(&self, observer: Box<dyn crux::heap::GcObserver>) {
        self.agent.add_collection_observer(observer);
    }

    /// Collect now and run the host death callbacks the sweep queued, so a weak
    /// handle's callback has run when this returns
    /// (`Isolate::RequestGarbageCollectionForTesting`; the Rust bridge's
    /// collectors drain at the next safe point instead).
    pub fn collect_garbage(&mut self) {
        self.agent.collect_garbage();
        self.agent.run_host_finalizers();
    }

    /// The heap's numbers for a V8 host
    /// (`v8::Isolate::GetHeapStatistics`). The fields and the constants this
    /// engine reports instead of a measured number are the ones
    /// [`api::heap`](crate::api::heap) documents for the Rust bridge.
    pub fn heap_statistics(&self, host_account: i64) -> crate::api::HeapStatistics {
        let (committed, live) =
            crux::heap::with_heap(|heap| (heap.committed_bytes(), heap.live_bytes()));
        let external = self.external_memory(host_account) as usize;
        crate::api::HeapStatistics {
            total_heap_size: committed,
            total_physical_size: committed,
            used_heap_size: live,
            external_memory: external,
            total_allocated_bytes: committed,
            total_heap_size_executable: 0,
            malloced_memory: external,
            peak_malloced_memory: external,
            heap_size_limit: usize::MAX,
            total_available_size: usize::MAX - live,
            number_of_native_contexts: self.agent.realm_count.get(),
            number_of_detached_contexts: 0,
            does_zap_garbage: false,
            total_global_handles_size: 0,
            used_global_handles_size: 0,
        }
    }

    /// Detach a buffer (`v8::ArrayBuffer::Detach`). `key` is the
    /// [[ArrayBufferDetachKey]] the host installed; a mismatch, or an already
    /// detached buffer, answers false and leaves it alone.
    pub fn detach_buffer(&mut self, value: &JsValue, key: Option<&JsValue>) -> bool {
        let Some(object) = value.0.as_object() else {
            return false;
        };
        let id = object.id();
        if crate::builtins::array_buffer::is_detached(&self.agent, id) {
            return false;
        }
        let key = key.map_or(Value::Undefined, |key| key.0);
        crate::builtins::array_buffer::detach_array_buffer_with_key(&mut self.agent, id, &key)
    }

    /// Record a buffer's [[ArrayBufferDetachKey]]; `undefined` clears it
    /// (`v8::ArrayBuffer::SetDetachKey`).
    pub fn set_detach_key(&mut self, value: &JsValue, key: &JsValue) {
        if let Some(object) = value.0.as_object() {
            crate::builtins::array_buffer::set_detach_key(&mut self.agent, object.id(), key.0);
        }
    }

    /// Parse `source` as a module in this realm
    /// (`v8::ScriptCompiler::CompileModule`). `specifier` is the name importers
    /// resolve the module by, and `name` is what a stack frame reports for its
    /// code; a host may choose them differently.
    pub fn compile_module(
        &mut self,
        specifier: &str,
        name: Option<&str>,
        source: &str,
    ) -> Result<JsModule, JsError> {
        let specifier = JsString::from_utf8(specifier);
        let name = name.map(JsString::from_utf8);
        let source = JsString::from_utf8(source);
        let module =
            crate::module::parse_module(&mut self.agent, &specifier, name.as_ref(), &source, &[])?;
        Ok(JsModule::new(module))
    }

    /// Register `bytes` as the module a resolution of `specifier` finds, with
    /// `kind` selecting how the engine reads them. This is the supported form of
    /// `Agent::add_module`: a host that loads modules from its own store
    /// registers them here, then lets the engine resolve, parse, and cache them
    /// (see [`crate::host::HostHooks::resolve_imported_specifier`] for mapping a
    /// specifier to this key).
    ///
    /// A request that carries import attributes still selects its own kind
    /// (`with { type: "json" }`); `kind` is the fallback for a request with
    /// none.
    pub fn add_module_source(&mut self, specifier: &str, bytes: &[u8], kind: ModuleSourceKind) {
        self.add_module_source_entry(specifier, bytes, kind, None);
    }

    /// Like [`Context::add_module_source`], registering the module with the
    /// JSX configuration its source is parsed under. The configuration is
    /// stored per source, so changing the context's config later does not
    /// reparse this module under another transform.
    pub fn add_module_source_with_jsx(
        &mut self,
        specifier: &str,
        bytes: &[u8],
        kind: ModuleSourceKind,
        config: &parser::JsxConfig,
    ) {
        self.add_module_source_entry(specifier, bytes, kind, Some(config.clone()));
    }

    fn add_module_source_entry(
        &mut self,
        specifier: &str,
        bytes: &[u8],
        kind: ModuleSourceKind,
        jsx: Option<parser::JsxConfig>,
    ) {
        let kind = match kind {
            ModuleSourceKind::Js => crate::module::ModuleKind::Js,
            ModuleSourceKind::Json => crate::module::ModuleKind::Json,
            ModuleSourceKind::Text => crate::module::ModuleKind::Text,
            ModuleSourceKind::Bytes => crate::module::ModuleKind::Bytes,
        };
        self.agent.roots.host_modules.borrow_mut().insert(
            JsString::from_utf8(specifier),
            crate::module::HostModuleSource {
                bytes: bytes.to_vec(),
                kind,
                jsx,
            },
        );
    }

    /// Name `module` for later resolutions of `specifier`, which is what
    /// `Module::InstantiateModule`'s host callback does with what it returns.
    pub fn register_module(&mut self, specifier: &str, module: &JsModule) -> Result<(), JsError> {
        let realm = self.agent.current_realm()?;
        crux::heap::write_barrier_handle(&*realm, module.module);
        realm
            .loaded_modules
            .borrow_mut()
            .insert(JsString::from_utf8(specifier), module.module);
        Ok(())
    }

    /// Give `module` the Module Source Object that a source-phase import of it
    /// binds (`v8::Module::ResolveSourceCallback`). Without one the engine
    /// builds the standard `%AbstractModuleSource%`, which a source text module
    /// does not have.
    pub fn register_module_source(&mut self, module: &JsModule, source: JsValue) {
        self.agent
            .roots
            .host_module_sources
            .borrow_mut()
            .insert(module.module.as_any().addr(), source.0);
    }

    /// Link the module and everything the registry resolves for it
    /// (spec 16.2.1.6.1.2).
    pub fn instantiate_module(&mut self, module: &JsModule) -> Result<(), JsError> {
        crate::module::module_declaration_instantiation(&mut self.agent, &module.module)
    }

    /// Evaluate the module (spec 16.2.1.6.2.1); the value is a promise, and the
    /// job queues are drained so a settled synchronous body is `Evaluated` when
    /// this returns.
    pub fn evaluate_module(&mut self, module: &JsModule) -> Result<JsValue, JsError> {
        let value = crate::module::module_evaluation(&mut self.agent, &module.module)?;
        self.drain_jobs_keeping(value)?;
        Ok(JsValue(value))
    }

    /// Which namespace `v8::Module::GetModuleNamespace` asks for, in the phase
    /// the host named: the ordinary namespace, or the deferred one
    /// (import-defer). V8 accepts only those two, so a source-phase answer is not
    /// a namespace at all; it is the Module Source object a request's source
    /// callback supplies.
    pub fn module_namespace(
        &mut self,
        module: &JsModule,
        phase: ModuleNamespacePhase,
    ) -> Result<JsValue, JsError> {
        let value = match phase {
            ModuleNamespacePhase::Evaluation => {
                crate::module::module_namespace(&mut self.agent, &module.module)?
            }
            ModuleNamespacePhase::Defer => {
                crate::module::deferred_namespace(&mut self.agent, &module.module)?
            }
        };
        Ok(JsValue(value))
    }

    /// Replace a batch of already-loaded JavaScript modules in place
    /// (development hot replacement). Each updated module keeps its handle,
    /// module identity, cached namespace object and `import.meta`; only its
    /// definition (AST, source text, import/export records), environment,
    /// evaluation status and top-level capability are swapped at commit.
    ///
    /// Staging parses and links every updated module over the staged records and
    /// the unchanged live graph, validates that every updated module's export
    /// interface is unchanged, and evaluates the staged graph synchronously
    /// before committing. Newly imported modules are compiled from sources
    /// registered with [`Context::add_module_source`] and become loaded at
    /// commit. Commit retargets existing importers' indirect bindings from the
    /// old module environments to the staged ones, so cached namespaces and
    /// unchanged importers observe the new code without being re-evaluated.
    ///
    /// On any error the staged records are discarded and the live graph keeps
    /// the old modules. Top-level side effects performed before a staged
    /// evaluation throws are not rolled back.
    pub fn replace_modules(&mut self, updates: &[ModuleUpdate]) -> Result<(), ModuleReplaceError> {
        crate::module::replace_modules(&mut self.agent, updates)
    }

    /// The canonical specifier keys the module `specifier` statically imports
    /// or re-exports, sorted and deduplicated. `specifier` is a loaded module key
    /// (the key `loaded_modules` holds); dynamic `import()` sites are not part
    /// of the static graph.
    pub fn module_dependencies(&self, specifier: &str) -> Result<Vec<String>, JsError> {
        crate::module::module_dependencies(&self.agent, specifier)
    }

    /// The canonical specifier keys of the loaded modules that statically
    /// import or re-export `specifier`, sorted and deduplicated.
    pub fn module_importers(&self, specifier: &str) -> Result<Vec<String>, JsError> {
        crate::module::module_importers(&self.agent, specifier)
    }

    /// Compile `wire_bytes` into a `WebAssembly.Module` object
    /// (`v8::WasmModuleObject::Compile`): decode, validate, and answer the
    /// object the JS-API's own constructor answers.
    #[cfg(feature = "wasm")]
    pub fn compile_wasm_module(&mut self, wire_bytes: &[u8]) -> Result<JsValue, JsError> {
        crate::builtins::wasm::compile_module_value(&mut self.agent, wire_bytes).map(JsValue)
    }

    /// The decoded module a `WebAssembly.Module` object carries
    /// (`WasmModuleObject::GetCompiledModule`).
    #[cfg(feature = "wasm")]
    pub fn wasm_compiled_module(&mut self, value: &JsValue) -> Result<CompiledWasmModule, JsError> {
        let object = value.0.as_object().ok_or_else(wasm_not_a_module)?;
        self.agent
            .wasm_modules
            .get(&object.id())
            .cloned()
            .map(CompiledWasmModule::from_module)
            .ok_or_else(wasm_not_a_module)
    }

    /// A module object for an already decoded module
    /// (`WasmModuleObject::FromCompiledModule`).
    #[cfg(feature = "wasm")]
    pub fn wasm_module_object(
        &mut self,
        compiled: &CompiledWasmModule,
    ) -> Result<JsValue, JsError> {
        crate::builtins::wasm::module_object(&mut self.agent, compiled.module().clone())
            .map(JsValue)
    }

    /// A typed array over `buffer` (`v8::Uint8Array::New` and its siblings).
    /// The engine validates the byte geometry against the buffer and throws its
    /// RangeError or TypeError when it does not fit.
    pub fn create_typed_array(
        &mut self,
        kind: TypedArrayKind,
        buffer: &JsValue,
        byte_offset: usize,
        length: usize,
    ) -> Result<JsValue, JsError> {
        let agent = &mut self.agent;
        let prototype = agent
            .current_realm()?
            .intrinsics
            .get(kind.prototype())
            .and_then(|value| value.as_object())
            .ok_or_else(|| {
                JsError::new(
                    ErrorKind::TypeError,
                    format!("{} missing", kind.prototype()),
                )
            })?;
        let args = [
            Value::Number(byte_offset as f64),
            Value::Number(length as f64),
        ];
        crate::builtins::typed_array::typed_array_buffer_path(
            agent,
            prototype,
            kind.element_type(),
            &buffer.0,
            &args,
        )
        .map(JsValue)
    }

    /// A `DataView` over `buffer` (`v8::DataView::New`): the realm's own
    /// constructor validates the geometry, so a range past the end leaves the
    /// RangeError pending.
    pub fn create_data_view(
        &mut self,
        buffer: JsValue,
        byte_offset: usize,
        byte_length: usize,
    ) -> Result<JsValue, JsError> {
        let agent = &mut self.agent;
        construct_intrinsic(
            agent,
            "%DataView%",
            &[
                buffer,
                JsValue::number(byte_offset as f64),
                JsValue::number(byte_length as f64),
            ],
        )
    }

    /// The geometry of a typed array view (`v8::TypedArray`'s accessors), or
    /// `None` when the value is not a typed array. Detach and a shrink below
    /// the view's range read as a zero-length view at offset zero, which is how
    /// the spec's Integer-Indexed accessors report them.
    pub fn typed_array_info(&self, value: &JsValue) -> Option<TypedArrayInfo> {
        typed_array_info(value)
    }

    /// The exports object of a `WebAssembly.Instance` (`v8::WasmInstanceObject`),
    /// or `None` when the value is not one.
    #[cfg(feature = "wasm")]
    pub fn wasm_instance_exports(&self, value: JsValue) -> Option<JsValue> {
        let object = value.as_object()?;
        self.agent
            .wasm_instance_exports_of(object.id())
            .map(JsValue)
    }

    /// Whether the value is a `WebAssembly.Memory` (`v8::WasmMemoryObject`).
    #[cfg(feature = "wasm")]
    pub fn is_wasm_memory(&self, value: JsValue) -> bool {
        value
            .as_object()
            .is_some_and(|object| self.agent.wasm_memories.contains_key(&object.id()))
    }

    /// The `index`-th export of an instance, in the module's export order, when
    /// it is a function (`v8::WasmInstanceObject::GetExportedFunction`).
    #[cfg(feature = "wasm")]
    pub fn wasm_exported_by_index(
        &mut self,
        instance: JsValue,
        index: u32,
    ) -> Result<Option<JsValue>, JsError> {
        let Some(exports) = self.wasm_instance_exports(instance) else {
            return Ok(None);
        };
        let keys = exports
            .as_object()
            .map(|object| object.property_keys())
            .transpose()?
            .unwrap_or_default();
        let Some(name) = keys.get(index as usize) else {
            return Ok(None);
        };
        let name = name.clone();
        let value = self.get_property(exports, JsValue::string(name))?;
        Ok(crux::value::is_callable(&value.clone().into_value()).then_some(value))
    }

    /// A named export of an instance, when it is a function.
    #[cfg(feature = "wasm")]
    pub fn wasm_exported_by_name(
        &mut self,
        instance: JsValue,
        name: JsValue,
    ) -> Result<Option<JsValue>, JsError> {
        let Some(exports) = self.wasm_instance_exports(instance) else {
            return Ok(None);
        };
        let value = self.get_property(exports, name)?;
        let callable = crux::value::is_callable(value.value());
        Ok(callable.then_some(value))
    }

    /// The engine's function index for an exported wrapper, or -1
    /// (`v8::WasmInstanceObject::GetFunctionIndex`).
    #[cfg(feature = "wasm")]
    pub fn wasm_function_index(&self, exported: JsValue) -> i32 {
        let Some(id) = exported.value().as_function().map(|function| function.id()) else {
            return -1;
        };
        self.agent
            .wasm_exports
            .get(&id)
            .map_or(-1, |(_, index)| i32::try_from(*index).unwrap_or(-1))
    }

    /// The first memory an instance exports (`v8::WasmInstanceObject::GetMemoryObject`),
    /// or `None` when it exports none.
    #[cfg(feature = "wasm")]
    pub fn wasm_instance_memory(&mut self, instance: JsValue) -> Result<Option<JsValue>, JsError> {
        let Some(exports) = self.wasm_instance_exports(instance) else {
            return Ok(None);
        };
        let keys = exports
            .as_object()
            .map(|object| object.property_keys())
            .transpose()?
            .unwrap_or_default();
        for name in keys {
            let value = self.get_property(exports.clone(), JsValue::string(name))?;
            if self.is_wasm_memory(value.clone()) {
                return Ok(Some(value));
            }
        }
        Ok(None)
    }

    /// A memory's current buffer (`v8::WasmMemoryObject::Buffer`): the engine's
    /// own `buffer` getter, which materializes it when the memory was grown.
    #[cfg(feature = "wasm")]
    pub fn wasm_memory_buffer(&mut self, memory: JsValue) -> Result<JsValue, JsError> {
        call_intrinsic(
            self.agent_mut(),
            "%get WebAssembly.Memory.prototype.buffer%",
            memory,
            &[],
        )
    }

    /// The geometry of a `DataView` (`v8::DataView`'s `ByteOffset`/`ByteLength`),
    /// or `None` when the value is not one. A view with no explicit length tracks
    /// the buffer's remaining bytes.
    pub fn data_view_info(&self, value: JsValue) -> Option<(usize, usize)> {
        let object = value.0.as_object()?;
        let state = self.agent.dataview_state(object.id())?;
        let byte_offset = state.byte_offset;
        let byte_length = match state.byte_length {
            Some(length) => length,
            None => {
                let buffer_id = crate::context::as_object(&state.buffer_object)
                    .map(|object| object.id())
                    .unwrap_or(u64::MAX);
                let buffer_length = self
                    .agent
                    .buffer_state(buffer_id)
                    .map(|state| state.byte_length)
                    .unwrap_or(0);
                buffer_length.saturating_sub(byte_offset)
            }
        };
        Some((byte_offset, byte_length))
    }

    // ── coercions & type checks (Phase 1: embedding API) ────────────────────
    // The coercion half of what `bun_jsc`'s `JSC__JSValue__*` externs do:
    // ToNumber/ToString/ToObject need an agent (objects run valueOf/toString),
    // so they live on `Context`; the pure ToBoolean and BigInt check live on
    // `JsValue`.

    /// ToNumber coercion (spec 7.1.3): objects run @@toPrimitive/valueOf
    /// through the agent.
    pub fn to_number(&mut self, value: &JsValue) -> Result<f64, JsError> {
        let agent = self.agent_mut();
        let prim =
            crate::context::to_primitive(agent, &value.0, crux::convert::ToPrimitiveHint::Number)?;
        crux::convert::to_number(&prim)
    }

    /// ToString coercion (spec 7.1.12): objects run toString/valueOf through
    /// the agent.
    pub fn to_string(&mut self, value: &JsValue) -> Result<String, JsError> {
        let agent = self.agent_mut();
        Ok(crate::context::to_string(agent, &value.0)?.to_string_lossy())
    }

    /// ToObject (spec 7.1.13): box a primitive into its wrapper object.
    pub fn to_object(&mut self, value: &JsValue) -> Result<JsObject, JsError> {
        let agent = self.agent_mut();
        match crate::context::to_object(agent, &value.0)?.kind() {
            ValueKind::Object(obj) => Ok(JsObject(obj)),
            ValueKind::Function(f) => Ok(JsObject(f.object_handle())),
            _ => unreachable!("ToObject always returns an object or function"),
        }
    }

    /// A built-in error object (`v8::Exception::Error` and its typed siblings):
    /// the realm's constructor over the message, so the value is what a script
    /// catches, with the engine's own `name`, `message`, and stack.
    pub fn error_value(&mut self, kind: ErrorKind, message: &str) -> Result<JsValue, JsError> {
        let agent = self.agent_mut();
        let error = JsError::new(kind, message.to_string());
        crate::builtins::error::to_throwable(agent, &error).map(JsValue)
    }

    /// The V8-style stack the engine captured for `value`, when it is an object
    /// that has one (an `Error`) — what `v8::TryCatch::StackTrace` reports for a
    /// caught exception.
    pub fn stack_trace_of(&self, value: &JsValue) -> Option<String> {
        let object = value.0.as_object()?;
        Some(
            self.agent
                .error_stack(object.id())?
                .rendered
                .to_string_lossy(),
        )
    }

    /// ToString as a value (`Value::ToString`): the host gets the string the
    /// engine made, so a string input answers the same value.
    pub fn to_string_value(&mut self, value: &JsValue) -> Result<JsValue, JsError> {
        let agent = self.agent_mut();
        Ok(JsValue(Value::String(Handle::new(
            crate::context::to_string(agent, &value.0)?,
        ))))
    }

    /// Which V8-style `Value` predicates this value answers (`IsDate` and its
    /// siblings). Reads the brands from this context's own agent, so it works
    /// from host code that is outside any engine window, where the live-agent
    /// slot that [`value_type_mask`] consults is empty.
    pub fn value_type_mask(&self, value: &JsValue) -> u32 {
        value_type_mask_with(value, Some(&self.agent))
    }

    /// IsConstructor (spec 7.2.4), with the `[[Construct]]` slots crux's
    /// `Function`-level check does not carry (an arrow, a method, and an
    /// async/generator function are not constructors).
    pub fn value_is_constructor(&self, value: &JsValue) -> bool {
        crate::function::is_constructor(&self.agent, &value.0)
    }

    /// Render a thrown value the way a host reports it: an `Error`'s `stack`
    /// when it has one (the shape Node's uncaught handler prints), else the
    /// `console.log` rendering of the value. A script's escaping throw arrives
    /// as a `JsError` whose [`JsError::value`](crux::error::JsError::value)
    /// holds the thrown value; the CLI prints this for it.
    pub fn describe_thrown(&mut self, value: &JsValue) -> String {
        if let Some(object) = value.0.as_object()
            && let Some(stack) = self.agent.error_stack(object.id())
        {
            let text = stack.rendered.to_string_lossy();
            if !text.is_empty() {
                return text;
            }
        }
        render_console_value(&mut self.agent, &value.0, 0, false, &mut Vec::new())
            .unwrap_or_else(|_| format!("uncaught {}", value.type_name()))
    }

    /// Whether `value` is a Date instance (has a [[DateValue]] slot).
    pub fn is_date(&self, value: &JsValue) -> bool {
        match value.0.kind() {
            ValueKind::Object(obj) => self.agent.date_data.contains_key(&obj.id()),
            _ => false,
        }
    }

    /// OrdinaryHasInstance (spec 7.3.19): `value instanceof constructor`.
    pub fn is_instance_of(
        &mut self,
        value: &JsValue,
        constructor: &JsValue,
    ) -> Result<bool, JsError> {
        let agent = self.agent_mut();
        let result = crate::expr::ordinary_has_instance(agent, &constructor.0, &value.0)?;
        Ok(matches!(result.kind(), ValueKind::Boolean(true)))
    }

    /// JSON.stringify (spec 25.5.2.2): serialize `value` to JSON text.
    /// Returns `None` when JSON.stringify yields `undefined` (undefined,
    /// functions, symbols, or objects that can't stringify to JSON).
    pub fn json_stringify(&mut self, value: &JsValue) -> Result<Option<String>, JsError> {
        let agent = self.agent_mut();
        let stringify = agent
            .current_realm()?
            .intrinsics
            .get("%JSON.stringify%")
            .ok_or_else(|| JsError::new(ErrorKind::TypeError, "%JSON.stringify% missing".into()))?;
        let result = crate::function::call(agent, &stringify, Value::Undefined, &[value.0])?;
        if matches!(result.kind(), ValueKind::Undefined) {
            return Ok(None);
        }
        Ok(Some(
            crate::context::to_string(agent, &result)?.to_string_lossy(),
        ))
    }

    /// IsIterable (spec 7.2.14): whether `value` has a callable @@iterator.
    pub fn is_iterable(&mut self, value: &JsValue) -> Result<bool, JsError> {
        let ValueKind::Object(obj) = value.0.kind() else {
            return Ok(false);
        };
        let key = crux::property::PropertyKey::Symbol(crux::symbol::well_known("iterator"));
        let method = obj.get_key(&key)?;
        Ok(!matches!(
            method.kind(),
            ValueKind::Undefined | ValueKind::Null
        ))
    }

    /// Symbol.for (spec 20.4.2.10): look up or create the global-registry
    /// symbol for `key`.
    pub fn symbol_for(&mut self, key: &str) -> Result<JsValue, JsError> {
        let mut registry = self.agent.roots.global_symbol_registry.borrow_mut();
        let key = JsString::from_utf8(key);
        if let Some((_, symbol)) = registry.iter().find(|(k, _)| *k == key) {
            return Ok(JsValue(Value::Symbol(*symbol)));
        }
        let symbol = Handle::new(crux::symbol::Symbol::new(Some(key.clone())));
        registry.push((key, symbol));
        Ok(JsValue(Value::Symbol(symbol)))
    }

    /// Array.prototype.push: append `value` to `array`, returning the new
    /// length. Errors when `array` is not array-like.
    pub fn array_push(&mut self, array: &JsValue, value: JsValue) -> Result<u64, JsError> {
        let agent = self.agent_mut();
        let result = crate::builtins::array::push(agent, &array.0, std::slice::from_ref(&value.0))?;
        match result.kind() {
            ValueKind::Number(n) => Ok(n as u64),
            _ => Ok(0),
        }
    }

    /// Parse a decimal string into a BigInt value.
    pub fn bigint_from_latin1(&mut self, digits: &str) -> Result<JsValue, JsError> {
        let big = crux::bigint::BigInt::parse_str(digits, 10).ok_or_else(|| {
            JsError::new(
                ErrorKind::SyntaxError,
                format!("bigint_from_latin1: invalid BigInt literal {digits:?}"),
            )
        })?;
        Ok(JsValue(Value::BigInt(Handle::new(big))))
    }

    /// Add two BigInt values (spec 13.9.3).
    pub fn bigint_sum(&mut self, a: &JsValue, b: &JsValue) -> Result<JsValue, JsError> {
        let ValueKind::BigInt(x) = a.0.kind() else {
            return Err(JsError::new(
                ErrorKind::TypeError,
                "bigint_sum: expected a BigInt".into(),
            ));
        };
        let ValueKind::BigInt(y) = b.0.kind() else {
            return Err(JsError::new(
                ErrorKind::TypeError,
                "bigint_sum: expected a BigInt".into(),
            ));
        };
        Ok(JsValue(Value::BigInt(Handle::new(crux::bigint::add(
            &x, &y,
        )))))
    }

    /// Compare two BigInt values: -1 (a < b), 0 (a == b), 1 (a > b).
    pub fn bigint_compare(&mut self, a: &JsValue, b: &JsValue) -> Result<i8, JsError> {
        let ValueKind::BigInt(x) = a.0.kind() else {
            return Err(JsError::new(
                ErrorKind::TypeError,
                "bigint_compare: expected a BigInt".into(),
            ));
        };
        let ValueKind::BigInt(y) = b.0.kind() else {
            return Err(JsError::new(
                ErrorKind::TypeError,
                "bigint_compare: expected a BigInt".into(),
            ));
        };
        Ok(if crux::bigint::less_than(&x, &y) {
            -1
        } else if crux::bigint::equal(&x, &y) {
            0
        } else {
            1
        })
    }

    /// Create a Date instance from a ms-since-epoch time value (the
    /// `dateInstanceFromNumber` extern).
    pub fn date_from_number(&mut self, ms: f64) -> Result<JsValue, JsError> {
        let agent = self.agent_mut();
        let proto = agent
            .current_realm()?
            .intrinsics
            .get("%Date.prototype%")
            .and_then(|value| value.as_object())
            .ok_or_else(|| JsError::new(ErrorKind::TypeError, "%Date.prototype% missing".into()))?;
        let object = CruxObject::ordinary_object_create(Some(proto));
        agent.date_data.insert(object.id(), ms);
        Ok(JsValue(Value::Object(object)))
    }

    /// The [[DateValue]] (ms since epoch) of a Date instance, if any.
    pub fn unix_timestamp(&self, value: &JsValue) -> Option<f64> {
        match value.0.kind() {
            ValueKind::Object(obj) => self.agent.date_data.get(&obj.id()).copied(),
            _ => None,
        }
    }

    /// Date.prototype.toISOString of a Date instance (RangeError for invalid
    /// dates).
    pub fn to_iso_string(&mut self, value: &JsValue) -> Result<String, JsError> {
        let ms = self
            .unix_timestamp(value)
            .ok_or_else(|| JsError::new(ErrorKind::TypeError, "not a Date".into()))?;
        crate::builtins::date::to_iso_string(ms)
    }

    /// Install a `process` global with an `argv` array, Node-style:
    /// `[executable, script, ...args]`.
    pub fn install_process_argv(&mut self, argv: &[String]) -> Result<(), JsError> {
        let values: Vec<Value> = argv
            .iter()
            .map(|s| Value::String(Handle::new(JsString::from_utf8(s))))
            .collect();
        let array = crate::builtins::array::array_from_values(&self.agent, &values)?;
        let process = CruxObject::ordinary_object_create(None);
        process.create_data_property_or_throw(&JsString::from_utf8("argv"), array)?;
        let global = self.agent.current_realm()?.global_object;
        global.create_data_property_or_throw(
            &JsString::from_utf8("process"),
            Value::Object(process),
        )?;
        Ok(())
    }

    /// Install the test262 `$262` host object on this context's current
    /// realm (test262 `INTERPRETING.md`): `global`, `evalScript`, `gc`,
    /// `createRealm`, `detachArrayBuffer`, `IsHTMLDDA`, and
    /// `AbstractModuleSource`. The engine's own conformance runner installs
    /// the same object through this entry point, and the CLI's
    /// `--test262-object` switch asks for it.
    pub fn install_test262_host(&mut self) -> Result<(), JsError> {
        crate::test262_host::install(&mut self.agent)
    }

    /// Install test262's `$262.agent` host API (worker threads sharing
    /// `SharedArrayBuffer` blocks). `init` runs on every worker agent before
    /// its realm is initialized; the runtime cannot name the JIT crate, so the
    /// host supplies that setup.
    #[cfg(feature = "workers")]
    pub fn install_test262_agent(
        &mut self,
        init: Option<crate::test262_agent::WorkerInit>,
    ) -> Result<(), JsError> {
        crate::test262_agent::install(&mut self.agent, init)
    }

    /// Install an `fs` global with a minimal Node-style subset —
    /// `readFileSync`, `writeFileSync`, `readdirSync`, `statSync` — backed
    /// by the host filesystem. Not a full Node `fs`; enough for host tools
    /// written in Slag (the regexp table generator and the test262 fixture
    /// tally are two). `readFileSync` follows Node's encoding rule: with no
    /// encoding it returns the bytes as a `Uint8Array`, with `'utf8'` it
    /// returns the lossily-decoded text. Only compiled with the `fs` feature.
    #[cfg(feature = "fs")]
    pub fn install_fs(&mut self) -> Result<(), JsError> {
        self.install_fs_in(None)
    }

    /// Install `fs` confined to `root` when one is given. Paths are
    /// canonicalized (so `..` and symlinks cannot escape) and rejected when
    /// they resolve outside the root.
    #[cfg(feature = "fs")]
    pub fn install_fs_in(&mut self, root: Option<&Path>) -> Result<(), JsError> {
        let root = match root {
            Some(path) => {
                let canonical = path
                    .canonicalize()
                    .map_err(|e| JsError::new(ErrorKind::TypeError, format!("fs root: {e}")))?;
                if !canonical.is_dir() {
                    return Err(JsError::new(
                        ErrorKind::TypeError,
                        "fs root is not a directory".into(),
                    ));
                }
                Some(canonical)
            }
            None => None,
        };
        let read_root = root.clone();
        let write_root = root.clone();
        let read_dir_root = root.clone();
        let stat_root = root;
        let realm = self.agent.current_realm()?;
        let object_proto = realm
            .intrinsics
            .get("%Object.prototype%")
            .and_then(|value| value.as_object());
        let fs = CruxObject::ordinary_object_create(object_proto);

        let read_file = Function::create_builtin(
            Some(JsString::from_utf8("readFileSync")),
            1,
            Box::new(move |agent, _, args| {
                let raw = string_arg(args, 0, "readFileSync")?;
                let path = resolve_fs_read(read_root.as_deref(), &raw)?;
                let metadata = std::fs::metadata(&path).map_err(|e| fs_error(&raw, e))?;
                if metadata.len() > MAX_FS_READ_BYTES {
                    return Err(JsError::new(
                        ErrorKind::RangeError,
                        format!("readFileSync: {raw}: file is too large"),
                    ));
                }
                let bytes = std::fs::read(&path).map_err(|e| fs_error(&raw, e))?;
                if read_file_wants_text(args)? {
                    let text = String::from_utf8_lossy(&bytes);
                    return Ok(Value::String(Handle::new(JsString::from_utf8(&text))));
                }
                crate::builtins::typed_array::uint8_array_from_bytes(
                    crate::context::callback_agent(agent)?,
                    &bytes,
                )
            }),
            None,
            None,
        )?;
        fs.create_data_property_or_throw(
            &JsString::from_utf8("readFileSync"),
            Value::Function(read_file),
        )?;

        let write_file = Function::create_builtin(
            Some(JsString::from_utf8("writeFileSync")),
            2,
            Box::new(move |_, _, args| {
                let raw = string_arg(args, 0, "writeFileSync")?;
                let text = string_arg(args, 1, "writeFileSync")?;
                let path = resolve_fs_write(write_root.as_deref(), &raw)?;
                std::fs::write(&path, text).map_err(|e| fs_error(&raw, e))?;
                Ok(Value::Undefined)
            }),
            None,
            None,
        )?;
        fs.create_data_property_or_throw(
            &JsString::from_utf8("writeFileSync"),
            Value::Function(write_file),
        )?;

        let read_dir = Function::create_builtin(
            Some(JsString::from_utf8("readdirSync")),
            1,
            Box::new(move |agent, _, args| {
                let raw = string_arg(args, 0, "readdirSync")?;
                let path = resolve_fs_read(read_dir_root.as_deref(), &raw)?;
                let agent = crate::context::callback_agent(agent)?;
                let mut names = Vec::new();
                for entry in std::fs::read_dir(&path).map_err(|e| fs_error(&raw, e))? {
                    let entry = entry.map_err(|e| fs_error(&raw, e))?;
                    names.push(entry.file_name().to_string_lossy().into_owned());
                    if names.len() > MAX_FS_ENTRIES {
                        return Err(JsError::new(
                            ErrorKind::RangeError,
                            format!("readdirSync: {raw}: too many entries"),
                        ));
                    }
                }
                let values: Vec<Value> = names
                    .iter()
                    .map(|name| Value::String(Handle::new(JsString::from_utf8(name))))
                    .collect();
                crate::builtins::array::array_from_values(agent, &values)
            }),
            None,
            None,
        )?;
        fs.create_data_property_or_throw(
            &JsString::from_utf8("readdirSync"),
            Value::Function(read_dir),
        )?;

        let stat = Function::create_builtin(
            Some(JsString::from_utf8("statSync")),
            1,
            Box::new(move |_, _, args| {
                let raw = string_arg(args, 0, "statSync")?;
                let path = resolve_fs_read(stat_root.as_deref(), &raw)?;
                let meta = std::fs::metadata(&path).map_err(|e| fs_error(&raw, e))?;
                let object = CruxObject::ordinary_object_create(None);
                object.create_data_property_or_throw(
                    &JsString::from_utf8("size"),
                    Value::Number(meta.len() as f64),
                )?;
                let is_directory = meta.is_dir();
                let is_file = meta.is_file();
                let dir_check = Function::create_builtin(
                    Some(JsString::from_utf8("isDirectory")),
                    0,
                    Box::new(move |_, _, _| Ok(Value::Boolean(is_directory))),
                    None,
                    None,
                )?;
                object.create_data_property_or_throw(
                    &JsString::from_utf8("isDirectory"),
                    Value::Function(dir_check),
                )?;
                let file_check = Function::create_builtin(
                    Some(JsString::from_utf8("isFile")),
                    0,
                    Box::new(move |_, _, _| Ok(Value::Boolean(is_file))),
                    None,
                    None,
                )?;
                object.create_data_property_or_throw(
                    &JsString::from_utf8("isFile"),
                    Value::Function(file_check),
                )?;
                Ok(Value::Object(object))
            }),
            None,
            None,
        )?;
        fs.create_data_property_or_throw(&JsString::from_utf8("statSync"), Value::Function(stat))?;

        let global = realm.global_object;
        global.create_data_property_or_throw(&JsString::from_utf8("fs"), Value::Object(fs))?;
        Ok(())
    }

    /// Install a `rlx` global: the declarative layer's pure core. It exposes
    /// `rlx.h` (virtual elements), `rlx.render` (element tree → draw ops
    /// with stable paths), `rlx.present` (the per-frame driver: render,
    /// draw, and dispatch control events), and `rlx.useState`/`rlx.useRef`
    /// (component state retained per tree path). `rlx.draw` is the stock
    /// backend mapping ops onto the `rl.gui*` surface. Pure JS with no
    /// raylib dependency, so it installs on any realm; `rlx.draw` only needs
    /// raylib at draw time.
    pub fn install_rlx(&mut self) -> Result<(), JsError> {
        crate::rlx::install(&mut self.agent)
    }

    /// Install a `rl` global exposing an immediate-mode raylib surface to
    /// scripts: `initWindow`/`beginDrawing`/`endDrawing`, the `draw*`
    /// primitives, input queries, and the color/key/mouse constants. A
    /// script drives the render loop itself —
    /// `while (!rl.windowShouldClose()) { rl.beginDrawing(); ...; }` —
    /// exactly like a raylib C example. Only compiled with the `raylib`
    /// feature (it compiles raylib's C library and needs a display); with
    /// the additional `raygui` feature the same install also exposes
    /// raygui's controls as `rl.gui*`. The
    /// window state is bound to the installing thread, so calls from worker
    /// agents throw instead of racing raylib's global state.
    #[cfg(feature = "raylib")]
    pub fn install_raylib(&mut self) -> Result<(), JsError> {
        crate::raylib::install(&mut self.agent)
    }

    /// Install `rl` with an explicit filesystem policy for its `load*` path
    /// arguments (see [`crate::raylib::AssetAccess`]). Embedded assets always
    /// work; `EmbeddedOnly` rejects every disk path.
    #[cfg(feature = "raylib")]
    pub fn install_raylib_with_access(
        &mut self,
        access: crate::raylib::AssetAccess,
    ) -> Result<(), JsError> {
        crate::raylib::install_with_access(&mut self.agent, access)
    }

    /// Make `bytes` available to `rl.loadTexture`/`rl.loadSound`/`rl.loadModel`
    /// under `name` (used to embed assets so a raylib demo needs no files on
    /// disk). Both the name and the bytes must outlive this call (`&'static`,
    /// e.g. from `include_bytes!`).
    #[cfg(feature = "raylib")]
    pub fn register_raylib_asset(&mut self, name: &'static str, data: &'static [u8]) {
        crate::raylib::register_embedded_asset(name, data);
    }

    /// Install the `console` global backed by the host callbacks.
    fn install_console(&mut self) -> Result<(), JsError> {
        let realm = self.agent.current_realm()?;
        let object_proto = realm
            .intrinsics
            .get("%Object.prototype%")
            .and_then(|value| value.as_object());
        let console = CruxObject::ordinary_object_create(object_proto);
        for (name, slot) in [
            ("log", ConsoleSlot::Log),
            ("info", ConsoleSlot::Info),
            ("warn", ConsoleSlot::Warn),
            ("error", ConsoleSlot::Error),
            ("debug", ConsoleSlot::Debug),
        ] {
            let callbacks = self.callbacks.clone();
            let method = Function::create_builtin(
                Some(JsString::from_utf8(name)),
                0,
                Box::new(move |agent, _, args| console_output(&callbacks, slot, args, agent)),
                None,
                None,
            )?;
            console.create_data_property_or_throw(
                &JsString::from_utf8(name),
                Value::Function(method),
            )?;
        }
        let global = realm.global_object;
        global.create_data_property_or_throw(
            &JsString::from_utf8("console"),
            Value::Object(console),
        )?;
        Ok(())
    }

    /// Install `setTimeout`/`setInterval`/`clearTimeout`/`clearInterval` on
    /// the runtime's timeout job queue.
    fn install_timers(&mut self) -> Result<(), JsError> {
        let realm = self.agent.current_realm()?;
        let global = realm.global_object;
        let timers = self.timers.clone();

        let timers_set = timers.clone();
        let set_timeout = Function::create_builtin(
            Some(JsString::from_utf8("setTimeout")),
            1,
            Box::new(move |agent, _, args| {
                let agent = crate::context::callback_agent(agent)?;
                let callback = args.first().cloned().unwrap_or(Value::Undefined);
                if !crux::value::is_callable(&callback) {
                    return Err(JsError::new(
                        ErrorKind::TypeError,
                        "setTimeout: the callback is not callable".into(),
                    ));
                }
                let delay = args.get(1).cloned().unwrap_or(Value::Undefined);
                let ms = crate::context::to_number(agent, &delay)
                    .unwrap_or(0.0)
                    .max(0.0) as u64;
                let id = schedule_timeout(agent, &timers_set, callback, ms, false)?;
                Ok(Value::Number(id as f64))
            }),
            None,
            None,
        )?;
        global.create_data_property_or_throw(
            &JsString::from_utf8("setTimeout"),
            Value::Function(set_timeout),
        )?;

        let timers_interval = timers.clone();
        let set_interval = Function::create_builtin(
            Some(JsString::from_utf8("setInterval")),
            1,
            Box::new(move |agent, _, args| {
                let agent = crate::context::callback_agent(agent)?;
                let callback = args.first().cloned().unwrap_or(Value::Undefined);
                if !crux::value::is_callable(&callback) {
                    return Err(JsError::new(
                        ErrorKind::TypeError,
                        "setInterval: the callback is not callable".into(),
                    ));
                }
                let delay = args.get(1).cloned().unwrap_or(Value::Undefined);
                let ms = crate::context::to_number(agent, &delay)
                    .unwrap_or(0.0)
                    .max(0.0) as u64;
                let id = schedule_timeout(agent, &timers_interval, callback, ms, true)?;
                Ok(Value::Number(id as f64))
            }),
            None,
            None,
        )?;
        global.create_data_property_or_throw(
            &JsString::from_utf8("setInterval"),
            Value::Function(set_interval),
        )?;

        let timers_clear = timers.clone();
        let clear_timeout = Function::create_builtin(
            Some(JsString::from_utf8("clearTimeout")),
            1,
            Box::new(move |_, _, args| {
                if let Some(id) = args.first().and_then(|v| v.as_number()) {
                    timers_clear.borrow_mut().cancelled.insert(id as u64, true);
                }
                Ok(Value::Undefined)
            }),
            None,
            None,
        )?;
        global.create_data_property_or_throw(
            &JsString::from_utf8("clearTimeout"),
            Value::Function(clear_timeout),
        )?;

        let clear_interval = Function::create_builtin(
            Some(JsString::from_utf8("clearInterval")),
            1,
            Box::new(move |_, _, args| {
                if let Some(id) = args.first().and_then(|v| v.as_number()) {
                    timers.borrow_mut().cancelled.insert(id as u64, true);
                }
                Ok(Value::Undefined)
            }),
            None,
            None,
        )?;
        global.create_data_property_or_throw(
            &JsString::from_utf8("clearInterval"),
            Value::Function(clear_interval),
        )?;
        Ok(())
    }

    /// Re-define `Math.random` to consult [`HostCallbacks::random`].
    fn install_random_override(&mut self) -> Result<(), JsError> {
        let realm = self.agent.current_realm()?;
        let math = realm.global_object.get(&JsString::from_utf8("Math"))?;
        let Some(math) = math.as_object() else {
            return Ok(());
        };
        let callbacks = self.callbacks.clone();
        // CreateBuiltinFunction (spec 10.2.3): the [[Prototype]] is
        // %Function.prototype% — the override must keep the same shape as the
        // Math.random it replaces.
        let function_proto = realm
            .intrinsics
            .get("%Function.prototype%")
            .and_then(|value| match value.kind() {
                ValueKind::Function(function) => function.object.handle(),
                _ => None,
            });
        let random = Function::create_builtin(
            Some(JsString::from_utf8("random")),
            0,
            Box::new(move |_, _, _| {
                let value = {
                    let callbacks = callbacks.borrow();
                    match &callbacks.random {
                        Some(custom) => custom(),
                        None => crate::builtins::math::default_random(),
                    }
                };
                Ok(Value::Number(value))
            }),
            None,
            function_proto,
        )?;
        math.define_property_or_throw(
            &JsString::from_utf8("random"),
            &PropertyDescriptor {
                value: Some(Value::Function(random)),
                writable: Some(true),
                get: None,
                set: None,
                enumerable: Some(false),
                configurable: Some(true),
            },
        )?;
        Ok(())
    }
}

/// The current realm's `%Function.prototype%` as an object — callable, so
/// `Value::as_object` would miss it; `crate::context::as_object` maps it.
fn realm_function_prototype(agent: &Agent) -> Result<Option<Handle<CruxObject>>, JsError> {
    Ok(agent
        .current_realm()?
        .intrinsics
        .get("%Function.prototype%")
        .and_then(|value| crate::context::as_object(&value)))
}

/// The current realm's `%Object.prototype%`.
fn realm_object_prototype(agent: &Agent) -> Result<Option<Handle<CruxObject>>, JsError> {
    Ok(agent
        .current_realm()?
        .intrinsics
        .get("%Object.prototype%")
        .and_then(|value| value.as_object()))
}

/// The shared body of [`Context::get_own_property`] and
/// [`CallbackWindow::get_own_property`].
fn get_own_property_with(
    agent: &mut Agent,
    object: JsValue,
    key: JsValue,
) -> Result<Option<JsValue>, JsError> {
    let key_value = key.into_value();
    let key = crate::context::to_property_key(agent, &key_value)?;
    let Some(object) = object.as_object() else {
        return Err(JsError::new(
            ErrorKind::TypeError,
            "value is not an object".into(),
        ));
    };
    let Some(property) = object.0.ordinary_get_own_property(&key)? else {
        return Ok(None);
    };
    match property.kind {
        PropertyKind::Data { value, .. } => Ok(Some(JsValue(value))),
        // An own accessor is authoritative, so the getter runs without a chain
        // walk (`get_property_key` makes the same choice).
        PropertyKind::Accessor { get, .. }
            if !get.is_undefined() && crux::value::is_callable(&get) =>
        {
            let receiver = object.as_value().into_value();
            crate::function::call_callback(agent, &get, receiver, &[])
                .map(|value| Some(JsValue(value)))
        }
        PropertyKind::Accessor { .. } => Ok(Some(JsValue::undefined())),
    }
}

/// The shared body of [`Context::own_property_kind`] and
/// [`CallbackWindow::own_property_kind`].
fn own_property_kind_with(
    agent: &mut Agent,
    object: JsValue,
    key: JsValue,
) -> Result<Option<OwnProperty>, JsError> {
    let key_value = key.into_value();
    let key = crate::context::to_property_key(agent, &key_value)?;
    let Some(object) = object.as_object() else {
        return Err(JsError::new(
            ErrorKind::TypeError,
            "value is not an object".into(),
        ));
    };
    let Some(property) = object.0.ordinary_get_own_property(&key)? else {
        return Ok(None);
    };
    let indexed = crux::object::array_index_of(&key).is_some();
    Ok(Some(match (property.kind, indexed) {
        (PropertyKind::Data { .. }, false) => OwnProperty::DataNamed,
        (PropertyKind::Data { .. }, true) => OwnProperty::DataIndexed,
        (PropertyKind::Accessor { .. }, false) => OwnProperty::CallbackNamed,
        (PropertyKind::Accessor { .. }, true) => OwnProperty::CallbackIndexed,
    }))
}

/// The bits `v8::PropertyAttribute` carries, mirrored by `slag_a0.h`'s
/// `SLAG_PROPERTY_*` (the same numbers; edit both in one go). An accessor has
/// no `writable`, so only the other two change its descriptor.
pub const PROPERTY_READ_ONLY: u8 = 1 << 0;
pub const PROPERTY_DONT_ENUM: u8 = 1 << 1;
pub const PROPERTY_DONT_DELETE: u8 = 1 << 2;

/// The shared body of `Context::define_accessor`, `Context::define_accessor_key`,
/// and `FunctionCall::define_accessor`.
fn define_accessor_with(
    function_prototype: Option<Handle<CruxObject>>,
    target: &JsObject,
    key: &crux::property::PropertyKey,
    label: &str,
    get: Option<HostFn>,
    set: Option<HostFn>,
    attributes: u8,
) -> Result<(), JsError> {
    // V8's `ReadOnly` on an accessor means a write is ignored, which the engine
    // says by having no setter at all.
    let set = if attributes & PROPERTY_READ_ONLY != 0 {
        None
    } else {
        set
    };
    let getter = get
        .map(|callback| {
            build_host_fn(
                function_prototype,
                Some(JsString::from_utf8(&format!("get {label}"))),
                0,
                callback,
            )
            .map(Value::Function)
        })
        .transpose()?;
    let setter = set
        .map(|callback| {
            build_host_fn(
                function_prototype,
                Some(JsString::from_utf8(&format!("set {label}"))),
                0,
                callback,
            )
            .map(Value::Function)
        })
        .transpose()?;
    target.0.define_property_key_or_throw(
        key,
        &PropertyDescriptor {
            value: None,
            writable: None,
            get: getter,
            set: setter,
            enumerable: Some(attributes & PROPERTY_DONT_ENUM == 0),
            configurable: Some(attributes & PROPERTY_DONT_DELETE == 0),
        },
    )?;
    Ok(())
}

/// Build a non-constructible host function value over `callback` (the
/// `[[Call]]` half of [`Context::create_function`] and the accessor callbacks
/// of [`Context::define_accessor`]).
fn build_host_fn(
    prototype: Option<Handle<CruxObject>>,
    name: Option<JsString>,
    length: u64,
    callback: HostFn,
) -> Result<Handle<Function>, JsError> {
    let call: NativeFn = Box::new(move |agent, this, args| {
        callback(&FunctionCall {
            agent,
            this,
            args,
            new_target: None,
        })
        .map(JsValue::into_value)
    });
    Function::create_builtin(name, length, call, None, prototype)
}

/// The `new.target`'s `.prototype` object, read at construct time so a
/// reassignment of the constructor's `.prototype` is honoured.
fn prototype_of(new_target: &Value) -> Option<Handle<CruxObject>> {
    let function = new_target.as_function()?;
    let value = function.get(&JsString::from_utf8("prototype")).ok()?;
    crate::context::as_object(&value)
}

/// Whether `readFileSync`'s optional second argument asks for text: a UTF-8
/// encoding name (case-insensitive) selects the decode, while an absent
/// `null`/`undefined` encoding selects the raw bytes (Node's rule).
#[cfg(feature = "fs")]
fn read_file_wants_text(args: &[Value]) -> Result<bool, JsError> {
    match args.get(1).map(|value| value.kind()) {
        None | Some(ValueKind::Undefined) | Some(ValueKind::Null) => Ok(false),
        Some(ValueKind::String(text)) => match text.to_string_lossy().to_ascii_lowercase().as_str()
        {
            "utf8" | "utf-8" => Ok(true),
            other => Err(JsError::new(
                ErrorKind::TypeError,
                format!("readFileSync: unsupported encoding {other:?} (expected 'utf8')"),
            )),
        },
        _ => Err(JsError::new(
            ErrorKind::TypeError,
            "readFileSync: the encoding must be a string or null".into(),
        )),
    }
}

/// The `index`-th argument of an `fs` builtin as a UTF-8 string path, or a
/// TypeError naming the host function that expected it.
#[cfg(feature = "fs")]
fn string_arg(args: &[Value], index: usize, name: &str) -> Result<String, JsError> {
    match args.get(index).map(|v| v.kind()) {
        Some(ValueKind::String(s)) => Ok(s.to_string_lossy()),
        _ => Err(JsError::new(
            ErrorKind::TypeError,
            format!("{name}: expected a string path"),
        )),
    }
}

/// Render one `console.*` argument the way Node's console does: primitives
/// as plain text (strings stay unquoted at the top level), plain-object and
/// array containers inspected with a depth cap and an ancestor cycle guard,
/// and objects with a prototype of their own (RegExp, Date, boxed
/// primitives, class instances, ...) still rendered through `ToString` so
/// nothing that printed before changes for them.
///
/// Spec `ToString` of a null-prototype object (a RegExp match's `groups`,
/// `Object.create(null)`) throws; the console is host output and inspects
/// those containers instead, exactly like Node's `util.inspect`.
const INSPECT_DEPTH_LIMIT: usize = 3; // the root container is depth 0
const INSPECT_MAX_ARRAY_ITEMS: usize = 100;

fn render_console_arg(agent: &mut Agent, value: &Value) -> Result<String, JsError> {
    render_console_value(agent, value, 0, false, &mut Vec::new())
}

fn render_console_value(
    agent: &mut Agent,
    value: &Value,
    depth: usize,
    quote_strings: bool,
    path: &mut Vec<u64>,
) -> Result<String, JsError> {
    match value.kind() {
        ValueKind::Undefined => Ok("undefined".to_string()),
        ValueKind::Null => Ok("null".to_string()),
        ValueKind::Boolean(boolean) => Ok(if boolean { "true" } else { "false" }.to_string()),
        ValueKind::Number(number) => {
            if number == 0.0 && number.is_sign_negative() {
                Ok("-0".to_string())
            } else {
                js_to_string(agent, value).map(|text| text.to_string_lossy())
            }
        }
        ValueKind::BigInt(_) => Ok(format!(
            "{}n",
            js_to_string(agent, value)?.to_string_lossy()
        )),
        ValueKind::String(text) => {
            let text = text.to_string_lossy();
            if quote_strings {
                Ok(quote_console_string(&text))
            } else {
                Ok(text)
            }
        }
        ValueKind::Symbol(symbol) => match symbol.description.as_ref() {
            Some(description) => Ok(format!("Symbol({})", description.to_string_lossy())),
            None => Ok("Symbol()".to_string()),
        },
        ValueKind::Function(function) => {
            // The console reads the own `name`, which a deferred function has
            // not defined yet.
            crate::function::ensure_function_properties(agent, &function)?;
            function_display_name(&function)
        }
        ValueKind::Object(object) => {
            if path.contains(&object.id()) {
                return Ok("[Circular]".to_string());
            }
            match &object.kind {
                ObjectKind::Array(_) => {
                    if depth >= INSPECT_DEPTH_LIMIT {
                        Ok("[Array]".to_string())
                    } else {
                        render_console_array(agent, object, depth, path)
                    }
                }
                ObjectKind::Ordinary => {
                    let proto = object.get_prototype_of()?;
                    let object_proto_id = agent
                        .current_realm()?
                        .intrinsics
                        .get("%Object.prototype%")
                        .and_then(|value| value.as_object())
                        .map(|object| object.id());
                    let plain = match &proto {
                        None => true,
                        Some(proto) => object_proto_id == Some(proto.id()),
                    };
                    if !plain {
                        return js_to_string(agent, value).map(|text| text.to_string_lossy());
                    }
                    if depth >= INSPECT_DEPTH_LIMIT {
                        Ok("[Object]".to_string())
                    } else {
                        render_console_object(agent, object, proto.is_none(), depth, path)
                    }
                }
                _ => js_to_string(agent, value).map(|text| text.to_string_lossy()),
            }
        }
    }
}

fn function_display_name(function: &Handle<Function>) -> Result<String, JsError> {
    // Node prints `[Function: name]`; the name is the function's own data
    // property, read without invoking any user accessor.
    let name = function
        .object
        .get_own_property_key(&PropertyKey::from_utf8("name"))?
        .and_then(|property| property.value())
        .and_then(|value| match value.kind() {
            ValueKind::String(text) => Some(text.to_string_lossy()),
            _ => None,
        })
        .unwrap_or_default();
    if name.is_empty() {
        Ok("[Function (anonymous)]".to_string())
    } else {
        Ok(format!("[Function: {name}]"))
    }
}

fn render_console_object(
    agent: &mut Agent,
    object: Handle<CruxObject>,
    null_prototype: bool,
    depth: usize,
    path: &mut Vec<u64>,
) -> Result<String, JsError> {
    path.push(object.id());
    let rendered = (|| -> Result<String, JsError> {
        let mut parts: Vec<String> = Vec::new();
        for key in object.own_property_keys()? {
            let PropertyKey::String(atom) = &key else {
                continue;
            };
            let Some(property) = object.get_own_property_key(&key)? else {
                continue;
            };
            if !property.enumerable {
                continue;
            }
            let name = crux::string::lookup(*atom).to_string_lossy();
            let key_text = if is_console_identifier(&name) {
                name
            } else {
                quote_console_string(&name)
            };
            let value_text = match property.value() {
                Some(value) => render_console_value(agent, &value, depth + 1, true, path)?,
                None => console_accessor_text(&property),
            };
            parts.push(format!("{key_text}: {value_text}"));
        }
        let prefix = if null_prototype {
            "[Object: null prototype] "
        } else {
            ""
        };
        if parts.is_empty() {
            Ok(format!("{prefix}{{}}"))
        } else {
            Ok(format!("{prefix}{{ {} }}", parts.join(", ")))
        }
    })();
    path.pop();
    rendered
}

fn render_console_array(
    agent: &mut Agent,
    array: Handle<CruxObject>,
    depth: usize,
    path: &mut Vec<u64>,
) -> Result<String, JsError> {
    path.push(array.id());
    let rendered = (|| -> Result<String, JsError> {
        let length = array
            .get_own_property_key(&PropertyKey::from_utf8("length"))?
            .and_then(|property| property.value())
            .and_then(|value| value.as_number())
            .unwrap_or(0.0)
            .max(0.0) as u64;

        let mut present: Vec<u64> = Vec::new();
        let mut extra: Vec<String> = Vec::new();
        for key in array.own_property_keys()? {
            let PropertyKey::String(atom) = &key else {
                continue;
            };
            let name = crux::string::lookup(*atom).to_string_lossy();
            if let Ok(index) = name.parse::<u64>()
                && index < length
            {
                present.push(index);
                continue;
            }
            if name == "length" {
                continue;
            }
            let Some(property) = array.get_own_property_key(&key)? else {
                continue;
            };
            if !property.enumerable {
                continue;
            }
            let key_text = if is_console_identifier(&name) {
                name
            } else {
                quote_console_string(&name)
            };
            let value_text = match property.value() {
                Some(value) => render_console_value(agent, &value, depth + 1, true, path)?,
                None => console_accessor_text(&property),
            };
            extra.push(format!("{key_text}: {value_text}"));
        }

        let mut parts: Vec<String> = Vec::new();
        let shown = present.len().min(INSPECT_MAX_ARRAY_ITEMS);
        let mut truncated = false;
        let mut cursor = 0;
        if present.is_empty() {
            if length > 0 {
                parts.push(empty_items_text(length));
            }
        } else {
            for &index in &present[..shown] {
                if index > cursor {
                    parts.push(empty_items_text(index - cursor));
                }
                let value = array
                    .get_own_property_key(&PropertyKey::from_utf8(&index.to_string()))?
                    .and_then(|property| property.value())
                    .unwrap_or(Value::Undefined);
                parts.push(render_console_value(agent, &value, depth + 1, true, path)?);
                cursor = index + 1;
            }
            if shown < present.len() {
                truncated = true;
            } else if length > cursor {
                parts.push(empty_items_text(length - cursor));
            }
        }
        parts.extend(extra);
        if truncated && length > cursor {
            parts.push(format!("... {} more items", length - cursor));
        }
        if parts.is_empty() {
            Ok("[]".to_string())
        } else {
            Ok(format!("[ {} ]", parts.join(", ")))
        }
    })();
    path.pop();
    rendered
}

/// `<N empty items>` — Node's spelling for array holes (singular at 1).
fn empty_items_text(count: u64) -> String {
    if count == 1 {
        "<1 empty item>".to_string()
    } else {
        format!("<{count} empty items>")
    }
}

/// How Node labels an accessor it refuses to invoke while inspecting.
fn console_accessor_text(property: &crux::object::Property) -> String {
    match &property.kind {
        crux::object::PropertyKind::Accessor { get, set } => {
            match (!get.is_undefined(), !set.is_undefined()) {
                (true, true) => "[Getter/Setter]".to_string(),
                (true, false) => "[Getter]".to_string(),
                (false, true) => "[Setter]".to_string(),
                (false, false) => "[Getter]".to_string(),
            }
        }
        _ => "[Getter]".to_string(),
    }
}

/// Whether `name` can be printed unquoted as a JS identifier (Node's rule
/// for object keys; unicode letters count, integer-like names do not).
fn is_console_identifier(name: &str) -> bool {
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    (first == '_' || first == '$' || first.is_alphabetic())
        && chars.all(|c| c == '_' || c == '$' || c.is_alphanumeric())
}

/// Quote a string for display inside a container, choosing the delimiter
/// the way Node does: single quotes, double when the text holds `'`, and
/// backticks when it holds both quote marks.
fn quote_console_string(text: &str) -> String {
    let single = text.contains('\'');
    let double = text.contains('"');
    let delim = match (single, double) {
        (false, _) => '\'',
        (true, false) => '"',
        (true, true) if !text.contains('`') => '`',
        (true, true) => '\'',
    };
    let mut out = String::with_capacity(text.len() + 2);
    out.push(delim);
    for ch in text.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{0008}' => out.push_str("\\b"),
            '\u{000c}' => out.push_str("\\f"),
            '\u{000b}' => out.push_str("\\v"),
            _ if ch == delim => {
                out.push('\\');
                out.push(ch);
            }
            ch => {
                let point = ch as u32;
                if point < 0x20 || (0x7f..0xa0).contains(&point) {
                    out.push_str(&format!("\\x{point:02x}"));
                } else {
                    out.push(ch);
                }
            }
        }
    }
    out.push(delim);
    out
}

fn console_output(
    callbacks: &Rc<RefCell<HostCallbacks>>,
    slot: ConsoleSlot,
    args: &[Value],
    agent: crux::function::AgentPtr,
) -> Result<Value, JsError> {
    let mut parts = Vec::with_capacity(args.len());
    for arg in args {
        let text = if agent.is_null() {
            arg.to_string()
        } else {
            render_console_arg(crate::context::callback_agent(agent)?, arg)?
        };
        parts.push(text);
    }
    let line = parts.join(" ");
    let callbacks = callbacks.borrow();
    let slot_fn = match slot {
        ConsoleSlot::Log => callbacks.console_log.as_ref(),
        ConsoleSlot::Info => callbacks.console_info.as_ref(),
        ConsoleSlot::Warn => callbacks.console_warn.as_ref(),
        ConsoleSlot::Error => callbacks.console_error.as_ref(),
        ConsoleSlot::Debug => callbacks.console_debug.as_ref(),
    };
    match slot_fn {
        Some(callback) => callback(&line),
        None => match slot {
            ConsoleSlot::Log | ConsoleSlot::Info | ConsoleSlot::Debug => println!("{line}"),
            ConsoleSlot::Warn | ConsoleSlot::Error => eprintln!("{line}"),
        },
    }
    Ok(Value::Undefined)
}

/// Enqueue a timeout job that runs `callback`; `repeat` re-enqueues until
/// the timer is cleared.
fn schedule_timeout(
    agent: &mut Agent,
    timers: &Rc<RefCell<TimerState>>,
    callback: Value,
    ms: u64,
    repeat: bool,
) -> Result<u64, JsError> {
    timers.borrow_mut().next_id += 1;
    let id = timers.borrow().next_id;
    timers.borrow_mut().cancelled.insert(id, false);
    let realm = agent.current_realm()?;
    let job_timers = timers.clone();
    agent.enqueue_timeout_job(
        Some(realm),
        ms,
        timer_job(job_timers, id, callback, ms, repeat),
    );
    Ok(id)
}

/// One timer firing: skip when cleared, run the callback, and re-enqueue
/// intervals.
fn timer_job(
    timers: Rc<RefCell<TimerState>>,
    id: u64,
    callback: Value,
    ms: u64,
    repeat: bool,
) -> impl FnOnce(&mut Agent) -> Result<Value, JsError> {
    move |agent| {
        let cancelled = timers.borrow().cancelled.get(&id).copied().unwrap_or(false);
        if cancelled {
            return Ok(Value::Undefined);
        }
        let result = crate::function::call(agent, &callback, Value::Undefined, &[]);
        if repeat && result.is_ok() {
            let still_active = timers.borrow().cancelled.get(&id).copied().unwrap_or(false);
            if !still_active {
                let realm = agent.current_realm().ok();
                agent.enqueue_timeout_job(realm, ms, timer_job(timers, id, callback, ms, true));
            }
        }
        result
    }
}

/// Host hooks that route promise rejections to the callbacks while
/// delegating every other operation to the host's own implementation.
///
/// This wrapper sits between the agent and the host's hooks, so a method it
/// does not forward is a method a host installing hooks with
/// [`Context::set_host_hooks`] can never reach — silently, because the trait's
/// default answers instead. New `HostHooks` methods must be forwarded here too.
struct RejectionHooks {
    callbacks: Rc<RefCell<HostCallbacks>>,
    inner: Box<dyn HostHooks>,
}

impl fmt::Debug for RejectionHooks {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RejectionHooks").finish_non_exhaustive()
    }
}

/// The defaults of [`HostHooks`], used before a host installs its own hooks.
#[derive(Debug)]
struct NoHooks;

impl HostHooks for NoHooks {}

impl HostHooks for RejectionHooks {
    fn ensure_can_compile_strings(
        &self,
        callee_realm: &Realm,
        param_strings: &[JsString],
        body_string: &JsString,
        direct: bool,
    ) -> Result<(), JsError> {
        self.inner
            .ensure_can_compile_strings(callee_realm, param_strings, body_string, direct)
    }

    fn promise_rejection_tracker(
        &self,
        promise: &Value,
        reason: Option<&Value>,
        operation: bool,
    ) -> Result<(), JsError> {
        if let Some(callback) = &self.callbacks.borrow().promise_rejection {
            let text = reason.map(describe_value).unwrap_or_default();
            callback(&text);
        }
        self.inner
            .promise_rejection_tracker(promise, reason, operation)
    }

    fn make_job_callback(&self, callable: &Value) -> Option<usize> {
        self.inner.make_job_callback(callable)
    }

    fn takes_promise_jobs(&self) -> bool {
        self.inner.takes_promise_jobs()
    }

    fn enqueue_promise_job(&self, realm: Option<&Realm>, token: u64) {
        self.inner.enqueue_promise_job(realm, token)
    }

    fn call_job_callback(
        &self,
        job_callback: &crate::job::JobCallback,
        this_value: Value,
        arguments: &[Value],
    ) -> Option<Result<Value, JsError>> {
        self.inner
            .call_job_callback(job_callback, this_value, arguments)
    }

    fn ensure_can_add_private_element(&self, object: &Value) -> Result<(), JsError> {
        self.inner.ensure_can_add_private_element(object)
    }

    fn prepare_stack_trace(
        &self,
        error: &Value,
        frames: &[crate::api::StackFrame],
    ) -> Result<Option<Value>, JsError> {
        self.inner.prepare_stack_trace(error, frames)
    }

    fn create_worker(&self, source: &str, shared: &[SharedBuffer]) -> Result<(), JsError> {
        self.inner.create_worker(source, shared)
    }

    #[cfg(feature = "wasm")]
    fn allow_wasm_code_generation(&self, context: &crate::api::Context) -> bool {
        self.inner.allow_wasm_code_generation(context)
    }

    #[cfg(feature = "wasm")]
    fn has_wasm_streaming_callback(&self) -> bool {
        self.inner.has_wasm_streaming_callback()
    }

    #[cfg(feature = "wasm")]
    fn wasm_streaming(
        &self,
        source: &Value,
        streaming: &crate::api::WasmStreaming,
    ) -> Result<(), JsError> {
        self.inner.wasm_streaming(source, streaming)
    }

    fn initialize_import_meta_object(
        &self,
        module: &JsModule,
        meta: &JsObject,
    ) -> Result<(), JsError> {
        self.inner.initialize_import_meta_object(module, meta)
    }

    fn import_module_dynamically(
        &self,
        specifier: &JsString,
        referrer_name: Option<&JsString>,
        phase: crate::api::ModuleImportPhase,
        attributes: &[(JsString, JsString)],
    ) -> Option<crate::host::DynamicImportAnswer> {
        self.inner
            .import_module_dynamically(specifier, referrer_name, phase, attributes)
    }

    fn resolve_imported_specifier(
        &self,
        specifier: &JsString,
        referrer: Option<&JsString>,
    ) -> Option<JsString> {
        self.inner.resolve_imported_specifier(specifier, referrer)
    }

    fn resolve_imported_module(
        &self,
        specifier: &JsString,
        attributes: &[(JsString, JsString)],
    ) -> Option<Result<crate::api::Module, JsError>> {
        self.inner.resolve_imported_module(specifier, attributes)
    }
}

/// A best-effort description of a rejection reason: the `message` property
/// for error objects, otherwise the value's diagnostic rendering.
fn describe_value(value: &Value) -> String {
    if let ValueKind::Object(object) = value.kind() {
        let message = object
            .get_own_property(&JsString::from_utf8("message"))
            .ok()
            .flatten()
            .and_then(|property| property.value());
        if let Some(message) = message {
            return message.to_string();
        }
    }
    value.to_string()
}

/// A script that parsed and did not run (`v8::Script::Compile`).
///
/// It keeps the parsed program, not just the text: a run costs no lexing or
/// parsing, and the program is plain data (atoms, spans, interned text), so an
/// artifact can be produced on a compile-pool worker and run on the thread that
/// owns the isolate.
#[derive(Debug, Clone)]
pub struct CompiledScript {
    /// The parse, or `None` once [`compact`](Self::compact) released it.
    code: Option<syntax::ast::Program>,
    source: String,
    /// The `ScriptOrigin` name the host compiled it under, which the run keeps
    /// in the script record so a frame can answer it.
    name: Option<String>,
}

impl CompiledScript {
    /// Release the parse, keeping only the source text.
    ///
    /// A parsed program is many times the size of the text it came from — a
    /// real script measured 33x — and a host that keeps a compiled script for as
    /// long as its document lives pays that for every script in the document.
    /// Once a script has run, its parse is only needed to run it *again*; a host
    /// that is done with re-runs can drop it here and pay the parse a second
    /// time if it does. The syntax error a compile reported stays reported: a
    /// run of a compacted script parses again and would surface one only if the
    /// text had changed.
    pub fn compact(&mut self) {
        self.code = None;
    }

    /// Whether the artifact still holds its parse.
    pub fn keeps_parse(&self) -> bool {
        self.code.is_some()
    }
    /// The `ScriptOrigin` name the host compiled it under, if any.
    pub fn name(&self) -> Option<&str> {
        self.name.as_deref()
    }
    /// The source the script was compiled from.
    pub fn source(&self) -> &str {
        &self.source
    }
}

/// A host-facing handle over an ECMAScript language value.
#[repr(transparent)]
#[derive(Debug, Clone, PartialEq)]
pub struct JsValue(Value);

impl JsValue {
    pub fn undefined() -> Self {
        Self(Value::Undefined)
    }

    pub fn null() -> Self {
        Self(Value::Null)
    }

    pub fn boolean(value: bool) -> Self {
        Self(Value::Boolean(value))
    }

    pub fn number(value: f64) -> Self {
        Self(Value::Number(value))
    }

    /// A BigInt from `crux`'s arbitrary-precision integer: the value the
    /// V8-shaped facade's `BigInt` type wraps.
    pub fn bigint(value: crux::BigInt) -> Self {
        Self(Value::BigInt(Handle::new(value)))
    }

    pub fn string(value: impl Into<String>) -> Self {
        let text: String = value.into();
        Self(Value::String(Handle::new(JsString::from_utf8(&text))))
    }

    /// `typeof` of the value (spec 7.2.6).
    pub fn type_name(&self) -> &'static str {
        crux::value::type_of(&self.0)
    }

    /// ToBoolean coercion (spec 7.1.2) — pure, no agent needed.
    pub fn to_boolean(&self) -> bool {
        crux::convert::to_boolean(&self.0)
    }

    /// Whether the value is a BigInt (spec 7.2.6 `typeof` "bigint").
    pub fn is_big_int(&self) -> bool {
        matches!(self.0.kind(), ValueKind::BigInt(_))
    }

    /// SameValue (spec 7.2.11): `Object.is` semantics — NaN equals NaN,
    /// +0 and -0 differ.
    pub fn is_same_value(&self, other: &JsValue) -> bool {
        crux::ops::same_value(&self.0, &other.0)
    }

    pub fn is_undefined(&self) -> bool {
        self.0.is_undefined()
    }

    pub fn is_null(&self) -> bool {
        self.0.is_null()
    }

    pub fn is_boolean(&self) -> bool {
        self.0.is_boolean()
    }

    pub fn is_number(&self) -> bool {
        self.0.is_number()
    }

    pub fn is_string(&self) -> bool {
        self.0.is_string()
    }

    pub fn is_object(&self) -> bool {
        self.0.is_object()
    }

    /// Whether the value is callable (spec 7.2.3).
    pub fn is_callable(&self) -> bool {
        crux::value::is_callable(&self.0)
    }

    /// Whether the value is constructible (spec 7.2.4).
    pub fn is_constructor(&self) -> bool {
        crux::value::is_constructor(&self.0)
    }

    pub fn as_boolean(&self) -> Option<bool> {
        match self.0.kind() {
            ValueKind::Boolean(b) => Some(b),
            _ => None,
        }
    }

    pub fn as_number(&self) -> Option<f64> {
        match self.0.kind() {
            ValueKind::Number(n) => Some(n),
            _ => None,
        }
    }

    /// The string's lossy UTF-8 rendering when the value is a String.
    pub fn as_string(&self) -> Option<String> {
        match self.0.kind() {
            ValueKind::String(s) => Some(s.to_string_lossy()),
            _ => None,
        }
    }

    pub fn as_object(&self) -> Option<JsObject> {
        // A function is an object too, and its object part is where properties
        // and internal fields live, so an instance from a template with a call
        // handler is an object like any other here.
        crate::context::as_object(&self.0).map(JsObject)
    }

    /// The underlying crux value.
    pub fn value(&self) -> &Value {
        &self.0
    }

    pub fn into_value(self) -> Value {
        self.0
    }

    /// The tagged word, for a host boundary that carries values as `u64`.
    pub fn to_bits(&self) -> u64 {
        self.0.bits()
    }

    /// Rebuild a value from the word [`to_bits`](Self::to_bits) produced.
    pub fn from_bits(bits: u64) -> Self {
        Self(Value::from_bits(bits))
    }

    /// An error that throws this value verbatim (spec `throw`), for
    /// `Err(value.thrown())` from a host function. Unlike
    /// [`JsError::new`](crux::error::JsError::new) with an [`ErrorKind`], this
    /// preserves non-`Error` values (strings, objects, ...).
    pub fn thrown(&self) -> JsError {
        JsError::new(ErrorKind::TypeError, self.0.to_string()).with_value(self.0)
    }
}

impl From<Value> for JsValue {
    fn from(value: Value) -> Self {
        Self(value)
    }
}

impl From<JsValue> for Value {
    fn from(value: JsValue) -> Self {
        value.0
    }
}

/// The bytes behind a buffer object, as [`Context::buffer_info`] reports them.
pub struct BufferInfo {
    /// The shared byte block: a second handle to the same storage, so it keeps
    /// the bytes alive on its own.
    pub block: SharedBuffer,
    pub byte_length: usize,
    pub is_shared: bool,
    pub detached: bool,
    pub resizable: bool,
    pub has_detach_key: bool,
}

/// The typed array kind a host asks a `v8::<Kind>Array::New` for. The
/// intrinsics key each kind's prototype is also derived from it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TypedArrayKind {
    Int8,
    Uint8,
    Uint8Clamped,
    Int16,
    Uint16,
    Int32,
    Uint32,
    Float16,
    Float32,
    Float64,
    BigInt64,
    BigUint64,
}

impl TypedArrayKind {
    fn element_type(self) -> crux::typed_array::ElementType {
        use crux::typed_array::ElementType;
        match self {
            Self::Int8 => ElementType::Int8,
            Self::Uint8 => ElementType::Uint8,
            Self::Uint8Clamped => ElementType::Uint8Clamped,
            Self::Int16 => ElementType::Int16,
            Self::Uint16 => ElementType::Uint16,
            Self::Int32 => ElementType::Int32,
            Self::Uint32 => ElementType::Uint32,
            Self::Float16 => ElementType::Float16,
            Self::Float32 => ElementType::Float32,
            Self::Float64 => ElementType::Float64,
            Self::BigInt64 => ElementType::BigInt64,
            Self::BigUint64 => ElementType::BigUint64,
        }
    }

    fn prototype(self) -> &'static str {
        match self {
            Self::Int8 => "%Int8Array.prototype%",
            Self::Uint8 => "%Uint8Array.prototype%",
            Self::Uint8Clamped => "%Uint8ClampedArray.prototype%",
            Self::Int16 => "%Int16Array.prototype%",
            Self::Uint16 => "%Uint16Array.prototype%",
            Self::Int32 => "%Int32Array.prototype%",
            Self::Uint32 => "%Uint32Array.prototype%",
            Self::Float16 => "%Float16Array.prototype%",
            Self::Float32 => "%Float32Array.prototype%",
            Self::Float64 => "%Float64Array.prototype%",
            Self::BigInt64 => "%BigInt64Array.prototype%",
            Self::BigUint64 => "%BigUint64Array.prototype%",
        }
    }
}

/// The instance shape a template's constructor builds
/// (`v8::FunctionTemplate::InstanceTemplate` and `ConstructorBehavior`).
pub struct TemplateInstance {
    /// The object `new` instances inherit from.
    pub prototype: JsObject,
    /// The internal fields each instance carries.
    pub internal_fields: usize,
    /// Whether the instance is an API wrapper (`IsApiWrapper`).
    pub api_wrapper: bool,
    /// Whether `new` is allowed at all (`ConstructorBehavior`).
    pub allow_construction: bool,
}

/// How [`Context::add_module_source`] reads the bytes it is given, which is how
/// the engine will later parse the module a specifier resolves to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ModuleSourceKind {
    /// JavaScript source, parsed as a module.
    Js,
    /// JSON, exposed as `export default <value>` after the source is validated.
    Json,
    /// UTF-8 text, exposed as `export default "<text>"`.
    Text,
    /// Raw bytes, exposed as an immutable `Uint8Array` default export.
    Bytes,
}

/// One module replacement for [`Context::replace_modules`]: the canonical
/// module key (the key `loaded_modules` holds) and the new JavaScript source
/// text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModuleUpdate {
    pub specifier: String,
    pub source: String,
}

impl ModuleUpdate {
    pub fn new(specifier: impl Into<String>, source: impl Into<String>) -> Self {
        Self {
            specifier: specifier.into(),
            source: source.into(),
        }
    }
}

/// Why [`Context::replace_modules`] rejected a batch. A failed batch leaves the
/// live module graph untouched; top-level side effects performed by an already
/// staged evaluation are not rolled back.
#[derive(Debug, Clone, PartialEq)]
pub enum ModuleReplaceError {
    /// The updated module's export interface changed (an export was added,
    /// removed, retargeted, or renamed): the caller must use a full realm reload.
    IncompatibleExports { specifier: String, reason: String },
    /// The module cannot be hot-replaced: it is not an evaluated JavaScript
    /// source text module, it has a top-level await or an evaluation error, or
    /// it is currently evaluating.
    UnsupportedModule { specifier: String, reason: String },
    /// A specifier in the batch names no loaded module.
    UnknownModule { specifier: String },
    /// Parsing, linking, resolving or evaluating a staged module failed.
    Js { specifier: String, error: JsError },
}

impl fmt::Display for ModuleReplaceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::IncompatibleExports { specifier, reason } => {
                write!(f, "{specifier}: incompatible exports: {reason}")
            }
            Self::UnsupportedModule { specifier, reason } => {
                write!(f, "{specifier}: cannot replace module: {reason}")
            }
            Self::UnknownModule { specifier } => write!(f, "{specifier}: module is not loaded"),
            Self::Js { specifier, error } => write!(f, "{specifier}: {error}"),
        }
    }
}

impl std::error::Error for ModuleReplaceError {}

/// What a module's import and re-export declarations ask a specifier to
/// provide: the names it imports (`"default"` for a default import), in source
/// order without duplicates, and whether it uses a whole-module form (a
/// namespace import or a star export) the names cannot spell out.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RequestedExports {
    pub names: Vec<String>,
    pub whole_module: bool,
}

/// A module record (`v8::Module`). The record is not a language value, so this
/// box holds a pin: a host handle over the record has nothing else rooting it.
pub struct JsModule {
    module: Handle<SourceTextModule>,
    _pin: crux::heap::Pin,
}

impl JsModule {
    pub(crate) fn new(module: Handle<SourceTextModule>) -> Self {
        Self {
            _pin: crux::heap::pin_handle(module),
            module,
        }
    }

    /// This module as the V8-shaped [`api::Module`](crate::api::Module) handle,
    /// which is the type a [`HostHooks`](crate::host::HostHooks) callback hands
    /// back.
    pub fn as_api_module(&self) -> crate::api::Module {
        crate::api::Module::from_handle(self.module)
    }

    /// The modules in this module's graph still suspended on a top-level await
    /// that will not settle (`Module::GetStalledTopLevelAwaitMessage`'s
    /// question, without the message). A host reports these before exiting to
    /// explain why a program is still pending.
    pub fn stalled_top_level_await_modules(&self) -> Vec<JsModule> {
        crate::module::stalled_top_level_await_modules(&self.module)
            .into_iter()
            .map(JsModule::new)
            .collect()
    }

    /// Whether this is a source text module (`Module::IsSourceTextModule`).
    pub fn is_source_text(&self) -> bool {
        self.module.synthetic.is_none()
    }

    /// Whether this is a synthetic module (`Module::IsSyntheticModule`).
    pub fn is_synthetic(&self) -> bool {
        self.module.synthetic.is_some()
    }

    /// The module's state (`Module::GetStatus`). An errored record reports
    /// `Errored` whatever its body reached, which is how a host detects a
    /// failed evaluation. The mapping is the Rust bridge's; see
    /// `api::module::ModuleStatus` for the reasoning behind the async arm.
    pub fn status(&self) -> crate::api::ModuleStatus {
        use crate::api::ModuleStatus as Out;
        use crate::module::ModuleStatus as In;
        if self.module.evaluation_error.borrow().is_some() {
            return Out::Errored;
        }
        match *self.module.status.borrow() {
            In::Unlinked => Out::Uninstantiated,
            In::Linking => Out::Instantiating,
            In::Linked => Out::Instantiated,
            In::Evaluating => Out::Evaluating,
            In::EvaluatingAsync | In::Evaluated => Out::Evaluated,
        }
    }

    /// The error the module failed with, if it has failed
    /// (`Module::GetException`).
    pub fn exception(&self) -> Option<Value> {
        *self.module.evaluation_error.borrow()
    }

    /// The name this module was compiled under — the host's origin name, or
    /// the specifier a host-provided source was resolved under — or `None`
    /// when it has none. A module restored from a snapshot keeps the name it
    /// was written under; this is the key a host registers it by.
    pub fn name(&self) -> Option<String> {
        self.module.name.as_ref().map(|name| name.to_string_lossy())
    }

    /// The export names this module requests from `specifier`, from its
    /// import and re-export declarations. A host that builds a stub module for
    /// a host-provided specifier reads the named exports it must declare here;
    /// `whole_module` reports a form that consumes more than named exports
    /// (`import * as ns`, `export * from`, `export * as ns from`).
    pub fn requested_exports(&self, specifier: &str) -> RequestedExports {
        let mut out = RequestedExports::default();
        let matches = |request: &JsString| request.to_string_lossy() == specifier;
        let export_name = |name: &syntax::ast::ExportName| match name {
            syntax::ast::ExportName::Ident(id) => crux::lookup(*id).to_string_lossy(),
            syntax::ast::ExportName::Str(text) => String::from_utf16_lossy(text),
        };
        let definition = self.module.definition();
        for (request, entry, _phase) in &definition.import_entries {
            if !matches(request) {
                continue;
            }
            match entry {
                syntax::ast::ImportEntry::Default { .. } => out.names.push("default".to_owned()),
                syntax::ast::ImportEntry::Named { imported, .. } => {
                    out.names.push(export_name(imported))
                }
                syntax::ast::ImportEntry::Namespace { .. } => out.whole_module = true,
            }
        }
        for export in &definition.indirect_export_entries {
            if export.module_request.as_ref().is_some_and(matches) {
                match &export.import_name {
                    Some(name) => out.names.push(export_name(name)),
                    None => out.whole_module = true,
                }
            }
        }
        for export in &definition.star_export_entries {
            if export.module_request.as_ref().is_some_and(matches) {
                out.whole_module = true;
            }
        }
        for export in &definition.local_export_entries {
            if export.module_request.as_ref().is_some_and(matches) {
                out.whole_module = true;
            }
        }
        let mut seen = std::collections::HashSet::new();
        out.names.retain(|name| seen.insert(name.clone()));
        out
    }

    /// The record's identity hash (`Module::GetIdentityHash`): the address its
    /// box lives at, folded and forced odd, the same function the Rust bridge
    /// uses.
    pub fn identity_hash(&self) -> i32 {
        let address = self.module.as_any().addr();
        (address as u32 | 1) as i32
    }

    /// How many imports the module declares (`Module::GetModuleRequestsLength`).
    pub fn request_count(&self) -> usize {
        self.module.definition().requested_modules.len()
    }

    /// The `index`-th request's specifier (`Module::GetModuleRequest`).
    pub fn request_specifier(&self, index: usize) -> Option<JsString> {
        self.module
            .definition()
            .requested_modules
            .get(index)
            .map(|request| request.specifier.clone())
    }

    /// How many import attributes the `index`-th request carries
    /// (`ModuleRequest::GetImportAttributes`). A request with no `with { … }`
    /// clause reports none.
    pub fn request_attribute_count(&self, index: usize) -> usize {
        self.module
            .definition()
            .requested_modules
            .get(index)
            .map_or(0, |request| request.attributes.len())
    }

    /// The `attribute`-th key and value of the `index`-th request. The key is
    /// the text the parser saw, not the atom it interned, because the host
    /// reads a `String` (`ModuleRequest::GetImportAttributes`).
    pub fn request_attribute(
        &self,
        index: usize,
        attribute: usize,
    ) -> Option<(JsString, JsString)> {
        let definition = self.module.definition();
        let request = definition.requested_modules.get(index)?;
        let (key, value) = request.attributes.get(attribute)?;
        Some((
            JsString::from_utf8(&crate::module::key_string(key)),
            value.clone(),
        ))
    }

    /// The `index`-th request's import phase (`ModuleRequest::GetPhase`).
    pub fn request_phase(&self, index: usize) -> Option<syntax::ast::ImportPhase> {
        self.module
            .definition()
            .requested_modules
            .get(index)
            .map(|request| request.phase)
    }

    /// The source offset of the `index`-th request's specifier
    /// (`ModuleRequest::GetSourceOffset`): the string literal the parser
    /// recorded, quotes included.
    pub fn request_offset(&self, index: usize) -> Option<u32> {
        self.module
            .definition()
            .requested_modules
            .get(index)
            .map(|request| request.span.start)
    }

    /// Where `offset` into the module's source is
    /// (`Module::SourceOffsetToLocation`). The engine reports 1-based line and
    /// column; V8's `Location` is 0-based in both, which is the bridge's rule.
    pub fn source_offset_to_location(&self, offset: u32) -> crux::SourceLocation {
        let text =
            syntax::SourceText::from_utf16(self.module.definition().source.as_slice().to_vec());
        let location = text.line_column(offset);
        crux::SourceLocation {
            line: location.line.saturating_sub(1),
            column: location.column.saturating_sub(1),
        }
    }
}

/// The failure a compiled-module read reports for a value that is not a
/// `WebAssembly.Module` object, which is V8's own `ApiCheck` reason.
#[cfg(feature = "wasm")]
fn wasm_not_a_module() -> JsError {
    JsError::new(
        ErrorKind::TypeError,
        "a value that is not a WebAssembly.Module object".into(),
    )
}

/// The geometry of a typed array view, or `None` when the value is not one.
/// Reads only the object's own slots, so it needs no agent and answers inside a
/// host callback.
pub fn typed_array_info(value: &JsValue) -> Option<TypedArrayInfo> {
    let object = value.0.as_object()?;
    let ObjectKind::IntegerIndexed(slots) = &object.kind else {
        return None;
    };
    let out_of_bounds = !slots.auto_length
        && slots.buffer.is_resizable()
        && slots.byte_offset + slots.byte_length > slots.buffer.byte_length();
    let (byte_offset, length) = if slots.buffer.is_detached() || out_of_bounds {
        (0, 0)
    } else {
        (slots.byte_offset, typed_array_effective_length(slots))
    };
    Some(TypedArrayInfo {
        buffer: slots.buffer_object,
        byte_offset,
        byte_length: length * slots.element_type.size(),
        length,
        element_type: slots.element_type,
    })
}

/// The geometry of a typed array view, as [`Context::typed_array_info`]
/// reports it.
pub struct TypedArrayInfo {
    /// The viewed buffer, as the language value the `buffer` accessor answers.
    pub buffer: Value,
    pub byte_offset: usize,
    pub byte_length: usize,
    pub length: usize,
    pub element_type: crux::typed_array::ElementType,
}

/// The bits [`value_type_mask`] answers, mirrored by `slag_a0.h`'s
/// `SLAG_VALUE_*` (the same numbers; edit both in one go).
pub const VALUE_UNDEFINED: u32 = 1 << 0;
pub const VALUE_NULL: u32 = 1 << 1;
pub const VALUE_BOOLEAN: u32 = 1 << 2;
pub const VALUE_NUMBER: u32 = 1 << 3;
pub const VALUE_BIGINT: u32 = 1 << 4;
pub const VALUE_SYMBOL: u32 = 1 << 5;
pub const VALUE_STRING: u32 = 1 << 6;
/// An object or a function, which is V8's `Value::IsObject`.
pub const VALUE_OBJECT: u32 = 1 << 7;
pub const VALUE_FUNCTION: u32 = 1 << 8;
pub const VALUE_ARRAY: u32 = 1 << 9;
pub const VALUE_EXTERNAL: u32 = 1 << 10;
pub const VALUE_TYPED_ARRAY: u32 = 1 << 11;
pub const VALUE_PROXY: u32 = 1 << 12;
pub const VALUE_ARGUMENTS: u32 = 1 << 13;
pub const VALUE_INT32: u32 = 1 << 14;
pub const VALUE_UINT32: u32 = 1 << 15;
pub const VALUE_DATE: u32 = 1 << 16;
pub const VALUE_REGEXP: u32 = 1 << 17;
pub const VALUE_PROMISE: u32 = 1 << 18;
pub const VALUE_MAP: u32 = 1 << 19;
pub const VALUE_SET: u32 = 1 << 20;
pub const VALUE_ARRAY_BUFFER: u32 = 1 << 21;
pub const VALUE_NATIVE_ERROR: u32 = 1 << 22;
pub const VALUE_SHARED_ARRAY_BUFFER: u32 = 1 << 23;
pub const VALUE_DATA_VIEW: u32 = 1 << 24;

/// Which of V8's `Value` predicates `value` answers, as a bitmask, read from
/// the agent that is live on this thread.
///
/// The shape bits come from the value itself. The brands the engine records as
/// per-object tables (date, regexp, map, set, promise, native error, array
/// buffer) are read from the live agent — the read-only TLS pointer — so this
/// works inside a host callback, where the context's own cell is borrowed by
/// the run that called in. Outside any window there is no table to ask and
/// those bits are clear, which is why [`Context::value_type_mask`] takes the
/// agent directly for the ordinary host call.
pub fn value_type_mask(value: &JsValue) -> u32 {
    value_type_mask_with(value, crate::context::current_agent().ok())
}

/// [`Context::buffer_info`] for the agent that is live on this thread: what a
/// host callback can ask, where the context's own cell is borrowed by the run
/// that called in.
pub fn buffer_info(value: &JsValue) -> Option<BufferInfo> {
    buffer_info_with(crate::context::current_agent().ok()?, value)
}

fn buffer_info_with(agent: &Agent, value: &JsValue) -> Option<BufferInfo> {
    let object = value.0.as_object()?;
    let state = agent.buffer_state(object.id())?;
    Some(BufferInfo {
        block: state.shared.clone(),
        byte_length: state.byte_length,
        is_shared: state.is_shared,
        detached: state.detached,
        resizable: state.resizable || state.growable,
        has_detach_key: state.detach_key.is_some(),
    })
}

/// IsConstructor (spec 7.2.4), with the `[[Construct]]` slots crux's
/// `Function`-level check does not carry: an arrow, a method, and an
/// async/generator function are not constructors. Reads the live agent; with no
/// window open the crux answer is all there is, and it reports every ECMAScript
/// function as constructible.
pub fn value_is_constructor(value: &JsValue) -> bool {
    match crate::context::current_agent() {
        Ok(agent) => crate::function::is_constructor(agent, &value.0),
        Err(_) => crux::value::is_constructor(&value.0),
    }
}

fn value_type_mask_with(value: &JsValue, agent: Option<&Agent>) -> u32 {
    let mut mask = 0u32;
    match value.0.kind() {
        ValueKind::Undefined => mask |= VALUE_UNDEFINED,
        ValueKind::Null => mask |= VALUE_NULL,
        ValueKind::Boolean(_) => mask |= VALUE_BOOLEAN,
        ValueKind::Number(number) => {
            mask |= VALUE_NUMBER;
            if number.fract() == 0.0 {
                if (f64::from(i32::MIN)..=f64::from(i32::MAX)).contains(&number) {
                    mask |= VALUE_INT32;
                }
                if (0.0..=f64::from(u32::MAX)).contains(&number) {
                    mask |= VALUE_UINT32;
                }
            }
        }
        ValueKind::BigInt(_) => mask |= VALUE_BIGINT,
        ValueKind::Symbol(_) => mask |= VALUE_SYMBOL,
        ValueKind::String(_) => mask |= VALUE_STRING,
        // A function is an object to V8's `IsObject`.
        ValueKind::Function(_) => mask |= VALUE_OBJECT | VALUE_FUNCTION,
        ValueKind::Object(object) => {
            mask |= VALUE_OBJECT;
            match object.kind {
                ObjectKind::Array(_) => mask |= VALUE_ARRAY,
                ObjectKind::Arguments(_) => mask |= VALUE_ARGUMENTS,
                ObjectKind::Proxy(_) => mask |= VALUE_PROXY,
                ObjectKind::IntegerIndexed(_) => mask |= VALUE_TYPED_ARRAY,
                ObjectKind::External(_) => mask |= VALUE_EXTERNAL,
                _ => {}
            }
            if let Some(agent) = agent {
                let id = object.id();
                if agent.date_data.contains_key(&id) {
                    mask |= VALUE_DATE;
                }
                if agent.error_data.contains(&id) {
                    mask |= VALUE_NATIVE_ERROR;
                }
                if agent.roots.regexp_data.borrow().contains_key(&id) {
                    mask |= VALUE_REGEXP;
                }
                if agent.roots.map_data.borrow().contains_key(&id) {
                    mask |= VALUE_MAP;
                }
                if agent.roots.set_data.borrow().contains_key(&id) {
                    mask |= VALUE_SET;
                }
                if agent.is_promise_object(&object) {
                    mask |= VALUE_PROMISE;
                }
                if let Some(state) = agent.buffer_state(id) {
                    if state.is_shared {
                        mask |= VALUE_SHARED_ARRAY_BUFFER;
                    } else {
                        mask |= VALUE_ARRAY_BUFFER;
                    }
                }
                if agent.has_data_view(id) {
                    mask |= VALUE_DATA_VIEW;
                }
            }
        }
    }
    mask
}

impl fmt::Display for JsValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// A host-facing handle over an object value.
#[derive(Debug, Clone)]
pub struct JsObject(Handle<CruxObject>);

/// What an object's own property is, for V8's real-property predicates: the
/// kind, and whether the key names an array index, which V8 keeps in a separate
/// store from the named properties.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OwnProperty {
    DataNamed,
    DataIndexed,
    CallbackNamed,
    CallbackIndexed,
}

impl JsObject {
    /// [[Get]] the named property. Accessor properties run through the agent
    /// when inside an eval/call window.
    pub fn get(&self, key: &str) -> Result<JsValue, JsError> {
        self.0.get(&JsString::from_utf8(key)).map(JsValue)
    }

    /// Create an own data property (spec 7.3.5).
    pub fn set(&self, key: &str, value: JsValue) -> Result<(), JsError> {
        self.0
            .create_data_property_or_throw(&JsString::from_utf8(key), value.0)?;
        Ok(())
    }

    /// Define an own property with explicit descriptor attributes
    /// (spec 7.3.6).
    pub fn define(
        &self,
        key: &str,
        value: JsValue,
        writable: bool,
        enumerable: bool,
        configurable: bool,
    ) -> Result<(), JsError> {
        self.0.define_property_or_throw(
            &JsString::from_utf8(key),
            &PropertyDescriptor {
                value: Some(value.0),
                writable: Some(writable),
                get: None,
                set: None,
                enumerable: Some(enumerable),
                configurable: Some(configurable),
            },
        )?;
        Ok(())
    }

    /// The object's unique identity.
    pub fn id(&self) -> u64 {
        self.0.id()
    }

    /// The object's own enumerable string property keys — `Object.keys`
    /// semantics (spec 20.1.3.4): array indices ascending, then strings in
    /// insertion order (spec 10.1.12.1); symbols and non-enumerable
    /// properties excluded.
    pub fn property_keys(&self) -> Result<Vec<String>, JsError> {
        let mut keys = Vec::new();
        for key in self.0.own_property_keys()? {
            let PropertyKey::String(id) = key else {
                continue; // symbols: Object.keys excludes them
            };
            let name = crux::string::lookup(id);
            if self
                .0
                .get_own_property(&name)?
                .is_some_and(|p| p.enumerable)
            {
                keys.push(name.to_string_lossy());
            }
        }
        Ok(keys)
    }

    /// The object as a value.
    pub fn as_value(&self) -> JsValue {
        JsValue(Value::Object(self.0))
    }

    /// How many internal fields this object carries
    /// (`v8::Object::InternalFieldCount`).
    pub fn internal_field_count(&self) -> usize {
        self.0.internal_field_count()
    }

    /// Whether an embedder template made this object
    /// (`v8::Object::IsApiWrapper`).
    pub fn is_api_wrapper(&self) -> bool {
        self.0.is_api_wrapper()
    }

    /// Give this object `count` internal fields and record whether it is an API
    /// wrapper. A second call is a no-op: it would drop the host's pointers.
    pub fn set_internal_fields(&self, count: usize, api_wrapper: bool) {
        self.0.set_internal_fields(count, api_wrapper);
    }

    /// Write one internal field; `false` when the object has no such field
    /// (`v8::Object::SetAlignedPointerInInternalField`).
    pub fn set_internal_field(&self, index: usize, pointer: usize) -> bool {
        self.0.set_internal_field(index, pointer)
    }

    /// The pointer in one internal field, 0 when there is none
    /// (`v8::Object::GetAlignedPointerFromInternalField`).
    pub fn internal_field(&self, index: usize) -> usize {
        self.0.internal_field(index)
    }
}

impl From<Handle<CruxObject>> for JsObject {
    fn from(object: Handle<CruxObject>) -> Self {
        Self(object)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn eval(source: &str) -> JsValue {
        Context::new().unwrap().eval(source).unwrap()
    }

    #[test]
    fn a_compiled_script_keeps_its_parse_and_runs_more_than_once() {
        let mut context = Context::new().unwrap();

        // A syntax error is a compile-time event, which is what lets a host
        // report it apart from a runtime failure.
        let error = context.compile_script("var = ;").unwrap_err();
        assert_eq!(error.kind, crux::error::ErrorKind::SyntaxError);

        let source = "var total = 0; for (var i = 1; i <= 4; i++) total += i; total";
        let script = context
            .compile_script_named(source, Some("sum.js"))
            .unwrap();
        assert_eq!(script.name(), Some("sum.js"));
        assert_eq!(script.source(), source);
        // The artifact is reused, so the run cannot depend on a parse having
        // just happened, and a failure stays a runtime one.
        assert_eq!(
            context.run_compiled_script(&script).unwrap().as_number(),
            Some(10.0)
        );
        assert_eq!(
            context.run_compiled_script(&script).unwrap().as_number(),
            Some(10.0)
        );
        let error = context
            .run_compiled_script(&context.compile_script("null.x").unwrap())
            .unwrap_err();
        assert_eq!(error.kind, crux::error::ErrorKind::TypeError);

        // Compacting releases the parse: the artifact keeps only its text, and a
        // run parses again rather than failing.
        let mut compacted = context.compile_script(source).unwrap();
        assert!(compacted.keeps_parse());
        compacted.compact();
        assert!(!compacted.keeps_parse());
        assert_eq!(compacted.source(), source);
        assert_eq!(
            context.run_compiled_script(&compacted).unwrap().as_number(),
            Some(10.0)
        );
    }

    #[test]
    fn a_compiled_script_can_cross_a_thread() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<CompiledScript>();
        let mut context = Context::new().unwrap();
        // Parsed on a worker, run here: the artifact is plain data.
        let script = std::thread::spawn(|| {
            Context::new()
                .unwrap()
                .compile_script("'from a worker'")
                .unwrap()
        })
        .join()
        .unwrap();
        let value = context.run_compiled_script(&script).unwrap();
        assert_eq!(context.to_string(&value).unwrap(), "from a worker");
    }

    #[test]
    fn buffer_info_and_detach_round_trip() {
        let mut context = Context::new().unwrap();
        let shared = SharedBuffer::new(8);
        shared.write(0, b"abcdefgh").unwrap();
        let value = context.array_buffer_from_shared(shared, 8).unwrap();

        let info = context.buffer_info(&value).unwrap();
        assert_eq!(info.byte_length, 8);
        assert!(!info.is_shared && !info.detached && !info.resizable);
        assert!(!info.has_detach_key);
        assert_eq!(info.block.read(0, 3).unwrap(), b"abc");

        let key = context.eval("'k'").unwrap();
        context.set_detach_key(&value, &key);
        assert!(context.buffer_info(&value).unwrap().has_detach_key);
        assert!(!context.detach_buffer(&value, None));
        assert!(context.detach_buffer(&value, Some(&key)));
        let info = context.buffer_info(&value).unwrap();
        assert!(info.detached);
        assert_eq!(info.byte_length, 0);
        assert!(context.value_type_mask(&value) & VALUE_ARRAY_BUFFER != 0);
    }

    #[test]
    fn typed_array_info_reports_the_view() {
        let mut context = Context::new().unwrap();
        let buffer = context.array_buffer_from_bytes(&[0u8; 16]).unwrap();
        let view = context
            .create_typed_array(TypedArrayKind::Uint32, &buffer, 4, 2)
            .unwrap();
        let info = context.typed_array_info(&view).unwrap();
        assert_eq!(info.byte_offset, 4);
        assert_eq!(info.byte_length, 8);
        assert_eq!(info.length, 2);
        assert_eq!(info.buffer.bits(), buffer.0.bits());
        assert!(context.value_type_mask(&view) & VALUE_TYPED_ARRAY != 0);

        // The engine validates the geometry: a misaligned offset and a range
        // past the end are both its own errors.
        assert!(
            context
                .create_typed_array(TypedArrayKind::Uint32, &buffer, 15, 1)
                .is_err()
        );
        assert!(
            context
                .create_typed_array(TypedArrayKind::Uint32, &buffer, 0, 5)
                .is_err()
        );
    }

    #[test]
    fn external_memory_counts_live_buffer_bytes() {
        let mut context = Context::new().unwrap();
        let before = context.external_memory(0);
        let buffer = context.array_buffer_from_bytes(&[0u8; 32]).unwrap();
        assert_eq!(context.external_memory(0), before + 32);
        assert_eq!(context.external_memory(8), before + 40);
        assert!(context.detach_buffer(&buffer, None));
        assert_eq!(context.external_memory(0), before);
    }

    #[test]
    fn error_values_carry_their_kind() {
        let mut context = Context::new().unwrap();
        let value = context.error_value(ErrorKind::TypeError, "bad").unwrap();
        assert!(context.value_type_mask(&value) & VALUE_NATIVE_ERROR != 0);
        context.set_global("made", value).unwrap();
        assert_eq!(
            context.eval("made.name").unwrap().as_string().as_deref(),
            Some("TypeError")
        );
        assert_eq!(
            context.eval("made.message").unwrap().as_string().as_deref(),
            Some("bad")
        );
    }

    #[test]
    fn accessor_attributes_are_honoured() {
        let mut context = Context::new().unwrap();
        let object = context.eval("({})").unwrap();
        let target = object.as_object().expect("an object");
        let get: HostFn = Box::new(|_| Ok(JsValue::number(7.0)));
        let set_calls = std::rc::Rc::new(std::cell::Cell::new(0));
        let counted = std::rc::Rc::clone(&set_calls);
        let set: HostFn = Box::new(move |_| {
            counted.set(counted.get() + 1);
            Ok(JsValue::undefined())
        });
        let key = PropertyKey::from_js_string(&JsString::from_utf8("hidden"));
        context
            .define_accessor_key(
                &target,
                &key,
                "hidden",
                Some(get),
                Some(set),
                PROPERTY_DONT_ENUM | PROPERTY_DONT_DELETE | PROPERTY_READ_ONLY,
            )
            .unwrap();
        context.set_global("host", object).unwrap();

        assert_eq!(context.eval("host.hidden").unwrap().as_number(), Some(7.0));
        // DontEnum keeps it out of the key walk, and DontDelete refuses `delete`.
        assert_eq!(
            context
                .eval("Object.keys(host).length")
                .unwrap()
                .as_number(),
            Some(0.0)
        );
        assert_eq!(
            context.eval("delete host.hidden").unwrap().as_boolean(),
            Some(false)
        );
        // ReadOnly installs no setter, so a sloppy write is a no-op.
        context.eval("host.hidden = 1;").unwrap();
        assert_eq!(set_calls.get(), 0);
        assert_eq!(context.eval("host.hidden").unwrap().as_number(), Some(7.0));
    }

    #[test]
    fn modules_compile_link_evaluate_and_expose_a_namespace() {
        let mut context = Context::new().unwrap();
        let dependency = context
            .compile_module("dep", None, "export const answer = 42;")
            .unwrap();
        context.register_module("dep", &dependency).unwrap();
        let main = context
            .compile_module(
                "main",
                Some("main.js"),
                "import { answer } from 'dep'; export const doubled = answer * 2;",
            )
            .unwrap();

        assert!(main.is_source_text() && !main.is_synthetic());
        assert_eq!(main.request_count(), 1);
        assert_eq!(
            main.request_specifier(0).map(|text| text.to_string_lossy()),
            Some("dep".to_string())
        );
        assert_eq!(main.status(), crate::api::ModuleStatus::Uninstantiated);
        assert_eq!(main.source_offset_to_location(0).line, 0);

        context.instantiate_module(&main).unwrap();
        assert_eq!(main.status(), crate::api::ModuleStatus::Instantiated);

        let promise = context.evaluate_module(&main).unwrap();
        assert!(context.value_type_mask(&promise) & VALUE_PROMISE != 0);
        assert_eq!(main.status(), crate::api::ModuleStatus::Evaluated);

        let namespace = context
            .module_namespace(&main, ModuleNamespacePhase::Evaluation)
            .unwrap();
        context.set_global("ns", namespace).unwrap();
        assert_eq!(context.eval("ns.doubled").unwrap().as_number(), Some(84.0));
        assert!(main.identity_hash() != 0);
    }

    #[test]
    fn add_module_source_registers_a_module_the_engine_resolves() {
        let mut context = Context::new().unwrap();
        context.add_module_source("greeting", b"hello", ModuleSourceKind::Text);
        context.add_module_source("data", br#"{"n": 7}"#, ModuleSourceKind::Json);
        let main = context
            .compile_module(
                "main",
                Some("main.js"),
                "import greeting from 'greeting';\n\
                 import data from 'data';\n\
                 export const text = greeting;\n\
                 export const n = data.n;",
            )
            .unwrap();
        context.instantiate_module(&main).unwrap();
        context.evaluate_module(&main).unwrap();
        let namespace = context
            .module_namespace(&main, ModuleNamespacePhase::Evaluation)
            .unwrap();
        context.set_global("ns", namespace).unwrap();
        assert_eq!(
            context.eval("ns.text").unwrap().as_string().as_deref(),
            Some("hello"),
            "the text module's default export is the registered bytes"
        );
        assert_eq!(
            context.eval("ns.n").unwrap().as_number(),
            Some(7.0),
            "the json module's default export is the parsed value"
        );
    }

    #[test]
    fn set_host_hooks_forwards_the_static_import_resolver() {
        #[derive(Debug)]
        struct Specifiers;

        impl HostHooks for Specifiers {
            fn resolve_imported_specifier(
                &self,
                specifier: &JsString,
                referrer: Option<&JsString>,
            ) -> Option<JsString> {
                let referrer = referrer?.to_string_lossy();
                let specifier = specifier.to_string_lossy();
                if !specifier.starts_with('.') {
                    return None;
                }
                let mut parts: Vec<&str> = match referrer.rsplit_once('/') {
                    Some((dir, _)) if !dir.is_empty() => dir.split('/').collect(),
                    _ => Vec::new(),
                };
                for segment in specifier.split('/') {
                    match segment {
                        "" | "." => {}
                        ".." => {
                            parts.pop()?;
                        }
                        other => parts.push(other),
                    }
                }
                Some(JsString::from_utf8(&parts.join("/")))
            }
        }

        let mut context = Context::new().unwrap();
        // Installed the documented way: the wrapper between the agent and these
        // hooks must forward the resolver, or every relative import below is
        // looked up as written and instantiation fails.
        context.set_host_hooks(Box::new(Specifiers));
        context.add_module_source(
            "lib/a.js",
            b"export { value } from './b.js';",
            ModuleSourceKind::Js,
        );
        context.add_module_source(
            "lib/b.js",
            b"export const value = 42;",
            ModuleSourceKind::Js,
        );
        let main = context
            .compile_module(
                "entry.js",
                Some("entry.js"),
                "import { value } from './lib/a.js';\nexport const answer = value;",
            )
            .unwrap();
        context.instantiate_module(&main).unwrap();
        context.evaluate_module(&main).unwrap();
        let namespace = context
            .module_namespace(&main, ModuleNamespacePhase::Evaluation)
            .unwrap();
        context.set_global("ns", namespace).unwrap();
        assert_eq!(
            context.eval("ns.answer").unwrap().as_number(),
            Some(42.0),
            "each specifier resolves from the file that wrote it"
        );
    }

    #[test]
    fn a_modules_stalled_top_level_await_is_reported() {
        let mut context = Context::new().unwrap();
        let done = context
            .compile_module("done", Some("done.js"), "export const x = 1;")
            .unwrap();
        context.instantiate_module(&done).unwrap();
        context.evaluate_module(&done).unwrap();
        assert!(done.stalled_top_level_await_modules().is_empty());

        let waiting = context
            .compile_module(
                "waiting",
                Some("waiting.js"),
                "await new Promise(() => {});",
            )
            .unwrap();
        context.instantiate_module(&waiting).unwrap();
        context.evaluate_module(&waiting).unwrap();
        let stalled = waiting.stalled_top_level_await_modules();
        assert_eq!(stalled.len(), 1);
        assert!(stalled[0].as_api_module() == waiting.as_api_module());
    }

    #[test]
    #[cfg(feature = "wasm")]
    fn wasm_modules_compile_and_round_trip() {
        // (func (export "add") (param i32 i32) (result i32) local.get 0
        //   local.get 1 i32.add), the module V8's own sample carries.
        const ADD: &[u8] = &[
            0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00, 0x01, 0x07, 0x01, 0x60, 0x02, 0x7f,
            0x7f, 0x01, 0x7f, 0x03, 0x02, 0x01, 0x00, 0x07, 0x07, 0x01, 0x03, 0x61, 0x64, 0x64,
            0x00, 0x00, 0x0a, 0x09, 0x01, 0x07, 0x00, 0x20, 0x00, 0x20, 0x01, 0x6a, 0x0b,
        ];
        let mut context = Context::new().unwrap();
        let module = context.compile_wasm_module(ADD).unwrap();
        assert!(context.value_type_mask(&module) & VALUE_OBJECT != 0);

        let compiled = context.wasm_compiled_module(&module).unwrap();
        let again = context.wasm_module_object(&compiled).unwrap();
        context.set_global("m", again).unwrap();
        assert_eq!(
            context
                .eval("new WebAssembly.Instance(m).exports.add(3, 4)")
                .unwrap()
                .as_number(),
            Some(7.0)
        );

        // A value that is not a module object is the engine's TypeError, not a
        // panic.
        let not_a_module = context.eval("({})").unwrap();
        assert!(context.wasm_compiled_module(&not_a_module).is_err());
    }

    #[test]
    fn a_template_constructor_builds_instances_with_its_prototype() {
        let mut context = Context::new().unwrap();
        let prototype = context.create_object().unwrap();
        context
            .define_accessor(
                &prototype,
                "kind",
                Some(Box::new(|_| Ok(JsValue::number(42.0)))),
                None,
            )
            .unwrap();
        let constructor = context
            .create_template_constructor(
                "Thing",
                1,
                TemplateInstance {
                    prototype,
                    internal_fields: 1,
                    api_wrapper: true,
                    allow_construction: true,
                },
                Box::new(|_| Ok(JsValue::undefined())),
            )
            .unwrap();
        context.set_global("Thing", constructor).unwrap();

        assert_eq!(
            context.eval("new Thing().kind").unwrap().as_number(),
            Some(42.0)
        );
        assert_eq!(
            context
                .eval("new Thing().constructor === Thing")
                .unwrap()
                .as_boolean(),
            Some(true)
        );
        assert_eq!(
            context
                .eval("Object.getPrototypeOf(new Thing()) === Thing.prototype")
                .unwrap()
                .as_boolean(),
            Some(true)
        );

        // Prototype reads and writes go through the engine's own internal
        // method, so a cycle is refused rather than installed.
        let plain = context.create_object().unwrap();
        let proto = context.create_object().unwrap();
        assert!(
            context
                .set_object_prototype(&plain.as_value(), &proto.as_value())
                .unwrap()
        );
        let read = context
            .object_prototype(&plain.as_value())
            .unwrap()
            .expect("a prototype");
        assert_eq!(read.0.bits(), proto.as_value().0.bits());
        assert!(
            !context
                .set_object_prototype(&proto.as_value(), &plain.as_value())
                .unwrap(),
            "a prototype cycle is refused"
        );
    }

    #[test]
    fn a_context_registers_its_agent_at_a_stable_address() {
        // `Context::new` registers the agent with the thread-local live-agent
        // registry at realm initialization, then moves the agent into the
        // context and returns it by value. The registry holds a raw address, so
        // it must name the address the context keeps for the agent's whole
        // life, not the dead pre-move stack slot. A sibling context's
        // collection traces that address, so a stale one is a use-after-free.
        let context = Context::new().unwrap();
        let ptr = context.agent() as *const Agent;
        assert!(
            crate::agent::is_live_agent(ptr),
            "the context's agent must be registered at its own address"
        );
        // Moving the context (as the host does when it stores it) must not
        // change where the agent is rooted either.
        let moved = context;
        let moved_ptr = moved.agent() as *const Agent;
        assert_eq!(ptr, moved_ptr, "the boxed agent must not move");
        assert!(crate::agent::is_live_agent(moved_ptr));
    }

    #[test]
    fn max_old_space_terminates_a_run_that_cannot_fit() {
        let mut context = Context::new().unwrap();
        context.set_max_old_space(1 << 20);
        let result =
            context.eval("var a = []; for (var i = 0; i < 200000; i++) a.push({ i: i }); a.length");
        assert!(
            result.is_err(),
            "a heap over the --max-old-space ceiling must terminate"
        );
    }

    #[test]
    fn a_young_generation_limit_paces_minor_collections() {
        use crux::heap::{GcGeneration, GcObserver};
        use std::cell::RefCell;
        use std::rc::Rc;

        struct Minors(Rc<RefCell<usize>>);
        impl GcObserver for Minors {
            fn prologue(&self, generation: GcGeneration) {
                if generation == GcGeneration::Minor {
                    *self.0.borrow_mut() += 1;
                }
            }
            fn epilogue(&self, _generation: GcGeneration) {}
        }
        const WORKLOAD: &str = "var a = []; for (var i = 0; i < 20000; i++) a.push({ i: i, s: 'x'.repeat(64) + i }); a.length";
        let run = |limit: Option<usize>| -> (usize, Option<f64>) {
            let mut context = Context::new().unwrap();
            let minors = Rc::new(RefCell::new(0usize));
            context.add_collection_observer(Box::new(Minors(Rc::clone(&minors))));
            if let Some(bytes) = limit {
                context.set_max_young_space(bytes);
            }
            let length = context.eval(WORKLOAD).unwrap().as_number();
            (*minors.borrow(), length)
        };
        let (limited, limited_len) = run(Some(64 * 1024));
        let (default, default_len) = run(None);
        assert_eq!(limited_len, Some(20000.0));
        assert_eq!(default_len, Some(20000.0));
        assert!(
            limited > default,
            "a 64 KiB young ceiling must pace more minors than the 16 MiB default ({limited} vs {default})"
        );
        // Resetting to 0 restores the default ceiling.
        let mut context = Context::new().unwrap();
        context.set_max_young_space(64 * 1024);
        context.set_max_young_space(0);
        assert_eq!(context.eval("1 + 1").unwrap().as_number(), Some(2.0));
    }

    #[test]
    fn can_block_gates_atomics_wait() {
        let mut context = Context::new().unwrap();
        let script = "globalThis.view = new Int32Array(new SharedArrayBuffer(4));";
        context.eval(script).unwrap();
        let error = context
            .eval(
                "try { Atomics.wait(globalThis.view, 0, 0, 0); 'allowed' } catch (e) { e.message }",
            )
            .unwrap();
        assert_eq!(
            error.as_string().as_deref(),
            Some("Atomics.wait cannot be called on the main thread"),
            "a realm that cannot block must refuse Atomics.wait even for a zero timeout"
        );
        context.set_can_block(true);
        let waited = context
            .eval("Atomics.wait(globalThis.view, 0, 0, 10)")
            .unwrap();
        assert_eq!(waited.as_string().as_deref(), Some("timed-out"));
    }

    #[test]
    fn a_host_callback_can_rewrap_a_shared_array_buffer() {
        let mut context = Context::new().unwrap();
        let rewrap = context
            .create_function(
                "rewrap",
                1,
                Box::new(|call| {
                    let value = call.arg(0).ok_or_else(|| {
                        JsError::new(ErrorKind::TypeError, "missing value".into())
                    })?;
                    let info = crate::embed::buffer_info(&value)
                        .ok_or_else(|| JsError::new(ErrorKind::TypeError, "not a buffer".into()))?;
                    assert!(info.is_shared, "the argument must be a SharedArrayBuffer");
                    call.shared_array_buffer_from_shared(info.block, info.byte_length)
                }),
            )
            .unwrap();
        context.set_global("rewrap", rewrap).unwrap();
        let result = context
            .eval(
                "var a = new SharedArrayBuffer(16); var b = rewrap(a); \
                 new Uint8Array(a)[0] = 7; \
                 var i = new Int32Array(b); Atomics.store(i, 1, 42); \
                 [b instanceof SharedArrayBuffer, b.byteLength, new Uint8Array(b)[0], \
                  Atomics.load(new Int32Array(a), 1)].join(',')",
            )
            .unwrap();
        assert_eq!(
            result.as_string().as_deref(),
            Some("true,16,7,42"),
            "the rewrapped SharedArrayBuffer must share the block with the original"
        );
    }

    #[test]
    fn sibling_allocation_keeps_the_first_context_alive() {
        // Two live contexts share the thread-local heap. A collection driven by
        // the second must root the first even though the first is not current
        // and has not entered a `with_agent` window since being built.
        let mut first = Context::new().unwrap();
        first.eval("globalThis.marker = 'alive';").unwrap();
        let mut second = Context::new().unwrap();
        second
            .eval("var acc = []; for (var i = 0; i < 100000; i++) acc.push({ i: i }); acc.length")
            .unwrap();
        second.agent_mut().collect_garbage();
        assert_eq!(
            first
                .eval("globalThis.marker")
                .unwrap()
                .as_string()
                .as_deref(),
            Some("alive")
        );
        assert_eq!(first.eval("1 + 1").unwrap().as_number(), Some(2.0));
    }

    #[test]
    fn eval_returns_the_completion_value() {
        assert_eq!(eval("1 + 2").as_number(), Some(3.0));
        assert_eq!(eval("'a' + 'b'").as_string().as_deref(), Some("ab"));
        assert_eq!(eval("undefined").type_name(), "undefined");
    }

    #[test]
    fn value_type_mask_reports_shapes_and_brands() {
        let mut context = Context::new().unwrap();
        let mask = |context: &mut Context, source: &str| {
            let value = context.eval(source).unwrap();
            context.value_type_mask(&value)
        };

        assert_eq!(mask(&mut context, "null"), VALUE_NULL);
        assert_eq!(
            mask(&mut context, "7"),
            VALUE_NUMBER | VALUE_INT32 | VALUE_UINT32
        );
        // Negative zero has no int32 sign of its own, so it is a uint32.
        assert_eq!(
            mask(&mut context, "-0"),
            VALUE_NUMBER | VALUE_INT32 | VALUE_UINT32
        );
        assert_eq!(mask(&mut context, "-1"), VALUE_NUMBER | VALUE_INT32);
        assert_eq!(mask(&mut context, "3.5"), VALUE_NUMBER);
        assert_eq!(mask(&mut context, "'x'"), VALUE_STRING);
        assert_eq!(mask(&mut context, "() => 1"), VALUE_OBJECT | VALUE_FUNCTION);
        assert_eq!(mask(&mut context, "({})"), VALUE_OBJECT);
        assert_eq!(mask(&mut context, "[]"), VALUE_OBJECT | VALUE_ARRAY);
        assert_eq!(mask(&mut context, "new Date(0)"), VALUE_OBJECT | VALUE_DATE);
        assert_eq!(mask(&mut context, "new Map()"), VALUE_OBJECT | VALUE_MAP);
        assert_eq!(
            mask(&mut context, "new Uint8Array(1)"),
            VALUE_OBJECT | VALUE_TYPED_ARRAY
        );
        assert_eq!(
            mask(&mut context, "new ArrayBuffer(1)"),
            VALUE_OBJECT | VALUE_ARRAY_BUFFER
        );
        // A Date is an object, so it carries no other shape bit.
        assert_eq!(mask(&mut context, "new Date(0)") & VALUE_ARRAY, 0);
    }

    #[test]
    fn value_is_constructor_narrows_arrows_and_methods() {
        let mut context = Context::new().unwrap();
        let is_constructor = |context: &mut Context, source: &str| {
            let value = context.eval(source).unwrap();
            context.value_is_constructor(&value)
        };

        assert!(is_constructor(&mut context, "(function () {})"));
        assert!(is_constructor(&mut context, "(function () {}).bind(null)"));
        assert!(!is_constructor(&mut context, "() => 1"));
        assert!(!is_constructor(&mut context, "({ m() {} }).m"));
        assert!(!is_constructor(&mut context, "(async function () {})"));
        assert!(!is_constructor(&mut context, "(function* () {})"));
    }

    #[test]
    fn register_fn_installs_a_callable_global() {
        let mut context = Context::new().unwrap();
        context
            .register_fn(
                "sum",
                2,
                Box::new(|call| {
                    let a = call
                        .arg(0)
                        .and_then(|value| value.as_number())
                        .unwrap_or(0.0);
                    let b = call
                        .arg(1)
                        .and_then(|value| value.as_number())
                        .unwrap_or(0.0);
                    Ok(JsValue::number(a + b))
                }),
            )
            .unwrap();
        assert_eq!(
            context.eval("typeof sum").unwrap().as_string().as_deref(),
            Some("function")
        );
        assert_eq!(
            context.eval("sum.name").unwrap().as_string().as_deref(),
            Some("sum")
        );
        assert_eq!(context.eval("sum.length").unwrap().as_number(), Some(2.0));
        assert_eq!(context.eval("sum(20, 22)").unwrap().as_number(), Some(42.0));
        // %Function.prototype% is wired ...
        assert_eq!(
            context
                .eval("typeof sum.call")
                .unwrap()
                .as_string()
                .as_deref(),
            Some("function")
        );
        assert_eq!(
            context
                .eval("sum.hasOwnProperty('length')")
                .unwrap()
                .as_boolean(),
            Some(true)
        );
        // ... and the function is not constructible.
        assert_eq!(
            context
                .eval("(() => { try { new sum(1, 2); return 'no'; } catch (e) { return 'throws'; } })()")
                .unwrap()
                .as_string()
                .as_deref(),
            Some("throws")
        );
    }

    #[test]
    fn host_function_receives_this_and_arguments() {
        struct Observed {
            this: String,
            length: usize,
            first: Option<String>,
            args: usize,
        }

        let mut context = Context::new().unwrap();
        let seen: Rc<RefCell<Vec<Observed>>> = Rc::new(RefCell::new(Vec::new()));
        let captured = seen.clone();
        context
            .register_fn(
                "record",
                0,
                Box::new(move |call| {
                    captured.borrow_mut().push(Observed {
                        this: call.this().type_name().to_string(),
                        length: call.length(),
                        first: call.arg(0).and_then(|value| value.as_string()),
                        args: call.args().len(),
                    });
                    Ok(JsValue::undefined())
                }),
            )
            .unwrap();
        context
            .eval("const holder = { m: record }; holder.m('a', 'b')")
            .unwrap();
        let seen = seen.borrow();
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].this, "object");
        assert_eq!(seen[0].length, 2);
        assert_eq!(seen[0].first.as_deref(), Some("a"));
        assert_eq!(seen[0].args, 2);
    }

    #[test]
    fn a_property_key_goes_through_to_property_key() {
        let mut context = Context::new().unwrap();
        let object = context.create_object().unwrap();
        context
            .set_property(
                object.as_value(),
                JsValue::number(7.0),
                JsValue::number(3.0),
            )
            .unwrap();
        // The number key and the string key name the same property, because the
        // engine's ToPropertyKey runs, not a facade-side conversion.
        assert_eq!(
            context
                .get_property(object.as_value(), JsValue::string("7"))
                .unwrap()
                .as_number(),
            Some(3.0)
        );
        // A host object with a `toString` is coerced by the language, not read
        // as the object's identity.
        context
            .eval("globalThis.keyed = { toString: () => 'made' }")
            .unwrap();
        let keyed = context.eval("keyed").unwrap();
        context
            .set_property(object.as_value(), keyed, JsValue::number(4.0))
            .unwrap();
        assert_eq!(
            context
                .get_property(object.as_value(), JsValue::string("made"))
                .unwrap()
                .as_number(),
            Some(4.0)
        );
    }

    #[test]
    fn has_delete_and_own_property_follow_the_language() {
        let mut context = Context::new().unwrap();
        let object = context.create_object().unwrap();
        let key = JsValue::string("mark");

        assert!(
            !context
                .has_property(object.as_value(), key.clone())
                .unwrap()
        );
        context
            .set_property(object.as_value(), key.clone(), JsValue::number(3.0))
            .unwrap();
        assert!(
            context
                .has_property(object.as_value(), key.clone())
                .unwrap()
        );
        // The chain counts: %Object.prototype% has `toString`.
        assert!(
            context
                .has_property(object.as_value(), JsValue::string("toString"))
                .unwrap()
        );

        // An own property is visible to the own-property read; an inherited one
        // is not.
        assert_eq!(
            context
                .get_own_property(object.as_value(), key.clone())
                .unwrap()
                .and_then(|value| value.as_number()),
            Some(3.0)
        );
        assert!(
            context
                .get_own_property(object.as_value(), JsValue::string("toString"))
                .unwrap()
                .is_none()
        );

        assert!(
            context
                .delete_property(object.as_value(), key.clone())
                .unwrap()
        );
        assert!(!context.has_property(object.as_value(), key).unwrap());
    }

    #[test]
    fn own_property_kind_splits_named_from_indexed() {
        let mut context = Context::new().unwrap();
        let object = context.create_object().unwrap();

        assert_eq!(
            context
                .own_property_kind(object.as_value(), JsValue::string("mark"))
                .unwrap(),
            None
        );
        context
            .set_property(
                object.as_value(),
                JsValue::string("mark"),
                JsValue::number(1.0),
            )
            .unwrap();
        assert_eq!(
            context
                .own_property_kind(object.as_value(), JsValue::string("mark"))
                .unwrap(),
            Some(OwnProperty::DataNamed)
        );

        // An array-index key is the indexed kind. 1.5 is a canonical numeric
        // index but not an array index, so it stays a named property, which is
        // what V8's named store would answer.
        context
            .set_property(
                object.as_value(),
                JsValue::number(0.0),
                JsValue::number(2.0),
            )
            .unwrap();
        assert_eq!(
            context
                .own_property_kind(object.as_value(), JsValue::string("0"))
                .unwrap(),
            Some(OwnProperty::DataIndexed)
        );
        context
            .set_property(
                object.as_value(),
                JsValue::string("1.5"),
                JsValue::number(3.0),
            )
            .unwrap();
        assert_eq!(
            context
                .own_property_kind(object.as_value(), JsValue::string("1.5"))
                .unwrap(),
            Some(OwnProperty::DataNamed)
        );

        // An accessor is the callback kind, and the getter still runs through
        // the own-property read.
        context
            .eval("globalThis.accessorHost = {}; Object.defineProperty(accessorHost, 'x', { get: () => 7 })")
            .unwrap();
        let host = context.eval("accessorHost").unwrap();
        assert_eq!(
            context
                .own_property_kind(host.clone(), JsValue::string("x"))
                .unwrap(),
            Some(OwnProperty::CallbackNamed)
        );
        assert_eq!(
            context
                .get_own_property(host, JsValue::string("x"))
                .unwrap()
                .and_then(|value| value.as_number()),
            Some(7.0)
        );
    }

    #[test]
    fn the_in_operator_asks_a_host_object_first() {
        // Non-masking by default: the engine offers the key to the host before
        // its own own-property walk, and `kNo` (here, `None`) falls back.
        struct OnlyBeta;
        impl crux::host::HostOps for OnlyBeta {
            fn has_property(
                &self,
                _object: &crux::object::JsObject,
                key: &crux::property::PropertyKey,
            ) -> Option<Result<bool, JsError>> {
                let crux::property::PropertyKey::String(id) = key else {
                    return None;
                };
                // `None` is `kNo`: the engine's own [[HasProperty]] must still
                // run, which is how an inherited `toString` is found.
                if crux::lookup(*id).to_string_lossy() == "beta" {
                    Some(Ok(true))
                } else {
                    None
                }
            }
        }
        impl std::fmt::Debug for OnlyBeta {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("OnlyBeta")
            }
        }

        let mut context = Context::new().unwrap();
        let object = context
            .create_host_object(std::rc::Rc::new(OnlyBeta))
            .unwrap();
        context.set_global("hosted", object.as_value()).unwrap();

        // The seam itself, before the operator: the host answers `beta`.
        assert!(
            object
                .0
                .has_property_key(&crux::property::PropertyKey::from_utf8("beta"))
                .unwrap(),
            "the host object's own [[HasProperty]] did not reach the host"
        );
        assert!(
            crate::module::has_property_with_deferred_trigger(
                context.agent_mut(),
                &object.0,
                &crux::property::PropertyKey::from_utf8("beta"),
            )
            .unwrap(),
            "the operator's HasProperty did not reach the host"
        );
        // A key the host declines falls through to the engine's own walk.
        assert!(
            crate::module::has_property_with_deferred_trigger(
                context.agent_mut(),
                &object.0,
                &crux::property::PropertyKey::from_utf8("toString"),
            )
            .unwrap(),
            "a declined key did not reach the prototype chain"
        );

        assert_eq!(
            context
                .eval("'beta' in hosted ? 1 : 0")
                .unwrap()
                .as_number(),
            Some(1.0)
        );
        // A key the host declines still answers from the engine, which is the
        // fallback the seam documents.
        assert_eq!(
            context
                .eval("'toString' in hosted ? 1 : 0")
                .unwrap()
                .as_number(),
            Some(1.0)
        );
        assert_eq!(
            context
                .eval("'gamma' in hosted ? 1 : 0")
                .unwrap()
                .as_number(),
            Some(0.0)
        );
    }

    #[test]
    fn host_function_error_throws_a_real_error() {
        let mut context = Context::new().unwrap();
        context
            .register_fn(
                "fail",
                0,
                Box::new(|_| Err(JsError::new(ErrorKind::RangeError, "nope".into()))),
            )
            .unwrap();
        assert_eq!(
            context
                .eval(
                    "(() => { try { fail(); } catch (e) { return e.name + ':' + e.message; } })()"
                )
                .unwrap()
                .as_string()
                .as_deref(),
            Some("RangeError:nope")
        );
    }

    #[test]
    fn host_function_throws_arbitrary_values() {
        let mut context = Context::new().unwrap();
        context
            .register_fn(
                "rethrow",
                1,
                Box::new(|call| Err(call.arg(0).unwrap_or_else(JsValue::undefined).thrown())),
            )
            .unwrap();
        assert_eq!(
            context
                .eval("(() => { try { rethrow('boom'); } catch (e) { return e; } })()")
                .unwrap()
                .as_string()
                .as_deref(),
            Some("boom")
        );
        assert_eq!(
            context
                .eval("(() => { const o = { code: 7 }; try { rethrow(o); } catch (e) { return e.code; } })()")
                .unwrap()
                .as_number(),
            Some(7.0)
        );
    }

    #[test]
    fn a_pause_request_stops_the_run_without_running_the_enclosing_finally() {
        // The property that decides the shape of the pause protocol: it is an
        // outcome, not an error. If it travelled as an error, the interpreter's
        // try machinery would run `fin = true`, which is a different program.
        let mut context = Context::new().unwrap();
        let pause_now = context
            .create_function(
                "pauseNow",
                0,
                Box::new(|call| {
                    crate::context::callback_agent(call.agent_ptr())?.request_pause();
                    Ok(JsValue::undefined())
                }),
            )
            .unwrap();
        context.set_global("pauseNow", pause_now).unwrap();
        context.agent_mut().set_debug_attached(true).unwrap();
        let error = context
            .eval(
                "globalThis.ran = false; globalThis.fin = false; \
                 try { pauseNow(); globalThis.ran = true; } finally { globalThis.fin = true; }",
            )
            .unwrap_err();
        assert_eq!(
            error.message, "execution paused at the host's request",
            "the pause must reach the entry point as its own signal"
        );
        assert_eq!(
            context.agent().paused_reason(),
            Some(crate::ir::PauseReason::Requested),
            "the stopped run is parked on the agent"
        );
        // A parked Vm holds frame slots and stack entries, so it has to be a GC
        // root while it sits there. Frame reads (step 3) are what will inspect
        // them; a collection here is what catches a missing trace meanwhile.
        context.agent().collect_garbage();
        let run = context
            .agent()
            .take_paused_run()
            .expect("the state survives the stop");
        assert!(
            {
                let level = run.levels.first().expect("the stop parked an activation");
                level.vm.ip > 0
                    && matches!(
                        level.body.steps[level.vm.ip - 1],
                        crate::ir::Step::DebugCheck { .. }
                    )
            },
            "the parked Vm stopped at the point it observed"
        );
        assert_eq!(
            context.eval("globalThis.ran").unwrap().as_boolean(),
            Some(false),
            "the statement after the pause must not run"
        );
        assert_eq!(
            context.eval("globalThis.fin").unwrap().as_boolean(),
            Some(false),
            "the pause must not be routed through the try machinery"
        );
    }

    #[test]
    fn a_pause_requested_inside_a_called_function_stops_in_that_function() {
        // A session runs every call on a `Vm` of its own (the certified nested
        // lane is refused while one is attached), so a stop below the script's
        // activation parks two levels: the callee where it stopped, and the
        // caller's call site, which is where the callee's result lands on
        // resume (`.notes/chromium-facade.md` section 14.4).
        let mut context = Context::new().unwrap();
        let pause_now = context
            .create_function(
                "pauseNow",
                0,
                Box::new(|call| {
                    crate::context::callback_agent(call.agent_ptr())?.request_pause();
                    Ok(JsValue::undefined())
                }),
            )
            .unwrap();
        context.set_global("pauseNow", pause_now).unwrap();
        context.agent_mut().set_debug_attached(true).unwrap();
        let error = context
            .eval(
                "globalThis.ran = false; globalThis.after = false; \
                 function f() { pauseNow(); globalThis.ran = true; } \
                 f(); \
                 globalThis.after = true;",
            )
            .unwrap_err();
        assert_eq!(error.message, "execution paused at the host's request");
        assert_eq!(
            context.agent().paused_depth(),
            2,
            "the callee's activation and the caller's both park"
        );
        assert_eq!(
            context.eval("globalThis.ran").unwrap().as_boolean(),
            Some(false),
            "the statement the request reached inside the callee has not run"
        );
        assert_eq!(
            context.eval("globalThis.after").unwrap().as_boolean(),
            Some(false),
            "the statement after the call has not run either"
        );
        crate::eval::resume_paused(context.agent_mut()).unwrap();
        assert_eq!(
            context.eval("globalThis.ran").unwrap().as_boolean(),
            Some(true),
            "the callee finishes on resume"
        );
        assert_eq!(
            context.eval("globalThis.after").unwrap().as_boolean(),
            Some(true),
            "the callee's result lands at the call site and the script continues"
        );
    }

    #[test]
    fn a_breakpoint_in_a_called_function_stops_there_and_report_its_position() {
        let mut context = Context::new().unwrap();
        context.agent_mut().set_debug_attached(true).unwrap();
        let source = "globalThis.ran = false; \
                      function f() { globalThis.ran = true; return 7; } \
                      globalThis.got = f();";
        let offset = source.find("globalThis.ran = true;").unwrap() as u32;
        context.agent_mut().set_breakpoints(&[offset]);
        let error = context.eval(source).unwrap_err();
        assert_eq!(error.message, "execution paused at a breakpoint");
        assert_eq!(
            context.agent().paused_position().map(|span| span.start),
            Some(offset),
            "the stop names the statement inside the callee"
        );
        assert_eq!(context.agent().paused_depth(), 2);
        assert_eq!(
            context.eval("globalThis.ran").unwrap().as_boolean(),
            Some(false)
        );
        crate::eval::resume_paused(context.agent_mut()).unwrap();
        assert_eq!(
            context.eval("globalThis.got").unwrap().as_number(),
            Some(7.0),
            "the callee's return value lands at the caller's call site"
        );
    }

    #[test]
    fn a_call_that_throws_after_a_resume_reaches_the_callers_handler() {
        let mut context = Context::new().unwrap();
        context.agent_mut().set_debug_attached(true).unwrap();
        let source = "globalThis.caught = null; \
                      function f() { let stop = 1; throw new Error('boom'); } \
                      try { f(); } catch (e) { globalThis.caught = e.message; } \
                      globalThis.done = true;";
        let offset = source.find("let stop").unwrap() as u32;
        context.agent_mut().set_breakpoints(&[offset]);
        let error = context.eval(source).unwrap_err();
        assert_eq!(error.message, "execution paused at a breakpoint");
        crate::eval::resume_paused(context.agent_mut()).unwrap();
        assert_eq!(
            context
                .eval("globalThis.caught")
                .unwrap()
                .as_string()
                .map(|s| s.to_string()),
            Some("boom".to_string()),
            "the throw travels to the caller's handler, which was open above the call"
        );
        assert_eq!(
            context.eval("globalThis.done").unwrap().as_boolean(),
            Some(true)
        );
    }

    #[test]
    fn a_stop_two_calls_down_parks_every_activation() {
        let mut context = Context::new().unwrap();
        context.agent_mut().set_debug_attached(true).unwrap();
        let source = "globalThis.seen = 0; \
                      function inner() { globalThis.seen = 1; return 2; } \
                      function outer() { return inner() + 1; } \
                      globalThis.total = outer();";
        let offset = source.find("globalThis.seen = 1").unwrap() as u32;
        context.agent_mut().set_breakpoints(&[offset]);
        let error = context.eval(source).unwrap_err();
        assert_eq!(error.message, "execution paused at a breakpoint");
        assert_eq!(
            context.agent().paused_depth(),
            3,
            "the script, the outer call and the inner call all park"
        );
        crate::eval::resume_paused(context.agent_mut()).unwrap();
        assert_eq!(
            context.eval("globalThis.total").unwrap().as_number(),
            Some(3.0),
            "each level's result lands at the call site above it, in order"
        );
    }

    #[test]
    fn stepping_over_a_call_that_returns_stops_in_the_caller() {
        let mut context = Context::new().unwrap();
        context.agent_mut().set_debug_attached(true).unwrap();
        let source = "globalThis.a = 0;\n\
                      function f() { globalThis.a = 1; }\n\
                      f();\n\
                      globalThis.after = 1;";
        let at = source.find("globalThis.a = 1;").unwrap() as u32;
        let after = source.find("globalThis.after = 1;").unwrap() as u32;
        context.agent_mut().set_breakpoints(&[at]);
        let error = context.eval(source).unwrap_err();
        assert_eq!(error.message, "execution paused at a breakpoint");
        assert_eq!(context.agent().paused_depth(), 2);
        context.request_step(crate::ir::StepMode::Over);
        let error = crate::eval::resume_paused(context.agent_mut()).unwrap_err();
        assert_eq!(error.message, "execution paused after a step");
        assert_eq!(
            context.agent().paused_position().map(|span| span.start),
            Some(after),
            "the callee returned, so the step lands on the script's next statement"
        );
        assert_eq!(
            context.agent().paused_depth(),
            1,
            "only the script's activation is parked at that stop"
        );
        assert_eq!(
            context.agent().paused_reason(),
            Some(crate::ir::PauseReason::Step)
        );
        crate::eval::resume_paused(context.agent_mut()).unwrap();
    }

    #[test]
    fn stepping_into_a_call_stops_in_the_callee() {
        let mut context = Context::new().unwrap();
        context.agent_mut().set_debug_attached(true).unwrap();
        let source = "globalThis.trace = [];\n\
                      function g() { globalThis.trace.push(1); return 1; }\n\
                      function f() { g(); globalThis.after = 1; }\n\
                      f();";
        let call = source.find("g();").unwrap() as u32;
        let inside = source.find("globalThis.trace.push(1);").unwrap() as u32;
        context.agent_mut().set_breakpoints(&[call]);
        let error = context.eval(source).unwrap_err();
        assert_eq!(error.message, "execution paused at a breakpoint");
        assert_eq!(context.agent().paused_depth(), 2);
        context.request_step(crate::ir::StepMode::Into);
        let error = crate::eval::resume_paused(context.agent_mut()).unwrap_err();
        assert_eq!(error.message, "execution paused after a step");
        assert_eq!(
            context.agent().paused_position().map(|span| span.start),
            Some(inside),
            "step-into stops at the first point of the callee"
        );
        assert_eq!(
            context.agent().paused_depth(),
            3,
            "the script, f and g are all parked"
        );
        crate::eval::resume_paused(context.agent_mut()).unwrap();
        assert_eq!(
            context.eval("globalThis.after").unwrap().as_number(),
            Some(1.0)
        );
    }

    #[test]
    fn stepping_out_stops_in_the_caller() {
        let mut context = Context::new().unwrap();
        context.agent_mut().set_debug_attached(true).unwrap();
        let source = "globalThis.trace = [];\n\
                      function g() { globalThis.trace.push(1); return 1; }\n\
                      function f() { g(); globalThis.after = 1; }\n\
                      f();";
        let inside = source.find("globalThis.trace.push(1);").unwrap() as u32;
        let after = source.find("globalThis.after = 1;").unwrap() as u32;
        context.agent_mut().set_breakpoints(&[inside]);
        let error = context.eval(source).unwrap_err();
        assert_eq!(error.message, "execution paused at a breakpoint");
        assert_eq!(context.agent().paused_depth(), 3);
        context.request_step(crate::ir::StepMode::Out);
        let error = crate::eval::resume_paused(context.agent_mut()).unwrap_err();
        assert_eq!(error.message, "execution paused after a step");
        assert_eq!(
            context.agent().paused_position().map(|span| span.start),
            Some(after),
            "step-out stops where the caller resumes, not at a deeper point"
        );
        assert_eq!(context.agent().paused_depth(), 2);
        crate::eval::resume_paused(context.agent_mut()).unwrap();
    }

    #[test]
    fn a_breakpoint_inside_a_constructor_stops_there() {
        let mut context = Context::new().unwrap();
        context.agent_mut().set_debug_attached(true).unwrap();
        let source = "function P(x) { globalThis.seen = x; this.x = x; }\n\
                      globalThis.p = new P(3);";
        let at = source.find("globalThis.seen = x;").unwrap() as u32;
        context.agent_mut().set_breakpoints(&[at]);
        let error = context.eval(source).unwrap_err();
        assert_eq!(error.message, "execution paused at a breakpoint");
        assert_eq!(context.agent().paused_depth(), 2);
        assert_eq!(
            context.agent().paused_frames()[0].function_name.as_deref(),
            Some("P"),
            "the halt is in the constructor's activation"
        );
        assert_eq!(
            context.evaluate_paused("x").unwrap().as_number(),
            Some(3.0),
            "the constructor's parameter is in view"
        );
        crate::eval::resume_paused(context.agent_mut()).unwrap();
        assert_eq!(
            context.eval("globalThis.p.x").unwrap().as_number(),
            Some(3.0),
            "the instance the resume produced is the one `new` returns"
        );
    }

    #[test]
    fn a_breakpoint_inside_a_derived_constructor_stops_there() {
        let mut context = Context::new().unwrap();
        context.agent_mut().set_debug_attached(true).unwrap();
        let source = "class A { constructor() { this.a = 1; } }\n\
                      class B extends A { constructor() { super(); globalThis.seen = 1; } }\n\
                      globalThis.inst = new B();";
        let at = source.find("globalThis.seen = 1;").unwrap() as u32;
        context.agent_mut().set_breakpoints(&[at]);
        let error = context.eval(source).unwrap_err();
        assert_eq!(error.message, "execution paused at a breakpoint");
        assert_eq!(
            context.agent().paused_frames()[0].function_name.as_deref(),
            Some("B")
        );
        crate::eval::resume_paused(context.agent_mut()).unwrap();
        assert_eq!(
            context.eval("globalThis.inst.a").unwrap().as_number(),
            Some(1.0),
            "a derived constructor's `this` is the one `super()` bound"
        );
        assert_eq!(
            context
                .eval("globalThis.inst instanceof B")
                .unwrap()
                .as_boolean(),
            Some(true)
        );
    }

    #[test]
    fn a_constructor_that_returns_an_object_after_a_resume_overrides_this() {
        let mut context = Context::new().unwrap();
        context.agent_mut().set_debug_attached(true).unwrap();
        let source = "function Q() { globalThis.hit = 1; return { custom: true }; }\n\
                      globalThis.q = new Q();";
        let at = source.find("globalThis.hit = 1;").unwrap() as u32;
        context.agent_mut().set_breakpoints(&[at]);
        assert!(context.eval(source).is_err());
        crate::eval::resume_paused(context.agent_mut()).unwrap();
        assert_eq!(
            context.eval("globalThis.q.custom").unwrap().as_boolean(),
            Some(true),
            "the object return wins over the `this` the engine bound"
        );
    }

    #[test]
    fn a_throw_inside_a_constructor_after_a_resume_reaches_the_callers_handler() {
        let mut context = Context::new().unwrap();
        context.agent_mut().set_debug_attached(true).unwrap();
        let source = "globalThis.caught = null;\n\
                      function R() { globalThis.hit = 1; throw new Error('ctor'); }\n\
                      try { new R(); } catch (e) { globalThis.caught = e.message; }\n\
                      globalThis.done = true;";
        let at = source.find("globalThis.hit = 1;").unwrap() as u32;
        context.agent_mut().set_breakpoints(&[at]);
        assert!(context.eval(source).is_err());
        crate::eval::resume_paused(context.agent_mut()).unwrap();
        assert_eq!(
            context
                .eval("globalThis.caught")
                .unwrap()
                .as_string()
                .map(|s| s.to_string()),
            Some("ctor".to_string())
        );
        assert_eq!(
            context.eval("globalThis.done").unwrap().as_boolean(),
            Some(true)
        );
    }

    #[test]
    fn a_stop_reports_the_scopes_its_bindings_live_in() {
        let mut context = Context::new().unwrap();
        context.agent_mut().set_debug_attached(true).unwrap();
        let source = "let outer = 1;\n\
                      function f(param) {\n  let local = 2;\n  globalThis.hit = 1;\n  return param + local;\n}\n\
                      globalThis.result = f(10);";
        let at = source.find("globalThis.hit = 1;").unwrap() as u32;
        context.agent_mut().set_breakpoints(&[at]);
        assert!(context.eval(source).is_err());
        let scopes = context.paused_scopes(0).unwrap();
        let local = &scopes[0];
        assert_eq!(local.kind, crate::eval::PausedScopeKind::Local);
        let values: Vec<(String, Option<f64>)> = local
            .bindings
            .iter()
            .map(|binding| {
                (
                    binding.name.clone(),
                    binding.value.as_ref().and_then(|value| value.as_number()),
                )
            })
            .collect();
        assert!(
            values.contains(&("param".to_string(), Some(10.0))),
            "the halted activation's parameter is a binding of its own scope: {values:?}"
        );
        assert!(
            values.contains(&("local".to_string(), Some(2.0))),
            "{values:?}"
        );
        let global = scopes
            .iter()
            .find(|scope| scope.kind == crate::eval::PausedScopeKind::Global)
            .expect("the chain reaches the global record");
        assert!(
            global
                .bindings
                .iter()
                .any(|binding| binding.name == "outer"),
            "a top-level `let` is the global record's declarative half"
        );
        crate::eval::resume_paused(context.agent_mut()).unwrap();
        assert_eq!(
            context.eval("globalThis.result").unwrap().as_number(),
            Some(12.0)
        );
    }

    #[test]
    fn own_properties_lists_values_without_running_getters() {
        let mut context = Context::new().unwrap();
        let value = context
            .eval(
                "globalThis.probed = false; ({\n  a: 1,\n  get b() { globalThis.probed = true; return 2; },\n  [Symbol.iterator]: 3,\n})",
            )
            .unwrap();
        let properties = context.own_properties(value).unwrap();
        let named = |wanted: &str| {
            properties
                .iter()
                .find(|property| property.name.as_deref().is_some_and(|name| name == wanted))
                .unwrap_or_else(|| panic!("no property {wanted}"))
        };
        assert_eq!(
            named("a")
                .value
                .as_ref()
                .and_then(|value| value.as_number()),
            Some(1.0)
        );
        let accessor = named("b");
        assert!(
            accessor.accessor && accessor.value.is_none(),
            "an accessor reports its kind, never its value"
        );
        assert_eq!(
            context.eval("globalThis.probed").unwrap().as_boolean(),
            Some(false),
            "listing must not run a getter"
        );
        assert!(
            properties
                .iter()
                .any(|property| property.symbol.as_deref() == Some("Symbol.iterator")),
            "a symbol key is reported by its description"
        );
    }

    #[test]
    fn a_breakpoint_names_its_script_so_another_cannot_cross_trigger() {
        let mut context = Context::new().unwrap();
        context.agent_mut().set_debug_attached(true).unwrap();
        // The two scripts are the same length and both start their one statement
        // at offset 0, which is exactly the ambiguity an offset-only breakpoint
        // set has across scripts.
        let named = "globalThis.one = 1;";
        let other = "globalThis.two = 2;";
        assert_eq!(named.len(), other.len());
        let identity = context.script_identity(named);
        context.agent_mut().set_script_breakpoints(&[(identity, 0)]);
        assert!(
            context.eval(other).is_ok(),
            "a breakpoint in one script must not stop another"
        );
        assert!(context.agent().paused_reason().is_none());
        let error = context.eval(named).unwrap_err();
        assert_eq!(error.message, "execution paused at a breakpoint");
        assert_eq!(
            context.agent().paused_position().map(|span| span.start),
            Some(0)
        );
        crate::eval::resume_paused(context.agent_mut()).unwrap();
        assert_eq!(
            context.eval("globalThis.one").unwrap().as_number(),
            Some(1.0)
        );
    }

    #[test]
    fn a_breakpoint_inside_a_function_inherits_its_scripts_identity() {
        // A function body's spans are offsets into the text its script was
        // parsed from, so the body has to carry that script's identity or a
        // breakpoint inside a function could never fire.
        let mut context = Context::new().unwrap();
        context.agent_mut().set_debug_attached(true).unwrap();
        let named = "function fa() { globalThis.a = 1; }\nfa();";
        let other = "function fb() { globalThis.b = 1; }\nfb();";
        let at = named.find("globalThis.a = 1;").unwrap() as u32;
        let identity = context.script_identity(named);
        context
            .agent_mut()
            .set_script_breakpoints(&[(identity, at)]);
        assert!(context.eval(other).is_ok());
        assert!(context.agent().paused_reason().is_none());
        let error = context.eval(named).unwrap_err();
        assert_eq!(error.message, "execution paused at a breakpoint");
        assert_eq!(
            context.agent().paused_frames()[0].function_name.as_deref(),
            Some("fa"),
            "the stop is inside the function, not at the script's own point"
        );
        crate::eval::resume_paused(context.agent_mut()).unwrap();
        assert_eq!(context.eval("globalThis.a").unwrap().as_number(), Some(1.0));
    }

    #[test]
    fn a_throw_that_reaches_the_top_after_a_resume_is_that_error() {
        let mut context = Context::new().unwrap();
        context.agent_mut().set_debug_attached(true).unwrap();
        let source = "function f() { globalThis.s = 1; throw new Error('boom'); }\n\
                      f();";
        let at = source.find("globalThis.s = 1;").unwrap() as u32;
        context.agent_mut().set_breakpoints(&[at]);
        assert!(context.eval(source).is_err());
        let error = crate::eval::resume_paused(context.agent_mut()).unwrap_err();
        assert!(
            error.value.is_some(),
            "an uncaught throw reaches the host as the thrown value, not an \
             internal error: {}",
            error.message
        );
        assert!(context.agent().paused_reason().is_none());
    }

    #[test]
    fn a_stop_two_calls_down_reports_every_parked_activation_as_a_frame() {
        let mut context = Context::new().unwrap();
        context.agent_mut().set_debug_attached(true).unwrap();
        let source = "globalThis.seen = 0;\n\
                      function inner() { globalThis.seen = 1; return 2; }\n\
                      function outer() { return inner() + 1; }\n\
                      globalThis.total = outer();";
        let offset = source.find("globalThis.seen = 1").unwrap() as u32;
        context.agent_mut().set_breakpoints(&[offset]);
        assert!(context.eval(source).is_err());
        let frames = context.agent().paused_frames();
        let names: Vec<Option<&str>> = frames
            .iter()
            .map(|frame| frame.function_name.as_deref())
            .collect();
        assert_eq!(
            names,
            vec![Some("inner"), Some("outer"), None],
            "the innermost activation is first and the script's own frame has no name"
        );
        assert_eq!(
            (frames[0].line, frames[0].column),
            (2, 20),
            "the stopped frame reports where the stop is"
        );
        assert_eq!(
            (frames[1].line, frames[1].column),
            (3, 27),
            "a caller reports the call site the stop interrupted"
        );
        crate::eval::resume_paused(context.agent_mut()).unwrap();
        assert_eq!(
            context.eval("globalThis.total").unwrap().as_number(),
            Some(3.0)
        );
    }

    #[test]
    fn evaluating_at_a_stop_inside_a_callee_reads_the_callees_frame() {
        let mut context = Context::new().unwrap();
        context.agent_mut().set_debug_attached(true).unwrap();
        let source = "function f() { let local = 10; globalThis.at = 1; return local; } \
                      globalThis.result = f();";
        let offset = source.find("globalThis.at").unwrap() as u32;
        context.agent_mut().set_breakpoints(&[offset]);
        assert!(context.eval(source).is_err());
        assert_eq!(
            context.evaluate_paused("local * 2").unwrap().as_number(),
            Some(20.0),
            "the halted activation is the callee, so its slots are what the expression sees"
        );
        crate::eval::resume_paused(context.agent_mut()).unwrap();
        assert_eq!(
            context.eval("globalThis.result").unwrap().as_number(),
            Some(10.0)
        );
    }

    #[test]
    fn a_breakpoint_inside_a_hot_loop_body_stops_there() {
        // A certified loop body is the shape the interpreter's register lane
        // exists for, and a run that absorbed the loop's points would execute
        // the whole body without ever consulting the session.
        let mut context = Context::new().unwrap();
        context.agent_mut().set_debug_attached(true).unwrap();
        let source = "function sum(n) {\n\
                          var s = 0;\n\
                          for (var i = 0; i < n; i++) { s = s + i; }\n\
                          return s;\n\
                      }\n\
                      globalThis.r = sum(3);";
        let at = source.find("s = s + i;").unwrap() as u32;
        context.agent_mut().set_breakpoints(&[at]);
        let error = context.eval(source).unwrap_err();
        assert_eq!(error.message, "execution paused at a breakpoint");
        assert_eq!(
            context.agent().paused_position().map(|span| span.start),
            Some(at),
            "the point inside the loop body is where the run stopped"
        );
        // The same point comes round on every iteration, so resume until the
        // run finishes.
        let mut stops = 0;
        while crate::eval::resume_paused(context.agent_mut()).is_err() {
            stops += 1;
            assert!(stops < 10, "the run must reach its end");
        }
        assert_eq!(context.eval("globalThis.r").unwrap().as_number(), Some(3.0));
    }

    #[test]
    fn resuming_a_paused_script_runs_the_rest_of_it() {
        let mut context = Context::new().unwrap();
        let pause_now = context
            .create_function(
                "pauseNow",
                0,
                Box::new(|call| {
                    crate::context::callback_agent(call.agent_ptr())?.request_pause();
                    Ok(JsValue::undefined())
                }),
            )
            .unwrap();
        context.set_global("pauseNow", pause_now).unwrap();
        context.agent_mut().set_debug_attached(true).unwrap();
        let error = context
            .eval(
                "globalThis.ran = false; globalThis.fin = false; \
                 try { pauseNow(); globalThis.ran = true; } finally { globalThis.fin = true; } \
                 'done';",
            )
            .unwrap_err();
        assert_eq!(error.message, "execution paused at the host's request");
        let value = crate::eval::resume_paused(context.agent_mut()).unwrap();
        assert_eq!(
            value.as_string().map(|text| text.to_string_lossy()),
            Some("done".to_string()),
            "the resumed run completes the script"
        );
        assert_eq!(
            context.eval("globalThis.ran").unwrap().as_boolean(),
            Some(true),
            "the statement the pause stopped at runs on resume"
        );
        assert_eq!(
            context.eval("globalThis.fin").unwrap().as_boolean(),
            Some(true),
            "the finally completes as normal control flow"
        );
        assert!(
            context.agent().paused_reason().is_none(),
            "the paused slot is empty once the run finished"
        );
    }

    #[test]
    fn a_breakpoint_stops_the_run_at_its_statement() {
        // A breakpoint is a source offset, which is what a host gets when it
        // resolves a (script, line, column) against the script's text. The text
        // here is ASCII, so the byte offsets the test computes are the UTF-16
        // units the parser's spans count.
        let mut context = Context::new().unwrap();
        context.agent_mut().set_debug_attached(true).unwrap();
        let source = "globalThis.ran = false; try { globalThis.ran = true; } \
                      finally { globalThis.fin = true; } 'done';";
        let offset = source.find("globalThis.ran = true;").unwrap() as u32;
        context.agent_mut().set_breakpoints(&[offset]);
        let error = context.eval(source).unwrap_err();
        assert_eq!(error.message, "execution paused at a breakpoint");
        assert_eq!(
            context.agent().paused_reason(),
            Some(crate::ir::PauseReason::Breakpoint)
        );
        assert_eq!(
            context.agent().paused_position().map(|span| span.start),
            Some(offset),
            "the stop names the statement the breakpoint resolved to"
        );
        assert_eq!(
            context.eval("globalThis.ran").unwrap().as_boolean(),
            Some(false),
            "the breakpointed statement has not run yet"
        );
        let value = crate::eval::resume_paused(context.agent_mut()).unwrap();
        assert_eq!(
            value.as_string().map(|text| text.to_string_lossy()),
            Some("done".to_string()),
            "the resume passes the breakpoint and completes"
        );
        assert_eq!(
            context.eval("globalThis.ran").unwrap().as_boolean(),
            Some(true)
        );
        assert_eq!(
            context.eval("globalThis.fin").unwrap().as_boolean(),
            Some(true)
        );
    }

    #[test]
    fn a_breakpoint_off_a_statement_start_does_not_stop() {
        let mut context = Context::new().unwrap();
        context.agent_mut().set_debug_attached(true).unwrap();
        context.agent_mut().set_breakpoints(&[3]);
        assert_eq!(
            context
                .eval("globalThis.off = 1; globalThis.off")
                .unwrap()
                .as_number(),
            Some(1.0),
            "a point is matched by its own offset, not by neighbourhood"
        );
        assert!(context.agent().paused_reason().is_none());
    }

    #[test]
    fn evaluating_at_the_pause_sees_the_stopped_scope() {
        let mut context = Context::new().unwrap();
        let pause_now = context
            .create_function(
                "pauseNow",
                0,
                Box::new(|call| {
                    crate::context::callback_agent(call.agent_ptr())?.request_pause();
                    Ok(JsValue::undefined())
                }),
            )
            .unwrap();
        context.set_global("pauseNow", pause_now).unwrap();
        context.agent_mut().set_debug_attached(true).unwrap();
        let error = context
            .eval(
                "let counter = 41; globalThis.ran = false; \
                 try { pauseNow(); globalThis.ran = true; } \
                 finally { globalThis.fin = true; } 'done';",
            )
            .unwrap_err();
        assert_eq!(error.message, "execution paused at the host's request");

        assert_eq!(
            context.evaluate_paused("counter + 1").unwrap().as_number(),
            Some(42.0),
            "the scope the run stopped in is what the expression sees"
        );
        assert_eq!(
            context.agent().paused_reason(),
            Some(crate::ir::PauseReason::Requested),
            "an evaluation does not disturb the parked run"
        );
        assert_eq!(
            context
                .evaluate_paused("globalThis.ran")
                .unwrap()
                .as_boolean(),
            Some(false),
            "the stop is still where it was"
        );

        let value = crate::eval::resume_paused(context.agent_mut()).unwrap();
        assert_eq!(
            value.as_string().map(|text| text.to_string_lossy()),
            Some("done".to_string())
        );
        assert_eq!(
            context.eval("globalThis.ran").unwrap().as_boolean(),
            Some(true)
        );
    }

    #[test]
    fn evaluating_at_the_pause_reaches_the_halted_frames_slots() {
        // A call-free script is slotified (`script_slots_allows`), so its `var`
        // lives in the frame and the global is only a prologue/epilogue mirror.
        // That makes the two halves distinguishable: a read must see the slot,
        // and an assignment must not reach the global.
        let mut context = Context::new().unwrap();
        context.agent_mut().set_debug_attached(true).unwrap();
        let source = "var local = 41;
local = local + 1;
local;
";
        let offset = source.find("local = local + 1;").unwrap() as u32;
        context.agent_mut().set_breakpoints(&[offset]);

        let error = context.agent_mut().run_script(source).unwrap_err();
        assert_eq!(error.message, "execution paused at a breakpoint");
        assert_eq!(
            context.agent().paused_position().map(|span| span.start),
            Some(offset)
        );

        assert_eq!(
            context.evaluate_paused("local + 1").unwrap().as_number(),
            Some(42.0),
            "the slot local is in view"
        );
        assert_eq!(
            context
                .evaluate_paused("(local = 100, local)")
                .unwrap()
                .as_number(),
            Some(100.0)
        );
        assert!(
            context
                .evaluate_paused("globalThis.local")
                .unwrap()
                .is_undefined(),
            "the assignment reached the frame slot, not its global mirror"
        );

        let value = crate::eval::resume_paused(context.agent_mut()).unwrap();
        assert_eq!(
            value.as_number(),
            Some(101.0),
            "the resumed body reads the slot the evaluation wrote"
        );
        assert_eq!(
            context.eval("globalThis.local").unwrap().as_number(),
            Some(101.0),
            "the epilogue mirrors the slot once the script completes"
        );
    }

    #[test]
    fn create_object_builds_a_namespace() {
        let mut context = Context::new().unwrap();
        let host = context.create_object().unwrap();
        let hypot = context
            .create_function(
                "hypot",
                2,
                Box::new(|call| {
                    let a = call
                        .arg(0)
                        .and_then(|value| value.as_number())
                        .unwrap_or(0.0);
                    let b = call
                        .arg(1)
                        .and_then(|value| value.as_number())
                        .unwrap_or(0.0);
                    Ok(JsValue::number(a.hypot(b)))
                }),
            )
            .unwrap();
        host.set("hypot", hypot).unwrap();
        context.set_global("host", host.as_value()).unwrap();
        assert_eq!(
            context.eval("host.hypot(3, 4)").unwrap().as_number(),
            Some(5.0)
        );
        assert_eq!(
            context
                .eval("Object.getPrototypeOf(host) === Object.prototype")
                .unwrap()
                .as_boolean(),
            Some(true)
        );
    }

    #[test]
    fn create_array_builds_a_dense_array() {
        let mut context = Context::new().unwrap();
        let array = context
            .create_array(&[
                JsValue::number(1.0),
                JsValue::string("two"),
                JsValue::boolean(true),
            ])
            .unwrap();
        context.set_global("host_array", array).unwrap();
        assert_eq!(
            context
                .eval("Array.isArray(host_array)")
                .unwrap()
                .as_boolean(),
            Some(true)
        );
        assert_eq!(
            context.eval("host_array.length").unwrap().as_number(),
            Some(3.0)
        );
        assert_eq!(
            context.eval("host_array[0]").unwrap().as_number(),
            Some(1.0)
        );
        assert_eq!(
            context
                .eval("host_array[1]")
                .unwrap()
                .as_string()
                .as_deref(),
            Some("two")
        );
        assert_eq!(
            context.eval("host_array[2]").unwrap().as_boolean(),
            Some(true)
        );
        assert_eq!(
            context
                .eval("Object.getPrototypeOf(host_array) === Array.prototype")
                .unwrap()
                .as_boolean(),
            Some(true)
        );
        // Each element is an own data property, not a proxy or accessor.
        assert_eq!(
            context
                .eval("Object.getOwnPropertyDescriptor(host_array, '0').value")
                .unwrap()
                .as_number(),
            Some(1.0)
        );
        // An empty input is a valid empty array.
        let empty = context.create_array(&[]).unwrap();
        context.set_global("empty_array", empty).unwrap();
        assert_eq!(
            context.eval("empty_array.length").unwrap().as_number(),
            Some(0.0)
        );
    }

    #[test]
    fn function_call_exposes_coercions_and_zero_copy_args() {
        // The `args()` slice cast relies on the two types sharing a layout.
        assert_eq!(std::mem::size_of::<JsValue>(), std::mem::size_of::<Value>());
        assert_eq!(
            std::mem::align_of::<JsValue>(),
            std::mem::align_of::<Value>()
        );

        let mut context = Context::new().unwrap();
        context
            .register_fn(
                "coerce",
                2,
                Box::new(|call| {
                    assert_eq!(call.args().len(), call.length());
                    assert_eq!(call.args()[0].as_number(), Some(1.0));
                    let number = call.to_number(&JsValue::string("41"))?;
                    let text = call.to_string(&JsValue::boolean(true))?;
                    Ok(JsValue::string(format!("{number}:{text}")))
                }),
            )
            .unwrap();
        assert_eq!(
            context.eval("coerce(1, 2)").unwrap().as_string().as_deref(),
            Some("41:true")
        );
    }

    #[test]
    fn host_function_calls_a_js_callback() {
        let mut context = Context::new().unwrap();
        context
            .register_fn(
                "apply",
                2,
                Box::new(|call| {
                    let function = call.arg(0).unwrap_or_else(JsValue::undefined);
                    let value = call.arg(1).unwrap_or_else(JsValue::undefined);
                    call.call(&function, &JsValue::undefined(), &[value])
                }),
            )
            .unwrap();
        assert_eq!(
            context.eval("apply(x => x + 1, 41)").unwrap().as_number(),
            Some(42.0)
        );
        // The receiver a host function passes is the callback's `this`.
        assert_eq!(
            context
                .eval("apply(function () { return this.tag; }.bind({ tag: 'T' }), 0)")
                .unwrap()
                .as_string()
                .as_deref(),
            Some("T")
        );
    }

    #[test]
    fn host_function_constructs_a_js_constructor() {
        let mut context = Context::new().unwrap();
        context
            .register_fn(
                "make",
                1,
                Box::new(|call| {
                    let constructor = call.arg(0).unwrap_or_else(JsValue::undefined);
                    call.construct(&constructor, &[])
                }),
            )
            .unwrap();
        assert_eq!(
            context
                .eval("make(function () { this.x = 7; }).x")
                .unwrap()
                .as_number(),
            Some(7.0)
        );
    }

    #[test]
    fn js_throw_propagates_through_a_host_function() {
        let mut context = Context::new().unwrap();
        context
            .register_fn(
                "run",
                1,
                Box::new(|call| {
                    let function = call.arg(0).unwrap_or_else(JsValue::undefined);
                    call.call(&function, &JsValue::undefined(), &[])
                }),
            )
            .unwrap();
        assert_eq!(
            context
                .eval(
                    "(() => { try { run(() => { throw new RangeError('inner'); }); } \
                     catch (e) { return e.name + ':' + e.message; } })()"
                )
                .unwrap()
                .as_string()
                .as_deref(),
            Some("RangeError:inner")
        );
    }

    #[test]
    fn host_function_reentrancy_and_eval_nest() {
        let mut context = Context::new().unwrap();
        context
            .register_fn(
                "bounce",
                1,
                Box::new(|call| {
                    let value = call.arg(0).unwrap_or_else(JsValue::undefined);
                    if value.is_number() {
                        // Re-enter the engine: evaluate a JS callback and let it
                        // call `bounce` again (nested host-function entry).
                        let callback = call.eval("(x) => bounce(x)")?;
                        return call.call(
                            &callback,
                            &JsValue::undefined(),
                            &[JsValue::string("done")],
                        );
                    }
                    Ok(value)
                }),
            )
            .unwrap();
        assert_eq!(
            context.eval("bounce(1)").unwrap().as_string().as_deref(),
            Some("done")
        );
    }

    #[test]
    fn create_constructor_builds_instances() {
        let mut context = Context::new().unwrap();
        let point = context
            .create_constructor(
                "Point",
                2,
                Box::new(|call| {
                    let instance = call.this().as_object().ok_or_else(|| {
                        JsError::new(ErrorKind::TypeError, "Point: requires new".into())
                    })?;
                    instance.set("x", call.arg(0).unwrap_or_else(JsValue::undefined))?;
                    instance.set("y", call.arg(1).unwrap_or_else(JsValue::undefined))?;
                    Ok(JsValue::undefined())
                }),
            )
            .unwrap();
        context.set_global("Point", point).unwrap();
        assert_eq!(
            context.eval("typeof Point").unwrap().as_string().as_deref(),
            Some("function")
        );
        assert_eq!(
            context.eval("(new Point(3, 4)).x").unwrap().as_number(),
            Some(3.0)
        );
        assert_eq!(
            context.eval("(new Point(3, 4)).y").unwrap().as_number(),
            Some(4.0)
        );
        assert_eq!(
            context
                .eval("new Point(3, 4) instanceof Point")
                .unwrap()
                .as_boolean(),
            Some(true)
        );
        assert_eq!(
            context
                .eval("Point.prototype.constructor === Point")
                .unwrap()
                .as_boolean(),
            Some(true)
        );
        assert_eq!(
            context
                .eval("Object.getOwnPropertyDescriptor(Point, 'prototype').enumerable")
                .unwrap()
                .as_boolean(),
            Some(false)
        );
    }

    #[test]
    fn constructor_reports_construct_and_new_target() {
        let mut context = Context::new().unwrap();
        let seen: Rc<RefCell<Vec<(bool, &'static str)>>> = Rc::new(RefCell::new(Vec::new()));
        let captured = seen.clone();
        let constructor = context
            .create_constructor(
                "C",
                0,
                Box::new(move |call| {
                    captured
                        .borrow_mut()
                        .push((call.is_construct(), call.new_target().type_name()));
                    Ok(JsValue::undefined())
                }),
            )
            .unwrap();
        context.set_global("C", constructor).unwrap();
        context.eval("new C()").unwrap();
        context.eval("C()").unwrap();
        let seen = seen.borrow();
        assert_eq!(seen.len(), 2);
        assert!(seen[0].0);
        assert_eq!(seen[0].1, "function"); // new.target is the constructor
        assert!(!seen[1].0);
        assert_eq!(seen[1].1, "undefined"); // a plain call has no new.target
    }

    #[test]
    fn constructor_callback_can_return_an_object() {
        let mut context = Context::new().unwrap();
        let constructor = context
            .create_constructor(
                "R",
                0,
                Box::new(|call| {
                    if call.is_construct() {
                        call.eval("({ replaced: true })")
                    } else {
                        Ok(JsValue::number(1.0))
                    }
                }),
            )
            .unwrap();
        context.set_global("R", constructor).unwrap();
        // An object result replaces the fresh instance.
        assert_eq!(
            context.eval("(new R()).replaced").unwrap().as_boolean(),
            Some(true)
        );
        // The same closure serves the plain-call half.
        assert_eq!(context.eval("R()").unwrap().as_number(), Some(1.0));
    }

    #[test]
    fn constructor_honours_new_target() {
        let mut context = Context::new().unwrap();
        let base = context
            .create_constructor("HostBase", 0, Box::new(|_| Ok(JsValue::undefined())))
            .unwrap();
        context.set_global("HostBase", base).unwrap();
        assert_eq!(
            context
                .eval(
                    "class Sub extends HostBase {}\n\
                     Object.getPrototypeOf(new Sub()) === Sub.prototype"
                )
                .unwrap()
                .as_boolean(),
            Some(true)
        );
        assert_eq!(
            context
                .eval("new Sub() instanceof HostBase")
                .unwrap()
                .as_boolean(),
            Some(true)
        );
    }

    #[test]
    fn define_accessor_routes_to_host_callbacks() {
        let mut context = Context::new().unwrap();
        let object = context.create_object().unwrap();
        let stored = Rc::new(std::cell::Cell::new(7.0_f64));
        let get_stored = stored.clone();
        let set_stored = stored.clone();
        let receivers: Rc<RefCell<Vec<&'static str>>> = Rc::new(RefCell::new(Vec::new()));
        let get_receivers = receivers.clone();
        let set_receivers = receivers.clone();
        context
            .define_accessor(
                &object,
                "x",
                Some(Box::new(move |call| {
                    get_receivers.borrow_mut().push(call.this().type_name());
                    Ok(JsValue::number(get_stored.get()))
                })),
                Some(Box::new(move |call| {
                    set_receivers.borrow_mut().push(call.this().type_name());
                    set_stored.set(
                        call.arg(0)
                            .and_then(|value| value.as_number())
                            .unwrap_or(0.0),
                    );
                    Ok(JsValue::undefined())
                })),
            )
            .unwrap();
        context.set_global("host", object.as_value()).unwrap();
        assert_eq!(context.eval("host.x").unwrap().as_number(), Some(7.0));
        context.eval("host.x = 9").unwrap();
        assert_eq!(stored.get(), 9.0);
        assert_eq!(context.eval("host.x").unwrap().as_number(), Some(9.0));
        assert_eq!(
            context
                .eval("Object.keys(host).includes('x')")
                .unwrap()
                .as_boolean(),
            Some(true)
        );
        // Every access ran with the receiver as `this`.
        let receivers = receivers.borrow();
        assert_eq!(receivers.len(), 3);
        assert!(receivers.iter().all(|name| *name == "object"));
    }

    #[test]
    fn define_accessor_getter_only_ignores_writes() {
        let mut context = Context::new().unwrap();
        let object = context.create_object().unwrap();
        context
            .define_accessor(
                &object,
                "y",
                Some(Box::new(|_| Ok(JsValue::number(5.0)))),
                None,
            )
            .unwrap();
        context.set_global("holder", object.as_value()).unwrap();
        assert_eq!(context.eval("holder.y").unwrap().as_number(), Some(5.0));
        assert_eq!(
            context
                .eval("typeof Object.getOwnPropertyDescriptor(holder, 'y').get")
                .unwrap()
                .as_string()
                .as_deref(),
            Some("function")
        );
        // No setter: a sloppy-mode assignment is a silent no-op.
        assert_eq!(
            context.eval("holder.y = 1; holder.y").unwrap().as_number(),
            Some(5.0)
        );
        assert_eq!(
            context
                .eval("Object.getOwnPropertyDescriptor(holder, 'y').set === undefined")
                .unwrap()
                .as_boolean(),
            Some(true)
        );
    }

    #[test]
    fn function_call_can_build_values_reentrantly() {
        let mut context = Context::new().unwrap();
        context
            .register_fn(
                "build",
                0,
                Box::new(|call| {
                    let object = call.create_object()?;
                    object.set("plain", JsValue::number(1.0))?;
                    object.set(
                        "method",
                        call.create_function("method", 0, Box::new(|_| Ok(JsValue::string("ok"))))?,
                    )?;
                    call.define_accessor(
                        &object,
                        "computed",
                        Some(Box::new(|_| Ok(JsValue::number(9.0)))),
                        None,
                    )?;
                    Ok(object.as_value())
                }),
            )
            .unwrap();
        assert_eq!(
            context.eval("build().plain").unwrap().as_number(),
            Some(1.0)
        );
        assert_eq!(
            context
                .eval("build().method()")
                .unwrap()
                .as_string()
                .as_deref(),
            Some("ok")
        );
        assert_eq!(
            context.eval("build().computed").unwrap().as_number(),
            Some(9.0)
        );
    }

    #[test]
    fn function_call_can_build_an_array_reentrantly() {
        let mut context = Context::new().unwrap();
        context
            .register_fn(
                "pair",
                2,
                Box::new(|call| {
                    let a = call.arg(0).unwrap_or_else(JsValue::undefined);
                    let b = call.arg(1).unwrap_or_else(JsValue::undefined);
                    call.create_array(&[a, b])
                }),
            )
            .unwrap();
        assert_eq!(
            context
                .eval("Array.isArray(pair(1, 2))")
                .unwrap()
                .as_boolean(),
            Some(true)
        );
        assert_eq!(
            context.eval("pair(1, 2).length").unwrap().as_number(),
            Some(2.0)
        );
        assert_eq!(
            context
                .eval("pair('a', 'b')[1]")
                .unwrap()
                .as_string()
                .as_deref(),
            Some("b")
        );
    }

    #[test]
    fn a_callback_window_allocates_through_its_token() {
        let mut context = Context::new().unwrap();
        let agent = context.agent_mut() as *mut Agent as crux::function::AgentPtr;
        // No window is running: there is no token, and the null one is refused.
        assert!(CallbackWindow::token().is_null());
        assert!(CallbackWindow::admit(CallbackWindow::token()).is_none());

        let (token, object, array) = {
            let _guard = CallbackWindow::enter(agent);
            let token = CallbackWindow::token();
            assert!(!token.is_null());
            let window = CallbackWindow::admit(token).expect("the window is running");
            let object = window.create_object().unwrap();
            window
                .set_property(
                    object.as_value(),
                    JsValue::string("mark"),
                    JsValue::number(5.0),
                )
                .unwrap();
            // The window covers the reads and the delete too, which is what a
            // callback that inspects its holder needs.
            window
                .set_property(
                    object.as_value(),
                    JsValue::string("nested"),
                    JsValue::number(6.0),
                )
                .unwrap();
            assert_eq!(
                window
                    .get_property(object.as_value(), JsValue::string("nested"))
                    .unwrap()
                    .as_number(),
                Some(6.0)
            );
            assert!(
                window
                    .has_property(object.as_value(), JsValue::string("nested"))
                    .unwrap()
            );
            assert_eq!(
                window
                    .get_own_property(object.as_value(), JsValue::string("nested"))
                    .unwrap()
                    .and_then(|value| value.as_number()),
                Some(6.0)
            );
            assert_eq!(
                window
                    .own_property_kind(object.as_value(), JsValue::string("nested"))
                    .unwrap(),
                Some(OwnProperty::DataNamed)
            );
            assert!(
                window
                    .delete_property(object.as_value(), JsValue::string("nested"))
                    .unwrap()
            );
            assert!(
                !window
                    .has_property(object.as_value(), JsValue::string("nested"))
                    .unwrap()
            );
            let array = window.create_array_with_length(3).unwrap();
            (token, object, array)
        };

        // The values the window built are ordinary values of the realm.
        assert_eq!(
            context
                .get_property(object.as_value(), JsValue::string("mark"))
                .unwrap()
                .as_number(),
            Some(5.0)
        );
        assert_eq!(
            context
                .get_property(array, JsValue::string("length"))
                .unwrap()
                .as_number(),
            Some(3.0)
        );
        // The guarded window is gone, so its token names nothing.
        assert!(CallbackWindow::admit(token).is_none());
    }

    #[test]
    fn a_data_view_takes_its_geometry() {
        let mut context = Context::new().unwrap();
        let buffer = context.eval("new ArrayBuffer(16)").unwrap();
        let view = context.create_data_view(buffer, 4, 8).unwrap();
        context.set_global("view", view.clone()).unwrap();
        assert_eq!(
            context.eval("view.byteOffset").unwrap().as_number(),
            Some(4.0)
        );
        assert_eq!(
            context.eval("view.byteLength").unwrap().as_number(),
            Some(8.0)
        );
    }

    #[test]
    fn a_prototype_chain_walk_answers_the_signature_question() {
        let mut context = Context::new().unwrap();
        let object_prototype = context.eval("Object.prototype").unwrap();
        let instance = context.eval("({})").unwrap();
        assert!(
            context
                .has_prototype_in_chain(instance.clone(), object_prototype.clone())
                .unwrap()
        );
        // A prototype is not an instance of itself, and a null prototype has no
        // chain at all.
        assert!(
            !context
                .has_prototype_in_chain(object_prototype.clone(), object_prototype)
                .unwrap()
        );
        let bare = context.eval("Object.create(null)").unwrap();
        let second_prototype = context.eval("Object.prototype").unwrap();
        assert!(
            !context
                .has_prototype_in_chain(bare, second_prototype)
                .unwrap()
        );
    }

    #[test]
    fn a_callable_instance_dispatches_to_its_host_body() {
        let mut context = Context::new().unwrap();
        let callable = context
            .create_callable_instance(Box::new(|call| {
                let a = call
                    .arg(0)
                    .and_then(|value| value.as_number())
                    .unwrap_or(0.0);
                let b = call
                    .arg(1)
                    .and_then(|value| value.as_number())
                    .unwrap_or(0.0);
                Ok(JsValue::number(a + b))
            }))
            .unwrap();
        // The callee's object part takes properties like any other object.
        context
            .set_property(
                callable.clone(),
                JsValue::string("mark"),
                JsValue::number(9.0),
            )
            .unwrap();
        context.set_global("callable", callable).unwrap();
        assert_eq!(
            context.eval("callable(2, 3)").unwrap().as_number(),
            Some(5.0)
        );
        assert_eq!(
            context.eval("callable.mark").unwrap().as_number(),
            Some(9.0)
        );
        assert_eq!(
            context
                .eval("typeof callable")
                .unwrap()
                .as_string()
                .as_deref(),
            Some("function")
        );
    }

    #[test]
    fn a_promise_capability_settles_once() {
        let mut context = Context::new().unwrap();
        let handles = context.promise_capability().unwrap();
        let promise = handles.promise.clone();
        assert_eq!(
            context.promise_state(promise.clone()).unwrap(),
            PromiseState::Pending
        );
        assert_eq!(
            context.promise_result(promise.clone()).unwrap().as_number(),
            None
        );

        assert!(
            context
                .promise_settle(handles.resolve, JsValue::number(7.0))
                .unwrap()
        );
        assert_eq!(
            context.promise_state(promise.clone()).unwrap(),
            PromiseState::Fulfilled
        );
        assert_eq!(
            context.promise_result(promise.clone()).unwrap().as_number(),
            Some(7.0)
        );

        // The pair shares one [[AlreadyResolved]] flag, so the rejecting side
        // can no longer settle what the resolving side already did.
        assert!(
            !context
                .promise_settle(handles.reject, JsValue::string("no"))
                .unwrap()
        );
        assert_eq!(
            context.promise_state(promise).unwrap(),
            PromiseState::Fulfilled
        );
    }

    #[test]
    fn a_host_then_derives_a_promise() {
        let mut context = Context::new().unwrap();
        let handler = context.eval("(value) => value * 2").unwrap();
        let handles = context.promise_capability().unwrap();
        let derived = context
            .promise_then(handles.promise, handler, JsValue::undefined())
            .unwrap();
        context
            .promise_settle(handles.resolve, JsValue::number(21.0))
            .unwrap();
        assert!(context.drain_jobs().unwrap());
        assert_eq!(
            context.promise_state(derived.clone()).unwrap(),
            PromiseState::Fulfilled
        );
        assert_eq!(
            context.promise_result(derived).unwrap().as_number(),
            Some(42.0)
        );
    }

    #[test]
    fn a_host_map_and_set_round_trip_through_their_slots() {
        let mut context = Context::new().unwrap();
        let map = context.new_map().unwrap();
        assert_eq!(context.map_size(map.clone()).unwrap(), 0);
        context
            .map_set(map.clone(), JsValue::string("a"), JsValue::number(1.0))
            .unwrap();
        context
            .map_set(map.clone(), JsValue::string("b"), JsValue::number(2.0))
            .unwrap();
        assert_eq!(context.map_size(map.clone()).unwrap(), 2);
        assert_eq!(
            context
                .map_get(map.clone(), JsValue::string("b"))
                .unwrap()
                .as_number(),
            Some(2.0)
        );
        assert!(context.map_has(map.clone(), JsValue::string("a")).unwrap());
        assert!(
            context
                .map_delete(map.clone(), JsValue::string("a"))
                .unwrap()
        );
        assert_eq!(context.map_size(map.clone()).unwrap(), 1);

        // AsArray is the flat key-value form, and the engine's own internal
        // slots are what it reads.
        let pairs = context.map_as_array(map.clone()).unwrap();
        assert_eq!(
            context
                .get_property(pairs.clone(), JsValue::number(0.0))
                .unwrap()
                .as_string()
                .as_deref(),
            Some("b")
        );
        context.map_clear(map.clone()).unwrap();
        assert_eq!(context.map_size(map.clone()).unwrap(), 0);

        let set = context.new_set().unwrap();
        context.set_add(set.clone(), JsValue::number(3.0)).unwrap();
        context.set_add(set.clone(), JsValue::string("x")).unwrap();
        assert_eq!(context.set_size(set.clone()).unwrap(), 2);
        assert!(context.set_has(set.clone(), JsValue::number(3.0)).unwrap());
        let elements = context.set_as_array(set.clone()).unwrap();
        assert_eq!(
            context
                .get_property(elements, JsValue::number(1.0))
                .unwrap()
                .as_string()
                .as_deref(),
            Some("x")
        );
        assert!(
            context
                .set_delete(set.clone(), JsValue::number(3.0))
                .unwrap()
        );
        assert_eq!(context.set_size(set).unwrap(), 1);

        // A value that is not a collection is refused.
        let plain = context.eval("({})").unwrap();
        assert!(context.map_size(plain.clone()).is_err());
        assert!(context.set_size(plain).is_err());
    }

    #[test]
    fn a_callback_window_converts_through_its_token() {
        let mut context = Context::new().unwrap();
        // An object whose valueOf runs host code needs the window's agent, which
        // is exactly what a host conversion inside a getter goes through.
        let object = context
            .eval("({ valueOf: function () { return 7.5; } })")
            .unwrap();
        let agent = context.agent_mut() as *mut Agent as crux::function::AgentPtr;
        {
            let _guard = CallbackWindow::enter(agent);
            let window = CallbackWindow::admit(CallbackWindow::token()).expect("the window");
            assert_eq!(window.to_number(JsValue::string("0x10")).unwrap(), 16.0);
            assert_eq!(window.to_number(JsValue::boolean(true)).unwrap(), 1.0);
            assert!(window.to_number(JsValue::undefined()).unwrap().is_nan());
            assert_eq!(window.to_number(object).unwrap(), 7.5);
        }
    }

    #[test]
    fn uncaught_throw_carries_its_value_and_never_leaks_debug() {
        let mut context = Context::new().unwrap();
        // A script-level throw and a timer job's throw both surface with the
        // thrown value attached and a message free of the internal Debug form.
        for source in [
            "throw new Error('boom')",
            "setTimeout(function () { throw new Error('boom'); }, 0)",
        ] {
            let error = context.eval(source).unwrap_err();
            assert!(
                !error.message.contains("Gc("),
                "{source}: message leaked the internal value: {}",
                error.message
            );
            let value = JsValue::from(error.value.expect("the thrown value is attached"));
            let rendered = context.describe_thrown(&value);
            assert!(
                rendered.starts_with("Error: boom"),
                "{source}: rendered {rendered:?}"
            );
        }
    }

    #[test]
    fn describe_thrown_renders_objects_and_primitives() {
        let mut context = Context::new().unwrap();
        let object = context.eval("({ a: 1 })").unwrap();
        assert_eq!(context.describe_thrown(&object), "{ a: 1 }");
        let text = context.eval("'boom'").unwrap();
        assert_eq!(context.describe_thrown(&text), "boom");
        let number = context.eval("42").unwrap();
        assert_eq!(context.describe_thrown(&number), "42");
    }

    #[test]
    fn console_routes_to_callbacks() {
        let mut context = Context::new().unwrap();
        let seen = Rc::new(RefCell::new(Vec::new()));
        let captured = seen.clone();
        context.set_host_callbacks(HostCallbacks {
            console_log: Some(Box::new(move |line| {
                captured.borrow_mut().push(line.to_string())
            })),
            ..HostCallbacks::default()
        });
        context.eval("console.log('hello', 42)").unwrap();
        assert_eq!(seen.borrow().as_slice(), &["hello 42".to_string()]);
    }

    #[test]
    fn console_inspects_objects_like_node() {
        let mut context = Context::new().unwrap();
        let seen = Rc::new(RefCell::new(Vec::new()));
        let captured = seen.clone();
        context.set_host_callbacks(HostCallbacks {
            console_log: Some(Box::new(move |line| {
                captured.borrow_mut().push(line.to_string())
            })),
            ..HostCallbacks::default()
        });
        let mut log = |source: &str| {
            context.eval(source).unwrap();
            seen.borrow_mut().pop().unwrap()
        };
        // A null-prototype `groups` object used to throw on ToString; it now
        // inspects like Node's console instead of crashing the log call.
        assert_eq!(
            log(
                "console.log('named groups:', /^(?<area>\\d{3})-(?<exch>\\d{3})-(?<num>\\d{4})$/.exec('800-555-0199').groups)"
            ),
            "named groups: [Object: null prototype] { area: '800', exch: '555', num: '0199' }"
        );
        assert_eq!(
            log("console.log({ a: 1, b: 'x', c: [1, [2]], d: { e: true } })"),
            "{ a: 1, b: 'x', c: [ 1, [ 2 ] ], d: { e: true } }"
        );
        assert_eq!(log("console.log([1, , 3])"), "[ 1, <1 empty item>, 3 ]");
        assert_eq!(log("console.log(new Array(3))"), "[ <3 empty items> ]");
        assert_eq!(
            log("console.log({ a: { b: { c: { d: 1 } } } })"),
            "{ a: { b: { c: [Object] } } }"
        );
        assert_eq!(
            log("console.log(1n, Symbol('s'), -0, 'x')"),
            "1n Symbol(s) -0 x"
        );
        assert_eq!(log("console.log(function hi() {})"), "[Function: hi]");
        assert_eq!(log("console.log(() => 1)"), "[Function (anonymous)]");
        let cyclic = log("const o = {}; o.self = o; console.log(o)");
        assert_eq!(cyclic, "{ self: [Circular] }");
        assert_eq!(log("console.log({ q: 'it\\'s' })"), "{ q: \"it's\" }");
    }

    #[test]
    fn random_can_be_overridden() {
        let mut context = Context::new().unwrap();
        context.set_host_callbacks(HostCallbacks {
            random: Some(Box::new(|| 0.5)),
            ..HostCallbacks::default()
        });
        let value = context.eval("Math.random()").unwrap();
        assert_eq!(value.as_number(), Some(0.5));
    }

    #[test]
    fn set_timeout_runs_after_jobs_drain() {
        let mut context = Context::new().unwrap();
        context
            .eval("globalThis.result = 0; setTimeout(() => { globalThis.result = 7; }, 0);")
            .unwrap();
        context.run_jobs().unwrap();
        let result = context.eval("globalThis.result").unwrap();
        assert_eq!(result.as_number(), Some(7.0));
    }

    #[test]
    fn drain_jobs_reports_what_it_ran() {
        let mut context = Context::new().unwrap();
        // `eval_script` leaves the queues alone, which is what an explicit-policy
        // host's entry point is.
        context
            .eval_script(
                "globalThis.settled = 0;\
                 Promise.resolve(1).then(function () { globalThis.settled = 1; });",
            )
            .unwrap();
        assert!(context.has_pending_jobs());
        assert!(context.drain_jobs().unwrap(), "the reaction was queued");
        assert!(!context.has_pending_jobs());
        assert!(!context.drain_jobs().unwrap(), "nothing was left to run");
        assert_eq!(
            context.eval("globalThis.settled").unwrap().as_number(),
            Some(1.0)
        );
    }

    #[test]
    fn clear_timeout_cancels_the_job() {
        let mut context = Context::new().unwrap();
        context
            .eval("globalThis.result = 0; const id = setTimeout(() => { globalThis.result = 7; }, 0); clearTimeout(id);")
            .unwrap();
        context.run_jobs().unwrap();
        let result = context.eval("globalThis.result").unwrap();
        assert_eq!(result.as_number(), Some(0.0));
    }

    // ---- Part B, B5.3: map-based store + transitions (VM level) ----

    #[test]
    fn member_reads_stay_consistent_across_shape_mutations() {
        let mut context = Context::new().unwrap();
        // The construct-then-read pattern warms the map cache; every mutation
        // below must leave reads serving the property vector's value.
        context
            .eval("function C(x) { this.x = x; } globalThis.o = new C(1);")
            .unwrap();
        assert_eq!(
            context.eval("globalThis.o.x").unwrap().as_number(),
            Some(1.0)
        );
        // An in-place value update through [[Set]] must mirror into the
        // inline field (the map read serves from there).
        context.eval("globalThis.o.x = 2;").unwrap();
        assert_eq!(
            context.eval("globalThis.o.x").unwrap().as_number(),
            Some(2.0)
        );
        // A defineProperty value update on a mapped key must mirror too.
        context
            .eval("Object.defineProperty(globalThis.o, 'x', { value: 3 });")
            .unwrap();
        assert_eq!(
            context.eval("globalThis.o.x").unwrap().as_number(),
            Some(3.0)
        );
        // Deleting the mapped key drops the object to dictionary mode: the
        // stale inline field must not win over the (now empty) property
        // vector.
        context.eval("delete globalThis.o.x;").unwrap();
        assert_eq!(
            context.eval("globalThis.o.x").unwrap().type_name(),
            "undefined"
        );
    }

    #[test]
    fn shared_shape_reads_per_object_fields() {
        let mut context = Context::new().unwrap();
        context
            .eval("function C(v) { this.x = v; } globalThis.a = new C(1); globalThis.b = new C(2);")
            .unwrap();
        // Both instances share the transitioned map; each reads its own
        // inline field through the same (map_id, name) cache entry.
        assert_eq!(
            context.eval("globalThis.a.x").unwrap().as_number(),
            Some(1.0)
        );
        assert_eq!(
            context.eval("globalThis.b.x").unwrap().as_number(),
            Some(2.0)
        );
        // A mutation on one instance must not leak into the other.
        context.eval("globalThis.a.x = 10;").unwrap();
        assert_eq!(
            context.eval("globalThis.a.x").unwrap().as_number(),
            Some(10.0)
        );
        assert_eq!(
            context.eval("globalThis.b.x").unwrap().as_number(),
            Some(2.0)
        );
    }

    // ---- Part B, B5.4: constructor boilerplate ----

    #[test]
    fn constructor_boilerplate_pre_sizes_the_final_shape() {
        let mut context = Context::new().unwrap();
        context
            .eval("function C(x) { this.x = x; this.y = x * 2; } globalThis.a = new C(1); globalThis.b = new C(2);")
            .unwrap();
        // The second construct starts on the cached final shape; both read
        // through their own pre-sized fields.
        assert_eq!(
            context.eval("globalThis.a.x").unwrap().as_number(),
            Some(1.0)
        );
        assert_eq!(
            context.eval("globalThis.a.y").unwrap().as_number(),
            Some(2.0)
        );
        assert_eq!(
            context.eval("globalThis.b.x").unwrap().as_number(),
            Some(2.0)
        );
        assert_eq!(
            context.eval("globalThis.b.y").unwrap().as_number(),
            Some(4.0)
        );
    }

    #[test]
    fn boilerplate_skipped_field_falls_through_to_the_prototype() {
        let mut context = Context::new().unwrap();
        context
            .eval("function C(x) { this.x = x; if (x > 1) { this.y = 2; } } C.prototype.y = 99; globalThis.o = new C(0);")
            .unwrap();
        // The pre-sized `y` field was never written by this construct: the
        // read must fall through to the prototype, not serve the unset field
        // as an own undefined.
        assert_eq!(
            context.eval("globalThis.o.x").unwrap().as_number(),
            Some(0.0)
        );
        assert_eq!(
            context.eval("globalThis.o.y").unwrap().as_number(),
            Some(99.0)
        );
        // A construct that does write y gets its own value.
        context.eval("globalThis.p = new C(5);").unwrap();
        assert_eq!(
            context.eval("globalThis.p.y").unwrap().as_number(),
            Some(2.0)
        );
    }

    #[test]
    fn boilerplate_rebuilds_after_prototype_redefine() {
        let mut context = Context::new().unwrap();
        context
            .eval("function C(x) { this.x = x; } globalThis.o1 = new C(1); C.prototype = { tag: 'new' }; globalThis.o2 = new C(2);")
            .unwrap();
        // The prototype redefine bumped the function's generation: the cache
        // rebuilt with the new prototype.
        assert_eq!(
            context.eval("globalThis.o1.x").unwrap().as_number(),
            Some(1.0)
        );
        assert_eq!(
            context.eval("globalThis.o2.x").unwrap().as_number(),
            Some(2.0)
        );
        assert_eq!(
            context
                .eval("globalThis.o2.tag")
                .unwrap()
                .as_string()
                .as_deref(),
            Some("new")
        );
        assert_eq!(
            context.eval("globalThis.o1.tag").unwrap().type_name(),
            "undefined"
        );
    }

    #[test]
    #[cfg(feature = "fs")]
    fn fs_reads_files_and_directories() {
        let mut context = Context::new().unwrap();
        context.install_fs().unwrap();
        let dir = std::env::temp_dir().join(format!("slag_fs_test_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("hello.txt");
        std::fs::write(&file, "hello slag").unwrap();
        let js_path = |path: &std::path::Path| path.to_str().unwrap().replace('\\', "\\\\");
        let content = context
            .eval(&format!("fs.readFileSync('{}', 'utf8')", js_path(&file)))
            .unwrap();
        assert_eq!(content.as_string().as_deref(), Some("hello slag"));
        let is_file = context
            .eval(&format!("fs.statSync('{}').isFile()", js_path(&file)))
            .unwrap();
        assert_eq!(is_file.as_boolean(), Some(true));
        let listing = context
            .eval(&format!("fs.readdirSync('{}').join(',')", js_path(&dir)))
            .unwrap();
        assert_eq!(listing.as_string().as_deref(), Some("hello.txt"));

        // No encoding yields the raw bytes as a Uint8Array (Node's Buffer
        // analogue), preserving sequences that are not valid UTF-8.
        let binary = dir.join("bytes.bin");
        std::fs::write(&binary, [0u8, 255, 128, 65]).unwrap();
        let summary = context
            .eval(&format!(
                "(function () {{ const b = fs.readFileSync('{}'); \
                 return [b instanceof Uint8Array, b.length, b[1], b[3]].join(','); }})()",
                js_path(&binary)
            ))
            .unwrap();
        assert_eq!(summary.as_string().as_deref(), Some("true,4,255,65"));

        // An unsupported encoding is rejected rather than silently decoded.
        assert!(
            context
                .eval(&format!("fs.readFileSync('{}', 'latin1')", js_path(&file)))
                .is_err()
        );

        let out = dir.join("out.txt");
        context
            .eval(&format!(
                "fs.writeFileSync('{}', 'written back')",
                js_path(&out)
            ))
            .unwrap();
        assert_eq!(std::fs::read_to_string(&out).unwrap(), "written back");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    #[cfg(feature = "fs")]
    fn fs_root_confines_paths() {
        let dir = std::env::temp_dir().join(format!("slag_fs_root_{}", std::process::id()));
        let outside_name = format!("slag_fs_outside_{}.txt", std::process::id());
        let outside = std::env::temp_dir().join(&outside_name);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("inside.txt"), "in").unwrap();
        std::fs::write(&outside, "out").unwrap();

        let mut context = Context::new().unwrap();
        context.install_fs_in(Some(&dir)).unwrap();
        let inside = context
            .eval("fs.readFileSync('inside.txt', 'utf8')")
            .unwrap();
        assert_eq!(inside.as_string().as_deref(), Some("in"));
        context
            .eval("fs.writeFileSync('new.txt', 'created')")
            .unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.join("new.txt")).unwrap(),
            "created"
        );

        let escape = format!("../{outside_name}");
        assert!(
            context
                .eval(&format!("fs.readFileSync('{escape}', 'utf8')"))
                .is_err()
        );
        let absolute = outside.to_str().unwrap().replace('\\', "\\\\");
        assert!(
            context
                .eval(&format!("fs.readFileSync('{absolute}', 'utf8')"))
                .is_err()
        );
        assert!(
            context
                .eval(&format!("fs.writeFileSync('{absolute}', 'x')"))
                .is_err()
        );

        std::fs::remove_dir_all(&dir).ok();
        std::fs::remove_file(&outside).ok();
    }

    #[test]
    fn call_and_construct_from_the_host() {
        let mut context = Context::new().unwrap();
        let add = context.eval("(a, b) => a + b").unwrap();
        let sum = context
            .call(
                &add,
                &JsValue::undefined(),
                &[JsValue::number(2.0), JsValue::number(3.0)],
            )
            .unwrap();
        assert_eq!(sum.as_number(), Some(5.0));
        let array_ctor = context.eval("Array").unwrap();
        let array = context
            .construct(&array_ctor, &[JsValue::number(3.0)])
            .unwrap();
        assert!(array.is_object());
    }

    #[test]
    fn process_argv_is_installed() {
        let mut context = Context::new().unwrap();
        context
            .install_process_argv(&["slag".into(), "file.js".into(), "arg".into()])
            .unwrap();
        let argv = context.eval("process.argv.join(',')").unwrap();
        assert_eq!(argv.as_string().as_deref(), Some("slag,file.js,arg"));
    }

    #[test]
    fn set_global_exposes_values_to_scripts() {
        let mut context = Context::new().unwrap();
        context
            .set_global("hostValue", JsValue::number(41.0))
            .unwrap();
        assert_eq!(
            eval_in(&mut context, "hostValue + 1").as_number(),
            Some(42.0)
        );
    }

    fn eval_in(context: &mut Context, source: &str) -> JsValue {
        context.eval(source).unwrap()
    }

    /// A call's completion value must survive the job drain the call itself
    /// runs: it lives in a Rust local until the host reads it, and a local is
    /// not a root. The microtask forces a collection inside the drain, so an
    /// unrooted result would be freed before the host could copy it.
    #[test]
    fn a_call_result_survives_a_collection_in_the_job_drain() {
        let mut context = Context::new().unwrap();
        context.install_test262_host().unwrap();
        context
            .eval(
                "globalThis.f = function () {\
                   Promise.resolve().then(() => $262.gc());\
                   return 'the answer '.repeat(64);\
                 };",
            )
            .unwrap();
        let function = context.global().unwrap().get("f").unwrap();
        let value = context.call(&function, &JsValue::undefined(), &[]).unwrap();
        assert_eq!(context.to_string(&value).unwrap(), "the answer ".repeat(64));
    }

    #[test]
    fn buffer_bytes_round_trip() {
        let mut context = Context::new().unwrap();

        // Host creates an ArrayBuffer from bytes; as_bytes reads it back.
        let ab = context.array_buffer_from_bytes(b"hello").unwrap();
        assert_eq!(context.as_bytes(&ab).as_deref(), Some(&b"hello"[..]));

        // Host writes into it; JS sees the change through a Uint8Array view.
        context.set_bytes(&ab, b"world").unwrap();
        context.set_global("buf", ab).unwrap();
        assert_eq!(
            eval_in(&mut context, "new Uint8Array(buf).join(',')").as_string(),
            Some("119,111,114,108,100".into()) // "world"
        );

        // JS-side view: as_bytes reads the view's bytes, set_bytes writes them
        // back into the shared storage.
        let view = eval_in(&mut context, "new Uint8Array(buf)");
        assert_eq!(context.as_bytes(&view).as_deref(), Some(&b"world"[..]));
        context.set_bytes(&view, b"abcde").unwrap();
        assert_eq!(
            eval_in(&mut context, "new Uint8Array(buf).join(',')").as_string(),
            Some("97,98,99,100,101".into()) // "abcde"
        );

        // Non-buffer values return None / error.
        let num = JsValue::number(1.0);
        assert_eq!(context.as_bytes(&num), None);
        assert!(context.set_bytes(&num, b"x").is_err());
    }

    #[test]
    fn coercions_and_type_checks() {
        let mut context = Context::new().unwrap();

        // ToBoolean (pure, no agent window needed).
        assert!(JsValue::number(1.0).to_boolean());
        assert!(!JsValue::number(0.0).to_boolean());
        assert!(!JsValue::undefined().to_boolean());
        assert!(JsValue::string("x").to_boolean());

        // ToNumber / ToString on primitives and objects (agent-aware).
        let s = JsValue::string("42");
        assert_eq!(context.to_number(&s).unwrap(), 42.0);
        let obj = eval_in(&mut context, "({ valueOf: () => 7 })");
        assert_eq!(context.to_number(&obj).unwrap(), 7.0);
        let obj2 = eval_in(&mut context, "({ toString: () => 'hi' })");
        assert_eq!(context.to_string(&obj2).unwrap(), "hi");

        // ToObject boxes primitives.
        let boxed = context.to_object(&JsValue::string("s")).unwrap();
        assert_eq!(boxed.get("length").unwrap().as_number(), Some(1.0));

        // Type checks.
        assert!(eval_in(&mut context, "10n").is_big_int());
        assert!(!eval_in(&mut context, "10").is_big_int());
        let date = eval_in(&mut context, "new Date(0)");
        assert!(context.is_date(&date));
        let plain = eval_in(&mut context, "({})");
        assert!(!context.is_date(&plain));

        // instanceof.
        let arr = eval_in(&mut context, "[]");
        let array_ctor = eval_in(&mut context, "Array");
        assert!(context.is_instance_of(&arr, &array_ctor).unwrap());
        assert!(
            !context
                .is_instance_of(&JsValue::number(1.0), &array_ctor)
                .unwrap()
        );
    }

    #[test]
    fn json_iterable_symbol_bigint_date_helpers() {
        let mut context = Context::new().unwrap();

        // SameValue (Object.is semantics).
        let nan = JsValue::number(f64::NAN);
        assert!(nan.is_same_value(&nan));
        assert!(!JsValue::number(0.0).is_same_value(&JsValue::number(-0.0)));
        assert!(JsValue::number(1.0).is_same_value(&JsValue::number(1.0)));

        // JSON.stringify (None for undefined/function/symbol).
        let obj = eval_in(&mut context, "({ a: 1, b: [true, null] })");
        assert_eq!(
            context.json_stringify(&obj).unwrap().as_deref(),
            Some("{\"a\":1,\"b\":[true,null]}")
        );
        assert_eq!(context.json_stringify(&JsValue::undefined()).unwrap(), None);

        // IsIterable.
        let iter_arr = eval_in(&mut context, "[1,2,3]");
        assert!(context.is_iterable(&iter_arr).unwrap());
        let iter_set = eval_in(&mut context, "new Set()");
        assert!(context.is_iterable(&iter_set).unwrap());
        let iter_obj = eval_in(&mut context, "({})");
        assert!(!context.is_iterable(&iter_obj).unwrap());
        assert!(!context.is_iterable(&JsValue::number(1.0)).unwrap());

        // Symbol.for — same registry entry on repeat.
        let s1 = context.symbol_for("bun.poc").unwrap();
        let s2 = context.symbol_for("bun.poc").unwrap();
        assert!(s1.is_same_value(&s2));
        context.set_global("s", s1).unwrap();
        assert!(eval_in(&mut context, "Symbol.for('bun.poc') === s").to_boolean());

        // Array.push.
        let arr = eval_in(&mut context, "[]");
        assert_eq!(context.array_push(&arr, JsValue::number(1.0)).unwrap(), 1);
        assert_eq!(context.array_push(&arr, JsValue::number(2.0)).unwrap(), 2);
        context.set_global("arr", arr).unwrap();
        assert_eq!(
            eval_in(&mut context, "arr.join(',')").as_string(),
            Some("1,2".into())
        );

        // BigInt helpers.
        let a = context.bigint_from_latin1("9007199254740993").unwrap();
        let b = context.bigint_from_latin1("1").unwrap();
        let sum = context.bigint_sum(&a, &b).unwrap();
        context.set_global("sum", sum).unwrap();
        assert_eq!(
            eval_in(&mut context, "String(sum)").as_string(),
            Some("9007199254740994".into())
        );
        assert_eq!(context.bigint_compare(&a, &b).unwrap(), 1);
        assert_eq!(context.bigint_compare(&a, &a).unwrap(), 0);

        // Date helpers.
        let date = context.date_from_number(1_700_000_000_000.0).unwrap();
        assert_eq!(context.unix_timestamp(&date), Some(1_700_000_000_000.0));
        assert_eq!(
            context.to_iso_string(&date).unwrap(),
            "2023-11-14T22:13:20.000Z"
        );
        let js_date = eval_in(&mut context, "new Date(0)");
        assert_eq!(context.unix_timestamp(&js_date), Some(0.0));
        assert_eq!(
            context.to_iso_string(&js_date).unwrap(),
            "1970-01-01T00:00:00.000Z"
        );
    }

    #[test]
    fn property_keys_enumeration() {
        let mut context = Context::new().unwrap();

        // Insertion order for string keys.
        let obj = eval_in(&mut context, "({ b: 1, a: 2, c: 3 })")
            .as_object()
            .unwrap();
        assert_eq!(obj.property_keys().unwrap(), vec!["b", "a", "c"]);

        // Array indices ascending, then extra strings.
        let arr = eval_in(&mut context, "['x', 'y']").as_object().unwrap();
        arr.set("extra", JsValue::number(1.0)).unwrap();
        assert_eq!(arr.property_keys().unwrap(), vec!["0", "1", "extra"]);

        // Non-enumerable properties excluded (Object.keys semantics).
        let with_hidden = eval_in(
            &mut context,
            "Object.defineProperty({ a: 1 }, 'hidden', { value: 2, enumerable: false })",
        )
        .as_object()
        .unwrap();
        assert_eq!(with_hidden.property_keys().unwrap(), vec!["a"]);

        // Symbol keys excluded.
        let with_sym = eval_in(&mut context, "({ a: 1, [Symbol.for('x')]: 2 })")
            .as_object()
            .unwrap();
        assert_eq!(with_sym.property_keys().unwrap(), vec!["a"]);
    }

    #[test]
    fn symbol_property_keys_survive_per_allocation_collection() {
        // With the stress collector, a collection runs after every
        // allocation: a symbol-keyed property whose key handle is not traced
        // (map transition, descriptor, property vector, for-in seen set)
        // would be swept out from under the live object. Each snippet below
        // exercises one such storage site.
        let mut context = Context::new().unwrap();
        context.set_gc_stress(true);
        // Map transition keyed by a user symbol, then reads through it.
        assert_eq!(
            context
                .eval("var s = Symbol('k'); var o = {}; for (var i = 0; i < 1000; i++) { o[s] = i; } o[s]")
                .unwrap()
                .as_number(),
            Some(999.0)
        );
        // Well-known symbol keys installed at realm bootstrap and looked up.
        assert_eq!(
            context
                .eval("var a = [1, 2]; var it = a[Symbol.iterator](); it.next().value")
                .unwrap()
                .as_number(),
            Some(1.0)
        );
        // for-in over an object with symbol keys (the seen-set holds key
        // handles transiently).
        assert_eq!(
            context
                .eval("var s = Symbol('x'); var o = { a: 1 }; o[s] = 2; var n = 0; for (var k in o) { n++; } n")
                .unwrap()
                .as_number(),
            Some(1.0)
        );
        // A symbol wrapper and its unwrapping.
        assert_eq!(
            context
                .eval("var s = Symbol('w'); var o = Object(s); o.valueOf() === s")
                .unwrap()
                .as_boolean(),
            Some(true)
        );
        // A leaf-inlined construct with a heap-valued argument (the construct
        // leaf branch reads its args from a stack buffer under
        // per-allocation collection).
        assert_eq!(
            context
                .eval("function C(x) { this.x = x; } var n = 0; for (var i = 0; i < 1000; i++) { var o = new C({ v: i }); n += o.x.v; } n")
                .unwrap()
                .as_number(),
            Some(499500.0)
        );
    }

    #[test]
    fn a_member_rmw_string_rhs_survives_per_allocation_collection() {
        // The fused register-lane member read-modify-write
        // (`o.x = o.x + <const>`) carries its RHS as a register operand. A
        // heap-valued one (a string literal) has no step left to root it once
        // the run replaces the statement's steps, so the body must trace the
        // op's constant — otherwise the per-allocation collector sweeps the
        // box out from under the concat.
        let mut context = Context::new().unwrap();
        context.set_gc_stress(true);
        assert_eq!(
            context
                .eval("function f(o, n) { for (var i = 0; i < n; i++) { o.x = o.x + '!'; } return o.x; } f({ x: 'a' }, 200).length")
                .unwrap()
                .as_number(),
            Some(201.0)
        );
        // The same shape with a setter that observes its receiver: the fused
        // op reads and writes the one object it captured before the read.
        assert_eq!(
            context
                .eval(
                    "function g(o, n) { for (var i = 0; i < n; i++) { o.x = o.x + 2; } } \
                     var hits = 0; var o = { get x() { return 1; }, set x(v) { hits = hits + v; } }; \
                     g(o, 3); hits"
                )
                .unwrap()
                .as_number(),
            Some(9.0)
        );
    }

    #[test]
    fn a_realm_round_trips_through_the_embed_snapshot() {
        // `write_snapshot` carries no host-callback table, so the console and
        // the timers `Context::new` installs have to be out of the realm first;
        // the reading `Context::new` puts its own back.
        let mut writer = Context::new().unwrap();
        writer
            .eval(
                "delete globalThis.console; \
                 delete globalThis.setTimeout; delete globalThis.setInterval; \
                 delete globalThis.clearTimeout; delete globalThis.clearInterval;",
            )
            .unwrap();
        writer
            .eval("const answer = 41 + 1; function plusOne(n) { return n + 1; }")
            .unwrap();
        let blob = writer.write_snapshot().unwrap();

        let mut reader = Context::new().unwrap();
        reader.read_snapshot(&blob).unwrap();
        assert_eq!(reader.eval("answer").unwrap().as_number(), Some(42.0));
        assert_eq!(reader.eval("plusOne(41)").unwrap().as_number(), Some(42.0));
    }

    #[test]
    fn an_evaluated_module_graph_round_trips_through_the_embed_snapshot() {
        // The writer evaluates a two-module graph and puts a function from the
        // entry module's namespace on the global, the shape a host that
        // restores a compiled app uses. The namespace itself is not carryable,
        // so it is removed before the write.
        let mut writer = Context::new().unwrap();
        writer
            .eval(
                "delete globalThis.console; \
                 delete globalThis.setTimeout; delete globalThis.setInterval; \
                 delete globalThis.clearTimeout; delete globalThis.clearInterval;",
            )
            .unwrap();
        let dep = writer
            .compile_module(
                "dep.js",
                Some("dep.js"),
                "export const answer = 41;\nexport function bump(value) { return value + 1; }",
            )
            .unwrap();
        writer.register_module("dep.js", &dep).unwrap();
        writer.add_module_source("data.json", br#"{"n": 1}"#, ModuleSourceKind::Json);
        let main = writer
            .compile_module(
                "main.js",
                Some("main.js"),
                "import { answer, bump } from 'dep.js';\nimport data from 'data.json';\nexport function run() { return bump(answer) + data.n; }\nexport const value = 7;",
            )
            .unwrap();
        writer.instantiate_module(&main).unwrap();
        writer.evaluate_module(&main).unwrap();
        let namespace = writer
            .module_namespace(&main, ModuleNamespacePhase::Evaluation)
            .unwrap();
        writer.set_global("namespace", namespace).unwrap();
        writer
            .eval("globalThis.main = namespace.run; delete globalThis.namespace;")
            .unwrap();

        let blob = writer.write_snapshot_with_modules(&[dep, main]).unwrap();

        let mut reader = Context::new().unwrap();
        let restored = reader.read_snapshot_with_modules(&blob).unwrap();
        assert_eq!(restored.len(), 2, "both module records came back");
        assert_eq!(restored[0].name().as_deref(), Some("dep.js"));
        assert_eq!(restored[1].name().as_deref(), Some("main.js"));
        assert_eq!(restored[0].status(), crate::api::ModuleStatus::Evaluated);
        assert_eq!(restored[1].status(), crate::api::ModuleStatus::Evaluated);
        reader.register_module("dep.js", &restored[0]).unwrap();
        reader.register_module("main.js", &restored[1]).unwrap();

        let namespace = reader
            .module_namespace(&restored[1], ModuleNamespacePhase::Evaluation)
            .unwrap();
        reader.set_global("namespace", namespace).unwrap();
        assert_eq!(
            reader.eval("namespace.value").unwrap().as_number(),
            Some(7.0),
            "the restored module answers its namespace from the carried environment"
        );
        assert_eq!(
            reader.eval("main()").unwrap().as_number(),
            Some(43.0),
            "the entry function resolves its module, including a non-JS dependency, through the restored graph"
        );
        assert_eq!(
            reader
                .eval("typeof console")
                .unwrap()
                .as_string()
                .as_deref(),
            Some("object"),
            "the reading realm keeps its own host globals"
        );

        // A module linked after the restore finds the restored record through
        // register_module and reads its exports from the carried environment.
        let probe = reader
            .compile_module(
                "probe.js",
                Some("probe.js"),
                "import { value } from 'main.js';\nexport const seen = value;",
            )
            .unwrap();
        reader.instantiate_module(&probe).unwrap();
        reader.evaluate_module(&probe).unwrap();
        let namespace = reader
            .module_namespace(&probe, ModuleNamespacePhase::Evaluation)
            .unwrap();
        reader.set_global("probe", namespace).unwrap();
        assert_eq!(reader.eval("probe.seen").unwrap().as_number(), Some(7.0));

        let mut other = Context::new().unwrap();
        let error = other.read_snapshot(&blob).unwrap_err();
        assert!(error.contains("read_snapshot_with_modules"), "{error}");
    }

    #[test]
    fn loaded_modules_are_ordered_and_carry_non_js_kinds_through_snapshots() {
        let mut writer = Context::new().unwrap();
        writer
            .eval(
                "delete globalThis.console; \
                 delete globalThis.setTimeout; delete globalThis.setInterval; \
                 delete globalThis.clearTimeout; delete globalThis.clearInterval;",
            )
            .unwrap();
        writer.add_module_source("data.json", br#"{"n": 7}"#, ModuleSourceKind::Json);
        writer.add_module_source("note.txt", b"not javascript", ModuleSourceKind::Text);
        writer.add_module_source("blob.bin", &[0u8, 1, 2], ModuleSourceKind::Bytes);
        let entry = writer
            .compile_module(
                "entry.js",
                Some("entry.js"),
                "import data from 'data.json';\n\
                 import note from 'note.txt';\n\
                 import bytes from 'blob.bin';\n\
                 export const summary = [data.n, note, bytes.length];",
            )
            .unwrap();
        writer.register_module("entry.js", &entry).unwrap();
        writer.instantiate_module(&entry).unwrap();
        writer.evaluate_module(&entry).unwrap();

        let modules = writer.loaded_modules().unwrap();
        let names: Vec<Option<String>> = modules.iter().map(JsModule::name).collect();
        assert_eq!(
            names,
            vec![
                Some("blob.bin".to_owned()),
                Some("data.json".to_owned()),
                Some("entry.js".to_owned()),
                Some("note.txt".to_owned()),
            ],
            "loaded modules are ordered by specifier"
        );
        let blob = writer.write_snapshot_with_modules(&modules).unwrap();

        let mut reader = Context::new().unwrap();
        let restored = reader.read_snapshot_with_modules(&blob).unwrap();
        assert_eq!(restored.len(), 4, "every loaded module came back");
        assert_eq!(
            restored.iter().map(JsModule::name).collect::<Vec<_>>(),
            names,
            "restored modules keep their order and names"
        );
        assert!(
            restored
                .iter()
                .all(|module| module.status() == crate::api::ModuleStatus::Evaluated),
            "restored modules are still evaluated"
        );
        for module in &restored {
            if let Some(name) = module.name() {
                reader.register_module(&name, module).unwrap();
            }
        }
        let restored_entry = &restored[2];
        let namespace = reader
            .module_namespace(restored_entry, ModuleNamespacePhase::Evaluation)
            .unwrap();
        reader.set_global("namespace", namespace).unwrap();
        assert_eq!(
            reader
                .eval("JSON.stringify(namespace.summary)")
                .unwrap()
                .as_string()
                .as_deref(),
            Some("[7,\"not javascript\",3]"),
            "the JSON, text and bytes default exports survive the snapshot"
        );

        // A module linked after the restore resolves the restored text and
        // bytes records through the registry, so their kinds were carried too.
        let probe = reader
            .compile_module(
                "probe.js",
                Some("probe.js"),
                "import note from 'note.txt';\n\
                 import bytes from 'blob.bin';\n\
                 export const seen = [note, bytes.length];",
            )
            .unwrap();
        reader.instantiate_module(&probe).unwrap();
        reader.evaluate_module(&probe).unwrap();
        let namespace = reader
            .module_namespace(&probe, ModuleNamespacePhase::Evaluation)
            .unwrap();
        reader.set_global("probe", namespace).unwrap();
        assert_eq!(
            reader
                .eval("JSON.stringify(probe.seen)")
                .unwrap()
                .as_string()
                .as_deref(),
            Some("[\"not javascript\",3]")
        );
    }

    #[test]
    fn restored_functions_keep_the_name_of_the_module_they_were_declared_in() {
        let mut writer = Context::new().unwrap();
        writer
            .eval(
                "delete globalThis.console; \
                 delete globalThis.setTimeout; delete globalThis.setInterval; \
                 delete globalThis.clearTimeout; delete globalThis.clearInterval;",
            )
            .unwrap();
        let module = writer
            .compile_module(
                "src/main.js",
                Some("src/main.js"),
                "const leading = 1;\n\nfunction helper() {}\n\nexport function boom() {\n  throw new Error('boom');\n}\n",
            )
            .unwrap();
        writer.register_module("src/main.js", &module).unwrap();
        writer.instantiate_module(&module).unwrap();
        writer.evaluate_module(&module).unwrap();
        let namespace = writer
            .module_namespace(&module, ModuleNamespacePhase::Evaluation)
            .unwrap();
        writer.set_global("namespace", namespace).unwrap();
        writer
            .eval("globalThis.boom = namespace.boom; delete globalThis.namespace;")
            .unwrap();

        let modules = writer.loaded_modules().unwrap();
        let blob = writer.write_snapshot_with_modules(&modules).unwrap();

        let mut reader = Context::new().unwrap();
        let restored = reader.read_snapshot_with_modules(&blob).unwrap();
        for module in &restored {
            if let Some(name) = module.name() {
                reader.register_module(&name, module).unwrap();
            }
        }
        reader
            .eval("try { boom(); } catch (error) { globalThis.stack = error.stack; }")
            .unwrap();
        let stack = reader
            .eval("globalThis.stack")
            .unwrap()
            .as_string()
            .unwrap_or_default();
        assert!(
            stack.contains("boom (src/main.js:6:"),
            "the restored stack keeps the module path and line: {stack}"
        );
    }

    #[test]
    fn modules_compile_and_evaluate_with_classic_jsx() {
        let mut context = Context::new().unwrap();
        context
            .eval(
                "globalThis.React = { \
                   createElement: function (tag, props) { \
                     var children = Array.prototype.slice.call(arguments, 2); \
                     return { tag: tag, props: props || {}, children: children }; \
                   }, \
                   Fragment: 'React.Fragment', \
                 };",
            )
            .unwrap();
        let config = crate::JsxConfig::classic("React.createElement", "React.Fragment").unwrap();
        context.set_jsx_config(Some(config.clone()));
        context.add_module_source_with_jsx(
            "leaf.js",
            b"export const leaf = <span id=\"leaf\">hi</span>;",
            ModuleSourceKind::Js,
            &config,
        );
        let module = context
            .compile_module(
                "main.js",
                Some("main.js"),
                "import { leaf } from 'leaf.js';\nexport const tree = <div>{leaf}<></></div>;\n",
            )
            .unwrap();
        context.instantiate_module(&module).unwrap();
        context.evaluate_module(&module).unwrap();
        let namespace = context
            .module_namespace(&module, ModuleNamespacePhase::Evaluation)
            .unwrap();
        context.set_global("namespace", namespace).unwrap();
        let ok = context
            .eval(
                "namespace.tree.tag === 'div' && namespace.tree.children.length === 2 && \
                 namespace.tree.children[0].tag === 'span' && \
                 namespace.tree.children[0].props.id === 'leaf' && \
                 namespace.tree.children[0].children[0] === 'hi' && \
                 namespace.tree.children[1].tag === 'React.Fragment'",
            )
            .unwrap();
        assert_eq!(ok.as_boolean(), Some(true));
    }

    #[test]
    fn a_jsx_module_round_trips_through_the_snapshot_with_its_config() {
        let mut writer = Context::new().unwrap();
        writer
            .eval(
                "delete globalThis.console; \
                 delete globalThis.setTimeout; delete globalThis.setInterval; \
                 delete globalThis.clearTimeout; delete globalThis.clearInterval;",
            )
            .unwrap();
        let config = crate::JsxConfig::classic("React.createElement", "React.Fragment").unwrap();
        writer.set_jsx_config(Some(config));
        let module = writer
            .compile_module(
                "app.jsx",
                Some("app.jsx"),
                "export const tree = <section id=\"root\"><span/></section>;\n\
                 export const frag = <><b/><i/></>;",
            )
            .unwrap();
        // The module is not evaluated in the writer: the restore recompiles
        // the source, so a lost config makes it fail on `<`.
        let blob = writer
            .write_snapshot_with_modules(std::slice::from_ref(&module))
            .unwrap();

        let mut reader = Context::new().unwrap();
        let restored = reader.read_snapshot_with_modules(&blob).unwrap();
        assert_eq!(restored.len(), 1);
        assert_eq!(restored[0].name().as_deref(), Some("app.jsx"));
        reader
            .eval(
                "globalThis.React = { \
                   createElement: function (tag, props) { \
                     var children = Array.prototype.slice.call(arguments, 2); \
                     return { tag: tag, props: props || {}, children: children }; \
                   }, \
                   Fragment: 'React.Fragment', \
                 };",
            )
            .unwrap();
        reader.instantiate_module(&restored[0]).unwrap();
        reader.evaluate_module(&restored[0]).unwrap();
        let namespace = reader
            .module_namespace(&restored[0], ModuleNamespacePhase::Evaluation)
            .unwrap();
        reader.set_global("namespace", namespace).unwrap();
        let ok = reader
            .eval(
                "namespace.tree.tag === 'section' && namespace.tree.props.id === 'root' && \
                 namespace.tree.children.length === 1 && namespace.tree.children[0].tag === 'span' && \
                 namespace.frag.tag === 'React.Fragment' && namespace.frag.children.length === 2 && \
                 namespace.frag.children[0].tag === 'b' && namespace.frag.children[1].tag === 'i'",
            )
            .unwrap();
        assert_eq!(ok.as_boolean(), Some(true));
    }

    #[test]
    fn requested_exports_lists_imported_and_reexported_names() {
        let mut context = Context::new().unwrap();
        let module = context
            .compile_module(
                "probe.js",
                Some("probe.js"),
                "import def, { a, b as c } from 'host_mod';\n\
                 import * as ns from 'other';\n\
                 export { d } from 'host_mod';\n\
                 export * from 'other';\n\
                 export * as stars from 'other';\n\
                 export const used = [def, a, c, ns];",
            )
            .unwrap();
        assert_eq!(
            module.requested_exports("host_mod"),
            RequestedExports {
                names: vec![
                    "default".to_owned(),
                    "a".to_owned(),
                    "b".to_owned(),
                    "d".to_owned()
                ],
                whole_module: false,
            }
        );
        assert!(module.requested_exports("other").whole_module);
        assert_eq!(
            module.requested_exports("missing"),
            RequestedExports::default()
        );
    }

    fn install_module(context: &mut Context, name: &str, source: &str) -> JsModule {
        let module = context
            .compile_module(name, Some(name), source)
            .expect("compile");
        context.register_module(name, &module).expect("register");
        module
    }

    fn evaluate_entry(context: &mut Context, global: &str, module: &JsModule) {
        context.instantiate_module(module).expect("instantiate");
        context.evaluate_module(module).expect("evaluate");
        let namespace = context
            .module_namespace(module, ModuleNamespacePhase::Evaluation)
            .expect("namespace");
        context.set_global(global, namespace).expect("global");
    }

    #[test]
    fn module_replacement_updates_importers_and_keeps_namespace_identity() {
        let mut context = Context::new().unwrap();
        let dep = install_module(
            &mut context,
            "dep.js",
            "export const value = 1;\nexport function read() { return value; }",
        );
        let main = install_module(
            &mut context,
            "main.js",
            "import { value, read } from 'dep.js';\n\
             export const captured = value;\n\
             export function seen() { return value + ':' + read(); }",
        );
        evaluate_entry(&mut context, "mainNs", &main);
        let dep_namespace = context
            .module_namespace(&dep, ModuleNamespacePhase::Evaluation)
            .expect("dep namespace");
        context.set_global("depNs", dep_namespace.clone()).unwrap();
        context.eval("globalThis.oldDepNs = depNs").unwrap();
        assert_eq!(
            context
                .eval("mainNs.seen()")
                .unwrap()
                .as_string()
                .as_deref(),
            Some("1:1")
        );
        assert_eq!(
            context.eval("mainNs.captured").unwrap().as_number(),
            Some(1.0)
        );

        // Collect at every safe point while staging and committing: staged
        // records must stay rooted and every swapped-in value must be barriered.
        context.set_gc_stress(true);
        context
            .replace_modules(&[ModuleUpdate::new(
                "dep.js",
                "export const value = 2;\nexport function read() { return value; }",
            )])
            .expect("hot replace");

        assert_eq!(
            context
                .eval("mainNs.seen()")
                .unwrap()
                .as_string()
                .as_deref(),
            Some("2:2"),
            "the unchanged importer's live binding points at the new environment"
        );
        assert_eq!(
            context.eval("mainNs.captured").unwrap().as_number(),
            Some(1.0),
            "unchanged top-level code is not re-evaluated"
        );
        assert_eq!(context.eval("depNs.value").unwrap().as_number(), Some(2.0));
        assert_eq!(
            context
                .eval("globalThis.oldDepNs === depNs")
                .unwrap()
                .as_boolean(),
            Some(true),
            "the cached namespace object keeps its identity"
        );
        let after = context
            .module_namespace(&dep, ModuleNamespacePhase::Evaluation)
            .unwrap();
        assert!(after.is_same_value(&dep_namespace));
        context.set_gc_stress(false);
    }

    #[test]
    fn failed_staged_evaluation_keeps_the_old_graph_live() {
        let mut context = Context::new().unwrap();
        let dep = install_module(
            &mut context,
            "dep.js",
            "export const value = 1;\nexport function read() { return value; }",
        );
        let main = install_module(
            &mut context,
            "main.js",
            "import { value } from 'dep.js';\nexport function seen() { return value; }",
        );
        evaluate_entry(&mut context, "mainNs", &main);
        let error = context
            .replace_modules(&[ModuleUpdate::new(
                "dep.js",
                "globalThis.stagedSideEffect = (globalThis.stagedSideEffect || 0) + 1;\n\
                 export const value = 9;\n\
                 export function read() { return value; }\n\
                 throw new Error('staged boom');",
            )])
            .expect_err("the staged evaluation throws");
        assert!(matches!(
            error,
            ModuleReplaceError::Js { ref specifier, .. } if specifier == "dep.js"
        ));
        assert_eq!(
            context.eval("mainNs.seen()").unwrap().as_number(),
            Some(1.0),
            "the unchanged importer still reads the old module"
        );
        assert_eq!(dep.status(), crate::api::ModuleStatus::Evaluated);
        assert!(dep.exception().is_none());
        assert_eq!(
            context
                .eval("globalThis.stagedSideEffect")
                .unwrap()
                .as_number(),
            Some(1.0),
            "top-level side effects before the throw are not rolled back"
        );
        // A later successful update still works after the failed one.
        context
            .replace_modules(&[ModuleUpdate::new(
                "dep.js",
                "export const value = 4;\nexport function read() { return value; }",
            )])
            .expect("recover");
        assert_eq!(
            context.eval("mainNs.seen()").unwrap().as_number(),
            Some(4.0)
        );
    }

    #[test]
    fn replacement_compiles_newly_imported_registered_sources() {
        let mut context = Context::new().unwrap();
        context.add_module_source(
            "extra.js",
            b"globalThis.extraRan = true;\nexport const tag = 3;",
            ModuleSourceKind::Js,
        );
        let dep = install_module(&mut context, "dep.js", "export const value = 1;");
        let main = install_module(
            &mut context,
            "main.js",
            "import { value } from 'dep.js';\nexport function seen() { return value; }",
        );
        evaluate_entry(&mut context, "mainNs", &main);
        context
            .replace_modules(&[ModuleUpdate::new(
                "dep.js",
                "import { tag } from 'extra.js';\nexport const value = tag;",
            )])
            .expect("replace");
        assert_eq!(
            context.eval("mainNs.seen()").unwrap().as_number(),
            Some(3.0)
        );
        assert_eq!(
            context.eval("globalThis.extraRan").unwrap().as_boolean(),
            Some(true)
        );
        assert_eq!(
            context.module_dependencies("dep.js").unwrap(),
            vec!["extra.js".to_owned()]
        );
        let loaded = context.loaded_modules().unwrap();
        assert!(
            loaded
                .iter()
                .any(|module| module.name().as_deref() == Some("extra.js")),
            "the newly imported module became part of the loaded graph"
        );
        assert_eq!(dep.status(), crate::api::ModuleStatus::Evaluated);

        let error = context
            .replace_modules(&[ModuleUpdate::new(
                "dep.js",
                "import { missing } from 'missing.js';\nexport const value = missing;",
            )])
            .expect_err("a missing import fails the batch");
        assert!(matches!(error, ModuleReplaceError::Js { .. }));
        assert_eq!(
            context.eval("mainNs.seen()").unwrap().as_number(),
            Some(3.0),
            "the old graph is kept when a new import cannot resolve"
        );
    }

    #[test]
    fn replacement_rejects_interface_changes_and_unsupported_modules() {
        let mut context = Context::new().unwrap();
        context.add_module_source("other.js", b"export const value = 1;", ModuleSourceKind::Js);
        context.add_module_source("third.js", b"export const value = 3;", ModuleSourceKind::Js);
        let dep = install_module(
            &mut context,
            "dep.js",
            "export { value } from 'other.js';\nexport const stay = 1;",
        );
        let main = install_module(
            &mut context,
            "main.js",
            "import { value, stay } from 'dep.js';\nexport function seen() { return value + stay; }",
        );
        evaluate_entry(&mut context, "mainNs", &main);

        let added = context
            .replace_modules(&[ModuleUpdate::new(
                "dep.js",
                "export { value } from 'other.js';\nexport const stay = 1;\nexport const extra = 2;",
            )])
            .expect_err("an added export is incompatible");
        assert!(matches!(
            added,
            ModuleReplaceError::IncompatibleExports { ref specifier, .. } if specifier == "dep.js"
        ));
        let removed = context
            .replace_modules(&[ModuleUpdate::new(
                "dep.js",
                "export { value } from 'other.js';",
            )])
            .expect_err("a removed export is incompatible");
        assert!(matches!(
            removed,
            ModuleReplaceError::IncompatibleExports { .. }
        ));
        let retargeted = context
            .replace_modules(&[ModuleUpdate::new(
                "dep.js",
                "export { value } from 'third.js';\nexport const stay = 1;",
            )])
            .expect_err("a retargeted export is incompatible");
        assert!(matches!(
            retargeted,
            ModuleReplaceError::IncompatibleExports { .. }
        ));
        let tla = context
            .replace_modules(&[ModuleUpdate::new(
                "dep.js",
                "export { value } from 'other.js';\nexport const stay = 1;\nawait Promise.resolve();",
            )])
            .expect_err("top-level await is unsupported");
        assert!(matches!(tla, ModuleReplaceError::UnsupportedModule { .. }));
        let unknown = context
            .replace_modules(&[ModuleUpdate::new("nope.js", "export const x = 1;")])
            .expect_err("an unloaded module cannot be replaced");
        assert!(matches!(unknown, ModuleReplaceError::UnknownModule { .. }));
        assert_eq!(
            context.eval("mainNs.seen()").unwrap().as_number(),
            Some(2.0),
            "every rejected batch leaves the old graph live"
        );
        assert_eq!(dep.status(), crate::api::ModuleStatus::Evaluated);
    }

    #[test]
    fn replacement_retargets_transitive_reexport_bindings() {
        let mut context = Context::new().unwrap();
        let dep = install_module(&mut context, "dep.js", "export const value = 1;");
        install_module(&mut context, "barrel.js", "export { value } from 'dep.js';");
        let main = install_module(
            &mut context,
            "main.js",
            "import { value } from 'barrel.js';\nexport function seen() { return value; }",
        );
        evaluate_entry(&mut context, "mainNs", &main);
        context
            .replace_modules(&[ModuleUpdate::new("dep.js", "export const value = 7;")])
            .expect("replace");
        assert_eq!(
            context.eval("mainNs.seen()").unwrap().as_number(),
            Some(7.0)
        );
        assert_eq!(dep.status(), crate::api::ModuleStatus::Evaluated);
    }

    #[test]
    fn replacement_handles_mutually_importing_modules_and_staged_namespaces() {
        let mut context = Context::new().unwrap();
        let a = install_module(
            &mut context,
            "a.js",
            "import { b } from 'b.js';\n\
             export const top = 'b1';\n\
             export function a() { return 'a1:' + b(); }",
        );
        let b = install_module(
            &mut context,
            "b.js",
            "import { a } from 'a.js';\n\
             export function b() { return 'b1'; }",
        );
        evaluate_entry(&mut context, "aNs", &a);
        assert_eq!(
            context.eval("aNs.a()").unwrap().as_string().as_deref(),
            Some("a1:b1")
        );
        context
            .replace_modules(&[
                ModuleUpdate::new(
                    "a.js",
                    "import * as ns from 'b.js';\n\
                     export const top = ns.b();\n\
                     export function a() { return 'a2:' + ns.b(); }",
                ),
                ModuleUpdate::new(
                    "b.js",
                    "import { a } from 'a.js';\n\
                     export function b() { return 'b2'; }",
                ),
            ])
            .expect("replace the cycle");
        assert_eq!(
            context.eval("aNs.a()").unwrap().as_string().as_deref(),
            Some("a2:b2")
        );
        assert_eq!(
            context.eval("aNs.top").unwrap().as_string().as_deref(),
            Some("b2"),
            "staged top-level code read the staged module through the old namespace object"
        );
        assert_eq!(a.status(), crate::api::ModuleStatus::Evaluated);
        assert_eq!(b.status(), crate::api::ModuleStatus::Evaluated);
    }

    #[test]
    fn graph_introspection_lists_static_dependencies_and_importers() {
        let mut context = Context::new().unwrap();
        install_module(&mut context, "dep.js", "export const value = 1;");
        install_module(&mut context, "barrel.js", "export { value } from 'dep.js';");
        let main = install_module(
            &mut context,
            "main.js",
            "import { value } from 'barrel.js';\nexport const seen = value;\n\
             export function later() { return import('dynamic.js'); }",
        );
        evaluate_entry(&mut context, "mainNs", &main);
        assert_eq!(
            context.module_dependencies("main.js").unwrap(),
            vec!["barrel.js".to_owned()]
        );
        assert_eq!(
            context.module_dependencies("barrel.js").unwrap(),
            vec!["dep.js".to_owned()]
        );
        assert!(context.module_dependencies("dep.js").unwrap().is_empty());
        assert_eq!(
            context.module_importers("dep.js").unwrap(),
            vec!["barrel.js".to_owned()]
        );
        assert_eq!(
            context.module_importers("barrel.js").unwrap(),
            vec!["main.js".to_owned()]
        );
        assert!(context.module_dependencies("missing.js").is_err());
        assert!(context.module_importers("missing.js").is_err());
    }

    #[derive(Debug)]
    struct RelativeResolver;

    impl crate::host::HostHooks for RelativeResolver {
        fn resolve_imported_specifier(
            &self,
            specifier: &JsString,
            referrer: Option<&JsString>,
        ) -> Option<JsString> {
            let specifier = specifier.to_string_lossy();
            if !specifier.starts_with('.') {
                return Some(JsString::from_utf8(&specifier));
            }
            let referrer = referrer?.to_string_lossy();
            let base = referrer.rsplit_once('/').map_or("", |(dir, _)| dir);
            let name = specifier.trim_start_matches("./");
            let resolved = if base.is_empty() {
                name.to_owned()
            } else {
                format!("{base}/{name}")
            };
            Some(JsString::from_utf8(&resolved))
        }
    }

    #[test]
    fn replacement_and_graph_use_resolved_specifier_keys() {
        let mut context = Context::new().unwrap();
        context.set_host_hooks(Box::new(RelativeResolver));
        context.add_module_source(
            "lib/dep.js",
            b"export const value = 1;",
            ModuleSourceKind::Js,
        );
        let main = install_module(
            &mut context,
            "lib/main.js",
            "import { value } from './dep.js';\nexport function seen() { return value; }",
        );
        evaluate_entry(&mut context, "mainNs", &main);
        context.set_host_hooks(Box::new(RelativeResolver));
        assert_eq!(
            context.module_dependencies("lib/main.js").unwrap(),
            vec!["lib/dep.js".to_owned()]
        );
        assert_eq!(
            context.module_importers("lib/dep.js").unwrap(),
            vec!["lib/main.js".to_owned()]
        );
        context
            .replace_modules(&[ModuleUpdate::new("lib/dep.js", "export const value = 5;")])
            .expect("replace by resolved key");
        assert_eq!(
            context.eval("mainNs.seen()").unwrap().as_number(),
            Some(5.0)
        );
    }

    #[test]
    fn replacement_preserves_import_meta_identity() {
        let mut context = Context::new().unwrap();
        let dep = install_module(
            &mut context,
            "dep.js",
            "export const value = 1;\nexport const meta = import.meta;",
        );
        let main = install_module(
            &mut context,
            "main.js",
            "import { value } from 'dep.js';\nexport function seen() { return value; }",
        );
        evaluate_entry(&mut context, "mainNs", &main);
        let namespace = context
            .module_namespace(&dep, ModuleNamespacePhase::Evaluation)
            .unwrap();
        context.set_global("depNs", namespace).unwrap();
        context.eval("globalThis.oldMeta = depNs.meta").unwrap();
        context
            .replace_modules(&[ModuleUpdate::new(
                "dep.js",
                "export const value = 2;\nexport const meta = import.meta;",
            )])
            .expect("replace");
        assert_eq!(
            context
                .eval("globalThis.oldMeta === depNs.meta")
                .unwrap()
                .as_boolean(),
            Some(true),
            "import.meta keeps its identity across replacement"
        );
        assert_eq!(
            context.eval("mainNs.seen()").unwrap().as_number(),
            Some(2.0)
        );
    }

    #[test]
    fn async_context_propagates_through_promises_timers_and_microtasks() {
        let mut context = Context::new().unwrap();
        context
            .register_fn(
                "setContext",
                1,
                Box::new(|call| {
                    let id = call
                        .arg(0)
                        .and_then(|value| value.as_number())
                        .unwrap_or(0.0);
                    let previous = call.set_async_context(id as usize)?;
                    Ok(JsValue::number(previous as f64))
                }),
            )
            .unwrap();
        context
            .register_fn(
                "getContext",
                0,
                Box::new(|call| Ok(JsValue::number(call.current_async_context()? as f64))),
            )
            .unwrap();
        context
            .eval(
                "function run(id, fn) { const prev = setContext(id); try { return fn(); } finally { setContext(prev); } }\nglobalThis.run = run;",
            )
            .unwrap();

        // Promise reactions, timers and queueMicrotask all capture the context
        // that was current when they were scheduled.
        context
            .eval(
                r#"
run(7, () => {
  Promise.resolve().then(() => {
    if (getContext() !== 7) throw new Error("promise context " + getContext());
  });
  setTimeout(() => {
    if (getContext() !== 7) throw new Error("timer context " + getContext());
  }, 0);
  queueMicrotask(() => {
    if (getContext() !== 7) throw new Error("microtask context " + getContext());
  });
});
"#,
            )
            .expect("jobs should run under the scheduled context");

        // A reaction attached outside the run still runs under the promise's
        // creation context.
        context
            .eval(
                r#"
let late;
run(9, () => {
  late = Promise.resolve(1);
});
late.then(() => {
  if (getContext() !== 9) throw new Error("late reaction context " + getContext());
});
"#,
            )
            .expect("a promise reaction should use the promise's creation context");

        // Await resumptions inherit the async function's creation context.
        context
            .eval(
                r#"
let awaiting;
run(11, () => {
  awaiting = (async () => {
    await 0;
    if (getContext() !== 11) throw new Error("await context " + getContext());
  })();
});
"#,
            )
            .expect("await should resume in the async function's context");

        assert_eq!(context.current_async_context(), 0);
        assert_eq!(context.set_async_context(23), 0);
        assert_eq!(context.current_async_context(), 23);
    }

    #[test]
    fn replacement_rejects_a_module_with_top_level_await() {
        let mut context = Context::new().unwrap();
        let dep = install_module(&mut context, "dep.js", "export const value = 1;\nawait 0;");
        context.instantiate_module(&dep).unwrap();
        context.evaluate_module(&dep).unwrap();
        let error = context
            .replace_modules(&[ModuleUpdate::new("dep.js", "export const value = 2;")])
            .expect_err("a TLA module is unsupported");
        assert!(matches!(
            error,
            ModuleReplaceError::UnsupportedModule { .. }
        ));
    }
}
