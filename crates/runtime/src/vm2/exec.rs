//! The VM2 dispatch loop.
//!
//! One `match` over the opcodes in [`super::bytecode::op`] over a contiguous
//! register window. VM2 calls grow the same register `Vec` and push a frame
//! onto VM2's own frame stack; builtins and non-VM2 callees go through
//! `crate::function::call`. Every active frame's constant pools and the shared
//! register window are registered with the collector, so an allocation inside
//! a builtin cannot sweep a value that only a register holds.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use crux::error::{ErrorKind, JsError};
use crux::handle::Handle;
use crux::heap::{GcAny, RootSource, Trace};
use crux::property::PropertyKey;
use crux::string::JsString;
use crux::value::{Value, ValueKind};
use syntax::ast::{BinaryOp, UnaryOp};

use crate::context::{
    ExecutionContext, Reference, ReferenceBase, get_value, initialize_referenced_binding,
    put_value, resolve_binding_from,
};
use crate::env::{EnvRef, new_declarative_environment};

use super::bytecode::{Chunk, FunctionCreation, FunctionSource, FunctionTemplate, op};

/// Run a compiled script body to completion and return the completion value.
pub fn run(agent: &mut crate::agent::Agent, chunk: Chunk) -> Result<Value, JsError> {
    let root = Rc::new(chunk);
    let base_env = agent.running_context()?.lexical_environment;
    let strict = root.strict;
    let registers = (root.registers as usize).max(1);
    let stack = vec![Value::Undefined; registers];
    let _root_guard = ActiveRootGuard::enter(&root, &stack);
    let mut state = ExecState {
        stack,
        frames: vec![Frame {
            chunk: Rc::clone(&root),
            ip: 0,
            base: 0,
            env: base_env,
            env_stack: Vec::new(),
            return_dest: 0,
            context_pushed: false,
            strict,
        }],
    };
    register_hoisted(agent, &root, base_env, strict)?;
    let result = execute(agent, &mut state);
    if result.is_err() {
        while let Some(frame) = state.frames.pop() {
            if frame.context_pushed {
                agent.roots.execution_context_stack.pop();
            }
        }
    }
    result
}

struct Frame {
    chunk: Rc<Chunk>,
    ip: usize,
    base: usize,
    env: EnvRef,
    env_stack: Vec<EnvRef>,
    return_dest: u8,
    context_pushed: bool,
    strict: bool,
}

struct ExecState {
    stack: Vec<Value>,
    frames: Vec<Frame>,
}

