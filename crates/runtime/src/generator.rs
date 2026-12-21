//! Generator objects (spec 27.4): GeneratorStart/Resume/Yield/Validate plus
//! the `%Generator.prototype%` methods, driving the resumable-function IR.

use std::cell::RefCell;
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
use crate::realm::Realm;

const GENERATOR_PROTO: &str = "%Generator.prototype%";
const NEXT: &str = "next";
const RETURN: &str = "return";
const THROW: &str = "throw";

/// [[GeneratorState]] (spec 27.4.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GeneratorFlag {
    SuspendedStart,
    SuspendedYield,
    Executing,
    Completed,
}

/// The agent-side generator record: the [[GeneratorState]] and the resumable
/// VM plus its execution context.
#[derive(Debug)]
pub struct GeneratorState {
    pub flag: GeneratorFlag,
    /// The address of the generator object this state belongs to. The object
    /// is not otherwise referenced from here, so the state outlives it; the
    /// collection's swept-address list is compared against this to drop the
    /// state once the object is gone (see `Agent::reap_dead_generators`).
    pub object_addr: usize,
    pub vm: Option<Box<Vm>>,
    pub body: Option<Rc<CompiledBody>>,
    pub context: Option<ExecutionContext>,
    pub function: Value,
    pub realm: Handle<Realm>,
    /// The post-instantiation environment: parameters are bound (and errors
    /// surface) when the generator is *called* (spec EvaluateGeneratorBody
    /// step 1), and the VM runs against this environment on the first
    /// `next()`.
    pub body_env: Option<EnvRef>,
    /// Cut 58: the OrdinaryCallBindThis result (see `call_generator`).
    pub this_value: Value,
}

impl Trace for GeneratorState {
    fn trace(&self, visit: &mut dyn FnMut(GcAny)) {
        if let Some(vm) = &self.vm {
            vm.trace(visit);
        }
        self.context.trace(visit);
        self.function.trace(visit);
        self.realm.trace(visit);
        self.body_env.trace(visit);
        self.this_value.trace(visit);
        // The compiled body's steps embed literal `Value`s; while suspended
        // at a yield the body is no longer in the active-run stack, so the
        // state must root it (GC-2).
        self.body.trace(visit);
    }
}

