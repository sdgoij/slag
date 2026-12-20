//! Async generator objects (spec 27.6): the queue of AsyncGeneratorRequests,
//! the `%AsyncGenerator.prototype%` methods, and the driver that runs the
//! resumable-function IR to each yield/await suspension.
//!
//! The state lives in `agent.roots.async_generators` as `Rc<RefCell<…>>`. Every
//! driver borrow is short-lived: the VM is taken out of the state before it
//! runs, so re-entrant calls (a `next()` inside the body, or the await
//! reactions firing mid-run) can always `borrow_mut` the state again.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::rc::Rc;

use crux::error::{ErrorKind, JsError};
use crux::function::Function;
use crux::handle::Handle;
use crux::heap::{GcAny, Trace};
use crux::object::JsObject;
use crux::property::PropertyDescriptor;
use crux::string::JsString;
use crux::value::{Value, ValueKind};

use crate::agent::Agent;
use crate::context::ExecutionContext;
use crate::env::EnvRef;
use crate::flow::Completion;
use crate::function::ThisMode;
use crate::ir::{CompiledBody, Resume, Suspension, Vm, VmOutcome};
use crate::promise::{
    PromiseCapability, new_promise_capability, perform_promise_then, promise_resolve,
};
use crate::realm::Realm;

const ASYNC_GENERATOR_PROTO: &str = "%AsyncGenerator.prototype%";
const NEXT: &str = "next";
const RETURN: &str = "return";
const THROW: &str = "throw";

/// [[AsyncGeneratorState]] (spec 27.6.1.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AsyncGeneratorFlag {
    SuspendedStart,
    SuspendedYield,
    Executing,
    AwaitingReturn,
    Completed,
}

/// An AsyncGeneratorRequest (spec 27.6.1.2): the queued completion and the
/// capability of the promise `next`/`return`/`throw` returned.
#[derive(Debug, Clone)]
pub struct AsyncGeneratorRequest {
    pub completion: Resume,
    pub capability: PromiseCapability,
}

impl Trace for AsyncGeneratorRequest {
    fn trace(&self, visit: &mut dyn FnMut(GcAny)) {
        match &self.completion {
            Resume::Normal(value) | Resume::Throw(value) | Resume::Return(value) => {
                value.trace(visit);
            }
        }
        self.capability.trace(visit);
    }
}

/// The agent-side async generator record: the [[AsyncGeneratorState]], the
/// request queue, and the resumable VM plus its execution context. The
/// request currently being driven is kept in `current` while the body awaits.
#[derive(Debug)]
pub struct AsyncGeneratorState {
    pub object: u64,
    /// The address of the generator object this state belongs to; see
    /// [`crate::generator::GeneratorState::object_addr`].
    pub object_addr: usize,
    /// The generator object itself. A request only holds its own promise, not
    /// the generator, so a `next()` on `ag()` whose result is dropped would
    /// otherwise let the object be swept while its request is still pending.
    /// It is traced only while a request is in flight (see the `Trace` impl),
    /// so an idle, unreferenced generator is still collectable.
    pub object_value: Value,
    pub flag: AsyncGeneratorFlag,
    pub queue: VecDeque<AsyncGeneratorRequest>,
    pub current: Option<AsyncGeneratorRequest>,
    pub vm: Option<Box<Vm>>,
    pub body: Option<Rc<CompiledBody>>,
    pub context: Option<ExecutionContext>,
    pub function: Value,
    pub realm: Handle<Realm>,
    /// The post-instantiation environment: parameters are bound (and errors
    /// surface) when the async generator is *called* (spec
    /// EvaluateAsyncGeneratorBody step 1), and the VM runs against this
    /// environment on the first request.
    pub body_env: Option<EnvRef>,
    /// The fulfill/reject await-resume closures, created once and reused for
    /// every await of this generator (only `await_kind` changes per await, so
    /// an await mints no new builtin closures). Their ids are the keys into
    /// `AgentRoots::async_generator_awaits`, which is removed on completion
    /// (the async-function `release_state_vm` equivalent for the table).
    pub resume_ok: Option<Value>,
    pub resume_err: Option<Value>,
    /// What the *currently pending* await is for; read by `dispatch_await` when
    /// one of the reused handlers fires. Exactly one await is pending at a time
    /// (a generator resumes one request at a time), so this is unambiguous.
    pub await_kind: AwaitKind,
}

impl AsyncGeneratorState {
    /// Whether a request is pending or the body is running, i.e. the generator
    /// object must stay alive even if the script holds no reference to it.
    /// Idle states (`SuspendedStart`/`SuspendedYield`/`Completed` with an empty
    /// queue) may drop the object, which lets `reap_dead_generators` reclaim
    /// this state.
    fn keeps_object_alive(&self) -> bool {
        self.current.is_some()
            || !self.queue.is_empty()
            || matches!(
                self.flag,
                AsyncGeneratorFlag::Executing | AsyncGeneratorFlag::AwaitingReturn
            )
    }
}

impl Trace for AsyncGeneratorState {
    fn trace(&self, visit: &mut dyn FnMut(GcAny)) {
        if self.keeps_object_alive() {
            self.object_value.trace(visit);
        }
        self.queue.trace(visit);
        self.current.trace(visit);
        if let Some(vm) = &self.vm {
            vm.trace(visit);
        }
        self.context.trace(visit);
        self.function.trace(visit);
        self.realm.trace(visit);
        self.body_env.trace(visit);
        self.resume_ok.trace(visit);
        self.resume_err.trace(visit);
        // The compiled body's steps embed literal `Value`s; while suspended
        // at a yield/await the body is no longer in the active-run stack, so
        // the state must root it (GC-2).
        self.body.trace(visit);
    }
}

/// What an await-resume closure of an async generator body does when the
/// promise settles (spec 27.9.3): resume the body from its own `await`
/// (`Body`), run the AsyncGeneratorYield continuation after a `yield`
/// (`Yield`), deliver a `return()` value into a suspended yield
/// (`ReturnResume`), or complete the request of a `return()` on a
/// suspended-start/completed generator (`AwaitReturn`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AwaitKind {
    Body,
    Yield,
    ReturnResume,
    AwaitReturn,
}

/// The state of an await-resume closure of an async generator body. The
/// continuation `kind` is not stored here: the pair is reused across awaits,
/// so the current kind lives on [`AsyncGeneratorState::await_kind`].
#[derive(Debug, Clone)]
pub struct AsyncGeneratorAwaitEntry {
    pub object_id: u64,
    pub is_reject: bool,
}

impl Trace for AsyncGeneratorAwaitEntry {
    fn trace(&self, _visit: &mut dyn FnMut(GcAny)) {
        // Plain data only: the object id, the rejection flag, and the kind.
    }
}