fn execute(agent: &mut crate::agent::Agent, state: &mut ExecState) -> Result<Value, JsError> {
    loop {
        let frame_idx = state
            .frames
            .len()
            .checked_sub(1)
            .ok_or_else(|| malformed("no active frame"))?;
        let base = state.frames[frame_idx].base;
        let strict = state.frames[frame_idx].strict;
        let is_root = state.frames.len() == 1;
        let word = {
            let frame = &mut state.frames[frame_idx];
            match frame.chunk.code.get(frame.ip).copied() {
                Some(word) => {
                    frame.ip += 1;
                    word
                }
                None => {
                    if is_root {
                        return Ok(state.stack[base]);
                    }
                    return Err(malformed("function chunk fell off its end"));
                }
            }
        };
        let (opcode, a, b, c) = super::bytecode::unpack(word);
        let a = a as usize;
        let b = b as usize;
        let c = c as usize;
        match opcode {
            op::LOAD_CONST => {
                let index = fetch_imm(state, frame_idx)?;
                let value = const_value(state, frame_idx, index)?;
                state.stack[base + a] = value;
            }
            op::LOAD_IMM => {
                let immediate = fetch_imm(state, frame_idx)? as i32;
                state.stack[base + a] = Value::Number(immediate as f64);
            }
            op::LOAD_UNDEFINED => state.stack[base + a] = Value::Undefined,
            op::LOAD_NULL => state.stack[base + a] = Value::Null,
            op::LOAD_TRUE => state.stack[base + a] = Value::Boolean(true),
            op::LOAD_FALSE => state.stack[base + a] = Value::Boolean(false),
            op::MOVE | op::LOAD_LOCAL | op::STORE_LOCAL => {
                state.stack[base + a] = state.stack[base + b];
            }
            op::LOAD_GLOBAL => {
                let index = fetch_imm(state, frame_idx)?;
                let name = name_of(state, frame_idx, index)?;
                let env = state.frames[frame_idx].env;
                let reference = resolve_binding_from(env, &name, strict)?;
                let value = get_value(agent, &reference)?;
                state.stack[base + a] = value;
            }
            op::STORE_GLOBAL => {
                let index = fetch_imm(state, frame_idx)?;
                let name = name_of(state, frame_idx, index)?;
                let value = state.stack[base + a];
                let env = state.frames[frame_idx].env;
                let reference = resolve_binding_from(env, &name, strict)?;
                put_value(agent, &reference, value)?;
            }
            op::ADD => binary(
                agent,
                &mut state.stack,
                base + a,
                base + b,
                base + c,
                BinaryOp::Add,
            )?,
            op::SUB => binary(
                agent,
                &mut state.stack,
                base + a,
                base + b,
                base + c,
                BinaryOp::Sub,
            )?,
            op::MUL => binary(
                agent,
                &mut state.stack,
                base + a,
                base + b,
                base + c,
                BinaryOp::Mul,
            )?,
            op::DIV => binary(
                agent,
                &mut state.stack,
                base + a,
                base + b,
                base + c,
                BinaryOp::Div,
            )?,
            op::REM => binary(
                agent,
                &mut state.stack,
                base + a,
                base + b,
                base + c,
                BinaryOp::Rem,
            )?,
            op::EXP => binary(
                agent,
                &mut state.stack,
                base + a,
                base + b,
                base + c,
                BinaryOp::Exp,
            )?,
            op::BIT_AND => binary(
                agent,
                &mut state.stack,
                base + a,
                base + b,
                base + c,
                BinaryOp::BitAnd,
            )?,
            op::BIT_OR => binary(
                agent,
                &mut state.stack,
                base + a,
                base + b,
                base + c,
                BinaryOp::BitOr,
            )?,
            op::BIT_XOR => binary(
                agent,
                &mut state.stack,
                base + a,
                base + b,
                base + c,
                BinaryOp::BitXor,
            )?,
            op::SHL => binary(
                agent,
                &mut state.stack,
                base + a,
                base + b,
                base + c,
                BinaryOp::LeftShift,
            )?,
            op::SHR => binary(
                agent,
                &mut state.stack,
                base + a,
                base + b,
                base + c,
                BinaryOp::RightShift,
            )?,
            op::USHR => binary(
                agent,
                &mut state.stack,
                base + a,
                base + b,
                base + c,
                BinaryOp::UnsignedRightShift,
            )?,
            op::LT => binary(
                agent,
                &mut state.stack,
                base + a,
                base + b,
                base + c,
                BinaryOp::LessThan,
            )?,
            op::GT => binary(
                agent,
                &mut state.stack,
                base + a,
                base + b,
                base + c,
                BinaryOp::GreaterThan,
            )?,
            op::LE => binary(
                agent,
                &mut state.stack,
                base + a,
                base + b,
                base + c,
                BinaryOp::LessEqual,
            )?,
            op::GE => binary(
                agent,
                &mut state.stack,
                base + a,
                base + b,
                base + c,
                BinaryOp::GreaterEqual,
            )?,
            op::EQ => binary(
                agent,
                &mut state.stack,
                base + a,
                base + b,
                base + c,
                BinaryOp::Equal,
            )?,
            op::NE => binary(
                agent,
                &mut state.stack,
                base + a,
                base + b,
                base + c,
                BinaryOp::NotEqual,
            )?,
            op::STRICT_EQ => binary(
                agent,
                &mut state.stack,
                base + a,
                base + b,
                base + c,
                BinaryOp::StrictEqual,
            )?,
            op::STRICT_NE => binary(
                agent,
                &mut state.stack,
                base + a,
                base + b,
                base + c,
                BinaryOp::StrictNotEqual,
            )?,
            op::IN => binary(
                agent,
                &mut state.stack,
                base + a,
                base + b,
                base + c,
                BinaryOp::In,
            )?,
            op::INSTANCEOF => binary(
                agent,
                &mut state.stack,
                base + a,
                base + b,
                base + c,
                BinaryOp::Instanceof,
            )?,
            op::NEG => unary(agent, &mut state.stack, base + a, base + b, UnaryOp::Minus)?,
            op::PLUS => unary(agent, &mut state.stack, base + a, base + b, UnaryOp::Plus)?,
            op::BIT_NOT => unary(agent, &mut state.stack, base + a, base + b, UnaryOp::BitNot)?,
            op::NOT => unary(agent, &mut state.stack, base + a, base + b, UnaryOp::Not)?,
            op::TYPEOF => {
                state.stack[base + a] = type_name_value(state.stack[base + b]);
            }
            op::TYPEOF_NAME => {
                let index = fetch_imm(state, frame_idx)?;
                let name = name_of(state, frame_idx, index)?;
                let env = state.frames[frame_idx].env;
                let reference = resolve_binding_from(env, &name, strict)?;
                let value = if matches!(reference.base, ReferenceBase::Unresolvable) {
                    Value::Undefined
                } else {
                    get_value(agent, &reference)?
                };
                state.stack[base + a] = type_name_value(value);
            }
            op::JUMP => {
                let target = fetch_imm(state, frame_idx)? as usize;
                state.frames[frame_idx].ip = target;
            }
            op::JUMP_IF_FALSE => {
                let target = fetch_imm(state, frame_idx)? as usize;
                if !crux::convert::to_boolean(&state.stack[base + a]) {
                    state.frames[frame_idx].ip = target;
                }
            }
            op::JUMP_IF_TRUE => {
                let target = fetch_imm(state, frame_idx)? as usize;
                if crux::convert::to_boolean(&state.stack[base + a]) {
                    state.frames[frame_idx].ip = target;
                }
            }
            op::JUMP_IF_NOT_NULLISH => {
                let target = fetch_imm(state, frame_idx)? as usize;
                if !matches!(
                    state.stack[base + a].kind(),
                    ValueKind::Undefined | ValueKind::Null
                ) {
                    state.frames[frame_idx].ip = target;
                }
            }
            op::GET_PROP_NAME => {
                let index = fetch_imm(state, frame_idx)?;
                let name = name_of(state, frame_idx, index)?;
                let key = PropertyKey::from_js_string(&name);
                let base_value = state.stack[base + b];
                let value = crate::context::get_property_key(agent, &base_value, &key, base_value)?;
                state.stack[base + a] = value;
            }
            op::GET_PROP_COMPUTED => {
                let key = crate::context::to_property_key(agent, &state.stack[base + c])?;
                let base_value = state.stack[base + b];
                let value = crate::context::get_property_key(agent, &base_value, &key, base_value)?;
                state.stack[base + a] = value;
            }
            op::SET_PROP_NAME => {
                let index = fetch_imm(state, frame_idx)?;
                let name = name_of(state, frame_idx, index)?;
                let key = PropertyKey::from_js_string(&name);
                put_property(
                    agent,
                    state.stack[base + a],
                    key,
                    state.stack[base + b],
                    strict,
                )?;
            }
            op::SET_PROP_COMPUTED => {
                let key = crate::context::to_property_key(agent, &state.stack[base + b])?;
                put_property(
                    agent,
                    state.stack[base + a],
                    key,
                    state.stack[base + c],
                    strict,
                )?;
            }
            op::NEW_OBJECT => {
                let proto = agent
                    .current_realm()?
                    .intrinsics
                    .get("%Object.prototype%")
                    .and_then(|value| crate::context::as_object(&value));
                state.stack[base + a] =
                    Value::Object(crux::object::JsObject::ordinary_object_create(proto));
            }
            op::NEW_ARRAY => {
                let start = base + b;
                let end = start + c;
                let values = state
                    .stack
                    .get(start..end)
                    .ok_or_else(|| malformed("array element range out of bounds"))?;
                let value = crate::builtins::array::array_from_values(agent, values)?;
                state.stack[base + a] = value;
            }
            op::GET_INDEX => {
                let base_value = state.stack[base + b];
                let index = state.stack[base + c];
                let key = index_key(agent, index)?;
                let value = crate::context::get_property_key(agent, &base_value, &key, base_value)?;
                state.stack[base + a] = value;
            }
            op::SET_INDEX => {
                let index = state.stack[base + b];
                let key = index_key(agent, index)?;
                put_property(
                    agent,
                    state.stack[base + a],
                    key,
                    state.stack[base + c],
                    strict,
                )?;
            }
            op::INC => {
                state.stack[base + a] = update_value(agent, state.stack[base + a], true)?;
            }
            op::DEC => {
                state.stack[base + a] = update_value(agent, state.stack[base + a], false)?;
            }
            op::CALL => {
                let block = base + b;
                let argc = c;
                let callee = state.stack[block];
                let this = state.stack[block + 1];
                let args_start = block + 2;
                let args_end = args_start + argc;
                if let Some(template) = vm2_function_for(&callee) {
                    let ValueKind::Function(function) = callee.kind() else {
                        return Err(malformed("VM2 function value is not a function"));
                    };
                    let fn_id = function.id();
                    let chunk = Rc::clone(&template.chunk);
                    let params = chunk.params as usize;
                    let registers = (chunk.registers as usize).max(1);
                    let frame_strict = chunk.strict;
                    let new_base = state.stack.len();
                    let new_len = new_base + registers;
                    state.stack.resize(new_len, Value::Undefined);
                    sync_stack_root(&state.stack);
                    let copy = argc.min(params);
                    for index in 0..copy {
                        let value = state.stack[args_start + index];
                        state.stack[new_base + index] = value;
                    }
                    let (closure_env, realm, private_env, script_mod, parse_text) = {
                        let data = agent
                            .ecma_function(&fn_id)
                            .ok_or_else(|| malformed("VM2 function body is not registered"))?;
                        (
                            data.environment,
                            data.realm,
                            data.private_environment,
                            data.declaring_script_or_module.clone(),
                            data.parse_text().cloned(),
                        )
                    };
                    let (caller_script, caller_source) = {
                        let context = agent.running_context()?;
                        (context.script_or_module.clone(), context.source.clone())
                    };
                    agent.roots.execution_context_stack.push(ExecutionContext {
                        function: Some(callee),
                        realm,
                        script_or_module: script_mod.or(caller_script),
                        lexical_environment: closure_env,
                        variable_environment: closure_env,
                        private_environment: private_env,
                        source: parse_text.or(caller_source),
                        annex_b_hoistable: Default::default(),
                        arguments_object: Default::default(),
                        position: None,
                    });
                    state.frames.push(Frame {
                        chunk,
                        ip: 0,
                        base: new_base,
                        env: closure_env,
                        env_stack: Vec::new(),
                        return_dest: a as u8,
                        context_pushed: true,
                        strict: frame_strict,
                    });
                    continue;
                }
                let result = {
                    let arguments = &state.stack[args_start..args_end];
                    crate::function::call(agent, &callee, this, arguments)?
                };
                state.stack[base + a] = result;
            }
            op::RETURN => {
                let value = state.stack[base + a];
                if a != 0 {
                    state.stack[base] = value;
                }
                let returning = state
                    .frames
                    .pop()
                    .ok_or_else(|| malformed("no frame to return from"))?;
                if returning.context_pushed {
                    agent.roots.execution_context_stack.pop();
                }
                state.stack.truncate(returning.base);
                sync_stack_root(&state.stack);
                if let Some(caller) = state.frames.last() {
                    state.stack[caller.base + returning.return_dest as usize] = value;
                } else {
                    return Ok(value);
                }
            }
            op::THROW => {
                return Err(crate::flow::uncaught_error(state.stack[base + a]));
            }
            op::INIT_TDZ => {
                state.stack[base + a] = Value::uninitialized();
            }
            op::LOAD_LEXICAL => {
                let index = fetch_imm(state, frame_idx)?;
                let name = name_of(state, frame_idx, index)?;
                let value = state.stack[base + b];
                if value.is_uninitialized() {
                    return Err(tdz_error(&name));
                }
                state.stack[base + a] = value;
            }
            op::STORE_LEXICAL => {
                let index = fetch_imm(state, frame_idx)?;
                let name = name_of(state, frame_idx, index)?;
                let value = state.stack[base + a];
                let slot = base + b;
                if state.stack[slot].is_uninitialized() {
                    return Err(tdz_error(&name));
                }
                if c == 0 {
                    return Err(const_error(&name));
                }
                state.stack[slot] = value;
            }
            op::INIT_LEXICAL => {
                let value = state.stack[base + a];
                state.stack[base + b] = value;
            }
            op::INIT_BINDING => {
                let index = fetch_imm(state, frame_idx)?;
                let name = name_of(state, frame_idx, index)?;
                let value = state.stack[base + a];
                let env = state.frames[frame_idx].env;
                let reference = resolve_binding_from(env, &name, strict)?;
                initialize_referenced_binding(&reference, value)?;
            }
            op::ENTER_SCOPE => {
                let index = fetch_imm(state, frame_idx)? as usize;
                let (old_env, defs) = {
                    let frame = &state.frames[frame_idx];
                    let Some(def) = frame.chunk.scopes.get(index) else {
                        return Err(malformed("scope index out of range"));
                    };
                    (frame.env, def.bindings.clone())
                };
                let new_env = new_declarative_environment(Some(old_env));
                let mut roots = crux::heap::RootScope::new();
                roots.root_box(new_env);
                for binding in &defs {
                    let name = crux::lookup(binding.name);
                    if binding.mutable {
                        new_env.create_mutable_binding(&name, false)?;
                    } else {
                        new_env.create_immutable_binding(&name, binding.strict)?;
                    }
                }
                {
                    let frame = &mut state.frames[frame_idx];
                    frame.env_stack.push(old_env);
                    frame.env = new_env;
                }
                agent.running_context_mut()?.lexical_environment = new_env;
                drop(roots);
            }
            op::EXIT_SCOPE => {
                let old_env = {
                    let frame = &mut state.frames[frame_idx];
                    let old = frame
                        .env_stack
                        .pop()
                        .ok_or_else(|| malformed("scope stack underflow"))?;
                    frame.env = old;
                    old
                };
                agent.running_context_mut()?.lexical_environment = old_env;
            }
            op::MAKE_FUNCTION => {
                let index = fetch_imm(state, frame_idx)? as usize;
                let (template, env) = {
                    let frame = &state.frames[frame_idx];
                    let template = frame
                        .chunk
                        .functions
                        .get(index)
                        .cloned()
                        .ok_or_else(|| malformed("function template index out of range"))?;
                    (template, frame.env)
                };
                let value = instantiate_vm2_function(agent, &template, env)?;
                state.stack[base + a] = value;
            }
            _ => return Err(malformed("unknown opcode")),
        }
    }
}