pub fn install(realm: &Handle<Realm>) -> Result<(), JsError> {
    let object_proto = realm
        .intrinsics
        .get("%Object.prototype%")
        .and_then(|value| crate::context::as_object(&value));
    let proto = JsObject::ordinary_object_create(object_proto);
    let proto_value = Value::Object(proto);
    realm.intrinsics.define(GENERATOR_PROTO, proto_value);
    for (name, length) in [(NEXT, 1), (RETURN, 1), (THROW, 1)] {
        let method = Function::create_builtin(
            Some(JsString::from_utf8(name)),
            length,
            Box::new(|_, _, _| {
                Err(JsError::new(
                    ErrorKind::TypeError,
                    "generator prototype method must be called through the agent".into(),
                ))
            }),
            None,
            None,
        )?;
        // Registered as an intrinsic so a method of one realm called from
        // another dispatches with its own realm current.
        realm.intrinsics.define(
            &format!("%Generator.prototype.{name}%"),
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
    // %Generator.prototype% has NO own @@iterator: it inherits
    // %Iterator.prototype%[@@iterator] (which returns `this`), so a generator
    // is still its own iterator (spec 27.4.3; the own copy here was wrong and
    // failed `Object.getOwnPropertySymbols(%Generator.prototype%)`).
    // %Generator.prototype%[@@toStringTag] = "Generator" (spec 27.4.3.3).
    proto.define_property_key(
        &crux::property::PropertyKey::Symbol(crux::symbol::well_known("toStringTag")),
        &PropertyDescriptor {
            value: Some(Value::String(Handle::new(JsString::from_utf8("Generator")))),
            writable: Some(false),
            get: None,
            set: None,
            enumerable: Some(false),
            configurable: Some(true),
        },
    )?;
    Ok(())
}

/// The `%Generator.prototype%` methods a call is dispatched against, resolved
/// once and revalidated by the prototype's generation (any own-property change
/// to it bumps the generation, so a stale cache is never consulted). The
/// values are kept alive by the trace of `Agent::generator_methods` even if a
/// script later overwrites the prototype's own slots.
#[derive(Clone, Copy)]
pub struct GeneratorMethods {
    realm: crux::Handle<crate::realm::Realm>,
    proto: crux::Handle<JsObject>,
    generation: u32,
    next: Option<Value>,
    ret: Option<Value>,
    throw: Option<Value>,
}

impl crux::heap::Trace for GeneratorMethods {
    fn trace(&self, visit: &mut dyn FnMut(crux::heap::GcAny)) {
        self.realm.trace(visit);
        self.proto.trace(visit);
        self.next.trace(visit);
        self.ret.trace(visit);
        self.throw.trace(visit);
    }
}

/// The `%Generator.prototype%` methods, registered as native handlers by
/// `Intrinsics::define`.
///
/// `dispatch_call` below is a pure identity match on the intrinsic, so the
/// registration is exactly that dispatch reached one layer earlier: without
/// it a warm `g.next()` fails `fast_call_core`'s leaf gate, misses the
/// registered-handler probe, withdraws its call frame, and is then
/// re-dispatched through `call_inner` — an `%eval%` intrinsic hash, two
/// registry hashes and the pending-call round trip per `next()`. With the
/// handler registered the same call runs in place.
pub(crate) fn handler_for(name: &str) -> Option<crate::function::BuiltinHandler> {
    match name {
        "%Generator.prototype.next%" => Some(generator_next),
        "%Generator.prototype.return%" => Some(generator_return),
        "%Generator.prototype.throw%" => Some(generator_throw),
        _ => None,
    }
}

/// Dispatch `%Generator.prototype%` methods by identity.
pub fn dispatch_call(
    agent: &mut Agent,
    callee: &Value,
    this: &Value,
    args: &[Value],
) -> Option<Result<Value, JsError>> {
    let realm = agent.current_realm().ok()?;
    let methods = generator_methods(agent, realm)?;
    if methods.next.is_some_and(|method| method == *callee) {
        return Some(generator_next(agent, this, args));
    }
    if methods.ret.is_some_and(|method| method == *callee) {
        return Some(generator_return(agent, this, args));
    }
    if methods.throw.is_some_and(|method| method == *callee) {
        return Some(generator_throw(agent, this, args));
    }
    None
}

fn generator_methods(
    agent: &Agent,
    realm: crux::Handle<crate::realm::Realm>,
) -> Option<GeneratorMethods> {
    if let Some(cached) = agent.roots.generator_methods.get()
        && cached.realm.ptr_eq(realm)
        && cached.generation == cached.proto.generation.get()
    {
        return Some(cached);
    }
    let proto_value = realm.intrinsics.get(GENERATOR_PROTO)?;
    let ValueKind::Object(proto) = proto_value.kind() else {
        return None;
    };
    let methods = GeneratorMethods {
        realm,
        proto,
        generation: proto.generation.get(),
        next: proto.get(&JsString::from_utf8(NEXT)).ok(),
        ret: proto.get(&JsString::from_utf8(RETURN)).ok(),
        throw: proto.get(&JsString::from_utf8(THROW)).ok(),
    };
    agent.roots.generator_methods.set(Some(methods));
    Some(methods)
}

/// GeneratorFunctionCall: calling a generator function returns a fresh
/// generator object (the body does not run until the first `next()`).
/// GeneratorFunctionCall (spec 15.5.2 EvaluateGeneratorBody): parameters are
/// bound at call time — errors surface synchronously — and the generator
/// object captures the instantiated environment for the first `next()`.
pub fn call_generator(
    agent: &mut Agent,
    function: &Handle<Function>,
    this: Value,
    args: &[Value],
) -> Result<Value, JsError> {
    // Everything below runs across allocating calls (a fresh environment, the
    // declaration instantiation, `ordinary_object_create`). Under precise roots
    // the conservative stack scan is off, so the callee, the receiver and the
    // arguments held in Rust locals must be registered or a `--gc-stress`
    // collection sweeps them (the `Map -> JsObject` miss on `generator_loop`).
    let mut call_roots = crux::heap::RootScope::new();
    call_roots.root(function);
    call_roots.root_value(this);
    for arg in args {
        call_roots.root_value(*arg);
    }
    // Fetch the record with a scoped borrow: a `.cloned()` would copy the
    // whole `EcmaFunction` (name, source info, chains, class parts) on every
    // generator call. Only the slots this call reads are copied.
    let (
        environment,
        this_mode,
        strict,
        realm,
        private_environment,
        parse_text,
        params,
        body,
        is_async,
        ir,
    ) = {
        let data = agent.ecma_function(&function.id()).ok_or_else(|| {
            JsError::new(
                ErrorKind::TypeError,
                "Function body is not registered".into(),
            )
        })?;
        let ir = data.ir.clone();
        (
            data.environment,
            data.this_mode,
            data.strict,
            data.realm,
            data.private_environment,
            data.parse_text().cloned(),
            data.params.clone(),
            data.body.clone(),
            data.is_async,
            ir,
        )
    };
    let certified_body = ir.as_ref().is_some_and(|ir| ir.scope.is_some());
    let function_value = function.self_value();
    // A certified body fills its frame slots from the call arguments at the
    // first `next()` (`setup_certified_frame_from_stack`); the scope analysis
    // admits only simple identifier parameters (no defaults/rest), and its
    // layout covers `this`/`arguments`/`new.target`/`super` and Annex B
    // hoists, so the FunctionEnv and declaration instantiation cannot affect
    // it. The body runs against the capture context (or the closure
    // [[Environment]] itself), built here while the arguments are at hand.
    let (instantiated_context, runtime_env, bound_this) = if let Some(scope) =
        ir.as_ref().and_then(|ir| ir.scope.as_ref())
    {
        let capture = match scope.new_body_context(&environment, args)? {
            Some(capture) => capture,
            None => environment,
        };
        call_roots.root_box(capture);
        // Cut 58: capture the OrdinaryCallBindThis result only when the
        // body observes `this` — its frame fills the this slot from this
        // value at the first `next()`.
        let bound_this = if scope.this_slot.is_some() && this_mode != ThisMode::Lexical {
            // OrdinaryCallBindThis (spec 10.2.1): sloppy functions coerce
            // undefined/null to the global object and box primitives.
            let this = if this_mode == ThisMode::Sloppy {
                match this.kind() {
                    ValueKind::Undefined | ValueKind::Null => Value::Object(realm.global_object),
                    ValueKind::Object(_) | ValueKind::Function(_) => this,
                    _ => crate::context::to_object(agent, &this)?,
                }
            } else {
                this
            };
            Some(this)
        } else {
            None
        };
        let context = ExecutionContext {
            function: Some(function_value),
            realm,
            script_or_module: None,
            lexical_environment: capture,
            variable_environment: capture,
            private_environment: None,
            // The callee's own text, not the caller's: this body's spans
            // are offsets into the text it was parsed from, so a closure
            // created inside it resolves against that text (the caller's
            // stands in only when the body has none).
            source: parse_text.or_else(|| {
                agent
                    .running_context()
                    .ok()
                    .and_then(|context| context.source.clone())
            }),
            annex_b_hoistable: Default::default(),
            arguments_object: Default::default(),
            position: None,
        };
        call_roots.root(&context);
        (context, capture, bound_this)
    } else {
        let function_env = crate::env::new_function_environment(
            Some(environment),
            function_value,
            Value::Undefined,
            this_mode == ThisMode::Lexical,
        );
        let context = ExecutionContext {
            function: Some(function_value),
            realm,
            script_or_module: None,
            lexical_environment: function_env,
            variable_environment: function_env,
            private_environment,
            // The callee's own text, not the caller's: this body's spans
            // are offsets into the text it was parsed from, so a closure
            // created inside it resolves against that text (the caller's
            // stands in only when the body has none).
            source: parse_text.or_else(|| {
                agent
                    .running_context()
                    .ok()
                    .and_then(|context| context.source.clone())
            }),
            annex_b_hoistable: Default::default(),
            arguments_object: Default::default(),
            position: None,
        };
        agent.roots.execution_context_stack.push(context);
        // Cut 58: capture the OrdinaryCallBindThis result — the env path
        // binds it into the function environment the body reads.
        let bound_this = if this_mode != ThisMode::Lexical {
            // OrdinaryCallBindThis (spec 10.2.1): sloppy functions coerce
            // undefined/null to the global object and box primitives.
            let this = if this_mode == ThisMode::Sloppy {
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
            Some(this)
        } else {
            None
        };
        let instantiate = (|| -> Result<(), JsError> {
            if let Some(this) = bound_this {
                function_env.bind_this_value(this)?;
            }
            crate::function::function_declaration_instantiation(
                agent,
                &function_value,
                &params,
                &body,
                this_mode,
                strict,
                args,
                &function_env,
            )?;
            Ok(())
        })();
        if let Err(error) = instantiate {
            agent.roots.execution_context_stack.pop();
            return Err(error);
        }
        // The VM drives the body's lexical environment (the one
        // function_declaration_instantiation installed on the running
        // context), so body-level let/const bindings are reachable.
        let instantiated_context = agent
            .roots
            .execution_context_stack
            .last()
            .map(|context| context.clone())
            .ok_or_else(|| JsError::new(ErrorKind::TypeError, "no context to capture".into()))?;
        let body_env = instantiated_context.lexical_environment;
        agent.roots.execution_context_stack.pop();
        // The popped context leaves the execution stack, so nothing else
        // roots the instantiated environment until `GeneratorState` is
        // inserted below.
        call_roots.root(&instantiated_context);
        (instantiated_context, body_env, bound_this)
    };

    let proto_value = crate::context::get_property(
        agent,
        &Value::Function(*function),
        &JsString::from_utf8("prototype"),
        Value::Function(*function),
    )?;
    // GetPrototypeFromConstructor (spec 9.1.14): a non-object
    // `prototype` (e.g. `g.prototype = null`) falls back to the
    // function's realm's intrinsic generator prototype (the
    // cross-realm fixture asserts the creation realm's).
    let proto = match crate::context::as_object(&proto_value) {
        Some(proto) => proto,
        None => {
            let intrinsic = if is_async {
                "%AsyncGenerator.prototype%"
            } else {
                "%Generator.prototype%"
            };
            realm
                .intrinsics
                .get(intrinsic)
                .and_then(|value| crate::context::as_object(&value))
                .ok_or_else(|| {
                    JsError::new(ErrorKind::TypeError, format!("{intrinsic} is not defined"))
                })?
        }
    };
    // `proto_value` (the generator function's own `prototype`) is a Rust local
    // across `ordinary_object_create`, which allocates. Under precise roots a
    // `--gc-stress` collection inside it sweeps the prototype, and the new
    // object's canonical map is keyed by the recycled address — the
    // `Map -> JsObject` audit miss on `generator_loop`.
    let mut proto_roots = crux::heap::RootScope::new();
    proto_roots.root_value(proto_value);
    let object = JsObject::ordinary_object_create(Some(proto));
    let object_value = Value::Object(object);
    // A certified body's frame slots are filled from the call arguments at
    // the first `next()`, so carry them on the suspended VM's value stack
    // instead of an owned Vec. The env path bound its parameters at call time
    // and defers Vm creation.
    let vm = if certified_body {
        let mut vm = agent.take_vm(runtime_env, strict);
        vm.set_legacy_call_args(args);
        Some(vm)
    } else {
        None
    };
    agent.roots.generators.borrow_mut().insert(
        object.id(),
        Rc::new(RefCell::new(GeneratorState {
            flag: GeneratorFlag::SuspendedStart,
            object_addr: object.as_any().addr(),
            vm,
            body: None,
            context: Some(instantiated_context),
            function: Value::Function(*function),
            realm,
            body_env: Some(runtime_env),
            this_value: bound_this.unwrap_or(Value::Undefined),
        })),
    );
    Ok(object_value)
}

/// GeneratorResume for `next(value)` (spec 27.4.3.2).
fn generator_next(agent: &mut Agent, this: &Value, args: &[Value]) -> Result<Value, JsError> {
    let value = args.first().cloned().unwrap_or(Value::Undefined);
    generator_resume(agent, this, Resume::Normal(value))
}

/// GeneratorResumeAbrupt with a return completion (spec 27.4.3.3).
fn generator_return(agent: &mut Agent, this: &Value, args: &[Value]) -> Result<Value, JsError> {
    let value = args.first().cloned().unwrap_or(Value::Undefined);
    generator_resume_abrupt(agent, this, Resume::Return(value))
}

/// GeneratorResumeAbrupt with a throw completion (spec 27.4.3.4).
fn generator_throw(agent: &mut Agent, this: &Value, args: &[Value]) -> Result<Value, JsError> {
    let value = args.first().cloned().unwrap_or(Value::Undefined);
    generator_resume_abrupt(agent, this, Resume::Throw(value))
}

/// GeneratorResume (spec 27.4.3.2 steps 1-11) for a normal completion.
fn generator_resume(agent: &mut Agent, this: &Value, completion: Resume) -> Result<Value, JsError> {
    let ValueKind::Object(obj) = this.kind() else {
        return Err(JsError::new(
            ErrorKind::TypeError,
            "GeneratorResume called on a non-object".into(),
        ));
    };
    let state = agent
        .roots
        .generators
        .borrow()
        .get(&obj.id())
        .cloned()
        .ok_or_else(|| {
            JsError::new(
                ErrorKind::TypeError,
                "GeneratorResume called on a non-generator".into(),
            )
        })?;
    // A re-entrant `next()` during execution borrows the state mutably; the
    // spec's "already running" TypeError (27.4.3.2 step 4) must not panic.
    let flag = match state.try_borrow() {
        Ok(state) => state.flag,
        Err(_) => {
            return Err(JsError::new(
                ErrorKind::TypeError,
                "Generator is already running".into(),
            ));
        }
    };
    match flag {
        GeneratorFlag::Completed => iterator_result(agent, Value::Undefined, true),
        GeneratorFlag::Executing => Err(JsError::new(
            ErrorKind::TypeError,
            "Generator is already running".into(),
        )),
        GeneratorFlag::SuspendedStart => {
            let mut state = match state.try_borrow_mut() {
                Ok(state) => state,
                Err(_) => {
                    return Err(JsError::new(
                        ErrorKind::TypeError,
                        "Generator is already running".into(),
                    ));
                }
            };
            state.flag = GeneratorFlag::Executing;
            start_body(agent, &mut state, completion)
        }
        GeneratorFlag::SuspendedYield => {
            let mut state = match state.try_borrow_mut() {
                Ok(state) => state,
                Err(_) => {
                    return Err(JsError::new(
                        ErrorKind::TypeError,
                        "Generator is already running".into(),
                    ));
                }
            };
            state.flag = GeneratorFlag::Executing;
            resume_body(agent, &mut state, completion)
        }
    }
}

/// GeneratorResumeAbrupt (spec 27.4.3.3/27.4.3.4) for throw/return.
fn generator_resume_abrupt(
    agent: &mut Agent,
    this: &Value,
    completion: Resume,
) -> Result<Value, JsError> {
    let ValueKind::Object(obj) = this.kind() else {
        return Err(JsError::new(
            ErrorKind::TypeError,
            "GeneratorResumeAbrupt called on a non-object".into(),
        ));
    };
    let state = agent
        .roots
        .generators
        .borrow()
        .get(&obj.id())
        .cloned()
        .ok_or_else(|| {
            JsError::new(
                ErrorKind::TypeError,
                "GeneratorResumeAbrupt called on a non-generator".into(),
            )
        })?;
    // A re-entrant `next` during execution borrows the state mutably; throw
    // the spec's "already running" TypeError instead of panicking.
    let flag = match state.try_borrow() {
        Ok(state) => state.flag,
        Err(_) => {
            return Err(JsError::new(
                ErrorKind::TypeError,
                "Generator is already running".into(),
            ));
        }
    };
    match flag {
        GeneratorFlag::Executing => Err(JsError::new(
            ErrorKind::TypeError,
            "Generator is already running".into(),
        )),
        // spec 27.4.3.3/27.4.3.4 step: a completed generator propagates the
        // abrupt completion (throw throws; return yields its value and stays
        // done).
        GeneratorFlag::Completed => match completion {
            Resume::Return(value) => iterator_result(agent, value, true),
            Resume::Throw(value) => Err(JsError::new(
                ErrorKind::TypeError,
                "Uncaught generator throw".into(),
            )
            .with_value(value)),
            Resume::Normal(_) => unreachable!("abrupt resume"),
        },
        GeneratorFlag::SuspendedStart => {
            // The body never ran: complete immediately with the abrupt
            // completion (spec 27.4.3.4 step 5).
            let mut state = match state.try_borrow_mut() {
                Ok(state) => state,
                Err(_) => {
                    return Err(JsError::new(
                        ErrorKind::TypeError,
                        "Generator is already running".into(),
                    ));
                }
            };
            state.flag = GeneratorFlag::Completed;
            // The body will never resume: release the environment, the
            // context and hand the suspended VM back to the pool.
            state.context = None;
            state.body_env = None;
            release_state_vm(agent, &mut state);
            match completion {
                Resume::Return(value) => iterator_result(agent, value, true),
                Resume::Throw(value) => Err(JsError::new(
                    ErrorKind::TypeError,
                    "Uncaught generator throw".into(),
                )
                .with_value(value)),
                Resume::Normal(_) => unreachable!("abrupt resume"),
            }
        }
        GeneratorFlag::SuspendedYield => {
            let mut state = match state.try_borrow_mut() {
                Ok(state) => state,
                Err(_) => {
                    return Err(JsError::new(
                        ErrorKind::TypeError,
                        "Generator is already running".into(),
                    ));
                }
            };
            state.flag = GeneratorFlag::Executing;
            resume_body(agent, &mut state, completion)
        }
    }
}

/// GeneratorStart (spec 27.4.1): push the context instantiated at call time
/// and run the VM against its environment.
fn start_body(
    agent: &mut Agent,
    state: &mut GeneratorState,
    _completion: Resume,
) -> Result<Value, JsError> {
    let context = state
        .context
        .take()
        .ok_or_else(|| JsError::new(ErrorKind::TypeError, "no saved context".into()))?;
    let body_env = state
        .body_env
        .ok_or_else(|| JsError::new(ErrorKind::TypeError, "no instantiated environment".into()))?;
    let function_value = state.function;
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
            "generator body was not compiled".into(),
        )
    })?;
    agent.roots.execution_context_stack.push(context);
    let mut vm = match state.vm.take() {
        Some(vm) => vm,
        None => agent.take_vm(body_env, data.strict),
    };
    vm.activation.current_function = Some(Value::Function(function_handle));
    state.body = Some(body.clone());
    state.vm = Some(vm);
    let outcome = {
        let vm = state.vm.as_mut().expect("vm set");
        if let Some(scope) = body.scope.as_ref() {
            // A certified body: the call-time capture context (or the
            // closure environment when nothing is captured) is installed on
            // the Vm's body context, lexical env, and env stack base, so
            // closures created in the body capture it and a try/per-iteration
            // unwind restores to it rather than to the stale instantiated
            // function env.
            vm.activation.body_context = Some(body_env);
            vm.activation.lexical_env = body_env;
            vm.env_stack.reset(body_env);
            let (arg_base, argc) = match vm.activation.legacy_args {
                crate::frame::FrameArgsLoc::Stack { base, count } => {
                    (base as usize, count as usize)
                }
                crate::frame::FrameArgsLoc::None => (0, 0),
            };
            // Carve the frame (params from the call-time argument block on
            // the stack, the this slot), then run the compiled machine code
            // (looping on tail replacements).
            vm.setup_certified_frame_from_stack(scope, arg_base, argc, Some(state.this_value))?;
            crate::jit::run_jit_body_loop(agent, vm, state.body.as_mut().expect("body set"))
        } else {
            vm.start(agent, &body)
        }
    };
    finish_resume(agent, state, outcome)
}

