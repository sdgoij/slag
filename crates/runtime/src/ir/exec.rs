//! The interpreter for the fixed-width core instruction set ([`super::isa`]).
//!
//! [`run_core`] is the core-ISA analogue of `Vm::run_inner_inner`: it drives an
//! instruction stream with the VM's instruction pointer and value stack, reusing
//! the same runtime helpers (`get_member_name`, `do_call_fast`,
//! `control_transfer`, `throw_machinery`, the iteration helpers, ...) so the two
//! representations cannot drift.
//!
//! Conventions this interpreter assumes the lowering uses:
//!
//! * The operand stack is [`Vm::stack`]; the "accumulator" is its top. Ops that
//!   produce the accumulator push, ops that consume it pop, exactly like the
//!   stack machine the `Step` stream already is.
//! * Atom operands are raw: the lowering stores the `AtomId` in `b` and traps
//!   when it does not fit `u16`, so there is no atom side table.
//! * `imm` jump displacements are relative to the instruction (`Inst::jump_target`);
//!   `imm` pool indices address [`CoreMeta::constants`] or a [`CoreTables`] side
//!   table; the loop targets in `ForIn*`/`ForOf*` and `Op::Switch`'s test
//!   target are absolute instruction indices.
//! * [`CoreTables::handlers`] is indexed by instruction, so the `try` machinery
//!   (`control_transfer`, `throw_machinery`) resumes at instruction boundaries.
//! * Call ops keep the VM's layouts: `Call`/`CallSlot`/`CallGlobal` take their
//!   arguments on the stack with an `undefined` receiver (slot/global callee) or
//!   `[this, callee, args..]` (accumulator callee); `Construct` takes
//!   `[callee, args..]`; `TailCall` takes `[this, callee, args..]`.
#![allow(dead_code)]

use crux::error::{ErrorKind, JsError};
use crux::handle::Handle;
use crux::property::PropertyKey;
use crux::string::JsString;
use crux::value::{Value, ValueKind};
use syntax::ast::{AssignOp, BinaryOp, PropertyName, Stmt, UnaryOp, UpdateOp};

use super::isa::{Inst, NONE, NONE_B, Op};
use super::*;
use crate::agent::Agent;
use crate::context::{Reference, ReferenceBase, get_new_target, resolve_binding, to_property_key};
use crate::env::EnvRecord;
use crate::expr::{get_iterator, iterator_close, iterator_step};
use crate::flow::Completion;

/// `ForOfNext`'s `a` when the element stays on the value stack.
const NO_FOR_OF_BIND: u8 = 0xFF;

/// Lowering-provided side tables. Each pool is addressed by an `imm` field of
/// the matching op; the interpreter never synthesizes one. Atom operands are
/// not pooled: the lowering stores the `AtomId` directly in `b` (trapping when
/// it does not fit), so there is no atom table.
#[derive(Debug, Default, Clone)]
pub struct CoreTables {
    /// `Op::PerIteration` name lists.
    pub name_lists: Vec<Vec<JsString>>,
    /// `Op::EnterBlock` declaration sets.
    pub blocks: Vec<Vec<Stmt>>,
    /// `try` handlers, **indexed by instruction**: `Op::EnterTry`'s `imm` and
    /// the `ip` values `control_transfer`/`throw_machinery` compare against are
    /// instruction indices.
    pub handlers: Vec<Handler>,
}

/// The per-body metadata a core run needs: the constant pool, the certified
/// frame layout, the side tables, and whether the lexical environment is fixed.
#[derive(Clone, Copy)]
pub struct CoreMeta<'a> {
    pub constants: &'a [Value],
    pub scope: Option<&'a ScopeInfo>,
    pub tables: &'a CoreTables,
    pub env_constant: bool,
}