pub fn install(realm: &Handle<Realm>) -> Result<(), JsError> {
    let async_iterator_proto = realm
        .intrinsics
        .get("%AsyncIterator.prototype%")
        .and_then(|value| crate::context::as_object(&value));
    let proto = JsObject::ordinary_object_create(async_iterator_proto);
    let proto_value = Value::Object(proto);
    realm.intrinsics.define(ASYNC_GENERATOR_PROTO, proto_value);
    for (name, length) in [(NEXT, 1), (RETURN, 1), (THROW, 1)] {
        let method = Function::create_builtin(
            Some(JsString::from_utf8(name)),
            length,
            Box::new(|_, _, _| {
                Err(JsError::new(
                    ErrorKind::TypeError,
                    "async generator prototype method must be called through the agent".into(),
                ))
            }),
            None,
            None,
        )?;
        // Registered as an intrinsic so a method of one realm called from
        // another dispatches with its own realm current.
        realm.intrinsics.define(
            &format!("%AsyncGenerator.prototype.{name}%"),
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
    let async_iterator_method = Function::create_builtin(
        Some(JsString::from_utf8("[Symbol.asyncIterator]")),
        0,
        Box::new(|_, this, _| Ok(*this)),
        None,
        realm
            .intrinsics
            .get("%Function.prototype%")
            .and_then(|v| crate::context::as_object(&v)),
    )?;
    proto.define_property_key(
        &crux::property::PropertyKey::Symbol(crux::symbol::well_known("asyncIterator")),
        &PropertyDescriptor {
            value: Some(Value::Function(async_iterator_method)),
            writable: Some(true),
            get: None,
            set: None,
            enumerable: Some(false),
            configurable: Some(true),
        },
    )?;
    // spec 27.6.3.3: the tag is an own property of %AsyncGenerator.prototype%
    // with { writable: false, enumerable: false, configurable: true }
    // (AsyncGeneratorPrototype/Symbol.toStringTag.js reads the
    // double-getPrototypeOf chain).
    proto.define_property_key(
        &crux::property::PropertyKey::Symbol(crux::symbol::well_known("toStringTag")),
        &PropertyDescriptor {
            value: Some(Value::String(Handle::new(JsString::from_utf8(
                "AsyncGenerator",
            )))),
            writable: Some(false),
            get: None,
            set: None,
            enumerable: Some(false),
            configurable: Some(true),
        },
    )?;
    Ok(())
}

/// The `%AsyncGenerator.prototype%` methods, registered as native handlers by
/// `Intrinsics::define` (see the generator twin's note in `generator.rs`):
/// `dispatch_call` below resolves them by identity, so the registration is the
/// same dispatch reached without withdrawing the call frame first.
pub(crate) fn handler_for(name: &str) -> Option<crate::function::BuiltinHandler> {
    match name {
        "%AsyncGenerator.prototype.next%" => Some(async_generator_next),
        "%AsyncGenerator.prototype.return%" => Some(async_generator_return),
        "%AsyncGenerator.prototype.throw%" => Some(async_generator_throw),
        _ => None,
    }
}

/// Dispatch `%AsyncGenerator.prototype%` methods by identity.
pub fn dispatch_call(
    agent: &mut Agent,
    callee: &Value,
    this: &Value,
    args: &[Value],
) -> Option<Result<Value, JsError>> {
    let realm = agent.current_realm().ok()?;
    let proto_value = realm.intrinsics.get(ASYNC_GENERATOR_PROTO)?;
    let ValueKind::Object(proto) = proto_value.kind() else {
        return None;
    };
    for (name, handler) in [
        (
            NEXT,
            async_generator_next as fn(&mut Agent, &Value, &[Value]) -> Result<Value, JsError>,
        ),
        (RETURN, async_generator_return),
        (THROW, async_generator_throw),
    ] {
        let Ok(method) = proto.get(&JsString::from_utf8(name)) else {
            continue;
        };
        if method == *callee {
            return Some(handler(agent, this, args));
        }
    }
    None
}

/// AsyncGeneratorFunctionCall: calling an async generator function returns a
/// fresh async generator object (the body does not run until the first
/// request).
pub fn call_async_generator(
    agent: &mut Agent,
    function: &Handle<Function>,
    this: Value,
    args: &[Value],
) -> Result<Value, JsError> {
    let data = agent
        .ecma_function(&function.id())
        .as_deref()
        .cloned()
        .ok_or_else(|| {
            JsError::new(
                ErrorKind::TypeError,
                "Function body is not registered".into(),
            )
        })?;
    let function_value = function.self_value();
    let function_env = crate::env::new_function_environment(
        Some(data.environment),
        function_value,
        Value::Undefined,
        data.this_mode == ThisMode::Lexical,
    );
    // The environment and callee are Rust locals from here until the state is
    // registered; instantiating the body and reading the function's
    // `prototype` both allocate, so root them for the whole setup. The
    // parameter/variable records created during instantiation are reachable
    // from this environment's chain once the instantiation returns.
    let mut roots = crux::heap::RootScope::new();
    roots.root_value(function_value);
    roots.root_box(function_env);
    let context = ExecutionContext {
        function: Some(function_value),
        realm: data.realm,
        script_or_module: None,
        lexical_environment: function_env,
        variable_environment: function_env,
        private_environment: data.private_environment,
        // The callee's own text, not the caller's: this body's spans are
        // offsets into the text it was parsed from, so a closure created
        // inside it resolves against that text (the caller's stands in only
        // when the body has none).
        source: data.parse_text().cloned().or_else(|| {
            agent
                .running_context()
                .ok()
                .and_then(|context| context.source.clone())
        }),
        annex_b_hoistable: Default::default(),
        arguments_object: Default::default(),
        position: None,
    };
    // EvaluateAsyncGeneratorBody runs FunctionDeclarationInstantiation at
    // call time, so parameter binding errors (e.g. a throwing @@iterator in a
    // destructuring pattern) throw synchronously (spec 15.6.2).
    agent.roots.execution_context_stack.push(context);
    let instantiate = (|| -> Result<(), JsError> {
        if data.this_mode != ThisMode::Lexical {
            // OrdinaryCallBindThis (spec 10.2.1): sloppy functions coerce
            // undefined/null to the global object and box primitives.
            let this = if data.this_mode == ThisMode::Sloppy {
                match this.kind() {
                    ValueKind::Undefined | ValueKind::Null => {
                        let global = agent.running_context()?.realm.global_object;
                        Value::Object(global)
                    }
                    ValueKind::Object(_) | ValueKind::Function(_) => this,
                    _ => crate::context::to_object(agent, &this)?,
                }
            } else {
                this
            };
            function_env.bind_this_value(this)?;
        }
        crate::function::function_declaration_instantiation(
            agent,
            &function_value,
            &data.params,
            &data.body,
            data.this_mode,
            data.strict,
            args,
            &function_env,
        )?;
        Ok(())
    })();
    if let Err(error) = instantiate {
        agent.roots.execution_context_stack.pop();
        return Err(error);
    }
    let instantiated_context = agent
        .roots
        .execution_context_stack
        .last()
        .map(|context| context.clone())
        .ok_or_else(|| JsError::new(ErrorKind::TypeError, "no context to capture".into()))?;
    let body_env = instantiated_context.lexical_environment;
    roots.root(&instantiated_context);
    roots.root_box(body_env);
    agent.roots.execution_context_stack.pop();

    // OrdinaryCreateFromConstructor (spec 10.2.4): the instance inherits the
    // function's own `prototype` property (a per-function object whose
    // prototype is %AsyncGenerator.prototype%), falling back to the intrinsic
    // when that property is not an object. This keeps the
    // double-getPrototypeOf chain of Symbol.toStringTag.js intact.
    let prototype = crate::context::get_property(
        agent,
        &function_value,
        &JsString::from_utf8("prototype"),
        function_value,
    )?;
    let proto = match crate::context::as_object(&prototype) {
        Some(object) => object,
        None => data
            .realm
            .intrinsics
            .get(ASYNC_GENERATOR_PROTO)
            .and_then(|value| crate::context::as_object(&value))
            .ok_or_else(|| {
                JsError::new(
                    ErrorKind::TypeError,
                    format!("{ASYNC_GENERATOR_PROTO} is not defined"),
                )
            })?,
    };
    let object = JsObject::ordinary_object_create(Some(proto));
    let object_value = Value::Object(object);
    agent.roots.async_generators.borrow_mut().insert(
        object.id(),
        Rc::new(RefCell::new(AsyncGeneratorState {
            object: object.id(),
            object_addr: object.as_any().addr(),
            object_value,
            flag: AsyncGeneratorFlag::SuspendedStart,
            queue: VecDeque::new(),
            current: None,
            vm: None,
            body: None,
            context: Some(instantiated_context),
            function: Value::Function(*function),
            realm: data.realm,
            body_env: Some(body_env),
            resume_ok: None,
            resume_err: None,
            await_kind: AwaitKind::Body,
        })),
    );
    Ok(object_value)
}

/// AsyncGeneratorValidate (spec 27.6.3.3): the `this` value must be an async
/// generator object of this realm's agent.
fn validate(agent: &Agent, this: &Value) -> Result<u64, JsError> {
    let ValueKind::Object(obj) = this.kind() else {
        return Err(JsError::new(
            ErrorKind::TypeError,
            "AsyncGeneratorResume called on a non-object".into(),
        ));
    };
    if !agent
        .roots
        .async_generators
        .borrow()
        .contains_key(&obj.id())
    {
        return Err(JsError::new(
            ErrorKind::TypeError,
            "AsyncGeneratorResume called on a non-async-generator".into(),
        ));
    }
    Ok(obj.id())
}

/// NewPromiseCapability(%Promise%) of the current realm (spec 27.9.1.2
/// step 2): every request promise comes from the realm that called the
/// method.
fn new_capability(agent: &mut Agent) -> Result<PromiseCapability, JsError> {
    let promise_ctor = agent
        .current_realm()?
        .intrinsics
        .promise_constructor()
        .unwrap_or(Value::Undefined);
    new_promise_capability(agent, &promise_ctor)
}

fn state(agent: &Agent, object_id: u64) -> Result<AsyncGeneratorFlag, JsError> {
    let state = agent
        .roots
        .async_generators
        .borrow()
        .get(&object_id)
        .cloned()
        .ok_or_else(|| JsError::new(ErrorKind::TypeError, "not an async generator".into()))?;
    Ok(state.borrow().flag)
}

fn set_flag(agent: &mut Agent, object_id: u64, flag: AsyncGeneratorFlag) -> Result<(), JsError> {
    let state = agent
        .roots
        .async_generators
        .borrow()
        .get(&object_id)
        .cloned()
        .ok_or_else(|| JsError::new(ErrorKind::TypeError, "not an async generator".into()))?;
    let (vm, released) = {
        let mut state = state.borrow_mut();
        state.flag = flag;
        if flag == AsyncGeneratorFlag::Completed {
            // The body will never run again (both Completed paths only settle
            // already-queued requests), so hand the suspended VM back to the
            // agent's pool, release its body environment, and drop the reused
            // handler pair (its table entries go with it; a later `return()`
            // re-creates them).
            let vm = state.vm.take();
            state.body_env = None;
            let taken = [state.resume_ok.take(), state.resume_err.take()];
            let mut ids = [0u64; 2];
            for (slot, value) in taken.into_iter().enumerate() {
                if let Some(value) = value
                    && let ValueKind::Function(function) = value.kind()
                {
                    ids[slot] = function.id();
                }
            }
            (vm, ids)
        } else {
            (None, [0, 0])
        }
    };
    if let Some(vm) = vm {
        agent.return_vm(vm);
    }
    if released != [0, 0] {
        let mut table = agent.roots.async_generator_awaits.borrow_mut();
        for id in released {
            if id != 0 {
                table.remove(&id);
            }
        }
    }
    Ok(())
}

fn set_current(
    agent: &Agent,
    object_id: u64,
    request: AsyncGeneratorRequest,
) -> Result<(), JsError> {
    let state = agent
        .roots
        .async_generators
        .borrow()
        .get(&object_id)
        .cloned()
        .ok_or_else(|| JsError::new(ErrorKind::TypeError, "not an async generator".into()))?;
    state.borrow_mut().current = Some(request);
    Ok(())
}

fn take_current(agent: &Agent, object_id: u64) -> Result<Option<AsyncGeneratorRequest>, JsError> {
    let state = agent
        .roots
        .async_generators
        .borrow()
        .get(&object_id)
        .cloned()
        .ok_or_else(|| JsError::new(ErrorKind::TypeError, "not an async generator".into()))?;
    Ok(state.borrow_mut().current.take())
}

fn save_context(agent: &Agent, object_id: u64, context: ExecutionContext) -> Result<(), JsError> {
    let state = agent
        .roots
        .async_generators
        .borrow()
        .get(&object_id)
        .cloned()
        .ok_or_else(|| JsError::new(ErrorKind::TypeError, "not an async generator".into()))?;
    state.borrow_mut().context = Some(context);
    Ok(())
}

/// AsyncGeneratorEnqueue (spec 27.9.3.4): append the request. The prototype
/// methods decide whether the generator is resumed.
fn push_request(
    agent: &Agent,
    object_id: u64,
    request: AsyncGeneratorRequest,
) -> Result<(), JsError> {
    let state = agent
        .roots
        .async_generators
        .borrow()
        .get(&object_id)
        .cloned()
        .ok_or_else(|| JsError::new(ErrorKind::TypeError, "not an async generator".into()))?;
    state.borrow_mut().queue.push_back(request);
    Ok(())
}

fn pop_front(
    agent: &Agent,
    object_id: u64,
) -> Result<Option<(AsyncGeneratorRequest, Resume)>, JsError> {
    let state = agent
        .roots
        .async_generators
        .borrow()
        .get(&object_id)
        .cloned()
        .ok_or_else(|| JsError::new(ErrorKind::TypeError, "not an async generator".into()))?;
    let mut state = state.borrow_mut();
    let Some(request) = state.queue.pop_front() else {
        return Ok(None);
    };
    let completion = request.completion.clone();
    Ok(Some((request, completion)))
}

/// %AsyncGeneratorPrototype%.next (spec 27.9.1.2): the capability is created
/// before the `this` check, so a bad generator rejects the promise instead of
/// throwing synchronously.
fn async_generator_next(agent: &mut Agent, this: &Value, args: &[Value]) -> Result<Value, JsError> {
    let capability = new_capability(agent)?;
    // The capability is only a Rust local until the request takes ownership; the
    // `validate`/`state`/result-building calls below allocate.
    let mut roots = crux::heap::RootScope::new();
    roots.root(&capability);
    let promise = capability.promise;
    let object_id = match validate(agent, this) {
        Ok(id) => id,
        Err(error) => {
            // spec 27.9.1.2 step 4: IfAbruptRejectPromise.
            let rejection = crate::promise::error_value(agent, &error);
            crate::function::call(agent, &capability.reject, Value::Undefined, &[rejection])?;
            return Ok(promise);
        }
    };
    let flag = state(agent, object_id)?;
    if flag == AsyncGeneratorFlag::Completed {
        // spec 27.9.1.2 steps 6-7: a completed generator resolves with
        // { value: undefined, done: true } without enqueueing.
        let result = iterator_result(agent, Value::Undefined, true)?;
        crate::function::call(agent, &capability.resolve, Value::Undefined, &[result])?;
        return Ok(promise);
    }
    push_request(
        agent,
        object_id,
        AsyncGeneratorRequest {
            completion: Resume::Normal(args.first().cloned().unwrap_or(Value::Undefined)),
            capability,
        },
    )?;
    if matches!(
        flag,
        AsyncGeneratorFlag::SuspendedStart | AsyncGeneratorFlag::SuspendedYield
    ) {
        async_generator_resume_next(agent, object_id)?;
    }
    Ok(promise)
}

/// %AsyncGeneratorPrototype%.return (spec 27.9.1.3).
fn async_generator_return(
    agent: &mut Agent,
    this: &Value,
    args: &[Value],
) -> Result<Value, JsError> {
    let capability = new_capability(agent)?;
    let mut roots = crux::heap::RootScope::new();
    roots.root(&capability);
    let promise = capability.promise;
    let object_id = match validate(agent, this) {
        Ok(id) => id,
        Err(error) => {
            let rejection = crate::promise::error_value(agent, &error);
            crate::function::call(agent, &capability.reject, Value::Undefined, &[rejection])?;
            return Ok(promise);
        }
    };
    let value = args.first().cloned().unwrap_or(Value::Undefined);
    let flag = state(agent, object_id)?;
    push_request(
        agent,
        object_id,
        AsyncGeneratorRequest {
            completion: Resume::Return(value),
            capability,
        },
    )?;
    if matches!(
        flag,
        AsyncGeneratorFlag::SuspendedStart | AsyncGeneratorFlag::Completed
    ) {
        // spec 27.9.1.3 steps 8-9: the generator never resumes; the return
        // value is awaited and the request completed from the continuation.
        let request = pop_front(agent, object_id)?.map(|(request, _)| request);
        if let Some(request) = request {
            set_current(agent, object_id, request)?;
        }
        set_flag(agent, object_id, AsyncGeneratorFlag::AwaitingReturn)?;
        await_return(agent, object_id, value)?;
    } else if flag == AsyncGeneratorFlag::SuspendedYield {
        async_generator_resume_next(agent, object_id)?;
    }
    Ok(promise)
}

/// %AsyncGeneratorPrototype%.throw (spec 27.9.1.4): throw values are never
/// unwrapped (the fixtures reject with the exception itself).
fn async_generator_throw(
    agent: &mut Agent,
    this: &Value,
    args: &[Value],
) -> Result<Value, JsError> {
    let capability = new_capability(agent)?;
    let mut roots = crux::heap::RootScope::new();
    roots.root(&capability);
    let promise = capability.promise;
    let object_id = match validate(agent, this) {
        Ok(id) => id,
        Err(error) => {
            let rejection = crate::promise::error_value(agent, &error);
            crate::function::call(agent, &capability.reject, Value::Undefined, &[rejection])?;
            return Ok(promise);
        }
    };
    let value = args.first().cloned().unwrap_or(Value::Undefined);
    let flag = state(agent, object_id)?;
    if flag == AsyncGeneratorFlag::SuspendedStart {
        set_flag(agent, object_id, AsyncGeneratorFlag::Completed)?;
    }
    if state(agent, object_id)? == AsyncGeneratorFlag::Completed {
        // spec 27.9.1.4 steps 7-8: completed generators reject directly.
        crate::function::call(agent, &capability.reject, Value::Undefined, &[value])?;
        return Ok(promise);
    }
    push_request(
        agent,
        object_id,
        AsyncGeneratorRequest {
            completion: Resume::Throw(value),
            capability,
        },
    )?;
    if flag == AsyncGeneratorFlag::SuspendedYield {
        async_generator_resume_next(agent, object_id)?;
    }
    Ok(promise)
}

/// AsyncGeneratorResumeNext (spec 27.9.3.6): while the generator is idle,
/// run the next queued request; once the body has completed, resolve the
/// remaining requests without resuming (spec 27.9.3.10 drain).
fn async_generator_resume_next(agent: &mut Agent, object_id: u64) -> Result<(), JsError> {
    loop {
        let flag = state(agent, object_id)?;
        match flag {
            AsyncGeneratorFlag::Executing | AsyncGeneratorFlag::AwaitingReturn => {
                return Ok(());
            }
            AsyncGeneratorFlag::Completed => {
                let Some((request, completion)) = pop_front(agent, object_id)? else {
                    return Ok(());
                };
                match completion {
                    Resume::Return(value) => {
                        // spec 27.9.3.10: a queued return sets awaiting-return
                        // and awaits the value (AsyncGeneratorAwaitReturn).
                        set_flag(agent, object_id, AsyncGeneratorFlag::AwaitingReturn)?;
                        set_current(agent, object_id, request)?;
                        await_return(agent, object_id, value)?;
                        return Ok(());
                    }
                    Resume::Throw(value) => {
                        complete_step(agent, &request, Completion::Throw(value), true)?;
                    }
                    Resume::Normal(_) => {
                        complete_step(agent, &request, Completion::Normal(Value::Undefined), true)?;
                    }
                }
            }
            AsyncGeneratorFlag::SuspendedStart | AsyncGeneratorFlag::SuspendedYield => {
                let was_start = flag == AsyncGeneratorFlag::SuspendedStart;
                let Some((request, completion)) = pop_front(agent, object_id)? else {
                    return Ok(());
                };
                set_current(agent, object_id, request.clone())?;
                set_flag(agent, object_id, AsyncGeneratorFlag::Executing)?;
                match completion {
                    // A suspended-start generator closes without resuming
                    // (spec 27.9.1.4 steps 6-7 handle this before enqueueing,
                    // so these branches are defensive).
                    Resume::Return(value) if was_start => {
                        set_flag(agent, object_id, AsyncGeneratorFlag::Completed)?;
                        complete_step(agent, &request, Completion::Normal(value), true)?;
                    }
                    Resume::Throw(value) if was_start => {
                        set_flag(agent, object_id, AsyncGeneratorFlag::Completed)?;
                        complete_step(agent, &request, Completion::Throw(value), true)?;
                    }
                    Resume::Normal(value) => {
                        let outcome = if was_start {
                            start_body(agent, object_id)
                        } else {
                            resume_body(agent, object_id, Resume::Normal(value))
                        };
                        drive(agent, object_id, outcome)?;
                    }
                    Resume::Return(value) => {
                        // AsyncGeneratorUnwrapYieldResumption (spec
                        // 27.9.3.7): a return resumption awaits its value
                        // before the body sees it.
                        resume_with_return(agent, object_id, value)?;
                    }
                    Resume::Throw(value) => {
                        let outcome = resume_body(agent, object_id, Resume::Throw(value));
                        drive(agent, object_id, outcome)?;
                    }
                }
            }
        }
    }
}

/// The tail of a drive: save the suspension (awaiting the yield value or a
/// body await) or settle the current request when the body completes, then
/// keep processing the queue.
fn drive(
    agent: &mut Agent,
    object_id: u64,
    outcome: Result<VmOutcome, JsError>,
) -> Result<(), JsError> {
    let outcome = match outcome {
        Ok(outcome) => outcome,
        Err(error) => {
            agent.roots.execution_context_stack.pop();
            let request = take_current(agent, object_id)?;
            set_flag(agent, object_id, AsyncGeneratorFlag::Completed)?;
            // The request left the traced state, so it (and its capability's
            // promise) is reachable only from this frame; `error_value` builds
            // the TypeError object and allocates before `complete_step` roots
            // it, which would sweep the promise and make the reject call write
            // into a recycled cell (heap corruption).
            let mut roots = crux::heap::RootScope::new();
            if let Some(request) = &request {
                roots.root(request);
            }
            if let Some(request) = request {
                let rejection = crate::promise::error_value(agent, &error);
                complete_step(agent, &request, Completion::Throw(rejection), true)?;
            }
            return async_generator_resume_next(agent, object_id);
        }
    };
    match outcome {
        // `run_inner`'s driver consumes tail calls internally; an escaped one
        // is an internal invariant violation.
        VmOutcome::TailCall(_) => Err(JsError::new(
            ErrorKind::TypeError,
            "tail call escaped the async-generator driver".into(),
        )),
        // `run_inner`'s driver performs a withdrawn call before the body can
        // complete; an escaped one is an internal invariant violation.
        VmOutcome::Call => Err(JsError::new(
            ErrorKind::TypeError,
            "withdrawn call escaped the async-generator driver".into(),
        )),
        VmOutcome::Paused(_) => Err(crate::ir::pause_without_run()),
        VmOutcome::Suspended(Suspension::Yield {
            value,
            delegate: true,
        }) => {
            // A delegated `yield`: the value came from the inner iterator's
            // already-awaited result, so AsyncGeneratorYield completes the
            // current request with it directly — it is not awaited again
            // (spec 15.5.5 normal case: AsyncGeneratorYield(IteratorValue)).
            let context =
                agent.roots.execution_context_stack.pop().ok_or_else(|| {
                    JsError::new(ErrorKind::TypeError, "no context to pop".into())
                })?;
            save_context(agent, object_id, context)?;
            resume_from_yield(agent, object_id, value)?;
            Ok(())
        }
        VmOutcome::Suspended(Suspension::Yield { value, .. }) => {
            let context =
                agent.roots.execution_context_stack.pop().ok_or_else(|| {
                    JsError::new(ErrorKind::TypeError, "no context to pop".into())
                })?;
            save_context(agent, object_id, context)?;
            // spec 27.8.3.7: `yield arg` awaits arg first, so the value
            // reaches AsyncGeneratorYield unwrapped. The state stays
            // executing while that await is pending, so queued requests wait.
            attach_await(agent, object_id, value, AwaitKind::Yield)?;
            Ok(())
        }
        VmOutcome::Suspended(Suspension::Await(value)) => {
            let context =
                agent.roots.execution_context_stack.pop().ok_or_else(|| {
                    JsError::new(ErrorKind::TypeError, "no context to pop".into())
                })?;
            save_context(agent, object_id, context)?;
            attach_await(agent, object_id, value, AwaitKind::Body)?;
            Ok(())
        }
        VmOutcome::Suspended(Suspension::AwaitReturn(value)) => {
            // The `yield*` delegation has no `return` method: the received
            // value is awaited and the body is resumed with a return
            // completion of it (spec 15.5.5 return case step b).
            let context =
                agent.roots.execution_context_stack.pop().ok_or_else(|| {
                    JsError::new(ErrorKind::TypeError, "no context to pop".into())
                })?;
            save_context(agent, object_id, context)?;
            attach_await(agent, object_id, value, AwaitKind::ReturnResume)?;
            Ok(())
        }
        VmOutcome::Completed(completion) => {
            agent.roots.execution_context_stack.pop();
            // spec 27.6.3.2 steps 6-7: normal and empty completions become
            // undefined; a return completion keeps its value.
            let completion = match completion {
                Completion::Normal(_) | Completion::Empty => Completion::Normal(Value::Undefined),
                other => other,
            };
            // spec 9.4.3: the body's `using` resources are disposed when the
            // body completes; async-dispose hints suspend through the job
            // queue, so `complete_current_request` runs from the driver once
            // the disposals settle.
            let body_env = agent
                .roots
                .async_generators
                .borrow()
                .get(&object_id)
                .cloned()
                .ok_or_else(|| JsError::new(ErrorKind::TypeError, "not an async generator".into()))?
                .borrow()
                .body_env;
            let resources = match body_env {
                Some(env) => env.drain_disposable_resources(),
                None => Vec::new(),
            };
            if resources
                .iter()
                .any(|resource| !resource.method.is_undefined())
            {
                crate::builtins::disposable::dispose_async_body_resources(
                    agent,
                    resources,
                    completion,
                    crate::builtins::disposable::AsyncBodySettlement::Generator { object_id },
                )?;
            } else {
                complete_current_request(agent, object_id, completion)?;
            }
            Ok(())
        }
    }
}

/// Complete the current request with a body completion (spec 27.6.3.2 steps
/// 6-7): mark the generator completed, settle the current request, then drain
/// the queue. Called directly on completion or by the async-body disposal
/// driver after the awaited disposals settle.
pub fn complete_current_request(
    agent: &mut Agent,
    object_id: u64,
    completion: Completion,
) -> Result<(), JsError> {
    let request = take_current(agent, object_id)?;
    set_flag(agent, object_id, AsyncGeneratorFlag::Completed)?;
    if let Some(request) = request {
        complete_step(agent, &request, completion, true)?;
    }
    async_generator_resume_next(agent, object_id)
}

/// AsyncGeneratorStart (spec 27.6.1.4): push the context instantiated at
/// call time and run the VM against its environment. Only normal completions
/// reach here (throw/return on suspendedStart close the generator without
/// resuming).
fn start_body(agent: &mut Agent, object_id: u64) -> Result<VmOutcome, JsError> {
    let (context, body_env) = {
        let state = agent
            .roots
            .async_generators
            .borrow()
            .get(&object_id)
            .cloned()
            .ok_or_else(|| JsError::new(ErrorKind::TypeError, "not an async generator".into()))?;
        let mut state = state.borrow_mut();
        (
            state
                .context
                .take()
                .ok_or_else(|| JsError::new(ErrorKind::TypeError, "no saved context".into()))?,
            state.body_env.ok_or_else(|| {
                JsError::new(ErrorKind::TypeError, "no instantiated environment".into())
            })?,
        )
    };
    let function_value = context
        .function
        .ok_or_else(|| JsError::new(ErrorKind::TypeError, "no function in context".into()))?;
    let ValueKind::Function(function_handle) = function_value.kind() else {
        return Err(JsError::new(ErrorKind::TypeError, "not a function".into()));
    };
    let function_id = function_handle.id();
    let data = agent
        .ecma_function(&function_id)
        .as_deref()
        .cloned()
        .ok_or_else(|| JsError::new(ErrorKind::TypeError, "body not registered".into()))?;
    let body = data.ir.clone().ok_or_else(|| {
        JsError::new(
            ErrorKind::TypeError,
            "async generator body was not compiled".into(),
        )
    })?;
    agent.roots.execution_context_stack.push(context);
    let mut vm = agent.take_vm(body_env, data.strict);
    let outcome = match vm.start(agent, &body) {
        Ok(outcome) => outcome,
        Err(error) => {
            // The context stays pushed for `drive`'s error arm (which pops it
            // and completes the generator); the VM can never resume, so hand
            // it back now instead of dropping its reservation.
            agent.return_vm(vm);
            return Err(error);
        }
    };
    let state = agent
        .roots
        .async_generators
        .borrow()
        .get(&object_id)
        .cloned()
        .ok_or_else(|| JsError::new(ErrorKind::TypeError, "not an async generator".into()))?;
    let mut state = state.borrow_mut();
    state.vm = Some(vm);
    state.body = Some(body);
    Ok(outcome)
}

/// Resume a suspended async generator (spec 27.6.3.2): re-push the saved
/// context and drive the VM. The VM is taken out of the state while it runs
/// so re-entrant requests can still reach the queue.
fn resume_body(
    agent: &mut Agent,
    object_id: u64,
    completion: Resume,
) -> Result<VmOutcome, JsError> {
    let (context, body, suspended_at_delegate, mut vm) = {
        let state = agent
            .roots
            .async_generators
            .borrow()
            .get(&object_id)
            .cloned()
            .ok_or_else(|| JsError::new(ErrorKind::TypeError, "not an async generator".into()))?;
        let mut state = state.borrow_mut();
        let vm = state
            .vm
            .take()
            .ok_or_else(|| JsError::new(ErrorKind::TypeError, "no suspended VM".into()))?;
        let suspended_at_delegate = vm
            .activation
            .ip
            .checked_sub(1)
            .and_then(|ip| state.body.as_ref().and_then(|body| body.steps.get(ip)))
            .is_some_and(|step| matches!(step, crate::ir::Step::Yield { delegate: true }));
        (
            state
                .context
                .take()
                .ok_or_else(|| JsError::new(ErrorKind::TypeError, "no saved context".into()))?,
            state
                .body
                .clone()
                .ok_or_else(|| JsError::new(ErrorKind::TypeError, "no saved body".into()))?,
            suspended_at_delegate,
            vm,
        )
    };
    agent.roots.execution_context_stack.push(context);
    let outcome = match completion {
        Resume::Throw(_) | Resume::Return(_) if !suspended_at_delegate => {
            vm.run_abrupt(agent, &body, completion)
        }
        _ => vm.run(agent, &body, completion),
    };
    let state = agent
        .roots
        .async_generators
        .borrow()
        .get(&object_id)
        .cloned()
        .ok_or_else(|| JsError::new(ErrorKind::TypeError, "not an async generator".into()))?;
    state.borrow_mut().vm = Some(vm);
    outcome
}

/// Attach the Await reactions for a body `await`, a `yield` value, or a
/// `return()` value (spec 27.6.3.6 / 27.9.3.7 / 27.9.3.9): the continuation
/// resumes the VM or completes the queued request.
fn attach_await(
    agent: &mut Agent,
    object_id: u64,
    value: Value,
    kind: AwaitKind,
) -> Result<(), JsError> {
    let promise_ctor = agent
        .current_realm()?
        .intrinsics
        .get("%Promise%")
        .unwrap_or(Value::Undefined);
    let promise = promise_resolve(agent, &promise_ctor, value)?;
    // The resume handlers are built below (each allocates), and the promise is
    // reachable only from this frame until the reactions store it.
    let mut roots = crux::heap::RootScope::new();
    roots.root_value(promise);
    // The fulfill/reject resume handlers are created once per generator and
    // reused for every await; an await only changes `await_kind`, so it mints
    // no new builtin closures (the churn a plain async function already avoids
    // by caching its own resume pair).
    let state = agent
        .roots
        .async_generators
        .borrow()
        .get(&object_id)
        .cloned()
        .ok_or_else(|| JsError::new(ErrorKind::TypeError, "not an async generator".into()))?;
    let (ok, err) = {
        let cached = {
            let mut state = state.borrow_mut();
            state.await_kind = kind;
            (state.resume_ok, state.resume_err)
        };
        match cached {
            (Some(ok), Some(err)) => (ok, err),
            _ => {
                let ok = make_await_handler(agent, object_id, false)?;
                // Building the reject handler allocates before either is stored
                // on the state; the first is otherwise only a Rust local.
                roots.root_value(ok);
                let err = make_await_handler(agent, object_id, true)?;
                let mut state = state.borrow_mut();
                state.resume_ok = Some(ok);
                state.resume_err = Some(err);
                (ok, err)
            }
        }
    };
    perform_promise_then(agent, &promise, Some(ok), None, None)?;
    perform_promise_then(agent, &promise, None, Some(err), None)?;
    Ok(())
}

/// One await-resume closure, registered in `async_generator_awaits` by id.
fn make_await_handler(
    agent: &mut Agent,
    object_id: u64,
    is_reject: bool,
) -> Result<Value, JsError> {
    let closure = Function::create_builtin(
        Some(JsString::from_utf8("")),
        1,
        Box::new(|_, _, _| {
            Err(JsError::new(
                ErrorKind::TypeError,
                "async generator await handler must be called through the agent".into(),
            ))
        }),
        None,
        None,
    )?;
    agent.roots.async_generator_awaits.borrow_mut().insert(
        closure.id(),
        Rc::new(AsyncGeneratorAwaitEntry {
            object_id,
            is_reject,
        }),
    );
    Ok(Value::Function(closure))
}

/// Dispatch an await-resume closure by identity.
pub fn dispatch_await(
    agent: &mut Agent,
    callee: &Value,
    args: &[Value],
) -> Option<Result<Value, JsError>> {
    let ValueKind::Function(function) = callee.kind() else {
        return None;
    };
    let entry = agent
        .roots
        .async_generator_awaits
        .borrow()
        .get(&function.id())
        .cloned()?;
    // The pair is reused across awaits, so the continuation kind lives on the
    // state (exactly one await is pending at a time).
    let kind = agent
        .roots
        .async_generators
        .borrow()
        .get(&entry.object_id)
        .cloned()
        .map(|state| state.borrow().await_kind)?;
    Some(resume_from_await(agent, entry, kind, args))
}

/// The await continuation: dispatch by what the await was for.
fn resume_from_await(
    agent: &mut Agent,
    entry: Rc<AsyncGeneratorAwaitEntry>,
    kind: AwaitKind,
    args: &[Value],
) -> Result<Value, JsError> {
    let value = args.first().cloned().unwrap_or(Value::Undefined);
    // The awaited value drives the resumed body, running entirely from this
    // frame; nothing else roots it while the VM allocates its first box.
    let mut roots = crux::heap::RootScope::new();
    roots.root_value(value);
    match kind {
        AwaitKind::Body => {
            let completion = if entry.is_reject {
                Resume::Throw(value)
            } else {
                Resume::Normal(value)
            };
            let outcome = resume_body(agent, entry.object_id, completion);
            drive(agent, entry.object_id, outcome)?;
        }
        AwaitKind::Yield => {
            if entry.is_reject {
                // The awaited yield value rejected (spec 27.8.3.7: `yield`
                // awaits its value first); resume the body with the
                // rejection so a try/catch around the yield can observe it.
                let outcome = resume_body(agent, entry.object_id, Resume::Throw(value));
                drive(agent, entry.object_id, outcome)?;
            } else {
                resume_from_yield(agent, entry.object_id, value)?;
            }
        }
        AwaitKind::ReturnResume => {
            let completion = if entry.is_reject {
                Resume::Throw(value)
            } else {
                Resume::Return(value)
            };
            let outcome = resume_body(agent, entry.object_id, completion);
            drive(agent, entry.object_id, outcome)?;
        }
        AwaitKind::AwaitReturn => {
            let request = take_current(agent, entry.object_id)?;
            set_flag(agent, entry.object_id, AsyncGeneratorFlag::Completed)?;
            if let Some(request) = request {
                let completion = if entry.is_reject {
                    Completion::Throw(value)
                } else {
                    Completion::Normal(value)
                };
                complete_step(agent, &request, completion, true)?;
            }
            async_generator_resume_next(agent, entry.object_id)?;
        }
    }
    Ok(Value::Undefined)
}

/// AsyncGeneratorYield (spec 27.9.3.8), reached from the `yield`-await
/// continuation: complete the current request with the awaited value, then
/// either keep executing the body with the next queued request's completion
/// or suspend at the yield.
fn resume_from_yield(agent: &mut Agent, object_id: u64, value: Value) -> Result<(), JsError> {
    let request = take_current(agent, object_id)?;
    if let Some(request) = request {
        complete_step(agent, &request, Completion::Normal(value), false)?;
    }
    let Some((next, completion)) = pop_front(agent, object_id)? else {
        set_flag(agent, object_id, AsyncGeneratorFlag::SuspendedYield)?;
        return Ok(());
    };
    set_current(agent, object_id, next)?;
    match completion {
        Resume::Normal(value) => {
            let outcome = resume_body(agent, object_id, Resume::Normal(value));
            drive(agent, object_id, outcome)?;
        }
        Resume::Throw(value) => {
            let outcome = resume_body(agent, object_id, Resume::Throw(value));
            drive(agent, object_id, outcome)?;
        }
        Resume::Return(value) => {
            resume_with_return(agent, object_id, value)?;
        }
    }
    Ok(())
}

/// AsyncGeneratorUnwrapYieldResumption (spec 27.9.3.7): a `return()`
/// delivered into the suspended body first awaits its value, so a throwing
/// PromiseResolve (e.g. a broken promise) surfaces inside the body's
/// try/catch — including before a `yield*` delegation sees it (the
/// delegation then awaits it again when it has no `return` method).
fn resume_with_return(agent: &mut Agent, object_id: u64, value: Value) -> Result<(), JsError> {
    let promise_ctor = agent
        .current_realm()?
        .intrinsics
        .get("%Promise%")
        .unwrap_or(Value::Undefined);
    let promise = match promise_resolve(agent, &promise_ctor, value) {
        Ok(promise) => promise,
        Err(error) => {
            let rejection = crate::promise::error_value(agent, &error);
            let outcome = resume_body(agent, object_id, Resume::Throw(rejection));
            return drive(agent, object_id, outcome);
        }
    };
    attach_await(agent, object_id, promise, AwaitKind::ReturnResume)?;
    Ok(())
}

/// AsyncGeneratorAwaitReturn (spec 27.9.3.9): a `return()` on a
/// suspended-start or completed generator awaits the return value; a
/// throwing PromiseResolve rejects the request immediately.
fn await_return(agent: &mut Agent, object_id: u64, value: Value) -> Result<(), JsError> {
    let promise_ctor = agent
        .current_realm()?
        .intrinsics
        .get("%Promise%")
        .unwrap_or(Value::Undefined);
    let promise = match promise_resolve(agent, &promise_ctor, value) {
        Ok(promise) => promise,
        Err(error) => {
            let request = take_current(agent, object_id)?;
            set_flag(agent, object_id, AsyncGeneratorFlag::Completed)?;
            // As in `drive`: the taken request is unrooted and `error_value`
            // allocates before `complete_step` roots it.
            let mut roots = crux::heap::RootScope::new();
            if let Some(request) = &request {
                roots.root(request);
            }
            if let Some(request) = request {
                let rejection = crate::promise::error_value(agent, &error);
                complete_step(agent, &request, Completion::Throw(rejection), true)?;
            }
            return async_generator_resume_next(agent, object_id);
        }
    };
    attach_await(agent, object_id, promise, AwaitKind::AwaitReturn)?;
    Ok(())
}

/// AsyncGeneratorCompleteStep (spec 27.9.3.5): resolve the request's
/// capability with `{ value, done }` or reject it with a throw completion's
/// value. Values are not promise-unwrapped here: a `yield`'s value was
/// already awaited before AsyncGeneratorYield ran.
fn complete_step(
    agent: &mut Agent,
    request: &AsyncGeneratorRequest,
    completion: Completion,
    done: bool,
) -> Result<(), JsError> {
    // The request has been taken out of the generator state, so its capability
    // is reachable only from this Rust argument. Building the iteration result
    // and the general call both allocate.
    let mut roots = crux::heap::RootScope::new();
    roots.root(request);
    match completion {
        Completion::Throw(value) => {
            crate::function::call(
                agent,
                &request.capability.reject,
                Value::Undefined,
                &[value],
            )?;
        }
        Completion::Normal(value) | Completion::Return(value) => {
            let result = iterator_result(agent, value, done)?;
            crate::function::call(
                agent,
                &request.capability.resolve,
                Value::Undefined,
                &[result],
            )?;
        }
        Completion::Empty => {
            let result = iterator_result(agent, Value::Undefined, done)?;
            crate::function::call(
                agent,
                &request.capability.resolve,
                Value::Undefined,
                &[result],
            )?;
        }
        Completion::Break { .. } | Completion::Continue { .. } => {
            let error = JsError::new(
                ErrorKind::SyntaxError,
                "Illegal control flow in an async generator body".into(),
            );
            let rejection = crate::promise::error_value(agent, &error);
            crate::function::call(
                agent,
                &request.capability.reject,
                Value::Undefined,
                &[rejection],
            )?;
        }
    }
    Ok(())
}

/// CreateIterResultObject (spec 8.4.11): `{ value, done }` with
/// %Object.prototype% as the prototype.
fn iterator_result(agent: &Agent, value: Value, done: bool) -> Result<Value, JsError> {
    crate::context::create_iter_result_object(agent, value, done).map(Value::Object)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::Agent;

    /// Evaluate a script whose final expression is a promise, drain the job
    /// queue, and return the promise's settled value (or the rejection).
    fn settle(source: &str) -> Result<Value, JsError> {
        let mut agent = Agent::new();
        agent.initialize_host_defined_realm()?;
        let value = agent.run_script(source)?;
        agent.run_jobs()?;
        let ValueKind::Object(obj) = value.kind() else {
            return Ok(value);
        };
        let Some(data) = agent.promise_data(&obj) else {
            return Ok(value);
        };
        match &data.borrow().state {
            crate::promise::PromiseState::Fulfilled(v) => Ok(*v),
            crate::promise::PromiseState::Rejected(v) => Ok(*v),
            _ => Err(JsError::new(
                ErrorKind::TypeError,
                "promise not settled".into(),
            )),
        }
    }

    fn str(value: &str) -> Value {
        Value::String(Handle::new(JsString::from_utf8(value)))
    }

    /// `(pool length, await-handler entries, whether any state still holds a Vm)`
    /// after running and draining `source`.
    fn pool_stats(source: &str) -> (usize, usize, bool) {
        let mut agent = Agent::new();
        agent.initialize_host_defined_realm().unwrap();
        agent.run_script(source).unwrap();
        agent.run_jobs().unwrap();
        let pool = agent.roots.vm_pool.borrow().len();
        let awaits = agent.roots.async_generator_awaits.borrow().len();
        let held = agent
            .roots
            .async_generators
            .borrow()
            .values()
            .any(|state| state.borrow().vm.is_some());
        (pool, awaits, held)
    }

    #[test]
    fn async_generator_vms_return_to_the_pool_on_completion() {
        let baseline = pool_stats("1").0;
        let complete = pool_stats(concat!(
            "(async function () {",
            "  for (var i = 0; i < 16; i++) {",
            "    async function* g() { yield 1; }",
            "    const it = g();",
            "    await it.next();",
            "    await it.next();",
            "  }",
            "})()"
        ));
        assert_eq!(
            complete.0,
            baseline + 2,
            "a completed async generator did not return its Vm"
        );
        assert_eq!(complete.1, 0, "async generator await handlers leaked");
        assert!(!complete.2, "a completed generator still holds a Vm");
        let abrupt = pool_stats(concat!(
            "(async function () {",
            "  for (var i = 0; i < 16; i++) {",
            "    async function* g() { yield 1; yield 2; }",
            "    const it = g();",
            "    await it.next();",
            "    await it.return(9);",
            "  }",
            "})()"
        ));
        assert_eq!(
            abrupt.0,
            baseline + 2,
            "an abruptly returned async generator did not return its Vm"
        );
        assert_eq!(abrupt.1, 0, "async generator await handlers leaked");
        assert!(!abrupt.2, "a returned generator still holds a Vm");
    }

    #[test]
    fn async_generator_yields_iteration_results() {
        assert_eq!(
            settle(concat!(
                "(async function () {",
                "  async function* g() { yield 1; yield 2; }",
                "  const it = g();",
                "  const a = await it.next();",
                "  const b = await it.next();",
                "  const c = await it.next();",
                "  return JSON.stringify([a.value, a.done, b.value, b.done, c.value, c.done]);",
                "})()"
            ))
            .unwrap(),
            str("[1,false,2,false,null,true]")
        );
    }

    #[test]
    fn async_generator_awaits_inside_the_body() {
        assert_eq!(
            settle(concat!(
                "(async function () {",
                "  async function* g() { const x = await Promise.resolve(10); yield x; }",
                "  const it = g();",
                "  const a = await it.next();",
                "  return JSON.stringify([a.value, a.done]);",
                "})()"
            ))
            .unwrap(),
            str("[10,false]")
        );
    }

    #[test]
    fn async_generator_return_completes_and_closes() {
        assert_eq!(
            settle(concat!(
                "(async function () {",
                "  async function* g() { yield 1; yield 2; }",
                "  const it = g();",
                "  await it.next();",
                "  const r = await it.return(99);",
                "  const n = await it.next();",
                "  return JSON.stringify([r.value, r.done, n.done]);",
                "})()"
            ))
            .unwrap(),
            str("[99,true,true]")
        );
    }

    #[test]
    fn async_generator_throw_reaches_the_body() {
        assert_eq!(
            settle(concat!(
                "(async function () {",
                "  async function* g() { try { yield 1; } catch (e) { return 'caught:' + e; } }",
                "  const it = g();",
                "  await it.next();",
                "  const r = await it.throw('boom');",
                "  return JSON.stringify([r.value, r.done]);",
                "})()"
            ))
            .unwrap(),
            str("[\"caught:boom\",true]")
        );
    }

    #[test]
    fn async_generator_finally_runs_on_return() {
        assert_eq!(
            settle(concat!(
                "(async function () {",
                "  var marker = '';",
                "  async function* g() { try { yield 1; } finally { marker = 'cleaned'; } }",
                "  const it = g();",
                "  await it.next();",
                "  await it.return(7);",
                "  return marker;",
                "})()"
            ))
            .unwrap(),
            str("cleaned")
        );
    }

    #[test]
    fn async_generator_unwraps_thenable_yields() {
        assert_eq!(
            settle(concat!(
                "(async function () {",
                "  async function* g() { yield Promise.resolve(5); }",
                "  const it = g();",
                "  const a = await it.next();",
                "  return a.value;",
                "})()"
            ))
            .unwrap(),
            Value::Number(5.0)
        );
    }

    #[test]
    fn async_generator_function_constructor_creates_working_generators() {
        assert_eq!(
            settle(concat!(
                "(async function () {",
                "  const AsyncGeneratorFunction = Object.getPrototypeOf(async function* () {}).constructor;",
                "  const g = AsyncGeneratorFunction('n', 'for (let i = 0; i < n; i++) yield i * 2');",
                "  const it = g(3);",
                "  const a = await it.next();",
                "  const b = await it.next();",
                "  return a.value + b.value;",
                "})()"
            ))
            .unwrap(),
            Value::Number(2.0)
        );
    }

    #[test]
    fn async_generator_yield_star_delegates() {
        assert_eq!(
            settle(concat!(
                "(async function () {",
                "  async function* inner() { yield 1; yield 2; }",
                "  async function* outer() { yield* inner(); }",
                "  const it = outer();",
                "  const a = await it.next();",
                "  const b = await it.next();",
                "  return a.value + b.value;",
                "})()"
            ))
            .unwrap(),
            Value::Number(3.0)
        );
    }
}