/// Resume a suspended generator (spec 27.4.3.2 steps 5-11): re-push the
/// saved context and drive the VM. Abrupt resumes on a plain `yield` run the
/// throw/return machinery; only a `yield*` delegation receives them as
/// resumption values.
fn resume_body(
    agent: &mut Agent,
    state: &mut GeneratorState,
    completion: Resume,
) -> Result<Value, JsError> {
    let context = state
        .context
        .take()
        .ok_or_else(|| JsError::new(ErrorKind::TypeError, "no saved context".into()))?;
    let body = state
        .body
        .clone()
        .ok_or_else(|| JsError::new(ErrorKind::TypeError, "no saved body".into()))?;
    agent.roots.execution_context_stack.push(context);
    let outcome = {
        let vm = state
            .vm
            .as_mut()
            .ok_or_else(|| JsError::new(ErrorKind::TypeError, "no suspended VM".into()))?;
        if body.scope.is_some() {
            // A certified body: re-enter the compiled machine code at the
            // continuation (looping on tail replacements); the resume's
            // abrupt-of-a-plain-yield routing falls back to the interpreter
            // when the body has no compiled code.
            crate::jit::run_jit_resume_loop(
                agent,
                vm,
                state.body.as_mut().expect("body set"),
                completion,
            )
        } else {
            // Was the suspension a `yield*` delegation? Its continuation reads
            // the abrupt completion; a plain `yield` propagates it through the
            // machinery. Only the interpreter path needs the answer (the
            // compiled resume re-derives it), so it is not computed on the
            // machine-code path.
            let suspended_at_delegate = vm
                .activation
                .ip
                .checked_sub(1)
                .and_then(|ip| body.steps.get(ip))
                .is_some_and(|step| matches!(step, crate::ir::Step::Yield { delegate: true }));
            match completion {
                Resume::Throw(_) | Resume::Return(_) if !suspended_at_delegate => {
                    vm.run_abrupt(agent, &body, completion)
                }
                _ => vm.run(agent, &body, completion),
            }
        }
    };
    finish_resume(agent, state, outcome)
}

