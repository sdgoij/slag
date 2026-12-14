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
    CallCell, Chunk, FunctionCreation, FunctionSource, FunctionTemplate, GlobalName,
    IntBindingTarget, MemberCell, SuperKind, SuperStep, op,
};

/// Run a compiled script body to completion and return the completion value.
pub fn run(agent: &mut crate::agent::Agent, chunk: Chunk) -> Result<Value, JsError> {
    let root = Rc::new(chunk);
    let base_env = agent.running_context()?.lexical_environment;
    let strict = root.strict;
    let registers = (root.registers as usize).max(1);
    let stack = vec![Value::Undefined; registers];
    let ints = vec![0i32; registers];
    let _root_guard = ActiveRootGuard::enter(&root, &stack);
    let mut state = ExecState {
        stack,
        ints,
        frames: vec![Frame {
            chunk: Rc::clone(&root),
            ip: 0,
            base: 0,
            env: base_env,
            env_stack: Vec::new(),
            return_dest: 0,
            context_pushed: false,
            strict,
            int_region: None,
            int_valid: true,
            int_exit: 0,
            int_fallback: 0,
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
    int_region: Option<usize>,
    int_valid: bool,
    int_exit: usize,
    int_fallback: usize,
}

struct ExecState {
    stack: Vec<Value>,
    ints: Vec<i32>,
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
                let (atom, name) = global_name_of(state, frame_idx, index)?;
                let env = state.frames[frame_idx].env;
                if let Some(value) = global_cell_load(agent, &env, atom) {
                    state.stack[base + a] = value;
                } else {
                    let resolved = resolve_binding_from(env, &name, strict).and_then(|reference| {
                        let value = get_value(agent, &reference)?;
                        Ok((value, reference))
                    });
                    match resolved {
                        Ok((value, reference)) => {
                            update_global_cell(agent, &env, atom, &name, &reference, false);
                            state.stack[base + a] = value;
                        }
                        Err(error) => {
                            clear_global_cell(agent, atom);
                            return Err(error);
                        }
                    }
                }
            }
            op::STORE_GLOBAL => {
                let index = fetch_imm(state, frame_idx)?;
                let (atom, name) = global_name_of(state, frame_idx, index)?;
                let env = state.frames[frame_idx].env;
                let value = state.stack[base + a];
                match global_cell_store(agent, &env, atom, &name, value, strict) {
                    Ok(true) => {}
                    Ok(false) => match resolve_binding_from(env, &name, strict) {
                        Ok(reference) => {
                            put_value(agent, &reference, value)?;
                            clear_global_cell(agent, atom);
                        }
                        Err(error) => {
                            clear_global_cell(agent, atom);
                            return Err(error);
                        }
                    },
                    Err(error) => {
                        clear_global_cell(agent, atom);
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
                let ExecState { stack, frames, .. } = &mut *state;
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
                let ExecState { stack, frames, .. } = &mut *state;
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
                    state.ints.resize(new_len, 0);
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
                        int_region: None,
                        int_valid: true,
                        int_exit: 0,
                        int_fallback: 0,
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
                state.ints.truncate(returning.base);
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
                let ExecState { stack, frames, .. } = &mut *state;
                let frame = frames
                    .get(frame_idx)
                    .ok_or_else(|| malformed("no active frame"))?;
                let super_insn = frame
                    .chunk
                    .supers
                    .get(super_index)
                    .ok_or_else(|| malformed("superinstruction index out of range"))?;
                let mut ip = frame.ip;
                execute_super(agent, stack, &mut ip, frame, super_insn)?;
                frames[frame_idx].ip = ip;
            }
            op::INT_LOAD_IMM => {
                let immediate = fetch_imm(state, frame_idx)? as i32;
                state.ints[base + a] = immediate;
            }
            op::INT_MOVE => {
                state.ints[base + a] = state.ints[base + b];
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
            | op::INT_SHR => {
                let left = state.ints[base + b];
                let right = state.ints[base + c];
                let result = match opcode {
                    op::INT_ADD => left.checked_add(right),
                    op::INT_SUB => left.checked_sub(right),
                    op::INT_MUL => left.checked_mul(right).filter(|value| {
                        *value != 0 || !((left == 0 && right < 0) || (right == 0 && left < 0))
                    }),
                    op::INT_ADD_WRAP => Some(left.wrapping_add(right)),
                    op::INT_SUB_WRAP => Some(left.wrapping_sub(right)),
                    op::INT_BIT_AND => Some(left & right),
                    op::INT_BIT_OR => Some(left | right),
                    op::INT_BIT_XOR => Some(left ^ right),
                    op::INT_SHL => Some(left.wrapping_shl((right as u32) & 31)),
                    op::INT_SHR => Some(left.wrapping_shr((right as u32) & 31)),
                    _ => None,
                };
                if let Some(value) = result {
                    state.ints[base + a] = value;
                } else {
                    int_bail(state, frame_idx);
                }
            }
            op::INT_BIT_NOT => {
                state.ints[base + a] = !state.ints[base + b];
            }
            op::INT_NEG | op::INT_NEG_WRAP => {
                let value = state.ints[base + b];
                let result = if opcode == op::INT_NEG_WRAP {
                    Some(value.wrapping_neg())
                } else if value == 0 {
                    None
                } else {
                    value.checked_neg()
                };
                if let Some(value) = result {
                    state.ints[base + a] = value;
                } else {
                    int_bail(state, frame_idx);
                }
            }
            op::INT_INC | op::INT_DEC => {
                let value = state.ints[base + a];
                let result = if opcode == op::INT_INC {
                    value.checked_add(1)
                } else {
                    value.checked_sub(1)
                };
                if let Some(value) = result {
                    state.ints[base + a] = value;
                } else {
                    int_bail(state, frame_idx);
                }
            }
            op::INT_CMP_LT | op::INT_CMP_LE | op::INT_CMP_GT | op::INT_CMP_GE => {
                let left = state.ints[base + b];
                let right = state.ints[base + c];
                let result = match opcode {
                    op::INT_CMP_LT => left < right,
                    op::INT_CMP_LE => left <= right,
                    op::INT_CMP_GT => left > right,
                    _ => left >= right,
                };
                state.stack[base + a] = Value::Boolean(result);
            }
            op::INT_CHECK_TARGETS => {
                int_check_targets(state, frame_idx)?;
            }
            op::INT_ENTER => {
                int_enter(state, frame_idx)?;
            }
            op::INT_EXIT => {
                int_exit(state, frame_idx)?;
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

fn int_bail(state: &mut ExecState, frame_idx: usize) {
    let frame = &mut state.frames[frame_idx];
    frame.int_valid = false;
    frame.ip = frame.int_exit;
}

fn int32_of_value(value: Value) -> Option<i32> {
    let number = value.as_number()?;
    if !number.is_finite() || (number == 0.0 && number.is_sign_negative()) {
        return None;
    }
    if number < i32::MIN as f64 || number > i32::MAX as f64 || number.fract() != 0.0 {
        return None;
    }
    let value = number as i32;
    (value as f64 == number).then_some(value)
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

fn int_check_targets(state: &mut ExecState, frame_idx: usize) -> Result<(), JsError> {
    let index = fetch_imm(state, frame_idx)? as usize;
    let chunk = Rc::clone(&state.frames[frame_idx].chunk);
    let env = state.frames[frame_idx].env;
    let region = chunk
        .int_regions
        .get(index)
        .ok_or_else(|| malformed("int region index out of range"))?;
    for binding in &region.binds {
        if let IntBindingTarget::Global { name_index } = binding.target {
            let entry = chunk
                .global_names
                .get(name_index as usize)
                .ok_or_else(|| malformed("global name index out of range"))?;
            if !global_target_is_plain_data(&env, entry) {
                state.frames[frame_idx].ip = region.fallback as usize;
                return Ok(());
            }
        }
    }
    Ok(())
}

fn int_enter(state: &mut ExecState, frame_idx: usize) -> Result<(), JsError> {
    let index = fetch_imm(state, frame_idx)? as usize;
    let chunk = Rc::clone(&state.frames[frame_idx].chunk);
    let base = state.frames[frame_idx].base;
    let region = chunk
        .int_regions
        .get(index)
        .ok_or_else(|| malformed("int region index out of range"))?;
    let mut valid = true;
    for binding in &region.binds {
        let temp = binding.temp as usize;
        let Some(value) = int32_of_value(state.stack[base + temp]) else {
            valid = false;
            break;
        };
        state.ints[base + temp] = value;
    }
    let frame = &mut state.frames[frame_idx];
    if valid {
        frame.int_region = Some(index);
        frame.int_valid = true;
        frame.int_exit = region.exit as usize;
        frame.int_fallback = region.fallback as usize;
    } else {
        frame.int_region = None;
        frame.int_valid = false;
        frame.ip = region.fallback as usize;
    }
    Ok(())
}

fn int_exit(state: &mut ExecState, frame_idx: usize) -> Result<(), JsError> {
    let index = fetch_imm(state, frame_idx)? as usize;
    let chunk = Rc::clone(&state.frames[frame_idx].chunk);
    let base = state.frames[frame_idx].base;
    let fallback = state.frames[frame_idx].int_fallback;
    let active =
        state.frames[frame_idx].int_valid && state.frames[frame_idx].int_region == Some(index);
    if !active {
        let frame = &mut state.frames[frame_idx];
        frame.int_region = None;
        frame.int_valid = false;
        frame.ip = fallback;
        return Ok(());
    }
    let region = chunk
        .int_regions
        .get(index)
        .ok_or_else(|| malformed("int region index out of range"))?;
    let mut valid = true;
    for binding in &region.binds {
        let value = state.ints[base + binding.temp as usize];
        if int32_of_value(Value::Number(value as f64)) != Some(value) {
            valid = false;
            break;
        }
    }
    if !valid {
        let frame = &mut state.frames[frame_idx];
        frame.int_region = None;
        frame.int_valid = false;
        frame.ip = fallback;
        return Ok(());
    }
    for binding in &region.binds {
        let temp = binding.temp as usize;
        state.stack[base + temp] = Value::Number(state.ints[base + temp] as f64);
    }
    let frame = &mut state.frames[frame_idx];
    frame.int_region = None;
    Ok(())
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

#[inline(always)]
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
        crate::expr::apply_binary(agent, operator, &left, &right)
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

#[inline(always)]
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

#[inline(always)]
fn global_name_from_chunk(
    chunk: &Chunk,
    index: u32,
) -> Result<(crux::AtomId, Handle<JsString>), JsError> {
    let entry = chunk
        .global_names
        .get(index as usize)
        .copied()
        .ok_or_else(|| malformed("global name index out of range"))?;
    Ok((entry.atom, entry.name))
}

fn global_name_of(
    state: &ExecState,
    frame_idx: usize,
    index: u32,
) -> Result<(crux::AtomId, Handle<JsString>), JsError> {
    global_name_from_chunk(&state.frames[frame_idx].chunk, index)
}

#[inline(always)]
fn member_cell_at(chunk: &Chunk, site: usize) -> Option<MemberCell> {
    chunk.member_cells.get(site).map(std::cell::Cell::get)
}

fn env_identity(env: &EnvRef) -> usize {
    env.as_any().addr()
}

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

fn refresh_member_read_cell(
    agent: &crate::agent::Agent,
    object: &Handle<crux::object::JsObject>,
    atom: crux::AtomId,
    value: Value,
) {
    let index = crate::ir::Vm::member_cell_index(object.id, atom);
    let cell = agent.roots.member_value_cells[index].get();
    if cell.id == object.id && cell.name == atom {
        agent.roots.member_value_cells[index].set(crate::ir::MemberValueCell { value, ..cell });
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
    env: &EnvRef,
    atom: crux::AtomId,
    name: &JsString,
    reference: &Reference,
    for_store: bool,
) {
    let env_id = env_identity(env);
    if let ReferenceBase::Environment(resolved) = &reference.base
        && env_identity(resolved) == env_id
        && let EnvRecord::Global(global_env) = &**env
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

#[inline(always)]
fn global_cell_load(
    agent: &crate::agent::Agent,
    env: &EnvRef,
    atom: crux::AtomId,
) -> Option<Value> {
    let cell = agent.roots.global_value_cells[global_cell_index(atom)].get();
    if cell.name != atom {
        return None;
    }
    let EnvRecord::Global(global_env) = &**env else {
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
    env: &EnvRef,
    atom: crux::AtomId,
    name: &JsString,
    value: Value,
    strict: bool,
) -> Result<bool, JsError> {
    let cell = agent.roots.global_value_cells[global_cell_index(atom)].get();
    if cell.name != atom {
        return Ok(false);
    }
    let EnvRecord::Global(global_env) = &**env else {
        return Ok(false);
    };
    let object = &global_env.object;
    if cell.global_id != object.id || cell.generation != object.generation.get() {
        return Ok(false);
    }
    if cell.declarative != 0 {
        let Some(stored) = env.set_value_at(cell.slot as usize, name, value, strict)? else {
            return Ok(false);
        };
        refresh_global_cell_value(agent, atom, object, stored);
        return Ok(true);
    }
    let key = PropertyKey::String(atom);
    if !object.write_data_property_slot(&key, cell.slot as usize, value, None) {
        return Ok(false);
    }
    refresh_global_cell_value(agent, atom, object, value);
    refresh_member_read_cell(agent, object, atom, value);
    Ok(true)
}

#[derive(Clone, Copy)]
struct StepRegs {
    base: usize,
    a: usize,
    b: usize,
    c: usize,
}

#[inline(always)]
fn try_read_named_property(chunk: &Chunk, stack: &mut [Value], regs: StepRegs) -> bool {
    let base_value = stack[regs.base + regs.b];
    let Some(cell) = member_cell_at(chunk, regs.c) else {
        return false;
    };
    if cell.map_id == 0 {
        return false;
    }
    let Some(object) = base_value.as_object() else {
        return false;
    };
    if !object.map.get().is_some_and(|map| map.id() == cell.map_id) {
        return false;
    }
    let Some(value) = read_member_slot(&object, cell.slot) else {
        return false;
    };
    stack[regs.base + regs.a] = value;
    true
}

fn get_named_property(
    agent: &mut crate::agent::Agent,
    chunk: &Chunk,
    stack: &mut [Value],
    regs: StepRegs,
    name_index: u32,
) -> Result<(), JsError> {
    if try_read_named_property(chunk, stack, regs) {
        return Ok(());
    }
    get_named_property_slow(agent, chunk, stack, regs, name_index)
}

fn get_named_property_slow(
    agent: &mut crate::agent::Agent,
    chunk: &Chunk,
    stack: &mut [Value],
    regs: StepRegs,
    name_index: u32,
) -> Result<(), JsError> {
    let base = regs.base;
    let site = regs.c;
    let base_value = stack[base + regs.b];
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

#[inline]
fn read_member_slot(object: &Handle<crux::object::JsObject>, slot: usize) -> Option<Value> {
    if slot < INLINE_FIELDS {
        let value = object.in_fields[slot].get();
        return (!value.is_uninitialized()).then_some(value);
    }
    object.map_field(slot)
}

#[inline]
fn write_member_slot(object: &Handle<crux::object::JsObject>, slot: usize, value: Value) -> bool {
    if object.props_deferred.get() {
        if slot >= INLINE_FIELDS || object.in_fields[slot].get().is_uninitialized() {
            return false;
        }
        crux::heap::write_barrier(&**object, value);
        object.in_fields[slot].set(value);
        object.bump_generation();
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
    object.bump_generation();
    true
}

#[inline(always)]
fn super_load_global(
    agent: &mut crate::agent::Agent,
    chunk: &Chunk,
    env: EnvRef,
    stack: &mut [Value],
    base: usize,
    step: &SuperStep,
    strict: bool,
) -> Result<(), JsError> {
    let a = step.a as usize;
    let (atom, name) = global_name_from_chunk(chunk, step.imm)?;
    if let Some(value) = global_cell_load(agent, &env, atom) {
        stack[base + a] = value;
    } else {
        let resolved = resolve_binding_from(env, &name, strict).and_then(|reference| {
            let value = get_value(agent, &reference)?;
            Ok((value, reference))
        });
        match resolved {
            Ok((value, reference)) => {
                update_global_cell(agent, &env, atom, &name, &reference, false);
                stack[base + a] = value;
            }
            Err(error) => {
                clear_global_cell(agent, atom);
                return Err(error);
            }
        }
    }
    Ok(())
}

#[inline(always)]
fn super_store_global(
    agent: &mut crate::agent::Agent,
    chunk: &Chunk,
    env: EnvRef,
    stack: &mut [Value],
    base: usize,
    step: &SuperStep,
    strict: bool,
) -> Result<(), JsError> {
    let a = step.a as usize;
    let (atom, name) = global_name_from_chunk(chunk, step.imm)?;
    let value = stack[base + a];
    match global_cell_store(agent, &env, atom, &name, value, strict) {
        Ok(true) => Ok(()),
        Ok(false) => match resolve_binding_from(env, &name, strict) {
            Ok(reference) => {
                put_value(agent, &reference, value)?;
                clear_global_cell(agent, atom);
                Ok(())
            }
            Err(error) => {
                clear_global_cell(agent, atom);
                Err(error)
            }
        },
        Err(error) => {
            clear_global_cell(agent, atom);
            Err(error)
        }
    }
}

#[inline(always)]
fn super_fast_binary(
    agent: &mut crate::agent::Agent,
    stack: &mut [Value],
    base: usize,
    step: &SuperStep,
    operator: BinaryOp,
) -> Result<(), JsError> {
    fast_binary(
        agent,
        stack,
        base + step.a as usize,
        base + step.b as usize,
        base + step.c as usize,
        operator,
    )
}

#[inline(always)]
fn super_load_imm(stack: &mut [Value], base: usize, step: &SuperStep) {
    stack[base + step.a as usize] = Value::Number((step.imm as i32) as f64);
}

#[inline(always)]
fn super_load_undefined(stack: &mut [Value], base: usize, step: &SuperStep) {
    stack[base + step.a as usize] = Value::Undefined;
}

#[inline(always)]
fn super_move(stack: &mut [Value], base: usize, step: &SuperStep) {
    stack[base + step.a as usize] = stack[base + step.b as usize];
}

#[inline(always)]
fn super_get_named_property(
    agent: &mut crate::agent::Agent,
    chunk: &Chunk,
    stack: &mut [Value],
    base: usize,
    step: &SuperStep,
) -> Result<(), JsError> {
    let regs = StepRegs {
        base,
        a: step.a as usize,
        b: step.b as usize,
        c: step.c as usize,
    };
    if try_read_named_property(chunk, stack, regs) {
        return Ok(());
    }
    get_named_property_slow(agent, chunk, stack, regs, step.imm)
}

#[inline(always)]
fn super_set_named_property(
    agent: &mut crate::agent::Agent,
    chunk: &Chunk,
    stack: &mut [Value],
    base: usize,
    step: &SuperStep,
    strict: bool,
) -> Result<(), JsError> {
    let regs = StepRegs {
        base,
        a: step.a as usize,
        b: step.b as usize,
        c: step.c as usize,
    };
    set_named_property(agent, chunk, stack, regs, step.imm, strict)
}

#[inline(always)]
fn super_get_index(
    agent: &mut crate::agent::Agent,
    stack: &mut [Value],
    base: usize,
    step: &SuperStep,
) -> Result<(), JsError> {
    let regs = StepRegs {
        base,
        a: step.a as usize,
        b: step.b as usize,
        c: step.c as usize,
    };
    get_indexed_property(agent, stack, regs)
}

#[inline(always)]
fn super_inc(
    agent: &mut crate::agent::Agent,
    stack: &mut [Value],
    base: usize,
    step: &SuperStep,
) -> Result<(), JsError> {
    let a = step.a as usize;
    stack[base + a] = update_value(agent, stack[base + a], true)?;
    Ok(())
}

fn super_jump_if_false(stack: &[Value], base: usize, step: &SuperStep) -> bool {
    !crux::convert::to_boolean(&stack[base + step.a as usize])
}

fn super_jump_if_true(stack: &[Value], base: usize, step: &SuperStep) -> bool {
    crux::convert::to_boolean(&stack[base + step.a as usize])
}

fn execute_super(
    agent: &mut crate::agent::Agent,
    stack: &mut [Value],
    ip: &mut usize,
    frame: &Frame,
    super_insn: &super::bytecode::SuperInsn,
) -> Result<(), JsError> {
    let base = frame.base;
    let env = frame.env;
    let strict = frame.strict;
    let chunk = &frame.chunk;
    let steps = &super_insn.steps;
    match super_insn.kind {
        SuperKind::GlobalGlobalImmAndIndexAddStoreMoveMove => {
            super_load_global(agent, chunk, env, stack, base, &steps[0], strict)?;
            super_load_global(agent, chunk, env, stack, base, &steps[1], strict)?;
            super_load_imm(stack, base, &steps[2]);
            super_fast_binary(agent, stack, base, &steps[3], BinaryOp::BitAnd)?;
            super_get_index(agent, stack, base, &steps[4])?;
            super_fast_binary(agent, stack, base, &steps[5], BinaryOp::Add)?;
            super_store_global(agent, chunk, env, stack, base, &steps[6], strict)?;
            super_move(stack, base, &steps[7]);
            super_move(stack, base, &steps[8]);
        }
        SuperKind::GlobalMoveGetPropGlobalImmAndMove => {
            super_load_global(agent, chunk, env, stack, base, &steps[0], strict)?;
            super_move(stack, base, &steps[1]);
            super_get_named_property(agent, chunk, stack, base, &steps[2])?;
            super_load_global(agent, chunk, env, stack, base, &steps[3], strict)?;
            super_load_imm(stack, base, &steps[4]);
            super_fast_binary(agent, stack, base, &steps[5], BinaryOp::BitAnd)?;
            super_move(stack, base, &steps[6]);
        }
        SuperKind::GlobalGlobalAddImmOrStoreMoveMove => {
            super_load_global(agent, chunk, env, stack, base, &steps[0], strict)?;
            super_load_global(agent, chunk, env, stack, base, &steps[1], strict)?;
            super_fast_binary(agent, stack, base, &steps[2], BinaryOp::Add)?;
            super_load_imm(stack, base, &steps[3]);
            super_fast_binary(agent, stack, base, &steps[4], BinaryOp::BitOr)?;
            super_store_global(agent, chunk, env, stack, base, &steps[5], strict)?;
            super_move(stack, base, &steps[6]);
            super_move(stack, base, &steps[7]);
        }
        SuperKind::GlobalGlobalImmAddSetPropMoveMove => {
            super_load_global(agent, chunk, env, stack, base, &steps[0], strict)?;
            super_load_global(agent, chunk, env, stack, base, &steps[1], strict)?;
            super_load_imm(stack, base, &steps[2]);
            super_fast_binary(agent, stack, base, &steps[3], BinaryOp::Add)?;
            super_set_named_property(agent, chunk, stack, base, &steps[4], strict)?;
            super_move(stack, base, &steps[5]);
            super_move(stack, base, &steps[6]);
        }
        SuperKind::GlobalMoveUndefinedGlobalMoveGlobalMove => {
            super_load_global(agent, chunk, env, stack, base, &steps[0], strict)?;
            super_move(stack, base, &steps[1]);
            super_load_undefined(stack, base, &steps[2]);
            super_load_global(agent, chunk, env, stack, base, &steps[3], strict)?;
            super_move(stack, base, &steps[4]);
            super_load_global(agent, chunk, env, stack, base, &steps[5], strict)?;
            super_move(stack, base, &steps[6]);
        }
        SuperKind::GlobalMoveIncStoreJump => {
            super_load_global(agent, chunk, env, stack, base, &steps[0], strict)?;
            super_move(stack, base, &steps[1]);
            super_inc(agent, stack, base, &steps[2])?;
            super_store_global(agent, chunk, env, stack, base, &steps[3], strict)?;
            *ip = steps[4].imm as usize;
        }
        SuperKind::ImmOrStoreMoveMove => {
            super_load_imm(stack, base, &steps[0]);
            super_fast_binary(agent, stack, base, &steps[1], BinaryOp::BitOr)?;
            super_store_global(agent, chunk, env, stack, base, &steps[2], strict)?;
            super_move(stack, base, &steps[3]);
            super_move(stack, base, &steps[4]);
        }
        SuperKind::GlobalGlobalSetPropMoveMove => {
            super_load_global(agent, chunk, env, stack, base, &steps[0], strict)?;
            super_load_global(agent, chunk, env, stack, base, &steps[1], strict)?;
            super_set_named_property(agent, chunk, stack, base, &steps[2], strict)?;
            super_move(stack, base, &steps[3]);
            super_move(stack, base, &steps[4]);
        }
        SuperKind::AddStoreMoveMove => {
            super_fast_binary(agent, stack, base, &steps[0], BinaryOp::Add)?;
            super_store_global(agent, chunk, env, stack, base, &steps[1], strict)?;
            super_move(stack, base, &steps[2]);
            super_move(stack, base, &steps[3]);
        }
        SuperKind::GlobalImmLtJumpIfFalse => {
            super_load_global(agent, chunk, env, stack, base, &steps[0], strict)?;
            super_load_imm(stack, base, &steps[1]);
            super_fast_binary(agent, stack, base, &steps[2], BinaryOp::LessThan)?;
            if super_jump_if_false(stack, base, &steps[3]) {
                *ip = steps[3].imm as usize;
            }
        }
        SuperKind::GlobalImmGtJumpIfFalse => {
            super_load_global(agent, chunk, env, stack, base, &steps[0], strict)?;
            super_load_imm(stack, base, &steps[1]);
            super_fast_binary(agent, stack, base, &steps[2], BinaryOp::GreaterThan)?;
            if super_jump_if_false(stack, base, &steps[3]) {
                *ip = steps[3].imm as usize;
            }
        }
        SuperKind::GlobalImmLeJumpIfFalse => {
            super_load_global(agent, chunk, env, stack, base, &steps[0], strict)?;
            super_load_imm(stack, base, &steps[1]);
            super_fast_binary(agent, stack, base, &steps[2], BinaryOp::LessEqual)?;
            if super_jump_if_false(stack, base, &steps[3]) {
                *ip = steps[3].imm as usize;
            }
        }
        SuperKind::GlobalImmGeJumpIfFalse => {
            super_load_global(agent, chunk, env, stack, base, &steps[0], strict)?;
            super_load_imm(stack, base, &steps[1]);
            super_fast_binary(agent, stack, base, &steps[2], BinaryOp::GreaterEqual)?;
            if super_jump_if_false(stack, base, &steps[3]) {
                *ip = steps[3].imm as usize;
            }
        }
        SuperKind::GlobalImmLtJumpIfTrue => {
            super_load_global(agent, chunk, env, stack, base, &steps[0], strict)?;
            super_load_imm(stack, base, &steps[1]);
            super_fast_binary(agent, stack, base, &steps[2], BinaryOp::LessThan)?;
            if super_jump_if_true(stack, base, &steps[3]) {
                *ip = steps[3].imm as usize;
            }
        }
        SuperKind::GlobalGlobalAddStore => {
            super_load_global(agent, chunk, env, stack, base, &steps[0], strict)?;
            super_load_global(agent, chunk, env, stack, base, &steps[1], strict)?;
            super_fast_binary(agent, stack, base, &steps[2], BinaryOp::Add)?;
            super_store_global(agent, chunk, env, stack, base, &steps[3], strict)?;
        }
        SuperKind::GlobalGlobalGetProp => {
            super_load_global(agent, chunk, env, stack, base, &steps[0], strict)?;
            super_load_global(agent, chunk, env, stack, base, &steps[1], strict)?;
            super_get_named_property(agent, chunk, stack, base, &steps[2])?;
        }
        SuperKind::GlobalGetPropAdd => {
            super_load_global(agent, chunk, env, stack, base, &steps[0], strict)?;
            super_get_named_property(agent, chunk, stack, base, &steps[1])?;
            super_fast_binary(agent, stack, base, &steps[2], BinaryOp::Add)?;
        }
        SuperKind::GlobalGetProp => {
            super_load_global(agent, chunk, env, stack, base, &steps[0], strict)?;
            super_get_named_property(agent, chunk, stack, base, &steps[1])?;
        }
        SuperKind::ImmAddStoreLocal => {
            super_load_imm(stack, base, &steps[0]);
            super_fast_binary(agent, stack, base, &steps[1], BinaryOp::Add)?;
            super_move(stack, base, &steps[2]);
        }
        SuperKind::LoadLocalAddStoreLocal => {
            super_move(stack, base, &steps[0]);
            super_fast_binary(agent, stack, base, &steps[1], BinaryOp::Add)?;
            super_move(stack, base, &steps[2]);
        }
        SuperKind::ImmOrStoreLocal => {
            super_load_imm(stack, base, &steps[0]);
            super_fast_binary(agent, stack, base, &steps[1], BinaryOp::BitOr)?;
            super_move(stack, base, &steps[2]);
        }
        SuperKind::LtJumpIfFalse => {
            super_fast_binary(agent, stack, base, &steps[0], BinaryOp::LessThan)?;
            if super_jump_if_false(stack, base, &steps[1]) {
                *ip = steps[1].imm as usize;
            }
        }
        SuperKind::GtJumpIfFalse => {
            super_fast_binary(agent, stack, base, &steps[0], BinaryOp::GreaterThan)?;
            if super_jump_if_false(stack, base, &steps[1]) {
                *ip = steps[1].imm as usize;
            }
        }
        SuperKind::LeJumpIfFalse => {
            super_fast_binary(agent, stack, base, &steps[0], BinaryOp::LessEqual)?;
            if super_jump_if_false(stack, base, &steps[1]) {
                *ip = steps[1].imm as usize;
            }
        }
        SuperKind::GeJumpIfFalse => {
            super_fast_binary(agent, stack, base, &steps[0], BinaryOp::GreaterEqual)?;
            if super_jump_if_false(stack, base, &steps[1]) {
                *ip = steps[1].imm as usize;
            }
        }
        SuperKind::LtJumpIfTrue => {
            super_fast_binary(agent, stack, base, &steps[0], BinaryOp::LessThan)?;
            if super_jump_if_true(stack, base, &steps[1]) {
                *ip = steps[1].imm as usize;
            }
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
    for entry in &chunk.global_names {
        entry.name.trace(visit);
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
        update_global_cell(&agent, &env, atom, &name, &reference, false);
        assert_eq!(value, Value::Number(1.0));
        assert_eq!(
            global_cell_load(&agent, &env, atom),
            Some(Value::Number(1.0))
        );

        let other = JsString::from_utf8("cached_global_other");
        env.create_global_var_binding(&other, false)
            .expect("a second global var binding");
        env.set_mutable_binding(&other, Value::Number(2.0), false)
            .expect("the second value");
        assert_eq!(global_cell_load(&agent, &env, atom), None);
        let reference = resolve_binding_from(env, &name, false).expect("a reference");
        update_global_cell(&agent, &env, atom, &name, &reference, false);
        assert_eq!(
            global_cell_load(&agent, &env, atom),
            Some(Value::Number(1.0))
        );

        assert!(
            env.delete_binding(&name)
                .expect("deleting the cached global")
        );
        assert_eq!(global_cell_load(&agent, &env, atom), None);
    }

    fn chunk_with_member_cell() -> Chunk {
        Chunk {
            code: Vec::new(),
            consts: vec![Value::String(Handle::new(JsString::from_utf8("x")))],
            registers: 4,
            strict: false,
            params: 0,
            scopes: Vec::new(),
            functions: Vec::new(),
            hoisted: Vec::new(),
            member_cells: vec![std::cell::Cell::new(MemberCell::default())],
            global_names: Vec::new(),
            call_cells: Vec::new(),
            call_templates: std::cell::RefCell::new(Vec::new()),
            supers: Vec::new(),
            int_regions: Vec::new(),
        }
    }

    #[test]
    fn member_guard_invalidates_on_shape_delete_and_prototype_changes() {
        let mut agent = crate::agent::Agent::new();
        agent.initialize_host_defined_realm().expect("a realm");
        let chunk = chunk_with_member_cell();
        let name = JsString::from_utf8("x");
        let object = <crux::object::JsObject>::ordinary_object_create(None);
        object
            .create_data_property(&name, Value::Number(1.0))
            .expect("own x");
        let mut stack = [Value::Undefined; 4];
        stack[0] = Value::Object(object);
        let regs = StepRegs {
            base: 0,
            a: 1,
            b: 0,
            c: 0,
        };
        get_named_property(&mut agent, &chunk, &mut stack, regs, 0).expect("first read");
        assert_eq!(stack[1], Value::Number(1.0));
        let first_map = member_cell_at(&chunk, 0).expect("cell").map_id;
        assert_ne!(first_map, 0);

        object
            .create_data_property(&JsString::from_utf8("y"), Value::Number(2.0))
            .expect("shape change");
        get_named_property(&mut agent, &chunk, &mut stack, regs, 0).expect("shape read");
        assert_eq!(stack[1], Value::Number(1.0));
        let changed_map = member_cell_at(&chunk, 0).expect("cell").map_id;
        assert_ne!(changed_map, first_map);

        object
            .delete_key(&PropertyKey::from_js_string(&JsString::from_utf8("x")))
            .expect("delete x");
        get_named_property(&mut agent, &chunk, &mut stack, regs, 0).expect("deleted read");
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
        get_named_property(&mut agent, &chunk, &mut stack, regs, 0).expect("prototype read");
        assert_eq!(stack[1], Value::Number(4.0));
        object
            .delete_key(&PropertyKey::from_js_string(&name))
            .expect("delete own x");
        get_named_property(&mut agent, &chunk, &mut stack, regs, 0).expect("inherited read");
        assert_eq!(stack[1], Value::Number(9.0));
        assert_eq!(member_cell_at(&chunk, 0).expect("cell").map_id, 0);
    }

    #[test]
    fn member_guard_declines_accessor_and_non_plain_receivers() {
        let mut agent = crate::agent::Agent::new();
        agent.initialize_host_defined_realm().expect("a realm");
        let chunk = chunk_with_member_cell();
        let name = JsString::from_utf8("x");
        let key = PropertyKey::from_js_string(&name);
        let mut stack = [Value::Undefined; 4];
        let regs = StepRegs {
            base: 0,
            a: 1,
            b: 0,
            c: 0,
        };

        let accessor = <crux::object::JsObject>::ordinary_object_create(None);
        accessor
            .define_property_key(
                &key,
                &crux::property::PropertyDescriptor::accessor(None, None),
            )
            .expect("an accessor");
        stack[0] = Value::Object(accessor);
        get_named_property(&mut agent, &chunk, &mut stack, regs, 0).expect("accessor read");
        assert_eq!(stack[1], Value::Undefined);
        assert_eq!(member_cell_at(&chunk, 0).expect("cell").map_id, 0);

        let array = <crux::object::JsObject>::array_create(None, 0.0).expect("an array");
        array
            .create_data_property(&name, Value::Number(6.0))
            .expect("array x");
        stack[0] = Value::Object(array);
        get_named_property(&mut agent, &chunk, &mut stack, regs, 0).expect("array read");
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
