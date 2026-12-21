//! Async function machinery (spec 27.7): the async-function driver that runs
//! the resumable-function IR (AsyncFunctionStart / Await), and the
//! AsyncFromSyncIterator helper for `for await`.

use std::cell::RefCell;
use std::rc::Rc;

use crux::error::{ErrorKind, JsError};
use crux::function::Function;
use crux::handle::Handle;
use crux::heap::{GcAny, Trace};
use crux::object::JsObject;
use crux::string::JsString;
use crux::value::{Value, ValueKind, is_callable};

use crate::agent::Agent;
use crate::context::ExecutionContext;
use crate::expr::IteratorRecord;
use crate::flow::Completion;
use crate::ir::{CompiledBody, Resume, Suspension, Vm, VmOutcome};
use crate::promise::{
    PromiseCapability, new_promise_capability, perform_promise_then, promise_resolve,
};

/// The resumable state of a running async function body: the VM, the saved
/// execution context (re-pushed on each resume), and the promise to settle.
/// A module body also records its SourceTextModule so completion settles the
/// module record (status, evaluation error, async-parent propagation).
#[derive(Debug)]
pub struct AsyncFunctionState {
    /// The suspended body's VM. Boxed, matching the pool's own shape
    /// (`take_vm` hands back a `Box`), so an async call stores the pooled VM
    /// instead of copying its inline frame and stacks into this `Rc` and back
    /// out at completion. `None` once the body completed and the VM went back
    /// to the pool.
    pub vm: Option<Box<Vm>>,
    pub body: Rc<CompiledBody>,
    pub context: ExecutionContext,
    pub promise: Value,
    pub resolve: Value,
    pub reject: Value,
    pub module: Option<crux::handle::Handle<crate::module::SourceTextModule>>,
    /// The (onFulfilled, onRejected) resume handlers, built once per async call
    /// rather than once per await. They are keyed by (this state, is_reject)
    /// and are never exposed to user code, so a body that awaits in a loop
    /// reuses one pair; `dispatch_resume` keeps the `async_resume` entry for the
    /// function's lifetime, so a reused handler still resolves. Building the
    /// pair costs two callable objects plus two table inserts (~640 ns measured
    /// on `scratch/row/ac500`), and every await paid it.
    pub resume_ok: Option<Value>,
    pub resume_err: Option<Value>,
}

impl Trace for AsyncFunctionState {
    fn trace(&self, visit: &mut dyn FnMut(GcAny)) {
        if let Some(vm) = &self.vm {
            vm.trace(visit);
        }
        self.context.trace(visit);
        self.promise.trace(visit);
        self.resolve.trace(visit);
        self.reject.trace(visit);
        self.module.trace(visit);
        self.resume_ok.trace(visit);
        self.resume_err.trace(visit);
        // The compiled body's steps embed literal `Value`s; while suspended
        // at an await the body is no longer in the active-run stack, so the
        // state must root it (GC-2).
        self.body.trace(visit);
    }
}

/// The method of the AsyncFromSyncIterator (spec 27.1.4.3-5).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AsyncFromSyncMethod {
    Next,
    Return,
    Throw,
}

/// An AsyncFromSyncIterator method closure's state.
#[derive(Debug, Clone)]
pub struct AsyncFromSyncEntry {
    pub sync: IteratorRecord,
    pub method: AsyncFromSyncMethod,
}

impl Trace for IteratorRecord {
    fn trace(&self, visit: &mut dyn FnMut(GcAny)) {
        self.iterator.trace(visit);
        self.next.trace(visit);
    }
}

impl Trace for AsyncFromSyncEntry {
    fn trace(&self, visit: &mut dyn FnMut(GcAny)) {
        self.sync.trace(visit);
    }
}

/// An async-function await-resume handler's state.
#[derive(Debug, Clone)]
pub struct ResumeHandler {
    pub state: Rc<RefCell<AsyncFunctionState>>,
    pub is_reject: bool,
}

impl Trace for ResumeHandler {
    fn trace(&self, visit: &mut dyn FnMut(GcAny)) {
        self.state.trace(visit);
    }
}

impl AsyncFromSyncMethod {
    fn name(self) -> &'static str {
        match self {
            AsyncFromSyncMethod::Next => "next",
            AsyncFromSyncMethod::Return => "return",
            AsyncFromSyncMethod::Throw => "throw",
        }
    }
}