/// The tail of a resume: save the suspension or complete the generator.
fn finish_resume(
    agent: &mut Agent,
    state: &mut GeneratorState,
    outcome: Result<VmOutcome, JsError>,
) -> Result<Value, JsError> {
    match outcome {
        Err(error) => {
            // An engine error escaping the body (an uncaught TypeError from a
            // reentrant `next`, say) completes the generator (spec 27.4.1 step
            // 4.d: the body either returned or threw): pop the pushed context
            // and mark the state completed so a later resume returns the
            // done-result instead of "already running".
            agent.roots.execution_context_stack.pop();
            state.flag = GeneratorFlag::Completed;
            release_state_vm(agent, state);
            state.context = None;
            state.body_env = None;
            Err(error)
        }
        Ok(outcome) => match outcome {
            // `run_inner`'s driver consumes tail calls internally; an escaped
            // one is an internal invariant violation.
            VmOutcome::TailCall(_) => Err(JsError::new(
                ErrorKind::TypeError,
                "tail call escaped the generator driver".into(),
            )),
            // `run_inner`'s driver performs a withdrawn call before the body
            // can complete; an escaped one is an internal invariant violation.
            VmOutcome::Call => Err(JsError::new(
                ErrorKind::TypeError,
                "withdrawn call escaped the generator driver".into(),
            )),
            VmOutcome::Paused(_) => Err(crate::ir::pause_without_run()),
            VmOutcome::Suspended(Suspension::Yield { value, delegate }) => {
                // One move: the popped context is stored straight into the
                // state (an `ok_or_else` + `Some(..)` pair copied it twice).
                state.context = agent.roots.execution_context_stack.pop();
                if state.context.is_none() {
                    return Err(JsError::new(
                        ErrorKind::TypeError,
                        "no context to pop".into(),
                    ));
                }
                state.flag = GeneratorFlag::SuspendedYield;
                if delegate {
                    // Spec 15.5.5: GeneratorYield(innerResult) yields the inner
                    // iterator result object itself, so the outer consumer reads
                    // its `value`/`done` lazily.
                    Ok(value)
                } else {
                    iterator_result(agent, value, false)
                }
            }
            VmOutcome::Suspended(Suspension::Await(_)) => {
                agent.roots.execution_context_stack.pop();
                state.flag = GeneratorFlag::Completed;
                state.context = None;
                state.body_env = None;
                release_state_vm(agent, state);
                Err(JsError::new(
                    ErrorKind::TypeError,
                    "generator body awaited without being async".into(),
                ))
            }
            VmOutcome::Suspended(Suspension::AwaitReturn(_)) => {
                agent.roots.execution_context_stack.pop();
                state.flag = GeneratorFlag::Completed;
                state.context = None;
                state.body_env = None;
                release_state_vm(agent, state);
                Err(JsError::new(
                    ErrorKind::TypeError,
                    "generator body awaited without being async".into(),
                ))
            }
            VmOutcome::Completed(completion) => {
                agent.roots.execution_context_stack.pop();
                state.flag = GeneratorFlag::Completed;
                // spec 27.4.2.1 step 4.j: the generator body's `using` resources
                // are disposed when the body completes (implicit or explicit
                // return), even on an abrupt completion.
                let env = state.vm.as_ref().map(|vm| vm.activation.lexical_env);
                release_state_vm(agent, state);
                state.context = None;
                state.body_env = None;
                let completion = match env {
                    Some(env) => crate::eval::dispose_env_resources(agent, &env, Ok(completion))?,
                    None => completion,
                };
                match completion {
                    // Only a `return` completion carries a value; a normal
                    // completion (the last statement's value, e.g. `[yield]` or
                    // a `yield*` delegate's return) yields *undefined*.
                    Completion::Return(value) => iterator_result(agent, value, true),
                    Completion::Normal(_) | Completion::Empty => {
                        iterator_result(agent, Value::Undefined, true)
                    }
                    Completion::Throw(value) => Err(JsError::new(
                        ErrorKind::TypeError,
                        "Uncaught generator throw".into(),
                    )
                    .with_value(value)),
                    Completion::Break { .. } | Completion::Continue { .. } => Err(JsError::new(
                        ErrorKind::SyntaxError,
                        "Illegal control flow in a generator body".into(),
                    )),
                }
            }
        },
    }
}

