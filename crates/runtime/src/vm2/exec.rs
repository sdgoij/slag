//! The VM2 dispatch loop.
//!
//! One `match` over the opcodes in [`super::bytecode::op`] over a contiguous
//! register window. The window is a `Vec<Value>` registered with the collector
//! as a [`RootSource`] for the whole run, so a builtin that allocates cannot
//! sweep a value that only a register holds. Calls reuse
//! `crate::function::call`, so a callee body runs on the existing `Step`/JIT
//! machinery rather than being recompiled by VM2.

use crux::error::{ErrorKind, JsError};
use crux::handle::Handle;
use crux::heap::{GcAny, RootSource, Trace};
use crux::property::PropertyKey;
use crux::string::JsString;
use crux::value::{Value, ValueKind};
use syntax::ast::{BinaryOp, UnaryOp};

use crate::context::{Reference, ReferenceBase};

use super::bytecode::{Chunk, op};

/// Run a compiled script body to completion and return the completion value.
pub fn run(agent: &mut crate::agent::Agent, chunk: &Chunk) -> Result<Value, JsError> {
    let mut registers = vec![Value::Undefined; chunk.registers as usize];
    let _roots = FrameRootGuard::enter(chunk, &registers);
    let code = chunk.code.as_slice();
    let mut ip = 0usize;
    loop {
        let Some(&word) = code.get(ip) else {
            return Ok(registers[0]);
        };
        ip += 1;
        let (opcode, a, b, c) = super::bytecode::unpack(word);
        let a = a as usize;
        let b = b as usize;
        let c = c as usize;
        match opcode {
            op::LOAD_CONST => {
                let index = fetch(code, &mut ip)? as usize;
                let value = chunk
                    .consts
                    .get(index)
                    .copied()
                    .ok_or_else(|| malformed("constant index out of range"))?;
                registers[a] = value;
            }
            op::LOAD_IMM => {
                let immediate = fetch(code, &mut ip)? as i32;
                registers[a] = Value::Number(immediate as f64);
            }
            op::LOAD_UNDEFINED => registers[a] = Value::Undefined,
            op::LOAD_NULL => registers[a] = Value::Null,
            op::LOAD_TRUE => registers[a] = Value::Boolean(true),
            op::LOAD_FALSE => registers[a] = Value::Boolean(false),
            op::MOVE | op::LOAD_LOCAL | op::STORE_LOCAL => registers[a] = registers[b],
            op::LOAD_GLOBAL => {
                let index = fetch(code, &mut ip)?;
                let name = name_of(chunk, index)?;
                let reference = crate::context::resolve_binding(agent, &name, chunk.strict)?;
                registers[a] = crate::context::get_value(agent, &reference)?;
            }
            op::STORE_GLOBAL => {
                let index = fetch(code, &mut ip)?;
                let name = name_of(chunk, index)?;
                let value = registers[a];
                let reference = crate::context::resolve_binding(agent, &name, chunk.strict)?;
                crate::context::put_value(agent, &reference, value)?;
            }
            op::ADD => binary(agent, &mut registers, a, b, c, BinaryOp::Add)?,
            op::SUB => binary(agent, &mut registers, a, b, c, BinaryOp::Sub)?,
            op::MUL => binary(agent, &mut registers, a, b, c, BinaryOp::Mul)?,
            op::DIV => binary(agent, &mut registers, a, b, c, BinaryOp::Div)?,
            op::REM => binary(agent, &mut registers, a, b, c, BinaryOp::Rem)?,
            op::EXP => binary(agent, &mut registers, a, b, c, BinaryOp::Exp)?,
            op::BIT_AND => binary(agent, &mut registers, a, b, c, BinaryOp::BitAnd)?,
            op::BIT_OR => binary(agent, &mut registers, a, b, c, BinaryOp::BitOr)?,
            op::BIT_XOR => binary(agent, &mut registers, a, b, c, BinaryOp::BitXor)?,
            op::SHL => binary(agent, &mut registers, a, b, c, BinaryOp::LeftShift)?,
            op::SHR => binary(agent, &mut registers, a, b, c, BinaryOp::RightShift)?,
            op::USHR => binary(agent, &mut registers, a, b, c, BinaryOp::UnsignedRightShift)?,
            op::LT => binary(agent, &mut registers, a, b, c, BinaryOp::LessThan)?,
            op::GT => binary(agent, &mut registers, a, b, c, BinaryOp::GreaterThan)?,
            op::LE => binary(agent, &mut registers, a, b, c, BinaryOp::LessEqual)?,
            op::GE => binary(agent, &mut registers, a, b, c, BinaryOp::GreaterEqual)?,
            op::EQ => binary(agent, &mut registers, a, b, c, BinaryOp::Equal)?,
            op::NE => binary(agent, &mut registers, a, b, c, BinaryOp::NotEqual)?,
            op::STRICT_EQ => binary(agent, &mut registers, a, b, c, BinaryOp::StrictEqual)?,
            op::STRICT_NE => binary(agent, &mut registers, a, b, c, BinaryOp::StrictNotEqual)?,
            op::IN => binary(agent, &mut registers, a, b, c, BinaryOp::In)?,
            op::INSTANCEOF => binary(agent, &mut registers, a, b, c, BinaryOp::Instanceof)?,
            op::NEG => unary(agent, &mut registers, a, b, UnaryOp::Minus)?,
            op::PLUS => unary(agent, &mut registers, a, b, UnaryOp::Plus)?,
            op::BIT_NOT => unary(agent, &mut registers, a, b, UnaryOp::BitNot)?,
            op::NOT => unary(agent, &mut registers, a, b, UnaryOp::Not)?,
            op::TYPEOF => registers[a] = type_name_value(registers[b]),
            op::TYPEOF_NAME => {
                let index = fetch(code, &mut ip)?;
                let name = name_of(chunk, index)?;
                let reference = crate::context::resolve_binding(agent, &name, chunk.strict)?;
                let value = if matches!(reference.base, ReferenceBase::Unresolvable) {
                    Value::Undefined
                } else {
                    crate::context::get_value(agent, &reference)?
                };
                registers[a] = type_name_value(value);
            }
            op::JUMP => {
                ip = fetch(code, &mut ip)? as usize;
            }
            op::JUMP_IF_FALSE => {
                let target = fetch(code, &mut ip)? as usize;
                if !crux::convert::to_boolean(&registers[a]) {
                    ip = target;
                }
            }
            op::JUMP_IF_TRUE => {
                let target = fetch(code, &mut ip)? as usize;
                if crux::convert::to_boolean(&registers[a]) {
                    ip = target;
                }
            }
            op::JUMP_IF_NOT_NULLISH => {
                let target = fetch(code, &mut ip)? as usize;
                if !matches!(registers[a].kind(), ValueKind::Undefined | ValueKind::Null) {
                    ip = target;
                }
            }
            op::GET_PROP_NAME => {
                let index = fetch(code, &mut ip)?;
                let name = name_of(chunk, index)?;
                let key = PropertyKey::from_js_string(&name);
                let base = registers[b];
                registers[a] = crate::context::get_property_key(agent, &base, &key, base)?;
            }
            op::GET_PROP_COMPUTED => {
                let key = crate::context::to_property_key(agent, &registers[c])?;
                let base = registers[b];
                registers[a] = crate::context::get_property_key(agent, &base, &key, base)?;
            }
            op::SET_PROP_NAME => {
                let index = fetch(code, &mut ip)?;
                let name = name_of(chunk, index)?;
                let key = PropertyKey::from_js_string(&name);
                put_property(agent, registers[a], key, registers[b], chunk.strict)?;
            }
            op::SET_PROP_COMPUTED => {
                let key = crate::context::to_property_key(agent, &registers[b])?;
                put_property(agent, registers[a], key, registers[c], chunk.strict)?;
            }
            op::NEW_OBJECT => {
                let proto = agent
                    .current_realm()?
                    .intrinsics
                    .get("%Object.prototype%")
                    .and_then(|value| crate::context::as_object(&value));
                registers[a] = Value::Object(crux::object::JsObject::ordinary_object_create(proto));
            }
            op::NEW_ARRAY => {
                let start = b;
                let count = c;
                let end = start + count;
                let values = registers
                    .get(start..end)
                    .ok_or_else(|| malformed("array element range out of bounds"))?;
                registers[a] = crate::builtins::array::array_from_values(agent, values)?;
            }
            op::GET_INDEX => {
                let base = registers[b];
                let index = registers[c];
                let key = index_key(agent, index)?;
                registers[a] = crate::context::get_property_key(agent, &base, &key, base)?;
            }
            op::SET_INDEX => {
                let index = registers[b];
                let key = index_key(agent, index)?;
                put_property(agent, registers[a], key, registers[c], chunk.strict)?;
            }
            op::INC => registers[a] = update_value(agent, registers[a], true)?,
            op::DEC => registers[a] = update_value(agent, registers[a], false)?,
            op::CALL => {
                let block = b;
                let callee = registers[block];
                let this = registers[block + 1];
                let start = block + 2;
                let end = start + c;
                let arguments = registers
                    .get(start..end)
                    .ok_or_else(|| malformed("call argument range out of bounds"))?;
                registers[a] = crate::function::call(agent, &callee, this, arguments)?;
            }
            op::RETURN => return Ok(registers[a]),
            op::THROW => return Err(crate::flow::uncaught_error(registers[a])),
            _ => return Err(malformed("unknown opcode")),
        }
    }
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
    crate::context::put_value(agent, &reference, value)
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

fn fetch(code: &[u32], ip: &mut usize) -> Result<u32, JsError> {
    let word = code
        .get(*ip)
        .copied()
        .ok_or_else(|| malformed("truncated instruction"))?;
    *ip += 1;
    Ok(word)
}

fn name_of(chunk: &Chunk, index: u32) -> Result<Handle<JsString>, JsError> {
    chunk
        .consts
        .get(index as usize)
        .and_then(|value| value.as_string())
        .ok_or_else(|| malformed("global name is not a pooled string"))
}

fn malformed(reason: &str) -> JsError {
    JsError::new(
        ErrorKind::SyntaxError,
        format!("VM2 bytecode is malformed: {reason}"),
    )
}

/// One active register window's slice addresses, reported to the collector.
struct FrameSlice {
    constants: (*const Value, usize),
    registers: (*const Value, usize),
}

thread_local! {
    static ACTIVE_FRAMES: std::cell::RefCell<Vec<FrameSlice>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

struct FrameRootSource;

impl RootSource for FrameRootSource {
    fn roots(&self, visit: &mut dyn FnMut(GcAny)) {
        ACTIVE_FRAMES.with(|frames| {
            for frame in frames.borrow().iter() {
                trace_slice(frame.constants, visit);
                trace_slice(frame.registers, visit);
            }
        });
    }
}

fn trace_slice(slice: (*const Value, usize), visit: &mut dyn FnMut(GcAny)) {
    let (pointer, length) = slice;
    if length == 0 {
        return;
    }
    // SAFETY: the guard pushes this slice for the duration of one `run` and
    // pops it before the backing `Vec`s are dropped; the heap never moves a
    // box, so tracing by address is the same contract `RootScope` uses.
    let values = unsafe { std::slice::from_raw_parts(pointer, length) };
    for value in values {
        value.trace(visit);
    }
}

static FRAME_ROOTS: FrameRootSource = FrameRootSource;

/// Roots the constant pool and the register window for the lifetime of a run.
struct FrameRootGuard;

impl FrameRootGuard {
    fn enter(chunk: &Chunk, registers: &[Value]) -> Self {
        crux::heap::register_root_source(&FRAME_ROOTS);
        ACTIVE_FRAMES.with(|frames| {
            frames.borrow_mut().push(FrameSlice {
                constants: (chunk.consts.as_ptr(), chunk.consts.len()),
                registers: (registers.as_ptr(), registers.len()),
            });
        });
        Self
    }
}

impl Drop for FrameRootGuard {
    fn drop(&mut self) {
        ACTIVE_FRAMES.with(|frames| {
            frames.borrow_mut().pop();
        });
    }
}