/// AsyncFunctionStart (spec 27.7.4.1): run the body synchronously until the
/// first await, then return the promise.
pub fn call_async_function(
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
    // A certified body's bindings are frame slots (see `ordinary_call`'s Cut 3
    // path): the scope analysis allocates slots for `this`, `arguments`,
    // `new.target`, `super`, and Annex B hoists, and `setup_certified_frame`
    // fills the params, `this` slot, and arguments inputs, so building a
    // FunctionEnv and running declaration instantiation is pure cost here.
    // Certification rejects the constructs that would read the function env
    // or the context's extra fields (direct `eval`, `with`, private names,
    // `import`, class bodies); the body's environment is the closure
    // [[Environment]] or its capture context. Measured ~3.9k cycles of a 10.4k
    // no-await async call.
    let certified = data.ir.as_ref().is_some_and(|ir| ir.scope.is_some());
    let old_env = data.environment;
    let function_env = if certified {
        None
    } else {
        Some(crate::env::new_function_environment(
            Some(old_env),
            function_value,
            Value::Undefined,
            data.this_mode == crate::function::ThisMode::Lexical,
        ))
    };
    let context_env = function_env.unwrap_or(old_env);
    let context = ExecutionContext {
        function: Some(function_value),
        realm: data.realm,
        script_or_module: if certified {
            None
        } else {
            data.declaring_script_or_module.clone()
        },
        lexical_environment: context_env,
        variable_environment: context_env,
        private_environment: if certified {
            None
        } else {
            data.private_environment
        },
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
    agent.roots.execution_context_stack.push(context.clone());
    let promise_ctor = agent
        .current_realm()?
        .intrinsics
        .promise_constructor()
        .unwrap_or(Value::Undefined);
    let capability = {
        // The capability's resolving functions are never handed to user code
        // (an async function's promise is settled only by this machinery), so
        // the internal bare form is spec-equivalent and skips building two
        // closures. `new_internal_capability` answers `None` for a
        // non-stock constructor; the stock `%Promise%` here is always the
        // realm's own.
        match crate::promise::new_internal_capability(agent, &promise_ctor)? {
            Some(capability) => capability,
            None => crate::promise::new_promise_capability(agent, &promise_ctor)?,
        }
    };
    // The capability's promise and resolving functions, the pending context,
    // and the function environment are only Rust locals/Rc payloads from here
    // until the state is registered (or the promise settled); the completion
    // path pops the context before settling, so root them for the call.
    let mut call_roots = crux::heap::RootScope::new();
    call_roots.root(&capability);
    call_roots.root(&context);
    call_roots.root_value(function_value);
    if let Some(function_env) = function_env {
        call_roots.root_box(function_env);
    }
    // The state created by `run` holds the pooled Vm; if the run returns an
    // error (an uncaught throw in the first segment, or a failed attach/settle)
    // its handlers and Vm must be released rather than dropped with the Rc.
    let mut live_state: Option<Rc<RefCell<AsyncFunctionState>>> = None;
    (|| -> Result<Value, JsError> {
        // Any failure — parameter binding (defaults may eval), the VM's
        // initial run, or a settle/attach hook — rejects the promise: an
        // async function never throws synchronously (spec 27.7.4.1).
        let run =
            |live_state: &mut Option<Rc<RefCell<AsyncFunctionState>>>| -> Result<Value, JsError> {
                let certified_this_slot = data
                    .ir
                    .as_ref()
                    .and_then(|ir| ir.scope.as_ref())
                    .is_some_and(|scope| scope.this_slot.is_some());
                // Cut 58: capture the OrdinaryCallBindThis result — a certified
                // body's frame fills its `this` slot from it. Only a body whose
                // scope observes `this` pays the coercion/boxing.
                let bound_this = if data.this_mode != crate::function::ThisMode::Lexical
                    && (!certified || certified_this_slot)
                {
                    // OrdinaryCallBindThis (spec 10.2.1): sloppy functions coerce
                    // undefined/null to the global object and box primitives.
                    let this = if data.this_mode == crate::function::ThisMode::Sloppy {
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
                    if let Some(function_env) = function_env {
                        function_env.bind_this_value(this)?;
                    }
                    Some(this)
                } else {
                    None
                };
                if !certified {
                    let function_env = function_env.ok_or_else(|| {
                        JsError::new(ErrorKind::TypeError, "missing function environment".into())
                    })?;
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
                }
                // The VM drives the body's lexical environment (the one
                // function_declaration_instantiation installed on the running
                // context), not the outer function env, so body-level let/const
                // bindings are reachable.
                let body_env = agent.running_context()?.lexical_environment;
                let body = data.ir.clone().ok_or_else(|| {
                    JsError::new(ErrorKind::TypeError, "async body was not compiled".into())
                })?;
                // Cut 58: a certified body runs against the closure's
                // [[Environment]] (mirroring `ordinary_call`): the capture
                // context when the body captures bindings, else the closure
                // environment itself — a nested closure's `LoadContextSlot` at
                // outer-chain depth 0 resolves through it. The env path keeps
                // the instantiated body env (`function_declaration_instantiation`
                // installed it on the running context).
                let run_env = if let Some(scope) = &body.scope {
                    match scope.new_body_context(&old_env, args)? {
                        Some(capture) => capture,
                        None => old_env,
                    }
                } else {
                    body_env
                };
                if body.scope.is_some() {
                    let mut context = agent.running_context_mut()?;
                    context.lexical_environment = run_env;
                    context.variable_environment = run_env;
                }
                // The state's promise/resolve/reject and context are rooted by
                // `call_roots`, and the compiled body's literals by the function
                // registry's `ir` edge; the window is also suppressed for the
                // first run until `attach_await` registers the state.
                let state = Rc::new(RefCell::new(AsyncFunctionState {
                    // The value stack comes from the agent's pool: the first JIT
                    // entry reserves it to the VM's cap (512 KB), and an async
                    // call used to build a fresh `Vm` and drop it, so every call
                    // paid an allocation and a free of that reservation (490 ns
                    // measured). A pooled Vm keeps the capacity between calls.
                    vm: Some({
                        crate::call_census::count(crate::call_census::POOL_ASYNC);
                        agent.take_vm(run_env, data.strict)
                    }),
                    body,
                    context,
                    promise: capability.promise,
                    resolve: capability.resolve,
                    reject: capability.reject,
                    module: None,
                    resume_ok: None,
                    resume_err: None,
                }));
                // Until `attach_await` (or settlement) registers the state in a
                // traced table, this Rust `Rc` is the only reference to the Vm's
                // block-scope environments, so root the whole state for the run.
                call_roots.root(&state);
                *live_state = Some(state.clone());
                if state.borrow().body.scope.is_some() {
                    // The saved context is re-pushed on resume — its lexical and
                    // variable environments must be the capture context too.
                    let mut state = state.borrow_mut();
                    state.context.lexical_environment = run_env;
                    state.context.variable_environment = run_env;
                }
                let mut state_ref = state.borrow_mut();
                let body = state_ref.body.clone();
                let Some(vm) = state_ref.vm.as_mut() else {
                    return Err(JsError::new(
                        ErrorKind::TypeError,
                        "async body has no VM".into(),
                    ));
                };
                // Cut 61: the certified super machinery resolves the home object
                // and this slot through `current_function` — set it for the whole
                // run (a certified async method can use `super`).
                vm.activation.current_function = Some(function_value);
                let outcome = if body.scope.is_some() {
                    // A certified body: fill the frame (params from the call's
                    // args, the this slot) and the capture context, then run the
                    // compiled machine code (looping on tail replacements).
                    vm.activation.body_context = Some(run_env);
                    if let Some(scope) = &body.scope {
                        vm.setup_certified_frame(scope, args, bound_this)?;
                    }
                    let mut body_rc = body.clone();
                    let result = crate::jit::run_jit_body_loop(agent, vm, &mut body_rc);
                    state_ref.body = body_rc;
                    result?
                } else {
                    vm.start(agent, &body)?
                };
                drop(state_ref);
                match outcome {
                    VmOutcome::Completed(completion) => {
                        agent.roots.execution_context_stack.pop();
                        settle_async_completion(agent, &state, completion)?;
                    }
                    VmOutcome::Suspended(Suspension::Await(value)) => {
                        save_await_site(agent, &state);
                        agent.roots.execution_context_stack.pop();
                        attach_await(agent, &state, value)?;
                    }
                    // `run_inner`'s driver consumes tail calls internally; an
                    // escaped one is an internal invariant violation.
                    VmOutcome::TailCall(_) => {
                        return Err(JsError::new(
                            ErrorKind::TypeError,
                            "tail call escaped the async driver".into(),
                        ));
                    }
                    // `run_inner`'s driver performs a withdrawn call before the
                    // body can complete; an escaped one is an internal invariant
                    // violation.
                    VmOutcome::Call => {
                        return Err(JsError::new(
                            ErrorKind::TypeError,
                            "withdrawn call escaped the async driver".into(),
                        ));
                    }
                    VmOutcome::Suspended(_) => {
                        return Err(JsError::new(
                            ErrorKind::TypeError,
                            "async function suspended on a non-await point".into(),
                        ));
                    }
                    VmOutcome::Paused(_) => return Err(crate::ir::pause_without_run()),
                }
                Ok(capability.promise)
            };
        match run(&mut live_state) {
            Ok(value) => Ok(value),
            Err(error) => {
                agent.roots.execution_context_stack.pop();
                if let Some(state) = &live_state {
                    release_resume_handlers(agent, state);
                    release_state_vm(agent, state);
                }
                let rejection = crate::promise::error_value(agent, &error);
                // The reason is a bare Value across the reject dispatch, which
                // allocates; a precise-root collection would sweep it before
                // the promise record stores it.
                let mut roots = crux::heap::RootScope::new();
                roots.root_value(rejection);
                crate::promise::reject_capability(agent, &capability, rejection)?;
                Ok(capability.promise)
            }
        }
    })()
}

/// Keep where a suspension came to rest on the state's own context.
///
/// The site is published on the *running* context (`Vm::set_site` — the `Step::Await`
/// lowering stamps its span), which is the frame that is about to be popped, so
/// without this the position would be dropped with it. V8 reads the same thing
/// back off the suspended generator object when it appends an async frame
/// (`GetGeneratorBytecodeOffset`), so a body's awaiting frame reports the await
/// it is at.
pub(crate) fn save_await_site(agent: &Agent, state: &Rc<RefCell<AsyncFunctionState>>) {
    if let Some(position) = agent
        .roots
        .execution_context_stack
        .last()
        .and_then(|c| c.position)
    {
        state.borrow_mut().context.position = Some(position);
    }
}

/// Attach the Await reactions (spec 27.6.3.1): resume the VM on fulfillment
/// or rejection of the awaited value.
pub(crate) fn attach_await(
    agent: &mut Agent,
    state: &Rc<RefCell<AsyncFunctionState>>,
    value: Value,
) -> Result<(), JsError> {
    // `Await` of a primitive builds the spec's intermediate promise only so
    // `PerformPromiseThen` can enqueue one reaction job. Nothing else can see
    // that promise: `PromiseResolve(%Promise%, primitive)` runs no user code,
    // and a fulfilled, never-exposed promise produces no rejection-tracker
    // event a host could correlate. With no promise hook installed, enqueue
    // the resumption directly — same queue position, same
    // `current_task_promise` — and skip the promise object, the two handler
    // functions and the reaction record. An object/function awaitable (a
    // thenable) and any realm with a hook installed take the full path.
    if !matches!(value.kind(), ValueKind::Object(_) | ValueKind::Function(_))
        && !realm_has_promise_hooks(agent)
    {
        let realm = agent.current_realm().ok();
        let promise = state.borrow().promise;
        // Root the state for the GC: the job closure below holds it as a Rust
        // `Rc`, which the conservative closure scan cannot follow into the
        // state's `Value`s.
        agent
            .roots
            .await_states
            .borrow_mut()
            .insert(Rc::as_ptr(state) as usize as u64, state.clone());
        let state = state.clone();
        agent.enqueue_promise_job(realm, move |agent| {
            let saved = agent.roots.current_task_promise.get();
            agent.roots.current_task_promise.set(Some(promise));
            let result = resume_state(agent, state, false, value);
            agent.roots.current_task_promise.set(saved);
            result
        });
        return Ok(());
    }
    let promise_ctor = agent
        .current_realm()?
        .intrinsics
        .promise_constructor()
        .unwrap_or(Value::Undefined);
    let promise = crate::promise::promise_resolve(agent, &promise_ctor, value)?;
    // The intermediate promise and the first resume handler are only Rust
    // locals across the handler allocations and `perform_promise_then`.
    let mut roots = crux::heap::RootScope::new();
    roots.root_value(promise);
    let cached = {
        let state = state.borrow();
        match (state.resume_ok, state.resume_err) {
            (Some(ok), Some(err)) => Some((ok, err)),
            _ => None,
        }
    };
    let (on_fulfilled, on_rejected) = match cached {
        Some(pair) => pair,
        None => {
            let ok = make_resume_handler(agent, state.clone(), false);
            roots.root_value(ok);
            let err = make_resume_handler(agent, state.clone(), true);
            let mut state = state.borrow_mut();
            state.resume_ok = Some(ok);
            state.resume_err = Some(err);
            (ok, err)
        }
    };
    crate::promise::perform_promise_then(
        agent,
        &promise,
        Some(on_fulfilled),
        Some(on_rejected),
        None,
    )?;
    Ok(())
}

/// Whether the running realm has any promise hook installed (the guard for
/// [`attach_await`]'s primitive shortcut).
fn realm_has_promise_hooks(agent: &Agent) -> bool {
    agent
        .current_realm()
        .is_ok_and(|realm| !realm.promise_hooks.borrow().is_empty())
}

/// Remove this call's resume handlers from the agent's table (see
/// [`settle_async_completion`]). The entries are keyed by the handler
/// functions' ids, and the handler pair is reused for every await of the same
/// call, so two removals cover the whole call.
fn release_resume_handlers(agent: &Agent, state: &Rc<RefCell<AsyncFunctionState>>) {
    let (ok, err) = {
        let state = state.borrow();
        (state.resume_ok, state.resume_err)
    };
    if ok.is_none() && err.is_none() {
        return;
    }
    let mut table = agent.roots.async_resume.borrow_mut();
    for handler in [ok, err].into_iter().flatten() {
        if let ValueKind::Function(function) = handler.kind() {
            table.remove(&function.id());
        }
    }
}

fn make_resume_handler(
    agent: &mut Agent,
    state: Rc<RefCell<AsyncFunctionState>>,
    is_reject: bool,
) -> Value {
    let closure = Function::create_internal_builtin(
        Box::new(|_, _, _| {
            Err(JsError::new(
                ErrorKind::TypeError,
                "async resume handler must be called through the agent".into(),
            ))
        }),
        None,
    );
    agent
        .roots
        .async_resume
        .borrow_mut()
        .insert(closure.id(), ResumeHandler { state, is_reject });
    Value::Function(closure)
}

/// Dispatch a resume handler by identity.
pub fn dispatch_resume(
    agent: &mut Agent,
    callee: &Value,
    args: &[Value],
) -> Option<Result<Value, JsError>> {
    let ValueKind::Function(function) = callee.kind() else {
        return None;
    };
    let entry = agent
        .roots
        .async_resume
        .borrow()
        .get(&function.id())
        .cloned()?;
    Some(resume_async(agent, entry, args))
}

fn resume_async(agent: &mut Agent, entry: ResumeHandler, args: &[Value]) -> Result<Value, JsError> {
    let value = args.first().cloned().unwrap_or(Value::Undefined);
    resume_state(agent, entry.state, entry.is_reject, value)
}

/// Resume a suspended async body with the settled await value. Both the
/// reaction handler (a resumed `PromiseReaction`) and the hook-free primitive
/// shortcut in [`attach_await`] land here.
fn resume_state(
    agent: &mut Agent,
    state: Rc<RefCell<AsyncFunctionState>>,
    is_reject: bool,
    value: Value,
) -> Result<Value, JsError> {
    // The state owns the suspended Vm (and with it the body's block-scope
    // environments). Only the resume table roots it in the usual case; the
    // hook-free shortcut can reach here with the entry already released, so
    // root it for the whole resume.
    let mut state_roots = crux::heap::RootScope::new();
    state_roots.root(&state);
    state_roots.root_value(value);
    let resume = if is_reject {
        Resume::Throw(value)
    } else {
        Resume::Normal(value)
    };
    let context = state.borrow().context.clone();
    agent.roots.execution_context_stack.push(context);
    let body = state.borrow().body.clone();
    let scope_is_some = state.borrow().body.scope.is_some();
    let mut body_rc = body.clone();
    let outcome = {
        let mut state = state.borrow_mut();
        let Some(vm) = state.vm.as_mut() else {
            return Err(JsError::new(
                ErrorKind::TypeError,
                "resumed async body has no VM".into(),
            ));
        };
        if scope_is_some {
            // A certified body: re-enter the compiled machine code at the
            // continuation (the abrupt-rejection routing falls back to the
            // interpreter when the body has no compiled code).
            crate::jit::run_jit_resume_loop(agent, vm, &mut body_rc, resume)
        } else {
            vm.run_abrupt(agent, &body, resume)
        }
    };
    // The borrow above ends here; a tail call may have replaced the body.
    state.borrow_mut().body = body_rc;
    save_await_site(agent, &state);
    agent.roots.execution_context_stack.pop();
    let outcome = match outcome {
        Ok(outcome) => outcome,
        // A step error in a resumed body rejects the function's promise — the
        // await reaction must not surface a synchronous throw.
        Err(error) => {
            let (promise, resolve, reject) = {
                let state = state.borrow();
                (state.promise, state.resolve, state.reject)
            };
            let capability = crate::promise::PromiseCapability {
                promise,
                resolve,
                reject,
            };
            let rejection = crate::promise::error_value(agent, &error);
            crate::promise::reject_capability(agent, &capability, rejection)?;
            // The body can never resume again: drop the reused resume-handler
            // entries and the hook-free await edge, and hand its VM back rather
            // than leaving the state (and its Vm) reachable from the tables.
            release_resume_handlers(agent, &state);
            release_state_vm(agent, &state);
            return Ok(promise);
        }
    };
    match outcome {
        VmOutcome::Suspended(Suspension::Await(value)) => {
            attach_await(agent, &state, value)?;
        }
        // `run_inner`'s driver consumes tail calls internally; an escaped one
        // is an internal invariant violation.
        VmOutcome::TailCall(_) => {
            return Err(JsError::new(
                ErrorKind::TypeError,
                "tail call escaped the async driver".into(),
            ));
        }
        // `run_inner`'s driver performs a withdrawn call before the body can
        // complete; an escaped one is an internal invariant violation.
        VmOutcome::Call => {
            return Err(JsError::new(
                ErrorKind::TypeError,
                "withdrawn call escaped the async driver".into(),
            ));
        }
        VmOutcome::Suspended(_) => {
            return Err(JsError::new(
                ErrorKind::TypeError,
                "async function suspended on a non-await point".into(),
            ));
        }
        VmOutcome::Paused(_) => return Err(crate::ir::pause_without_run()),
        VmOutcome::Completed(completion) => {
            settle_async_completion(agent, &state, completion)?;
        }
    }
    Ok(Value::Undefined)
}

/// Settle the async function's promise with the body completion, disposing
/// the body's `using` resources first (spec 15.8.5.2 steps 9-11). Async
/// resources suspend through the job queue: the driver folds each disposal
/// into the completion and settles the promise when the stack drains.
fn settle_async_completion(
    agent: &mut Agent,
    state: &Rc<RefCell<AsyncFunctionState>>,
    completion: Completion,
) -> Result<(), JsError> {
    // The saved context/environment and the promise capability live only in
    // this `Rc` here; the caller has already popped the running context.
    let mut roots = crux::heap::RootScope::new();
    {
        let state = state.borrow();
        roots.root_value(state.promise);
        roots.root_value(state.resolve);
        roots.root_value(state.reject);
        roots.root(&state.context);
        if let Some(vm) = state.vm.as_ref() {
            roots.root_box(vm.activation.lexical_env);
        }
    }
    // The completion (a `throw`'s value, or a `return`'s) is a Rust local across
    // `release_resume_handlers` and any `using` disposal below, both of which
    // allocate; a heap completion (the thrown error) is otherwise swept and the
    // promise then rejected with a dangling value — the `--gc-stress`
    // `PromiseData -> JsObject` audit miss on `disposeAsync`.
    roots.root(&completion);
    // The body has completed, so no await can resume it again: drop the two
    // `async_resume` entries this call built. `dispatch_resume` never removes
    // them, and each entry holds the whole state (Vm, promise, body,
    // environment) alive, so without this every completed async call leaks one.
    release_resume_handlers(agent, state);
    let resources = {
        let state = state.borrow();
        state.vm.as_ref().map_or_else(Vec::new, |vm| {
            vm.activation.lexical_env.drain_disposable_resources()
        })
    };
    let result = if resources.is_empty() {
        settle_async(agent, state, completion).map(|_| ())
    } else {
        let (promise, resolve, reject) = {
            let state = state.borrow();
            (state.promise, state.resolve, state.reject)
        };
        crate::builtins::disposable::dispose_async_body_resources(
            agent,
            resources,
            completion,
            crate::builtins::disposable::AsyncBodySettlement::Function {
                promise,
                resolve,
                reject,
            },
        )
    };
    // The body can never run again, so hand its value stack back to the pool
    // instead of holding the 512 KB reservation until the state drops.
    release_state_vm(agent, state);
    result
}

/// Return the state's `Vm` to the agent's pool. Its persistent frame is dead
/// once the body completed; `None` is the terminal shape, so a disposal job
/// still holding the state sees no VM rather than a half-reset one.
fn release_state_vm(agent: &mut Agent, state: &Rc<RefCell<AsyncFunctionState>>) {
    // The hook-free await shortcut's GC edge (see `AgentRoots::await_states`);
    // a no-op for a state that never took it.
    agent
        .roots
        .await_states
        .borrow_mut()
        .remove(&(Rc::as_ptr(state) as usize as u64));
    if let Some(vm) = state.borrow_mut().vm.take() {
        agent.return_vm(vm);
    }
}

/// Resolve or reject the async function's promise with the body completion.
fn settle_async(
    agent: &mut Agent,
    state: &Rc<RefCell<AsyncFunctionState>>,
    completion: Completion,
) -> Result<Value, JsError> {
    // A module body's completion settles the module record too (status,
    // evaluation error, and async-parent propagation, spec 16.2.2.5).
    if let Some(module) = state.borrow().module {
        crate::module::finish_module_evaluation(agent, &module, state, completion)?;
        return Ok(Value::Undefined);
    }
    let (promise, resolve, reject) = {
        let state = state.borrow();
        (state.promise, state.resolve, state.reject)
    };
    let capability = crate::promise::PromiseCapability {
        promise,
        resolve,
        reject,
    };
    match completion {
        // Only a `return` completion carries a value; a normal completion
        // resolves the promise with *undefined*.
        Completion::Return(value) => {
            crate::promise::settle_capability(agent, &capability, value)?;
        }
        Completion::Normal(_) | Completion::Empty => {
            crate::promise::settle_capability(agent, &capability, Value::Undefined)?;
        }
        Completion::Throw(value) => {
            crate::promise::reject_capability(agent, &capability, value)?;
        }
        Completion::Break { .. } | Completion::Continue { .. } => {
            crate::promise::reject_capability(
                agent,
                &capability,
                Value::String(Handle::new(JsString::from_utf8(
                    "Illegal control flow in an async body",
                ))),
            )?;
        }
    }
    Ok(Value::Undefined)
}

/// Create the AsyncFromSyncIterator object for a sync iterator (spec
/// 27.1.4.1): `next`/`return`/`throw` wrap the sync methods and return
/// resolved promises.
pub fn async_from_sync_iterator(
    agent: &mut Agent,
    sync: &IteratorRecord,
) -> Result<Handle<JsObject>, JsError> {
    // Root the record before the wrapper's own allocation: `ordinary_object_create`
    // resolves the canonical map, which allocates and can sweep the record (it
    // is only the caller's Rust local until the wrapper's table entry exists).
    let mut roots = crux::heap::RootScope::new();
    roots.root(sync);
    // AsyncFromSyncIterator inherits %AsyncIterator.prototype% (spec
    // 27.1.4.1) so the async iterator helpers are reachable on it.
    let proto = agent
        .current_realm()
        .ok()
        .and_then(|realm| realm.intrinsics.get("%AsyncIterator.prototype%"))
        .and_then(|value| crate::context::as_object(&value));
    let object = JsObject::ordinary_object_create(proto);
    // The wrapper object is only a Rust local across the method closures'
    // creation and the property defines.
    roots.root_box(object);
    for method in [
        AsyncFromSyncMethod::Next,
        AsyncFromSyncMethod::Return,
        AsyncFromSyncMethod::Throw,
    ] {
        let closure = Function::create_builtin(
            Some(JsString::from_utf8(method.name())),
            1,
            Box::new(|_, _, _| {
                Err(JsError::new(
                    ErrorKind::TypeError,
                    "AsyncFromSyncIterator method must be called through the agent".into(),
                ))
            }),
            None,
            None,
        )?;
        agent.roots.async_from_sync.borrow_mut().insert(
            closure.id(),
            Rc::new(AsyncFromSyncEntry {
                sync: sync.clone(),
                method,
            }),
        );
        object.create_data_property(
            &JsString::from_utf8(method.name()),
            Value::Function(closure),
        )?;
    }
    Ok(object)
}

/// Dispatch an AsyncFromSyncIterator method by identity.
pub fn dispatch_async_from_sync(
    agent: &mut Agent,
    callee: &Value,
    args: &[Value],
) -> Option<Result<Value, JsError>> {
    let ValueKind::Function(function) = callee.kind() else {
        return None;
    };
    let entry = agent
        .roots
        .async_from_sync
        .borrow()
        .get(&function.id())
        .cloned()?;
    Some(run_async_from_sync(agent, entry, args))
}

/// The continuation state of an AsyncFromSyncIterator value-unwrap (spec
/// 27.1.5.4): `done` was already read from the sync result, and the closure
/// settles the wrapper's capability once the value's promise settles.
#[derive(Debug, Clone)]
pub struct AsyncFromSyncContinuationEntry {
    pub capability: PromiseCapability,
    pub sync: IteratorRecord,
    pub done: bool,
    pub is_reject: bool,
    pub close_on_rejection: bool,
}

impl Trace for AsyncFromSyncContinuationEntry {
    fn trace(&self, visit: &mut dyn FnMut(GcAny)) {
        self.capability.trace(visit);
        self.sync.trace(visit);
    }
}

/// Run one AsyncFromSyncIterator method (spec 27.1.5.2): call the sync
/// method, then AsyncFromSyncIteratorContinuation — the wrapper's promise
/// resolves with `{ value, done }` where `value` is promise-unwrapped (and,
/// on rejection, the sync iterator is closed when the result was not done).
fn run_async_from_sync(
    agent: &mut Agent,
    entry: Rc<AsyncFromSyncEntry>,
    args: &[Value],
) -> Result<Value, JsError> {
    let promise_ctor = agent
        .current_realm()?
        .intrinsics
        .promise_constructor()
        .unwrap_or(Value::Undefined);
    let capability = new_promise_capability(agent, &promise_ctor)?;
    // The capability and the sync record are held only in this frame across
    // the user-code `next`/`return`/`throw` calls below; the wrapper's table
    // entry usually roots the record, but the capability has no other holder.
    let mut roots = crux::heap::RootScope::new();
    roots.root(&capability);
    let promise = capability.promise;
    let sync = entry.sync.clone();
    roots.root(&sync);
    let method = entry.method;
    let result = match method {
        AsyncFromSyncMethod::Next => {
            let next = crate::expr::iterator_next_method(agent, &sync)?;
            crate::function::call(agent, &next, sync.iterator, args)
        }
        AsyncFromSyncMethod::Return => {
            let return_method = crate::context::get_property(
                agent,
                &sync.iterator,
                &JsString::from_utf8("return"),
                sync.iterator,
            )?;
            if is_callable(&return_method) {
                crate::function::call(agent, &return_method, sync.iterator, args)
            } else {
                // spec 27.1.5.2.2 steps 8-9: no return method resolves with
                // `{ value: (the argument), done: true }` directly.
                let result = JsObject::ordinary_object_create(None);
                roots.root_box(result);
                result.create_data_property(
                    &JsString::from_utf8("value"),
                    args.first().cloned().unwrap_or(Value::Undefined),
                )?;
                result.create_data_property(&JsString::from_utf8("done"), Value::Boolean(true))?;
                crate::function::call(
                    agent,
                    &capability.resolve,
                    Value::Undefined,
                    &[Value::Object(result)],
                )?;
                return Ok(promise);
            }
        }
        AsyncFromSyncMethod::Throw => {
            let throw_method = crate::context::get_property(
                agent,
                &sync.iterator,
                &JsString::from_utf8("throw"),
                sync.iterator,
            )?;
            if is_callable(&throw_method) {
                crate::function::call(agent, &throw_method, sync.iterator, args)
            } else {
                // spec 27.1.5.2.3 steps 8-9: no throw method closes the
                // iterator (for finally blocks) and rejects with a TypeError.
                if let Err(error) = crate::expr::iterator_close(agent, &sync) {
                    let rejection = crate::promise::error_value(agent, &error);
                    crate::function::call(
                        agent,
                        &capability.reject,
                        Value::Undefined,
                        &[rejection],
                    )?;
                    return Ok(promise);
                }
                let error =
                    JsError::new(ErrorKind::TypeError, "iterator has no throw method".into());
                let rejection = crate::promise::error_value(agent, &error);
                crate::function::call(agent, &capability.reject, Value::Undefined, &[rejection])?;
                return Ok(promise);
            }
        }
    };
    let result = match result {
        Ok(result) => result,
        Err(error) => {
            // IfAbruptRejectPromise (spec 27.1.5.2.1 step 6): the wrapper's
            // promise rejects instead of throwing.
            let rejection = crate::promise::error_value(agent, &error);
            crate::function::call(agent, &capability.reject, Value::Undefined, &[rejection])?;
            return Ok(promise);
        }
    };
    // The sync result is only a Rust local while its `done`/`value` properties
    // are read (each may run a getter and allocate).
    roots.root_value(result);
    if !matches!(result.kind(), ValueKind::Object(_) | ValueKind::Function(_)) {
        // spec 27.1.5.2.2/3: a non-object result rejects with a fresh
        // TypeError.
        let error = JsError::new(
            ErrorKind::TypeError,
            "iterator result is not an object".into(),
        );
        let rejection = crate::promise::error_value(agent, &error);
        crate::function::call(agent, &capability.reject, Value::Undefined, &[rejection])?;
        return Ok(promise);
    }
    // AsyncFromSyncIteratorContinuation (spec 27.1.5.4) steps 2-5.
    let done =
        match crate::context::get_property(agent, &result, &JsString::from_utf8("done"), result) {
            Ok(done) => crux::convert::to_boolean(&done),
            Err(error) => {
                let rejection = crate::promise::error_value(agent, &error);
                crate::function::call(agent, &capability.reject, Value::Undefined, &[rejection])?;
                return Ok(promise);
            }
        };
    let value =
        match crate::context::get_property(agent, &result, &JsString::from_utf8("value"), result) {
            Ok(value) => value,
            Err(error) => {
                let rejection = crate::promise::error_value(agent, &error);
                crate::function::call(agent, &capability.reject, Value::Undefined, &[rejection])?;
                return Ok(promise);
            }
        };
    // Steps 6-7: a throwing PromiseResolve (e.g. a broken promise) closes
    // the sync iterator when the result was not done. AsyncIteratorClose
    // with the throw completion: the original error wins, so a throwing
    // `return` (or a non-object `return` result) is swallowed (spec
    // 27.1.5.4 steps 5-6).
    let close_on_rejection = method != AsyncFromSyncMethod::Return;
    let value_wrapper = match promise_resolve(agent, &promise_ctor, value) {
        Ok(promise) => promise,
        Err(error) => {
            if !done && close_on_rejection {
                let _ = crate::expr::iterator_close_throw(agent, &sync);
            }
            let rejection = crate::promise::error_value(agent, &error);
            crate::function::call(agent, &capability.reject, Value::Undefined, &[rejection])?;
            return Ok(promise);
        }
    };
    roots.root_value(value_wrapper);
    // Steps 8-11: unwrap the value; on rejection, close the sync iterator
    // (spec 27.1.5.4 steps 10-11) when the result was not done.
    for is_reject in [false, true] {
        if is_reject && (done || !close_on_rejection) {
            continue;
        }
        let closure = Function::create_builtin(
            Some(JsString::from_utf8("")),
            1,
            Box::new(|_, _, _| {
                Err(JsError::new(
                    ErrorKind::TypeError,
                    "async-from-sync continuation must be called through the agent".into(),
                ))
            }),
            None,
            None,
        )?;
        agent
            .roots
            .async_from_sync_continuations
            .borrow_mut()
            .insert(
                closure.id(),
                Rc::new(AsyncFromSyncContinuationEntry {
                    capability: capability.clone(),
                    sync: sync.clone(),
                    done,
                    is_reject,
                    close_on_rejection,
                }),
            );
        let handler = Value::Function(closure);
        let (on_fulfilled, on_rejected) = if is_reject {
            (None, Some(handler))
        } else {
            (Some(handler), None)
        };
        perform_promise_then(agent, &value_wrapper, on_fulfilled, on_rejected, None)?;
    }
    Ok(promise)
}

/// Dispatch an AsyncFromSyncIterator value-unwrap continuation by identity.
pub fn dispatch_async_from_sync_continuation(
    agent: &mut Agent,
    callee: &Value,
    args: &[Value],
) -> Option<Result<Value, JsError>> {
    let ValueKind::Function(function) = callee.kind() else {
        return None;
    };
    let entry = agent.async_from_sync_continuation(function.id())?;
    Some(resume_async_from_sync_continuation(agent, entry, args))
}

fn resume_async_from_sync_continuation(
    agent: &mut Agent,
    entry: Rc<AsyncFromSyncContinuationEntry>,
    args: &[Value],
) -> Result<Value, JsError> {
    let value = args.first().cloned().unwrap_or(Value::Undefined);
    if entry.is_reject {
        // The yielded value rejected: close the sync iterator when the
        // result was not done, then reject the wrapper's promise.
        // AsyncIteratorClose with a throw completion (spec 27.1.5.4 steps
        // 13-14): the original rejection wins, so a throwing or non-object
        // `return` result is swallowed.
        if !entry.done && entry.close_on_rejection {
            let _ = crate::expr::iterator_close_throw(agent, &entry.sync);
        }
        crate::function::call(agent, &entry.capability.reject, Value::Undefined, &[value])?;
        return Ok(Value::Undefined);
    }
    let result = JsObject::ordinary_object_create(None);
    // The fresh result object is a Rust local across its own property defines.
    let mut roots = crux::heap::RootScope::new();
    roots.root_box(result);
    result.create_data_property(&JsString::from_utf8("value"), value)?;
    result.create_data_property(&JsString::from_utf8("done"), Value::Boolean(entry.done))?;
    crate::function::call(
        agent,
        &entry.capability.resolve,
        Value::Undefined,
        &[Value::Object(result)],
    )?;
    Ok(Value::Undefined)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::promise::PromiseState;

    fn number(value: f64) -> Value {
        Value::Number(value)
    }

    /// Run a script whose final expression is a promise, drain the jobs, and
    /// return the settled value.
    fn settle(source: &str) -> Result<Value, JsError> {
        let mut agent = Agent::new();
        agent.initialize_host_defined_realm().unwrap();
        let value = agent.run_script(source)?;
        agent.run_jobs()?;
        let ValueKind::Object(obj) = value.kind() else {
            return Ok(value);
        };
        let Some(data) = agent.promise_data(&obj) else {
            return Ok(value);
        };
        match &data.borrow().state {
            PromiseState::Fulfilled(v) => Ok(*v),
            PromiseState::Rejected(v) => Ok(*v),
            PromiseState::Pending { .. } => Err(JsError::new(
                ErrorKind::TypeError,
                "promise still pending".into(),
            )),
        }
    }

    fn table_stats(source: &str) -> (usize, usize, usize) {
        let mut agent = Agent::new();
        agent.initialize_host_defined_realm().unwrap();
        agent.run_script(source).unwrap();
        agent.run_jobs().unwrap();
        (
            agent.roots.vm_pool.borrow().len(),
            agent.roots.async_resume.borrow().len(),
            agent.roots.await_states.borrow().len(),
        )
    }

    #[test]
    fn async_certified_this_sloppy_and_strict() {
        assert_eq!(
            settle("'use strict'; async function f() { return this; } f.call(7)").unwrap(),
            number(7.0)
        );
        assert_eq!(
            settle("async function f() { return this instanceof Number && this.valueOf() === 7; } f.call(7)")
                .unwrap(),
            Value::Boolean(true)
        );
    }

    #[test]
    fn async_certified_closure_captures_body_bindings() {
        assert_eq!(
            settle(
                "async function f(a) { let y = 2; await Promise.resolve(0); return function () { return a + y; }; } \
                 f(3).then(function (inner) { return inner(); })"
            )
            .unwrap(),
            number(5.0)
        );
    }

    #[test]
    fn async_certified_params_arguments_and_new_target() {
        assert_eq!(
            settle("async function f(a, b) { await 0; return a + b + arguments[0]; } f(2, 3)")
                .unwrap(),
            number(7.0)
        );
        assert_eq!(
            settle("async function f() { return new.target; } f()").unwrap(),
            Value::Undefined
        );
    }

    #[test]
    fn async_suspended_frame_is_carved_with_args_across_awaits() {
        let mut agent = Agent::new();
        agent.initialize_host_defined_realm().unwrap();
        let promise = agent
            .run_script(
                "async function f(a, b) { \
                   let local = { sum: a + b }; \
                   let r = await 1; \
                   let s = await (r + 1); \
                   return this.tag + ':' + local.sum + ':' + arguments[1] + ':' + s; \
                 } \
                 f.call({ tag: 'T' }, 1, 2)",
            )
            .unwrap();
        let state = {
            let map = agent.roots.await_states.borrow();
            assert_eq!(map.len(), 1, "expected one suspended await state");
            map.values().next().cloned().expect("await state")
        };
        let (frame, scope_frame_size, argc) = {
            let state = state.borrow();
            let vm = state.vm.as_ref().expect("suspended vm");
            let frame = *vm.current_frame().expect("suspended frame");
            let scope = state.body.scope.as_ref().expect("certified scope");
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
        agent.run_jobs().unwrap();
        let ValueKind::Object(obj) = promise.kind() else {
            panic!("not a promise");
        };
        let data = agent.promise_data(&obj).unwrap();
        let state = data.borrow();
        let PromiseState::Fulfilled(value) = state.state else {
            panic!("promise did not fulfill: {:?}", state.state);
        };
        assert_eq!(
            value,
            Value::String(Handle::new(JsString::from_utf8("T:3:2:2")))
        );
    }

    #[test]
    fn async_suspended_frame_and_recorded_args_survive_gc_stress() {
        let mut agent = Agent::new();
        agent.initialize_host_defined_realm().unwrap();
        agent.set_gc_stress(true);
        agent
            .run_script(
                "var out = ''; \
                 async function f(a) { \
                   let local = { tag: 'local-' + a }; \
                   await 1; \
                   var junk = []; \
                   for (var i = 0; i < 16; i++) { junk.push({ i: i, s: 'j' + i }); } \
                   await 2; \
                   out = local.tag + ':' + this.tag + ':' + arguments[1].v + ':' + arguments[0]; \
                 } \
                 var p = f.call({ tag: 'T' }, 'A', { v: 'B' });",
            )
            .unwrap();
        agent
            .run_script(
                "var more = []; \
                 for (var i = 0; i < 64; i++) { more.push({ i: i, s: 'x' + i }); }",
            )
            .unwrap();
        agent.run_jobs().unwrap();
        let out = agent.run_script("out").unwrap();
        assert_eq!(
            out,
            Value::String(Handle::new(JsString::from_utf8("local-A:T:B:A")))
        );
    }

    #[test]
    fn async_rejections_release_resume_handlers_and_vms() {
        let (baseline_pool, baseline_resume, baseline_await) = table_stats("1");
        assert_eq!((baseline_resume, baseline_await), (0, 0));
        // A throw in the first (synchronous) segment takes the error path in
        // `call_async_function` after the state and its Vm were created.
        let (pool, resume, await_states) = table_stats(
            "for (var i = 0; i < 32; i++) { async function f() { throw 'x'; } f().catch(function () {}); }",
        );
        assert_eq!(
            resume, 0,
            "a throwing async call leaked async_resume entries"
        );
        assert_eq!(await_states, 0);
        assert_eq!(
            pool,
            baseline_pool + 1,
            "a throwing async call did not return its Vm"
        );
        // A throw after an await that built the cached handler pair takes the
        // `resume_state` error path; the loop keeps at most two Vms alive.
        let (pool, resume, await_states) = table_stats(concat!(
            "(async function () {",
            "  for (var i = 0; i < 32; i++) {",
            "    async function f() { await Promise.resolve(1); throw 'x'; }",
            "    await f().catch(function () {});",
            "  }",
            "})()"
        ));
        assert_eq!(
            resume, 0,
            "a throwing resumed async call leaked async_resume entries"
        );
        assert_eq!(await_states, 0);
        assert_eq!(
            pool,
            baseline_pool + 2,
            "a throwing resumed async call did not return its Vm"
        );
        // Awaiting to completion keeps the same balance and bounded pool.
        let (pool, resume, await_states) = table_stats(concat!(
            "(async function () {",
            "  for (var i = 0; i < 32; i++) {",
            "    async function f() { await Promise.resolve(1); return 1; }",
            "    await f();",
            "  }",
            "})()"
        ));
        assert_eq!(resume, 0);
        assert_eq!(await_states, 0);
        assert_eq!(pool, baseline_pool + 2);
    }

    #[test]
    fn async_function_returns_a_promise() {
        let value = settle("async function f() { return 42; } f()").unwrap();
        assert_eq!(value, number(42.0));
    }

    #[test]
    fn async_function_with_await() {
        let value = settle("async function f() { var x = await 10; return x + 5; } f()").unwrap();
        assert_eq!(value, number(15.0));
    }

    #[test]
    fn a_hook_installed_realm_still_makes_the_intermediate_await_promise() {
        // `attach_await`'s primitive shortcut is guarded on "no promise hook
        // installed": with one, the spec's intermediate promise and its
        // reaction must still be built, so init/resolve (the promise) and
        // before/after (its reaction job) all run.
        let mut agent = Agent::new();
        let realm = agent.initialize_host_defined_realm().unwrap();
        let seen: Rc<RefCell<Vec<&'static str>>> = Default::default();
        let hook = |kind: &'static str| {
            let seen = seen.clone();
            Value::Function(
                Function::create_builtin(
                    Some(JsString::from_utf8("")),
                    1,
                    Box::new(move |_, _, _| {
                        seen.borrow_mut().push(kind);
                        Ok(Value::Undefined)
                    }),
                    None,
                    None,
                )
                .expect("hook"),
            )
        };
        {
            let mut hooks = realm.promise_hooks.borrow_mut();
            hooks.init = Some(hook("init"));
            hooks.before = Some(hook("before"));
            hooks.after = Some(hook("after"));
            hooks.resolve = Some(hook("resolve"));
        }
        let promise = agent
            .run_script("async function f() { await 1; return 2; } f()")
            .unwrap();
        agent.run_jobs().unwrap();
        let ValueKind::Object(object) = promise.kind() else {
            panic!("the async call did not return a promise");
        };
        let data = agent.promise_data(&object).expect("a promise");
        match &data.borrow().state {
            PromiseState::Fulfilled(value) => assert_eq!(*value, number(2.0)),
            other => panic!("the promise did not fulfill: {other:?}"),
        }
        let seen = seen.borrow();
        for kind in ["init", "resolve", "before", "after"] {
            assert!(seen.contains(&kind), "{kind} did not run: {seen:?}");
        }
    }

    #[test]
    fn async_function_body_completion_is_the_resolve_value() {
        // The promise resolves with the body's completion (spec 27.7.4.1
        // AsyncFunctionStart): only a `return` completion carries a value;
        // any other normal completion resolves with *undefined*.
        assert_eq!(
            settle("async function f() { await 1; } f()").unwrap(),
            Value::Undefined
        );
        assert_eq!(
            settle("async function f() { 5; } f()").unwrap(),
            Value::Undefined
        );
        assert_eq!(
            settle("async function f() { return 5; } f()").unwrap(),
            number(5.0)
        );
    }

    #[test]
    fn async_rejection_propagates() {
        let value = settle(
            "async function f() { throw 'bad'; } f().catch(function (e) { return 'caught:' + e; })",
        )
        .unwrap();
        assert_eq!(
            value,
            Value::String(Handle::new(JsString::from_utf8("caught:bad")))
        );
    }

    #[test]
    fn await_rejection_throws_in_the_body() {
        let value = settle(
            "async function f() { try { await Promise.reject('boom'); } catch (e) { return e + '!'; } } f()",
        )
        .unwrap();
        assert_eq!(
            value,
            Value::String(Handle::new(JsString::from_utf8("boom!")))
        );
    }

    #[test]
    fn async_awaits_thenables_and_promises() {
        assert_eq!(
            settle("async function f() { return await { then: function (r) { r(77); } }; } f()",)
                .unwrap(),
            number(77.0)
        );
        assert_eq!(
            settle("async function f() { return await Promise.resolve(5); } f()",).unwrap(),
            number(5.0)
        );
    }

    #[test]
    fn async_arrow_functions() {
        assert_eq!(settle("var f = async () => 7; f()").unwrap(), number(7.0));
        assert_eq!(
            settle("var f = async () => await 8; f()").unwrap(),
            number(8.0)
        );
    }

    #[test]
    fn async_microtask_ordering() {
        // Await always yields to the microtask queue.
        let value = settle(
            "var order = ''; \
             async function f() { order += 'a'; await 1; order += 'c'; } \
             var p = f(); order += 'b'; \
             p.then(function () { return order; })",
        )
        .unwrap();
        assert_eq!(
            value,
            Value::String(Handle::new(JsString::from_utf8("abc")))
        );
    }

    #[test]
    fn async_methods_on_objects() {
        assert_eq!(
            settle("var o = { async m() { return this.x; }, x: 9 }; o.m()",).unwrap(),
            number(9.0)
        );
    }

    #[test]
    fn for_await_of_over_an_async_iterator() {
        // A hand-rolled async iterator over two values, exposed as a global
        // with `@@asyncIterator` (the Symbol builtin does not exist yet).
        let mut agent = Agent::new();
        agent.initialize_host_defined_realm().unwrap();
        let global = agent.running_context().unwrap().realm.global_object;
        global
            .create_data_property(&JsString::from_utf8("aiter"), async_iterable())
            .unwrap();
        let value = agent
            .run_script(
                "var out = ''; \
                 (async function () { \
                   for await (var v of aiter) { out += v + ';'; } \
                   return out; \
                 })()",
            )
            .unwrap();
        agent.run_jobs().unwrap();
        let ValueKind::Object(obj) = value.kind() else {
            panic!("not a promise");
        };
        let data = agent.promise_data(&obj).unwrap();
        let state = data.borrow();
        match &state.state {
            PromiseState::Fulfilled(v) => assert_eq!(
                v.clone(),
                Value::String(Handle::new(JsString::from_utf8("10;20;")))
            ),
            other => panic!("unexpected state {other:?}"),
        }
    }

    /// An object whose `@@asyncIterator` yields two resolved promises.
    fn async_iterable() -> Value {
        let count = std::cell::Cell::new(0u32);
        let next = crux::Function::create_builtin(
            Some(JsString::from_utf8("next")),
            0,
            Box::new(move |_, _, _| {
                let i = count.get() + 1;
                count.set(i);
                let result = crux::object::JsObject::ordinary_object_create(None);
                if i <= 2 {
                    result
                        .create_data_property(
                            &JsString::from_utf8("value"),
                            Value::Number((i * 10) as f64),
                        )
                        .unwrap();
                    result
                        .create_data_property(&JsString::from_utf8("done"), Value::Boolean(false))
                        .unwrap();
                } else {
                    result
                        .create_data_property(&JsString::from_utf8("value"), Value::Undefined)
                        .unwrap();
                    result
                        .create_data_property(&JsString::from_utf8("done"), Value::Boolean(true))
                        .unwrap();
                }
                // Resolved through the Await machinery (PromiseResolve wraps
                // plain values); the closure cannot reach the agent.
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
                &crux::property::PropertyKey::Symbol(crux::symbol::well_known("asyncIterator")),
                &crux::property::PropertyDescriptor::data(Value::Function(
                    crux::Function::create_builtin(
                        Some(JsString::from_utf8("[Symbol.asyncIterator]")),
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

    #[test]
    fn for_await_of_wraps_sync_iterators() {
        // A sync iterable is wrapped in AsyncFromSyncIterator.
        let mut agent = Agent::new();
        agent.initialize_host_defined_realm().unwrap();
        let global = agent.running_context().unwrap().realm.global_object;
        global
            .create_data_property(
                &JsString::from_utf8("iter"),
                iterable(vec![number(1.0), number(2.0)]),
            )
            .unwrap();
        let value = agent
            .run_script(
                "var out = ''; \
                 (async function () { \
                   for await (var v of iter) { out += v + ';'; } \
                   return out; \
                 })()",
            )
            .unwrap();
        agent.run_jobs().unwrap();
        let ValueKind::Object(obj) = value.kind() else {
            panic!("not a promise");
        };
        let data = agent.promise_data(&obj).unwrap();
        let state = data.borrow();
        match &state.state {
            PromiseState::Fulfilled(v) => {
                assert_eq!(
                    v.clone(),
                    Value::String(Handle::new(JsString::from_utf8("1;2;")))
                );
            }
            other => panic!("unexpected state {other:?}"),
        }
    }

    /// A native iterable over the given values (the `@@iterator` stand-in).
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
                    result
                        .create_data_property(&JsString::from_utf8("value"), values_clone[i])
                        .unwrap();
                    result
                        .create_data_property(&JsString::from_utf8("done"), Value::Boolean(false))
                        .unwrap();
                } else {
                    result
                        .create_data_property(&JsString::from_utf8("value"), Value::Undefined)
                        .unwrap();
                    result
                        .create_data_property(&JsString::from_utf8("done"), Value::Boolean(true))
                        .unwrap();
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
}