/// Return the state's suspended Vm to the agent's pool once the body can no
/// longer run; `None` is the terminal shape.
fn release_state_vm(agent: &mut Agent, state: &mut GeneratorState) {
    if let Some(vm) = state.vm.take() {
        agent.return_vm(vm);
    }
}

/// The iterator-result object `{ value, done }` (spec 27.4.3.2 step 11).
fn iterator_result(agent: &mut Agent, value: Value, done: bool) -> Result<Value, JsError> {
    crate::context::create_iter_result_object(agent, value, done).map(Value::Object)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::evaluate;

    fn run(source: &str) -> Result<Value, JsError> {
        evaluate(source)
    }

    #[test]
    fn iterator_results_keep_the_create_data_property_shape() {
        // CreateIterResultObject adopts a cached {value, done} shape; the
        // descriptors and the per-call identity must stay exactly what two
        // CreateDataProperty calls produce, including on the array path.
        let value = run("function* g() { yield 1; } \
             var a = g().next(); \
             var b = g().next(); \
             var c = [7].values().next(); \
             var v = Object.getOwnPropertyDescriptor(a, 'value'); \
             var d = Object.getOwnPropertyDescriptor(a, 'done'); \
             Object.getPrototypeOf(a) === Object.prototype \
               && v.writable && v.enumerable && v.configurable \
               && d.writable && d.enumerable && d.configurable \
               && Object.keys(a).join(',') === 'value,done' \
               && c.value === 7 && c.done === false \
               && a !== b && a !== c")
        .unwrap();
        assert_eq!(value, Value::Boolean(true));
    }

    #[test]
    fn generator_returns_iteration_results() {
        let value = run(
            "function* g() { yield 1; yield 2; return 3; } \
             var it = g(); \
             var a = it.next(); var b = it.next(); var c = it.next(); var d = it.next(); \
             a.value + ',' + a.done + '|' + b.value + ',' + b.done + '|' + c.value + ',' + c.done + '|' + d.done",
        )
        .unwrap();
        assert_eq!(
            value,
            Value::String(Handle::new(JsString::from_utf8(
                "1,false|2,false|3,true|true"
            )))
        );
    }

    #[test]
    fn generator_next_passes_values_back() {
        let value = run(
            "function* g() { var a = yield 1; var b = yield a + 10; return a + b; } \
             var it = g(); \
             var first = it.next(); \
             var second = it.next(5); \
             var third = it.next(7); \
             first.value + ',' + second.value + ',' + third.value",
        )
        .unwrap();
        assert_eq!(
            value,
            Value::String(Handle::new(JsString::from_utf8("1,15,12")))
        );
    }

    #[test]
    fn generator_return_completes_early() {
        let value = run("function* g() { yield 1; yield 2; } \
             var it = g(); \
             var a = it.next(); var b = it.return(9); var c = it.next(); \
             a.value + ',' + b.value + ',' + b.done + ',' + c.value + ',' + c.done")
        .unwrap();
        assert_eq!(
            value,
            Value::String(Handle::new(JsString::from_utf8("1,9,true,undefined,true")))
        );
    }

    #[test]
    fn generator_throw_propagates() {
        let result = run(
            "function* g() { try { yield 1; } catch (e) { return 'caught:' + e; } } \
             var it = g(); it.next(); var r = it.throw('boom'); r.value",
        )
        .unwrap();
        assert_eq!(
            result,
            Value::String(Handle::new(JsString::from_utf8("caught:boom")))
        );
    }

    #[test]
    fn generator_yield_star_delegates() {
        let value = run("function* inner() { yield 1; yield 2; return 3; } \
             function* outer() { var r = yield* inner(); yield r; } \
             var it = outer(); \
             var a = it.next(); var b = it.next(); var c = it.next(); var d = it.next(); \
             a.value + ',' + b.value + ',' + c.value + ',' + d.value + ',' + d.done")
        .unwrap();
        assert_eq!(
            value,
            Value::String(Handle::new(JsString::from_utf8("1,2,3,undefined,true")))
        );
    }

    #[test]
    fn generator_yield_star_defers_inner_value_read() {
        // Spec 15.5.5: GeneratorYield(innerResult) yields the inner iterator
        // result object itself, so the inner `.value` getter is not read until
        // the outer consumer reads the yielded result's `value`.
        let value = run(
            "var callCount = 0; \
             var spyValue = Object.defineProperty({ done: false }, 'value', { \
               get: function() { callCount += 1; return 42; } }); \
             var iterable = {}; \
             iterable[Symbol.iterator] = function() { return { next: function() { return spyValue; } }; }; \
             function* g() { yield* iterable; } \
             var it = g(); \
             var first = it.next(); \
             var afterNext = callCount; \
             var read = first.value; \
             afterNext + ',' + read + ',' + callCount",
        )
        .unwrap();
        assert_eq!(
            value,
            Value::String(Handle::new(JsString::from_utf8("0,42,1")))
        );
    }

    #[test]
    fn generator_yield_star_return_completion_completes_generator() {
        // A done `return()` result completes the generator with ReturnCompletion
        // of its value: the statement after `yield*` never runs, but `finally`
        // does (spec 15.5.5 return case).
        let value = run(
            "var hitNext = false; var hitFinally = false; \
             var iterable = {}; \
             iterable[Symbol.iterator] = function() { \
               return { next: function() { return { done: false }; }, \
                        return: function() { return { done: true, value: 3333 }; } }; }; \
             function* g() { try { yield* iterable; hitNext = true; } finally { hitFinally = true; } } \
             var it = g(); it.next(); var r = it.return(2222); \
             r.value + ',' + r.done + ',' + hitNext + ',' + hitFinally",
        )
        .unwrap();
        assert_eq!(
            value,
            Value::String(Handle::new(JsString::from_utf8("3333,true,false,true")))
        );
    }

    #[test]
    fn generator_yield_star_get_iterator_error_is_catchable() {
        // The TypeError from GetIterator propagates through the generator
        // body's try/catch (spec 15.5.5 step 4).
        let value = run("var badIter = {}; \
             badIter[Symbol.iterator] = function() { return 7; }; \
             function* g() { try { yield* badIter; } catch (e) { return 'caught'; } } \
             var it = g(); var r = it.next(); r.value + ',' + r.done")
        .unwrap();
        assert_eq!(
            value,
            Value::String(Handle::new(JsString::from_utf8("caught,true")))
        );
    }

    #[test]
    fn generator_yield_star_no_return_method_propagates_return() {
        // Without a `return` method the delegation completes with the return
        // completion, running `finally` but not the statement after `yield*`.
        let value = run(
            "var hitNext = false; var hitFinally = false; \
             var iterable = {}; \
             iterable[Symbol.iterator] = function() { return { next: function() { return { done: false }; } }; }; \
             function* g() { try { yield* iterable; hitNext = true; } finally { hitFinally = true; } } \
             var it = g(); it.next(); it.return(9); \
             hitNext + ',' + hitFinally",
        )
        .unwrap();
        assert_eq!(
            value,
            Value::String(Handle::new(JsString::from_utf8("false,true")))
        );
    }

    #[test]
    fn generator_yield_star_non_object_next_result_throws() {
        let value = run(
            "var iterable = {}; \
             iterable[Symbol.iterator] = function() { return { next: function() { return 8; } }; }; \
             function* g() { try { yield* iterable; } catch (e) { return e instanceof TypeError; } } \
             var it = g(); var r = it.next(); r.value + ',' + r.done",
        )
        .unwrap();
        assert_eq!(
            value,
            Value::String(Handle::new(JsString::from_utf8("true,true")))
        );
    }

    #[test]
    fn generator_yield_star_for_of_loop() {
        let value = run("function* inner() { yield 1; yield 2; return 3; } \
             function* outer() { var r = yield* inner(); yield r; } \
             var it = outer(); var out = ''; var r; \
             while (!(r = it.next()).done) { out += r.value + ';'; } \
             out")
        .unwrap();
        assert_eq!(
            value,
            Value::String(Handle::new(JsString::from_utf8("1;2;3;")))
        );
    }

    #[test]
    fn generator_for_of_loop() {
        let value = run(
            "function* g() { for (var i = 0; i < 3; i++) { yield i * 10; } } \
             var it = g(); var out = ''; var r; \
             while (!(r = it.next()).done) { out += r.value + ';'; } \
             out",
        )
        .unwrap();
        assert_eq!(
            value,
            Value::String(Handle::new(JsString::from_utf8("0;10;20;")))
        );
    }

    #[test]
    fn generator_closure_per_iteration() {
        let value = run(
            "function* g() { for (let i = 0; i < 3; i++) { yield function __probe_gen_closure () { return i; }; } } \
             var it = g(); var f0 = it.next().value; var f1 = it.next().value; var f2 = it.next().value; \
             f0() + ',' + f1() + ',' + f2()",
        )
        .unwrap();
        assert_eq!(
            value,
            Value::String(Handle::new(JsString::from_utf8("0,1,2")))
        );
    }

    #[test]
    fn generator_try_finally_runs_on_return() {
        let value = run(
            "function* g() { try { yield 1; } finally { out += 'f;'; } } \
             var out = ''; var it = g(); it.next(); it.return(2); out",
        )
        .unwrap();
        assert_eq!(value, Value::String(Handle::new(JsString::from_utf8("f;"))));
    }

    #[test]
    fn generator_destructure_default_yield_suspends_when_iterator_done() {
        // The element still receives undefined after exhaustion, so the
        // default initializer runs (and suspends) instead of the pattern
        // finishing immediately.
        let value = run(
            "function* g() { var x; var vals = []; var result = [x = yield] = vals; return x; } \
             var it = g(); var a = it.next(); var b = it.next(86); \
             a.done + ',' + b.done + ',' + b.value",
        )
        .unwrap();
        assert_eq!(
            value,
            Value::String(Handle::new(JsString::from_utf8("false,true,86")))
        );
    }

    #[test]
    fn generator_return_into_destructure_closes_iterator() {
        let value = run("var returnCount = 0; \
             var iterator = { next: function() { return {done: false, value: undefined}; }, \
                              return: function() { returnCount += 1; return {}; } }; \
             var iterable = {}; iterable[Symbol.iterator] = function() { return iterator; }; \
             function* g() { var vals = iterable; [{} = yield] = vals; } \
             var it = g(); it.next(); var r = it.return(777); \
             returnCount + ',' + r.value + ',' + r.done")
        .unwrap();
        assert_eq!(
            value,
            Value::String(Handle::new(JsString::from_utf8("1,777,true")))
        );
    }

    #[test]
    fn generator_return_into_destructure_checks_return_result() {
        // IteratorClose with a return completion: a non-object `return`
        // result is a TypeError that replaces the return completion.
        let value = run(
            "var iterator = { next: function() { return {done: false, value: undefined}; }, \
             return: function() { return null; } }; \
             var iterable = {}; iterable[Symbol.iterator] = function() { return iterator; }; \
             function* g() { var vals = iterable; [{} = yield] = vals; } \
             var it = g(); it.next(); \
             var threw = false; try { it.return(); } catch (e) { threw = e instanceof TypeError; } \
             threw",
        )
        .unwrap();
        assert_eq!(value, Value::Boolean(true));
    }

    #[test]
    fn generator_throw_into_destructure_swallows_throwing_return() {
        // IteratorClose with a throw completion: the original error wins, so
        // a throwing `return` is swallowed.
        let value = run(
            "var returnCount = 0; \
             var iterator = { next: function() { return {done: false, value: undefined}; }, \
                              return: function() { returnCount += 1; throw new RangeError('x'); } }; \
             var iterable = {}; iterable[Symbol.iterator] = function() { return iterator; }; \
             function* g() { var vals = iterable; try { [{} = yield] = vals; } catch (e) { return 'caught:' + e; } } \
             var it = g(); it.next(); var r = it.throw('boom'); \
             returnCount + ',' + r.value + ',' + r.done",
        )
        .unwrap();
        assert_eq!(
            value,
            Value::String(Handle::new(JsString::from_utf8("1,caught:boom,true")))
        );
    }

    #[test]
    fn generator_rest_member_target_evaluates_reference_before_collecting() {
        // The rest target's reference (with a `yield` in its computed key) is
        // evaluated before the remaining values are collected.
        let value = run("var x = {}; \
             function* g() { var vals = [33, 44, 55]; [...x[yield]] = vals; } \
             var it = g(); it.next(); it.next('prop'); \
             x.prop.length + ',' + x.prop[0] + ',' + x.prop[2]")
        .unwrap();
        assert_eq!(
            value,
            Value::String(Handle::new(JsString::from_utf8("3,33,55")))
        );
    }

    #[test]
    fn generator_destructure_with_iterator_lacking_next_suspends() {
        // GetIterator does not require a callable `next`; the yield in the
        // member target suspends before any step, and `return` still closes.
        let value = run("var returnCount = 0; \
             var iterator = { return: function() { returnCount += 1; return {}; } }; \
             var iterable = {}; iterable[Symbol.iterator] = function() { return iterator; }; \
             function* g() { var vals = iterable; [{}[yield]] = vals; } \
             var it = g(); var a = it.next(); var r = it.return(5); \
             a.done + ',' + returnCount + ',' + r.done")
        .unwrap();
        assert_eq!(
            value,
            Value::String(Handle::new(JsString::from_utf8("false,1,true")))
        );
    }

    #[test]
    fn generator_return_into_for_of_destructure_head_closes() {
        let value = run("var returnCount = 0; \
             var iterator = { next: function() { return {done: false, value: undefined}; }, \
                              return: function() { returnCount += 1; return {}; } }; \
             var iterable = {}; iterable[Symbol.iterator] = function() { return iterator; }; \
             function* g() { for ([{} = yield] of [iterable]) {} } \
             var it = g(); it.next(); var r = it.return(9); \
             returnCount + ',' + r.value + ',' + r.done")
        .unwrap();
        assert_eq!(
            value,
            Value::String(Handle::new(JsString::from_utf8("1,9,true")))
        );
    }

    #[test]
    fn generator_class_computed_names_suspend_at_yield() {
        // A class definition inside a generator evaluates its computed names
        // as suspension points: each `[yield]` suspends and resumes with the
        // `.next()` argument as the property name (spec 15.7.14).
        let value = run("function* g() { \
               class C { \
                 [yield]() { return 'm'; } \
                 static [yield]() { return 's'; } \
               } \
               var c = new C(); \
               return c[1]() + ',' + C[2](); } \
             var it = g(); \
             var a = it.next(); it.next(1); var b = it.next(2); \
             a.done + ',' + b.value")
        .unwrap();
        assert_eq!(
            value,
            Value::String(Handle::new(JsString::from_utf8("false,m,s")))
        );
    }

    #[test]
    fn generator_class_expression_computed_names_suspend_at_yield() {
        let value = run("function* g() { \
               var C = class { [yield]() { return 9; } }; \
               var c = new C(); \
               return c[yield](); } \
             var it = g(); it.next(); it.next('k'); var r = it.next('k'); \
             r.done + ',' + r.value")
        .unwrap();
        assert_eq!(
            value,
            Value::String(Handle::new(JsString::from_utf8("true,9")))
        );
    }

    #[test]
    fn generator_class_accessor_computed_names_suspend_at_yield() {
        let value = run("var yieldSet; \
             function* g() { \
               class C { \
                 get [yield]() { return 'get'; } \
                 set [yield](v) { yieldSet = v; } \
               } \
               return C; } \
             var it = g(); it.next(); it.next('a'); var r = it.next('b'); \
             r.value.prototype.a + '|' + (r.value.prototype.b = 'set', yieldSet)")
        .unwrap();
        assert_eq!(
            value,
            Value::String(Handle::new(JsString::from_utf8("get|set")))
        );
    }

    #[test]
    fn generator_using_is_disposed_on_completion() {
        // `using` resources in a generator body are disposed when the body
        // completes, not while suspended (spec 27.4.2.1 step 4.j).
        let value = run("var disposed = 0; \
             var resource = { [Symbol.dispose]: function() { disposed += 1; } }; \
             function* g() { using _ = resource; yield; } \
             var it = g(); \
             var beforeStart = disposed; \
             it.next(); \
             var whileSuspended = disposed; \
             it.next(); \
             var afterDone = disposed; \
             beforeStart + ',' + whileSuspended + ',' + afterDone")
        .unwrap();
        assert_eq!(
            value,
            Value::String(Handle::new(JsString::from_utf8("0,0,1")))
        );
    }

    fn str_value(text: &str) -> Value {
        Value::String(Handle::new(JsString::from_utf8(text)))
    }

    fn pool_len_after(source: &str) -> usize {
        let mut agent = Agent::new();
        agent.initialize_host_defined_realm().unwrap();
        agent.run_script(source).unwrap();
        agent.run_jobs().unwrap();
        agent.roots.vm_pool.borrow().len()
    }

    #[test]
    fn generator_certified_params_this_and_closure() {
        let value = run(
            "function* g(a, b) { let y = 10; yield [this.v, a + b + y, function () { return a + b + y; }]; } \
             var it = g.call({ v: 7 }, 1, 2); \
             var r = it.next().value; \
             r[0] + ',' + r[1] + ',' + r[2]() + ',' + it.next().done",
        )
        .unwrap();
        assert_eq!(value, str_value("7,13,13,true"));
    }

    #[test]
    fn generator_uncertified_parameters_throw_synchronously() {
        let value = run(
            "function* g(a = (function () { throw new Error('x'); })()) { yield a; } \
             var defaultThrew = false; \
             try { g(); } catch (e) { defaultThrew = e instanceof Error; } \
             function* d({ x }) { yield x; } \
             var destructureThrew = false; \
             try { d(null); } catch (e) { destructureThrew = e instanceof TypeError; } \
             defaultThrew + ',' + destructureThrew",
        )
        .unwrap();
        assert_eq!(value, str_value("true,true"));
    }

    #[test]
    fn generator_certified_this_sloppy_and_strict() {
        let value = run(
            "var sloppy = (function () { function* g() { yield this; } return g.call(7).next().value; })(); \
             var boxed = sloppy instanceof Number && sloppy.valueOf() === 7; \
             var undef = (function () { function* g() { yield this; } var top = this; return g.call(undefined).next().value === g.call(top).next().value; })(); \
             var strict = (function () { 'use strict'; function* g() { yield this; } return g.call(7).next().value === 7; })(); \
             boxed + ',' + undef + ',' + strict",
        )
        .unwrap();
        assert_eq!(value, str_value("true,true,true"));
    }

    #[test]
    fn generator_arguments_mapped_and_unmapped() {
        let value = run(
            "function* sloppy(a) { yield arguments[0]; a = 5; yield arguments[0]; } \
             var s = sloppy(1); var s0 = s.next().value; var s1 = s.next().value; \
             function* strict(a) { 'use strict'; yield arguments[0]; a = 5; yield arguments[0]; } \
             var t = strict(1); var t0 = t.next().value; var t1 = t.next().value; \
             s0 + ',' + s1 + ',' + t0 + ',' + t1",
        )
        .unwrap();
        assert_eq!(value, str_value("1,5,1,1"));
    }

    #[test]
    fn generator_vms_return_to_the_pool_on_completion_and_abrupt_return() {
        let baseline = pool_len_after("1");
        let completed = pool_len_after(
            "for (var i = 0; i < 64; i++) { function* g(a) { yield a; } var it = g(i); it.next(); it.next(); }",
        );
        assert_eq!(
            completed,
            baseline + 1,
            "a completed generator's Vm was not pooled"
        );
        let abrupt = pool_len_after(
            "for (var i = 0; i < 64; i++) { function* g(a) { yield a; } var it = g(i); it.return(7); }",
        );
        assert_eq!(
            abrupt,
            baseline + 1,
            "an abruptly finished generator's Vm was not pooled"
        );
        let env_path = pool_len_after(
            "for (var i = 0; i < 64; i++) { function* g(a = 1) { yield a; } var it = g(i); it.next(); it.next(); }",
        );
        assert_eq!(
            env_path,
            baseline + 1,
            "an env-path completed generator's Vm was not pooled"
        );
        let env_abrupt = pool_len_after(
            "for (var i = 0; i < 64; i++) { function* g(a = 1) { yield a; } var it = g(i); it.return(7); }",
        );
        assert_eq!(
            env_abrupt, baseline,
            "a never-started env-path generator must not take a Vm"
        );
        let thrown = pool_len_after(
            "for (var i = 0; i < 64; i++) { function* g() { yield 1; throw 'x'; } var it = g(); it.next(); try { it.next(); } catch (e) {} }",
        );
        assert_eq!(
            thrown,
            baseline + 1,
            "a thrown generator's Vm was not pooled"
        );
    }

    #[test]
    fn generator_capture_context_orders_slots_independently_of_the_function_env() {
        // A certified generator body's capture context holds only the captured
        // bindings, in slot order; the instantiated function env has the
        // parameters and body lexicals in a different layout. Closures created
        // in the body and the body's own context-slot reads must use the
        // capture context, not the function env.
        let value = run(
            "function* g(a, b) { let y = 10; yield () => b + y; yield () => a + y; return () => a + b + y; } \
             var it = g(1, 2); \
             var fb = it.next().value; \
             var fa = it.next().value; \
             var fr = it.next().value; \
             var done = it.next().done; \
             fb() + ',' + fa() + ',' + fr() + ',' + done",
        )
        .unwrap();
        assert_eq!(value, str_value("12,11,13,true"));
    }

    #[test]
    fn generator_captured_let_stays_in_tdz_until_initialized() {
        let value = run(
            "function* g() { yield () => y; let y = 5; yield () => y; } \
             var it = g(); \
             var before = it.next().value; \
             var tdz = false; \
             try { before(); } catch (e) { tdz = e instanceof ReferenceError; } \
             var after = it.next().value; \
             after() + ',' + tdz",
        )
        .unwrap();
        assert_eq!(value, str_value("5,true"));
    }

    #[test]
    fn generator_mutated_captured_binding_is_shared_across_yields() {
        let value = run(
            "function* g() { let n = 0; const read = () => n; yield read; n += 5; yield read; n = 9; yield read; } \
             var it = g(); \
             var read = it.next().value; \
             var a = read(); \
             it.next(); \
             var b = read(); \
             it.next(); \
             var c = read(); \
             a + ',' + b + ',' + c",
        )
        .unwrap();
        assert_eq!(value, str_value("0,5,9"));
    }

    #[test]
    fn generator_captured_closure_after_try_finally_and_per_iteration_loop() {
        // The try's env restore and the loop's per-iteration environments must
        // unwind back to the capture context, not to the instantiated body
        // env the Vm's env stack was seeded with.
        let value = run("function* g(a, b) { \
               let y = 10; \
               try { \
                 for (let i = 0; i < 2; i++) { yield () => i; } \
               } finally { y += 1; } \
               yield () => b + y + a; \
             } \
             var it = g(1, 2); \
             var f0 = it.next().value; \
             var f1 = it.next().value; \
             var f2 = it.next().value; \
             f0() + ',' + f1() + ',' + f2()")
        .unwrap();
        assert_eq!(value, str_value("0,1,14"));
    }

    #[test]
    fn generator_closure_survives_completion_and_capture_env() {
        let value = run(
            "function* g(a, b) { let y = 10; yield () => b + y; yield () => a + y; } \
             var it = g(1, 2); \
             var f = it.next().value; \
             it.next(); \
             var done = it.next().done; \
             f() + ',' + done",
        )
        .unwrap();
        assert_eq!(value, str_value("12,true"));
    }

    #[test]
    fn generator_suspended_frame_is_carved_with_args_across_yields() {
        let mut agent = Agent::new();
        agent.initialize_host_defined_realm().unwrap();
        agent
            .run_script(
                "function* g(a, b) { \
                   let local = { sum: a + b }; \
                   let first = yield [this.tag, local.sum, arguments.length, arguments[0]]; \
                   let second = yield local.sum + this.n + first; \
                   return this.tag + ':' + local.sum + ':' + arguments[1] + ':' + second; \
                 } \
                 var it = g.call({ tag: 'T', n: 10 }, 1, 2); \
                 var first = it.next();",
            )
            .unwrap();
        let it = agent.run_script("it").unwrap();
        let ValueKind::Object(obj) = it.kind() else {
            panic!("generator is not an object");
        };
        let state = {
            let map = agent.roots.generators.borrow();
            map.get(&obj.id()).cloned().expect("generator state")
        };
        let (frame, scope_frame_size, argc) = {
            let state = state.borrow();
            let vm = state.vm.as_ref().expect("suspended vm");
            let frame = *vm.current_frame().expect("suspended frame");
            let scope = state
                .body
                .as_ref()
                .expect("body")
                .scope
                .as_ref()
                .expect("certified scope");
            (frame, scope.frame_size, scope.arity)
        };
        assert!(
            !frame.legacy,
            "the suspended frame is not the legacy SlotFrame"
        );
        assert_eq!(frame.offset, 0);
        assert_eq!(frame.base as usize, argc);
        assert_eq!(frame.len as usize, scope_frame_size);
        assert_eq!(
            frame.args,
            crate::frame::FrameArgsLoc::Stack {
                base: 0,
                count: argc as u32,
            }
        );
        let rest = agent
            .run_script(
                "var second = it.next(5); \
                 var third = it.next(7); \
                 first.value.join(',') + '|' + second.value + '|' + third.value + '|' + third.done",
            )
            .unwrap();
        assert_eq!(rest, str_value("T,3,2,1|18|T:3:2:7|true"));
    }

    #[test]
    fn generator_unobserved_arguments_compacts_the_frame_to_the_stack_bottom() {
        let mut agent = Agent::new();
        agent.initialize_host_defined_realm().unwrap();
        agent
            .run_script(
                "function* g(a, b) { let y = a + b; yield y; return y + 1; } \
                 var it = g(1, 2); var first = it.next();",
            )
            .unwrap();
        let it = agent.run_script("it").unwrap();
        let ValueKind::Object(obj) = it.kind() else {
            panic!("generator is not an object");
        };
        let state = {
            let map = agent.roots.generators.borrow();
            map.get(&obj.id()).cloned().expect("generator state")
        };
        let (frame, scope_frame_size, stack_len) = {
            let state = state.borrow();
            let vm = state.vm.as_ref().expect("suspended vm");
            let frame = *vm.current_frame().expect("suspended frame");
            let scope = state.body.as_ref().expect("body").scope.as_ref().unwrap();
            (frame, scope.frame_size, vm.stack.len())
        };
        assert!(!frame.legacy);
        assert_eq!(frame.base, 0);
        assert_eq!(frame.len as usize, scope_frame_size);
        assert_eq!(frame.args, crate::frame::FrameArgsLoc::None);
        assert_eq!(stack_len, scope_frame_size);
        let rest = agent.run_script("it.next().value").unwrap();
        assert_eq!(rest, Value::Number(4.0));
    }

    #[test]
    fn generator_suspended_frame_and_recorded_args_survive_gc_stress() {
        let mut agent = Agent::new();
        agent.initialize_host_defined_realm().unwrap();
        agent.set_gc_stress(true);
        agent
            .run_script(
                "function* g(a) { \
                   let local = { tag: 'local-' + a }; \
                   yield 1; \
                   var junk = []; \
                   for (var i = 0; i < 16; i++) { junk.push({ i: i, s: 'j' + i }); } \
                   return local.tag + ':' + this.tag + ':' + arguments[1].v + ':' + arguments[0]; \
                 } \
                 var it = g.call({ tag: 'T' }, 'A', { v: 'B' }); \
                 it.next();",
            )
            .unwrap();
        agent
            .run_script(
                "var more = []; \
                 for (var i = 0; i < 64; i++) { more.push({ i: i, s: 'x' + i }); }",
            )
            .unwrap();
        let result = agent.run_script("it.next().value").unwrap();
        assert_eq!(result, str_value("local-A:T:B:A"));
    }
}