/// Execute `code` against the VM's current activation (frame, context chain,
/// value stack), returning the same outcome vocabulary `Vm::run_inner` uses.
///
/// The caller owns body entry/exit: the frame must already be set up and the
/// instruction pointer placed at the entry (usually `0`). A tail-call outcome,
/// a withdrawn call, a suspension and a pause are returned unperformed, exactly
/// as `run_inner_inner` returns them to its driver.
pub fn run_core(
    vm: &mut Vm,
    agent: &mut Agent,
    code: &[Inst],
    meta: &CoreMeta<'_>,
) -> Result<VmOutcome, JsError> {
    let carrier = make_carrier(meta);
    loop {
        let at = vm.ip;
        let Some(inst) = code.get(at).copied() else {
            return Ok(VmOutcome::Completed(if vm.completion_is_empty {
                Completion::Empty
            } else {
                Completion::Normal(vm.completion)
            }));
        };
        vm.ip += 1;
        if !meta.env_constant
            && let Ok(mut context) = agent.running_context_mut()
            && !Handle::ptr_eq(context.lexical_environment, vm.lexical_env)
        {
            context.lexical_environment = vm.lexical_env;
        }
        match inst.op() {
            // ----- stack / constants -----
            Op::Const => vm.stack.push(
                meta.constants
                    .get(inst.imm() as usize)
                    .copied()
                    .unwrap_or(Value::Undefined),
            ),
            Op::Pop => {
                vm.pop();
            }
            Op::Dup => {
                let top = vm.pop();
                vm.stack.push(top);
                vm.stack.push(top);
            }
            Op::Dup2 => {
                let b = vm.pop();
                let a = vm.pop();
                vm.stack.push(a);
                vm.stack.push(b);
                vm.stack.push(a);
                vm.stack.push(b);
            }

            // ----- frame slots -----
            Op::LoadLocal => {
                let value = *vm.frame_get(inst.b() as usize);
                if value.is_uninitialized() {
                    return Err(uninitialized());
                }
                vm.stack.push(value);
            }
            Op::StoreLocal => {
                let value = vm.pop();
                if vm.frame_get(inst.b() as usize).is_uninitialized() {
                    return Err(uninitialized());
                }
                *vm.frame_get_mut(inst.b() as usize) = value;
            }
            Op::IncLocal => {
                let slot = inst.b() as usize;
                let old = *vm.frame_get(slot);
                if old.is_uninitialized() {
                    return Err(uninitialized());
                }
                let op = if inst.a() == 0 {
                    UpdateOp::Decrement
                } else {
                    UpdateOp::Increment
                };
                *vm.frame_get_mut(slot) = update_value(agent, &op, &old)?.1;
            }

            // ----- context slots -----
            Op::LoadContext => {
                let env = vm.context_chain_env(inst.a() as usize)?;
                match context_env(&env).slot_value(inst.b() as usize) {
                    Some(value) => vm.stack.push(value),
                    None => return Err(uninitialized()),
                }
            }
            Op::StoreContext => {
                let value = vm.pop();
                let env = vm.context_chain_env(inst.a() as usize)?;
                let declarative = context_env(&env);
                if declarative.slot_value(inst.b() as usize).is_none() {
                    return Err(uninitialized());
                }
                if !declarative.slot_mutable(inst.b() as usize) {
                    return Err(JsError::new(
                        ErrorKind::TypeError,
                        "Assignment to constant variable".into(),
                    ));
                }
                env.set_slot(inst.b() as usize, value);
            }
            Op::LoadPerIteration => {
                let env = vm.per_iteration_env(inst.a() as usize)?;
                match context_env(&env).slot_value(inst.b() as usize) {
                    Some(value) => vm.stack.push(value),
                    None => return Err(uninitialized()),
                }
            }
            Op::StorePerIteration => {
                let value = vm.pop();
                let env = vm.per_iteration_env(inst.a() as usize)?;
                env.set_slot(inst.b() as usize, value);
            }

            // ----- globals and identifiers -----
            Op::LoadGlobal => {
                let name = atom(meta, inst.b())?;
                let value = vm.load_global_value(agent, name)?;
                vm.stack.push(value);
            }
            Op::StoreGlobal => {
                let name = atom(meta, inst.b())?;
                let value = vm.pop();
                vm.store_global_value(agent, name, value)?;
            }
            Op::LoadIdent => {
                let name = atom(meta, inst.b())?;
                let reference = resolve_binding(agent, &crux::lookup(name), vm.strict)?;
                let value = crate::context::get_value(agent, &reference)?;
                vm.stack.push(value);
            }
            Op::StoreIdent => {
                let name = atom(meta, inst.b())?;
                let value = vm.pop();
                let reference = resolve_binding(agent, &crux::lookup(name), vm.strict)?;
                crate::context::put_value(agent, &reference, value)?;
                vm.stack.push(value);
            }
            Op::Delete => match inst.a() {
                0 => {
                    let name = atom(meta, inst.b())?;
                    let reference = resolve_binding(agent, &crux::lookup(name), vm.strict)?;
                    let deleted = crate::context::delete_property_or_throw(agent, &reference)?;
                    vm.stack.push(Value::Boolean(deleted));
                }
                1 => {
                    let key = if inst.b() == NONE_B {
                        Some(vm.pop())
                    } else {
                        None
                    };
                    let object = vm.pop();
                    if is_nullish(&object) {
                        return Err(nullish_error("Cannot convert undefined or null to object"));
                    }
                    let name = match key {
                        Some(key) => to_property_key(agent, &key)?,
                        None => PropertyKey::from_js_string(&crux::lookup(atom(meta, inst.b())?)),
                    };
                    let reference = Reference {
                        base: ReferenceBase::Value(object),
                        name,
                        strict: vm.strict,
                        this_value: None,
                        private_name: None,
                    };
                    let deleted = crate::context::delete_property_or_throw(agent, &reference)?;
                    vm.stack.push(Value::Boolean(deleted));
                }
                2 => {
                    return Err(JsError::new(
                        ErrorKind::ReferenceError,
                        "Unsupported reference to 'super'".into(),
                    ));
                }
                _ => return Err(internal(Op::Delete, "unknown delete kind")),
            },
            Op::Typeof => {
                let value = if inst.a() == 1 {
                    let name = atom(meta, inst.b())?;
                    let reference = resolve_binding(agent, &crux::lookup(name), vm.strict)?;
                    match &reference.base {
                        ReferenceBase::Unresolvable => Value::Undefined,
                        _ => crate::context::get_value(agent, &reference)?,
                    }
                } else {
                    vm.pop()
                };
                vm.stack.push(agent.type_of_value(&value));
            }

            // ----- members -----
            Op::GetMember => {
                if inst.a() != 0 {
                    let key = vm.pop();
                    let object = vm.pop();
                    let value = vm.get_member_computed(agent, object, key)?;
                    vm.stack.push(value);
                } else {
                    let name = atom(meta, inst.b())?;
                    let object = vm.pop();
                    let value = vm.get_member_name(agent, object, name)?;
                    vm.stack.push(value);
                }
            }
            Op::SetMember => {
                if inst.a() != 0 {
                    let value = vm.pop();
                    let key = vm.pop();
                    let object = vm.pop();
                    vm.assign_computed_plain(agent, object, key, value)?;
                } else {
                    let name = atom(meta, inst.b())?;
                    let value = vm.pop();
                    let object = vm.pop();
                    if is_nullish(&object) {
                        return Err(nullish_error("Cannot set properties of null"));
                    }
                    vm.assign_member(
                        agent,
                        object,
                        PropertyKeyName::Name(name),
                        None,
                        value,
                        AssignOp::Assign,
                    )?;
                }
            }
            Op::GetSuper => {
                if inst.a() != 0 || inst.b() == NONE_B {
                    let key = vm.pop();
                    let base = vm.pop();
                    let key = to_property_key(agent, &key)?;
                    let this = vm.vm_this_binding(agent)?;
                    let value = crate::context::get_property_key(agent, &base, &key, this)?;
                    vm.stack.push(value);
                } else {
                    let name = atom(meta, inst.b())?;
                    let base = vm.pop();
                    let this = vm.vm_this_binding(agent)?;
                    let value =
                        crate::context::get_property(agent, &base, &crux::lookup(name), this)?;
                    vm.stack.push(value);
                }
            }
            Op::SetSuper => {
                let value = vm.pop();
                if inst.a() != 0 || inst.b() == NONE_B {
                    let key = vm.pop();
                    let base = vm.pop();
                    let key = to_property_key(agent, &key)?;
                    vm.assign_super(
                        agent,
                        base,
                        PropertyKeyName::Key(key),
                        None,
                        value,
                        AssignOp::Assign,
                    )?;
                } else {
                    let name = atom(meta, inst.b())?;
                    let base = vm.pop();
                    vm.assign_super(
                        agent,
                        base,
                        PropertyKeyName::Name(name),
                        None,
                        value,
                        AssignOp::Assign,
                    )?;
                }
            }
            Op::SuperBase => {
                vm.vm_this_binding(agent)?;
                let base = vm.vm_super_base(agent)?;
                vm.stack.push(base);
            }
            Op::This => {
                let value = vm.vm_this_binding(agent)?;
                vm.stack.push(value);
            }
            Op::NewTarget => {
                let value = if vm.body_context.is_some() {
                    vm.current_new_target.unwrap_or(Value::Undefined)
                } else {
                    get_new_target(agent)?
                };
                vm.stack.push(value);
            }

            // ----- operators -----
            Op::Unary => {
                let operand = vm.pop();
                let op = unary_op(inst.a())
                    .ok_or_else(|| internal(Op::Unary, "unknown unary operation"))?;
                let mut roots = crux::heap::RootScope::new();
                roots.root_value(operand);
                let value = crate::expr::eval_unary_value(agent, &op, operand)?;
                vm.stack.push(value);
            }
            Op::Binary | Op::Compare => {
                let right = vm.pop();
                let left = vm.pop();
                let op = binary_op(inst.a())
                    .ok_or_else(|| internal(inst.op(), "unknown binary operation"))?;
                let mut roots = crux::heap::RootScope::new();
                roots.root_value(left);
                roots.root_value(right);
                let value = Vm::binary_inline(agent, op, &left, &right)?;
                vm.stack.push(value);
            }
            Op::BinaryImm => {
                let left = vm.pop();
                let right = meta
                    .constants
                    .get(inst.imm() as usize)
                    .copied()
                    .unwrap_or(Value::Undefined);
                let op = binary_op(inst.a())
                    .ok_or_else(|| internal(Op::BinaryImm, "unknown binary operation"))?;
                let mut roots = crux::heap::RootScope::new();
                roots.root_value(left);
                let value = Vm::binary_inline(agent, op, &left, &right)?;
                vm.stack.push(value);
            }
            Op::IncDec => {
                // `a` = update op in bit 0, prefix flag in bit 1; `b` = slot.
                let op = if inst.a() & 1 == 0 {
                    UpdateOp::Increment
                } else {
                    UpdateOp::Decrement
                };
                let prefix = inst.a() & 2 != 0;
                let slot = inst.b() as usize;
                let old = *vm.frame_get(slot);
                if old.is_uninitialized() {
                    return Err(uninitialized());
                }
                let (old_numeric, new) = update_value(agent, &op, &old)?;
                *vm.frame_get_mut(slot) = new;
                vm.stack.push(if prefix { new } else { old_numeric });
            }

            // ----- branches -----
            Op::Jump => {
                let target = inst.jump_target(at);
                backward_edge(agent, target, vm.ip)?;
                vm.ip = target;
            }
            Op::JumpIfTrue => {
                let value = vm.pop();
                if truthy(&value) {
                    let target = inst.jump_target(at);
                    backward_edge(agent, target, vm.ip)?;
                    vm.ip = target;
                }
            }
            Op::JumpIfFalse => {
                let value = vm.pop();
                if !truthy(&value) {
                    let target = inst.jump_target(at);
                    backward_edge(agent, target, vm.ip)?;
                    vm.ip = target;
                }
            }
            Op::JumpIfTrueKeep => {
                let value = vm.pop();
                vm.stack.push(value);
                if truthy(&value) {
                    let target = inst.jump_target(at);
                    backward_edge(agent, target, vm.ip)?;
                    vm.ip = target;
                }
            }
            Op::JumpIfFalseKeep => {
                let value = vm.pop();
                vm.stack.push(value);
                if !truthy(&value) {
                    let target = inst.jump_target(at);
                    backward_edge(agent, target, vm.ip)?;
                    vm.ip = target;
                }
            }
            Op::JumpIfNullish => {
                let value = vm.pop();
                vm.stack.push(value);
                if is_nullish(&value) {
                    let target = inst.jump_target(at);
                    backward_edge(agent, target, vm.ip)?;
                    vm.ip = target;
                }
            }
            Op::JumpIfNotNullish => {
                let value = vm.pop();
                vm.stack.push(value);
                if !is_nullish(&value) {
                    let target = inst.jump_target(at);
                    backward_edge(agent, target, vm.ip)?;
                    vm.ip = target;
                }
            }
            Op::JumpIfCompare => {
                let right = vm.pop();
                let left = vm.pop();
                let op = binary_op(inst.a())
                    .ok_or_else(|| internal(Op::JumpIfCompare, "unknown comparison"))?;
                let mut roots = crux::heap::RootScope::new();
                roots.root_value(left);
                roots.root_value(right);
                let value = Vm::binary_inline(agent, op, &left, &right)?;
                if truthy(&value) {
                    let target = inst.jump_target(at);
                    backward_edge(agent, target, vm.ip)?;
                    vm.ip = target;
                }
            }
            Op::JumpIfCompareImm => {
                let left = vm.pop();
                let right = meta
                    .constants
                    .get(inst.b() as usize)
                    .copied()
                    .unwrap_or(Value::Undefined);
                let op = binary_op(inst.a())
                    .ok_or_else(|| internal(Op::JumpIfCompareImm, "unknown comparison"))?;
                let mut roots = crux::heap::RootScope::new();
                roots.root_value(left);
                let value = Vm::binary_inline(agent, op, &left, &right)?;
                if truthy(&value) {
                    let target = inst.jump_target(at);
                    backward_edge(agent, target, vm.ip)?;
                    vm.ip = target;
                }
            }

            // ----- calls -----
            Op::Call => {
                let argc = inst.a() as usize;
                if inst.b() == NONE_B {
                    vm.do_call_fast(agent, argc, false)?;
                } else {
                    vm.do_call_fast_slot(agent, inst.b() as usize, None, argc)?;
                }
                if let Some(outcome) = vm.withdrawn_call_outcome() {
                    return Ok(outcome);
                }
            }
            Op::CallGlobal => {
                let argc = inst.a() as usize;
                let name = atom(meta, inst.b())?;
                vm.do_call_fast_global(agent, name, None, argc, false)?;
                if let Some(outcome) = vm.withdrawn_call_outcome() {
                    return Ok(outcome);
                }
            }
            Op::CallSlot => {
                let argc = inst.a() as usize;
                vm.do_call_fast_slot(agent, inst.b() as usize, None, argc)?;
                if let Some(outcome) = vm.withdrawn_call_outcome() {
                    return Ok(outcome);
                }
            }
            Op::CallIntrinsic => {
                let kind = INTRINSICS
                    .get(inst.a() as usize)
                    .copied()
                    .ok_or_else(|| internal(Op::CallIntrinsic, "unknown intrinsic"))?;
                let argc = inst.b() as usize;
                if !vm.do_call_intrinsic(agent, kind, argc)? {
                    vm.do_call_fast(agent, argc, false)?;
                }
                if let Some(outcome) = vm.withdrawn_call_outcome() {
                    return Ok(outcome);
                }
            }
            Op::Construct => {
                let argc = inst.a() as usize;
                let n = vm.stack.len();
                if n < argc {
                    return Err(JsError::new(
                        ErrorKind::SyntaxError,
                        "Construct underflowed the value stack".into(),
                    ));
                }
                let arg_start = n - argc;
                let args: Vec<Value> = vm.stack.drain(arg_start..).collect();
                let callee = vm.pop();
                let resumable = vm.pause_ok && agent.pause_resumable_callee(&callee);
                if resumable {
                    agent.set_pause_ticket(true);
                }
                let result = vm.step_construct_from_args(agent, callee, &args, None);
                if resumable {
                    agent.clear_pause_ticket();
                }
                match result {
                    Ok(value) => vm.stack.push(value),
                    Err(error) => {
                        if agent.pause_in_flight() {
                            let site = vm.stack.len();
                            vm.set_pause_site(site, 0);
                        }
                        return Err(error);
                    }
                }
            }
            Op::TailCall => {
                let argc = inst.a() as usize;
                return vm.tail_call_fast(agent, argc, false, &carrier);
            }
            Op::Return => {
                let value = vm.pop();
                match vm.control_transfer(agent, &carrier, Ctl::Return { value })? {
                    CtlResult::Continue => {}
                    CtlResult::Done(outcome) => return Ok(outcome),
                }
            }
            Op::ReturnUndefined => match vm.control_transfer(
                agent,
                &carrier,
                Ctl::Return {
                    value: Value::Undefined,
                },
            )? {
                CtlResult::Continue => {}
                CtlResult::Done(outcome) => return Ok(outcome),
            },

            // ----- object / array literals -----
            Op::NewObject => {
                if inst.imm() != NONE {
                    return Err(internal(
                        Op::NewObject,
                        "the descriptor-pool form has no interpreter model",
                    ));
                }
                let proto = agent
                    .current_realm()?
                    .intrinsics
                    .object_prototype()
                    .and_then(|value| crate::context::as_object(&value));
                let object = crux::object::JsObject::ordinary_object_create(proto);
                vm.stack.push(Value::Object(object));
            }
            Op::ObjectKey => {
                let attributes = inst.a();
                let computed = attributes & 1 != 0;
                let set_name = attributes & 2 != 0;
                let shorthand = attributes & 4 != 0;
                if computed {
                    let value = vm.pop();
                    let key = vm.pop();
                    let object = vm.pop();
                    let mut roots = crux::heap::RootScope::new();
                    roots.root_value(object);
                    roots.root_value(value);
                    let ValueKind::Object(obj) = object.kind() else {
                        return Err(JsError::new(ErrorKind::TypeError, "not an object".into()));
                    };
                    let key = to_property_key(agent, &key)?;
                    object_init_key(&obj, key, value, set_name)?;
                    vm.stack.push(object);
                } else {
                    let value = vm.pop();
                    let object = vm.pop();
                    let name = atom(meta, inst.b())?;
                    object_init(
                        &object,
                        &PropertyName::Ident(name),
                        value,
                        set_name,
                        shorthand,
                    )?;
                    vm.stack.push(object);
                }
            }
            Op::ObjectSpread => {
                let from = vm.pop();
                let object = vm.pop();
                let mut roots = crux::heap::RootScope::new();
                roots.root_value(object);
                roots.root_value(from);
                let ValueKind::Object(obj) = object.kind() else {
                    return Err(JsError::new(ErrorKind::TypeError, "not an object".into()));
                };
                crate::expr::copy_data_properties(agent, &obj, &from)?;
                vm.stack.push(object);
            }
            Op::NewArray => {
                let count = inst.a() as usize;
                if count == 0 {
                    let array = crate::builtins::array::array_create(agent, 0.0)?;
                    vm.array_index_stack.push(0);
                    vm.stack.push(Value::Object(array));
                } else {
                    let n = vm.stack.len();
                    if n < count {
                        return Err(JsError::new(
                            ErrorKind::SyntaxError,
                            "NewArray underflowed the value stack".into(),
                        ));
                    }
                    let base = n - count;
                    let array = array_fast_create(agent, &vm.stack[base..])?;
                    vm.stack.truncate(base);
                    vm.stack.push(array);
                }
            }
            Op::ArrayElement => {
                let value = vm.pop();
                let array = vm.pop();
                let index = *vm.array_index()?;
                let mut roots = crux::heap::RootScope::new();
                roots.root_value(array);
                roots.root_value(value);
                match array.kind() {
                    ValueKind::Object(obj) => {
                        obj.create_data_property_index(index as u64, value)?;
                    }
                    _ => array_set(&array, &index.to_string(), value)?,
                }
                *vm.array_index()? = index + 1;
                vm.stack.push(array);
            }
            Op::ArraySpread => {
                let iterable = vm.pop();
                let array = vm.pop();
                let mut roots = crux::heap::RootScope::new();
                roots.root_value(array);
                roots.root_value(iterable);
                let iterator = get_iterator(agent, &iterable)?;
                roots.root(&iterator);
                while let Some(value) = iterator_step(agent, &iterator)? {
                    roots.root_value(value);
                    let index = *vm.array_index()?;
                    match array.kind() {
                        ValueKind::Object(obj) => {
                            obj.create_data_property_index(index as u64, value)?;
                        }
                        _ => array_set(&array, &index.to_string(), value)?,
                    }
                    *vm.array_index()? = index + 1;
                }
                vm.stack.push(array);
            }
            Op::ArrayHole => {
                let index = *vm.array_index()?;
                *vm.array_index()? = index + 1;
            }

            // ----- closures -----
            Op::CreateClosure | Op::CreateArrow => {
                return Err(internal(
                    inst.op(),
                    "the function-template pool is lowering-provided and has no interpreter model",
                ));
            }

            // ----- blocks / per-iteration environments -----
            Op::EnterBlock => {
                let decls = meta
                    .tables
                    .blocks
                    .get(inst.imm() as usize)
                    .ok_or_else(|| internal(Op::EnterBlock, "block index out of range"))?;
                let old_env = vm.lexical_env;
                let env = crate::env::new_declarative_environment(Some(old_env));
                crate::eval::block_declaration_instantiation(agent, decls, &env, vm.strict)?;
                if meta.scope.is_some()
                    && let EnvRecord::Declarative(declarative) = &*env
                {
                    declarative.mark_context_transparent();
                }
                vm.lexical_env = env;
                vm.env_stack.push(env);
            }
            Op::LeaveBlock => {
                let popped = vm.env_stack.pop().ok_or_else(|| {
                    JsError::new(ErrorKind::SyntaxError, "Environment stack underflow".into())
                })?;
                let mut resources = popped.drain_disposable_resources();
                resources.reverse();
                vm.lexical_env = popped.outer().unwrap_or(popped);
                if !resources.is_empty() {
                    let completion = Completion::Normal(vm.completion);
                    if let Some(outcome) = vm.start_scope_disposal(
                        agent,
                        &carrier,
                        resources,
                        completion,
                        crate::ir::DisposalResume::ApplyCompletion,
                    )? {
                        return Ok(outcome);
                    }
                }
            }
            Op::PerIteration => {
                let names = meta
                    .tables
                    .name_lists
                    .get(inst.imm() as usize)
                    .ok_or_else(|| internal(Op::PerIteration, "name list out of range"))?;
                let last = vm.lexical_env;
                let outer = last.outer().ok_or_else(|| {
                    JsError::new(
                        ErrorKind::ReferenceError,
                        "No outer environment for per-iteration bindings".into(),
                    )
                })?;
                let env = crate::env::new_per_iteration_environment(Some(outer), &last, names)?;
                if let EnvRecord::Declarative(declarative) = &*env {
                    declarative.mark_context_transparent();
                }
                vm.lexical_env = env;
            }

            // ----- try / throw / finally -----
            Op::EnterTry => {
                vm.try_stack.push(TryFrame {
                    handler: inst.imm() as usize,
                    saved_env: vm.lexical_env,
                    env_depth: vm.env_stack.len(),
                    saved_strict: vm.strict,
                });
            }
            Op::ExitTry => {
                // The lowering emits `ExitTry` through a relative jump patch,
                // so its `imm` is the displacement to the step after the try.
                let after = inst.jump_target(at);
                match vm.control_transfer(agent, &carrier, Ctl::Normal { after })? {
                    CtlResult::Continue => {}
                    CtlResult::Done(outcome) => return Ok(outcome),
                }
            }
            Op::Throw => {
                let value = vm.pop();
                match vm.throw_machinery(agent, &carrier, value)? {
                    CtlResult::Continue => {}
                    CtlResult::Done(outcome) => return Ok(outcome),
                }
            }
            Op::FinallyEnd => {
                let pending = vm.pending.pop().ok_or_else(|| {
                    JsError::new(
                        ErrorKind::SyntaxError,
                        "FinallyEnd without a pending control".into(),
                    )
                })?;
                let ctl = match pending {
                    PendingControl::Normal {
                        after, env, depth, ..
                    } => {
                        vm.restore_env(env, depth);
                        Ctl::Normal { after }
                    }
                    PendingControl::Break {
                        target, env, depth, ..
                    } => {
                        vm.restore_env(env, depth);
                        Ctl::Break { target }
                    }
                    PendingControl::Continue {
                        target, env, depth, ..
                    } => {
                        vm.restore_env(env, depth);
                        Ctl::Continue { target }
                    }
                    PendingControl::Return {
                        value, env, depth, ..
                    } => {
                        vm.restore_env(env, depth);
                        Ctl::Return { value }
                    }
                    PendingControl::Throw {
                        value, env, depth, ..
                    } => {
                        vm.restore_env(env, depth);
                        match vm.throw_machinery(agent, &carrier, value)? {
                            CtlResult::Continue => continue,
                            CtlResult::Done(outcome) => return Ok(outcome),
                        }
                    }
                };
                match vm.control_transfer(agent, &carrier, ctl)? {
                    CtlResult::Continue => {}
                    CtlResult::Done(outcome) => return Ok(outcome),
                }
            }

            // ----- iteration -----
            Op::ForInBegin => {
                let top = inst.b() as usize;
                let end = inst.imm() as usize;
                let rhs = vm.pop();
                if is_nullish(&rhs) {
                    let dummy = crux::object::JsObject::ordinary_object_create(None);
                    vm.for_in_stack.push(ForInState {
                        base: dummy,
                        keys: std::rc::Rc::new(Vec::new()),
                        index: 0,
                        base_generation: 0,
                        fast: false,
                        top,
                        end,
                    });
                } else {
                    let obj = crate::context::to_object(agent, &rhs)?;
                    let obj = crate::context::as_object(&obj).ok_or_else(|| {
                        JsError::new(ErrorKind::TypeError, "for-in over a non-object".into())
                    })?;
                    let keys = for_in_keys(agent, &obj, &rhs)?;
                    let fast = for_in_generation_tracked(&obj)
                        && keys.iter().all(|(level, _)| *level == 0);
                    vm.for_in_stack.push(ForInState {
                        base: obj,
                        keys,
                        index: 0,
                        base_generation: obj.generation.get(),
                        fast,
                        top,
                        end,
                    });
                }
            }
            Op::ForInNext => {
                let done = inst.b() as usize;
                let back = inst.imm() as usize;
                let Some(state) = vm.for_in_stack.last_mut() else {
                    return Err(JsError::new(
                        ErrorKind::SyntaxError,
                        "ForInNext without a for-in".into(),
                    ));
                };
                if state.fast && state.base.generation.get() == state.base_generation {
                    if state.index < state.keys.len() {
                        let key = state.keys[state.index].1;
                        state.index += 1;
                        vm.stack.push(key);
                        vm.ip = back;
                    } else {
                        vm.for_in_stack.pop();
                        vm.ip = done;
                    }
                } else {
                    let mut pushed = false;
                    while state.index < state.keys.len() {
                        let (_, key) = state.keys[state.index];
                        state.index += 1;
                        if crate::eval::for_in_key_still_visited(&state.base, &key)? {
                            vm.stack.push(key);
                            pushed = true;
                            break;
                        }
                    }
                    if pushed {
                        vm.ip = back;
                    } else {
                        vm.for_in_stack.pop();
                        vm.ip = done;
                    }
                }
            }
            Op::ForOfBegin => {
                let top = inst.b() as usize;
                let end = inst.imm() as usize;
                let rhs = vm.pop();
                let entry = match crate::expr::for_of_begin(agent, &rhs)? {
                    crate::expr::ForOfState::Generic(record) => ForOfEntry::Generic(record),
                    crate::expr::ForOfState::FastArray(array) => {
                        ForOfEntry::Fast { array, index: 0 }
                    }
                };
                vm.for_of_stack.push(entry);
                vm.for_of_boundaries.push((top, end));
            }
            Op::ForOfNext => {
                let target = if inst.a() == NO_FOR_OF_BIND {
                    ForOfNextTarget::Stack
                } else {
                    ForOfNextTarget::Slot(inst.a() as usize)
                };
                vm.for_of_next(agent, inst.b() as usize, inst.imm() as usize, target)?;
            }
            Op::ForOfClose => {
                vm.for_of_boundaries.pop();
                if let Some(ForOfEntry::Generic(iterator)) = vm.for_of_stack.pop() {
                    iterator_close(agent, &iterator)?;
                }
            }

            // ----- suspension -----
            Op::Yield => {
                let value = vm.pop();
                return Ok(VmOutcome::Suspended(Suspension::Yield {
                    value,
                    delegate: inst.a() != 0,
                }));
            }
            Op::YieldStar => {
                // `yield*` delegation entry: begin iterating the operand. The
                // delegation's later ops are `Trap` in the current lowering, but
                // the entry itself matches `Step::YieldStarBegin`.
                let value = vm.pop();
                let iterator = match get_iterator(agent, &value) {
                    Ok(iterator) => iterator,
                    Err(error) => match vm.throw_js_error(agent, &carrier, error)? {
                        CtlResult::Continue => continue,
                        CtlResult::Done(outcome) => return Ok(outcome),
                    },
                };
                vm.yield_star_stack.push(YieldStarState {
                    iterator,
                    received: Value::Undefined,
                    resumed_return: false,
                });
            }
            Op::Await => {
                let value = vm.pop();
                return Ok(VmOutcome::Suspended(Suspension::Await(value)));
            }

            // ----- completion register -----
            Op::Completion => {
                let handler = inst.imm() as usize;
                match inst.a() {
                    // set / reset / normalize
                    0 => {
                        let value = vm.pop();
                        vm.completion = value;
                        vm.completion_is_empty = false;
                    }
                    1 => {
                        vm.completion = Value::Undefined;
                        vm.completion_is_empty = true;
                    }
                    2 => {
                        if vm.completion_is_empty {
                            vm.completion = Value::Undefined;
                            vm.completion_is_empty = false;
                        }
                    }
                    // save / restore (a finally's completion and pending-control
                    // snapshot)
                    3 => {
                        vm.completion_stack
                            .push((vm.completion, vm.completion_is_empty));
                        let saved_len = vm.pending.len();
                        let saved_top = vm.pending.last().cloned();
                        if let Some(entry) = vm
                            .pending_saves
                            .iter_mut()
                            .find(|(key, _, _)| *key == handler)
                        {
                            entry.1 = saved_len;
                            entry.2 = saved_top;
                        } else {
                            vm.pending_saves.push((handler, saved_len, saved_top));
                        }
                    }
                    4 => {
                        if let Some((value, empty)) = vm.completion_stack.pop() {
                            vm.completion = value;
                            vm.completion_is_empty = empty;
                        }
                        if let Some(position) = vm
                            .pending_saves
                            .iter()
                            .position(|(key, _, _)| *key == handler)
                        {
                            let (_, saved_len, saved_top) = vm.pending_saves.swap_remove(position);
                            if vm.pending.len() > saved_len {
                                vm.pending.truncate(saved_len);
                            }
                            if let Some(record) = saved_top
                                && vm.pending.len() < saved_len
                            {
                                vm.pending.push(record);
                            }
                        }
                    }
                    // list-begin / list-end use `Vm::list_stack`, which is
                    // private to `vm.rs`; see the report.
                    5 => {
                        return Err(internal(
                            Op::Completion,
                            "list-begin needs Vm::list_stack, which is private",
                        ));
                    }
                    6 => {
                        return Err(internal(
                            Op::Completion,
                            "list-end needs Vm::list_stack, which is private",
                        ));
                    }
                    _ => return Err(internal(Op::Completion, "unknown completion sub-case")),
                }
            }

            // ----- families with no interpreter model -----
            Op::Destructure => {
                return Err(internal(
                    Op::Destructure,
                    "destructuring state (patterns, iterator records) has no interpreter model",
                ));
            }
            Op::Class => {
                return Err(internal(
                    Op::Class,
                    "class definitions need the class AST, which the op does not carry",
                ));
            }
            Op::Switch => match inst.a() {
                0 => {
                    let discriminant = vm.pop();
                    vm.switch_disc = discriminant;
                    vm.switch_disc_set = true;
                }
                1 => {
                    let test = vm.pop();
                    if !vm.switch_disc_set {
                        return Err(JsError::new(
                            ErrorKind::SyntaxError,
                            "SwitchTest without a discriminant".into(),
                        ));
                    }
                    if crux::ops::is_strictly_equal(&vm.switch_disc, &test) {
                        vm.ip = inst.imm() as usize;
                    }
                }
                _ => return Err(internal(Op::Switch, "unknown switch sub-case")),
            },

            // ----- no-ops / trap -----
            Op::DebugCheck => {}
            Op::Nop => {}
            Op::Trap => {
                return Err(internal(
                    Op::Trap,
                    "an invalid opcode byte reached the interpreter",
                ));
            }
        }
    }
}

