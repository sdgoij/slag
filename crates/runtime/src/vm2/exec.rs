//! The VM2 dispatch loop.
//!
//! One `match` over the opcodes in [`super::bytecode::op`] over a contiguous
//! register window. VM2 calls grow the same register `Vec` and push a frame
//! onto VM2's own frame stack; builtins and non-VM2 callees go through
//! `crate::function::call`. Every active frame's constant pools and the shared
//! register window are registered with the collector, so an allocation inside
//! a builtin cannot sweep a value that only a register holds.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use crux::error::{ErrorKind, JsError};
use crux::handle::Handle;
use crux::heap::{GcAny, RootSource, Trace};
use crux::object::{INLINE_FIELDS, ObjectKind, PropertyKind};
use crux::property::PropertyKey;
use crux::string::JsString;
use crux::value::{Value, ValueKind};
use syntax::ast::{BinaryOp, Function as FunctionAst, UnaryOp};

use crate::class::{AccessorRequest, ClassFactory, ClassSlot, DefaultClassFactory};
use crate::context::{
    ExecutionContext, PrivateEnvironment, Reference, ReferenceBase, get_value,
    initialize_referenced_binding, put_value, resolve_binding_from,
};
use crate::env::{EnvRecord, EnvRef, new_declarative_environment};
use crate::flow::Completion;

use super::bytecode::{
    BindingCell, CallCell, Chunk, ClassSite, FunctionCreation, FunctionSource, FunctionTemplate,
    GlobalName, IntBindingTarget, MemberCell, ObjectSite, ObjectSiteKey, ObjectSiteKind,
    PrimitiveCell, ScriptSlotPair, SuperStep, op,
};

/// Run a compiled script body to completion and return the completion value.
pub fn run(agent: &mut crate::agent::Agent, chunk: Chunk) -> Result<Value, JsError> {
    let root = Rc::new(chunk);
    let base_env = agent.running_context()?.lexical_environment;
    let strict = root.strict;
    let registers = (root.registers as usize).max(1);
    let stack = vec![Value::Undefined; registers];
    let ints = vec![0.0f64; registers];
    let stack_root = Rc::new(StackRoot::new(&stack));
    let for_in_roots = Rc::new(ForInRoots::default());
    let for_of_roots = Rc::new(ForOfRoots::default());
    let var_ref_roots = Rc::new(VarRefRoots::default());
    let _root_guard = ActiveRootGuard::enter(
        &root,
        &stack_root,
        Rc::clone(&for_in_roots),
        Rc::clone(&for_of_roots),
        Rc::clone(&var_ref_roots),
    );
    let mut frames = Vec::with_capacity(4);
    frames.push(Frame {
        chunk: ChunkRef::Owned(Rc::clone(&root)),
        ip: 0,
        base: 0,
        env: base_env,
        base_env,
        env_stack_base: 0,
        ref_base: 0,
        return_dest: 0,
        flags: if strict { FRAME_STRICT } else { 0 },
        builder: BuilderState::new(),
        for_in: Vec::new(),
        for_in_base: 0,
        for_of_base: 0,
        handlers: Vec::new(),
        class_stack: Vec::new(),
    });
    let mut state = ExecState {
        stack,
        ints,
        frames,
        env_stack: Vec::with_capacity(4),
        pending_call: Vm2Call::empty(),
        stack_root,
        leaf_regs: [Value::Undefined; LEAF_REGISTERS],
        for_in_roots,
        for_of_roots,
        var_ref_roots,
    };
    register_hoisted(agent, &root, base_env, strict)?;
    let result = execute(agent, &mut state);
    let result = match result {
        Ok(value) => finish_script(agent, &base_env, Ok(Completion::Normal(value))),
        Err(error) => finish_script(agent, &base_env, Err(error)),
    };
    if result.is_err() {
        while let Some(frame) = state.frames.pop() {
            if frame.flags & FRAME_CONTEXT_PUSHED != 0 {
                agent.roots.execution_context_stack.pop();
            }
        }
    }
    result
}

fn error_with_throwable(agent: &mut crate::agent::Agent, error: JsError) -> JsError {
    if error.value.is_some() {
        return error;
    }
    match crate::builtins::error::to_throwable(agent, &error) {
        Ok(value) => error.with_value(value),
        Err(conversion) => conversion,
    }
}

/// Dispose the script's base environment (spec 16.1.6 step 11) with the
/// script's completion, folding a disposal throw into the completion.
fn finish_script(
    agent: &mut crate::agent::Agent,
    base_env: &EnvRef,
    completion: Result<Completion, JsError>,
) -> Result<Value, JsError> {
    let mut roots = crux::heap::RootScope::new();
    roots.root_box(*base_env);
    let completion = match completion {
        Ok(completion) => {
            roots.root(&completion);
            Ok(completion)
        }
        Err(error) => Err(error_with_throwable(agent, error)),
    };
    let completion = crate::eval::dispose_env_resources(agent, base_env, completion)?;
    crate::flow::completion_to_result(completion)
}

/// Dispose one environment for a normal exit; a throwing disposer becomes the
/// exit's abrupt completion.
fn dispose_env_normal(agent: &mut crate::agent::Agent, env: &EnvRef) -> Result<(), JsError> {
    if !env.has_disposable_resources() {
        return Ok(());
    }
    let mut roots = crux::heap::RootScope::new();
    roots.root_box(*env);
    let completion =
        crate::eval::dispose_env_resources(agent, env, Ok(Completion::Normal(Value::Undefined)))?;
    match completion {
        Completion::Normal(_) | Completion::Empty => Ok(()),
        Completion::Throw(value) => Err(crate::flow::uncaught_error(value)),
        _ => Err(malformed("invalid completion from resource disposal")),
    }
}

/// Dispose one environment while propagating `error`, converting an internal
/// error to its throwable value first so two throws fold into a
/// SuppressedError per DisposeResources (spec 9.4.3).
fn dispose_env_on_error(agent: &mut crate::agent::Agent, env: &EnvRef, error: JsError) -> JsError {
    if !env.has_disposable_resources() {
        return error;
    }
    let error = error_with_throwable(agent, error);
    let mut roots = crux::heap::RootScope::new();
    roots.root_box(*env);
    match crate::eval::dispose_env_resources(agent, env, Err(error)) {
        Err(error) => error,
        Ok(Completion::Throw(value)) => crate::flow::uncaught_error(value),
        Ok(other) => crate::flow::uncaught_error(other.value()),
    }
}

/// Dispose the active environments from `env` outward to (but excluding)
/// `target`, innermost first, folding every disposal error into `error`.
fn dispose_envs_to_target(
    agent: &mut crate::agent::Agent,
    mut env: EnvRef,
    target: &EnvRef,
    mut error: JsError,
) -> JsError {
    while !EnvRef::ptr_eq(env, *target) {
        let mut roots = crux::heap::RootScope::new();
        roots.root_box(env);
        roots.root_box(*target);
        if let Ok(mut context) = agent.running_context_mut() {
            context.lexical_environment = env;
        }
        error = dispose_env_on_error(agent, &env, error);
        let Some(outer) = env.outer() else {
            break;
        };
        env = outer;
    }
    error
}

/// Dispose the active environments a returning frame still holds above its
/// base environment, folding a disposal error into the return.
fn dispose_envs_for_return(
    agent: &mut crate::agent::Agent,
    mut env: EnvRef,
    base_env: &EnvRef,
    value: Value,
) -> Result<(), JsError> {
    let mut roots = crux::heap::RootScope::new();
    roots.root_box(*base_env);
    roots.root_value(value);
    let mut result: Result<Completion, JsError> = Ok(Completion::Return(value));
    while !EnvRef::ptr_eq(env, *base_env) {
        roots.root_box(env);
        if let Ok(mut context) = agent.running_context_mut() {
            context.lexical_environment = env;
        }
        result = crate::eval::dispose_env_resources(agent, &env, result);
        let Some(outer) = env.outer() else {
            break;
        };
        env = outer;
    }
    match result {
        Ok(Completion::Throw(value)) => Err(crate::flow::uncaught_error(value)),
        Ok(_) => Ok(()),
        Err(error) => Err(error),
    }
}

const FRAME_CONTEXT_PUSHED: u8 = 1;
const FRAME_STRICT: u8 = 2;
const FRAME_CONSTRUCT: u8 = 4;
const FRAME_DERIVED: u8 = 8;

const LEAF_REGISTERS: usize = 256;

const PRIMITIVE_NONE: u8 = 0;
const PRIMITIVE_STRING: u8 = 1;
const PRIMITIVE_NUMBER: u8 = 2;
const PRIMITIVE_BOOLEAN: u8 = 3;
const PRIMITIVE_BIGINT: u8 = 4;
const PRIMITIVE_SYMBOL: u8 = 5;

#[derive(Clone, Copy)]
struct PinnedChunk(*const Chunk);

impl PinnedChunk {
    fn from_rc(chunk: &Rc<Chunk>) -> Self {
        Self(Rc::as_ptr(chunk))
    }

    fn get(&self) -> &Chunk {
        // SAFETY: every PinnedChunk points at a chunk owned by a VM2_FUNCTIONS
        // entry, which is never removed and keeps its Rc<Chunk> alive for the
        // thread's lifetime. Every frame using it finishes before that.
        unsafe { &*self.0 }
    }
}

#[derive(Clone)]
enum ChunkRef {
    Owned(Rc<Chunk>),
    Pinned(PinnedChunk),
}

impl ChunkRef {
    fn as_chunk(&self) -> &Chunk {
        match self {
            Self::Owned(chunk) => chunk,
            Self::Pinned(pinned) => pinned.get(),
        }
    }
}

struct StackRoot {
    ptr: Cell<*const Value>,
    len: Cell<usize>,
}

impl StackRoot {
    fn new(stack: &[Value]) -> Self {
        Self {
            ptr: Cell::new(stack.as_ptr()),
            len: Cell::new(stack.len()),
        }
    }

    fn update(&self, stack: &[Value]) {
        self.ptr.set(stack.as_ptr());
        self.len.set(stack.len());
    }

    fn set_len(&self, len: usize) {
        self.len.set(len);
    }
}

struct BuilderState {
    active: bool,
    slot: usize,
    buf: Vec<u16>,
    rhs_ok: bool,
    rhs_bits: u64,
    rhs_unit: u16,
}

impl BuilderState {
    fn new() -> Self {
        Self {
            active: false,
            slot: 0,
            buf: Vec::new(),
            rhs_ok: false,
            rhs_bits: 0,
            rhs_unit: 0,
        }
    }

    fn bind(&mut self, slot: usize, text: &Handle<JsString>) {
        self.buf.clear();
        self.buf.extend_from_slice(text.as_slice());
        self.slot = slot;
        self.active = true;
        self.rhs_ok = false;
    }

    fn materialize(&mut self, regs: &mut [Value]) {
        if !self.active {
            return;
        }
        let text = Handle::new(JsString::from_utf16(&self.buf));
        if let Some(slot) = regs.get_mut(self.slot) {
            *slot = Value::String(text);
        }
        self.active = false;
        self.buf.clear();
        self.rhs_ok = false;
    }

    fn append(
        &mut self,
        agent: &mut crate::agent::Agent,
        regs: &mut [Value],
        slot: usize,
        right: Value,
    ) -> Result<(), JsError> {
        if self.active
            && self.slot == slot
            && let Some(text) = right.as_string()
        {
            let bits = right.bits();
            if self.rhs_ok && self.rhs_bits == bits {
                self.buf.push(self.rhs_unit);
                return Ok(());
            }
            let units = text.as_slice();
            if units.len() == 1 {
                self.rhs_ok = true;
                self.rhs_bits = bits;
                self.rhs_unit = units[0];
            } else {
                self.rhs_ok = false;
            }
            self.buf.extend_from_slice(units);
            return Ok(());
        }
        if self.active {
            self.materialize(regs);
        }
        let left = regs[slot];
        let result = fast_binary_value(agent, BinaryOp::Add, left, right)?;
        regs[slot] = result;
        Ok(())
    }

    fn length(
        &self,
        agent: &mut crate::agent::Agent,
        regs: &mut [Value],
        dest: usize,
        slot: usize,
    ) -> Result<(), JsError> {
        if self.active && self.slot == slot {
            regs[dest] = Value::Number(self.buf.len() as f64);
            return Ok(());
        }
        let base = regs[slot];
        let key = PropertyKey::String(crux::string::length_atom());
        let value = crate::context::get_property_key(agent, &base, &key, base)?;
        regs[dest] = value;
        Ok(())
    }
}

#[derive(Default)]
struct ForInRoots {
    lists: RefCell<Vec<crate::ir::ForInKeys>>,
}

#[derive(Default)]
struct ForInCursor {
    keys: Option<crate::ir::ForInKeys>,
    index: usize,
    base_generation: u32,
    fast: bool,
    active: bool,
}

struct TryHandler {
    catch_ip: u32,
    env: EnvRef,
    env_stack_len: u32,
    ref_len: u32,
    err_reg: u8,
    class_depth: usize,
}

struct ClassEvalState {
    class_env: EnvRef,
    class_private_env: Handle<PrivateEnvironment>,
    outer_private_env: Option<Handle<PrivateEnvironment>>,
    outer_env: EnvRef,
    /// Resolved by `CLASS_HERITAGE` before computed keys; the matching
    /// registers in the frame window keep its values rooted.
    heritage: Option<crate::class::Heritage>,
}

enum ForOfEntry {
    Fast {
        array: Value,
        index: usize,
        start: u32,
        end: u32,
    },
    Generic {
        record: crate::expr::IteratorRecord,
        start: u32,
        end: u32,
    },
    Destructure {
        record: crate::expr::IteratorRecord,
        done: bool,
        start: u32,
        end: u32,
    },
}

#[derive(Default)]
struct ForOfRoots {
    entries: RefCell<Vec<ForOfEntry>>,
}

/// The frame's live identifier references (ResolveBinding results held across
/// an RHS evaluation). Rooted by the VM2 root source and truncated on frame
/// return, handler transfer and error unwinding.
#[derive(Default)]
struct VarRefRoots {
    refs: RefCell<Vec<Reference>>,
}

struct Frame {
    chunk: ChunkRef,
    env: EnvRef,
    /// The environment the frame started in; active scopes above it are owned
    /// by this frame and disposed when it returns or unwinds.
    base_env: EnvRef,
    ip: u32,
    base: u32,
    env_stack_base: u32,
    ref_base: usize,
    return_dest: u8,
    flags: u8,
    builder: BuilderState,
    for_in: Vec<ForInCursor>,
    for_in_base: usize,
    for_of_base: usize,
    handlers: Vec<TryHandler>,
    class_stack: Vec<ClassEvalState>,
}

struct ExecState {
    stack: Vec<Value>,
    ints: Vec<f64>,
    frames: Vec<Frame>,
    env_stack: Vec<EnvRef>,
    pending_call: Vm2Call,
    stack_root: Rc<StackRoot>,
    leaf_regs: [Value; LEAF_REGISTERS],
    for_in_roots: Rc<ForInRoots>,
    for_of_roots: Rc<ForOfRoots>,
    var_ref_roots: Rc<VarRefRoots>,
}

enum FrameOutcome {
    Return(Value),
    Call,
    FallOff,
}

struct Vm2Call {
    callee: Value,
    chunk: Option<ChunkRef>,
    args_start: u32,
    return_dest: u8,
    argc: u8,
    this: Value,
    construct: bool,
}

impl Vm2Call {
    fn empty() -> Self {
        Self {
            callee: Value::Undefined,
            chunk: None,
            args_start: 0,
            return_dest: 0,
            argc: 0,
            this: Value::Undefined,
            construct: false,
        }
    }
}

