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
use crux::object::{INLINE_FIELDS, ObjectKind, PropertyKind};
use crux::property::PropertyKey;
use crux::string::JsString;
use crux::value::{Value, ValueKind};
use syntax::ast::{BinaryOp, UnaryOp};

use crate::context::{
    ExecutionContext, Reference, ReferenceBase, get_value, initialize_referenced_binding,
    put_value, resolve_binding_from,
};
use crate::env::{EnvRecord, EnvRef, new_declarative_environment};

use super::bytecode::{
    CallCell, Chunk, FunctionCreation, FunctionSource, FunctionTemplate, GlobalCell, MemberCell, op,
};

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
                let site = c;
                let ExecState { stack, frames } = &mut *state;
                let chunk = &frames[frame_idx].chunk;
                if let Some(value) = global_cell_load(chunk, &env, &name, site) {
                    stack[base + a] = value;
                } else {
                    let resolved = resolve_binding_from(env, &name, strict).and_then(|reference| {
                        let value = get_value(agent, &reference)?;
                        Ok((value, reference))
                    });
                    match resolved {
                        Ok((value, reference)) => {
                            update_global_cell(chunk, site, &env, &name, &reference, false);
                            stack[base + a] = value;
                        }
                        Err(error) => {
                            clear_global_cell(chunk, site);
                            return Err(error);
                        }
                    }
                }
            }
            op::STORE_GLOBAL => {
                let index = fetch_imm(state, frame_idx)?;
                let name = name_of(state, frame_idx, index)?;
                let env = state.frames[frame_idx].env;
                let site = c;
                let ExecState { stack, frames } = &mut *state;
                let value = stack[base + a];
                let chunk = &frames[frame_idx].chunk;
                match global_cell_store(chunk, &env, &name, site, value, strict) {
                    Ok(true) => {}
                    Ok(false) => match resolve_binding_from(env, &name, strict) {
                        Ok(reference) => {
                            put_value(agent, &reference, value)?;
                            update_global_cell(chunk, site, &env, &name, &reference, true);
                        }
                        Err(error) => {
                            clear_global_cell(chunk, site);
                            return Err(error);
                        }
                    },
                    Err(error) => {
                        clear_global_cell(chunk, site);
                        return Err(error);
                    }
                }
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
            op::ADD_NUM => fast_binary(
                agent,
                &mut state.stack,
                base + a,
                base + b,
                base + c,
                BinaryOp::Add,
            )?,
            op::SUB_NUM => fast_binary(
                agent,
                &mut state.stack,
                base + a,
                base + b,
                base + c,
                BinaryOp::Sub,
            )?,
            op::MUL_NUM => fast_binary(
                agent,
                &mut state.stack,
                base + a,
                base + b,
                base + c,
                BinaryOp::Mul,
            )?,
            op::DIV_NUM => fast_binary(
                agent,
                &mut state.stack,
                base + a,
                base + b,
                base + c,
                BinaryOp::Div,
            )?,
            op::REM_NUM => fast_binary(
                agent,
                &mut state.stack,
                base + a,
                base + b,
                base + c,
                BinaryOp::Rem,
            )?,
            op::EXP_NUM => fast_binary(
                agent,
                &mut state.stack,
                base + a,
                base + b,
                base + c,
                BinaryOp::Exp,
            )?,
            op::BIT_AND_NUM => fast_binary(
                agent,
                &mut state.stack,
                base + a,
                base + b,
                base + c,
                BinaryOp::BitAnd,
            )?,
            op::BIT_OR_NUM => fast_binary(
                agent,
                &mut state.stack,
                base + a,
                base + b,
                base + c,
                BinaryOp::BitOr,
            )?,
            op::BIT_XOR_NUM => fast_binary(
                agent,
                &mut state.stack,
                base + a,
                base + b,
                base + c,
                BinaryOp::BitXor,
            )?,
            op::SHL_NUM => fast_binary(
                agent,
                &mut state.stack,
                base + a,
                base + b,
                base + c,
                BinaryOp::LeftShift,
            )?,
            op::SHR_NUM => fast_binary(
                agent,
                &mut state.stack,
                base + a,
                base + b,
                base + c,
                BinaryOp::RightShift,
            )?,
            op::USHR_NUM => fast_binary(
                agent,
                &mut state.stack,
                base + a,
                base + b,
                base + c,
                BinaryOp::UnsignedRightShift,
            )?,
            op::LT_NUM => fast_binary(
                agent,
                &mut state.stack,
                base + a,
                base + b,
                base + c,
                BinaryOp::LessThan,
            )?,
            op::GT_NUM => fast_binary(
                agent,
                &mut state.stack,
                base + a,
                base + b,
                base + c,
                BinaryOp::GreaterThan,
            )?,
            op::LE_NUM => fast_binary(
                agent,
                &mut state.stack,
                base + a,
                base + b,
                base + c,
                BinaryOp::LessEqual,
            )?,
            op::GE_NUM => fast_binary(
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
                let ExecState { stack, frames } = &mut *state;
                let chunk = &frames[frame_idx].chunk;
                let regs = StepRegs { base, a, b, c };
                get_named_property(agent, chunk, stack, regs, index)?;
            }
            op::GET_PROP_COMPUTED => {
                let key = crate::context::to_property_key(agent, &state.stack[base + c])?;
                let base_value = state.stack[base + b];
                let value = crate::context::get_property_key(agent, &base_value, &key, base_value)?;
                state.stack[base + a] = value;
            }
            op::SET_PROP_NAME => {
                let index = fetch_imm(state, frame_idx)?;
                let ExecState { stack, frames } = &mut *state;
                let chunk = &frames[frame_idx].chunk;
                let regs = StepRegs { base, a, b, c };
                set_named_property(agent, chunk, stack, regs, index, strict)?;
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
                let regs = StepRegs { base, a, b, c };
                get_indexed_property(agent, &mut state.stack, regs)?;
            }
            op::SET_INDEX => {
                let regs = StepRegs { base, a, b, c };
                set_indexed_property(agent, &mut state.stack, regs, strict)?;
            }
            op::INC => {
                state.stack[base + a] = update_value(agent, state.stack[base + a], true)?;
            }
            op::DEC => {
                state.stack[base + a] = update_value(agent, state.stack[base + a], false)?;
            }
            op::CALL => {
                let site = fetch_imm(state, frame_idx)? as usize;
                let block = base + b;
                let argc = c;
                let callee = state.stack[block];
                let this = state.stack[block + 1];
                let args_start = block + 2;
                let args_end = args_start + argc;
                let resolved_chunk = {
                    let caller_chunk = &state.frames[frame_idx].chunk;
                    call_chunk_for(caller_chunk, site, &callee)
                };
                if let Some(chunk) = resolved_chunk {
                    let ValueKind::Function(function) = callee.kind() else {
                        return Err(malformed("VM2 function value is not a function"));
                    };
                    let fn_id = function.id();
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
            op::SUPER => {
                let super_index = fetch_imm(state, frame_idx)? as usize;
                let chunk = Rc::clone(&state.frames[frame_idx].chunk);
                let super_insn = chunk
                    .supers
                    .get(super_index)
                    .ok_or_else(|| malformed("superinstruction index out of range"))?;
                execute_super(agent, state, frame_idx, &chunk, super_insn)?;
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

fn clear_call_cell(chunk: &Chunk, site: usize) {
    if let Some(cell) = chunk.call_cells.get(site) {
        cell.set(CallCell::default());
    }
    if let Some(entry) = chunk.call_templates.borrow_mut().get_mut(site) {
        *entry = None;
    }
}

fn call_chunk_for(chunk: &Chunk, site: usize, callee: &Value) -> Option<Rc<Chunk>> {
    let ValueKind::Function(function) = callee.kind() else {
        clear_call_cell(chunk, site);
        return None;
    };
    let fn_id = function.id();
    if chunk
        .call_cells
        .get(site)
        .is_some_and(|cell| cell.get().fn_id == fn_id)
    {
        let cached = chunk.call_templates.borrow().get(site).cloned().flatten();
        if let Some(weak) = cached
            && let Some(resolved) = weak.upgrade()
        {
            return Some(resolved);
        }
    }
    let Some(template) = vm2_function_for(callee) else {
        clear_call_cell(chunk, site);
        return None;
    };
    let resolved = Rc::clone(&template.chunk);
    if let Some(cell) = chunk.call_cells.get(site) {
        cell.set(CallCell { fn_id });
    }
    if let Some(entry) = chunk.call_templates.borrow_mut().get_mut(site) {
        *entry = Some(Rc::downgrade(&resolved));
    }
    Some(resolved)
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

fn fast_binary(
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

fn fast_binary_value(
    agent: &mut crate::agent::Agent,
    operator: BinaryOp,
    left: Value,
    right: Value,
) -> Result<Value, JsError> {
    if let Some(value) = numeric_fast_binary_op(operator, left, right) {
        Ok(value)
    } else {
        crate::expr::apply_binary(agent, operator, &left, &right)
    }
}

fn fast_binary_operator(opcode: u8) -> Option<BinaryOp> {
    match opcode {
        op::ADD_NUM => Some(BinaryOp::Add),
        op::SUB_NUM => Some(BinaryOp::Sub),
        op::MUL_NUM => Some(BinaryOp::Mul),
        op::DIV_NUM => Some(BinaryOp::Div),
        op::REM_NUM => Some(BinaryOp::Rem),
        op::EXP_NUM => Some(BinaryOp::Exp),
        op::BIT_AND_NUM => Some(BinaryOp::BitAnd),
        op::BIT_OR_NUM => Some(BinaryOp::BitOr),
        op::BIT_XOR_NUM => Some(BinaryOp::BitXor),
        op::SHL_NUM => Some(BinaryOp::LeftShift),
        op::SHR_NUM => Some(BinaryOp::RightShift),
        op::USHR_NUM => Some(BinaryOp::UnsignedRightShift),
        op::LT_NUM => Some(BinaryOp::LessThan),
        op::GT_NUM => Some(BinaryOp::GreaterThan),
        op::LE_NUM => Some(BinaryOp::LessEqual),
        op::GE_NUM => Some(BinaryOp::GreaterEqual),
        _ => None,
    }
}

fn to_int32_number(number: f64) -> i32 {
    if (-2_147_483_648.0..=2_147_483_647.0).contains(&number) {
        number as i32
    } else {
        crux::convert::to_int32(number)
    }
}

fn to_uint32_number(number: f64) -> u32 {
    if (0.0..=4_294_967_295.0).contains(&number) {
        number as u32
    } else {
        crux::convert::to_uint32(number)
    }
}

fn numeric_fast_binary_op(operator: BinaryOp, left: Value, right: Value) -> Option<Value> {
    if matches!(operator, BinaryOp::Add | BinaryOp::Sub | BinaryOp::Mul)
        && let (Some(a), Some(b)) = (left.as_smi(), right.as_smi())
    {
        let result = match operator {
            BinaryOp::Add => a.checked_add(b),
            BinaryOp::Sub => a.checked_sub(b),
            BinaryOp::Mul => a.checked_mul(b),
            _ => None,
        };
        return result.map(|value| Value::Number(value as f64));
    }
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

fn name_from_chunk(chunk: &Chunk, index: u32) -> Result<Handle<JsString>, JsError> {
    chunk
        .consts
        .get(index as usize)
        .and_then(|value| value.as_string())
        .ok_or_else(|| malformed("name is not a pooled string"))
}

fn member_cell_at(chunk: &Chunk, site: usize) -> Option<MemberCell> {
    chunk.member_cells.get(site).map(std::cell::Cell::get)
}

fn global_cell_at(chunk: &Chunk, site: usize) -> Option<GlobalCell> {
    chunk.global_cells.get(site).map(std::cell::Cell::get)
}

fn set_global_cell(chunk: &Chunk, site: usize, cell: GlobalCell) {
    if let Some(slot) = chunk.global_cells.get(site) {
        slot.set(cell);
    }
}

fn clear_global_cell(chunk: &Chunk, site: usize) {
    set_global_cell(chunk, site, GlobalCell::default());
}

fn env_identity(env: &EnvRef) -> usize {
    env.as_any().addr()
}

fn declarative_of(env: &EnvRef) -> Option<&crate::env::DeclarativeEnv> {
    match &**env {
        EnvRecord::Declarative(declarative) => Some(declarative),
        EnvRecord::Function(function) => Some(&function.declarative),
        EnvRecord::Global(global) => Some(&global.declarative),
        EnvRecord::Module(module) => Some(&module.declarative),
        EnvRecord::Object(_) => None,
    }
}

fn declarative_cell_load(
    declarative: &crate::env::DeclarativeEnv,
    name: &JsString,
    slot: usize,
) -> Option<Value> {
    let bindings = declarative.bindings.borrow();
    let (stored_name, binding) = bindings.get(slot)?;
    if stored_name != name || binding.indirect.is_some() {
        return None;
    }
    binding.value
}

fn declarative_cell(
    env_id: usize,
    declarative: &crate::env::DeclarativeEnv,
    name: &JsString,
) -> Option<GlobalCell> {
    let slot = declarative.index_of(name)?;
    Some(GlobalCell {
        env_id,
        object_id: 0,
        map_id: 0,
        slot,
        atom: 0,
        named_version: 0,
    })
}

fn global_object_cell(
    env_id: usize,
    object: &Handle<crux::object::JsObject>,
    name: &JsString,
    for_store: bool,
) -> Option<GlobalCell> {
    if !matches!(object.kind, ObjectKind::Ordinary) {
        return None;
    }
    let map = object.map.get()?;
    let key = PropertyKey::from_js_string(name);
    let PropertyKey::String(atom) = key else {
        return None;
    };
    let slot = object.property_slot(&key)?;
    {
        let props = object.properties.borrow();
        let (stored, property) = props.get(slot)?;
        if *stored != key || !property.is_data() {
            return None;
        }
        if for_store && property.writable() != Some(true) {
            return None;
        }
    }
    Some(GlobalCell {
        env_id,
        object_id: object.id,
        map_id: map.id(),
        slot,
        atom,
        named_version: object.named_version.get(),
    })
}

fn update_global_cell(
    chunk: &Chunk,
    site: usize,
    env: &EnvRef,
    name: &JsString,
    reference: &Reference,
    for_store: bool,
) {
    let env_id = env_identity(env);
    let mut next = GlobalCell::default();
    if let ReferenceBase::Environment(resolved) = &reference.base
        && env_identity(resolved) == env_id
    {
        match &**env {
            EnvRecord::Global(global_env) => {
                if let Some(cell) = declarative_cell(env_id, &global_env.declarative, name) {
                    next = cell;
                } else if let Some(cell) =
                    global_object_cell(env_id, &global_env.object, name, for_store)
                {
                    next = cell;
                }
            }
            EnvRecord::Declarative(declarative) => {
                if let Some(cell) = declarative_cell(env_id, declarative, name) {
                    next = cell;
                }
            }
            EnvRecord::Function(function) => {
                if let Some(cell) = declarative_cell(env_id, &function.declarative, name) {
                    next = cell;
                }
            }
            EnvRecord::Module(module) => {
                if let Some(cell) = declarative_cell(env_id, &module.declarative, name) {
                    next = cell;
                }
            }
            EnvRecord::Object(_) => {}
        }
    }
    set_global_cell(chunk, site, next);
}

fn global_cell_load(chunk: &Chunk, env: &EnvRef, name: &JsString, site: usize) -> Option<Value> {
    let cell = global_cell_at(chunk, site)?;
    if cell.env_id == 0 || cell.env_id != env_identity(env) {
        return None;
    }
    if cell.map_id != 0 {
        let EnvRecord::Global(global_env) = &**env else {
            return None;
        };
        if global_env.declarative.index_of(name).is_some() {
            return None;
        }
        let object = &global_env.object;
        if object.id != cell.object_id || !matches!(object.kind, ObjectKind::Ordinary) {
            return None;
        }
        if object.named_version.get() != cell.named_version {
            return None;
        }
        if object.map.get().is_none_or(|map| map.id() != cell.map_id) {
            return None;
        }
        let props = object.properties.borrow();
        let (stored, property) = props.get(cell.slot)?;
        let PropertyKey::String(atom) = stored else {
            return None;
        };
        if *atom != cell.atom {
            return None;
        }
        match &property.kind {
            PropertyKind::Data { value, .. } => Some(*value),
            PropertyKind::Accessor { .. } => None,
        }
    } else {
        let declarative = declarative_of(env)?;
        declarative_cell_load(declarative, name, cell.slot)
    }
}

fn global_cell_store(
    chunk: &Chunk,
    env: &EnvRef,
    name: &JsString,
    site: usize,
    value: Value,
    strict: bool,
) -> Result<bool, JsError> {
    let Some(cell) = global_cell_at(chunk, site) else {
        return Ok(false);
    };
    if cell.env_id == 0 || cell.env_id != env_identity(env) {
        return Ok(false);
    }
    if cell.map_id != 0 {
        let EnvRecord::Global(global_env) = &**env else {
            return Ok(false);
        };
        if global_env.declarative.index_of(name).is_some() {
            return Ok(false);
        }
        let object = &global_env.object;
        if object.id != cell.object_id || !matches!(object.kind, ObjectKind::Ordinary) {
            return Ok(false);
        }
        if object.named_version.get() != cell.named_version {
            return Ok(false);
        }
        let Some(map) = object.map.get() else {
            return Ok(false);
        };
        if map.id() != cell.map_id {
            return Ok(false);
        }
        {
            let props = object.properties.borrow();
            let Some((stored, property)) = props.get(cell.slot) else {
                return Ok(false);
            };
            let PropertyKey::String(atom) = stored else {
                return Ok(false);
            };
            if *atom != cell.atom || property.writable() != Some(true) {
                return Ok(false);
            }
        }
        let key = PropertyKey::String(cell.atom);
        if !object.write_data_property_slot(&key, cell.slot, value, None) {
            return Ok(false);
        }
        object.bump_generation();
        return Ok(true);
    }
    let Some(declarative) = declarative_of(env) else {
        return Ok(false);
    };
    {
        let bindings = declarative.bindings.borrow();
        let Some((stored_name, binding)) = bindings.get(cell.slot) else {
            return Ok(false);
        };
        if stored_name != name || binding.indirect.is_some() || binding.value.is_none() {
            return Ok(false);
        }
    }
    if env.set_value_at(cell.slot, name, value, strict)?.is_none() {
        return Ok(false);
    }
    if let EnvRecord::Global(global_env) = &**env {
        global_env.object.bump_generation();
    }
    Ok(true)
}

struct StepRegs {
    base: usize,
    a: usize,
    b: usize,
    c: usize,
}

fn get_named_property(
    agent: &mut crate::agent::Agent,
    chunk: &Chunk,
    stack: &mut [Value],
    regs: StepRegs,
    name_index: u32,
) -> Result<(), JsError> {
    let base = regs.base;
    let site = regs.c;
    let base_value = stack[base + regs.b];
    if let Some(cell) = member_cell_at(chunk, site)
        && cell.map_id != 0
        && let Some(object) = base_value.as_object()
        && matches!(object.kind, ObjectKind::Ordinary)
        && object.map.get().is_some_and(|map| map.id() == cell.map_id)
        && let Some(value) = object.map_field(cell.slot)
    {
        stack[base + regs.a] = value;
        return Ok(());
    }
    let name = name_from_chunk(chunk, name_index)?;
    let key = PropertyKey::from_js_string(&name);
    let value = crate::context::get_property_key(agent, &base_value, &key, base_value)?;
    stack[base + regs.a] = value;
    update_member_cell(chunk, site, &base_value, &key, false);
    Ok(())
}

fn set_named_property(
    agent: &mut crate::agent::Agent,
    chunk: &Chunk,
    stack: &mut [Value],
    regs: StepRegs,
    name_index: u32,
    strict: bool,
) -> Result<(), JsError> {
    let base = regs.base;
    let site = regs.c;
    let base_value = stack[base + regs.a];
    let stored_value = stack[base + regs.b];
    if let Some(cell) = member_cell_at(chunk, site)
        && cell.map_id != 0
        && let Some(object) = base_value.as_object()
        && matches!(object.kind, ObjectKind::Ordinary)
        && object.map.get().is_some_and(|map| map.id() == cell.map_id)
        && write_member_slot(&object, cell.slot, stored_value)
    {
        return Ok(());
    }
    let name = name_from_chunk(chunk, name_index)?;
    let key = PropertyKey::from_js_string(&name);
    put_property(agent, base_value, key.clone(), stored_value, strict)?;
    update_member_cell(chunk, site, &base_value, &key, true);
    Ok(())
}

fn get_indexed_property(
    agent: &mut crate::agent::Agent,
    stack: &mut [Value],
    regs: StepRegs,
) -> Result<(), JsError> {
    let base = regs.base;
    let base_value = stack[base + regs.b];
    let index = stack[base + regs.c];
    if let Some(value) = dense_index_load(base_value, index) {
        stack[base + regs.a] = value;
        return Ok(());
    }
    let key = index_key(agent, index)?;
    let value = crate::context::get_property_key(agent, &base_value, &key, base_value)?;
    stack[base + regs.a] = value;
    Ok(())
}

fn set_indexed_property(
    agent: &mut crate::agent::Agent,
    stack: &mut [Value],
    regs: StepRegs,
    strict: bool,
) -> Result<(), JsError> {
    let base = regs.base;
    let base_value = stack[base + regs.a];
    let index = stack[base + regs.b];
    let stored = stack[base + regs.c];
    if dense_index_store(base_value, index, stored) {
        return Ok(());
    }
    let key = index_key(agent, index)?;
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
    chunk: &Chunk,
    site: usize,
    base: &Value,
    key: &PropertyKey,
    require_writable: bool,
) {
    let mut next = MemberCell::default();
    if let Some(object) = base.as_object()
        && matches!(object.kind, ObjectKind::Ordinary)
        && let Some(map) = object.map.get()
        && let Some(ordinal) = map.find(key)
        && let Some((_, slot, attrs)) = map.descriptor_at(ordinal)
        && (!require_writable || attrs.writable())
        && object.map_field(slot).is_some()
    {
        next = MemberCell {
            map_id: map.id(),
            slot,
        };
    }
    if let Some(cell) = chunk.member_cells.get(site) {
        cell.set(next);
    }
}

fn write_member_slot(object: &Handle<crux::object::JsObject>, slot: usize, value: Value) -> bool {
    if object.props_deferred.get() {
        if slot < INLINE_FIELDS && object.deferred_field_write_at(slot, value) {
            object.bump_generation();
            return true;
        }
        return false;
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
    object.bump_generation();
    true
}

fn execute_super(
    agent: &mut crate::agent::Agent,
    state: &mut ExecState,
    frame_idx: usize,
    chunk: &Chunk,
    super_insn: &super::bytecode::SuperInsn,
) -> Result<(), JsError> {
    let base = state.frames[frame_idx].base;
    let strict = state.frames[frame_idx].strict;
    let ExecState { stack, frames } = &mut *state;
    for step in super_insn.steps.iter() {
        let a = step.a as usize;
        let b = step.b as usize;
        let c = step.c as usize;
        match step.opcode {
            op::LOAD_CONST => {
                let value = chunk
                    .consts
                    .get(step.imm as usize)
                    .copied()
                    .ok_or_else(|| malformed("constant index out of range"))?;
                stack[base + a] = value;
            }
            op::LOAD_IMM => {
                stack[base + a] = Value::Number((step.imm as i32) as f64);
            }
            op::LOAD_UNDEFINED => stack[base + a] = Value::Undefined,
            op::LOAD_NULL => stack[base + a] = Value::Null,
            op::LOAD_TRUE => stack[base + a] = Value::Boolean(true),
            op::LOAD_FALSE => stack[base + a] = Value::Boolean(false),
            op::MOVE | op::LOAD_LOCAL | op::STORE_LOCAL => {
                stack[base + a] = stack[base + b];
            }
            op::LOAD_GLOBAL => {
                let name = name_from_chunk(chunk, step.imm)?;
                let env = frames[frame_idx].env;
                if let Some(value) = global_cell_load(chunk, &env, &name, c) {
                    stack[base + a] = value;
                } else {
                    let resolved = resolve_binding_from(env, &name, strict).and_then(|reference| {
                        let value = get_value(agent, &reference)?;
                        Ok((value, reference))
                    });
                    match resolved {
                        Ok((value, reference)) => {
                            update_global_cell(chunk, c, &env, &name, &reference, false);
                            stack[base + a] = value;
                        }
                        Err(error) => {
                            clear_global_cell(chunk, c);
                            return Err(error);
                        }
                    }
                }
            }
            op::STORE_GLOBAL => {
                let name = name_from_chunk(chunk, step.imm)?;
                let value = stack[base + a];
                let env = frames[frame_idx].env;
                match global_cell_store(chunk, &env, &name, c, value, strict) {
                    Ok(true) => {}
                    Ok(false) => match resolve_binding_from(env, &name, strict) {
                        Ok(reference) => {
                            put_value(agent, &reference, value)?;
                            update_global_cell(chunk, c, &env, &name, &reference, true);
                        }
                        Err(error) => {
                            clear_global_cell(chunk, c);
                            return Err(error);
                        }
                    },
                    Err(error) => {
                        clear_global_cell(chunk, c);
                        return Err(error);
                    }
                }
            }
            op::GET_PROP_NAME => {
                let regs = StepRegs { base, a, b, c };
                get_named_property(agent, chunk, stack, regs, step.imm)?;
            }
            op::SET_PROP_NAME => {
                let regs = StepRegs { base, a, b, c };
                set_named_property(agent, chunk, stack, regs, step.imm, strict)?;
            }
            op::GET_INDEX => {
                let regs = StepRegs { base, a, b, c };
                get_indexed_property(agent, stack, regs)?;
            }
            opcode @ op::ADD_NUM..=op::GE_NUM => {
                let operator =
                    fast_binary_operator(opcode).ok_or_else(|| malformed("unknown opcode"))?;
                fast_binary(agent, stack, base + a, base + b, base + c, operator)?;
            }
            op::INC => {
                stack[base + a] = update_value(agent, stack[base + a], true)?;
            }
            op::DEC => {
                stack[base + a] = update_value(agent, stack[base + a], false)?;
            }
            op::JUMP => {
                frames[frame_idx].ip = step.imm as usize;
                break;
            }
            op::JUMP_IF_FALSE => {
                if !crux::convert::to_boolean(&stack[base + a]) {
                    frames[frame_idx].ip = step.imm as usize;
                    break;
                }
            }
            op::JUMP_IF_TRUE => {
                if crux::convert::to_boolean(&stack[base + a]) {
                    frames[frame_idx].ip = step.imm as usize;
                    break;
                }
            }
            op::JUMP_IF_NOT_NULLISH => {
                if !matches!(
                    stack[base + a].kind(),
                    ValueKind::Undefined | ValueKind::Null
                ) {
                    frames[frame_idx].ip = step.imm as usize;
                    break;
                }
            }
            _ => return Err(malformed("unfused opcode in superinstruction")),
        }
    }
    Ok(())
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

    fn empty_chunk_with_global_cells(cells: usize) -> Chunk {
        Chunk {
            code: Vec::new(),
            consts: Vec::new(),
            registers: 1,
            strict: false,
            params: 0,
            scopes: Vec::new(),
            functions: Vec::new(),
            hoisted: Vec::new(),
            member_cells: Vec::new(),
            global_cells: (0..cells)
                .map(|_| std::cell::Cell::new(GlobalCell::default()))
                .collect(),
            call_cells: Vec::new(),
            call_templates: std::cell::RefCell::new(Vec::new()),
            supers: Vec::new(),
        }
    }

    #[test]
    fn global_cache_invalidates_on_shape_change_and_delete() {
        let mut agent = crate::agent::Agent::new();
        let realm = agent.initialize_host_defined_realm().expect("a realm");
        let env = realm.global_env();
        let name = JsString::from_utf8("cached_global");
        env.create_global_var_binding(&name, true)
            .expect("a global var binding");
        env.set_mutable_binding(&name, Value::Number(1.0), false)
            .expect("the initial value");
        let chunk = empty_chunk_with_global_cells(1);
        let reference = resolve_binding_from(env, &name, false).expect("a reference");
        let value = get_value(&mut agent, &reference).expect("the value");
        update_global_cell(&chunk, 0, &env, &name, &reference, false);
        assert_eq!(value, Value::Number(1.0));
        assert_ne!(global_cell_at(&chunk, 0).expect("a cell").map_id, 0);
        assert_eq!(
            global_cell_load(&chunk, &env, &name, 0),
            Some(Value::Number(1.0))
        );

        let other = JsString::from_utf8("cached_global_other");
        env.create_global_var_binding(&other, false)
            .expect("a second global var binding");
        env.set_mutable_binding(&other, Value::Number(2.0), false)
            .expect("the second value");
        assert_eq!(global_cell_load(&chunk, &env, &name, 0), None);
        let reference = resolve_binding_from(env, &name, false).expect("a reference");
        update_global_cell(&chunk, 0, &env, &name, &reference, false);
        assert_eq!(
            global_cell_load(&chunk, &env, &name, 0),
            Some(Value::Number(1.0))
        );

        assert!(
            env.delete_binding(&name)
                .expect("deleting the cached global")
        );
        assert_eq!(global_cell_load(&chunk, &env, &name, 0), None);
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
        assert!(
            numeric_fast_binary_op(BinaryOp::Add, Value::smi(i32::MAX), Value::smi(1),).is_none(),
            "an int32 overflow must fall back to the generic helper"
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
}