/// Build the per-run `CompiledBody` the handler and tail-call machinery take.
/// Only its `handlers`, `scope`, `consts`, and `env_constant` are read by the
/// helpers `run_core` calls; `steps` is intentionally empty because the run is
/// driven by `code`, not the `Step` stream.
fn make_carrier(meta: &CoreMeta<'_>) -> CompiledBody {
    CompiledBody {
        steps: Vec::new(),
        consts: meta.constants.to_vec(),
        body_site: 0,
        script: std::cell::Cell::new(None),
        handlers: meta.tables.handlers.clone(),
        strict: false,
        scope: meta.scope.cloned(),
        env_constant: meta.env_constant,
        leaf: false,
        leaf_needs_env: false,
        leaf_uses_env: false,
        leaf_ops: None,
        reg_ops: None,
        script_globals: None,
        jit_info: std::cell::Cell::new(0),
        deopt_retries: std::cell::Cell::new(0),
        jit_calls: std::cell::Cell::new(0),
        jit_work: std::cell::Cell::new(0),
        jit_evictions: std::cell::Cell::new(0),
        jit_used: std::cell::Cell::new(0),
        ident_names: Vec::new(),
        has_loop: false,
        is_script: false,
        has_call_apply: false,
        has_call_intrinsic: false,
        max_stack: 0,
        nested_gate: std::cell::Cell::new(None),
        same_stack_gate: std::cell::Cell::new(None),
        certified_gate: std::cell::Cell::new(None),
        feedback: std::cell::RefCell::new(None),
        spec: std::cell::RefCell::new(None),
        respec: std::cell::Cell::new(0),
        respec_step: std::cell::Cell::new(0),
        spec_budget: std::cell::Cell::new(0),
        force_opt: std::cell::Cell::new(false),
    }
}