fn execute(agent: &mut crate::agent::Agent, state: &mut ExecState) -> Result<Value, JsError> {
    let ExecState {
        stack,
        ints,
        frames,
        env_stack,
        pending_call,
        stack_root,
        leaf_regs,
        for_in_roots,
        for_of_roots,
        var_ref_roots,
    } = state;
    loop {
        let Some(frame) = frames.last_mut() else {
            return Err(malformed("no active frame"));
        };
        let outcome = match run_frame(
            agent,
            stack,
            ints,
            env_stack,
            leaf_regs,
            frame,
            pending_call,
            for_in_roots,
            for_of_roots,
            var_ref_roots,
        ) {
            Ok(outcome) => outcome,
            Err(error) => {
                match route_vm2_error(
                    agent,
                    stack,
                    ints,
                    env_stack,
                    frames,
                    stack_root,
                    for_in_roots,
                    for_of_roots,
                    var_ref_roots,
                    *error,
                ) {
                    Ok(()) => continue,
                    Err(error) => {
                        if let Some(frame) = frames.last_mut()
                            && frame.builder.active
                        {
                            let base = frame.base as usize;
                            if let Some(regs) = stack.get_mut(base..) {
                                frame.builder.materialize(regs);
                            }
                        }
                        return Err(error);
                    }
                }
            }
        };
        match outcome {
            FrameOutcome::Return(value) => {
                if let Some(frame) = frames.last_mut()
                    && frame.builder.active
                {
                    let base = frame.base as usize;
                    if let Some(regs) = stack.get_mut(base..) {
                        frame.builder.materialize(regs);
                    }
                }
                let Some(mut returning) = frames.pop() else {
                    return Err(malformed("no frame to return from"));
                };
                let current_env = returning.env;
                var_ref_roots.refs.borrow_mut().truncate(returning.ref_base);
                restore_class_states(agent, &mut returning.class_stack, 0);
                let mut value = value;
                let mut return_error: Option<JsError> =
                    dispose_envs_for_return(agent, current_env, &returning.base_env, value).err();
                if return_error.is_none()
                    && returning.flags & FRAME_CONSTRUCT != 0
                    && returning.flags & FRAME_DERIVED != 0
                {
                    match value.kind() {
                        ValueKind::Object(_) | ValueKind::Function(_) => {}
                        ValueKind::Undefined => {
                            match resolve_this_binding_from_env(returning.env) {
                                Ok(this) => value = this,
                                Err(error) => return_error = Some(error),
                            }
                        }
                        _ => {
                            return_error = Some(JsError::new(
                                ErrorKind::TypeError,
                                "Derived constructors may only return object or undefined".into(),
                            ));
                        }
                    }
                }
                let return_error = match return_error {
                    Some(error) if error.value.is_none() => {
                        Some(error_with_throwable(agent, error))
                    }
                    other => other,
                };
                if returning.flags & FRAME_CONTEXT_PUSHED != 0 {
                    agent.roots.execution_context_stack.pop();
                }
                env_stack.truncate(returning.env_stack_base as usize);
                let for_in_base = returning.for_in_base;
                for_in_roots.lists.borrow_mut().truncate(for_in_base);
                for_of_roots
                    .entries
                    .borrow_mut()
                    .truncate(returning.for_of_base);
                let base = returning.base as usize;
                stack.truncate(base);
                if ints.len() > base {
                    ints.truncate(base);
                }
                stack_root.set_len(stack.len());
                if let Some(error) = return_error {
                    match route_vm2_error(
                        agent,
                        stack,
                        ints,
                        env_stack,
                        frames,
                        stack_root,
                        for_in_roots,
                        for_of_roots,
                        var_ref_roots,
                        error,
                    ) {
                        Ok(()) => continue,
                        Err(error) => return Err(error),
                    }
                }
                if let Some(caller) = frames.last() {
                    let slot = caller.base as usize + returning.return_dest as usize;
                    let value = if returning.flags & FRAME_CONSTRUCT != 0
                        && returning.flags & FRAME_DERIVED == 0
                    {
                        let constructed = stack[slot];
                        match value.kind() {
                            ValueKind::Object(_) | ValueKind::Function(_) => value,
                            _ => constructed,
                        }
                    } else {
                        value
                    };
                    stack[slot] = value;
                } else {
                    return Ok(value);
                }
            }
            FrameOutcome::Call => {
                let for_in_base = for_in_roots.lists.borrow().len();
                let for_of_base = for_of_roots.entries.borrow().len();
                push_vm2_frame(
                    agent,
                    stack,
                    ints,
                    env_stack,
                    frames,
                    pending_call,
                    stack_root,
                    var_ref_roots,
                    for_in_base,
                    for_of_base,
                )?;
            }
            FrameOutcome::FallOff => {
                if frames.len() == 1 {
                    let base = frames[0].base as usize;
                    let value = stack
                        .get(base)
                        .copied()
                        .ok_or_else(|| malformed("root register window out of range"))?;
                    let current_env = frames[0].env;
                    let base_env = frames[0].base_env;
                    dispose_envs_for_return(agent, current_env, &base_env, value)?;
                    return Ok(value);
                }
                return Err(malformed("function chunk fell off its end"));
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn route_vm2_error(
    agent: &mut crate::agent::Agent,
    stack: &mut Vec<Value>,
    ints: &mut Vec<f64>,
    env_stack: &mut Vec<EnvRef>,
    frames: &mut Vec<Frame>,
    stack_root: &StackRoot,
    for_in_roots: &ForInRoots,
    for_of_roots: &ForOfRoots,
    var_ref_roots: &VarRefRoots,
    mut error: JsError,
) -> Result<(), JsError> {
    loop {
        if error.value.is_none() {
            let value = crate::builtins::error::to_throwable(agent, &error)?;
            error = error.with_value(value);
        }
        let frame_count = frames.len();
        let Some(frame) = frames.last_mut() else {
            return Err(error);
        };
        if let Some(handler) = frame.handlers.pop() {
            close_for_of_throw_until(
                agent,
                for_of_roots,
                frame.for_of_base,
                handler.catch_ip as usize,
            );
            let base = frame.base as usize;
            if frame.builder.active
                && let Some(regs) = stack.get_mut(base..)
            {
                frame.builder.materialize(regs);
            }
            let current_env = frame.env;
            restore_class_states(agent, &mut frame.class_stack, handler.class_depth);
            error = dispose_envs_to_target(agent, current_env, &handler.env, error);
            let thrown = crate::promise::error_value(agent, &error);
            env_stack.truncate(handler.env_stack_len as usize);
            var_ref_roots
                .refs
                .borrow_mut()
                .truncate(handler.ref_len as usize);
            agent.running_context_mut()?.lexical_environment = handler.env;
            frame.env = handler.env;
            frame.ip = handler.catch_ip;
            let Some(slot) = stack.get_mut(base + handler.err_reg as usize) else {
                return Err(malformed("catch register out of range"));
            };
            *slot = thrown;
            return Ok(());
        }
        if frame_count == 1 {
            let current_env = frame.env;
            let base_env = frame.base_env;
            restore_class_states(agent, &mut frame.class_stack, 0);
            let error = dispose_envs_to_target(agent, current_env, &base_env, error);
            frame.env = base_env;
            env_stack.truncate(frame.env_stack_base as usize);
            var_ref_roots.refs.borrow_mut().truncate(frame.ref_base);
            if let Ok(mut context) = agent.running_context_mut() {
                context.lexical_environment = base_env;
            }
            return Err(error);
        }
        let Some(mut returning) = frames.pop() else {
            return Err(error);
        };
        let current_env = returning.env;
        var_ref_roots.refs.borrow_mut().truncate(returning.ref_base);
        restore_class_states(agent, &mut returning.class_stack, 0);
        error = dispose_envs_to_target(agent, current_env, &returning.base_env, error);
        close_for_of_frame_throw(agent, for_of_roots, returning.for_of_base);
        if returning.flags & FRAME_CONTEXT_PUSHED != 0 {
            agent.roots.execution_context_stack.pop();
        }
        env_stack.truncate(returning.env_stack_base as usize);
        for_in_roots
            .lists
            .borrow_mut()
            .truncate(returning.for_in_base);
        for_of_roots
            .entries
            .borrow_mut()
            .truncate(returning.for_of_base);
        let base = returning.base as usize;
        stack.truncate(base);
        if ints.len() > base {
            ints.truncate(base);
        }
        stack_root.set_len(stack.len());
    }
}

/// Call `callee` on VM2 when a compiled template is registered for it.
/// `Ok(None)` means the callee is not a VM2 function (or its setup is not
/// supported by a VM2 call), so the caller runs the legacy path.
pub(crate) fn try_call_function(
    agent: &mut crate::agent::Agent,
    callee: &Value,
    this: Value,
    args: &[Value],
) -> Result<Option<Value>, JsError> {
    if agent.is_terminating() {
        return Ok(None);
    }
    let ValueKind::Function(function) = callee.kind() else {
        return Ok(None);
    };
    if !matches!(function.kind, crux::function::FunctionKind::EcmaScript) {
        return Ok(None);
    }
    let fn_id = function.id();
    let Some(template) = vm2_template_for_id(fn_id) else {
        return Ok(None);
    };
    if template.fallback {
        return Ok(None);
    }
    let Ok(argc) = u8::try_from(args.len()) else {
        return Ok(None);
    };
    let (marked, is_class_constructor, is_async, is_generator) = {
        let Some(data) = agent.ecma_function(&fn_id) else {
            return Ok(None);
        };
        (
            data.class_field_initializer,
            data.is_class_constructor,
            data.is_async,
            data.is_generator,
        )
    };
    if is_class_constructor || is_async || is_generator {
        return Ok(None);
    }
    let chunk = Rc::clone(&template.chunk);
    if leaf_eligible(&chunk) {
        let env = if chunk.env_leaf {
            leaf_closure_env(agent, callee)
        } else {
            None
        };
        let mut scratch = [Value::Undefined; LEAF_REGISTERS];
        if let Some(value) = try_leaf_call(&chunk, env, args, 0, args.len(), &mut scratch)? {
            return Ok(Some(value));
        }
    }
    // The callee, receiver and arguments are the call's roots while it sets up
    // and runs: the VM2 stack roots its own copy only once constructed.
    let mut call_roots = crux::heap::RootScope::new();
    call_roots.root(callee);
    call_roots.root_value(this);
    for arg in args {
        call_roots.root(arg);
    }
    let saved_lexical = agent
        .running_context()
        .ok()
        .map(|context| context.lexical_environment);
    let mut stack = args.to_vec();
    let mut ints: Vec<f64> = Vec::new();
    let stack_root = Rc::new(StackRoot::new(&stack));
    let for_in_roots = Rc::new(ForInRoots::default());
    let for_of_roots = Rc::new(ForOfRoots::default());
    let var_ref_roots = Rc::new(VarRefRoots::default());
    let _root_guard = ActiveRootGuard::enter(
        &chunk,
        &stack_root,
        Rc::clone(&for_in_roots),
        Rc::clone(&for_of_roots),
        Rc::clone(&var_ref_roots),
    );
    let mut frames = Vec::with_capacity(4);
    let env_stack = Vec::with_capacity(4);
    let mut setup = Vm2Call {
        callee: *callee,
        chunk: Some(ChunkRef::Owned(Rc::clone(&chunk))),
        args_start: 0,
        return_dest: 0,
        argc,
        this,
        construct: false,
    };
    if let Err(error) = push_vm2_frame(
        agent,
        &mut stack,
        &mut ints,
        &env_stack,
        &mut frames,
        &mut setup,
        &stack_root,
        &var_ref_roots,
        0,
        0,
    ) {
        if is_malformed_error(&error) {
            return Ok(None);
        }
        return Err(error);
    }
    let mut state = ExecState {
        stack,
        ints,
        frames,
        env_stack,
        pending_call: Vm2Call::empty(),
        stack_root,
        leaf_regs: [Value::Undefined; LEAF_REGISTERS],
        for_in_roots,
        for_of_roots,
        var_ref_roots,
    };
    let saved_depth = agent.field_initializer_depth;
    agent.field_initializer_depth = if marked { saved_depth + 1 } else { 0 };
    let result = execute(agent, &mut state);
    agent.field_initializer_depth = saved_depth;
    let result = finish_vm2_call(agent, result, &mut state.frames);
    // A context-free root frame pushes no ExecutionContext, so an error
    // unwind's restore of `lexical_environment` lands on the caller's context;
    // restore the caller's own environment in every case.
    if let Some(saved) = saved_lexical
        && let Ok(mut context) = agent.running_context_mut()
    {
        context.lexical_environment = saved;
    }
    result
}

fn finish_vm2_call(
    agent: &mut crate::agent::Agent,
    result: Result<Value, JsError>,
    frames: &mut Vec<Frame>,
) -> Result<Option<Value>, JsError> {
    while let Some(mut frame) = frames.pop() {
        restore_class_states(agent, &mut frame.class_stack, 0);
        if frame.flags & FRAME_CONTEXT_PUSHED != 0 {
            agent.roots.execution_context_stack.pop();
        }
    }
    match result {
        Ok(value) => Ok(Some(value)),
        Err(error) => {
            let error = if error.value.is_none() && !agent.pause_in_flight() {
                let value = crate::builtins::error::to_throwable(agent, &error)?;
                error.with_value(value)
            } else {
                error
            };
            Err(error)
        }
    }
}

fn is_malformed_error(error: &JsError) -> bool {
    error.kind == ErrorKind::SyntaxError && error.message.starts_with("VM2 bytecode is malformed:")
}

fn restore_class_states(
    agent: &mut crate::agent::Agent,
    classes: &mut Vec<ClassEvalState>,
    depth: usize,
) {
    while classes.len() > depth {
        let Some(state) = classes.pop() else {
            break;
        };
        if let Ok(mut context) = agent.running_context_mut() {
            context.lexical_environment = state.outer_env;
            context.private_environment = state.outer_private_env;
        }
    }
}

fn class_begin(
    agent: &mut crate::agent::Agent,
    class: &syntax::ast::Class,
    outer_env: EnvRef,
    classes: &mut Vec<ClassEvalState>,
) -> Result<EnvRef, JsError> {
    let class_env = new_declarative_environment(Some(outer_env));
    let mut roots = crux::heap::RootScope::new();
    roots.root_box(outer_env);
    roots.root_box(class_env);
    if let Some(name) = class.name.map(crux::lookup) {
        class_env.create_immutable_binding(&name, true)?;
    }
    let outer_private_env = agent.running_context()?.private_environment;
    let class_private_env = crate::context::new_private_environment(outer_private_env);
    roots.root_box(class_private_env);
    {
        let mut names = class_private_env.names.borrow_mut();
        for element in &class.elements {
            let Some(atom) = crate::class::private_element_name(element) else {
                continue;
            };
            let description =
                JsString::from_utf8(&format!("#{}", crux::lookup(atom).to_string_lossy()));
            if !names.iter().any(|name| name.description == description) {
                names.push(crate::context::new_private_name(description));
            }
        }
    }
    agent.running_context_mut()?.lexical_environment = class_env;
    agent.running_context_mut()?.private_environment = Some(class_private_env);
    classes.push(ClassEvalState {
        class_env,
        class_private_env,
        outer_private_env,
        outer_env,
        heritage: None,
    });
    Ok(class_env)
}

fn class_finish(
    agent: &mut crate::agent::Agent,
    chunk: &Chunk,
    site: &ClassSite,
    regs: &[Value],
    state: ClassEvalState,
) -> Result<Value, JsError> {
    let mut keys: Vec<Option<PropertyKey>> = Vec::with_capacity(site.key_count as usize);
    for offset in 0..site.key_count {
        let slot = site.key_base as usize + offset as usize;
        let Some(value) = regs.get(slot).copied() else {
            return Err(malformed("class key register out of range"));
        };
        let key = crate::context::to_property_key(agent, &value)?;
        keys.push(Some(key));
    }
    let mut factory = Vm2ClassFactory { chunk, site };
    if let Some(heritage) = state.heritage {
        crate::class::class_definition_evaluation_with_scope_and_resolved_heritage_and_factory(
            agent,
            &site.class,
            site.binding,
            state.class_env,
            state.class_private_env,
            state.outer_private_env,
            state.outer_env,
            heritage,
            &keys,
            &mut factory,
        )
    } else {
        crate::class::class_definition_evaluation_with_scope_and_factory(
            agent,
            &site.class,
            site.binding,
            state.class_env,
            state.class_private_env,
            state.outer_private_env,
            state.outer_env,
            None,
            &keys,
            &mut factory,
        )
    }
}

struct Vm2ClassFactory<'a> {
    chunk: &'a Chunk,
    site: &'a ClassSite,
}

impl Vm2ClassFactory<'_> {
    fn template_at(&self, index: usize) -> Result<Rc<FunctionTemplate>, JsError> {
        self.chunk
            .functions
            .get(index)
            .cloned()
            .ok_or_else(|| malformed("class function template index out of range"))
    }

    fn slot_template(&self, slot: ClassSlot) -> Result<Rc<FunctionTemplate>, JsError> {
        let Some(element_index) = slot.element_index else {
            return Err(malformed("class slot without an element"));
        };
        let Some(Some(index)) = self.site.elements.get(element_index).copied() else {
            return Err(malformed("class element template missing"));
        };
        self.template_at(index)
    }
}

impl ClassFactory for Vm2ClassFactory<'_> {
    fn class_constructor(
        &mut self,
        agent: &mut crate::agent::Agent,
        slot: ClassSlot,
        function: &FunctionAst,
        class_env: EnvRef,
        strict: bool,
        source: Option<JsString>,
    ) -> Result<Value, JsError> {
        let template = self.slot_template(slot)?;
        let ctor_source = crate::function::capture_source(agent, function.span);
        let body = crate::function::shared_function_body(agent, function, ctor_source.as_ref());
        let params = crate::function::shared_params(&body, &function.params);
        let value = crate::function::instantiate_class_constructor(
            agent, params, body, class_env, strict, source,
        )?;
        attach_vm2_function_template(agent, &value, &template);
        Ok(value)
    }

    fn default_constructor(
        &mut self,
        agent: &mut crate::agent::Agent,
        slot: ClassSlot,
        derived: bool,
        class_env: EnvRef,
        strict: bool,
        source: Option<JsString>,
    ) -> Result<Value, JsError> {
        if derived {
            return <DefaultClassFactory as ClassFactory>::default_constructor(
                &mut DefaultClassFactory,
                agent,
                slot,
                derived,
                class_env,
                strict,
                source,
            );
        }
        let template = self.template_at(self.site.default_constructor)?;
        let value = crate::function::instantiate_default_base_constructor(
            agent, class_env, strict, source,
        )?;
        attach_vm2_function_template(agent, &value, &template);
        Ok(value)
    }

    fn method(
        &mut self,
        agent: &mut crate::agent::Agent,
        slot: ClassSlot,
        _function: &FunctionAst,
        class_env: EnvRef,
        _strict: bool,
    ) -> Result<Value, JsError> {
        let template = self.slot_template(slot)?;
        instantiate_vm2_function(agent, &template, class_env)
    }

    fn accessor(
        &mut self,
        agent: &mut crate::agent::Agent,
        slot: ClassSlot,
        _request: AccessorRequest<'_>,
        _span: crux::Span,
        class_env: EnvRef,
        _strict: bool,
    ) -> Result<Value, JsError> {
        let template = self.slot_template(slot)?;
        instantiate_vm2_function(agent, &template, class_env)
    }

    fn static_field_initializer(
        &mut self,
        agent: &mut crate::agent::Agent,
        slot: ClassSlot,
        _init: &syntax::ast::Expr,
        class_env: EnvRef,
        _strict: bool,
    ) -> Result<Value, JsError> {
        let template = self.slot_template(slot)?;
        instantiate_vm2_function(agent, &template, class_env)
    }

    fn static_block(
        &mut self,
        agent: &mut crate::agent::Agent,
        slot: ClassSlot,
        _block: &syntax::ast::Block,
        class_env: EnvRef,
        _strict: bool,
    ) -> Result<Value, JsError> {
        let template = self.slot_template(slot)?;
        instantiate_vm2_function(agent, &template, class_env)
    }

    fn instance_field_initializer(
        &mut self,
        agent: &mut crate::agent::Agent,
        slot: ClassSlot,
        _init: &syntax::ast::Expr,
        class_env: EnvRef,
        _strict: bool,
    ) -> Result<Option<Value>, JsError> {
        let template = self.slot_template(slot)?;
        Ok(Some(instantiate_vm2_function(agent, &template, class_env)?))
    }
}

fn attach_vm2_function_template(
    agent: &mut crate::agent::Agent,
    value: &Value,
    template: &Rc<FunctionTemplate>,
) {
    if let ValueKind::Function(function) = value.kind() {
        if template.this_writes.0 > 0 {
            crate::ir::store_construct_patterns(agent, function.id(), template.this_writes);
        }
        if !template.fallback {
            register_vm2_function(function.id(), Rc::clone(template));
        }
    }
}

fn reject_class_constructor_call(
    agent: &mut crate::agent::Agent,
    callee: &Value,
) -> Result<(), JsError> {
    let ValueKind::Function(function) = callee.kind() else {
        return Ok(());
    };
    if !matches!(function.kind, crux::function::FunctionKind::EcmaScript) {
        return Ok(());
    }
    let realm = {
        let Some(data) = agent.ecma_function(&function.id()) else {
            return Ok(());
        };
        data.is_class_constructor.then_some(data.realm)
    };
    if let Some(realm) = realm {
        let error = JsError::new(
            ErrorKind::TypeError,
            "Class constructor cannot be invoked without 'new'".into(),
        );
        return Err(crate::function::realm_throwable(agent, error, realm)?);
    }
    Ok(())
}

fn is_derived_constructor(agent: &crate::agent::Agent, callee: &Value) -> bool {
    let ValueKind::Function(function) = callee.kind() else {
        return false;
    };
    if !matches!(function.kind, crux::function::FunctionKind::EcmaScript) {
        return false;
    }
    agent.ecma_function(&function.id()).is_some_and(|data| {
        matches!(
            data.constructor_kind,
            crate::function::ConstructorKind::Derived
        ) || data.default_derived
    })
}

fn is_default_derived_constructor(agent: &crate::agent::Agent, callee: &Value) -> bool {
    let ValueKind::Function(function) = callee.kind() else {
        return false;
    };
    if !matches!(function.kind, crux::function::FunctionKind::EcmaScript) {
        return false;
    }
    agent
        .ecma_function(&function.id())
        .is_some_and(|data| data.default_derived)
}

fn is_default_base_constructor(agent: &crate::agent::Agent, callee: &Value) -> bool {
    let ValueKind::Function(function) = callee.kind() else {
        return false;
    };
    if !matches!(function.kind, crux::function::FunctionKind::EcmaScript) {
        return false;
    }
    agent
        .ecma_function(&function.id())
        .is_some_and(|data| data.default_base)
}

#[derive(Clone, Copy)]
struct ConstructFastPath {
    derived: bool,
    initialize_instance: bool,
}

fn construct_fast_path(agent: &crate::agent::Agent, callee: &Value) -> Option<ConstructFastPath> {
    let ValueKind::Function(function) = callee.kind() else {
        return Some(ConstructFastPath {
            derived: false,
            initialize_instance: false,
        });
    };
    if !matches!(function.kind, crux::function::FunctionKind::EcmaScript) {
        return Some(ConstructFastPath {
            derived: false,
            initialize_instance: false,
        });
    }
    let data = agent.ecma_function(&function.id())?;
    // A default derived constructor never has a VM2 template; `new_op` runs
    // its spec synthesis directly instead.
    if data.default_derived {
        return None;
    }
    let derived = matches!(
        data.constructor_kind,
        crate::function::ConstructorKind::Derived
    );
    let initialize_instance = !derived
        && data.class_parts.as_ref().is_some_and(|parts| {
            !parts.fields.is_empty()
                || !parts.private_methods.is_empty()
                || !parts.decorator_initializers.is_empty()
        });
    Some(ConstructFastPath {
        derived,
        initialize_instance,
    })
}

#[allow(clippy::too_many_arguments)]
fn push_vm2_frame(
    agent: &mut crate::agent::Agent,
    stack: &mut Vec<Value>,
    ints: &mut Vec<f64>,
    env_stack: &[EnvRef],
    frames: &mut Vec<Frame>,
    setup: &mut Vm2Call,
    stack_root: &StackRoot,
    var_ref_roots: &VarRefRoots,
    for_in_base: usize,
    for_of_base: usize,
) -> Result<(), JsError> {
    let Some(chunk_ref) = setup.chunk.take() else {
        return Err(malformed("call outcome without a setup"));
    };
    let (
        params,
        registers,
        strict,
        context_free_word,
        needs_this,
        has_int_regions,
        this_slot,
        rest_param,
    ) = {
        let chunk = chunk_ref.as_chunk();
        (
            chunk.params as usize,
            (chunk.registers as usize).max(1),
            chunk.strict,
            chunk.context_free,
            chunk.needs_this,
            chunk.has_int_regions,
            chunk.this_slot,
            chunk.rest_param,
        )
    };
    let construct = setup.construct;
    let derived = construct && is_derived_constructor(agent, &setup.callee);
    let this = setup.this;
    let new_target = if construct {
        setup.callee
    } else {
        Value::Undefined
    };
    setup.construct = false;
    setup.this = Value::Undefined;
    let construct_flag = if construct {
        FRAME_CONSTRUCT | if derived { FRAME_DERIVED } else { 0 }
    } else {
        0
    };
    let new_base = stack.len();
    let new_len = new_base
        .checked_add(registers)
        .ok_or_else(|| malformed("register window overflow"))?;
    stack.resize(new_len, Value::Undefined);
    if has_int_regions {
        ints.resize(new_len, 0.0);
    }
    stack_root.update(stack);
    let args_start = setup.args_start as usize;
    let argc = setup.argc as usize;
    let copy = argc.min(params);
    if args_start
        .checked_add(copy)
        .is_none_or(|end| end > new_base)
    {
        return Err(malformed("call argument range out of bounds"));
    }
    let mut context_free = context_free_word && copy == params && !derived;
    for index in 0..copy {
        let value = stack[args_start + index];
        if context_free && !value.is_number() {
            context_free = false;
        }
        stack[new_base + index] = value;
    }
    if let Some((slot, start)) = rest_param {
        let start = start as usize;
        let values: Vec<Value> = if start < argc {
            stack
                .get(args_start + start..args_start + argc)
                .map(|slice| slice.to_vec())
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        let array = crate::builtins::array::array_from_values(agent, &values)?;
        let Some(register) = stack.get_mut(new_base + slot as usize) else {
            return Err(malformed("rest parameter register out of range"));
        };
        *register = array;
    }
    let (frame_env, mut flags) = if context_free {
        let env = match frames.last() {
            Some(caller) => caller.env,
            None => {
                let ValueKind::Function(function) = setup.callee.kind() else {
                    return Err(malformed("VM2 callee is not a function"));
                };
                let Some(data) = agent.ecma_function(&function.id()) else {
                    return Err(malformed("VM2 function body is not registered"));
                };
                data.environment
            }
        };
        (env, construct_flag)
    } else {
        let ValueKind::Function(function) = setup.callee.kind() else {
            return Err(malformed("VM2 callee is not a function"));
        };
        let fn_id = function.id();
        let (closure_env, realm, private_env, script_mod, parse_text, this_mode) = {
            let data = agent
                .ecma_function(&fn_id)
                .ok_or_else(|| malformed("VM2 function body is not registered"))?;
            (
                data.environment,
                data.realm,
                data.private_environment,
                data.declaring_script_or_module.clone(),
                data.parse_text().cloned(),
                data.this_mode,
            )
        };
        let (script_or_module, source) = if script_mod.is_none() || parse_text.is_none() {
            let context = agent.running_context()?;
            let script = if script_mod.is_none() {
                context.script_or_module.clone()
            } else {
                script_mod
            };
            let source = if parse_text.is_none() {
                context.source.clone()
            } else {
                parse_text
            };
            (script, source)
        } else {
            (script_mod, parse_text)
        };
        let binds_this = needs_this && this_mode != crate::function::ThisMode::Lexical;
        let frame_this =
            this_slot.is_some() && !derived && this_mode != crate::function::ThisMode::Lexical;
        let frame_env = if (binds_this || derived)
            && this_mode != crate::function::ThisMode::Lexical
            && !frame_this
        {
            crate::env::new_function_environment(Some(closure_env), setup.callee, new_target, false)
        } else {
            closure_env
        };
        agent.roots.execution_context_stack.push(ExecutionContext {
            function: Some(setup.callee),
            realm,
            script_or_module,
            lexical_environment: frame_env,
            variable_environment: frame_env,
            private_environment: private_env,
            source,
            annex_b_hoistable: Default::default(),
            arguments_object: Default::default(),
            position: None,
        });
        if binds_this && !derived {
            let bound = (|| -> Result<Option<Value>, JsError> {
                let bound_this = if this_mode == crate::function::ThisMode::Sloppy {
                    match this.kind() {
                        ValueKind::Undefined | ValueKind::Null => {
                            Value::Object(realm.global_object)
                        }
                        ValueKind::Object(_) | ValueKind::Function(_) => this,
                        _ => crate::context::to_object(agent, &this)?,
                    }
                } else {
                    this
                };
                if frame_this {
                    Ok(Some(bound_this))
                } else {
                    frame_env.bind_this_value(bound_this)?;
                    Ok(None)
                }
            })();
            let direct_this = match bound {
                Ok(direct_this) => direct_this,
                Err(error) => {
                    agent.roots.execution_context_stack.pop();
                    return Err(error);
                }
            };
            if let Some(direct_this) = direct_this {
                let Some(this_slot) = this_slot else {
                    agent.roots.execution_context_stack.pop();
                    return Err(malformed("register window overflow"));
                };
                let Some(slot) = stack.get_mut(new_base + this_slot as usize) else {
                    agent.roots.execution_context_stack.pop();
                    return Err(malformed("register window overflow"));
                };
                *slot = direct_this;
            }
        }
        (frame_env, FRAME_CONTEXT_PUSHED | construct_flag)
    };
    if strict {
        flags |= FRAME_STRICT;
    }
    let env_stack_base =
        u32::try_from(env_stack.len()).map_err(|_| malformed("scope stack overflow"))?;
    let ref_base = var_ref_roots.refs.borrow().len();
    frames.push(Frame {
        chunk: chunk_ref,
        env: frame_env,
        base_env: frame_env,
        ip: 0,
        base: u32::try_from(new_base).map_err(|_| malformed("register window overflow"))?,
        env_stack_base,
        ref_base,
        return_dest: setup.return_dest,
        flags,
        builder: BuilderState::new(),
        for_in: Vec::new(),
        for_in_base,
        for_of_base,
        handlers: Vec::new(),
        class_stack: Vec::new(),
    });
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn run_frame(
    agent: &mut crate::agent::Agent,
    stack: &mut [Value],
    ints: &mut [f64],
    env_stack: &mut Vec<EnvRef>,
    leaf_regs: &mut [Value],
    frame: &mut Frame,
    pending_call: &mut Vm2Call,
    for_in_roots: &ForInRoots,
    for_of_roots: &ForOfRoots,
    var_ref_roots: &VarRefRoots,
) -> Result<FrameOutcome, Box<JsError>> {
    let Frame {
        chunk,
        env: frame_env,
        ip: frame_ip,
        base: frame_base,
        flags: frame_flags,
        builder,
        for_in: frame_for_in,
        for_of_base: frame_for_of_base,
        handlers: frame_handlers,
        class_stack: frame_classes,
        ..
    } = frame;
    let base = *frame_base as usize;
    let chunk: &Chunk = chunk.as_chunk();
    let registers = (chunk.registers as usize).max(1);
    let Some(end) = base.checked_add(registers) else {
        return Err(malformed("register window overflow").into());
    };
    let Some(regs) = stack.get_mut(base..end) else {
        return Err(malformed("frame register window out of range").into());
    };
    let mut empty_ints: [f64; 0] = [];
    let ints: &mut [f64] = if chunk.has_int_regions {
        let Some(window) = ints.get_mut(base..end) else {
            return Err(malformed("frame int window out of range").into());
        };
        window
    } else {
        &mut empty_ints
    };
    let code = chunk.code.as_slice();
    let code_len = code.len();
    let mut ip = *frame_ip as usize;
    let mut env = *frame_env;
    // The global environment record this frame's global reads resolve at, when
    // the chunk creates no env of its own and no entry-chain record binds any
    // name the chunk reads globally. `None` sends every global access through
    // the full resolve.
    let global_cells = if chunk.scopes.is_empty() && !chunk.dynamic_env {
        global_cells_for_frame(env, chunk)
    } else {
        GlobalCells::NONE
    };
    let mut strict = *frame_flags & FRAME_STRICT != 0 || !frame_classes.is_empty();
    let mut int_region: Option<usize> = None;
    let mut int_valid = true;
    let mut int_exit = 0usize;
    let mut int_fallback = 0usize;
    let mut backward_ticks: u32 = 0;

    macro_rules! imm {
        () => {{
            let Some(value) = code.get(ip).copied() else {
                return Err(malformed("truncated instruction").into());
            };
            ip += 1;
            value
        }};
    }

    macro_rules! sync_frame {
        () => {{
            *frame_ip = ip as u32;
            *frame_env = env;
        }};
    }

    macro_rules! super_insn {
        () => {{
            let index = imm!() as usize;
            match chunk.supers.get(index) {
                Some(insn) => insn,
                None => {
                    return Err(malformed("superinstruction index out of range").into());
                }
            }
        }};
    }

    loop {
        let Some(word) = code.get(ip).copied() else {
            *frame_env = env;
            return Ok(FrameOutcome::FallOff);
        };
        ip += 1;
        let (opcode, a, b, c) = super::bytecode::unpack(word);
        let a = a as usize;
        let b = b as usize;
        let c = c as usize;
        match opcode {
            op::LOAD_CONST => {
                let index = imm!();
                regs[a] = const_value(chunk, index)?;
            }
            op::LOAD_IMM => {
                load_imm_reg(regs, a, imm!());
            }
            op::LOAD_UNDEFINED => regs[a] = Value::Undefined,
            op::LOAD_NULL => regs[a] = Value::Null,
            op::LOAD_TRUE => regs[a] = Value::Boolean(true),
            op::LOAD_FALSE => regs[a] = Value::Boolean(false),
            op::MOVE | op::LOAD_LOCAL | op::STORE_LOCAL => {
                move_reg(regs, a, b);
            }
            op::LOAD_GLOBAL => {
                let index = imm!();
                load_global_reg(agent, chunk, env, global_cells, regs, a, index, strict)?;
            }
            op::STORE_GLOBAL => {
                let index = imm!();
                store_global_reg(agent, chunk, env, global_cells, regs, a, index, strict)?;
            }
            op::ANNEX_B_COPY => {
                let index = imm!();
                annex_b_copy(chunk, env, regs, a, b, index)?;
            }
            op::SCRIPT_FLUSH => {
                let index = imm!() as usize;
                script_flush_at(agent, chunk, env, global_cells, regs, index, strict)?;
            }
            op::SCRIPT_RELOAD => {
                script_reload_slots(agent, chunk, env, global_cells, regs, strict)?;
            }
            op::TO_NUMERIC => {
                regs[a] = convert_to_numeric(agent, regs[b])?;
            }
            op::TO_PROPERTY_KEY => {
                regs[a] = convert_to_property_key(agent, regs[b])?;
            }
            op::RESOLVE_GLOBAL_ASSIGN => {
                let index = imm!();
                regs[a] = Value::Boolean(resolve_global_assign(chunk, env, index, strict)?);
            }
            op::STORE_GLOBAL_CHECKED => {
                let index = imm!();
                store_global_checked(agent, chunk, env, global_cells, regs, a, b, index, strict)?;
            }
            op::SET_FUNCTION_NAME => {
                let index = imm!();
                set_function_name_op(chunk, regs, a, index)?;
            }
            op::ADD => binary(agent, regs, a, b, c, BinaryOp::Add)?,
            op::SUB => binary(agent, regs, a, b, c, BinaryOp::Sub)?,
            op::MUL => binary(agent, regs, a, b, c, BinaryOp::Mul)?,
            op::DIV => binary(agent, regs, a, b, c, BinaryOp::Div)?,
            op::REM => binary(agent, regs, a, b, c, BinaryOp::Rem)?,
            op::EXP => binary(agent, regs, a, b, c, BinaryOp::Exp)?,
            op::BIT_AND => binary(agent, regs, a, b, c, BinaryOp::BitAnd)?,
            op::BIT_OR => binary(agent, regs, a, b, c, BinaryOp::BitOr)?,
            op::BIT_XOR => binary(agent, regs, a, b, c, BinaryOp::BitXor)?,
            op::SHL => binary(agent, regs, a, b, c, BinaryOp::LeftShift)?,
            op::SHR => binary(agent, regs, a, b, c, BinaryOp::RightShift)?,
            op::USHR => binary(agent, regs, a, b, c, BinaryOp::UnsignedRightShift)?,
            op::LT => binary(agent, regs, a, b, c, BinaryOp::LessThan)?,
            op::GT => binary(agent, regs, a, b, c, BinaryOp::GreaterThan)?,
            op::LE => binary(agent, regs, a, b, c, BinaryOp::LessEqual)?,
            op::GE => binary(agent, regs, a, b, c, BinaryOp::GreaterEqual)?,
            op::ADD_NUM => fast_binary_reg(agent, regs, a, b, c, BinaryOp::Add)?,
            op::SUB_NUM => fast_binary_reg(agent, regs, a, b, c, BinaryOp::Sub)?,
            op::MUL_NUM => fast_binary_reg(agent, regs, a, b, c, BinaryOp::Mul)?,
            op::DIV_NUM => fast_binary_reg(agent, regs, a, b, c, BinaryOp::Div)?,
            op::REM_NUM => fast_binary_reg(agent, regs, a, b, c, BinaryOp::Rem)?,
            op::EXP_NUM => fast_binary_reg(agent, regs, a, b, c, BinaryOp::Exp)?,
            op::BIT_AND_NUM => fast_binary_reg(agent, regs, a, b, c, BinaryOp::BitAnd)?,
            op::BIT_OR_NUM => fast_binary_reg(agent, regs, a, b, c, BinaryOp::BitOr)?,
            op::BIT_XOR_NUM => fast_binary_reg(agent, regs, a, b, c, BinaryOp::BitXor)?,
            op::SHL_NUM => fast_binary_reg(agent, regs, a, b, c, BinaryOp::LeftShift)?,
            op::SHR_NUM => fast_binary_reg(agent, regs, a, b, c, BinaryOp::RightShift)?,
            op::USHR_NUM => fast_binary_reg(agent, regs, a, b, c, BinaryOp::UnsignedRightShift)?,
            op::LT_NUM => fast_binary_reg(agent, regs, a, b, c, BinaryOp::LessThan)?,
            op::GT_NUM => fast_binary_reg(agent, regs, a, b, c, BinaryOp::GreaterThan)?,
            op::LE_NUM => fast_binary_reg(agent, regs, a, b, c, BinaryOp::LessEqual)?,
            op::GE_NUM => fast_binary_reg(agent, regs, a, b, c, BinaryOp::GreaterEqual)?,
            op::EQ => binary(agent, regs, a, b, c, BinaryOp::Equal)?,
            op::NE => binary(agent, regs, a, b, c, BinaryOp::NotEqual)?,
            op::STRICT_EQ => binary(agent, regs, a, b, c, BinaryOp::StrictEqual)?,
            op::STRICT_NE => binary(agent, regs, a, b, c, BinaryOp::StrictNotEqual)?,
            op::IN => binary(agent, regs, a, b, c, BinaryOp::In)?,
            op::INSTANCEOF => binary(agent, regs, a, b, c, BinaryOp::Instanceof)?,
            op::NEG => unary(agent, regs, a, b, UnaryOp::Minus)?,
            op::PLUS => unary(agent, regs, a, b, UnaryOp::Plus)?,
            op::BIT_NOT => unary(agent, regs, a, b, UnaryOp::BitNot)?,
            op::NOT => unary(agent, regs, a, b, UnaryOp::Not)?,
            op::TYPEOF => {
                regs[a] = type_name_value(regs[b]);
            }
            op::LOAD_THIS => {
                regs[a] = crate::context::resolve_this_binding(agent)?;
            }
            op::LOAD_NEW_TARGET => {
                regs[a] = crate::context::get_new_target(agent)?;
            }
            op::SUPER_THIS_CHECK => {
                crate::context::resolve_this_binding(agent)?;
            }
            op::SUPER_BASE => {
                crate::context::resolve_this_binding(agent)?;
                regs[a] = crate::context::get_super_base(agent)?;
            }
            op::SUPER_GET_NAME => {
                let atom = imm!();
                super_get_name_reg(agent, regs, a, b, atom)?;
            }
            op::SUPER_GET_COMPUTED => {
                super_get_computed_reg(agent, regs, a, b, c)?;
            }
            op::SUPER_SET_NAME => {
                let atom = imm!();
                super_set_name_reg(agent, regs, a, b, atom, strict)?;
            }
            op::SUPER_SET_COMPUTED => {
                super_set_computed_reg(agent, regs, a, b, c, strict)?;
            }
            op::SUPER_DELETE => {
                return Err(JsError::new(
                    ErrorKind::ReferenceError,
                    "Unsupported reference to 'super'".into(),
                )
                .into());
            }
            op::SUPER_CTOR => {
                regs[a] = crate::context::get_super_constructor(agent)?;
            }
            op::SUPER_CALL => {
                let block = b;
                let Some(super_ctor) = regs.get(block).copied() else {
                    return Err(malformed("super call constructor register out of range").into());
                };
                let Some(args_end) = block.checked_add(1).and_then(|start| start.checked_add(c))
                else {
                    return Err(malformed("super call argument range overflow").into());
                };
                let Some(args) = regs.get(block + 1..args_end) else {
                    return Err(malformed("super call argument range out of bounds").into());
                };
                let result = super_call(agent, super_ctor, args)?;
                let Some(slot) = regs.get_mut(a) else {
                    return Err(malformed("super call destination register out of range").into());
                };
                *slot = result;
            }
            op::SUPER_CALL_SPREAD => {
                let block = b;
                let Some(super_ctor) = regs.get(block).copied() else {
                    return Err(malformed("super spread constructor register out of range").into());
                };
                let Some(arguments_array) = regs.get(block + 1).copied() else {
                    return Err(malformed("super spread arguments register out of range").into());
                };
                let values = array_values(agent, &arguments_array)?;
                let result = super_call(agent, super_ctor, &values)?;
                let Some(slot) = regs.get_mut(a) else {
                    return Err(malformed("super spread destination register out of range").into());
                };
                *slot = result;
            }
            op::TYPEOF_NAME => {
                let index = imm!();
                regs[a] = typeof_name(agent, chunk, env, index, strict)?;
            }
            op::JUMP => {
                let Some(&target) = code.get(ip) else {
                    return Err(malformed("truncated instruction").into());
                };
                let target = target as usize;
                backward_safe_point(agent, target, ip, &mut backward_ticks)?;
                ip = target;
            }
            op::JUMP_IF_FALSE => {
                let target = imm!() as usize;
                if !to_boolean_fast(regs[a]) {
                    backward_safe_point(agent, target, ip, &mut backward_ticks)?;
                    ip = target;
                }
            }
            op::JUMP_IF_TRUE => {
                let target = imm!() as usize;
                if to_boolean_fast(regs[a]) {
                    backward_safe_point(agent, target, ip, &mut backward_ticks)?;
                    ip = target;
                }
            }
            op::JUMP_IF_NOT_NULLISH => {
                let target = imm!() as usize;
                let value = regs[a];
                if !value.is_undefined() && !value.is_null() {
                    backward_safe_point(agent, target, ip, &mut backward_ticks)?;
                    ip = target;
                }
            }
            op::GET_PROP_NAME => {
                let index = imm!();
                get_named_property_reg(agent, chunk, regs, a, b, c, index)?;
            }
            op::GET_PROP_COMPUTED => {
                let key = crate::context::to_property_key(agent, &regs[c])?;
                let base_value = regs[b];
                let value = crate::context::get_property_key(agent, &base_value, &key, base_value)?;
                regs[a] = value;
            }
            op::SET_PROP_NAME => {
                let index = imm!();
                set_named_property_reg(agent, chunk, regs, a, b, c, index, strict)?;
            }
            op::SET_PROP_COMPUTED => {
                let key = crate::context::to_property_key(agent, &regs[b])?;
                let base_value = regs[a];
                let stored = regs[c];
                put_property(agent, base_value, key, stored, strict)?;
            }
            op::NEW_OBJECT => {
                let proto = agent
                    .current_realm()?
                    .intrinsics
                    .object_prototype()
                    .and_then(|value| crate::context::as_object(&value));
                regs[a] = Value::Object(crux::object::JsObject::ordinary_object_create(proto));
            }
            op::OBJECT_DEFINE => {
                let site_index = imm!() as usize;
                object_define(agent, chunk, env, regs, a, b, c, site_index)?;
            }
            op::OBJECT_FAST => {
                let site = imm!() as usize;
                let Some(names) = chunk.fast_objects.get(site) else {
                    return Err(malformed("object fast site index out of range").into());
                };
                let object = {
                    let Some(values) = regs.get(b..b + c) else {
                        return Err(malformed("object fast value range out of bounds").into());
                    };
                    crate::ir::object_fast_create(agent, names.as_ref(), values)?
                };
                regs[a] = object;
            }
            op::OBJECT_SPREAD => {
                object_spread(agent, regs, a, b)?;
            }
            op::NEW_REGEXP => {
                regs[a] = new_regexp(agent, regs, b, c)?;
            }
            op::TEMPLATE_SUB => {
                regs[a] = template_sub(agent, regs, b)?;
            }
            op::TEMPLATE_JOIN => {
                let site = imm!() as usize;
                regs[a] = template_join(agent, chunk, regs, b, site)?;
            }
            op::TEMPLATE_OBJECT => {
                let site = imm!() as usize;
                regs[a] = template_object(agent, chunk, site)?;
            }
            op::NEW_ARRAY => {
                regs[a] = new_array(agent, regs, b, c)?;
            }
            op::GET_INDEX => get_indexed_property_reg(agent, regs, a, b, c)?,
            op::SET_INDEX => set_indexed_property_reg(agent, regs, a, b, c, strict)?,
            op::INC => {
                regs[a] = update_value(agent, regs[a], true)?;
            }
            op::DEC => {
                regs[a] = update_value(agent, regs[a], false)?;
            }
            op::CALL => {
                let site = imm!() as usize;
                let block = b;
                let argc = c;
                let callee = regs[block];
                let this = regs[block + 1];
                let args_start_rel = block + 2;
                let args_end_rel = args_start_rel + argc;
                reject_class_constructor_call(agent, &callee)?;
                if let Some(pinned) = call_chunk_for(chunk, site, &callee) {
                    if pinned.get().method_leaf
                        && let Some(value) = try_method_leaf_call(
                            agent,
                            pinned.get(),
                            this,
                            regs,
                            args_start_rel,
                            argc,
                            leaf_regs,
                        )?
                    {
                        regs[a] = value;
                        continue;
                    }
                    let env = if pinned.get().env_leaf {
                        leaf_closure_env(agent, &callee)
                    } else {
                        None
                    };
                    if let Some(value) =
                        try_leaf_call(pinned.get(), env, regs, args_start_rel, argc, leaf_regs)?
                    {
                        regs[a] = value;
                        continue;
                    }
                    let args_start = u32::try_from(base + args_start_rel)
                        .map_err(|_| malformed("register window overflow"))?;
                    let argc =
                        u8::try_from(argc).map_err(|_| malformed("too many call arguments"))?;
                    let return_dest = a as u8;
                    sync_frame!();
                    pending_call.callee = callee;
                    pending_call.chunk = Some(ChunkRef::Pinned(pinned));
                    pending_call.args_start = args_start;
                    pending_call.return_dest = return_dest;
                    pending_call.argc = argc;
                    pending_call.this = this;
                    pending_call.construct = false;
                    return Ok(FrameOutcome::Call);
                }
                regs[a] = call_generic(agent, callee, this, regs, args_start_rel, args_end_rel)?;
            }
            op::EVAL_CALL => {
                let block = b;
                let argc = c;
                let Some(callee) = regs.get(block).copied() else {
                    return Err(malformed("eval call callee register out of range").into());
                };
                let Some(this) = regs.get(block + 1).copied() else {
                    return Err(malformed("eval call receiver register out of range").into());
                };
                let args_start_rel = block + 2;
                let args_end_rel = args_start_rel + argc;
                let Some(args) = regs.get(args_start_rel..args_end_rel) else {
                    return Err(malformed("eval call argument window out of range").into());
                };
                let result = eval_call_dispatch(agent, callee, this, args, strict)?;
                regs[a] = result;
            }
            op::NEW => {
                let site = imm!() as usize;
                let cur_ip = ip as u32;
                if new_op(
                    agent,
                    chunk,
                    env,
                    regs,
                    pending_call,
                    frame_ip,
                    frame_env,
                    base,
                    a,
                    b,
                    c,
                    site,
                    cur_ip,
                )? {
                    return Ok(FrameOutcome::Call);
                }
            }
            op::CALL_INTRINSIC => {
                let imm = imm!();
                let kind = crate::ir::INTRINSICS
                    .get((imm & 0xFF) as usize)
                    .copied()
                    .ok_or_else(|| malformed("unknown intrinsic"))?;
                let site = ((imm >> 8) & 0xFF) as usize;
                let sync = (imm >> 16) as usize;
                let block = b;
                let argc = c;
                let callee = regs[block];
                let this = regs[block + 1];
                let args_start_rel = block + 2;
                let fn_id = match callee.kind() {
                    ValueKind::Function(function) => Some(function.id()),
                    _ => None,
                };
                let cached = chunk.call_cells.get(site).map(|cell| cell.get());
                let mut matched = false;
                let mut pinned = None;
                if let Some(id) = fn_id
                    && id != 0
                    && let Some(cell) = cached
                    && cell.fn_id == id
                    && !cell.negative
                {
                    if cell.chunk.is_null() {
                        matched = true;
                    } else {
                        pinned = Some(PinnedChunk(cell.chunk));
                    }
                } else if !cached
                    .is_some_and(|cell| cell.negative && cell.fn_id == fn_id.unwrap_or(0))
                    && resolve_intrinsic_miss(agent, chunk, site, kind, callee, fn_id)
                {
                    matched = true;
                }
                if matched {
                    let fast = match kind {
                        crate::ir::Intrinsic::StringCharCodeAt => {
                            let argument = regs[args_start_rel];
                            if let Some(value) = argument.as_number()
                                && let Some(string) = this.as_string()
                            {
                                let position = crux::convert::to_integer_or_infinity(value);
                                let size = string.len() as f64;
                                let number = if position < 0.0 || position >= size {
                                    f64::NAN
                                } else {
                                    string.code_unit(position as usize).unwrap_or(0) as f64
                                };
                                Some(Value::Number(number))
                            } else {
                                None
                            }
                        }
                        crate::ir::Intrinsic::MathAbs
                        | crate::ir::Intrinsic::MathCeil
                        | crate::ir::Intrinsic::MathFloor
                        | crate::ir::Intrinsic::MathTrunc
                        | crate::ir::Intrinsic::MathSqrt => regs
                            .get(args_start_rel)
                            .copied()
                            .and_then(|value| value.as_number())
                            .map(|value| {
                                let number = match kind {
                                    crate::ir::Intrinsic::MathAbs => value.abs(),
                                    crate::ir::Intrinsic::MathCeil => value.ceil(),
                                    crate::ir::Intrinsic::MathFloor => value.floor(),
                                    crate::ir::Intrinsic::MathTrunc => value.trunc(),
                                    _ => value.sqrt(),
                                };
                                Value::Number(number)
                            }),
                        crate::ir::Intrinsic::ArrayForEach => {
                            if argc != 1 {
                                None
                            } else {
                                let callback = regs
                                    .get(args_start_rel)
                                    .copied()
                                    .unwrap_or(Value::Undefined);
                                array_for_each_intrinsic(agent, this, callback, leaf_regs)?
                            }
                        }
                        _ => {
                            let Some(args) = regs.get(args_start_rel..args_start_rel + argc) else {
                                return Err(malformed("call argument window out of range").into());
                            };
                            call_intrinsic_fast(agent, kind, this, callee, args)?
                        }
                    };
                    if let Some(value) = fast {
                        regs[a] = value;
                    } else {
                        regs[a] = call_intrinsic_slow(
                            agent,
                            chunk,
                            env,
                            global_cells,
                            regs,
                            callee,
                            this,
                            args_start_rel,
                            argc,
                            sync,
                            strict,
                        )?;
                    }
                } else if sync == 0 {
                    let pinned = pinned.or_else(|| call_chunk_for(chunk, site, &callee));
                    if let Some(pinned) = pinned {
                        if pinned.get().method_leaf
                            && let Some(value) = try_method_leaf_call(
                                agent,
                                pinned.get(),
                                this,
                                regs,
                                args_start_rel,
                                argc,
                                leaf_regs,
                            )?
                        {
                            regs[a] = value;
                            continue;
                        }
                        let env = if pinned.get().env_leaf {
                            leaf_closure_env(agent, &callee)
                        } else {
                            None
                        };
                        if let Some(value) =
                            try_leaf_call(pinned.get(), env, regs, args_start_rel, argc, leaf_regs)?
                        {
                            regs[a] = value;
                            continue;
                        }
                        let args_start = u32::try_from(base + args_start_rel)
                            .map_err(|_| malformed("register window overflow"))?;
                        let argc =
                            u8::try_from(argc).map_err(|_| malformed("too many call arguments"))?;
                        let return_dest = a as u8;
                        sync_frame!();
                        pending_call.callee = callee;
                        pending_call.chunk = Some(ChunkRef::Pinned(pinned));
                        pending_call.args_start = args_start;
                        pending_call.return_dest = return_dest;
                        pending_call.argc = argc;
                        pending_call.this = this;
                        pending_call.construct = false;
                        return Ok(FrameOutcome::Call);
                    }
                    regs[a] = call_generic(
                        agent,
                        callee,
                        this,
                        regs,
                        args_start_rel,
                        args_start_rel + argc,
                    )?;
                } else {
                    regs[a] = call_intrinsic_slow(
                        agent,
                        chunk,
                        env,
                        global_cells,
                        regs,
                        callee,
                        this,
                        args_start_rel,
                        argc,
                        sync,
                        strict,
                    )?;
                }
            }
            op::CALL_APPLY | op::CALL_CALL => {
                let site = imm!() as usize;
                let kind = if opcode == op::CALL_APPLY {
                    crate::ir::ApplyKind::Apply
                } else {
                    crate::ir::ApplyKind::Call
                };
                let block = b;
                let argc = c;
                let resolved = regs[block];
                let receiver = regs[block + 1];
                match call_apply_op(
                    agent,
                    chunk,
                    site,
                    kind,
                    regs,
                    resolved,
                    receiver,
                    block + 2,
                    argc,
                    leaf_regs,
                )? {
                    ApplyOutcome::Done(value) => regs[a] = value,
                    ApplyOutcome::Frame {
                        callee,
                        this,
                        pinned,
                        args_start_rel,
                        argc,
                    } => {
                        let args_start = u32::try_from(base + args_start_rel)
                            .map_err(|_| malformed("register window overflow"))?;
                        let argc =
                            u8::try_from(argc).map_err(|_| malformed("too many call arguments"))?;
                        let return_dest = a as u8;
                        sync_frame!();
                        pending_call.callee = callee;
                        pending_call.chunk = Some(ChunkRef::Pinned(pinned));
                        pending_call.args_start = args_start;
                        pending_call.return_dest = return_dest;
                        pending_call.argc = argc;
                        pending_call.this = this;
                        pending_call.construct = false;
                        return Ok(FrameOutcome::Call);
                    }
                }
            }
            op::RETURN => {
                close_for_of_for_return(agent, for_of_roots, *frame_for_of_base)?;
                let value = regs[a];
                *frame_env = env;
                if a != 0 {
                    regs[0] = value;
                }
                return Ok(FrameOutcome::Return(value));
            }
            op::THROW => {
                return Err(crate::flow::uncaught_error(regs[a]).into());
            }
            op::TRY_PUSH | op::TRY_PUSH_FINALLY => {
                let catch_ip = imm!();
                frame_handlers.push(TryHandler {
                    catch_ip,
                    env,
                    env_stack_len: env_stack.len() as u32,
                    ref_len: var_ref_roots.refs.borrow().len() as u32,
                    err_reg: a as u8,
                    class_depth: frame_classes.len(),
                });
            }
            op::TRY_POP => {
                if frame_handlers.pop().is_none() {
                    return Err(malformed("try handler stack underflow").into());
                }
            }
            op::CHECK_PROP_KEY => {
                let base = regs[a];
                if matches!(base.kind(), ValueKind::Null | ValueKind::Undefined) {
                    return Err(JsError::new(
                        ErrorKind::TypeError,
                        "Cannot read properties of null".into(),
                    )
                    .into());
                }
                let key = regs[b];
                regs[b] = convert_to_property_key(agent, key)?;
            }
            op::INIT_TDZ => {
                regs[a] = Value::uninitialized();
            }
            op::LOAD_LEXICAL => {
                let index = imm!();
                load_lexical(chunk, regs, a, b, index)?;
            }
            op::STORE_LEXICAL => {
                let index = imm!();
                store_lexical(chunk, regs, a, b, c, index)?;
            }
            op::INIT_LEXICAL => {
                let value = regs[a];
                regs[b] = value;
            }
            op::INIT_BINDING => {
                let index = imm!();
                init_binding(chunk, env, regs, a, index, strict)?;
            }
            op::USING_INIT => {
                let value = regs[a];
                let mut roots = crux::heap::RootScope::new();
                roots.root_value(value);
                roots.root_box(env);
                let resource = crate::eval::create_disposable_resource(
                    agent,
                    &value,
                    crate::eval::DisposalKind::Sync,
                )?;
                roots.root_value(resource.value);
                roots.root_value(resource.method);
                env.add_disposable_resource(resource);
            }
            op::ENTER_WITH => {
                let value = regs[a];
                let mut roots = crux::heap::RootScope::new();
                roots.root_value(value);
                roots.root_box(env);
                let object_value = crate::context::to_object(agent, &value)?;
                roots.root_value(object_value);
                let object = crate::context::as_object(&object_value).ok_or_else(|| {
                    JsError::new(
                        ErrorKind::TypeError,
                        "Cannot use 'with' on a non-object value".into(),
                    )
                })?;
                let with_env = crate::env::new_object_environment(object, true, Some(env));
                roots.root_box(with_env);
                env_stack.push(env);
                agent.running_context_mut()?.lexical_environment = with_env;
                env = with_env;
                *frame_env = with_env;
            }
            op::LEAVE_WITH => {
                let old_env = env_stack
                    .pop()
                    .ok_or_else(|| malformed("with stack underflow"))?;
                agent.running_context_mut()?.lexical_environment = old_env;
                env = old_env;
                *frame_env = old_env;
            }
            op::RESOLVE_IDENT_PUSH => {
                let index = imm!();
                let name = name_of(chunk, index)?;
                let reference = resolve_binding_from(env, &name, strict)?;
                var_ref_roots.refs.borrow_mut().push(reference);
            }
            op::GET_REF_VALUE => {
                let reference = var_ref_roots
                    .refs
                    .borrow()
                    .last()
                    .cloned()
                    .ok_or_else(|| malformed("reference stack underflow"))?;
                let value = get_value(agent, &reference)?;
                regs[a] = value;
            }
            op::GET_REF_THIS => {
                let reference = var_ref_roots
                    .refs
                    .borrow()
                    .last()
                    .cloned()
                    .ok_or_else(|| malformed("reference stack underflow"))?;
                regs[a] = crate::context::get_this_value(&reference);
            }
            op::POP_REF => {
                if var_ref_roots.refs.borrow_mut().pop().is_none() {
                    return Err(malformed("reference stack underflow").into());
                }
            }
            op::STORE_REF_POP => {
                let reference = var_ref_roots
                    .refs
                    .borrow_mut()
                    .pop()
                    .ok_or_else(|| malformed("reference stack underflow"))?;
                let value = regs[a];
                let mut roots = crux::heap::RootScope::new();
                roots.root(&reference);
                roots.root_value(value);
                put_value(agent, &reference, value)?;
            }
            op::ENTER_SCOPE => {
                let index = imm!() as usize;
                env = enter_scope(agent, chunk, env_stack, env, index)?;
                *frame_env = env;
            }
            op::EXIT_SCOPE => {
                let exiting = env;
                let old_env = env_stack
                    .pop()
                    .ok_or_else(|| malformed("scope stack underflow"))?;
                let dispose_result = dispose_env_normal(agent, &exiting);
                agent.running_context_mut()?.lexical_environment = old_env;
                env = old_env;
                *frame_env = old_env;
                dispose_result?;
            }
            op::ENTER_PER_ITERATION => {
                let index = imm!() as usize;
                env = enter_per_iteration(agent, chunk, env, index)?;
                *frame_env = env;
            }
            op::INT_LOAD_IMM => {
                ints[a] = (imm!() as i32) as f64;
            }
            op::INT_MOVE => {
                ints[a] = ints[b];
            }
            op::INT_ADD
            | op::INT_SUB
            | op::INT_MUL
            | op::INT_ADD_WRAP
            | op::INT_SUB_WRAP
            | op::INT_BIT_AND
            | op::INT_BIT_OR
            | op::INT_BIT_XOR
            | op::INT_SHL
            | op::INT_SHR
            | op::INT_REM
            | op::INT_MUL_WRAP
            | op::INT_REM_WRAP => {
                ints[a] = int_binary_number(opcode, ints[b], ints[c]);
            }
            op::INT_TRUNC => {
                ints[a] = to_int32_number(ints[b]) as f64;
            }
            op::INT_BIT_NOT => {
                ints[a] = (!to_int32_number(ints[b])) as f64;
            }
            op::INT_NEG | op::INT_NEG_WRAP => {
                ints[a] = if opcode == op::INT_NEG_WRAP {
                    to_int32_number(-ints[b]) as f64
                } else {
                    -ints[b]
                };
            }
            op::INT_INC | op::INT_DEC => {
                ints[a] = if opcode == op::INT_INC {
                    ints[a] + 1.0
                } else {
                    ints[a] - 1.0
                };
            }
            op::INT_CMP_LT | op::INT_CMP_LE | op::INT_CMP_GT | op::INT_CMP_GE => {
                let left = ints[b];
                let right = ints[c];
                let result = match opcode {
                    op::INT_CMP_LT => left < right,
                    op::INT_CMP_LE => left <= right,
                    op::INT_CMP_GT => left > right,
                    _ => left >= right,
                };
                regs[a] = Value::Boolean(result);
            }
            op::INT_CHECK_TARGETS => {
                let index = imm!() as usize;
                if let Some(fallback) = int_check_targets(chunk, env, index)? {
                    ip = fallback;
                }
            }
            op::INT_HOIST_PROPS => {
                let index = imm!() as usize;
                match int_hoist_props(chunk, regs, ints, index)? {
                    IntRegionPrep::Fallback(fallback) => ip = fallback,
                    IntRegionPrep::Armed { exit, fallback } => {
                        int_region = None;
                        int_valid = false;
                        int_exit = exit;
                        int_fallback = fallback;
                    }
                }
            }
            op::INT_CHECK_DENSE => {
                let index = imm!() as usize;
                if let Some(fallback) = int_check_dense(chunk, regs, index)? {
                    ip = fallback;
                }
            }
            op::INT_ENTER => {
                let index = imm!() as usize;
                match int_enter(chunk, regs, ints, index)? {
                    IntRegionPrep::Fallback(fallback) => {
                        int_region = None;
                        int_valid = false;
                        ip = fallback;
                    }
                    IntRegionPrep::Armed { fallback, .. } => {
                        let pure = chunk
                            .int_regions
                            .get(index)
                            .is_some_and(|region| region.pure_arith);
                        let outcome = run_int_region(
                            agent,
                            chunk,
                            regs,
                            ints,
                            ip,
                            fallback,
                            pure,
                            &mut backward_ticks,
                        )?;
                        int_region = None;
                        int_valid = false;
                        ip = match outcome {
                            IntRegionOutcome::Normal(next) => next,
                            IntRegionOutcome::Fallback(target) => target,
                        };
                    }
                }
            }
            op::INT_EXIT => {
                let index = imm!() as usize;
                let active = int_valid && int_region == Some(index);
                int_region = None;
                if !active {
                    int_valid = false;
                    ip = int_fallback;
                } else if let Some(fallback) = int_exit_region(chunk, regs, ints, index)? {
                    int_valid = false;
                    ip = fallback;
                }
            }
            op::INT_JUMP_IF_FALSE_LT
            | op::INT_JUMP_IF_FALSE_LE
            | op::INT_JUMP_IF_FALSE_GT
            | op::INT_JUMP_IF_FALSE_GE => {
                let target = imm!() as usize;
                let left = ints[b];
                let right = ints[c];
                let holds = match opcode {
                    op::INT_JUMP_IF_FALSE_LT => left < right,
                    op::INT_JUMP_IF_FALSE_LE => left <= right,
                    op::INT_JUMP_IF_FALSE_GT => left > right,
                    _ => left >= right,
                };
                if !holds {
                    ip = target;
                }
            }
            op::INT_INC_JUMP | op::INT_DEC_JUMP => {
                let Some(&target) = code.get(ip) else {
                    return Err(malformed("truncated instruction").into());
                };
                let target = target as usize;
                ints[a] = if opcode == op::INT_INC_JUMP {
                    ints[a] + 1.0
                } else {
                    ints[a] - 1.0
                };
                backward_safe_point(agent, target, ip, &mut backward_ticks)?;
                ip = target;
            }
            op::BUILDER_ENTER => {
                let fallback = imm!() as usize;
                let slot = a;
                let guard1 = b;
                let guard2 = c;
                let guards_ok = (guard1 == 255 || regs.get(guard1).is_some_and(|v| v.is_number()))
                    && (guard2 == 255 || regs.get(guard2).is_some_and(|v| v.is_number()));
                let text = regs[slot].as_string();
                if builder.active || !guards_ok || text.is_none() {
                    ip = fallback;
                } else if let Some(text) = text {
                    builder.bind(slot, &text);
                }
            }
            op::BUILDER_APPEND => {
                let value = regs[b];
                builder.append(agent, regs, a, value)?;
            }
            op::BUILDER_LENGTH => {
                builder.length(agent, regs, a, b)?;
            }
            op::BUILDER_STORE => {
                if builder.active {
                    builder.materialize(regs);
                }
            }
            op::FOR_IN_BEGIN => {
                for_in_begin(agent, regs, frame_for_in, for_in_roots, a, b)?;
            }
            op::FOR_IN_NEXT => {
                let target = imm!() as usize;
                if !for_in_next(regs, frame_for_in, for_in_roots, a, b, c)? {
                    ip = target;
                }
            }
            op::FOR_OF_BEGIN => {
                let loop_end = imm!();
                let loop_start = ip as u32;
                for_of_begin(agent, regs, for_of_roots, a, loop_start, loop_end)?;
            }
            op::FOR_OF_NEXT => {
                let target = imm!() as usize;
                if !for_of_next(agent, regs, for_of_roots, a)? {
                    ip = target;
                }
            }
            op::FOR_OF_CLOSE => {
                for_of_close(agent, for_of_roots)?;
            }
            op::ITER_BEGIN => {
                let end = imm!();
                let start = ip as u32;
                iter_begin(agent, regs, for_of_roots, a, start, end)?;
            }
            op::ITER_NEXT => {
                iter_next(agent, regs, for_of_roots, a)?;
            }
            op::ITER_REST => {
                iter_rest(agent, regs, for_of_roots, a)?;
            }
            op::ITER_END => {
                iter_end(agent, for_of_roots)?;
            }
            op::OBJECT_REST => {
                object_rest(agent, regs, a, b, c)?;
            }
            op::REQUIRE_OBJECT => {
                require_object(regs, a)?;
            }
            op::DELETE_PROP_NAME => {
                let name = imm!();
                delete_prop_name(agent, regs, a, b, name, strict)?;
            }
            op::DELETE_PROP_COMPUTED => {
                delete_prop_computed(agent, regs, a, b, c, strict)?;
            }
            op::DELETE_IDENT => {
                let index = imm!() as usize;
                delete_ident(agent, chunk, env, regs, a, index, strict)?;
            }
            op::ARRAY_BEGIN => {
                let array = crate::builtins::array::array_create(agent, 0.0)?;
                regs[a] = Value::Object(array);
            }
            op::ARRAY_HOLE => {
                let Some(array) = regs.get(a).copied() else {
                    return Err(malformed("array hole register out of range").into());
                };
                array_append_hole(agent, &array)?;
            }
            op::ARRAY_APPEND => {
                let Some(array) = regs.get(a).copied() else {
                    return Err(malformed("array append register out of range").into());
                };
                let Some(value) = regs.get(b).copied() else {
                    return Err(malformed("array append value register out of range").into());
                };
                array_append_value(agent, &array, value)?;
            }
            op::ARRAY_SPREAD => {
                let Some(array) = regs.get(a).copied() else {
                    return Err(malformed("array spread register out of range").into());
                };
                let Some(iterable) = regs.get(b).copied() else {
                    return Err(malformed("array spread iterable register out of range").into());
                };
                array_spread_values(agent, &array, iterable)?;
            }
            op::CALL_SPREAD => {
                let block = b;
                let Some(callee) = regs.get(block).copied() else {
                    return Err(malformed("call spread callee register out of range").into());
                };
                let Some(this) = regs.get(block + 1).copied() else {
                    return Err(malformed("call spread receiver register out of range").into());
                };
                let Some(arguments_array) = regs.get(block + 2).copied() else {
                    return Err(malformed("call spread arguments register out of range").into());
                };
                let values = array_values(agent, &arguments_array)?;
                let result = call_function_or_builtin(agent, &callee, this, &values)?;
                let Some(slot) = regs.get_mut(a) else {
                    return Err(malformed("call spread destination register out of range").into());
                };
                *slot = result;
            }
            op::EVAL_CALL_SPREAD => {
                let block = b;
                let Some(callee) = regs.get(block).copied() else {
                    return Err(malformed("eval spread callee register out of range").into());
                };
                let Some(this) = regs.get(block + 1).copied() else {
                    return Err(malformed("eval spread receiver register out of range").into());
                };
                let Some(arguments_array) = regs.get(block + 2).copied() else {
                    return Err(malformed("eval spread arguments register out of range").into());
                };
                let values = array_values(agent, &arguments_array)?;
                let result = eval_call_dispatch(agent, callee, this, &values, strict)?;
                regs[a] = result;
            }
            op::NEW_SPREAD => {
                let Some(callee) = regs.get(b).copied() else {
                    return Err(malformed("new spread callee register out of range").into());
                };
                let Some(arguments_array) = regs.get(c).copied() else {
                    return Err(malformed("new spread arguments register out of range").into());
                };
                let values = array_values(agent, &arguments_array)?;
                let result = crate::function::construct(agent, &callee, &values, &callee)?;
                let Some(slot) = regs.get_mut(a) else {
                    return Err(malformed("new spread destination register out of range").into());
                };
                *slot = result;
            }
            op::IMPORT_CALL => {
                let imm = imm!();
                let has_options = imm & 0b100 != 0;
                let phase = match imm & 0b11 {
                    0 => syntax::ast::ImportPhase::Import,
                    1 => syntax::ast::ImportPhase::Source,
                    2 => syntax::ast::ImportPhase::Defer,
                    _ => return Err(malformed("unknown import phase").into()),
                };
                let Some(specifier) = regs.get(b).copied() else {
                    return Err(malformed("import call specifier register out of range").into());
                };
                let options = if has_options {
                    let Some(options) = regs.get(c).copied() else {
                        return Err(malformed("import call options register out of range").into());
                    };
                    Some(options)
                } else {
                    None
                };
                let mut roots = crux::heap::RootScope::new();
                roots.root_value(specifier);
                if let Some(options) = options {
                    roots.root_value(options);
                }
                let promise =
                    crate::module::dynamic_import(agent, &specifier, options.as_ref(), phase)?;
                let Some(slot) = regs.get_mut(a) else {
                    return Err(malformed("import call destination register out of range").into());
                };
                *slot = promise;
            }
            op::CLASS_BEGIN => {
                let site_index = imm!() as usize;
                let Some(site) = chunk.classes.get(site_index) else {
                    return Err(malformed("class site index out of range").into());
                };
                env = class_begin(agent, &site.class, env, frame_classes)?;
                *frame_env = env;
                strict = true;
            }
            op::CLASS_HERITAGE => {
                let site_index = imm!() as usize;
                let Some(site) = chunk.classes.get(site_index) else {
                    return Err(malformed("class site index out of range").into());
                };
                if !site.has_heritage {
                    return Err(malformed("CLASS_HERITAGE on a base class").into());
                }
                let Some(superclass) = regs.get(a).copied() else {
                    return Err(malformed("class heritage register out of range").into());
                };
                let mut roots = crux::heap::RootScope::new();
                roots.root_value(superclass);
                let heritage = crate::class::resolve_heritage(agent, Some(superclass))?;
                let proto = heritage
                    .proto_parent
                    .map(Value::Object)
                    .unwrap_or(Value::Null);
                let super_constructor = heritage.super_constructor.unwrap_or(Value::Undefined);
                let Some(state) = frame_classes.last_mut() else {
                    return Err(malformed("CLASS_HERITAGE without CLASS_BEGIN").into());
                };
                state.heritage = Some(heritage);
                let Some(proto_slot) = regs.get_mut(site.heritage_proto_reg as usize) else {
                    return Err(malformed("class heritage register out of range").into());
                };
                *proto_slot = proto;
                let Some(super_slot) = regs.get_mut(site.heritage_super_reg as usize) else {
                    return Err(malformed("class heritage register out of range").into());
                };
                *super_slot = super_constructor;
            }
            op::CLASS_FINISH => {
                let site_index = imm!() as usize;
                let Some(site) = chunk.classes.get(site_index) else {
                    return Err(malformed("class site index out of range").into());
                };
                let Some(state) = frame_classes.pop() else {
                    return Err(malformed("CLASS_FINISH without CLASS_BEGIN").into());
                };
                env = state.outer_env;
                strict = *frame_flags & FRAME_STRICT != 0 || !frame_classes.is_empty();
                if let Ok(mut context) = agent.running_context_mut() {
                    context.lexical_environment = state.outer_env;
                    context.private_environment = state.outer_private_env;
                }
                let value = class_finish(agent, chunk, site, regs, state)?;
                regs[a] = value;
                sync_frame!();
            }
            op::GET_PRIVATE => {
                let atom = imm!();
                get_private_reg(agent, regs, a, b, atom)?;
            }
            op::SET_PRIVATE => {
                let atom = imm!();
                set_private_reg(agent, regs, a, b, atom)?;
            }
            op::PRIVATE_IN => {
                let atom = imm!();
                private_in_reg(agent, regs, a, b, atom)?;
            }
            op::INT_GET_PROP => {
                let name = imm!();
                let value = try_read_object_property(agent, chunk, regs[b], c, name)
                    .and_then(|value| value.as_number());
                if let Some(value) = value {
                    ints[a] = value;
                } else {
                    int_valid = false;
                    ip = int_exit;
                }
            }
            op::INT_GET_INDEX => {
                let Some(value) = dense_int_load(regs, ints, b, c)? else {
                    int_valid = false;
                    ip = int_exit;
                    continue;
                };
                let Some(dest) = ints.get_mut(a) else {
                    return Err(malformed("int register index out of range").into());
                };
                *dest = value;
            }
            op::MAKE_FUNCTION => {
                let index = imm!() as usize;
                regs[a] = make_function(agent, chunk, env, index)?;
            }
            op::SUPER_GLOBAL_GLOBAL_IMM_AND_INDEX_ADD_STORE_MOVE_MOVE => {
                let insn = super_insn!();
                let s = &insn.steps;
                super_load_step(agent, chunk, env, global_cells, regs, &s[0], strict)?;
                super_load_step(agent, chunk, env, global_cells, regs, &s[1], strict)?;
                load_imm_reg(regs, s[2].a as usize, s[2].imm);
                fast_binary_reg(
                    agent,
                    regs,
                    s[3].a as usize,
                    s[3].b as usize,
                    s[3].c as usize,
                    BinaryOp::BitAnd,
                )?;
                get_indexed_property_reg(
                    agent,
                    regs,
                    s[4].a as usize,
                    s[4].b as usize,
                    s[4].c as usize,
                )?;
                fast_binary_reg(
                    agent,
                    regs,
                    s[5].a as usize,
                    s[5].b as usize,
                    s[5].c as usize,
                    BinaryOp::Add,
                )?;
                super_store_step(agent, chunk, env, global_cells, regs, &s[6], strict)?;
                move_reg(regs, s[7].a as usize, s[7].b as usize);
                move_reg(regs, s[8].a as usize, s[8].b as usize);
            }
            op::SUPER_GLOBAL_MOVE_GET_PROP_GLOBAL_IMM_AND_MOVE => {
                let insn = super_insn!();
                let s = &insn.steps;
                super_load_step(agent, chunk, env, global_cells, regs, &s[0], strict)?;
                move_reg(regs, s[1].a as usize, s[1].b as usize);
                get_named_property_reg(
                    agent,
                    chunk,
                    regs,
                    s[2].a as usize,
                    s[2].b as usize,
                    s[2].c as usize,
                    s[2].imm,
                )?;
                super_load_step(agent, chunk, env, global_cells, regs, &s[3], strict)?;
                load_imm_reg(regs, s[4].a as usize, s[4].imm);
                fast_binary_reg(
                    agent,
                    regs,
                    s[5].a as usize,
                    s[5].b as usize,
                    s[5].c as usize,
                    BinaryOp::BitAnd,
                )?;
                move_reg(regs, s[6].a as usize, s[6].b as usize);
            }
            op::SUPER_GLOBAL_GLOBAL_ADD_IMM_OR_STORE_MOVE_MOVE => {
                let insn = super_insn!();
                let s = &insn.steps;
                super_load_step(agent, chunk, env, global_cells, regs, &s[0], strict)?;
                super_load_step(agent, chunk, env, global_cells, regs, &s[1], strict)?;
                fast_binary_reg(
                    agent,
                    regs,
                    s[2].a as usize,
                    s[2].b as usize,
                    s[2].c as usize,
                    BinaryOp::Add,
                )?;
                load_imm_reg(regs, s[3].a as usize, s[3].imm);
                fast_binary_reg(
                    agent,
                    regs,
                    s[4].a as usize,
                    s[4].b as usize,
                    s[4].c as usize,
                    BinaryOp::BitOr,
                )?;
                super_store_step(agent, chunk, env, global_cells, regs, &s[5], strict)?;
                move_reg(regs, s[6].a as usize, s[6].b as usize);
                move_reg(regs, s[7].a as usize, s[7].b as usize);
            }
            op::SUPER_GLOBAL_GLOBAL_IMM_ADD_SET_PROP_MOVE_MOVE => {
                let insn = super_insn!();
                let s = &insn.steps;
                super_load_step(agent, chunk, env, global_cells, regs, &s[0], strict)?;
                super_load_step(agent, chunk, env, global_cells, regs, &s[1], strict)?;
                load_imm_reg(regs, s[2].a as usize, s[2].imm);
                fast_binary_reg(
                    agent,
                    regs,
                    s[3].a as usize,
                    s[3].b as usize,
                    s[3].c as usize,
                    BinaryOp::Add,
                )?;
                set_named_property_reg(
                    agent,
                    chunk,
                    regs,
                    s[4].a as usize,
                    s[4].b as usize,
                    s[4].c as usize,
                    s[4].imm,
                    strict,
                )?;
                move_reg(regs, s[5].a as usize, s[5].b as usize);
                move_reg(regs, s[6].a as usize, s[6].b as usize);
            }
            op::SUPER_GLOBAL_MOVE_UNDEFINED_GLOBAL_MOVE_GLOBAL_MOVE => {
                let insn = super_insn!();
                let s = &insn.steps;
                super_load_step(agent, chunk, env, global_cells, regs, &s[0], strict)?;
                move_reg(regs, s[1].a as usize, s[1].b as usize);
                load_undefined_reg(regs, s[2].a as usize);
                super_load_step(agent, chunk, env, global_cells, regs, &s[3], strict)?;
                move_reg(regs, s[4].a as usize, s[4].b as usize);
                super_load_step(agent, chunk, env, global_cells, regs, &s[5], strict)?;
                move_reg(regs, s[6].a as usize, s[6].b as usize);
            }
            op::SUPER_GLOBAL_MOVE_INC_STORE_JUMP => {
                if ip >= code_len {
                    return Err(malformed("truncated instruction").into());
                }
                let index = code[ip] as usize;
                let insn = match chunk.supers.get(index) {
                    Some(insn) => insn,
                    None => return Err(malformed("superinstruction index out of range").into()),
                };
                let s = &insn.steps;
                super_load_step(agent, chunk, env, global_cells, regs, &s[0], strict)?;
                move_reg(regs, s[1].a as usize, s[1].b as usize);
                let dest = s[2].a as usize;
                regs[dest] = update_value(agent, regs[dest], true)?;
                super_store_step(agent, chunk, env, global_cells, regs, &s[3], strict)?;
                let target = s[4].imm as usize;
                backward_safe_point(agent, target, ip, &mut backward_ticks)?;
                ip = target;
            }
            op::SUPER_IMM_OR_STORE_MOVE_MOVE => {
                let insn = super_insn!();
                let s = &insn.steps;
                load_imm_reg(regs, s[0].a as usize, s[0].imm);
                fast_binary_reg(
                    agent,
                    regs,
                    s[1].a as usize,
                    s[1].b as usize,
                    s[1].c as usize,
                    BinaryOp::BitOr,
                )?;
                super_store_step(agent, chunk, env, global_cells, regs, &s[2], strict)?;
                move_reg(regs, s[3].a as usize, s[3].b as usize);
                move_reg(regs, s[4].a as usize, s[4].b as usize);
            }
            op::SUPER_GLOBAL_GLOBAL_SET_PROP_MOVE_MOVE => {
                let insn = super_insn!();
                let s = &insn.steps;
                super_load_step(agent, chunk, env, global_cells, regs, &s[0], strict)?;
                super_load_step(agent, chunk, env, global_cells, regs, &s[1], strict)?;
                set_named_property_reg(
                    agent,
                    chunk,
                    regs,
                    s[2].a as usize,
                    s[2].b as usize,
                    s[2].c as usize,
                    s[2].imm,
                    strict,
                )?;
                move_reg(regs, s[3].a as usize, s[3].b as usize);
                move_reg(regs, s[4].a as usize, s[4].b as usize);
            }
            op::SUPER_ADD_STORE_MOVE_MOVE => {
                let insn = super_insn!();
                let s = &insn.steps;
                fast_binary_reg(
                    agent,
                    regs,
                    s[0].a as usize,
                    s[0].b as usize,
                    s[0].c as usize,
                    BinaryOp::Add,
                )?;
                super_store_step(agent, chunk, env, global_cells, regs, &s[1], strict)?;
                move_reg(regs, s[2].a as usize, s[2].b as usize);
                move_reg(regs, s[3].a as usize, s[3].b as usize);
            }
            op::SUPER_GLOBAL_IMM_LT_JUMP_IF_FALSE
            | op::SUPER_GLOBAL_IMM_GT_JUMP_IF_FALSE
            | op::SUPER_GLOBAL_IMM_LE_JUMP_IF_FALSE
            | op::SUPER_GLOBAL_IMM_GE_JUMP_IF_FALSE
            | op::SUPER_GLOBAL_IMM_LT_JUMP_IF_TRUE => {
                let insn = super_insn!();
                let s = &insn.steps;
                super_load_step(agent, chunk, env, global_cells, regs, &s[0], strict)?;
                load_imm_reg(regs, s[1].a as usize, s[1].imm);
                let operator = match opcode {
                    op::SUPER_GLOBAL_IMM_LT_JUMP_IF_FALSE
                    | op::SUPER_GLOBAL_IMM_LT_JUMP_IF_TRUE => BinaryOp::LessThan,
                    op::SUPER_GLOBAL_IMM_GT_JUMP_IF_FALSE => BinaryOp::GreaterThan,
                    op::SUPER_GLOBAL_IMM_LE_JUMP_IF_FALSE => BinaryOp::LessEqual,
                    _ => BinaryOp::GreaterEqual,
                };
                fast_binary_reg(
                    agent,
                    regs,
                    s[2].a as usize,
                    s[2].b as usize,
                    s[2].c as usize,
                    operator,
                )?;
                let take = if opcode == op::SUPER_GLOBAL_IMM_LT_JUMP_IF_TRUE {
                    jump_if_true(regs, s[3].a as usize)
                } else {
                    jump_if_false(regs, s[3].a as usize)
                };
                if take {
                    let target = s[3].imm as usize;
                    backward_safe_point(agent, target, ip, &mut backward_ticks)?;
                    ip = target;
                }
            }
            op::SUPER_GLOBAL_GLOBAL_ADD_STORE => {
                let insn = super_insn!();
                let s = &insn.steps;
                super_load_step(agent, chunk, env, global_cells, regs, &s[0], strict)?;
                super_load_step(agent, chunk, env, global_cells, regs, &s[1], strict)?;
                fast_binary_reg(
                    agent,
                    regs,
                    s[2].a as usize,
                    s[2].b as usize,
                    s[2].c as usize,
                    BinaryOp::Add,
                )?;
                super_store_step(agent, chunk, env, global_cells, regs, &s[3], strict)?;
            }
            op::SUPER_INT_GET_PROP_ADD => {
                let insn = super_insn!();
                let s = &insn.steps;
                let value = try_read_object_property(
                    agent,
                    chunk,
                    regs[s[0].b as usize],
                    s[0].c as usize,
                    s[0].imm,
                )
                .and_then(|value| value.as_number());
                let Some(fetched) = value else {
                    int_valid = false;
                    ip = int_exit;
                    continue;
                };
                ints[s[0].a as usize] = fetched;
                let left = ints[s[1].b as usize];
                let right = ints[s[1].c as usize];
                ints[s[1].a as usize] = left + right;
            }
            op::SUPER_INT_GET_INDEX_ADD => {
                let insn = super_insn!();
                let s = &insn.steps;
                let Some(fetched) = dense_int_load(regs, ints, s[0].b as usize, s[0].c as usize)?
                else {
                    int_valid = false;
                    ip = int_exit;
                    continue;
                };
                let Some(fetch_dest) = ints.get_mut(s[0].a as usize) else {
                    return Err(malformed("int register index out of range").into());
                };
                *fetch_dest = fetched;
                let Some(&left) = ints.get(s[1].b as usize) else {
                    return Err(malformed("int register index out of range").into());
                };
                let Some(&right) = ints.get(s[1].c as usize) else {
                    return Err(malformed("int register index out of range").into());
                };
                let Some(dest) = ints.get_mut(s[1].a as usize) else {
                    return Err(malformed("int register index out of range").into());
                };
                *dest = left + right;
            }
            op::SUPER_MEMBER_ADD_IMM_SET_PROP => {
                let insn = super_insn!();
                let s = &insn.steps;
                super_load_step(agent, chunk, env, global_cells, regs, &s[0], strict)?;
                get_named_property_reg(
                    agent,
                    chunk,
                    regs,
                    s[1].a as usize,
                    s[1].b as usize,
                    s[1].c as usize,
                    s[1].imm,
                )?;
                load_imm_reg(regs, s[2].a as usize, s[2].imm);
                fast_binary_reg(
                    agent,
                    regs,
                    s[3].a as usize,
                    s[3].b as usize,
                    s[3].c as usize,
                    BinaryOp::Add,
                )?;
                set_named_property_reg(
                    agent,
                    chunk,
                    regs,
                    s[4].a as usize,
                    s[4].b as usize,
                    s[4].c as usize,
                    s[4].imm,
                    strict,
                )?;
            }
            op::SUPER_MEMBER_ADD_REG_SET_PROP => {
                let insn = super_insn!();
                let s = &insn.steps;
                super_load_step(agent, chunk, env, global_cells, regs, &s[0], strict)?;
                get_named_property_reg(
                    agent,
                    chunk,
                    regs,
                    s[1].a as usize,
                    s[1].b as usize,
                    s[1].c as usize,
                    s[1].imm,
                )?;
                super_load_step(agent, chunk, env, global_cells, regs, &s[2], strict)?;
                fast_binary_reg(
                    agent,
                    regs,
                    s[3].a as usize,
                    s[3].b as usize,
                    s[3].c as usize,
                    BinaryOp::Add,
                )?;
                set_named_property_reg(
                    agent,
                    chunk,
                    regs,
                    s[4].a as usize,
                    s[4].b as usize,
                    s[4].c as usize,
                    s[4].imm,
                    strict,
                )?;
            }
            op::SUPER_LOCAL_INC_STORE_JUMP => {
                let insn = super_insn!();
                let s = &insn.steps;
                super_load_step(agent, chunk, env, global_cells, regs, &s[0], strict)?;
                let dest = s[1].a as usize;
                regs[dest] = update_value(agent, regs[dest], true)?;
                super_store_step(agent, chunk, env, global_cells, regs, &s[2], strict)?;
                let target = s[3].imm as usize;
                backward_safe_point(agent, target, ip, &mut backward_ticks)?;
                ip = target;
            }
            op::SUPER_GLOBAL_GLOBAL_GET_PROP_ADD_STORE => {
                let insn = super_insn!();
                let s = &insn.steps;
                super_load_step(agent, chunk, env, global_cells, regs, &s[0], strict)?;
                super_load_step(agent, chunk, env, global_cells, regs, &s[1], strict)?;
                get_named_property_reg(
                    agent,
                    chunk,
                    regs,
                    s[2].a as usize,
                    s[2].b as usize,
                    s[2].c as usize,
                    s[2].imm,
                )?;
                fast_binary_reg(
                    agent,
                    regs,
                    s[3].a as usize,
                    s[3].b as usize,
                    s[3].c as usize,
                    BinaryOp::Add,
                )?;
                super_store_step(agent, chunk, env, global_cells, regs, &s[4], strict)?;
            }
            op::SUPER_ADD_MASKED_INDEX_PROP_STORE => {
                let insn = super_insn!();
                let s = &insn.steps;
                super_load_step(agent, chunk, env, global_cells, regs, &s[0], strict)?;
                super_load_step(agent, chunk, env, global_cells, regs, &s[1], strict)?;
                super_load_step(agent, chunk, env, global_cells, regs, &s[2], strict)?;
                load_imm_reg(regs, s[3].a as usize, s[3].imm);
                fast_binary_reg(
                    agent,
                    regs,
                    s[4].a as usize,
                    s[4].b as usize,
                    s[4].c as usize,
                    BinaryOp::BitAnd,
                )?;
                get_indexed_property_reg(
                    agent,
                    regs,
                    s[5].a as usize,
                    s[5].b as usize,
                    s[5].c as usize,
                )?;
                get_named_property_reg(
                    agent,
                    chunk,
                    regs,
                    s[6].a as usize,
                    s[6].b as usize,
                    s[6].c as usize,
                    s[6].imm,
                )?;
                fast_binary_reg(
                    agent,
                    regs,
                    s[7].a as usize,
                    s[7].b as usize,
                    s[7].c as usize,
                    BinaryOp::Add,
                )?;
                super_store_step(agent, chunk, env, global_cells, regs, &s[8], strict)?;
            }
            op::SUPER_SWITCH_COMPARE_JUMP => {
                let insn = super_insn!();
                let s = &insn.steps;
                load_imm_reg(regs, s[0].a as usize, s[0].imm);
                let equal = strict_equal_fast(regs[s[1].b as usize], regs[s[1].c as usize]);
                regs[s[1].a as usize] = Value::Boolean(equal);
                if equal {
                    let target = s[2].imm as usize;
                    backward_safe_point(agent, target, ip, &mut backward_ticks)?;
                    ip = target;
                }
            }
            op::SUPER_LOAD_GET_PROP_STORE => {
                let insn = super_insn!();
                let s = &insn.steps;
                super_load_step(agent, chunk, env, global_cells, regs, &s[0], strict)?;
                get_named_property_reg(
                    agent,
                    chunk,
                    regs,
                    s[1].a as usize,
                    s[1].b as usize,
                    s[1].c as usize,
                    s[1].imm,
                )?;
                super_store_step(agent, chunk, env, global_cells, regs, &s[2], strict)?;
            }
            op::SUPER_ADD_SUM_STORE => {
                let insn = super_insn!();
                let s = &insn.steps;
                super_load_step(agent, chunk, env, global_cells, regs, &s[0], strict)?;
                super_load_step(agent, chunk, env, global_cells, regs, &s[1], strict)?;
                super_load_step(agent, chunk, env, global_cells, regs, &s[2], strict)?;
                fast_binary_reg(
                    agent,
                    regs,
                    s[3].a as usize,
                    s[3].b as usize,
                    s[3].c as usize,
                    BinaryOp::Add,
                )?;
                super_load_step(agent, chunk, env, global_cells, regs, &s[4], strict)?;
                fast_binary_reg(
                    agent,
                    regs,
                    s[5].a as usize,
                    s[5].b as usize,
                    s[5].c as usize,
                    BinaryOp::Add,
                )?;
                fast_binary_reg(
                    agent,
                    regs,
                    s[6].a as usize,
                    s[6].b as usize,
                    s[6].c as usize,
                    BinaryOp::Add,
                )?;
                super_store_step(agent, chunk, env, global_cells, regs, &s[7], strict)?;
            }
            op::SUPER_ADD_COMPUTED_STORE => {
                let insn = super_insn!();
                let s = &insn.steps;
                super_load_step(agent, chunk, env, global_cells, regs, &s[0], strict)?;
                super_load_step(agent, chunk, env, global_cells, regs, &s[1], strict)?;
                super_load_step(agent, chunk, env, global_cells, regs, &s[2], strict)?;
                get_indexed_property_reg(
                    agent,
                    regs,
                    s[3].a as usize,
                    s[3].b as usize,
                    s[3].c as usize,
                )?;
                fast_binary_reg(
                    agent,
                    regs,
                    s[4].a as usize,
                    s[4].b as usize,
                    s[4].c as usize,
                    BinaryOp::Add,
                )?;
                super_store_step(agent, chunk, env, global_cells, regs, &s[5], strict)?;
            }
            op::SUPER_LOAD_LOAD_AND_STORE => {
                let insn = super_insn!();
                let s = &insn.steps;
                super_load_step(agent, chunk, env, global_cells, regs, &s[0], strict)?;
                super_load_step(agent, chunk, env, global_cells, regs, &s[1], strict)?;
                fast_binary_reg(
                    agent,
                    regs,
                    s[2].a as usize,
                    s[2].b as usize,
                    s[2].c as usize,
                    BinaryOp::BitAnd,
                )?;
                super_store_step(agent, chunk, env, global_cells, regs, &s[3], strict)?;
            }
            op::SUPER_ADD_NESTED_MASKED_INDEX => {
                let insn = super_insn!();
                super_add_nested_masked_index(agent, chunk, env, global_cells, regs, insn, strict)?;
            }
            op::SUPER_LOAD_LOAD_SET_PROP => {
                let insn = super_insn!();
                let s = &insn.steps;
                super_load_step(agent, chunk, env, global_cells, regs, &s[0], strict)?;
                super_load_step(agent, chunk, env, global_cells, regs, &s[1], strict)?;
                set_named_property_reg(
                    agent,
                    chunk,
                    regs,
                    s[2].a as usize,
                    s[2].b as usize,
                    s[2].c as usize,
                    s[2].imm,
                    strict,
                )?;
            }
            op::SUPER_GLOBAL_GLOBAL_GET_PROP => {
                let insn = super_insn!();
                let s = &insn.steps;
                super_load_step(agent, chunk, env, global_cells, regs, &s[0], strict)?;
                super_load_step(agent, chunk, env, global_cells, regs, &s[1], strict)?;
                get_named_property_reg(
                    agent,
                    chunk,
                    regs,
                    s[2].a as usize,
                    s[2].b as usize,
                    s[2].c as usize,
                    s[2].imm,
                )?;
            }
            op::SUPER_GLOBAL_GET_PROP_ADD => {
                let insn = super_insn!();
                let s = &insn.steps;
                super_load_step(agent, chunk, env, global_cells, regs, &s[0], strict)?;
                get_named_property_reg(
                    agent,
                    chunk,
                    regs,
                    s[1].a as usize,
                    s[1].b as usize,
                    s[1].c as usize,
                    s[1].imm,
                )?;
                fast_binary_reg(
                    agent,
                    regs,
                    s[2].a as usize,
                    s[2].b as usize,
                    s[2].c as usize,
                    BinaryOp::Add,
                )?;
            }
            op::SUPER_GLOBAL_GET_PROP => {
                let insn = super_insn!();
                let s = &insn.steps;
                super_load_step(agent, chunk, env, global_cells, regs, &s[0], strict)?;
                get_named_property_reg(
                    agent,
                    chunk,
                    regs,
                    s[1].a as usize,
                    s[1].b as usize,
                    s[1].c as usize,
                    s[1].imm,
                )?;
            }
            op::SUPER_IMM_ADD_STORE_LOCAL => {
                let insn = super_insn!();
                let s = &insn.steps;
                load_imm_reg(regs, s[0].a as usize, s[0].imm);
                fast_binary_reg(
                    agent,
                    regs,
                    s[1].a as usize,
                    s[1].b as usize,
                    s[1].c as usize,
                    BinaryOp::Add,
                )?;
                move_reg(regs, s[2].a as usize, s[2].b as usize);
            }
            op::SUPER_LOAD_LOCAL_ADD_STORE_LOCAL => {
                let insn = super_insn!();
                let s = &insn.steps;
                move_reg(regs, s[0].a as usize, s[0].b as usize);
                fast_binary_reg(
                    agent,
                    regs,
                    s[1].a as usize,
                    s[1].b as usize,
                    s[1].c as usize,
                    BinaryOp::Add,
                )?;
                move_reg(regs, s[2].a as usize, s[2].b as usize);
            }
            op::SUPER_IMM_OR_STORE_LOCAL => {
                let insn = super_insn!();
                let s = &insn.steps;
                load_imm_reg(regs, s[0].a as usize, s[0].imm);
                fast_binary_reg(
                    agent,
                    regs,
                    s[1].a as usize,
                    s[1].b as usize,
                    s[1].c as usize,
                    BinaryOp::BitOr,
                )?;
                move_reg(regs, s[2].a as usize, s[2].b as usize);
            }
            op::SUPER_LT_JUMP_IF_FALSE
            | op::SUPER_GT_JUMP_IF_FALSE
            | op::SUPER_LE_JUMP_IF_FALSE
            | op::SUPER_GE_JUMP_IF_FALSE
            | op::SUPER_LT_JUMP_IF_TRUE => {
                let insn = super_insn!();
                let s = &insn.steps;
                let operator = match opcode {
                    op::SUPER_LT_JUMP_IF_FALSE | op::SUPER_LT_JUMP_IF_TRUE => BinaryOp::LessThan,
                    op::SUPER_GT_JUMP_IF_FALSE => BinaryOp::GreaterThan,
                    op::SUPER_LE_JUMP_IF_FALSE => BinaryOp::LessEqual,
                    _ => BinaryOp::GreaterEqual,
                };
                fast_binary_reg(
                    agent,
                    regs,
                    s[0].a as usize,
                    s[0].b as usize,
                    s[0].c as usize,
                    operator,
                )?;
                let take = if opcode == op::SUPER_LT_JUMP_IF_TRUE {
                    jump_if_true(regs, s[1].a as usize)
                } else {
                    jump_if_false(regs, s[1].a as usize)
                };
                if take {
                    let target = s[1].imm as usize;
                    backward_safe_point(agent, target, ip, &mut backward_ticks)?;
                    ip = target;
                }
            }
            _ => return Err(malformed("unknown opcode").into()),
        }
    }
}

#[inline(always)]
fn backward_safe_point(
    agent: &mut crate::agent::Agent,
    target: usize,
    current: usize,
    ticks: &mut u32,
) -> Result<(), JsError> {
    if target < current {
        backward_termination_point(agent, target, current, ticks)?;
        if crux::heap::allocation_budget_exceeded() {
            agent.maybe_collect();
        }
    }
    Ok(())
}

#[inline]
fn backward_termination_point(
    agent: &mut crate::agent::Agent,
    target: usize,
    current: usize,
    ticks: &mut u32,
) -> Result<(), JsError> {
    if target < current {
        *ticks = ticks.wrapping_add(1);
        if *ticks & 7 == 0 && agent.is_terminating() {
            return Err(crate::agent::termination_error());
        }
    }
    Ok(())
}

#[cold]
#[inline(never)]
fn script_flush_at(
    agent: &mut crate::agent::Agent,
    chunk: &Chunk,
    env: EnvRef,
    global_cells: GlobalCells,
    registers: &mut [Value],
    index: usize,
    strict: bool,
) -> Result<(), JsError> {
    let Some(pairs) = chunk.script_flushes.get(index) else {
        return Err(malformed("script flush table index out of range"));
    };
    script_flush_pairs(agent, chunk, env, global_cells, registers, pairs, strict)
}

#[cold]
#[inline(never)]
fn resolve_global_assign(
    chunk: &Chunk,
    env: EnvRef,
    index: u32,
    strict: bool,
) -> Result<bool, JsError> {
    let name = global_name_from_chunk(chunk, index)?;
    let reference = resolve_binding_from(env, &name, strict)?;
    Ok(matches!(reference.base, ReferenceBase::Unresolvable))
}

#[cold]
#[inline(never)]
#[allow(clippy::too_many_arguments)]
fn store_global_checked(
    agent: &mut crate::agent::Agent,
    chunk: &Chunk,
    env: EnvRef,
    global_cells: GlobalCells,
    registers: &mut [Value],
    source: usize,
    status: usize,
    index: u32,
    strict: bool,
) -> Result<(), JsError> {
    let value = registers[source];
    if matches!(registers[status].kind(), ValueKind::Boolean(true)) {
        let name = global_name_from_chunk(chunk, index)?;
        let reference = Reference {
            base: ReferenceBase::Unresolvable,
            name: PropertyKey::from_js_string(&name),
            strict,
            this_value: None,
            private_name: None,
        };
        let mut roots = crux::heap::RootScope::new();
        roots.root_value(value);
        put_value(agent, &reference, value)?;
    } else {
        store_global_reg(
            agent,
            chunk,
            env,
            global_cells,
            registers,
            source,
            index,
            strict,
        )?;
    }
    Ok(())
}

#[cold]
#[inline(never)]
fn set_function_name_op(
    chunk: &Chunk,
    registers: &[Value],
    value_slot: usize,
    index: u32,
) -> Result<(), JsError> {
    let name = name_of(chunk, index)?;
    let value = registers[value_slot];
    crate::function::set_function_name(&value, &name, None)
}

#[cold]
#[inline(never)]
fn typeof_name(
    agent: &mut crate::agent::Agent,
    chunk: &Chunk,
    env: EnvRef,
    index: u32,
    strict: bool,
) -> Result<Value, JsError> {
    let name = name_of(chunk, index)?;
    let reference = resolve_binding_from(env, &name, strict)?;
    let value = if matches!(reference.base, ReferenceBase::Unresolvable) {
        Value::Undefined
    } else {
        get_value(agent, &reference)?
    };
    Ok(type_name_value(value))
}

#[cold]
#[inline(never)]
#[allow(clippy::too_many_arguments)]
fn object_define(
    agent: &mut crate::agent::Agent,
    chunk: &Chunk,
    env: EnvRef,
    registers: &[Value],
    object_slot: usize,
    key_slot: usize,
    value_slot: usize,
    site_index: usize,
) -> Result<(), JsError> {
    let Some(site) = chunk.object_sites.get(site_index).copied() else {
        return Err(malformed("object site index out of range"));
    };
    let object = registers[object_slot];
    let key = match site.key {
        ObjectSiteKey::Atom(atom) => PropertyKey::String(atom),
        ObjectSiteKey::Computed => {
            let key_value = registers[key_slot];
            crate::context::to_property_key(agent, &key_value)?
        }
    };
    let value = registers[value_slot];
    define_object_site(agent, chunk, env, object, key, value, site)
}

#[cold]
#[inline(never)]
fn object_spread(
    agent: &mut crate::agent::Agent,
    registers: &[Value],
    object_slot: usize,
    from_slot: usize,
) -> Result<(), JsError> {
    let object = registers[object_slot];
    let from = registers[from_slot];
    let ValueKind::Object(obj) = object.kind() else {
        return Err(JsError::new(ErrorKind::TypeError, "not an object".into()));
    };
    let mut roots = crux::heap::RootScope::new();
    roots.root_value(object);
    roots.root_value(from);
    crate::expr::copy_data_properties(agent, &obj, &from)
}

#[cold]
#[inline(never)]
fn new_regexp(
    agent: &mut crate::agent::Agent,
    registers: &[Value],
    pattern_slot: usize,
    flags_slot: usize,
) -> Result<Value, JsError> {
    let pattern = match registers[pattern_slot].kind() {
        ValueKind::String(string) => string,
        _ => return Err(malformed("regexp pattern is not a string")),
    };
    let flags = match registers[flags_slot].kind() {
        ValueKind::String(string) => string,
        _ => return Err(malformed("regexp flags are not a string")),
    };
    crate::expr::eval_regexp_literal(agent, &pattern, &flags)
}

#[cold]
#[inline(never)]
fn template_sub(
    agent: &mut crate::agent::Agent,
    registers: &[Value],
    input_slot: usize,
) -> Result<Value, JsError> {
    let input = registers[input_slot];
    crate::ir::template_sub(agent, &input)
}

#[cold]
#[inline(never)]
fn template_join(
    agent: &mut crate::agent::Agent,
    chunk: &Chunk,
    registers: &[Value],
    first_slot: usize,
    site: usize,
) -> Result<Value, JsError> {
    let Some(quasis) = chunk.templates.get(site) else {
        return Err(malformed("template site out of range"));
    };
    let count = quasis.len().saturating_sub(1);
    let Some(values) = registers.get(first_slot..first_slot + count) else {
        return Err(malformed("template substitution range out of bounds"));
    };
    crate::ir::template_join(agent, quasis, values)
}

#[cold]
#[inline(never)]
fn template_object(
    agent: &mut crate::agent::Agent,
    chunk: &Chunk,
    site: usize,
) -> Result<Value, JsError> {
    let Some(template) = chunk.template_objects.get(site) else {
        return Err(malformed("tagged template site out of range"));
    };
    crate::expr::get_template_object(agent, template)
}

#[cold]
#[inline(never)]
fn new_array(
    agent: &mut crate::agent::Agent,
    registers: &[Value],
    first_slot: usize,
    count: usize,
) -> Result<Value, JsError> {
    let Some(values) = registers.get(first_slot..first_slot + count) else {
        return Err(malformed("array element range out of bounds"));
    };
    crate::builtins::array::array_from_values(agent, values)
}

#[cold]
#[inline(never)]
fn load_lexical(
    chunk: &Chunk,
    registers: &mut [Value],
    dest: usize,
    source: usize,
    index: u32,
) -> Result<(), JsError> {
    let name = name_of(chunk, index)?;
    let value = registers[source];
    if value.is_uninitialized() {
        return Err(tdz_error(&name));
    }
    registers[dest] = value;
    Ok(())
}

#[cold]
#[inline(never)]
fn store_lexical(
    chunk: &Chunk,
    registers: &mut [Value],
    source: usize,
    slot: usize,
    mutable: usize,
    index: u32,
) -> Result<(), JsError> {
    let name = name_of(chunk, index)?;
    let value = registers[source];
    if registers[slot].is_uninitialized() {
        return Err(tdz_error(&name));
    }
    if mutable == 0 {
        return Err(const_error(&name));
    }
    registers[slot] = value;
    Ok(())
}

#[cold]
#[inline(never)]
fn init_binding(
    chunk: &Chunk,
    env: EnvRef,
    registers: &[Value],
    source: usize,
    index: u32,
    strict: bool,
) -> Result<(), JsError> {
    let name = name_of(chunk, index)?;
    let value = registers[source];
    let reference = resolve_binding_from(env, &name, strict)?;
    initialize_referenced_binding(&reference, value)
}

/// Annex B.3.3.3: copy `source` into the binding `name` of the variable
/// environment `hops` outer links above the current one. A global environment
/// that still has a lexical declaration of the name skipped the hoist (the
/// enclosing declaration instantiation did not create a var binding), so the
/// copy is empty.
#[cold]
#[inline(never)]
fn annex_b_copy(
    chunk: &Chunk,
    env: EnvRef,
    registers: &[Value],
    source: usize,
    hops: usize,
    index: u32,
) -> Result<(), JsError> {
    let name = name_of(chunk, index)?;
    let value = registers[source];
    let mut target = env;
    for _ in 0..hops {
        let Some(outer) = target.outer() else {
            return Err(malformed("Annex B target environment out of range"));
        };
        target = outer;
    }
    if matches!(&*target, EnvRecord::Global(_)) && target.has_lexical_declaration(&name) {
        return Ok(());
    }
    target.set_mutable_binding(&name, value, false)
}

#[cold]
#[inline(never)]
fn enter_scope(
    agent: &mut crate::agent::Agent,
    chunk: &Chunk,
    env_stack: &mut Vec<EnvRef>,
    old_env: EnvRef,
    index: usize,
) -> Result<EnvRef, JsError> {
    let (defs, catch_param) = match chunk.scopes.get(index) {
        Some(def) => (def.bindings.clone(), def.catch_param),
        None => return Err(malformed("scope index out of range")),
    };
    let new_env = new_declarative_environment(Some(old_env));
    let mut roots = crux::heap::RootScope::new();
    roots.root_box(new_env);
    if catch_param {
        new_env.mark_catch_param_env();
    }
    for binding in &defs {
        let name = crux::lookup(binding.name);
        if binding.mutable {
            new_env.create_mutable_binding(&name, false)?;
        } else {
            new_env.create_immutable_binding(&name, binding.strict)?;
        }
    }
    env_stack.push(old_env);
    agent.running_context_mut()?.lexical_environment = new_env;
    drop(roots);
    Ok(new_env)
}

#[inline(never)]
fn for_in_begin(
    agent: &mut crate::agent::Agent,
    registers: &mut [Value],
    cursors: &mut Vec<ForInCursor>,
    roots: &ForInRoots,
    base_reg: usize,
    slot: usize,
) -> Result<(), JsError> {
    let Some(rhs) = registers.get(base_reg).copied() else {
        return Err(malformed("for-in base register out of range"));
    };
    let (keys, generation, fast) = if matches!(rhs.kind(), ValueKind::Undefined | ValueKind::Null) {
        let Some(base_slot) = registers.get_mut(base_reg) else {
            return Err(malformed("for-in base register out of range"));
        };
        *base_slot = Value::Undefined;
        (Rc::new(Vec::new()), 0, false)
    } else {
        let obj_value = crate::context::to_object(agent, &rhs)?;
        let Some(base_slot) = registers.get_mut(base_reg) else {
            return Err(malformed("for-in base register out of range"));
        };
        *base_slot = obj_value;
        let Some(obj) = crate::context::as_object(&obj_value) else {
            return Err(malformed("for-in base is not an object"));
        };
        let mut roots = if rhs.as_object().is_none() {
            let mut roots = crux::heap::RootScope::new();
            roots.root_value(rhs);
            Some(roots)
        } else {
            None
        };
        let keys = crate::ir::for_in_keys(agent, &obj, &rhs)?;
        drop(roots.take());
        let all_own = keys.iter().all(|(level, _)| *level == 0);
        let fast = all_own && crate::ir::for_in_generation_tracked(&obj);
        let generation = obj.generation();
        (keys, generation, fast)
    };
    if cursors.len() <= slot {
        cursors.resize_with(slot + 1, ForInCursor::default);
    }
    if let Some(cursor) = cursors.get_mut(slot) {
        cursor.keys = Some(Rc::clone(&keys));
        cursor.index = 0;
        cursor.base_generation = generation;
        cursor.fast = fast;
        cursor.active = true;
    }
    roots.lists.borrow_mut().push(keys);
    Ok(())
}

#[inline(never)]
fn for_in_next(
    registers: &mut [Value],
    cursors: &mut [ForInCursor],
    roots: &ForInRoots,
    dest: usize,
    base_reg: usize,
    slot: usize,
) -> Result<bool, JsError> {
    let Some(cursor) = cursors.get_mut(slot) else {
        return Err(malformed("for-in cursor out of range"));
    };
    let Some(base_value) = registers.get(base_reg).copied() else {
        return Err(malformed("for-in base register out of range"));
    };
    let key_count = cursor.keys.as_ref().map_or(0, |keys| keys.len());
    while cursor.index < key_count {
        let Some(entry) = cursor
            .keys
            .as_ref()
            .and_then(|keys| keys.get(cursor.index))
            .copied()
        else {
            break;
        };
        let key_value = entry.1;
        cursor.index += 1;
        let Some(slot_value) = registers.get_mut(dest) else {
            return Err(malformed("for-in destination register out of range"));
        };
        *slot_value = key_value;
        let Some(obj) = crate::context::as_object(&base_value) else {
            return Err(malformed("for-in base is not an object"));
        };
        let keep = if cursor.fast && obj.generation() == cursor.base_generation {
            true
        } else {
            cursor.fast = false;
            crate::eval::for_in_key_still_visited(&obj, &key_value)?
        };
        if keep {
            return Ok(true);
        }
    }
    if cursor.active {
        cursor.active = false;
        cursor.keys = None;
        cursor.index = 0;
        cursor.fast = false;
        roots.lists.borrow_mut().pop();
    }
    Ok(false)
}

impl ForOfEntry {
    fn range(&self) -> (u32, u32) {
        match self {
            ForOfEntry::Fast { start, end, .. }
            | ForOfEntry::Generic { start, end, .. }
            | ForOfEntry::Destructure { start, end, .. } => (*start, *end),
        }
    }
}

fn for_of_begin(
    agent: &mut crate::agent::Agent,
    registers: &mut [Value],
    roots: &ForOfRoots,
    base_reg: usize,
    start: u32,
    end: u32,
) -> Result<(), JsError> {
    let Some(rhs) = registers.get(base_reg).copied() else {
        return Err(malformed("for-of base register out of range"));
    };
    let entry = match crate::expr::for_of_begin(agent, &rhs)? {
        crate::expr::ForOfState::Generic(record) => ForOfEntry::Generic { record, start, end },
        crate::expr::ForOfState::FastArray(array) => ForOfEntry::Fast {
            array,
            index: 0,
            start,
            end,
        },
    };
    roots.entries.borrow_mut().push(entry);
    Ok(())
}

fn for_of_next(
    agent: &mut crate::agent::Agent,
    registers: &mut [Value],
    roots: &ForOfRoots,
    dest: usize,
) -> Result<bool, JsError> {
    enum Next {
        Fast(Value, usize),
        Generic(crate::expr::IteratorRecord),
        Empty,
    }
    let next = match roots.entries.borrow().last() {
        Some(ForOfEntry::Fast { array, index, .. }) => Next::Fast(*array, *index),
        Some(ForOfEntry::Generic { record, .. }) => Next::Generic(record.clone()),
        Some(ForOfEntry::Destructure { .. }) => Next::Empty,
        None => Next::Empty,
    };
    match next {
        Next::Empty => Err(malformed("for-of without an active iterator")),
        Next::Fast(array, index) => {
            let length = crate::ir::Vm::array_length(agent, &array)?;
            if index as u64 >= length {
                roots.entries.borrow_mut().pop();
                return Ok(false);
            }
            let value = match crate::ir::Vm::array_element_get(agent, &array, index as u64) {
                Some(value) => value,
                None => {
                    let key = PropertyKey::from_utf8(&index.to_string());
                    crate::context::get_property_key(agent, &array, &key, array)?
                }
            };
            if let Some(ForOfEntry::Fast { index: slot, .. }) =
                roots.entries.borrow_mut().last_mut()
            {
                *slot = index + 1;
            }
            let Some(slot) = registers.get_mut(dest) else {
                return Err(malformed("for-of destination register out of range"));
            };
            *slot = value;
            Ok(true)
        }
        Next::Generic(record) => match crate::expr::iterator_step(agent, &record) {
            Ok(Some(value)) => {
                let Some(slot) = registers.get_mut(dest) else {
                    return Err(malformed("for-of destination register out of range"));
                };
                *slot = value;
                Ok(true)
            }
            Ok(None) => {
                roots.entries.borrow_mut().pop();
                Ok(false)
            }
            Err(error) => {
                roots.entries.borrow_mut().pop();
                Err(error)
            }
        },
    }
}

fn for_of_close(agent: &mut crate::agent::Agent, roots: &ForOfRoots) -> Result<(), JsError> {
    let Some(entry) = roots.entries.borrow_mut().pop() else {
        return Err(malformed("for-of close without an active iterator"));
    };
    if let ForOfEntry::Generic { record, .. } = entry {
        let mut root = crux::heap::RootScope::new();
        root.root_value(record.iterator);
        root.root_value(record.next);
        crate::expr::iterator_close(agent, &record)?;
    }
    Ok(())
}

fn destructure_entry(roots: &ForOfRoots) -> Result<(crate::expr::IteratorRecord, bool), JsError> {
    match roots.entries.borrow().last() {
        Some(ForOfEntry::Destructure { record, done, .. }) => Ok((record.clone(), *done)),
        _ => Err(malformed("destructuring iterator is not active")),
    }
}

fn mark_destructure_done(roots: &ForOfRoots, done: bool) {
    if let Some(ForOfEntry::Destructure { done: slot, .. }) = roots.entries.borrow_mut().last_mut()
    {
        *slot = done;
    }
}

fn iter_begin(
    agent: &mut crate::agent::Agent,
    registers: &mut [Value],
    roots: &ForOfRoots,
    source_reg: usize,
    start: u32,
    end: u32,
) -> Result<(), JsError> {
    let Some(source) = registers.get(source_reg).copied() else {
        return Err(malformed("destructuring source register out of range"));
    };
    let record = crate::expr::get_iterator(agent, &source)?;
    roots.entries.borrow_mut().push(ForOfEntry::Destructure {
        record,
        done: false,
        start,
        end,
    });
    Ok(())
}

fn iter_next(
    agent: &mut crate::agent::Agent,
    registers: &mut [Value],
    roots: &ForOfRoots,
    dest: usize,
) -> Result<(), JsError> {
    let (record, mut done) = destructure_entry(roots)?;
    let value = if done {
        Value::Undefined
    } else {
        match crate::expr::iterator_step(agent, &record) {
            Ok(Some(value)) => value,
            Ok(None) => {
                done = true;
                Value::Undefined
            }
            Err(error) => {
                mark_destructure_done(roots, true);
                return Err(error);
            }
        }
    };
    if done {
        mark_destructure_done(roots, true);
    }
    let Some(slot) = registers.get_mut(dest) else {
        return Err(malformed("destructuring destination register out of range"));
    };
    *slot = value;
    Ok(())
}

fn iter_rest(
    agent: &mut crate::agent::Agent,
    registers: &mut [Value],
    roots: &ForOfRoots,
    dest: usize,
) -> Result<(), JsError> {
    let (record, done) = destructure_entry(roots)?;
    let mut collected = Vec::new();
    let mut scope = crux::heap::RootScope::new();
    let mut finished = done;
    while !finished {
        match crate::expr::iterator_step(agent, &record) {
            Ok(Some(value)) => {
                scope.root_value(value);
                collected.push(value);
            }
            Ok(None) => {
                finished = true;
            }
            Err(error) => {
                mark_destructure_done(roots, true);
                return Err(error);
            }
        }
    }
    if finished != done {
        mark_destructure_done(roots, true);
    }
    let array = crate::builtins::array::array_from_values(agent, &collected)?;
    let Some(slot) = registers.get_mut(dest) else {
        return Err(malformed("destructuring rest register out of range"));
    };
    *slot = array;
    Ok(())
}

fn iter_end(agent: &mut crate::agent::Agent, roots: &ForOfRoots) -> Result<(), JsError> {
    let Some(entry) = roots.entries.borrow_mut().pop() else {
        return Err(malformed("destructuring end without an iterator"));
    };
    let ForOfEntry::Destructure { record, done, .. } = entry else {
        return Err(malformed(
            "destructuring end without a destructuring iterator",
        ));
    };
    if !done {
        let mut root = crux::heap::RootScope::new();
        root.root_value(record.iterator);
        root.root_value(record.next);
        crate::expr::iterator_close(agent, &record)?;
    }
    Ok(())
}

fn object_rest(
    agent: &mut crate::agent::Agent,
    registers: &mut [Value],
    dest: usize,
    source_reg: usize,
    excluded_reg: usize,
) -> Result<(), JsError> {
    let Some(source) = registers.get(source_reg).copied() else {
        return Err(malformed("object rest source register out of range"));
    };
    let Some(excluded_array) = registers.get(excluded_reg).copied() else {
        return Err(malformed("object rest key register out of range"));
    };
    let mut excluded = Vec::new();
    let length = crate::ir::Vm::array_length(agent, &excluded_array)?;
    for index in 0..length {
        let Some(value) = crate::ir::Vm::array_element_get(agent, &excluded_array, index) else {
            return Err(malformed("object rest keys are not a dense array"));
        };
        excluded.push(crate::context::to_property_key(agent, &value)?);
    }
    let rest = crate::binding::rest_object(agent)?;
    let mut roots = crux::heap::RootScope::new();
    roots.root_value(source);
    roots.root_box(rest);
    crate::binding::copy_data_properties_excluding(agent, &rest, &source, &excluded)?;
    let Some(slot) = registers.get_mut(dest) else {
        return Err(malformed("object rest destination register out of range"));
    };
    *slot = Value::Object(rest);
    Ok(())
}

fn require_object(registers: &[Value], reg: usize) -> Result<(), JsError> {
    let Some(value) = registers.get(reg) else {
        return Err(malformed("require-object register out of range"));
    };
    if matches!(value.kind(), ValueKind::Null | ValueKind::Undefined) {
        return Err(JsError::new(
            ErrorKind::TypeError,
            "Cannot destructure null or undefined".into(),
        ));
    }
    Ok(())
}

fn require_delete_base(value: Value) -> Result<Value, JsError> {
    if matches!(value.kind(), ValueKind::Null | ValueKind::Undefined) {
        return Err(JsError::new(
            ErrorKind::TypeError,
            "Cannot convert undefined or null to object".into(),
        ));
    }
    Ok(value)
}

fn delete_prop_name(
    agent: &mut crate::agent::Agent,
    registers: &mut [Value],
    dest: usize,
    object_reg: usize,
    atom: u32,
    strict: bool,
) -> Result<(), JsError> {
    let Some(object) = registers.get(object_reg).copied() else {
        return Err(malformed("delete object register out of range"));
    };
    let object = require_delete_base(object)?;
    let reference = Reference {
        base: ReferenceBase::Value(object),
        name: PropertyKey::String(atom),
        strict,
        this_value: None,
        private_name: None,
    };
    let deleted = crate::context::delete_property_or_throw(agent, &reference)?;
    let Some(slot) = registers.get_mut(dest) else {
        return Err(malformed("delete destination register out of range"));
    };
    *slot = Value::Boolean(deleted);
    Ok(())
}

fn delete_prop_computed(
    agent: &mut crate::agent::Agent,
    registers: &mut [Value],
    dest: usize,
    object_reg: usize,
    key_reg: usize,
    strict: bool,
) -> Result<(), JsError> {
    let Some(object) = registers.get(object_reg).copied() else {
        return Err(malformed("delete object register out of range"));
    };
    let Some(key_value) = registers.get(key_reg).copied() else {
        return Err(malformed("delete key register out of range"));
    };
    let object = require_delete_base(object)?;
    let key = crate::context::to_property_key(agent, &key_value)?;
    let reference = Reference {
        base: ReferenceBase::Value(object),
        name: key,
        strict,
        this_value: None,
        private_name: None,
    };
    let deleted = crate::context::delete_property_or_throw(agent, &reference)?;
    let Some(slot) = registers.get_mut(dest) else {
        return Err(malformed("delete destination register out of range"));
    };
    *slot = Value::Boolean(deleted);
    Ok(())
}

fn delete_ident(
    agent: &mut crate::agent::Agent,
    chunk: &Chunk,
    env: EnvRef,
    registers: &mut [Value],
    dest: usize,
    index: usize,
    strict: bool,
) -> Result<(), JsError> {
    let Some(entry) = chunk.global_names.get(index) else {
        return Err(malformed("delete name index out of range"));
    };
    let reference = resolve_binding_from(env, &entry.name, strict)?;
    let deleted = crate::context::delete_property_or_throw(agent, &reference)?;
    let Some(slot) = registers.get_mut(dest) else {
        return Err(malformed("delete destination register out of range"));
    };
    *slot = Value::Boolean(deleted);
    Ok(())
}

fn array_append_hole(agent: &mut crate::agent::Agent, array: &Value) -> Result<(), JsError> {
    let length = crate::ir::Vm::array_length(agent, array)?;
    let mut roots = crux::heap::RootScope::new();
    roots.root_value(*array);
    let ValueKind::Object(object) = array.kind() else {
        return Err(malformed("array hole on a non-object"));
    };
    object.set(
        &JsString::from_utf8("length"),
        Value::Number((length + 1) as f64),
        true,
    )?;
    Ok(())
}

fn array_append_value(
    agent: &mut crate::agent::Agent,
    array: &Value,
    value: Value,
) -> Result<(), JsError> {
    let index = crate::ir::Vm::array_length(agent, array)?;
    let mut roots = crux::heap::RootScope::new();
    roots.root_value(*array);
    roots.root_value(value);
    let ValueKind::Object(object) = array.kind() else {
        return Err(malformed("array append on a non-object"));
    };
    object.create_data_property_index(index, value)?;
    Ok(())
}

fn array_spread_values(
    agent: &mut crate::agent::Agent,
    array: &Value,
    iterable: Value,
) -> Result<(), JsError> {
    let mut roots = crux::heap::RootScope::new();
    roots.root_value(*array);
    roots.root_value(iterable);
    let iterator = crate::expr::get_iterator(agent, &iterable)?;
    roots.root(&iterator);
    while let Some(value) = crate::expr::iterator_step(agent, &iterator)? {
        roots.root_value(value);
        array_append_value(agent, array, value)?;
    }
    Ok(())
}

fn array_values(agent: &mut crate::agent::Agent, array: &Value) -> Result<Vec<Value>, JsError> {
    let mut roots = crux::heap::RootScope::new();
    roots.root_value(*array);
    let length = crate::ir::Vm::array_length(agent, array)?;
    let mut values = Vec::with_capacity(length as usize);
    for index in 0..length {
        let Some(value) = crate::ir::Vm::array_element_get(agent, array, index) else {
            return Err(malformed("argument array is not dense"));
        };
        values.push(value);
    }
    Ok(values)
}

fn close_for_of_throw_until(
    agent: &mut crate::agent::Agent,
    roots: &ForOfRoots,
    base: usize,
    target: usize,
) {
    loop {
        let exited = {
            let entries = roots.entries.borrow();
            entries.len() > base
                && entries.last().is_some_and(|entry| {
                    let (start, end) = entry.range();
                    target < start as usize || target >= end as usize
                })
        };
        if !exited {
            break;
        }
        let Some(entry) = roots.entries.borrow_mut().pop() else {
            break;
        };
        match entry {
            ForOfEntry::Generic { record, .. } => {
                let mut root = crux::heap::RootScope::new();
                root.root_value(record.iterator);
                root.root_value(record.next);
                let _ = crate::expr::iterator_close_throw(agent, &record);
            }
            ForOfEntry::Destructure {
                record,
                done: false,
                ..
            } => {
                let mut root = crux::heap::RootScope::new();
                root.root_value(record.iterator);
                root.root_value(record.next);
                let _ = crate::expr::iterator_close_throw(agent, &record);
            }
            ForOfEntry::Fast { .. }
            | ForOfEntry::Destructure {
                record: _,
                done: true,
                ..
            } => {}
        }
    }
}

fn close_for_of_frame_throw(agent: &mut crate::agent::Agent, roots: &ForOfRoots, base: usize) {
    loop {
        if roots.entries.borrow().len() <= base {
            break;
        }
        let Some(entry) = roots.entries.borrow_mut().pop() else {
            break;
        };
        match entry {
            ForOfEntry::Generic { record, .. } => {
                let mut root = crux::heap::RootScope::new();
                root.root_value(record.iterator);
                root.root_value(record.next);
                let _ = crate::expr::iterator_close_throw(agent, &record);
            }
            ForOfEntry::Destructure {
                record,
                done: false,
                ..
            } => {
                let mut root = crux::heap::RootScope::new();
                root.root_value(record.iterator);
                root.root_value(record.next);
                let _ = crate::expr::iterator_close_throw(agent, &record);
            }
            ForOfEntry::Fast { .. }
            | ForOfEntry::Destructure {
                record: _,
                done: true,
                ..
            } => {}
        }
    }
}

fn close_for_of_for_return(
    agent: &mut crate::agent::Agent,
    roots: &ForOfRoots,
    base: usize,
) -> Result<(), JsError> {
    let mut first_error: Option<JsError> = None;
    loop {
        if roots.entries.borrow().len() <= base {
            break;
        }
        let Some(entry) = roots.entries.borrow_mut().pop() else {
            break;
        };
        let record = match entry {
            ForOfEntry::Generic { record, .. } => Some(record),
            ForOfEntry::Destructure {
                record,
                done: false,
                ..
            } => Some(record),
            ForOfEntry::Fast { .. }
            | ForOfEntry::Destructure {
                record: _,
                done: true,
                ..
            } => None,
        };
        if let Some(record) = record {
            let mut root = crux::heap::RootScope::new();
            root.root_value(record.iterator);
            root.root_value(record.next);
            if first_error.is_none() {
                if let Err(error) = crate::expr::iterator_close(agent, &record) {
                    first_error = Some(error);
                }
            } else {
                let _ = crate::expr::iterator_close_throw(agent, &record);
            }
        }
    }
    match first_error {
        Some(error) => Err(error),
        None => Ok(()),
    }
}

#[cold]
#[inline(never)]
fn enter_per_iteration(
    agent: &mut crate::agent::Agent,
    chunk: &Chunk,
    env: EnvRef,
    index: usize,
) -> Result<EnvRef, JsError> {
    let defs = match chunk.scopes.get(index) {
        Some(def) => def.bindings.clone(),
        None => return Err(malformed("scope index out of range")),
    };
    let names: Vec<JsString> = defs
        .iter()
        .map(|binding| crux::lookup(binding.name))
        .collect();
    let outer = env
        .outer()
        .ok_or_else(|| malformed("per-iteration env without an outer"))?;
    let next = crate::env::new_per_iteration_environment(Some(outer), &env, &names)?;
    agent.running_context_mut()?.lexical_environment = next;
    Ok(next)
}

#[cold]
#[inline(never)]
fn make_function(
    agent: &mut crate::agent::Agent,
    chunk: &Chunk,
    env: EnvRef,
    index: usize,
) -> Result<Value, JsError> {
    let Some(template) = chunk.functions.get(index) else {
        return Err(malformed("function template index out of range"));
    };
    instantiate_vm2_function(agent, template, env)
}

#[cold]
#[inline(never)]
#[allow(clippy::too_many_arguments)]
fn call_intrinsic_slow(
    agent: &mut crate::agent::Agent,
    chunk: &Chunk,
    env: EnvRef,
    global_cells: GlobalCells,
    registers: &mut [Value],
    callee: Value,
    this: Value,
    args_start: usize,
    argc: usize,
    sync: usize,
    strict: bool,
) -> Result<Value, JsError> {
    if sync != 0 {
        let Some(pairs) = chunk.script_flushes.get(sync - 1) else {
            return Err(malformed("script sync table index out of range"));
        };
        script_flush_pairs(agent, chunk, env, global_cells, registers, pairs, strict)?;
    }
    let result = {
        let arguments = &registers[args_start..args_start + argc];
        call_function_or_builtin(agent, &callee, this, arguments)?
    };
    if sync != 0 {
        script_reload_slots(agent, chunk, env, global_cells, registers, strict)?;
    }
    Ok(result)
}

#[cold]
#[inline(never)]
fn call_generic(
    agent: &mut crate::agent::Agent,
    callee: Value,
    this: Value,
    registers: &[Value],
    args_start: usize,
    args_end: usize,
) -> Result<Value, JsError> {
    let arguments = &registers[args_start..args_end];
    call_function_or_builtin(agent, &callee, this, arguments)
}

/// Dispatch a syntactically direct `eval` call: when the resolved callee is
/// the current realm's `%eval%` intrinsic, run the direct-eval path (the
/// first argument evaluated as a Script in the running context, a non-string
/// returned unchanged); otherwise perform an ordinary call with the resolved
/// receiver (a shadowing `eval` binding, including a `with` object method).
fn eval_call_dispatch(
    agent: &mut crate::agent::Agent,
    callee: Value,
    this: Value,
    args: &[Value],
    strict: bool,
) -> Result<Value, JsError> {
    let intrinsic = {
        let realm = agent.current_realm()?;
        realm.intrinsics.get("%eval%").as_ref() == Some(&callee)
    };
    if !intrinsic {
        return call_function_or_builtin(agent, &callee, this, args);
    }
    let source = args.first().copied().unwrap_or(Value::Undefined);
    let mut roots = crux::heap::RootScope::new();
    roots.root_value(source);
    match source.kind() {
        ValueKind::String(source_string) => {
            crate::script::perform_eval(agent, source_string.as_ref(), strict, true)
        }
        _ => Ok(source),
    }
}

#[inline(never)]
fn call_function_or_builtin(
    agent: &mut crate::agent::Agent,
    callee: &Value,
    this: Value,
    args: &[Value],
) -> Result<Value, JsError> {
    if let ValueKind::Function(function) = callee.kind()
        && agent.realm_count.get() == 1
        && matches!(function.kind, crux::function::FunctionKind::Builtin { .. })
    {
        let is_native = matches!(
            &function.kind,
            crux::function::FunctionKind::Builtin { call: Some(_), .. }
        );
        match agent.builtin_call_lookup(function.id(), is_native, function.resolver().is_some()) {
            crate::function::BuiltinCall::Handler {
                handler,
                reentrant: false,
            } => {
                if agent.is_terminating() {
                    return Err(crate::agent::termination_error());
                }
                let agent_ptr = agent as *mut crate::agent::Agent as *mut ();
                return crux::function::with_agent(agent_ptr, || handler(agent, &this, args));
            }
            crate::function::BuiltinCall::Native { reentrant: false } => {
                if agent.is_terminating() {
                    return Err(crate::agent::termination_error());
                }
                if let crux::function::FunctionKind::Builtin {
                    call: Some(native), ..
                } = &function.kind
                {
                    let agent_ptr = agent as *mut crate::agent::Agent as *mut ();
                    return crux::function::with_agent(agent_ptr, || {
                        native(agent_ptr, &this, args)
                    });
                }
            }
            _ => {}
        }
    }
    crate::function::call(agent, callee, this, args)
}

enum ApplyOutcome {
    Done(Value),
    Frame {
        callee: Value,
        this: Value,
        pinned: PinnedChunk,
        args_start_rel: usize,
        argc: usize,
    },
}

#[inline(never)]
#[allow(clippy::too_many_arguments)]
fn call_apply_op(
    agent: &mut crate::agent::Agent,
    chunk: &Chunk,
    site: usize,
    kind: crate::ir::ApplyKind,
    registers: &[Value],
    resolved: Value,
    receiver: Value,
    args_start: usize,
    argc: usize,
    leaf_regs: &mut [Value],
) -> Result<ApplyOutcome, JsError> {
    use crate::ir::ApplyKind;
    let realm = agent.current_realm()?;
    let intrinsic = match kind {
        ApplyKind::Apply => realm.intrinsics.apply_builtin(),
        ApplyKind::Call => realm.intrinsics.call_builtin(),
    };
    if Some(resolved) != intrinsic {
        return dispatch_call(
            agent, chunk, site, resolved, receiver, registers, args_start, argc, leaf_regs,
        );
    }
    if !crux::value::is_callable(&receiver) {
        let what = match kind {
            ApplyKind::Apply => "Apply",
            ApplyKind::Call => "Call",
        };
        return Err(JsError::new(
            ErrorKind::TypeError,
            format!("{what} must be called on a function"),
        ));
    }
    if kind == ApplyKind::Apply {
        reject_class_constructor_call(agent, &receiver)?;
    }
    let this_arg = if argc > 0 {
        registers
            .get(args_start)
            .copied()
            .unwrap_or(Value::Undefined)
    } else {
        Value::Undefined
    };
    let empty_start = args_start.saturating_sub(1);
    match kind {
        ApplyKind::Call => {
            let rest = argc.saturating_sub(1);
            let rest_start = if rest > 0 {
                args_start.saturating_add(1)
            } else {
                empty_start
            };
            dispatch_call(
                agent, chunk, site, receiver, this_arg, registers, rest_start, rest, leaf_regs,
            )
        }
        ApplyKind::Apply => {
            let arg_array = if argc >= 2 {
                registers
                    .get(args_start + 1)
                    .copied()
                    .unwrap_or(Value::Undefined)
            } else {
                Value::Undefined
            };
            if matches!(arg_array.kind(), ValueKind::Undefined | ValueKind::Null) {
                return dispatch_call(
                    agent,
                    chunk,
                    site,
                    receiver,
                    this_arg,
                    registers,
                    empty_start,
                    0,
                    leaf_regs,
                );
            }
            if let ValueKind::Object(object) = arg_array.kind()
                && let ObjectKind::Array(slots) = &object.kind
                && slots.dense.get()
                && let Some(pinned) = call_chunk_for(chunk, site, &receiver)
            {
                let target = pinned.get();
                if leaf_eligible(target) {
                    let length = slots.length.get() as usize;
                    let registers_len = (target.registers as usize).max(1);
                    let params = target.params as usize;
                    let fits = {
                        let elements = slots.elements();
                        elements.len() >= length
                            && elements[..length].iter().all(|value| !value.is_hole())
                            && length >= params
                            && elements[..params].iter().all(Value::is_number)
                    };
                    if fits
                        && let Some(window) = leaf_regs.get_mut(..registers_len)
                        && let Some(destination) = window.get_mut(..params)
                    {
                        {
                            let elements = slots.elements();
                            destination.copy_from_slice(&elements[..params]);
                        }
                        let env = if target.env_leaf {
                            leaf_closure_env(agent, &receiver)
                        } else {
                            None
                        };
                        if let Some(value) = execute_leaf_chunk(target, window, env)? {
                            return Ok(ApplyOutcome::Done(value));
                        }
                    }
                }
            }
            let Some(args) = registers.get(args_start..args_start + argc) else {
                return Err(malformed("call argument window out of range"));
            };
            let value = call_function_or_builtin(agent, &resolved, receiver, args)?;
            Ok(ApplyOutcome::Done(value))
        }
    }
}

#[inline(never)]
#[allow(clippy::too_many_arguments)]
fn dispatch_call(
    agent: &mut crate::agent::Agent,
    chunk: &Chunk,
    site: usize,
    callee: Value,
    this: Value,
    registers: &[Value],
    args_start_rel: usize,
    argc: usize,
    leaf_regs: &mut [Value],
) -> Result<ApplyOutcome, JsError> {
    reject_class_constructor_call(agent, &callee)?;
    if let Some(pinned) = call_chunk_for(chunk, site, &callee) {
        if pinned.get().method_leaf
            && let Some(value) = try_method_leaf_call(
                agent,
                pinned.get(),
                this,
                registers,
                args_start_rel,
                argc,
                leaf_regs,
            )?
        {
            return Ok(ApplyOutcome::Done(value));
        }
        let env = if pinned.get().env_leaf {
            leaf_closure_env(agent, &callee)
        } else {
            None
        };
        if let Some(value) = try_leaf_call(
            pinned.get(),
            env,
            registers,
            args_start_rel,
            argc,
            leaf_regs,
        )? {
            return Ok(ApplyOutcome::Done(value));
        }
        return Ok(ApplyOutcome::Frame {
            callee,
            this,
            pinned,
            args_start_rel,
            argc,
        });
    }
    let Some(args) = registers.get(args_start_rel..args_start_rel + argc) else {
        return Err(malformed("call argument window out of range"));
    };
    let value = call_function_or_builtin(agent, &callee, this, args)?;
    Ok(ApplyOutcome::Done(value))
}

#[inline(never)]
/// The Array.prototype.forEach intrinsic's element loop on VM2's leaf lane:
/// each present dense element invokes the callback's leaf chunk directly in
/// the caller's scratch registers, avoiding the pooled Vm and callback guard
/// the generic builtin path pays per element. `None` sends the whole call to
/// the generic path before any callback has run.
fn array_for_each_intrinsic(
    agent: &mut crate::agent::Agent,
    this: Value,
    callback: Value,
    scratch: &mut [Value],
) -> Result<Option<Value>, JsError> {
    if !crux::value::is_callable(&callback) {
        return Ok(None);
    }
    let Some(object) = this.as_object() else {
        return Ok(None);
    };
    let Some(length) = object.array_length_dense() else {
        return Ok(None);
    };
    let ValueKind::Function(function) = callback.kind() else {
        return Ok(None);
    };
    if !matches!(function.kind, crux::function::FunctionKind::EcmaScript) {
        return Ok(None);
    }
    let Some(pinned) = vm2_chunk_for_id(function.id()) else {
        return Ok(None);
    };
    let target = pinned.get();
    if !leaf_eligible(target) {
        return Ok(None);
    }
    // The leaf lane checks only the callback's declared parameters for numeric
    // values; a third parameter receives the receiver (an object).
    let params = target.params as usize;
    if params > 2 {
        return Ok(None);
    }
    let registers = (target.registers as usize).max(1);
    if scratch.len() < registers {
        return Ok(None);
    }
    let env = if target.env_leaf {
        match leaf_closure_env(agent, &callback) {
            Some(env) => Some(env),
            None => return Ok(None),
        }
    } else {
        None
    };
    for index in 0..length {
        let element = match crate::builtins::array::dense_own_element(&this, index) {
            Some(value) => value,
            None => {
                let name = crate::builtins::array::key(index);
                if !object.has_property(&name)? {
                    continue;
                }
                crate::context::get_property(agent, &this, &name, this)?
            }
        };
        let args = [element, Value::Number(index as f64), this];
        if try_leaf_call(target, env, &args, 0, 3, scratch)?.is_none() {
            crate::function::call(agent, &callback, Value::Undefined, &args)?;
        }
    }
    Ok(Some(Value::Undefined))
}

fn call_intrinsic_fast(
    agent: &mut crate::agent::Agent,
    kind: crate::ir::Intrinsic,
    this: Value,
    callee: Value,
    args: &[Value],
) -> Result<Option<Value>, JsError> {
    use crate::ir::Intrinsic;
    let first = args.first().copied().unwrap_or(Value::Undefined);
    let second = args.get(1).copied().unwrap_or(Value::Undefined);
    let result = match kind {
        Intrinsic::MathAbs
        | Intrinsic::MathCeil
        | Intrinsic::MathFloor
        | Intrinsic::MathTrunc
        | Intrinsic::MathSqrt => {
            let Some(value) = first.as_number() else {
                return Ok(None);
            };
            let number = match kind {
                Intrinsic::MathAbs => value.abs(),
                Intrinsic::MathCeil => value.ceil(),
                Intrinsic::MathFloor => value.floor(),
                Intrinsic::MathTrunc => value.trunc(),
                _ => value.sqrt(),
            };
            Value::Number(number)
        }
        Intrinsic::StringCharCodeAt => {
            let Some(value) = first.as_number() else {
                return Ok(None);
            };
            let Some(string) = this.as_string() else {
                return Ok(None);
            };
            let position = crux::convert::to_integer_or_infinity(value);
            let size = string.len() as f64;
            let number = if position < 0.0 || position >= size {
                f64::NAN
            } else {
                string.code_unit(position as usize).unwrap_or(0) as f64
            };
            Value::Number(number)
        }
        Intrinsic::ArrayIndexOf => {
            let realm = agent.current_realm()?;
            let string_index_of = realm
                .intrinsics
                .intrinsic(Intrinsic::StringIndexOf)
                .is_some_and(|value| value == callee);
            if string_index_of {
                match crate::builtins::string::index_of_fast(&this, &first, &second) {
                    Some(index) => Value::Number(index),
                    None => return Ok(None),
                }
            } else {
                let n = match second.kind() {
                    ValueKind::Number(x) => crux::convert::to_integer_or_infinity(x),
                    ValueKind::Undefined => 0.0,
                    _ => return Ok(None),
                };
                match crate::builtins::array::index_of_dense(&this, &first, n) {
                    Some(index) => Value::Number(index),
                    None => return Ok(None),
                }
            }
        }
        Intrinsic::MapGet => match crate::builtins::keyed::map_get_fast(agent, &this, &first) {
            Some(value) => value,
            None => return Ok(None),
        },
        Intrinsic::SetHas => {
            let realm = agent.current_realm()?;
            let map_has = realm
                .intrinsics
                .intrinsic(Intrinsic::MapHas)
                .is_some_and(|value| value == callee);
            let checked = if map_has {
                crate::builtins::keyed::map_has_fast(agent, &this, &first)
            } else {
                crate::builtins::keyed::set_has_fast(agent, &this, &first)
            };
            match checked {
                Some(has) => Value::Boolean(has),
                None => return Ok(None),
            }
        }
        Intrinsic::SetAdd => match crate::builtins::keyed::set_add_fast(agent, &this, &first) {
            Some(set) => set,
            None => return Ok(None),
        },
        Intrinsic::MapHas | Intrinsic::StringIndexOf => return Ok(None),
        Intrinsic::StringSlice => match crate::builtins::string::slice_fast(&this, &first, &second)
        {
            Some(value) => value,
            None => return Ok(None),
        },
        Intrinsic::StringSplit => {
            match crate::builtins::string::split_intrinsic(agent, &this, &first)? {
                Some(value) => value,
                None => return Ok(None),
            }
        }
        Intrinsic::MapSet => {
            match crate::builtins::keyed::map_set_fast(agent, &this, &first, &second) {
                Some(map) => map,
                None => return Ok(None),
            }
        }
        Intrinsic::ArrayAt => {
            let Some(index) = first.as_number() else {
                return Ok(None);
            };
            let index = crux::convert::to_integer_or_infinity(index);
            match crate::builtins::array::at_dense(&this, index) {
                Some(value) => value,
                None => return Ok(None),
            }
        }
        Intrinsic::ArrayIncludes => {
            let n = match second.kind() {
                ValueKind::Number(x) => crux::convert::to_integer_or_infinity(x),
                ValueKind::Undefined => 0.0,
                _ => return Ok(None),
            };
            match crate::builtins::array::includes_dense(&this, &first, n) {
                Some(found) => Value::Boolean(found),
                None => return Ok(None),
            }
        }
        Intrinsic::ArrayPush => match crate::builtins::array::push_fast(&this, first) {
            Some(length) => Value::Number(length),
            None => return Ok(None),
        },
        Intrinsic::ArrayPop => match crate::builtins::array::pop_fast(&this) {
            Some(value) => value,
            None => return Ok(None),
        },
        Intrinsic::ArrayReverse => match crate::builtins::array::reverse_fast(&this) {
            Some(()) => this,
            None => return Ok(None),
        },
        Intrinsic::ArrayForEach => return Ok(None),
    };
    Ok(Some(result))
}

#[cold]
#[inline(never)]
#[allow(clippy::too_many_arguments)]
fn new_op(
    agent: &mut crate::agent::Agent,
    chunk: &Chunk,
    env: EnvRef,
    registers: &mut [Value],
    pending_call: &mut Vm2Call,
    frame_ip: &mut u32,
    frame_env: &mut EnvRef,
    base: usize,
    dest: usize,
    block: usize,
    argc: usize,
    site: usize,
    ip: u32,
) -> Result<bool, JsError> {
    let callee = registers[block];
    let args_start_rel = block + 1;
    let args_end_rel = args_start_rel + argc;
    if crate::function::is_constructor(agent, &callee) {
        if is_default_derived_constructor(agent, &callee) {
            let ValueKind::Function(function) = callee.kind() else {
                return Ok(false);
            };
            let super_constructor = match function.object.get_prototype_of()? {
                Some(proto) => proto.function_value().unwrap_or(Value::Object(proto)),
                None => {
                    return Err(JsError::new(
                        ErrorKind::TypeError,
                        "super() is only valid inside a derived constructor".into(),
                    ));
                }
            };
            let constructed = {
                let arguments = &registers[args_start_rel..args_end_rel];
                crate::function::construct(agent, &super_constructor, arguments, &callee)?
            };
            registers[dest] = constructed;
            crate::function::initialize_instance_elements(agent, &constructed, &callee)?;
            registers[dest] = constructed;
            return Ok(false);
        }
        if is_default_base_constructor(agent, &callee) {
            let constructed = crate::function::construct_this_object(agent, &callee)?;
            registers[dest] = constructed;
            crate::function::initialize_instance_elements(agent, &constructed, &callee)?;
            registers[dest] = constructed;
            return Ok(false);
        }
        if let Some(fast) = construct_fast_path(agent, &callee)
            && let Some(pinned) = call_chunk_for(chunk, site, &callee)
        {
            let constructed = if fast.derived {
                Value::Undefined
            } else {
                let constructed = crate::function::construct_this_object(agent, &callee)?;
                if fast.initialize_instance {
                    // Root the new `this` in the caller's register window across
                    // the initializer calls, which may allocate. Spec 10.2.1
                    // steps 8-9: instance fields/private methods/decorator
                    // initializers run before the constructor body.
                    registers[dest] = constructed;
                    crate::function::initialize_instance_elements(agent, &constructed, &callee)?;
                }
                constructed
            };
            registers[dest] = constructed;
            let args_start = u32::try_from(base + args_start_rel)
                .map_err(|_| malformed("register window overflow"))?;
            let argc = u8::try_from(argc).map_err(|_| malformed("too many call arguments"))?;
            *frame_ip = ip;
            *frame_env = env;
            pending_call.callee = callee;
            pending_call.chunk = Some(ChunkRef::Pinned(pinned));
            pending_call.args_start = args_start;
            pending_call.return_dest = dest as u8;
            pending_call.argc = argc;
            pending_call.this = constructed;
            pending_call.construct = true;
            return Ok(true);
        }
    }
    let result = {
        let arguments = &registers[args_start_rel..args_end_rel];
        crate::function::construct(agent, &callee, arguments, &callee)?
    };
    registers[dest] = result;
    Ok(false)
}

#[cold]
#[inline(never)]
fn resolve_intrinsic_miss(
    agent: &mut crate::agent::Agent,
    chunk: &Chunk,
    site: usize,
    kind: crate::ir::Intrinsic,
    callee: Value,
    fn_id: Option<u64>,
) -> bool {
    let intrinsic = fn_id.is_some_and(|_| {
        let Ok(realm) = agent.current_realm() else {
            return false;
        };
        let matches = |kind: crate::ir::Intrinsic| {
            realm
                .intrinsics
                .intrinsic(kind)
                .is_some_and(|intrinsic| intrinsic == callee)
        };
        matches(kind)
            || (kind == crate::ir::Intrinsic::SetHas && matches(crate::ir::Intrinsic::MapHas))
            || (kind == crate::ir::Intrinsic::ArrayIndexOf
                && matches(crate::ir::Intrinsic::StringIndexOf))
    });
    if intrinsic {
        if let (Some(id), Some(cell)) = (fn_id, chunk.call_cells.get(site)) {
            cell.set(CallCell {
                fn_id: id,
                chunk: std::ptr::null(),
                negative: false,
            });
        }
    } else {
        clear_call_cell(chunk, site);
    }
    intrinsic
}

enum IntRegionPrep {
    Armed { exit: usize, fallback: usize },
    Fallback(usize),
}

#[cold]
#[inline(never)]
fn int_check_targets(chunk: &Chunk, env: EnvRef, index: usize) -> Result<Option<usize>, JsError> {
    let Some(region) = chunk.int_regions.get(index) else {
        return Err(malformed("int region index out of range"));
    };
    let mut plain = true;
    for binding in &region.binds {
        if let IntBindingTarget::Global { name_index } = binding.target {
            let Some(entry) = chunk.global_names.get(name_index as usize) else {
                return Err(malformed("global name index out of range"));
            };
            let readable = if binding.read_only {
                global_target_is_plain_read(&env, entry)
            } else {
                global_target_is_plain_data(&env, entry)
            };
            if !readable {
                plain = false;
                break;
            }
        }
    }
    if plain {
        for name_index in &region.globals {
            let Some(entry) = chunk.global_names.get(*name_index as usize) else {
                return Err(malformed("global name index out of range"));
            };
            if !global_target_is_plain_data(&env, entry) {
                plain = false;
                break;
            }
        }
    }
    Ok((!plain).then_some(region.fallback as usize))
}

#[cold]
#[inline(never)]
fn int_hoist_props(
    chunk: &Chunk,
    registers: &[Value],
    ints: &mut [f64],
    index: usize,
) -> Result<IntRegionPrep, JsError> {
    let Some(region) = chunk.int_regions.get(index) else {
        return Err(malformed("int region index out of range"));
    };
    let mut valid = true;
    for hoist in &region.hoists {
        let Some(base) = registers.get(hoist.receiver as usize).copied() else {
            valid = false;
            break;
        };
        let Some(object) = base.as_object() else {
            valid = false;
            break;
        };
        let Some(value) = hoisted_own_data_value(&object, hoist.name) else {
            valid = false;
            break;
        };
        let Some(value) = value.as_number() else {
            valid = false;
            break;
        };
        let Some(target) = ints.get_mut(hoist.temp as usize) else {
            valid = false;
            break;
        };
        *target = value;
    }
    if valid {
        Ok(IntRegionPrep::Armed {
            exit: region.exit as usize,
            fallback: region.fallback as usize,
        })
    } else {
        Ok(IntRegionPrep::Fallback(region.fallback as usize))
    }
}

#[cold]
#[inline(never)]
fn int_check_dense(
    chunk: &Chunk,
    registers: &[Value],
    index: usize,
) -> Result<Option<usize>, JsError> {
    let Some(region) = chunk.int_regions.get(index) else {
        return Err(malformed("int region index out of range"));
    };
    let mut valid = true;
    for receiver in &region.dense {
        let Some(base) = registers.get(*receiver as usize).copied() else {
            valid = false;
            break;
        };
        let Some(object) = base.as_object() else {
            valid = false;
            break;
        };
        let supported = object.array_length_dense().is_some()
            || matches!(
                &object.kind,
                ObjectKind::IntegerIndexed(slots)
                    if slots.element_type.content_type()
                        == crux::typed_array::ContentType::Number
            );
        if !supported {
            valid = false;
            break;
        }
    }
    Ok((!valid).then_some(region.fallback as usize))
}

#[cold]
#[inline(never)]
fn int_enter(
    chunk: &Chunk,
    registers: &[Value],
    ints: &mut [f64],
    index: usize,
) -> Result<IntRegionPrep, JsError> {
    let Some(region) = chunk.int_regions.get(index) else {
        return Err(malformed("int region index out of range"));
    };
    let mut valid = true;
    for binding in &region.binds {
        if !binding.has_entry {
            continue;
        }
        let temp = binding.temp as usize;
        let Some(value) = registers[temp].as_number() else {
            valid = false;
            break;
        };
        ints[temp] = value;
    }
    if valid {
        Ok(IntRegionPrep::Armed {
            exit: region.exit as usize,
            fallback: region.fallback as usize,
        })
    } else {
        Ok(IntRegionPrep::Fallback(region.fallback as usize))
    }
}

#[cold]
#[inline(never)]
fn int_exit_region(
    chunk: &Chunk,
    registers: &mut [Value],
    ints: &[f64],
    index: usize,
) -> Result<Option<usize>, JsError> {
    let Some(region) = chunk.int_regions.get(index) else {
        return Err(malformed("int region index out of range"));
    };
    for binding in &region.binds {
        let temp = binding.temp as usize;
        registers[temp] = Value::Number(ints[temp]);
    }
    Ok(None)
}

enum IntRegionOutcome {
    Normal(usize),
    Fallback(usize),
}

/// Execute one armed int region from its entry ip through `INT_EXIT`. The
/// region contains only int-bank operations (plus checked member/element
/// reads that bail to the boxed fallback), so it gets its own small dispatch
/// loop instead of running through the oversized `run_frame` match.
#[inline(never)]
#[allow(clippy::too_many_arguments)]
fn run_int_region(
    agent: &mut crate::agent::Agent,
    chunk: &Chunk,
    regs: &mut [Value],
    ints: &mut [f64],
    mut ip: usize,
    fallback_ip: usize,
    pure: bool,
    ticks: &mut u32,
) -> Result<IntRegionOutcome, Box<JsError>> {
    let code = chunk.code.as_slice();
    loop {
        let Some(&word) = code.get(ip) else {
            return Err(malformed("truncated instruction").into());
        };
        ip += 1;
        let (opcode, a, b, c) = super::bytecode::unpack(word);
        let a = a as usize;
        let b = b as usize;
        let c = c as usize;
        match opcode {
            op::INT_EXIT => {
                let Some(&index) = code.get(ip) else {
                    return Err(malformed("truncated instruction").into());
                };
                ip += 1;
                return match int_exit_region(chunk, regs, ints, index as usize)? {
                    Some(fallback) => Ok(IntRegionOutcome::Fallback(fallback)),
                    None => Ok(IntRegionOutcome::Normal(ip)),
                };
            }
            op::INT_LOAD_IMM => {
                let Some(&imm) = code.get(ip) else {
                    return Err(malformed("truncated instruction").into());
                };
                ip += 1;
                ints[a] = (imm as i32) as f64;
            }
            op::INT_MOVE => {
                ints[a] = ints[b];
            }
            op::INT_ADD
            | op::INT_SUB
            | op::INT_MUL
            | op::INT_ADD_WRAP
            | op::INT_SUB_WRAP
            | op::INT_BIT_AND
            | op::INT_BIT_OR
            | op::INT_BIT_XOR
            | op::INT_SHL
            | op::INT_SHR
            | op::INT_REM
            | op::INT_MUL_WRAP
            | op::INT_REM_WRAP => {
                ints[a] = int_binary_number(opcode, ints[b], ints[c]);
            }
            op::INT_TRUNC => {
                ints[a] = to_int32_number(ints[b]) as f64;
            }
            op::INT_BIT_NOT => {
                ints[a] = (!to_int32_number(ints[b])) as f64;
            }
            op::INT_NEG | op::INT_NEG_WRAP => {
                ints[a] = if opcode == op::INT_NEG_WRAP {
                    to_int32_number(-ints[b]) as f64
                } else {
                    -ints[b]
                };
            }
            op::INT_INC | op::INT_DEC => {
                ints[a] = if opcode == op::INT_INC {
                    ints[a] + 1.0
                } else {
                    ints[a] - 1.0
                };
            }
            op::INT_CMP_LT | op::INT_CMP_LE | op::INT_CMP_GT | op::INT_CMP_GE => {
                let left = ints[b];
                let right = ints[c];
                let result = match opcode {
                    op::INT_CMP_LT => left < right,
                    op::INT_CMP_LE => left <= right,
                    op::INT_CMP_GT => left > right,
                    _ => left >= right,
                };
                regs[a] = Value::Boolean(result);
            }
            op::INT_JUMP_IF_FALSE_LT
            | op::INT_JUMP_IF_FALSE_LE
            | op::INT_JUMP_IF_FALSE_GT
            | op::INT_JUMP_IF_FALSE_GE => {
                let Some(&target) = code.get(ip) else {
                    return Err(malformed("truncated instruction").into());
                };
                ip += 1;
                let left = ints[b];
                let right = ints[c];
                let holds = match opcode {
                    op::INT_JUMP_IF_FALSE_LT => left < right,
                    op::INT_JUMP_IF_FALSE_LE => left <= right,
                    op::INT_JUMP_IF_FALSE_GT => left > right,
                    _ => left >= right,
                };
                if !holds {
                    ip = target as usize;
                }
            }
            op::INT_INC_JUMP | op::INT_DEC_JUMP => {
                let Some(&target) = code.get(ip) else {
                    return Err(malformed("truncated instruction").into());
                };
                ip += 1;
                let target = target as usize;
                ints[a] = if opcode == op::INT_INC_JUMP {
                    ints[a] + 1.0
                } else {
                    ints[a] - 1.0
                };
                if pure {
                    backward_termination_point(agent, target, ip, ticks)?;
                } else {
                    backward_safe_point(agent, target, ip, ticks)?;
                }
                ip = target;
            }
            op::JUMP => {
                let Some(&target) = code.get(ip) else {
                    return Err(malformed("truncated instruction").into());
                };
                ip += 1;
                let target = target as usize;
                if pure {
                    backward_termination_point(agent, target, ip, ticks)?;
                } else {
                    backward_safe_point(agent, target, ip, ticks)?;
                }
                ip = target;
            }
            op::INT_GET_PROP => {
                let Some(&name) = code.get(ip) else {
                    return Err(malformed("truncated instruction").into());
                };
                ip += 1;
                let value = try_read_object_property(agent, chunk, regs[b], c, name)
                    .and_then(|value| value.as_number());
                let Some(value) = value else {
                    return Ok(IntRegionOutcome::Fallback(fallback_ip));
                };
                ints[a] = value;
            }
            op::INT_GET_INDEX => {
                let Some(value) = dense_int_load(regs, ints, b, c)? else {
                    return Ok(IntRegionOutcome::Fallback(fallback_ip));
                };
                ints[a] = value;
            }
            op::SUPER_INT_GET_PROP_ADD | op::SUPER_INT_GET_INDEX_ADD => {
                let Some(&index) = code.get(ip) else {
                    return Err(malformed("truncated instruction").into());
                };
                ip += 1;
                let Some(insn) = chunk.supers.get(index as usize) else {
                    return Err(malformed("superinstruction index out of range").into());
                };
                if insn.len < 2 {
                    return Err(malformed("truncated int superinstruction").into());
                }
                let first = &insn.steps[0];
                let second = &insn.steps[1];
                let fetched = if opcode == op::SUPER_INT_GET_PROP_ADD {
                    try_read_object_property(
                        agent,
                        chunk,
                        regs[first.b as usize],
                        first.c as usize,
                        first.imm,
                    )
                    .and_then(|value| value.as_number())
                } else {
                    dense_int_load(regs, ints, first.b as usize, first.c as usize)?
                };
                let Some(fetched) = fetched else {
                    return Ok(IntRegionOutcome::Fallback(fallback_ip));
                };
                ints[first.a as usize] = fetched;
                let left = ints[second.b as usize];
                let right = ints[second.c as usize];
                ints[second.a as usize] = left + right;
            }
            _ => return Err(malformed("unexpected opcode in int region").into()),
        }
    }
}

#[cfg(test)]
fn int32_of_value(value: Value) -> Option<i32> {
    let number = value.as_number()?;
    let converted = number as i32;
    if converted as f64 != number {
        return None;
    }
    if converted == 0 && number.is_sign_negative() {
        return None;
    }
    Some(converted)
}

fn hoisted_own_data_value(
    object: &Handle<crux::object::JsObject>,
    name: crux::AtomId,
) -> Option<Value> {
    if !matches!(object.kind, ObjectKind::Ordinary) {
        return None;
    }
    let key = PropertyKey::String(name);
    let map = object.map.get()?;
    let ordinal = map.find(&key)?;
    let (stored_key, slot, _) = map.descriptor_at(ordinal)?;
    if stored_key != key {
        return None;
    }
    if object.props_deferred.get() {
        if slot >= INLINE_FIELDS {
            return None;
        }
        return read_member_slot(object, slot);
    }
    let props = object.properties.borrow();
    let (stored, property) = props.get(slot)?;
    if *stored != key || !property.is_data() {
        return None;
    }
    property.value()
}

fn global_target_is_plain_read(env: &EnvRef, entry: &GlobalName) -> bool {
    let EnvRecord::Global(global_env) = &**env else {
        return false;
    };
    if let Some(index) = global_env.declarative.index_of(&entry.name) {
        let bindings = global_env.declarative.bindings.borrow();
        return bindings
            .get(index)
            .is_some_and(|(stored, binding)| *stored == *entry.name && binding.indirect.is_none());
    }
    let object = &global_env.object;
    if !matches!(object.kind, ObjectKind::Ordinary) {
        return false;
    }
    let key = PropertyKey::String(entry.atom);
    let Some(slot) = object.property_slot(&key) else {
        return false;
    };
    let props = object.properties.borrow();
    let Some((stored, property)) = props.get(slot) else {
        return false;
    };
    *stored == key && property.is_data()
}

fn global_target_is_plain_data(env: &EnvRef, entry: &GlobalName) -> bool {
    let EnvRecord::Global(global_env) = &**env else {
        return false;
    };
    if global_env.declarative.index_of(&entry.name).is_some() {
        return false;
    }
    let object = &global_env.object;
    if !matches!(object.kind, ObjectKind::Ordinary) {
        return false;
    }
    let key = PropertyKey::String(entry.atom);
    let Some(slot) = object.property_slot(&key) else {
        return false;
    };
    let props = object.properties.borrow();
    let Some((stored, property)) = props.get(slot) else {
        return false;
    };
    *stored == key && property.is_data() && property.writable() == Some(true)
}

fn const_value(chunk: &Chunk, index: u32) -> Result<Value, JsError> {
    chunk
        .consts
        .get(index as usize)
        .copied()
        .ok_or_else(|| malformed("constant index out of range"))
}

fn name_of(chunk: &Chunk, index: u32) -> Result<Handle<JsString>, JsError> {
    chunk
        .consts
        .get(index as usize)
        .and_then(|value| value.as_string())
        .ok_or_else(|| malformed("name is not a pooled string"))
}

fn tdz_error(name: &JsString) -> JsError {
    JsError::new(
        ErrorKind::ReferenceError,
        format!(
            "Cannot access {:?} before initialization",
            name.to_string_lossy()
        ),
    )
}

fn const_error(name: &JsString) -> JsError {
    JsError::new(
        ErrorKind::TypeError,
        format!(
            "Assignment to constant variable {:?}",
            name.to_string_lossy()
        ),
    )
}

fn resolve_this_binding_from_env(mut env: EnvRef) -> Result<Value, JsError> {
    loop {
        if env.has_this_binding() {
            return env.get_this_binding();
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

fn super_call(
    agent: &mut crate::agent::Agent,
    super_ctor: Value,
    args: &[Value],
) -> Result<Value, JsError> {
    let mut roots = crux::heap::RootScope::new();
    roots.root_value(super_ctor);
    for arg in args {
        roots.root_value(*arg);
    }
    let new_target = crate::context::get_new_target(agent)?;
    roots.root_value(new_target);
    let result = crate::function::construct(agent, &super_ctor, args, &new_target)?;
    roots.root_value(result);
    let this_env = crate::context::get_this_environment(agent)?;
    this_env.bind_this_value(result)?;
    let constructor_function = match &*this_env {
        EnvRecord::Function(function_env) => Some(function_env.function_object.get()),
        _ => None,
    };
    if let Some(constructor_function) = constructor_function {
        roots.root_value(constructor_function);
        crate::function::initialize_instance_elements(agent, &result, &constructor_function)?;
    }
    Ok(result)
}

#[derive(Clone, Copy)]
struct ChunkCacheEntry {
    fn_id: u64,
    chunk: *const Chunk,
}

impl ChunkCacheEntry {
    const EMPTY: Self = Self {
        fn_id: 0,
        chunk: std::ptr::null(),
    };
}

const CHUNK_CACHE_LEN: usize = 256;

fn vm2_template_for_id(fn_id: u64) -> Option<Rc<FunctionTemplate>> {
    VM2_FUNCTIONS.with(|functions| functions.borrow().get(fn_id).cloned())
}

#[cold]
#[inline(never)]
fn vm2_chunk_for_id(fn_id: u64) -> Option<PinnedChunk> {
    let index = (fn_id.wrapping_mul(0x9E37_79B9_7F4A_7C15) as usize) & (CHUNK_CACHE_LEN - 1);
    let cached = VM2_CHUNK_CACHE.with(|cache| cache[index].get());
    if cached.fn_id == fn_id && !cached.chunk.is_null() {
        return Some(PinnedChunk(cached.chunk));
    }
    let pinned = VM2_FUNCTIONS.with(|functions| {
        let functions = functions.borrow();
        let template = functions.get(fn_id)?;
        Some(PinnedChunk::from_rc(&template.chunk))
    })?;
    VM2_CHUNK_CACHE.with(|cache| {
        cache[index].set(ChunkCacheEntry {
            fn_id,
            chunk: pinned.0,
        });
    });
    Some(pinned)
}

fn clear_call_cell(chunk: &Chunk, site: usize) {
    if let Some(cell) = chunk.call_cells.get(site) {
        cell.set(CallCell::default());
    }
}

#[inline(always)]
fn call_chunk_for(chunk: &Chunk, site: usize, callee: &Value) -> Option<PinnedChunk> {
    let ValueKind::Function(function) = callee.kind() else {
        clear_call_cell(chunk, site);
        return None;
    };
    let fn_id = function.id();
    if let Some(cell) = chunk.call_cells.get(site) {
        let cached = cell.get();
        if cached.fn_id == fn_id {
            if cached.negative {
                return None;
            }
            if !cached.chunk.is_null() {
                return Some(PinnedChunk(cached.chunk));
            }
        }
    }
    call_chunk_miss(chunk, site, callee, fn_id)
}

#[cold]
#[inline(never)]
fn call_chunk_miss(chunk: &Chunk, site: usize, _callee: &Value, fn_id: u64) -> Option<PinnedChunk> {
    let Some(pinned) = vm2_chunk_for_id(fn_id) else {
        if let Some(cell) = chunk.call_cells.get(site) {
            cell.set(CallCell {
                fn_id,
                chunk: std::ptr::null(),
                negative: true,
            });
        }
        return None;
    };
    if let Some(cell) = chunk.call_cells.get(site) {
        cell.set(CallCell {
            fn_id,
            chunk: pinned.0,
            negative: false,
        });
    }
    Some(pinned)
}

#[inline(always)]
pub(super) fn leaf_eligible(chunk: &Chunk) -> bool {
    (chunk.context_free || chunk.env_leaf)
        && chunk.supers.is_empty()
        && !chunk.needs_this
        && (chunk.registers as usize).max(1) <= LEAF_REGISTERS
}

fn leaf_closure_env(agent: &crate::agent::Agent, callee: &Value) -> Option<EnvRef> {
    let ValueKind::Function(function) = callee.kind() else {
        return None;
    };
    let data = agent.ecma_function(&function.id())?;
    Some(data.environment)
}

#[inline(always)]
fn try_leaf_call(
    chunk: &Chunk,
    env: Option<EnvRef>,
    caller_regs: &[Value],
    args_start: usize,
    argc: usize,
    scratch: &mut [Value],
) -> Result<Option<Value>, JsError> {
    if !leaf_eligible(chunk) {
        return Ok(None);
    }
    let params = chunk.params as usize;
    if argc < params {
        return Ok(None);
    }
    let Some(args) = caller_regs.get(args_start..args_start + params) else {
        return Ok(None);
    };
    if !args.iter().all(Value::is_number) {
        return Ok(None);
    }
    let registers = (chunk.registers as usize).max(1);
    let Some(window) = scratch.get_mut(..registers) else {
        return Ok(None);
    };
    {
        let Some(destination) = window.get_mut(..params) else {
            return Ok(None);
        };
        destination.copy_from_slice(args);
    }
    execute_leaf_chunk(chunk, window, env)
}

#[inline(always)]
fn execute_leaf_chunk(
    chunk: &Chunk,
    regs: &mut [Value],
    env: Option<EnvRef>,
) -> Result<Option<Value>, JsError> {
    // The numeric/env leaf ops and the method leaf ops share the register
    // arithmetic; method-only opcodes are handled by
    // `execute_method_leaf_chunk` below.
    execute_leaf_chunk_inner(chunk, regs, env)
}

#[inline(always)]
fn execute_leaf_chunk_inner(
    chunk: &Chunk,
    regs: &mut [Value],
    env: Option<EnvRef>,
) -> Result<Option<Value>, JsError> {
    let code = chunk.code.as_slice();
    let mut ip = 0usize;
    loop {
        let Some(&word) = code.get(ip) else {
            return Err(malformed("leaf chunk fell off its end"));
        };
        ip += 1;
        let (opcode, a, b, c) = super::bytecode::unpack(word);
        let a = a as usize;
        let b = b as usize;
        let c = c as usize;
        match opcode {
            op::MOVE | op::LOAD_LOCAL | op::STORE_LOCAL => {
                let Some(&value) = regs.get(b) else {
                    return Err(malformed("leaf register index out of range"));
                };
                let Some(slot) = regs.get_mut(a) else {
                    return Err(malformed("leaf register index out of range"));
                };
                *slot = value;
            }
            op::LOAD_IMM => {
                let Some(&imm) = code.get(ip) else {
                    return Err(malformed("truncated instruction"));
                };
                ip += 1;
                let Some(slot) = regs.get_mut(a) else {
                    return Err(malformed("leaf register index out of range"));
                };
                *slot = Value::Number((imm as i32) as f64);
            }
            op::LOAD_CONST => {
                let Some(&index) = code.get(ip) else {
                    return Err(malformed("truncated instruction"));
                };
                ip += 1;
                let Some(value) = chunk.consts.get(index as usize).copied() else {
                    return Err(malformed("constant index out of range"));
                };
                if !value.is_number() {
                    return Ok(None);
                }
                let Some(slot) = regs.get_mut(a) else {
                    return Err(malformed("leaf register index out of range"));
                };
                *slot = value;
            }
            op::LOAD_GLOBAL => {
                let Some(&index) = code.get(ip) else {
                    return Err(malformed("truncated instruction"));
                };
                ip += 1;
                let binding = chunk
                    .binding_cells
                    .get(index as usize)
                    .map(|cell| cell.get())
                    .filter(|cell| cell.is_env());
                let (Some(binding), Some(env)) = (binding, env) else {
                    return Ok(None);
                };
                let Some(value) = env_binding_read(env, binding) else {
                    return Ok(None);
                };
                let Some(slot) = regs.get_mut(a) else {
                    return Err(malformed("leaf register index out of range"));
                };
                *slot = value;
            }
            op::ADD_NUM
            | op::SUB_NUM
            | op::MUL_NUM
            | op::DIV_NUM
            | op::REM_NUM
            | op::EXP_NUM
            | op::BIT_AND_NUM
            | op::BIT_OR_NUM
            | op::BIT_XOR_NUM
            | op::SHL_NUM
            | op::SHR_NUM
            | op::USHR_NUM => {
                let operator = match opcode {
                    op::ADD_NUM => BinaryOp::Add,
                    op::SUB_NUM => BinaryOp::Sub,
                    op::MUL_NUM => BinaryOp::Mul,
                    op::DIV_NUM => BinaryOp::Div,
                    op::REM_NUM => BinaryOp::Rem,
                    op::EXP_NUM => BinaryOp::Exp,
                    op::BIT_AND_NUM => BinaryOp::BitAnd,
                    op::BIT_OR_NUM => BinaryOp::BitOr,
                    op::BIT_XOR_NUM => BinaryOp::BitXor,
                    op::SHL_NUM => BinaryOp::LeftShift,
                    op::SHR_NUM => BinaryOp::RightShift,
                    op::USHR_NUM => BinaryOp::UnsignedRightShift,
                    _ => return Ok(None),
                };
                let (Some(&left), Some(&right)) = (regs.get(b), regs.get(c)) else {
                    return Err(malformed("leaf register index out of range"));
                };
                let Some(value) = numeric_fast_binary_op(operator, left, right) else {
                    return Ok(None);
                };
                let Some(slot) = regs.get_mut(a) else {
                    return Err(malformed("leaf register index out of range"));
                };
                *slot = value;
            }
            op::RETURN => {
                let Some(&value) = regs.get(a) else {
                    return Err(malformed("leaf register index out of range"));
                };
                return Ok(Some(value));
            }
            _ => return Ok(None),
        }
    }
}

fn method_leaf_eligible(chunk: &Chunk) -> bool {
    chunk.method_leaf
        && chunk.supers.is_empty()
        && chunk.this_slot.is_some()
        && (chunk.registers as usize).max(1) <= LEAF_REGISTERS
}

fn try_method_leaf_call(
    agent: &mut crate::agent::Agent,
    chunk: &Chunk,
    this: Value,
    caller_regs: &[Value],
    args_start: usize,
    argc: usize,
    scratch: &mut [Value],
) -> Result<Option<Value>, JsError> {
    if !method_leaf_eligible(chunk) {
        return Ok(None);
    }
    let params = chunk.params as usize;
    if argc < params {
        return Ok(None);
    }
    let Some(args) = caller_regs.get(args_start..args_start + params) else {
        return Ok(None);
    };
    if !args.iter().all(Value::is_number) {
        return Ok(None);
    }
    let ValueKind::Object(object) = this.kind() else {
        return Ok(None);
    };
    if !matches!(object.kind, ObjectKind::Ordinary) || !object.props_deferred.get() {
        return Ok(None);
    }
    let Some(map) = object.map.get() else {
        return Ok(None);
    };
    let map_id = map.id();
    let count = map.descriptor_count();
    let cells_ready = chunk.member_cells.iter().all(|cell| {
        let cell = cell.get();
        cell.map_id == map_id
            && cell.slot < INLINE_FIELDS
            && cell.slot < count
            && object
                .in_fields
                .get(cell.slot)
                .is_some_and(|field| !field.get().is_uninitialized())
    });
    if !cells_ready && !reload_method_leaf_cells(chunk, &map, &object) {
        return Ok(None);
    }
    let registers = (chunk.registers as usize).max(1);
    let Some(window) = scratch.get_mut(..registers) else {
        return Ok(None);
    };
    let Some(destination) = window.get_mut(..params) else {
        return Ok(None);
    };
    destination.copy_from_slice(args);
    let Some(this_slot) = chunk.this_slot else {
        return Ok(None);
    };
    let Some(slot) = window.get_mut(this_slot as usize) else {
        return Ok(None);
    };
    *slot = this;
    execute_method_leaf_chunk(agent, chunk, &object, window)
}

/// Populate every member site of a method-leaf chunk from the receiver's
/// shape. The compiled read fast path fills the shared value cell without
/// touching the per-site `member_cells`, so a read site can still be empty
/// when the leaf first runs; resolve it from the code's name operands once.
#[cold]
#[inline(never)]
fn reload_method_leaf_cells(
    chunk: &Chunk,
    map: &Handle<crux::map::Map>,
    object: &Handle<crux::object::JsObject>,
) -> bool {
    let code = chunk.code.as_slice();
    let mut ip = 0usize;
    let mut seen = 0usize;
    while ip < code.len() {
        let (opcode, _, _, c) = super::bytecode::unpack(code[ip]);
        let has_imm = super::bytecode::has_imm(opcode);
        let imm = if has_imm {
            code.get(ip + 1).copied()
        } else {
            None
        };
        ip += 1 + usize::from(has_imm);
        if opcode != op::GET_PROP_NAME && opcode != op::SET_PROP_NAME {
            continue;
        }
        let Some(name) = imm else {
            return false;
        };
        let Some(site) = chunk.member_cells.get(c as usize) else {
            return false;
        };
        let Some(ordinal) = map.find(&PropertyKey::String(name)) else {
            return false;
        };
        let Some((_, slot, attrs)) = map.descriptor_at(ordinal) else {
            return false;
        };
        if slot >= INLINE_FIELDS
            || slot >= map.descriptor_count()
            || (opcode == op::SET_PROP_NAME && !attrs.writable())
            || object
                .in_fields
                .get(slot)
                .is_none_or(|field| field.get().is_uninitialized())
        {
            return false;
        }
        site.set(MemberCell {
            map_id: map.id(),
            slot,
        });
        seen += 1;
    }
    seen == chunk.member_cells.len()
}

#[inline(always)]
fn execute_method_leaf_chunk(
    agent: &mut crate::agent::Agent,
    chunk: &Chunk,
    object: &Handle<crux::object::JsObject>,
    regs: &mut [Value],
) -> Result<Option<Value>, JsError> {
    let code = chunk.code.as_slice();
    let mut ip = 0usize;
    loop {
        let Some(&word) = code.get(ip) else {
            return Err(malformed("method leaf chunk fell off its end"));
        };
        ip += 1;
        let (opcode, a, b, c) = super::bytecode::unpack(word);
        let a = a as usize;
        let b = b as usize;
        let c = c as usize;
        match opcode {
            op::MOVE | op::LOAD_LOCAL | op::STORE_LOCAL => {
                let Some(&value) = regs.get(b) else {
                    return Err(malformed("method leaf register index out of range"));
                };
                let Some(slot) = regs.get_mut(a) else {
                    return Err(malformed("method leaf register index out of range"));
                };
                *slot = value;
            }
            op::LOAD_IMM => {
                let Some(&imm) = code.get(ip) else {
                    return Err(malformed("truncated instruction"));
                };
                ip += 1;
                let Some(slot) = regs.get_mut(a) else {
                    return Err(malformed("method leaf register index out of range"));
                };
                *slot = Value::Number((imm as i32) as f64);
            }
            op::LOAD_CONST => {
                let Some(&index) = code.get(ip) else {
                    return Err(malformed("truncated instruction"));
                };
                ip += 1;
                let Some(value) = chunk.consts.get(index as usize).copied() else {
                    return Err(malformed("constant index out of range"));
                };
                if !value.is_number() {
                    return Ok(None);
                }
                let Some(slot) = regs.get_mut(a) else {
                    return Err(malformed("method leaf register index out of range"));
                };
                *slot = value;
            }
            op::ADD_NUM
            | op::SUB_NUM
            | op::MUL_NUM
            | op::DIV_NUM
            | op::REM_NUM
            | op::EXP_NUM
            | op::BIT_AND_NUM
            | op::BIT_OR_NUM
            | op::BIT_XOR_NUM
            | op::SHL_NUM
            | op::SHR_NUM
            | op::USHR_NUM => {
                let operator = match opcode {
                    op::ADD_NUM => BinaryOp::Add,
                    op::SUB_NUM => BinaryOp::Sub,
                    op::MUL_NUM => BinaryOp::Mul,
                    op::DIV_NUM => BinaryOp::Div,
                    op::REM_NUM => BinaryOp::Rem,
                    op::EXP_NUM => BinaryOp::Exp,
                    op::BIT_AND_NUM => BinaryOp::BitAnd,
                    op::BIT_OR_NUM => BinaryOp::BitOr,
                    op::BIT_XOR_NUM => BinaryOp::BitXor,
                    op::SHL_NUM => BinaryOp::LeftShift,
                    op::SHR_NUM => BinaryOp::RightShift,
                    op::USHR_NUM => BinaryOp::UnsignedRightShift,
                    _ => return Ok(None),
                };
                let (Some(&left), Some(&right)) = (regs.get(b), regs.get(c)) else {
                    return Err(malformed("method leaf register index out of range"));
                };
                let Some(value) = numeric_fast_binary_op(operator, left, right) else {
                    return Ok(None);
                };
                let Some(slot) = regs.get_mut(a) else {
                    return Err(malformed("method leaf register index out of range"));
                };
                *slot = value;
            }
            op::GET_PROP_NAME => {
                let Some(&_imm) = code.get(ip) else {
                    return Err(malformed("truncated instruction"));
                };
                ip += 1;
                let Some(slot) = chunk.member_cells.get(c).map(|cell| cell.get().slot) else {
                    return Ok(None);
                };
                let Some(field) = object.in_fields.get(slot) else {
                    return Ok(None);
                };
                let value = field.get();
                if value.is_uninitialized() {
                    return Ok(None);
                }
                let Some(dest) = regs.get_mut(a) else {
                    return Err(malformed("method leaf register index out of range"));
                };
                *dest = value;
            }
            op::SET_PROP_NAME => {
                let Some(&name) = code.get(ip) else {
                    return Err(malformed("truncated instruction"));
                };
                ip += 1;
                let Some(slot) = chunk.member_cells.get(c).map(|cell| cell.get().slot) else {
                    return Ok(None);
                };
                let Some(value) = regs.get(b).copied() else {
                    return Err(malformed("method leaf register index out of range"));
                };
                let Some(field) = object.in_fields.get(slot) else {
                    return Ok(None);
                };
                if field.get().is_uninitialized() {
                    return Ok(None);
                }
                crux::heap::write_barrier(&**object, value);
                field.set(value);
                crate::ir::Vm::note_in_place_member_store(agent, object, name, value);
            }
            op::RETURN => {
                let Some(&value) = regs.get(a) else {
                    return Err(malformed("method leaf register index out of range"));
                };
                return Ok(Some(value));
            }
            _ => return Ok(None),
        }
    }
}

const VM2_FUNCTION_CHUNK_BITS: usize = 10;
const VM2_FUNCTION_CHUNK_LEN: usize = 1 << VM2_FUNCTION_CHUNK_BITS;
const VM2_FUNCTION_CHUNK_MASK: usize = VM2_FUNCTION_CHUNK_LEN - 1;

struct Vm2FunctionTable {
    chunks: Vec<Vec<Option<Rc<FunctionTemplate>>>>,
}

impl Vm2FunctionTable {
    fn get(&self, id: u64) -> Option<&Rc<FunctionTemplate>> {
        let index = (id as usize) >> VM2_FUNCTION_CHUNK_BITS;
        let slot = (id as usize) & VM2_FUNCTION_CHUNK_MASK;
        self.chunks.get(index)?.get(slot)?.as_ref()
    }

    fn insert(&mut self, id: u64, template: Rc<FunctionTemplate>) {
        let index = (id as usize) >> VM2_FUNCTION_CHUNK_BITS;
        let slot = (id as usize) & VM2_FUNCTION_CHUNK_MASK;
        if index >= self.chunks.len() {
            self.chunks.resize_with(index + 1, Vec::new);
        }
        let chunk = &mut self.chunks[index];
        if slot >= chunk.len() {
            chunk.resize_with(slot + 1, || None);
        }
        chunk[slot] = Some(template);
    }
}

fn register_vm2_function(id: u64, template: Rc<FunctionTemplate>) {
    VM2_FUNCTIONS.with(|functions| {
        functions.borrow_mut().insert(id, Rc::clone(&template));
    });
    if !template.registered.replace(true) {
        VM2_TEMPLATES.with(|templates| templates.borrow_mut().push(template));
    }
}

fn instantiate_vm2_function(
    agent: &mut crate::agent::Agent,
    template: &Rc<FunctionTemplate>,
    env: EnvRef,
) -> Result<Value, JsError> {
    let value = match &template.source {
        FunctionSource::Ordinary(function) => match template.creation {
            FunctionCreation::Declaration => crate::function::instantiate_function(
                agent,
                function,
                env,
                template.enclosing_strict,
                Vec::new().into(),
                Vec::new().into(),
                false,
                None,
                Some(&template.site),
            )?,
            FunctionCreation::Expression => crate::function::instantiate_function_expression(
                agent,
                function,
                env,
                template.enclosing_strict,
                Vec::new().into(),
                Vec::new().into(),
                None,
                Some(&template.site),
            )?,
            FunctionCreation::Method => crate::function::instantiate_method(
                agent,
                function,
                env,
                template.enclosing_strict,
            )?,
            FunctionCreation::Arrow | FunctionCreation::Accessor => {
                return Err(malformed("incompatible creation with ordinary source"));
            }
        },
        FunctionSource::Arrow {
            is_async,
            params,
            body,
            span,
        } => crate::function::instantiate_arrow(
            agent,
            *is_async,
            params.as_slice(),
            body,
            env,
            template.enclosing_strict,
            Vec::new().into(),
            Vec::new().into(),
            *span,
            None,
            Some(&template.site),
        )?,
        FunctionSource::Accessor { params, body, span } => {
            if template.creation != FunctionCreation::Accessor {
                return Err(malformed("incompatible creation with accessor source"));
            }
            crate::function::instantiate_accessor(
                agent,
                params.clone(),
                body,
                env,
                template.enclosing_strict,
                crate::function::capture_source(agent, *span),
            )?
        }
    };
    attach_vm2_function_template(agent, &value, template);
    Ok(value)
}

fn define_object_site(
    agent: &mut crate::agent::Agent,
    chunk: &Chunk,
    env: EnvRef,
    object: Value,
    key: PropertyKey,
    value: Value,
    site: ObjectSite,
) -> Result<(), JsError> {
    let ValueKind::Object(obj) = object.kind() else {
        return Err(JsError::new(ErrorKind::TypeError, "not an object".into()));
    };
    let mut roots = crux::heap::RootScope::new();
    roots.root_value(object);
    match site.kind {
        ObjectSiteKind::Data => {
            roots.root_value(value);
            if site.named {
                let display = crate::expr::property_key_display(&key);
                crate::function::set_function_name(&value, &display, None)?;
            }
            obj.create_data_property_key(&key, value)?;
        }
        ObjectSiteKind::ProtoSetter => {
            roots.root_value(value);
            if matches!(value.kind(), ValueKind::Null) {
                if !obj.set_prototype_of(None)? {
                    return Err(JsError::new(
                        ErrorKind::TypeError,
                        "Cannot set prototype of non-extensible object".into(),
                    ));
                }
            } else if let Some(proto) = crate::context::as_object(&value)
                && !obj.set_prototype_of(Some(proto))?
            {
                return Err(JsError::new(
                    ErrorKind::TypeError,
                    "Cannot set prototype of non-extensible object".into(),
                ));
            }
        }
        ObjectSiteKind::Method | ObjectSiteKind::Get | ObjectSiteKind::Set => {
            let Some(template) = chunk.functions.get(site.template) else {
                return Err(malformed("function template index out of range"));
            };
            let closure = instantiate_vm2_function(agent, template, env)?;
            roots.root_value(closure);
            crate::function::make_method(agent, &closure, object)?;
            match site.kind {
                ObjectSiteKind::Method => {
                    crate::function::set_function_name(
                        &closure,
                        &crate::expr::property_key_display(&key),
                        None,
                    )?;
                    obj.create_data_property_key(&key, closure)?;
                }
                ObjectSiteKind::Get | ObjectSiteKind::Set => {
                    let get = site.kind == ObjectSiteKind::Get;
                    let prefix = if get { Some("get") } else { Some("set") };
                    crate::function::set_function_name(
                        &closure,
                        &crate::expr::property_key_display(&key),
                        prefix,
                    )?;
                    let descriptor = crux::property::PropertyDescriptor {
                        value: None,
                        writable: None,
                        get: if get { Some(closure) } else { None },
                        set: if get { None } else { Some(closure) },
                        enumerable: Some(true),
                        configurable: Some(true),
                    };
                    obj.define_property_key(&key, &descriptor)?;
                }
                ObjectSiteKind::Data | ObjectSiteKind::ProtoSetter => {
                    return Err(malformed("non-function object site kind"));
                }
            }
        }
    }
    Ok(())
}

fn register_hoisted(
    agent: &mut crate::agent::Agent,
    chunk: &Rc<Chunk>,
    env: EnvRef,
    strict: bool,
) -> Result<(), JsError> {
    for entry in &chunk.hoisted {
        let Some(template) = chunk.functions.get(entry.function) else {
            continue;
        };
        if template.fallback {
            continue;
        }
        let name = crux::lookup(entry.name);
        let reference = resolve_binding_from(env, &name, strict)?;
        let value = get_value(agent, &reference)?;
        if let ValueKind::Function(function) = value.kind() {
            if template.this_writes.0 > 0 {
                crate::ir::store_construct_patterns(agent, function.id(), template.this_writes);
            }
            register_vm2_function(function.id(), Rc::clone(template));
        }
    }
    Ok(())
}

fn binary(
    agent: &mut crate::agent::Agent,
    registers: &mut [Value],
    dest: usize,
    left: usize,
    right: usize,
    operator: BinaryOp,
) -> Result<(), JsError> {
    let value = crate::expr::apply_binary(agent, operator, &registers[left], &registers[right])?;
    registers[dest] = value;
    Ok(())
}

#[inline(always)]
fn fast_binary_reg(
    agent: &mut crate::agent::Agent,
    registers: &mut [Value],
    dest: usize,
    left: usize,
    right: usize,
    operator: BinaryOp,
) -> Result<(), JsError> {
    let value = fast_binary_value(agent, operator, registers[left], registers[right])?;
    registers[dest] = value;
    Ok(())
}

#[inline(always)]
fn fast_binary_value(
    agent: &mut crate::agent::Agent,
    operator: BinaryOp,
    left: Value,
    right: Value,
) -> Result<Value, JsError> {
    if let Some(value) = numeric_fast_binary_op(operator, left, right) {
        Ok(value)
    } else {
        binary_slow(agent, operator, left, right)
    }
}

#[cold]
#[inline(never)]
fn binary_slow(
    agent: &mut crate::agent::Agent,
    operator: BinaryOp,
    left: Value,
    right: Value,
) -> Result<Value, JsError> {
    crate::expr::apply_binary(agent, operator, &left, &right)
}

#[inline(always)]
fn load_imm_reg(registers: &mut [Value], dest: usize, imm: u32) {
    registers[dest] = Value::Number((imm as i32) as f64);
}

#[inline(always)]
fn move_reg(registers: &mut [Value], dest: usize, source: usize) {
    registers[dest] = registers[source];
}

#[inline(always)]
fn load_undefined_reg(registers: &mut [Value], dest: usize) {
    registers[dest] = Value::Undefined;
}

#[inline(always)]
fn to_boolean_fast(value: Value) -> bool {
    let bits = value.bits();
    if bits == Value::Boolean(true).bits() {
        return true;
    }
    if bits == Value::Boolean(false).bits() {
        return false;
    }
    crux::convert::to_boolean(&value)
}

#[inline(always)]
fn jump_if_false(registers: &[Value], a: usize) -> bool {
    !to_boolean_fast(registers[a])
}

#[inline(always)]
fn jump_if_true(registers: &[Value], a: usize) -> bool {
    to_boolean_fast(registers[a])
}

fn to_int32_number(number: f64) -> i32 {
    if (-2_147_483_648.0..=2_147_483_647.0).contains(&number) {
        number as i32
    } else {
        crux::convert::to_int32(number)
    }
}

#[inline]
fn int_binary_number(opcode: u8, left: f64, right: f64) -> f64 {
    match opcode {
        op::INT_ADD => left + right,
        op::INT_ADD_WRAP => to_int32_number(left + right) as f64,
        op::INT_SUB => left - right,
        op::INT_SUB_WRAP => to_int32_number(left - right) as f64,
        op::INT_MUL => left * right,
        op::INT_MUL_WRAP => to_int32_number(left * right) as f64,
        op::INT_REM => left % right,
        op::INT_REM_WRAP => to_int32_number(left % right) as f64,
        op::INT_BIT_AND => (to_int32_number(left) & to_int32_number(right)) as f64,
        op::INT_BIT_OR => (to_int32_number(left) | to_int32_number(right)) as f64,
        op::INT_BIT_XOR => (to_int32_number(left) ^ to_int32_number(right)) as f64,
        op::INT_SHL => (to_int32_number(left) << (to_uint32_number(right) & 0x1F)) as f64,
        op::INT_SHR => (to_int32_number(left) >> (to_uint32_number(right) & 0x1F)) as f64,
        _ => left,
    }
}

fn to_uint32_number(number: f64) -> u32 {
    if (0.0..=4_294_967_295.0).contains(&number) {
        number as u32
    } else {
        crux::convert::to_uint32(number)
    }
}

#[inline(always)]
fn strict_equal_fast(left: Value, right: Value) -> bool {
    if let (Some(left), Some(right)) = (left.as_number(), right.as_number()) {
        left == right
    } else {
        crux::ops::is_strictly_equal(&left, &right)
    }
}

#[inline(always)]
fn numeric_fast_binary_op(operator: BinaryOp, left: Value, right: Value) -> Option<Value> {
    let (Some(a), Some(b)) = (left.as_number(), right.as_number()) else {
        return None;
    };
    let result = match operator {
        BinaryOp::Add => a + b,
        BinaryOp::Sub => a - b,
        BinaryOp::Mul => a * b,
        BinaryOp::Div => a / b,
        BinaryOp::Rem => a % b,
        BinaryOp::Exp => return Some(Value::Number(crate::expr::number_exponentiate(a, b))),
        BinaryOp::LeftShift => (to_int32_number(a) << (to_uint32_number(b) & 0x1F)) as f64,
        BinaryOp::RightShift => (to_int32_number(a) >> (to_uint32_number(b) & 0x1F)) as f64,
        BinaryOp::UnsignedRightShift => {
            (to_uint32_number(a) >> (to_uint32_number(b) & 0x1F)) as f64
        }
        BinaryOp::BitAnd => (to_int32_number(a) & to_int32_number(b)) as f64,
        BinaryOp::BitXor => (to_int32_number(a) ^ to_int32_number(b)) as f64,
        BinaryOp::BitOr => (to_int32_number(a) | to_int32_number(b)) as f64,
        BinaryOp::LessThan => return Some(Value::Boolean(a < b)),
        BinaryOp::GreaterThan => return Some(Value::Boolean(a > b)),
        BinaryOp::LessEqual => return Some(Value::Boolean(a <= b)),
        BinaryOp::GreaterEqual => return Some(Value::Boolean(a >= b)),
        _ => return None,
    };
    Some(Value::Number(result))
}

fn unary(
    agent: &mut crate::agent::Agent,
    registers: &mut [Value],
    dest: usize,
    operand: usize,
    operator: UnaryOp,
) -> Result<(), JsError> {
    let value = crate::expr::eval_unary_value(agent, &operator, registers[operand])?;
    registers[dest] = value;
    Ok(())
}

fn put_property(
    agent: &mut crate::agent::Agent,
    base: Value,
    name: PropertyKey,
    value: Value,
    strict: bool,
) -> Result<(), JsError> {
    let reference = Reference {
        base: ReferenceBase::Value(base),
        name,
        strict,
        this_value: None,
        private_name: None,
    };
    put_value(agent, &reference, value)
}

fn super_get_name_reg(
    agent: &mut crate::agent::Agent,
    registers: &mut [Value],
    dest: usize,
    base_slot: usize,
    atom: crux::AtomId,
) -> Result<(), JsError> {
    let base = registers[base_slot];
    let mut roots = crux::heap::RootScope::new();
    roots.root_value(base);
    let this = crate::context::resolve_this_binding(agent)?;
    roots.root_value(this);
    let value = crate::context::get_property(agent, &base, &crux::lookup(atom), this)?;
    registers[dest] = value;
    Ok(())
}

fn super_get_computed_reg(
    agent: &mut crate::agent::Agent,
    registers: &mut [Value],
    dest: usize,
    base_slot: usize,
    key_slot: usize,
) -> Result<(), JsError> {
    let base = registers[base_slot];
    let key_value = registers[key_slot];
    let mut roots = crux::heap::RootScope::new();
    roots.root_value(base);
    roots.root_value(key_value);
    let key = crate::context::to_property_key(agent, &key_value)?;
    let this = crate::context::resolve_this_binding(agent)?;
    roots.root_value(this);
    let value = crate::context::get_property_key(agent, &base, &key, this)?;
    registers[dest] = value;
    Ok(())
}

fn super_set_name_reg(
    agent: &mut crate::agent::Agent,
    registers: &mut [Value],
    base_slot: usize,
    value_slot: usize,
    atom: crux::AtomId,
    strict: bool,
) -> Result<(), JsError> {
    let base = registers[base_slot];
    let value = registers[value_slot];
    let mut roots = crux::heap::RootScope::new();
    roots.root_value(base);
    roots.root_value(value);
    let this = crate::context::resolve_this_binding(agent)?;
    roots.root_value(this);
    let reference = Reference {
        base: ReferenceBase::Value(base),
        name: PropertyKey::String(atom),
        strict,
        this_value: Some(this),
        private_name: None,
    };
    put_value(agent, &reference, value)
}

fn super_set_computed_reg(
    agent: &mut crate::agent::Agent,
    registers: &mut [Value],
    base_slot: usize,
    key_slot: usize,
    value_slot: usize,
    strict: bool,
) -> Result<(), JsError> {
    let base = registers[base_slot];
    let key_value = registers[key_slot];
    let value = registers[value_slot];
    let mut roots = crux::heap::RootScope::new();
    roots.root_value(base);
    roots.root_value(key_value);
    roots.root_value(value);
    let key = crate::context::to_property_key(agent, &key_value)?;
    let this = crate::context::resolve_this_binding(agent)?;
    roots.root_value(this);
    let reference = Reference {
        base: ReferenceBase::Value(base),
        name: key,
        strict,
        this_value: Some(this),
        private_name: None,
    };
    put_value(agent, &reference, value)
}

#[inline(always)]
fn global_atom_from_chunk(chunk: &Chunk, index: u32) -> Result<crux::AtomId, JsError> {
    chunk
        .global_names
        .get(index as usize)
        .map(|entry| entry.atom)
        .ok_or_else(|| malformed("global name index out of range"))
}

#[inline(always)]
fn global_name_from_chunk(chunk: &Chunk, index: u32) -> Result<Handle<JsString>, JsError> {
    chunk
        .global_names
        .get(index as usize)
        .map(|entry| entry.name)
        .ok_or_else(|| malformed("global name index out of range"))
}

#[inline(always)]
fn member_cell_at(chunk: &Chunk, site: usize) -> Option<MemberCell> {
    chunk.member_cells.get(site).map(std::cell::Cell::get)
}

#[inline(always)]
fn primitive_cell_at(chunk: &Chunk, site: usize) -> Option<PrimitiveCell> {
    chunk.member_primitives.get(site).map(std::cell::Cell::get)
}

#[inline(always)]
fn member_cell_index(object_id: u64, name: crux::AtomId) -> usize {
    (object_id as usize ^ name as usize) & (crate::ir::MEMBER_CELLS - 1)
}

fn env_identity(env: &EnvRef) -> usize {
    env.as_any().addr()
}

#[inline(always)]
fn global_cell_index(atom: crux::AtomId) -> usize {
    atom as usize & (crate::ir::GLOBAL_CELLS - 1)
}

fn clear_global_cell(agent: &crate::agent::Agent, atom: crux::AtomId) {
    let index = global_cell_index(atom);
    if agent.roots.global_value_cells[index].get().name == atom {
        agent.roots.global_value_cells[index].set(crate::jit::GlobalValueCell::empty());
    }
}

fn record_object_global_cell(
    agent: &crate::agent::Agent,
    atom: crux::AtomId,
    object: &Handle<crux::object::JsObject>,
    slot: usize,
    value: Value,
) {
    agent.roots.global_value_cells[global_cell_index(atom)].set(crate::jit::GlobalValueCell {
        name: atom,
        global_id: object.id,
        generation: object.generation.get(),
        slot: u32::try_from(slot).unwrap_or(u32::MAX),
        declarative: 0,
        value,
    });
}

fn record_declarative_global_cell(
    agent: &crate::agent::Agent,
    atom: crux::AtomId,
    object: &Handle<crux::object::JsObject>,
    index: usize,
    value: Value,
) {
    agent.roots.global_value_cells[global_cell_index(atom)].set(crate::jit::GlobalValueCell {
        name: atom,
        global_id: object.id,
        generation: object.generation.get(),
        slot: u32::try_from(index).unwrap_or(u32::MAX),
        declarative: 1,
        value,
    });
}

#[inline(always)]
fn refresh_global_cell_value(
    agent: &crate::agent::Agent,
    atom: crux::AtomId,
    object: &Handle<crux::object::JsObject>,
    value: Value,
) {
    let index = global_cell_index(atom);
    let cell = agent.roots.global_value_cells[index].get();
    if cell.name == atom
        && cell.global_id == object.id
        && cell.generation == object.generation.get()
    {
        agent.roots.global_value_cells[index].set(crate::jit::GlobalValueCell { value, ..cell });
    }
}

fn global_object_slot(
    object: &Handle<crux::object::JsObject>,
    atom: crux::AtomId,
    for_store: bool,
) -> Option<(usize, Value)> {
    if !matches!(object.kind, ObjectKind::Ordinary) {
        return None;
    }
    let key = PropertyKey::String(atom);
    let slot = object.property_slot(&key)?;
    let props = object.properties.borrow();
    let (stored, property) = props.get(slot)?;
    if *stored != key || !property.is_data() {
        return None;
    }
    if for_store && property.writable() != Some(true) {
        return None;
    }
    Some((slot, property.value()?))
}

fn update_global_cell(
    agent: &crate::agent::Agent,
    cell_env: Option<EnvRef>,
    atom: crux::AtomId,
    name: &JsString,
    reference: &Reference,
    for_store: bool,
) {
    let Some(cell_env) = cell_env else {
        clear_global_cell(agent, atom);
        return;
    };
    let EnvRecord::Global(global_env) = &*cell_env else {
        clear_global_cell(agent, atom);
        return;
    };
    if let ReferenceBase::Environment(resolved) = &reference.base
        && env_identity(resolved) == env_identity(&cell_env)
    {
        if let Some(index) = global_env.declarative.index_of(name) {
            let value = {
                let bindings = global_env.declarative.bindings.borrow();
                bindings.get(index).and_then(|(stored_name, binding)| {
                    (*stored_name == *name && binding.indirect.is_none())
                        .then_some(binding.value)
                        .flatten()
                })
            };
            if let Some(value) = value {
                record_declarative_global_cell(agent, atom, &global_env.object, index, value);
                return;
            }
        } else if let Some((slot, value)) = global_object_slot(&global_env.object, atom, for_store)
        {
            record_object_global_cell(agent, atom, &global_env.object, slot, value);
            return;
        }
    }
    clear_global_cell(agent, atom);
}

#[derive(Clone, Copy)]
struct GlobalCells {
    /// The frame entry environment the cached paths were computed from. Cached
    /// global cells and binding paths are only valid while the current
    /// environment is still this record; a class environment temporarily
    /// replaces it and could shadow a name.
    entry: Option<EnvRef>,
    env: Option<EnvRef>,
    unshadowed: u64,
}

impl GlobalCells {
    const NONE: Self = Self {
        entry: None,
        env: None,
        unshadowed: 0,
    };

    #[inline(always)]
    fn at_entry(&self, current_env: EnvRef) -> bool {
        self.entry.is_some_and(|entry| entry.ptr_eq(current_env))
    }

    #[inline(always)]
    fn env_for(&self, name_index: u32, current_env: EnvRef) -> Option<EnvRef> {
        let env = self.env?;
        if !self.at_entry(current_env) {
            return None;
        }
        (name_index < 64 && (self.unshadowed >> name_index) & 1 != 0).then_some(env)
    }
}

fn global_cells_for_frame(env: EnvRef, chunk: &Chunk) -> GlobalCells {
    let names = &chunk.global_names;
    if chunk.dynamic_env || names.is_empty() || names.len() > 64 {
        return GlobalCells::NONE;
    }
    let entry = Some(env);
    let mut unshadowed = if names.len() == 64 {
        u64::MAX
    } else {
        (1u64 << names.len()) - 1
    };
    for index in 0..names.len() {
        if chunk
            .binding_cells
            .get(index)
            .is_some_and(|cell| cell.get().is_env())
        {
            unshadowed &= !(1u64 << index);
        }
    }
    if unshadowed == 0 {
        return GlobalCells {
            entry,
            env: None,
            unshadowed: 0,
        };
    }
    let mut current = env;
    let mut hops: u16 = 0;
    loop {
        match &*current {
            EnvRecord::Global(_) => {
                return if unshadowed != 0 {
                    GlobalCells {
                        entry,
                        env: Some(current),
                        unshadowed,
                    }
                } else {
                    GlobalCells {
                        entry,
                        env: None,
                        unshadowed: 0,
                    }
                };
            }
            EnvRecord::Object(_) => {
                return GlobalCells {
                    entry,
                    env: None,
                    unshadowed: 0,
                };
            }
            EnvRecord::Declarative(declarative) => {
                for (index, entry) in names.iter().enumerate() {
                    if (unshadowed >> index) & 1 == 0 {
                        continue;
                    }
                    if let Some(slot) = declarative.plain_slot_index(&entry.name) {
                        unshadowed &= !(1u64 << index);
                        cache_binding_path(chunk, index, hops, slot);
                    }
                }
            }
            EnvRecord::Function(function) => {
                for (index, entry) in names.iter().enumerate() {
                    if (unshadowed >> index) & 1 == 0 {
                        continue;
                    }
                    if let Some(slot) = function.declarative.plain_slot_index(&entry.name) {
                        unshadowed &= !(1u64 << index);
                        cache_binding_path(chunk, index, hops, slot);
                    }
                }
            }
            EnvRecord::Module(module) => {
                for (index, entry) in names.iter().enumerate() {
                    if (unshadowed >> index) & 1 != 0 && module.declarative.has_binding(&entry.name)
                    {
                        unshadowed &= !(1u64 << index);
                    }
                }
            }
        }
        if unshadowed == 0 {
            return GlobalCells {
                entry,
                env: None,
                unshadowed: 0,
            };
        }
        let Some(outer) = current.outer() else {
            return GlobalCells {
                entry,
                env: None,
                unshadowed: 0,
            };
        };
        hops = hops.saturating_add(1);
        current = outer;
    }
}

fn cache_binding_path(chunk: &Chunk, index: usize, hops: u16, slot: usize) {
    let (Ok(hops), Ok(slot)) = (u8::try_from(hops), u16::try_from(slot)) else {
        return;
    };
    if let Some(cell) = chunk.binding_cells.get(index) {
        cell.set(BindingCell::new(hops, slot));
    }
}

fn env_binding_record(env: EnvRef, binding: BindingCell) -> Option<EnvRef> {
    let mut current = env;
    for _ in 0..binding.hops() {
        current = current.outer()?;
    }
    Some(current)
}

#[inline(always)]
fn env_binding_read(env: EnvRef, binding: BindingCell) -> Option<Value> {
    let record = env_binding_record(env, binding)?;
    let slot = binding.slot() as usize;
    match &*record {
        EnvRecord::Declarative(declarative) => declarative.slot_value(slot),
        EnvRecord::Function(function) => function.declarative.slot_value(slot),
        _ => None,
    }
}

#[inline(always)]
fn env_binding_store(
    env: EnvRef,
    binding: BindingCell,
    name: &JsString,
    value: Value,
    strict: bool,
) -> Option<Result<Option<Value>, JsError>> {
    let record = env_binding_record(env, binding)?;
    match &*record {
        EnvRecord::Declarative(_) | EnvRecord::Function(_) => {
            Some(record.set_value_at(binding.slot() as usize, name, value, strict))
        }
        _ => None,
    }
}

#[inline(always)]
fn global_cell_load(
    agent: &crate::agent::Agent,
    cell_env: Option<EnvRef>,
    atom: crux::AtomId,
) -> Option<Value> {
    let cell = agent.roots.global_value_cells[global_cell_index(atom)].get();
    if cell.name != atom {
        return None;
    }
    let cell_env = cell_env?;
    let EnvRecord::Global(global_env) = &*cell_env else {
        return None;
    };
    let object = &global_env.object;
    if cell.global_id != object.id || cell.generation != object.generation.get() {
        return None;
    }
    Some(cell.value)
}

fn global_cell_store(
    agent: &crate::agent::Agent,
    cell_env: Option<EnvRef>,
    atom: crux::AtomId,
    value: Value,
    strict: bool,
) -> Result<bool, JsError> {
    let index = global_cell_index(atom);
    let cell = agent.roots.global_value_cells[index].get();
    if cell.name != atom {
        return Ok(false);
    }
    let Some(cell_env) = cell_env else {
        return Ok(false);
    };
    let EnvRecord::Global(global_env) = &*cell_env else {
        return Ok(false);
    };
    let object = &global_env.object;
    if cell.global_id != object.id || cell.generation != object.generation.get() {
        return Ok(false);
    }
    if cell.declarative != 0 {
        let name = crux::lookup(atom);
        let Some(stored) = cell_env.set_value_at(cell.slot as usize, &name, value, strict)? else {
            return Ok(false);
        };
        refresh_global_cell_value(agent, atom, object, stored);
        return Ok(true);
    }
    let slot = cell.slot as usize;
    let key = PropertyKey::String(atom);
    let direct = !object.props_deferred.get() && object.map.get().is_none_or(|map| map.is_empty());
    if direct {
        let written = {
            let mut props = object.properties.borrow_mut();
            if let Some((stored, property)) = props.get_mut(slot)
                && *stored == key
                && let PropertyKind::Data {
                    value: slot,
                    writable,
                } = &mut property.kind
                && *writable
            {
                crux::heap::write_barrier(&**object, value);
                *slot = value;
                true
            } else {
                false
            }
        };
        if !written {
            return Ok(false);
        }
    } else if !object.write_data_property_slot(&key, slot, value, None) {
        return Ok(false);
    }
    agent.roots.global_value_cells[index].set(crate::jit::GlobalValueCell { value, ..cell });
    let member_index = member_cell_index(object.id, atom);
    agent.roots.member_value_cells[member_index].set(crate::ir::MemberValueCell {
        id: object.id,
        name: atom,
        generation: object.generation.get(),
        value,
    });
    Ok(true)
}

#[cold]
#[inline(never)]
fn script_flush_pairs(
    agent: &mut crate::agent::Agent,
    chunk: &Chunk,
    env: EnvRef,
    global_cells: GlobalCells,
    registers: &mut [Value],
    pairs: &[ScriptSlotPair],
    strict: bool,
) -> Result<(), JsError> {
    for pair in pairs {
        store_global_reg(
            agent,
            chunk,
            env,
            global_cells,
            registers,
            pair.slot as usize,
            pair.name_index,
            strict,
        )?;
    }
    Ok(())
}

#[cold]
#[inline(never)]
fn script_reload_slots(
    agent: &mut crate::agent::Agent,
    chunk: &Chunk,
    env: EnvRef,
    global_cells: GlobalCells,
    registers: &mut [Value],
    strict: bool,
) -> Result<(), JsError> {
    for pair in &chunk.script_slots {
        load_global_reg(
            agent,
            chunk,
            env,
            global_cells,
            registers,
            pair.slot as usize,
            pair.name_index,
            strict,
        )?;
    }
    Ok(())
}

#[inline(always)]
#[allow(clippy::too_many_arguments)]
fn load_global_reg(
    agent: &mut crate::agent::Agent,
    chunk: &Chunk,
    env: EnvRef,
    global_cells: GlobalCells,
    registers: &mut [Value],
    dest: usize,
    name_index: u32,
    strict: bool,
) -> Result<(), JsError> {
    let binding = if chunk.dynamic_env || !global_cells.at_entry(env) {
        None
    } else {
        chunk
            .binding_cells
            .get(name_index as usize)
            .map(|cell| cell.get())
            .filter(|cell| cell.is_env())
    };
    if let Some(binding) = binding {
        if let Some(value) = env_binding_read(env, binding) {
            registers[dest] = value;
            return Ok(());
        }
        let atom = global_atom_from_chunk(chunk, name_index)?;
        let name = global_name_from_chunk(chunk, name_index)?;
        let value = load_global_slow(agent, env, None, atom, name, strict)?;
        registers[dest] = value;
        return Ok(());
    }
    let atom = global_atom_from_chunk(chunk, name_index)?;
    let cell_env = global_cells.env_for(name_index, env);
    if let Some(value) = global_cell_load(agent, cell_env, atom) {
        registers[dest] = value;
        return Ok(());
    }
    let name = global_name_from_chunk(chunk, name_index)?;
    let value = load_global_slow(agent, env, cell_env, atom, name, strict)?;
    registers[dest] = value;
    Ok(())
}

#[cold]
#[inline(never)]
fn load_global_slow(
    agent: &mut crate::agent::Agent,
    env: EnvRef,
    cell_env: Option<EnvRef>,
    atom: crux::AtomId,
    name: Handle<JsString>,
    strict: bool,
) -> Result<Value, JsError> {
    if cell_env.is_none() && !matches!(&*env, EnvRecord::Global(_)) {
        let mut current = Some(env);
        while let Some(record) = current {
            match record.has_binding(&name) {
                Ok(true) => {
                    let value = match record.get_binding_value(&name, strict) {
                        Ok(value) => value,
                        Err(error) => {
                            clear_global_cell(agent, atom);
                            return Err(error);
                        }
                    };
                    clear_global_cell(agent, atom);
                    return Ok(value);
                }
                Ok(false) => current = record.outer(),
                Err(_) => break,
            }
        }
    }
    let resolved = resolve_binding_from(env, &name, strict).and_then(|reference| {
        let value = get_value(agent, &reference)?;
        Ok((value, reference))
    });
    match resolved {
        Ok((value, reference)) => {
            update_global_cell(agent, cell_env, atom, &name, &reference, false);
            Ok(value)
        }
        Err(error) => {
            clear_global_cell(agent, atom);
            Err(error)
        }
    }
}

#[inline(always)]
#[allow(clippy::too_many_arguments)]
fn store_global_reg(
    agent: &mut crate::agent::Agent,
    chunk: &Chunk,
    env: EnvRef,
    global_cells: GlobalCells,
    registers: &mut [Value],
    source: usize,
    name_index: u32,
    strict: bool,
) -> Result<(), JsError> {
    let value = registers[source];
    let binding = if chunk.dynamic_env || !global_cells.at_entry(env) {
        None
    } else {
        chunk
            .binding_cells
            .get(name_index as usize)
            .map(|cell| cell.get())
            .filter(|cell| cell.is_env())
    };
    if let Some(binding) = binding {
        let name = global_name_from_chunk(chunk, name_index)?;
        if let Some(result) = env_binding_store(env, binding, &name, value, strict) {
            if let Err(error) = result {
                let atom = global_atom_from_chunk(chunk, name_index)?;
                clear_global_cell(agent, atom);
                return Err(error);
            }
            return Ok(());
        }
        let atom = global_atom_from_chunk(chunk, name_index)?;
        return store_global_slow(agent, env, atom, name, value, strict);
    }
    let atom = global_atom_from_chunk(chunk, name_index)?;
    match global_cell_store(
        agent,
        global_cells.env_for(name_index, env),
        atom,
        value,
        strict,
    ) {
        Ok(true) => Ok(()),
        Ok(false) => {
            let name = global_name_from_chunk(chunk, name_index)?;
            store_global_slow(agent, env, atom, name, value, strict)
        }
        Err(error) => {
            clear_global_cell(agent, atom);
            Err(error)
        }
    }
}

#[inline(never)]
#[allow(clippy::too_many_arguments)]
fn super_add_nested_masked_index(
    agent: &mut crate::agent::Agent,
    chunk: &Chunk,
    env: EnvRef,
    global_cells: GlobalCells,
    registers: &mut [Value],
    insn: &super::bytecode::SuperInsn,
    strict: bool,
) -> Result<(), JsError> {
    let s = &insn.steps;
    super_load_step(agent, chunk, env, global_cells, registers, &s[0], strict)?;
    super_load_step(agent, chunk, env, global_cells, registers, &s[1], strict)?;
    super_load_step(agent, chunk, env, global_cells, registers, &s[2], strict)?;
    super_load_step(agent, chunk, env, global_cells, registers, &s[3], strict)?;
    load_imm_reg(registers, s[4].a as usize, s[4].imm);
    fast_binary_reg(
        agent,
        registers,
        s[5].a as usize,
        s[5].b as usize,
        s[5].c as usize,
        BinaryOp::BitAnd,
    )?;
    get_indexed_property_reg(
        agent,
        registers,
        s[6].a as usize,
        s[6].b as usize,
        s[6].c as usize,
    )?;
    get_indexed_property_reg(
        agent,
        registers,
        s[7].a as usize,
        s[7].b as usize,
        s[7].c as usize,
    )?;
    fast_binary_reg(
        agent,
        registers,
        s[8].a as usize,
        s[8].b as usize,
        s[8].c as usize,
        BinaryOp::Add,
    )?;
    Ok(())
}

#[inline(always)]
fn super_load_step(
    agent: &mut crate::agent::Agent,
    chunk: &Chunk,
    env: EnvRef,
    global_cells: GlobalCells,
    registers: &mut [Value],
    step: &SuperStep,
    strict: bool,
) -> Result<(), JsError> {
    if step.opcode == op::LOAD_LOCAL {
        move_reg(registers, step.a as usize, step.b as usize);
        Ok(())
    } else {
        load_global_reg(
            agent,
            chunk,
            env,
            global_cells,
            registers,
            step.a as usize,
            step.imm,
            strict,
        )
    }
}

#[inline(always)]
fn super_store_step(
    agent: &mut crate::agent::Agent,
    chunk: &Chunk,
    env: EnvRef,
    global_cells: GlobalCells,
    registers: &mut [Value],
    step: &SuperStep,
    strict: bool,
) -> Result<(), JsError> {
    if step.opcode == op::STORE_LOCAL {
        move_reg(registers, step.a as usize, step.b as usize);
        Ok(())
    } else {
        store_global_reg(
            agent,
            chunk,
            env,
            global_cells,
            registers,
            step.a as usize,
            step.imm,
            strict,
        )
    }
}

#[cold]
#[inline(never)]
fn store_global_slow(
    agent: &mut crate::agent::Agent,
    env: EnvRef,
    atom: crux::AtomId,
    name: Handle<JsString>,
    value: Value,
    strict: bool,
) -> Result<(), JsError> {
    match resolve_binding_from(env, &name, strict) {
        Ok(reference) => {
            put_value(agent, &reference, value)?;
            clear_global_cell(agent, atom);
            Ok(())
        }
        Err(error) => {
            clear_global_cell(agent, atom);
            Err(error)
        }
    }
}

#[inline(always)]
fn primitive_kind(value: Value) -> u8 {
    if value.is_number() {
        return PRIMITIVE_NUMBER;
    }
    if value.is_string() {
        return PRIMITIVE_STRING;
    }
    match value.kind() {
        ValueKind::Boolean(_) => PRIMITIVE_BOOLEAN,
        ValueKind::BigInt(_) => PRIMITIVE_BIGINT,
        ValueKind::Symbol(_) => PRIMITIVE_SYMBOL,
        _ => PRIMITIVE_NONE,
    }
}

fn primitive_prototype_value(
    agent: &crate::agent::Agent,
    kind: u8,
) -> Result<Option<Value>, JsError> {
    let realm = agent.current_realm()?;
    Ok(match kind {
        PRIMITIVE_STRING => realm.intrinsics.string_prototype(),
        PRIMITIVE_NUMBER => realm.intrinsics.primitive_prototype("%Number.prototype%"),
        PRIMITIVE_BOOLEAN => realm.intrinsics.primitive_prototype("%Boolean.prototype%"),
        PRIMITIVE_BIGINT => realm.intrinsics.primitive_prototype("%BigInt.prototype%"),
        PRIMITIVE_SYMBOL => realm.intrinsics.primitive_prototype("%Symbol.prototype%"),
        _ => None,
    })
}

fn is_string_virtual_key(atom: crux::AtomId) -> bool {
    atom == crux::string::length_atom()
        || crux::object::array_index_of(&PropertyKey::String(atom)).is_some()
}

fn get_primitive_member_value(
    agent: &mut crate::agent::Agent,
    receiver: Value,
    key: &PropertyKey,
) -> Result<Value, JsError> {
    let kind = primitive_kind(receiver);
    if kind == PRIMITIVE_NONE {
        return crate::context::get_property_key(agent, &receiver, key, receiver);
    }
    if kind == PRIMITIVE_STRING
        && let ValueKind::String(string) = receiver.kind()
        && let PropertyKey::String(atom) = key
    {
        if *atom == crux::string::length_atom() {
            return Ok(Value::Number(string.len() as f64));
        }
        if let Some(index) = crux::object::array_index_of(key)
            && index < string.len() as u64
            && let Some(unit) = string.as_slice().get(index as usize)
        {
            return Ok(Value::String(Handle::new(JsString::from_utf16(&[*unit]))));
        }
    }
    let Some(proto_value) = primitive_prototype_value(agent, kind)? else {
        return crate::context::get_property_key(agent, &receiver, key, receiver);
    };
    match crate::context::as_object(&proto_value) {
        Some(proto) => {
            crate::context::get_property_key(agent, &Value::Object(proto), key, receiver)
        }
        None => crate::context::get_property_key(agent, &receiver, key, receiver),
    }
}

#[inline(always)]
fn try_read_primitive_property(
    cell: PrimitiveCell,
    name: crux::AtomId,
    registers: &mut [Value],
    a: usize,
    base_value: Value,
) -> bool {
    if base_value.is_string()
        && name == crux::string::length_atom()
        && let Some(string) = base_value.as_string()
    {
        registers[a] = Value::Number(string.len() as f64);
        return true;
    }
    let kind = primitive_kind(base_value);
    if kind == PRIMITIVE_NONE || cell.primitive != kind {
        return false;
    }
    let Some(proto) = cell.proto else {
        return false;
    };
    if proto.generation() != cell.proto_generation {
        return false;
    }
    let key = PropertyKey::String(name);
    let props = proto.properties.borrow();
    let Some((stored, property)) = props.get(cell.slot) else {
        return false;
    };
    if *stored != key {
        return false;
    }
    let PropertyKind::Data { value, .. } = &property.kind else {
        return false;
    };
    registers[a] = *value;
    true
}

#[inline(always)]
fn member_read_object(base_value: Value) -> Option<Handle<crux::object::JsObject>> {
    match base_value.kind() {
        ValueKind::Object(object) => Some(object),
        ValueKind::Function(function) => {
            if matches!(
                function.object.kind,
                ObjectKind::Ordinary | ObjectKind::Array(_)
            ) {
                Some(function.object_handle())
            } else {
                None
            }
        }
        _ => None,
    }
}

#[inline(always)]
fn try_read_object_property(
    agent: &mut crate::agent::Agent,
    chunk: &Chunk,
    base_value: Value,
    site: usize,
    name: crux::AtomId,
) -> Option<Value> {
    let object = member_read_object(base_value)?;
    let object_id = object.id;
    let generation = object.generation();
    let read_index = member_cell_index(object_id, name);
    let warm = agent.roots.member_value_cells[read_index].get();
    if warm.id == object_id && warm.name == name && warm.generation == generation {
        return Some(warm.value);
    }
    if let Some(cell) = member_cell_at(chunk, site)
        && cell.map_id != 0
        && cell.slot < INLINE_FIELDS
        && object.map.get().is_some_and(|map| map.id() == cell.map_id)
        && let Some(field) = object.in_fields.get(cell.slot)
    {
        let value = field.get();
        if !value.is_uninitialized() {
            agent.roots.member_value_cells[read_index].set(crate::ir::MemberValueCell {
                id: object_id,
                name,
                generation,
                value,
            });
            return Some(value);
        }
    }
    if let Some(value) = crate::ir::Vm::member_chain_get(agent, &base_value, name) {
        return Some(value);
    }
    try_read_object_property_slow(
        agent, chunk, object, site, name, read_index, object_id, generation,
    )
}

#[cold]
#[inline(never)]
#[allow(clippy::too_many_arguments)]
fn try_read_object_property_slow(
    agent: &mut crate::agent::Agent,
    chunk: &Chunk,
    object: Handle<crux::object::JsObject>,
    site: usize,
    name: crux::AtomId,
    read_index: usize,
    object_id: u64,
    generation: u32,
) -> Option<Value> {
    if name == crux::string::length_atom()
        && let ObjectKind::Array(slots) = &object.kind
        && slots.dense.get()
    {
        return Some(Value::Number(slots.length.get()));
    }
    let mut value = None;
    if let Some(cell) = member_cell_at(chunk, site)
        && cell.map_id != 0
        && object.map.get().is_some_and(|map| map.id() == cell.map_id)
    {
        let slot_valid = if cell.slot < INLINE_FIELDS {
            true
        } else {
            let key = PropertyKey::String(name);
            let props = object.properties.borrow();
            props.get(cell.slot).is_some_and(|(stored, property)| {
                *stored == key && matches!(property.kind, PropertyKind::Data { .. })
            })
        };
        if slot_valid {
            value = read_member_slot(&object, cell.slot);
        }
    }
    if value.is_none() && matches!(object.kind, ObjectKind::Ordinary) {
        let key = PropertyKey::String(name);
        if let Some(map) = object.map.get()
            && let Some(ordinal) = map.find(&key)
            && let Some((stored_key, slot, _)) = map.descriptor_at(ordinal)
            && stored_key == key
            && let Some(found) = read_member_slot(&object, slot)
        {
            if let Some(cell) = chunk.member_cells.get(site) {
                cell.set(MemberCell {
                    map_id: map.id(),
                    slot,
                });
            }
            value = Some(found);
        }
        // Builtin objects (Math, Object, prototypes) outgrow the map's
        // in-field descriptors and keep their later keys only in the
        // property vector; cache those by vector slot with a key check on
        // reuse. Never materialize a vector-free object here.
        if value.is_none()
            && !object.props_deferred.get()
            && let Some(slot) = object.property_slot(&key)
        {
            let found = {
                let props = object.properties.borrow();
                match props.get(slot) {
                    Some((stored, property)) if *stored == key => match &property.kind {
                        PropertyKind::Data { value, .. } => Some(*value),
                        _ => None,
                    },
                    _ => None,
                }
            };
            if let Some(found) = found {
                value = Some(found);
            }
        }
    }
    let value = value?;
    agent.roots.member_value_cells[read_index].set(crate::ir::MemberValueCell {
        id: object_id,
        name,
        generation,
        value,
    });
    Some(value)
}

#[inline(always)]
fn try_read_named_property(
    agent: &mut crate::agent::Agent,
    chunk: &Chunk,
    registers: &mut [Value],
    a: usize,
    b: usize,
    c: usize,
    name: crux::AtomId,
) -> bool {
    let base_value = registers[b];
    if let Some(value) = try_read_object_property(agent, chunk, base_value, c, name) {
        registers[a] = value;
        return true;
    }
    if member_read_object(base_value).is_some() {
        return false;
    }
    let Some(primitive) = primitive_cell_at(chunk, c) else {
        return false;
    };
    try_read_primitive_property(primitive, name, registers, a, base_value)
}

#[inline(always)]
fn get_named_property_reg(
    agent: &mut crate::agent::Agent,
    chunk: &Chunk,
    registers: &mut [Value],
    a: usize,
    b: usize,
    c: usize,
    name_index: u32,
) -> Result<(), JsError> {
    let name = name_index;
    if try_read_named_property(agent, chunk, registers, a, b, c, name) {
        return Ok(());
    }
    get_named_property_slow(agent, chunk, registers, a, b, c, name)
}

#[cold]
#[inline(never)]
fn get_named_property_slow(
    agent: &mut crate::agent::Agent,
    chunk: &Chunk,
    registers: &mut [Value],
    a: usize,
    b: usize,
    c: usize,
    name: crux::AtomId,
) -> Result<(), JsError> {
    let base_value = registers[b];
    let key = PropertyKey::String(name);
    let value = if primitive_kind(base_value) != PRIMITIVE_NONE {
        get_primitive_member_value(agent, base_value, &key)?
    } else {
        crate::context::get_property_key(agent, &base_value, &key, base_value)?
    };
    registers[a] = value;
    update_member_cell(agent, chunk, c, &base_value, name, false);
    crate::ir::Vm::resolve_chain_cell(agent, &base_value, name);
    Ok(())
}

#[inline(always)]
#[allow(clippy::too_many_arguments)]
fn set_named_property_reg(
    agent: &mut crate::agent::Agent,
    chunk: &Chunk,
    registers: &mut [Value],
    a: usize,
    b: usize,
    c: usize,
    name_index: u32,
    strict: bool,
) -> Result<(), JsError> {
    let base_value = registers[a];
    let stored_value = registers[b];
    if let Some(cell) = member_cell_at(chunk, c)
        && cell.map_id != 0
        && let Some(object) = base_value.as_object()
        && matches!(object.kind, ObjectKind::Ordinary)
        && object.map.get().is_some_and(|map| map.id() == cell.map_id)
    {
        if write_member_slot(&object, cell.slot, stored_value) {
            crate::ir::Vm::note_in_place_member_store(agent, &object, name_index, stored_value);
            return Ok(());
        }
        if object.props_deferred.get()
            && let Some(field) = object.in_fields.get(cell.slot)
            && field.get().is_uninitialized()
            && crate::ir::Vm::deferred_fill_store(
                agent,
                &object,
                name_index,
                cell.slot,
                stored_value,
            )
        {
            return Ok(());
        }
    }
    set_named_property_slow(
        agent,
        chunk,
        c,
        name_index,
        strict,
        base_value,
        stored_value,
    )
}

#[cold]
#[inline(never)]
fn set_named_property_slow(
    agent: &mut crate::agent::Agent,
    chunk: &Chunk,
    site: usize,
    name_index: u32,
    strict: bool,
    base_value: Value,
    stored_value: Value,
) -> Result<(), JsError> {
    if crate::ir::Vm::fresh_store_atom(agent, &base_value, name_index, stored_value)? {
        update_member_cell(agent, chunk, site, &base_value, name_index, true);
        return Ok(());
    }
    let key = PropertyKey::String(name_index);
    put_property(agent, base_value, key, stored_value, strict)?;
    update_member_cell(agent, chunk, site, &base_value, name_index, true);
    Ok(())
}

fn get_private_reg(
    agent: &mut crate::agent::Agent,
    registers: &mut [Value],
    a: usize,
    b: usize,
    atom: crux::AtomId,
) -> Result<(), JsError> {
    let object = registers[b];
    let mut roots = crux::heap::RootScope::new();
    roots.root_value(object);
    let name_id = crate::context::resolve_private_name(agent, atom)?.id;
    registers[a] = crate::context::private_get(agent, &object, name_id)?;
    Ok(())
}

fn set_private_reg(
    agent: &mut crate::agent::Agent,
    registers: &mut [Value],
    a: usize,
    b: usize,
    atom: crux::AtomId,
) -> Result<(), JsError> {
    let object = registers[a];
    let value = registers[b];
    // `private_set` can run an accessor's setter (user code, allocating), so
    // the operand copies are Rust locals for its duration.
    let mut roots = crux::heap::RootScope::new();
    roots.root_value(object);
    roots.root_value(value);
    let name_id = crate::context::resolve_private_name(agent, atom)?.id;
    crate::context::private_set(agent, &object, name_id, value)
}

fn private_in_reg(
    agent: &mut crate::agent::Agent,
    registers: &mut [Value],
    a: usize,
    b: usize,
    atom: crux::AtomId,
) -> Result<(), JsError> {
    let object = registers[b];
    if !matches!(object.kind(), ValueKind::Object(_) | ValueKind::Function(_)) {
        return Err(JsError::new(
            ErrorKind::TypeError,
            "Cannot use 'in' operator to search for a property in a non-object".into(),
        ));
    }
    let name_id = crate::context::resolve_private_name(agent, atom)?.id;
    registers[a] = Value::Boolean(crate::context::private_in(&object, name_id)?);
    Ok(())
}

#[inline(always)]
fn get_indexed_property_reg(
    agent: &mut crate::agent::Agent,
    registers: &mut [Value],
    a: usize,
    b: usize,
    c: usize,
) -> Result<(), JsError> {
    let base_value = registers[b];
    let index = registers[c];
    if let Some(number) = index.as_number()
        && number.fract() == 0.0
        && (0.0..4294967295.0).contains(&number)
    {
        let numeric = number as u64;
        if let Some(object) = base_value.as_object() {
            match &object.kind {
                ObjectKind::Array(_) => {
                    if let Some(value) = dense_index_load(base_value, index) {
                        registers[a] = value;
                        return Ok(());
                    }
                    if let Some(value) =
                        crate::ir::Vm::array_element_get(agent, &base_value, numeric)
                    {
                        registers[a] = value;
                        return Ok(());
                    }
                }
                ObjectKind::IntegerIndexed(slots) => {
                    registers[a] = object.typed_array_element_get(slots, numeric)?;
                    return Ok(());
                }
                _ => {}
            }
        } else if let ValueKind::String(s) = base_value.kind()
            && let Some(unit) = s.as_slice().get(numeric as usize)
        {
            registers[a] = Value::String(Handle::new(JsString::from_utf16(&[*unit])));
            return Ok(());
        }
    }
    if index.is_string() {
        let key_index = crate::ir::computed_read_cell_index(index.bits());
        if let Some(cell) = agent.roots.computed_read_cells.get(key_index) {
            let cached = cell.get();
            if cached.key.bits() == index.bits() {
                if base_value.is_string()
                    && cached.atom == crux::string::length_atom()
                    && let Some(string) = base_value.as_string()
                {
                    registers[a] = Value::Number(string.len() as f64);
                    return Ok(());
                }
                if matches!(
                    base_value.kind(),
                    ValueKind::Object(_) | ValueKind::Function(_)
                ) && let Some(value) =
                    crate::ir::Vm::member_cell_get(agent, &base_value, cached.atom)
                {
                    registers[a] = value;
                    return Ok(());
                }
            }
        }
    }
    get_indexed_property_slow(agent, registers, a, base_value, index)
}

#[cold]
#[inline(never)]
fn get_indexed_property_slow(
    agent: &mut crate::agent::Agent,
    registers: &mut [Value],
    dest: usize,
    base_value: Value,
    index: Value,
) -> Result<(), JsError> {
    if matches!(base_value.kind(), ValueKind::Null | ValueKind::Undefined) {
        return Err(JsError::new(
            ErrorKind::TypeError,
            "Cannot read properties of null".into(),
        ));
    }
    let key = index_key(agent, index)?;
    let value = match (&key, base_value.kind()) {
        (PropertyKey::String(atom), ValueKind::Object(_) | ValueKind::Function(_)) => {
            match crate::ir::Vm::member_cell_get(agent, &base_value, *atom) {
                Some(value) => value,
                None => {
                    let value =
                        crate::context::get_property_key(agent, &base_value, &key, base_value)?;
                    crate::ir::Vm::resolve_member_cell(agent, &base_value, *atom);
                    value
                }
            }
        }
        _ => crate::context::get_property_key(agent, &base_value, &key, base_value)?,
    };
    registers[dest] = value;
    Ok(())
}

#[inline(always)]
fn set_indexed_property_reg(
    agent: &mut crate::agent::Agent,
    registers: &mut [Value],
    a: usize,
    b: usize,
    c: usize,
    strict: bool,
) -> Result<(), JsError> {
    let base_value = registers[a];
    let index = registers[b];
    let stored = registers[c];
    if let Some(number) = index.as_number()
        && number.fract() == 0.0
        && (0.0..4294967295.0).contains(&number)
        && let Some(object) = base_value.as_object()
    {
        let numeric = number as u64;
        match &object.kind {
            ObjectKind::Array(_) => {
                if dense_index_store(base_value, index, stored)
                    || object.array_element_write(numeric, stored)?.is_some()
                {
                    return Ok(());
                }
            }
            ObjectKind::IntegerIndexed(slots)
                if object.typed_array_element_set(slots, numeric, stored)? =>
            {
                return Ok(());
            }
            _ => {}
        }
    }
    if index.is_string() {
        let key_index = crate::ir::computed_read_cell_index(index.bits());
        if let Some(cell) = agent.roots.computed_read_cells.get(key_index) {
            let cached = cell.get();
            if cached.key.bits() == index.bits()
                && crate::ir::Vm::fresh_store_atom(agent, &base_value, cached.atom, stored)?
            {
                return Ok(());
            }
        }
    }
    set_indexed_property_slow(agent, base_value, index, stored, strict)
}

#[cold]
#[inline(never)]
fn set_indexed_property_slow(
    agent: &mut crate::agent::Agent,
    base_value: Value,
    index: Value,
    stored: Value,
    strict: bool,
) -> Result<(), JsError> {
    if matches!(base_value.kind(), ValueKind::Null | ValueKind::Undefined) {
        return Err(JsError::new(
            ErrorKind::TypeError,
            "Cannot set properties of null".into(),
        ));
    }
    let key = index_key(agent, index)?;
    if let PropertyKey::String(atom) = key
        && crate::ir::Vm::fresh_store_atom(agent, &base_value, atom, stored)?
    {
        return Ok(());
    }
    put_property(agent, base_value, key, stored, strict)
}

fn dense_index_of(index: Value, length: f64) -> Option<usize> {
    let number = index.as_number()?;
    if number < 0.0
        || !number.is_finite()
        || number.fract() != 0.0
        || number >= length
        || number > u32::MAX as f64
    {
        return None;
    }
    Some(number as usize)
}

fn dense_index_load(base: Value, index: Value) -> Option<Value> {
    let object = base.as_object()?;
    let ObjectKind::Array(slots) = &object.kind else {
        return None;
    };
    if !slots.dense.get() {
        return None;
    }
    let slot = dense_index_of(index, slots.length.get())?;
    let elements = slots.elements();
    let value = *elements.get(slot)?;
    (!value.is_hole()).then_some(value)
}

fn dense_int_load(
    registers: &[Value],
    ints: &[f64],
    receiver: usize,
    key: usize,
) -> Result<Option<f64>, JsError> {
    let Some(base) = registers.get(receiver).copied() else {
        return Ok(None);
    };
    let Some(index) = ints.get(key).copied() else {
        return Ok(None);
    };
    if index >= 0.0
        && index.fract() == 0.0
        && let Some(value) = dense_index_load(base, Value::Number(index))
    {
        return Ok(value.as_number());
    }
    let Some(object) = base.as_object() else {
        return Ok(None);
    };
    let ObjectKind::IntegerIndexed(slots) = &object.kind else {
        return Ok(None);
    };
    if !(0.0..=4_294_967_295.0).contains(&index)
        || index.fract() != 0.0
        || matches!(
            slots.element_type,
            crux::typed_array::ElementType::BigInt64 | crux::typed_array::ElementType::BigUint64
        )
    {
        return Ok(None);
    }
    let value = object.typed_array_element_get(slots, index as u64)?;
    Ok(value.as_number())
}

fn dense_index_store(base: Value, index: Value, value: Value) -> bool {
    let Some(object) = base.as_object() else {
        return false;
    };
    let ObjectKind::Array(slots) = &object.kind else {
        return false;
    };
    if !slots.dense.get() {
        return false;
    }
    let Some(slot) = dense_index_of(index, slots.length.get()) else {
        return false;
    };
    let mut elements = slots.elements_mut();
    let Some(current) = elements.get(slot) else {
        return false;
    };
    if current.is_hole() {
        return false;
    }
    crux::heap::write_barrier_element(&**slots, value, slot as u64);
    elements[slot] = value;
    drop(elements);
    object.bump_generation();
    true
}

fn update_member_cell(
    agent: &mut crate::agent::Agent,
    chunk: &Chunk,
    site: usize,
    base: &Value,
    name: crux::AtomId,
    require_writable: bool,
) {
    let key = PropertyKey::String(name);
    let mut next = MemberCell::default();
    let mut next_primitive = PrimitiveCell::default();
    if let Some(object) = base.as_object() {
        if matches!(object.kind, ObjectKind::Ordinary)
            && let Some(map) = object.map.get()
            && let Some(ordinal) = map.find(&key)
            && let Some((_, slot, attrs)) = map.descriptor_at(ordinal)
            && (!require_writable || attrs.writable())
            && object.map_field(slot).is_some()
        {
            next = MemberCell {
                map_id: map.id(),
                slot,
            };
        }
    } else if !require_writable {
        let kind = primitive_kind(*base);
        if kind != PRIMITIVE_NONE
            && !(kind == PRIMITIVE_STRING && is_string_virtual_key(name))
            && let Some(proto_value) = primitive_prototype_value(agent, kind).ok().flatten()
            && let Some(proto) = crate::context::as_object(&proto_value)
            && let Some(slot) = proto.property_slot(&key)
        {
            let props = proto.properties.borrow();
            if let Some((stored, property)) = props.get(slot)
                && *stored == key
                && matches!(property.kind, PropertyKind::Data { .. })
            {
                next_primitive = PrimitiveCell {
                    primitive: kind,
                    proto_generation: proto.generation(),
                    slot,
                    proto: Some(proto),
                };
            }
        }
    }
    if let Some(cell) = chunk.member_cells.get(site) {
        cell.set(next);
    }
    if let Some(cell) = chunk.member_primitives.get(site) {
        cell.set(next_primitive);
    }
}

#[inline]
fn read_member_slot(object: &Handle<crux::object::JsObject>, slot: usize) -> Option<Value> {
    if slot < INLINE_FIELDS {
        let value = object.in_fields[slot].get();
        return (!value.is_uninitialized()).then_some(value);
    }
    object.map_field(slot)
}

#[inline(always)]
fn write_member_slot(object: &Handle<crux::object::JsObject>, slot: usize, value: Value) -> bool {
    if object.props_deferred.get() {
        if slot >= INLINE_FIELDS || object.in_fields[slot].get().is_uninitialized() {
            return false;
        }
        crux::heap::write_barrier(&**object, value);
        object.in_fields[slot].set(value);
        return true;
    }
    let mut props = object.properties.borrow_mut();
    let Some((_, property)) = props.get_mut(slot) else {
        return false;
    };
    let PropertyKind::Data {
        value: cell,
        writable,
    } = &mut property.kind
    else {
        return false;
    };
    if !*writable {
        return false;
    }
    crux::heap::write_barrier(&**object, value);
    *cell = value;
    drop(props);
    if slot < INLINE_FIELDS {
        object.in_fields[slot].set(value);
    }
    true
}

/// The property key for an indexed read/write: the memoized decimal key for a
/// non-negative integral Number, a cached interned atom for a String key, or
/// the general ToPropertyKey.
fn index_key(agent: &mut crate::agent::Agent, index: Value) -> Result<PropertyKey, JsError> {
    if let Some(number) = index.as_number()
        && number >= 0.0
        && number.is_finite()
        && number.fract() == 0.0
        && number <= u64::MAX as f64
    {
        return Ok(PropertyKey::from_index(number as u64));
    }
    if index.is_string() {
        let cell_index = crate::ir::computed_read_cell_index(index.bits());
        if let Some(cell) = agent.roots.computed_read_cells.get(cell_index) {
            let cached = cell.get();
            if cached.key.bits() == index.bits() {
                return Ok(PropertyKey::String(cached.atom));
            }
        }
        if let Some(string) = index.as_string() {
            let atom = crux::intern(string.as_slice());
            if let Some(cell) = agent.roots.computed_read_cells.get(cell_index) {
                cell.set(crate::ir::ComputedReadCell { key: index, atom });
            }
            return Ok(PropertyKey::String(atom));
        }
    }
    crate::context::to_property_key(agent, &index)
}

#[inline(always)]
fn update_value(
    agent: &mut crate::agent::Agent,
    value: Value,
    increment: bool,
) -> Result<Value, JsError> {
    let delta = if increment { 1.0 } else { -1.0 };
    if let Some(number) = value.as_number() {
        return Ok(Value::Number(number + delta));
    }
    update_value_slow(agent, value, increment, delta)
}

#[cold]
#[inline(never)]
fn update_value_slow(
    agent: &mut crate::agent::Agent,
    value: Value,
    increment: bool,
    delta: f64,
) -> Result<Value, JsError> {
    let numeric = crate::expr::to_numeric_operand(agent, &value)?;
    match numeric.kind() {
        ValueKind::Number(number) => Ok(Value::Number(number + delta)),
        ValueKind::BigInt(bigint) => {
            let one = crux::BigInt::from(1i64);
            let delta = if increment {
                one
            } else {
                crux::bigint::unary_minus(&one)
            };
            Ok(Value::BigInt(Handle::new(crux::bigint::add(
                &bigint, &delta,
            ))))
        }
        _ => Err(JsError::new(
            ErrorKind::TypeError,
            "Cannot convert value to a number or BigInt".into(),
        )),
    }
}

#[inline(always)]
fn convert_to_numeric(agent: &mut crate::agent::Agent, value: Value) -> Result<Value, JsError> {
    if value.is_number() || value.as_bigint().is_some() {
        return Ok(value);
    }
    crate::expr::to_numeric_operand(agent, &value)
}

#[inline(always)]
fn convert_to_property_key(
    agent: &mut crate::agent::Agent,
    value: Value,
) -> Result<Value, JsError> {
    if !matches!(value.kind(), ValueKind::Object(_) | ValueKind::Function(_)) {
        return Ok(value);
    }
    let key = crate::context::to_property_key(agent, &value)?;
    Ok(match key {
        PropertyKey::String(atom) => Value::String(Handle::new(crux::lookup(atom))),
        PropertyKey::Symbol(symbol) => Value::Symbol(symbol),
    })
}

fn type_name_value(value: Value) -> Value {
    let name = match value.kind() {
        ValueKind::Null => "object",
        ValueKind::Object(object)
            if matches!(
                &object.kind,
                crux::object::ObjectKind::Proxy(slots) if slots.callable.get()
            ) =>
        {
            "function"
        }
        _ => crux::value::type_of(&value),
    };
    Value::String(Handle::new(JsString::from_utf8(name)))
}

fn malformed(reason: &str) -> JsError {
    JsError::new(
        ErrorKind::SyntaxError,
        format!("VM2 bytecode is malformed: {reason}"),
    )
}

struct ActiveRoot {
    stack: Rc<StackRoot>,
    chunk: Rc<Chunk>,
    for_in: Rc<ForInRoots>,
    for_of: Rc<ForOfRoots>,
    var_refs: Rc<VarRefRoots>,
}

thread_local! {
    static ACTIVE_ROOTS: RefCell<Vec<ActiveRoot>> =
        const { RefCell::new(Vec::new()) };
    static VM2_FUNCTIONS: RefCell<Vm2FunctionTable> =
        const { RefCell::new(Vm2FunctionTable { chunks: Vec::new() }) };
    static VM2_TEMPLATES: RefCell<Vec<Rc<FunctionTemplate>>> =
        const { RefCell::new(Vec::new()) };
    static VM2_CHUNK_CACHE: [Cell<ChunkCacheEntry>; CHUNK_CACHE_LEN] =
        const { [const { Cell::new(ChunkCacheEntry::EMPTY) }; CHUNK_CACHE_LEN] };
}

struct Vm2RootSource;

impl RootSource for Vm2RootSource {
    fn roots(&self, visit: &mut dyn FnMut(GcAny)) {
        ACTIVE_ROOTS.with(|roots| {
            if let Ok(roots) = roots.try_borrow() {
                for root in roots.iter() {
                    let slice = (root.stack.ptr.get(), root.stack.len.get());
                    trace_slice(slice, visit);
                    trace_chunk_tree(&root.chunk, visit);
                    if let Ok(lists) = root.for_in.lists.try_borrow() {
                        for keys in lists.iter() {
                            for (_, value) in keys.iter() {
                                value.trace(visit);
                            }
                        }
                    } else {
                        crux::heap::note_aborted_trace();
                    }
                    if let Ok(entries) = root.for_of.entries.try_borrow() {
                        for entry in entries.iter() {
                            match entry {
                                ForOfEntry::Fast { array, .. } => array.trace(visit),
                                ForOfEntry::Generic { record, .. }
                                | ForOfEntry::Destructure { record, .. } => {
                                    record.iterator.trace(visit);
                                    record.next.trace(visit);
                                }
                            }
                        }
                    } else {
                        crux::heap::note_aborted_trace();
                    }
                    if let Ok(refs) = root.var_refs.refs.try_borrow() {
                        for reference in refs.iter() {
                            reference.trace(visit);
                        }
                    } else {
                        crux::heap::note_aborted_trace();
                    }
                }
            }
        });
        VM2_TEMPLATES.with(|templates| {
            if let Ok(templates) = templates.try_borrow() {
                for template in templates.iter() {
                    trace_chunk_tree(&template.chunk, visit);
                }
            }
        });
    }
}

fn trace_chunk_tree(chunk: &Chunk, visit: &mut dyn FnMut(GcAny)) {
    for value in &chunk.consts {
        value.trace(visit);
    }
    for entry in &chunk.global_names {
        entry.name.trace(visit);
    }
    for cell in &chunk.member_primitives {
        if let Some(proto) = cell.get().proto {
            proto.trace(visit);
        }
    }
    for quasis in &chunk.templates {
        for quasi in quasis.iter() {
            quasi.trace(visit);
        }
    }
    for template in &chunk.functions {
        trace_chunk_tree(&template.chunk, visit);
    }
}

fn trace_slice(slice: (*const Value, usize), visit: &mut dyn FnMut(GcAny)) {
    let (pointer, length) = slice;
    if length == 0 {
        return;
    }
    // SAFETY: the guard holds this entry while the backing Vec is alive and
    // immobile; a resize updates the entry before the next allocation.
    let values = unsafe { std::slice::from_raw_parts(pointer, length) };
    for value in values {
        value.trace(visit);
    }
}

static VM2_ROOTS: Vm2RootSource = Vm2RootSource;

struct ActiveRootGuard;

impl ActiveRootGuard {
    fn enter(
        chunk: &Rc<Chunk>,
        stack: &Rc<StackRoot>,
        for_in: Rc<ForInRoots>,
        for_of: Rc<ForOfRoots>,
        var_refs: Rc<VarRefRoots>,
    ) -> Self {
        crux::heap::register_root_source(&VM2_ROOTS);
        ACTIVE_ROOTS.with(|roots| {
            roots.borrow_mut().push(ActiveRoot {
                stack: Rc::clone(stack),
                chunk: Rc::clone(chunk),
                for_in,
                for_of,
                var_refs,
            });
        });
        Self
    }
}

impl Drop for ActiveRootGuard {
    fn drop(&mut self) {
        ACTIVE_ROOTS.with(|roots| {
            roots.borrow_mut().pop();
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn number(value: f64) -> Value {
        Value::Number(value)
    }

    fn text(value: &str) -> Value {
        Value::String(Handle::new(JsString::from_utf8(value)))
    }

    fn number_of(value: Value) -> f64 {
        value.as_number().expect("expected a number")
    }

    #[test]
    fn global_cache_invalidates_on_shape_change_and_delete() {
        let mut agent = crate::agent::Agent::new();
        let realm = agent.initialize_host_defined_realm().expect("a realm");
        let env = realm.global_env();
        let name = JsString::from_utf8("cached_global");
        let atom = crux::string::intern_utf8("cached_global");
        env.create_global_var_binding(&name, true)
            .expect("a global var binding");
        env.set_mutable_binding(&name, Value::Number(1.0), false)
            .expect("the initial value");
        let reference = resolve_binding_from(env, &name, false).expect("a reference");
        let value = get_value(&mut agent, &reference).expect("the value");
        update_global_cell(&agent, Some(env), atom, &name, &reference, false);
        assert_eq!(value, Value::Number(1.0));
        assert_eq!(
            global_cell_load(&agent, Some(env), atom),
            Some(Value::Number(1.0))
        );

        let other = JsString::from_utf8("cached_global_other");
        env.create_global_var_binding(&other, false)
            .expect("a second global var binding");
        env.set_mutable_binding(&other, Value::Number(2.0), false)
            .expect("the second value");
        assert_eq!(global_cell_load(&agent, Some(env), atom), None);
        let reference = resolve_binding_from(env, &name, false).expect("a reference");
        update_global_cell(&agent, Some(env), atom, &name, &reference, false);
        assert_eq!(
            global_cell_load(&agent, Some(env), atom),
            Some(Value::Number(1.0))
        );

        assert!(
            env.delete_binding(&name)
                .expect("deleting the cached global")
        );
        assert_eq!(global_cell_load(&agent, Some(env), atom), None);
    }

    fn chunk_with_member_cell() -> Chunk {
        Chunk {
            code: Vec::new(),
            consts: vec![Value::String(Handle::new(JsString::from_utf8("x")))],
            registers: 4,
            strict: false,
            dynamic_env: false,
            params: 0,
            scopes: Vec::new(),
            functions: Vec::new(),
            hoisted: Vec::new(),
            member_cells: vec![std::cell::Cell::new(MemberCell::default())],
            member_primitives: vec![std::cell::Cell::new(PrimitiveCell::default())],
            global_names: Vec::new(),
            binding_cells: Vec::new(),
            call_cells: Vec::new(),
            supers: Vec::new(),
            int_regions: Vec::new(),
            has_int_regions: false,
            templates: Vec::new(),
            object_sites: Vec::new(),
            fast_objects: Vec::new(),
            template_objects: Vec::new(),
            classes: Vec::new(),
            context_free: false,
            env_leaf: false,
            method_leaf: false,
            needs_this: false,
            this_slot: None,
            script_slots: Vec::new().into_boxed_slice(),
            script_flushes: Vec::new(),
            rest_param: None,
        }
    }

    #[test]
    fn member_guard_invalidates_on_shape_delete_and_prototype_changes() {
        let mut agent = crate::agent::Agent::new();
        agent.initialize_host_defined_realm().expect("a realm");
        let chunk = chunk_with_member_cell();
        let name = JsString::from_utf8("x");
        let atom = crux::string::intern_utf8("x");
        let object = <crux::object::JsObject>::ordinary_object_create(None);
        object
            .create_data_property(&name, Value::Number(1.0))
            .expect("own x");
        let mut stack = [Value::Undefined; 4];
        stack[0] = Value::Object(object);
        get_named_property_reg(&mut agent, &chunk, &mut stack, 1, 0, 0, atom).expect("first read");
        assert_eq!(stack[1], Value::Number(1.0));
        let first_map = member_cell_at(&chunk, 0).expect("cell").map_id;
        assert_ne!(first_map, 0);

        object
            .create_data_property(&JsString::from_utf8("y"), Value::Number(2.0))
            .expect("shape change");
        get_named_property_reg(&mut agent, &chunk, &mut stack, 1, 0, 0, atom).expect("shape read");
        assert_eq!(stack[1], Value::Number(1.0));
        let changed_map = member_cell_at(&chunk, 0).expect("cell").map_id;
        assert_ne!(changed_map, first_map);

        object
            .delete_key(&PropertyKey::from_js_string(&JsString::from_utf8("x")))
            .expect("delete x");
        get_named_property_reg(&mut agent, &chunk, &mut stack, 1, 0, 0, atom)
            .expect("deleted read");
        assert_eq!(stack[1], Value::Undefined);
        assert_eq!(member_cell_at(&chunk, 0).expect("cell").map_id, 0);

        let proto = <crux::object::JsObject>::ordinary_object_create(None);
        proto
            .create_data_property(&name, Value::Number(9.0))
            .expect("proto x");
        object
            .create_data_property(&name, Value::Number(4.0))
            .expect("own x again");
        object
            .set_prototype_of(Some(proto))
            .expect("prototype change");
        get_named_property_reg(&mut agent, &chunk, &mut stack, 1, 0, 0, atom)
            .expect("prototype read");
        assert_eq!(stack[1], Value::Number(4.0));
        object
            .delete_key(&PropertyKey::from_js_string(&name))
            .expect("delete own x");
        get_named_property_reg(&mut agent, &chunk, &mut stack, 1, 0, 0, atom)
            .expect("inherited read");
        assert_eq!(stack[1], Value::Number(9.0));
        assert_eq!(member_cell_at(&chunk, 0).expect("cell").map_id, 0);
    }

    #[test]
    fn member_guard_declines_accessor_and_non_plain_receivers() {
        let mut agent = crate::agent::Agent::new();
        agent.initialize_host_defined_realm().expect("a realm");
        let chunk = chunk_with_member_cell();
        let name = JsString::from_utf8("x");
        let atom = crux::string::intern_utf8("x");
        let key = PropertyKey::from_js_string(&name);
        let mut stack = [Value::Undefined; 4];

        let accessor = <crux::object::JsObject>::ordinary_object_create(None);
        accessor
            .define_property_key(
                &key,
                &crux::property::PropertyDescriptor::accessor(None, None),
            )
            .expect("an accessor");
        stack[0] = Value::Object(accessor);
        get_named_property_reg(&mut agent, &chunk, &mut stack, 1, 0, 0, atom)
            .expect("accessor read");
        assert_eq!(stack[1], Value::Undefined);
        assert_eq!(member_cell_at(&chunk, 0).expect("cell").map_id, 0);

        let array = <crux::object::JsObject>::array_create(None, 0.0).expect("an array");
        array
            .create_data_property(&name, Value::Number(6.0))
            .expect("array x");
        stack[0] = Value::Object(array);
        get_named_property_reg(&mut agent, &chunk, &mut stack, 1, 0, 0, atom).expect("array read");
        assert_eq!(stack[1], Value::Number(6.0));
        assert_eq!(member_cell_at(&chunk, 0).expect("cell").map_id, 0);
    }

    #[test]
    fn dense_fast_path_falls_back_and_matches_generic() {
        let mut agent = crate::agent::Agent::new();
        agent.initialize_host_defined_realm().expect("a realm");
        let number = |value: f64| Value::Number(value);
        let key_of = |index: u64| PropertyKey::from_index(index);

        let dense = <crux::object::JsObject>::array_create(None, 0.0).expect("an array");
        dense
            .array_extend_dense(&[number(10.0), number(20.0), number(30.0)])
            .expect("dense elements");
        let dense_value = Value::Object(dense);
        let index = number(1.0);
        let key = key_of(1);
        let generic_read =
            crate::context::get_property_key(&mut agent, &dense_value, &key, dense_value)
                .expect("a generic read");
        assert_eq!(dense_index_load(dense_value, index), Some(generic_read));
        assert!(dense_index_store(dense_value, index, number(21.0)));
        assert_eq!(
            crate::context::get_property_key(&mut agent, &dense_value, &key, dense_value)
                .expect("a generic read"),
            number(21.0)
        );

        let hole = <crux::object::JsObject>::array_create(None, 0.0).expect("an array");
        hole.array_extend_dense(&[number(1.0), number(2.0)])
            .expect("dense elements");
        hole.delete_key(&key).expect("a hole");
        let hole_value = Value::Object(hole);
        assert_eq!(dense_index_load(hole_value, index), None);
        assert!(!dense_index_store(hole_value, index, number(9.0)));
        assert_eq!(
            crate::context::get_property_key(&mut agent, &hole_value, &key, hole_value)
                .expect("a generic read"),
            Value::Undefined
        );

        assert_eq!(dense_index_load(dense_value, number(3.0)), None);
        assert!(!dense_index_store(dense_value, number(3.0), number(9.0)));

        let plain = <crux::object::JsObject>::ordinary_object_create(None);
        let plain_value = Value::Object(plain);
        assert_eq!(dense_index_load(plain_value, index), None);
        assert!(!dense_index_store(plain_value, index, number(9.0)));

        let spilled = <crux::object::JsObject>::array_create(None, 0.0).expect("an array");
        spilled
            .array_extend_dense(&[number(1.0), number(2.0)])
            .expect("dense elements");
        let mut desc = crux::property::PropertyDescriptor::data(number(5.0));
        desc.writable = Some(false);
        desc.enumerable = Some(true);
        desc.configurable = Some(true);
        spilled
            .define_property_key(&key_of(0), &desc)
            .expect("a non-writable element define");
        let spilled_value = Value::Object(spilled);
        assert!(spilled.array_length_dense().is_none());
        assert_eq!(dense_index_load(spilled_value, number(0.0)), None);
        assert!(!dense_index_store(spilled_value, number(0.0), number(9.0)));
        let generic_spilled =
            crate::context::get_property_key(&mut agent, &spilled_value, &key_of(0), spilled_value)
                .expect("a generic read");
        assert_eq!(generic_spilled, number(5.0));

        let proto = <crux::object::JsObject>::ordinary_object_create(None);
        proto
            .define_property_key(
                &key_of(0),
                &crux::property::PropertyDescriptor::data(number(77.0)),
            )
            .expect("a prototype element");
        let holed = <crux::object::JsObject>::array_create(Some(proto), 1.0).expect("an array");
        let holed_value = Value::Object(holed);
        assert_eq!(dense_index_load(holed_value, number(0.0)), None);
        let generic_proto =
            crate::context::get_property_key(&mut agent, &holed_value, &key_of(0), holed_value)
                .expect("a generic read");
        assert_eq!(generic_proto, number(77.0));
    }

    #[test]
    fn context_free_frames_do_not_push_an_execution_context() {
        let mut agent = crate::agent::Agent::new();
        let realm = agent.initialize_host_defined_realm().expect("a realm");
        let caller_env = realm.global_env();
        let mut callee = chunk_with_member_cell();
        callee.params = 1;
        callee.context_free = true;
        let caller = chunk_with_member_cell();
        let mut frames = vec![Frame {
            chunk: ChunkRef::Owned(Rc::new(caller)),
            env: caller_env,
            base_env: caller_env,
            ip: 0,
            base: 0,
            env_stack_base: 0,
            ref_base: 0,
            return_dest: 0,
            flags: 0,
            builder: BuilderState::new(),
            for_in: Vec::new(),
            for_in_base: 0,
            for_of_base: 0,
            handlers: Vec::new(),
            class_stack: Vec::new(),
        }];
        let mut stack = vec![Value::Undefined, Value::Number(5.0)];
        let stack_root = StackRoot::new(&stack);
        let mut ints = vec![0.0f64; 2];
        let env_stack: Vec<EnvRef> = Vec::new();
        let mut setup = Vm2Call {
            callee: Value::Undefined,
            chunk: Some(ChunkRef::Owned(Rc::new(callee))),
            args_start: 1,
            return_dest: 0,
            argc: 1,
            this: Value::Undefined,
            construct: false,
        };
        let contexts = agent.roots.execution_context_stack.len();
        push_vm2_frame(
            &mut agent,
            &mut stack,
            &mut ints,
            &env_stack,
            &mut frames,
            &mut setup,
            &stack_root,
            &VarRefRoots::default(),
            0,
            0,
        )
        .expect("push context-free frame");
        assert_eq!(frames.len(), 2);
        assert_eq!(frames[1].flags & FRAME_CONTEXT_PUSHED, 0);
        assert_eq!(agent.roots.execution_context_stack.len(), contexts);
        assert_eq!(stack[frames[1].base as usize], Value::Number(5.0));
    }

    #[test]
    fn leaf_executor_runs_numeric_chunk_and_declines_non_numbers() {
        let mut chunk = chunk_with_member_cell();
        chunk.context_free = true;
        chunk.params = 2;
        chunk.registers = 5;
        chunk.code = vec![
            super::super::bytecode::pack(op::LOAD_LOCAL, 2, 0, 0),
            super::super::bytecode::pack(op::LOAD_LOCAL, 3, 1, 0),
            super::super::bytecode::pack(op::ADD_NUM, 2, 2, 3),
            super::super::bytecode::pack(op::RETURN, 2, 0, 0),
        ];
        let mut scratch = [Value::Undefined; LEAF_REGISTERS];
        let numbers = [number(2.0), number(3.0)];
        assert_eq!(
            try_leaf_call(&chunk, None, &numbers, 0, 2, &mut scratch).expect("leaf call"),
            Some(number(5.0))
        );
        let strings = [text("a"), text("b")];
        assert_eq!(
            try_leaf_call(&chunk, None, &strings, 0, 2, &mut scratch).expect("decline strings"),
            None
        );
        assert_eq!(
            try_leaf_call(&chunk, None, &[number(2.0)], 0, 1, &mut scratch).expect("decline arity"),
            None
        );
    }

    #[test]
    fn int32_guard_rejects_non_integers_overflow_and_negative_zero() {
        assert_eq!(int32_of_value(number(1.0)), Some(1));
        assert_eq!(int32_of_value(number(-1.0)), Some(-1));
        assert_eq!(int32_of_value(number(i32::MIN as f64)), Some(i32::MIN));
        assert_eq!(int32_of_value(number(i32::MAX as f64)), Some(i32::MAX));
        assert_eq!(int32_of_value(number(1.5)), None);
        assert_eq!(int32_of_value(number(-0.0)), None);
        assert_eq!(int32_of_value(number(f64::NAN)), None);
        assert_eq!(int32_of_value(number(f64::INFINITY)), None);
        assert_eq!(int32_of_value(number(2_147_483_648.0)), None);
        assert_eq!(int32_of_value(number(-2_147_483_649.0)), None);
        assert_eq!(int32_of_value(text("1")), None);
    }

    #[test]
    fn numeric_guard_declines_a_string_operand() {
        assert!(
            numeric_fast_binary_op(BinaryOp::Add, text("a"), number(1.0)).is_none(),
            "ADD must fall back so string concatenation keeps its semantics"
        );
        assert!(
            numeric_fast_binary_op(BinaryOp::LessThan, text("a"), number(1.0)).is_none(),
            "relational comparison with a string must use the generic path"
        );
        assert!(numeric_fast_binary_op(BinaryOp::BitOr, text("1"), number(0.0)).is_none());
    }

    #[test]
    fn numeric_guard_computes_nan_without_panicking() {
        let sum = number_of(
            numeric_fast_binary_op(BinaryOp::Add, number(f64::NAN), number(1.0))
                .expect("NaN is a Number and takes the numeric path"),
        );
        assert!(sum.is_nan());
        assert_eq!(
            number_of(
                numeric_fast_binary_op(BinaryOp::BitOr, number(f64::NAN), number(0.0)).unwrap()
            ),
            0.0
        );
        assert!(
            numeric_fast_binary_op(BinaryOp::LessThan, number(f64::NAN), number(0.0))
                .is_some_and(|value| value == Value::Boolean(false))
        );
    }

    #[test]
    fn numeric_guard_wraps_via_to_int32_and_handles_int32_overflow() {
        assert_eq!(
            number_of(
                numeric_fast_binary_op(BinaryOp::Add, Value::smi(i32::MAX), Value::smi(1))
                    .expect("smi operands take the number path")
            ),
            2_147_483_648.0
        );
        assert_eq!(
            number_of(
                numeric_fast_binary_op(BinaryOp::Add, number(2_147_483_647.0), number(1.0))
                    .expect("numeric operands take the guarded path")
            ),
            2_147_483_648.0
        );
        assert_eq!(
            number_of(
                numeric_fast_binary_op(BinaryOp::BitOr, number(2_147_483_648.0), number(0.0))
                    .unwrap()
            ),
            -2_147_483_648.0
        );
        assert_eq!(
            number_of(
                numeric_fast_binary_op(BinaryOp::BitOr, number(4_294_967_296.0), number(0.0))
                    .unwrap()
            ),
            0.0
        );
        let negative_zero =
            number_of(numeric_fast_binary_op(BinaryOp::Add, number(-0.0), number(-0.0)).unwrap());
        assert_eq!(negative_zero.to_bits(), (-0.0f64).to_bits());
    }

    fn script_agent_with_value(
        source: &str,
    ) -> (crate::agent::Agent, Handle<crate::realm::Realm>, Value) {
        let mut agent = crate::agent::Agent::new();
        let realm = agent.initialize_host_defined_realm().expect("realm");
        let global_env = realm.global_env();
        let program = parser::parse_script(source).expect("parse");
        let text = JsString::from_utf8(source);
        let strict = crate::script::script_is_strict(&text, &program);
        agent.roots.execution_context_stack.push(ExecutionContext {
            function: None,
            realm,
            script_or_module: None,
            lexical_environment: global_env,
            variable_environment: global_env,
            private_environment: None,
            source: Some(Rc::new(text)),
            annex_b_hoistable: Default::default(),
            arguments_object: Default::default(),
            position: None,
        });
        let value = crate::script::global_declaration_instantiation(
            &mut agent,
            &program,
            &global_env,
            strict,
        )
        .and_then(|()| {
            let chunk = super::super::compiler::compile_script(&program, strict)?;
            run(&mut agent, chunk)
        })
        .expect("script run");
        (agent, realm, value)
    }

    #[test]
    fn standalone_vm2_call_binds_this_new_target_and_declines_legacy() {
        let (mut agent, _realm, callee) = script_agent_with_value(
            "function f(a) { return this.v + a + (new.target === undefined ? 10 : 0); } f;",
        );
        let outcome = crux::function::with_agent(
            &mut agent as *mut crate::agent::Agent as *mut (),
            || -> Result<(Option<Value>, Option<Value>), JsError> {
                let this_obj = <crux::object::JsObject>::ordinary_object_create(None);
                this_obj.create_data_property(&JsString::from_utf8("v"), Value::Number(5.0))?;
                let called = try_call_function(
                    &mut agent,
                    &callee,
                    Value::Object(this_obj),
                    &[Value::Number(2.0)],
                )?;
                let legacy_program =
                    parser::parse_script("(function legacy() { return 1; })").expect("parse");
                let legacy = crate::eval::eval_program(
                    &mut agent,
                    &legacy_program,
                    false,
                    false,
                    false,
                    None,
                )?;
                let legacy_called = try_call_function(&mut agent, &legacy, Value::Undefined, &[])?;
                Ok((called, legacy_called))
            },
        );
        agent.roots.execution_context_stack.pop();
        let (called, legacy_called) = outcome.expect("call outcome");
        assert_eq!(called, Some(Value::Number(17.0)));
        assert_eq!(legacy_called, None);
    }

    #[test]
    fn standalone_vm2_call_balances_contexts_on_throw_and_runs_try_catch() {
        let (mut agent, _realm, callee) = script_agent_with_value(
            "function f(kind) { if (kind === 1) { throw new TypeError('x'); } try { throw kind; } catch (e) { return e + 1; } } f;",
        );
        let (before, caught, after_catch, thrown_is_err, thrown_has_value, after_throw) =
            crux::function::with_agent(&mut agent as *mut crate::agent::Agent as *mut (), || {
                let before = agent.roots.execution_context_stack.len();
                let caught =
                    try_call_function(&mut agent, &callee, Value::Undefined, &[Value::Number(4.0)]);
                let after_catch = agent.roots.execution_context_stack.len();
                let thrown =
                    try_call_function(&mut agent, &callee, Value::Undefined, &[Value::Number(1.0)]);
                let after_throw = agent.roots.execution_context_stack.len();
                let (thrown_is_err, thrown_has_value) = match thrown {
                    Ok(_) => (false, false),
                    Err(error) => (true, error.value.is_some()),
                };
                (
                    before,
                    caught,
                    after_catch,
                    thrown_is_err,
                    thrown_has_value,
                    after_throw,
                )
            });
        agent.roots.execution_context_stack.pop();
        assert_eq!(caught.expect("catch call"), Some(Value::Number(5.0)));
        assert_eq!(after_catch, before);
        assert!(thrown_is_err, "kind 1 throws");
        assert!(thrown_has_value, "the thrown error carries its value");
        assert_eq!(after_throw, before);
    }
}