fn fetch_imm(state: &mut ExecState, frame_idx: usize) -> Result<u32, JsError> {
    let frame = &mut state.frames[frame_idx];
    let word = *frame
        .chunk
        .code
        .get(frame.ip)
        .ok_or_else(|| malformed("truncated instruction"))?;
    frame.ip += 1;
    Ok(word)
}

fn const_value(state: &ExecState, frame_idx: usize, index: u32) -> Result<Value, JsError> {
    state.frames[frame_idx]
        .chunk
        .consts
        .get(index as usize)
        .copied()
        .ok_or_else(|| malformed("constant index out of range"))
}

fn name_of(state: &ExecState, frame_idx: usize, index: u32) -> Result<Handle<JsString>, JsError> {
    state.frames[frame_idx]
        .chunk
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

fn vm2_function_for(callee: &Value) -> Option<Rc<FunctionTemplate>> {
    let ValueKind::Function(function) = callee.kind() else {
        return None;
    };
    VM2_FUNCTIONS.with(|functions| functions.borrow().get(&function.id()).cloned())
}

fn register_vm2_function(id: u64, template: Rc<FunctionTemplate>) {
    VM2_FUNCTIONS.with(|functions| {
        functions.borrow_mut().insert(id, template);
    });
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
                None,
            )?,
            FunctionCreation::Expression => crate::function::instantiate_function_expression(
                agent,
                function,
                env,
                template.enclosing_strict,
                Vec::new().into(),
                Vec::new().into(),
                None,
                None,
            )?,
            FunctionCreation::Arrow => {
                return Err(malformed("arrow creation with ordinary source"));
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
            None,
        )?,
    };
    if let ValueKind::Function(function) = value.kind() {
        register_vm2_function(function.id(), Rc::clone(template));
    }
    Ok(value)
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
        let name = crux::lookup(entry.name);
        let reference = resolve_binding_from(env, &name, strict)?;
        let value = get_value(agent, &reference)?;
        if let ValueKind::Function(function) = value.kind() {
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

/// The property key for an indexed read/write: the memoized decimal key for a
/// non-negative integral Number, otherwise the general ToPropertyKey.
fn index_key(agent: &mut crate::agent::Agent, index: Value) -> Result<PropertyKey, JsError> {
    if let Some(number) = index.as_number()
        && number >= 0.0
        && number.is_finite()
        && number.fract() == 0.0
        && number <= u64::MAX as f64
    {
        return Ok(PropertyKey::from_index(number as u64));
    }
    crate::context::to_property_key(agent, &index)
}

fn update_value(
    agent: &mut crate::agent::Agent,
    value: Value,
    increment: bool,
) -> Result<Value, JsError> {
    let delta = if increment { 1.0 } else { -1.0 };
    if let Some(number) = value.as_number() {
        return Ok(Value::Number(number + delta));
    }
    if let Some(bigint) = value.as_bigint() {
        let one = crux::BigInt::from(1i64);
        let delta = if increment {
            one
        } else {
            crux::bigint::unary_minus(&one)
        };
        return Ok(Value::BigInt(Handle::new(crux::bigint::add(
            &bigint, &delta,
        ))));
    }
    let number = crate::context::to_number(agent, &value)?;
    Ok(Value::Number(number + delta))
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
    stack: (*const Value, usize),
    chunk: Rc<Chunk>,
}

thread_local! {
    static ACTIVE_ROOTS: RefCell<Vec<ActiveRoot>> =
        const { RefCell::new(Vec::new()) };
    static VM2_FUNCTIONS: RefCell<HashMap<u64, Rc<FunctionTemplate>>> =
        RefCell::new(HashMap::new());
}

struct Vm2RootSource;

impl RootSource for Vm2RootSource {
    fn roots(&self, visit: &mut dyn FnMut(GcAny)) {
        ACTIVE_ROOTS.with(|roots| {
            if let Ok(roots) = roots.try_borrow() {
                for root in roots.iter() {
                    trace_slice(root.stack, visit);
                    trace_chunk_tree(&root.chunk, visit);
                }
            }
        });
        VM2_FUNCTIONS.with(|functions| {
            if let Ok(functions) = functions.try_borrow() {
                for template in functions.values() {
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
    fn enter(chunk: &Rc<Chunk>, stack: &[Value]) -> Self {
        crux::heap::register_root_source(&VM2_ROOTS);
        ACTIVE_ROOTS.with(|roots| {
            roots.borrow_mut().push(ActiveRoot {
                stack: (stack.as_ptr(), stack.len()),
                chunk: Rc::clone(chunk),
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

fn sync_stack_root(stack: &[Value]) {
    ACTIVE_ROOTS.with(|roots| {
        let mut roots = roots.borrow_mut();
        if let Some(root) = roots.last_mut() {
            root.stack = (stack.as_ptr(), stack.len());
        }
    });
}