/// The lowering stores an `AtomId` directly in `b` (trapping when it does not
/// fit), so the operand is the atom itself, not a side-table index.
fn atom(_meta: &CoreMeta<'_>, index: u16) -> Result<crux::AtomId, JsError> {
    Ok(index as crux::AtomId)
}

fn unary_op(code: u8) -> Option<UnaryOp> {
    Some(match code {
        0 => UnaryOp::Delete,
        1 => UnaryOp::Void,
        2 => UnaryOp::Typeof,
        3 => UnaryOp::Plus,
        4 => UnaryOp::Minus,
        5 => UnaryOp::BitNot,
        6 => UnaryOp::Not,
        _ => return None,
    })
}

fn binary_op(code: u8) -> Option<BinaryOp> {
    Some(match code {
        0 => BinaryOp::Exp,
        1 => BinaryOp::Mul,
        2 => BinaryOp::Div,
        3 => BinaryOp::Rem,
        4 => BinaryOp::Add,
        5 => BinaryOp::Sub,
        6 => BinaryOp::LeftShift,
        7 => BinaryOp::RightShift,
        8 => BinaryOp::UnsignedRightShift,
        9 => BinaryOp::LessThan,
        10 => BinaryOp::GreaterThan,
        11 => BinaryOp::LessEqual,
        12 => BinaryOp::GreaterEqual,
        13 => BinaryOp::In,
        14 => BinaryOp::Instanceof,
        15 => BinaryOp::Equal,
        16 => BinaryOp::NotEqual,
        17 => BinaryOp::StrictEqual,
        18 => BinaryOp::StrictNotEqual,
        19 => BinaryOp::BitAnd,
        20 => BinaryOp::BitXor,
        21 => BinaryOp::BitOr,
        _ => return None,
    })
}

/// The loop back-edge safe point the step interpreter runs on every backward
/// transfer: honour a termination request and pace the collection trigger on
/// the allocation budget.
fn backward_edge(agent: &mut Agent, target: usize, ip: usize) -> Result<(), JsError> {
    if target < ip {
        if agent.is_terminating() {
            return Err(crate::agent::termination_error());
        }
        if crux::heap::allocation_budget_exceeded() {
            agent.maybe_collect();
        }
    }
    Ok(())
}

fn uninitialized() -> JsError {
    JsError::new(
        ErrorKind::ReferenceError,
        "Cannot access a binding before initialization".into(),
    )
}

fn internal(op: Op, detail: &'static str) -> JsError {
    JsError::new(
        ErrorKind::Error,
        format!("core ISA: {op:?} is not implemented ({detail})"),
    )
}
