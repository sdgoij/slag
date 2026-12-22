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
//!   stack machine the `Step` stream already is. The fused loop counter is the
//!   one exception: it lives in `Vm::loop_counter` (a raw f64), and
//!   `PushAcc`/`PopAcc` are the explicit bridge between the value stack and
//!   that field, exactly as the `Step` VM's `PushAcc`/`PopAcc`. `Vm::acc`
//!   remains the register executor's own scratch and is not touched by these
//!   ops.
//! * Atom operands are raw: the lowering stores the `AtomId` in `b` and traps
//!   when it does not fit `u16`, so there is no atom side table.
//! * `imm` jump displacements are relative to the instruction (`Inst::jump_target`);
//!   `imm` pool indices address [`CoreBody::consts`] or a
//!   [`super::core_body::SideTables`] table; the loop targets in `ForIn*`/`ForOf*`
//!   and `Op::Switch`'s test target are absolute instruction indices.
//! * The [`CoreBody`]'s cached handler carrier is indexed by instruction, so
//!   the `try` machinery (`control_transfer`, `throw_machinery`) resumes at
//!   instruction boundaries.
//! * Call ops keep the VM's layouts: `Call`/`CallSlot`/`CallGlobal` take their
//!   arguments on the stack with an `undefined` receiver (slot/global callee) or
//!   `[this, callee, args..]` (accumulator callee); `Construct` takes
//!   `[callee, args..]`; `TailCall` takes `[this, callee, args..]`.
//! * `ArgsSpread a=0` records the current stack length on
//!   `Vm::args_base_stack`; `a=1` spreads the top iterable onto the value stack.
//!   A call-family op whose `a` is [`super::isa::NONE_A`] pops that base and uses
//!   `stack.len() - base` as its argument count, so a spread argument list needs
//!   no static count.
#![allow(dead_code)]

use crux::error::{ErrorKind, JsError};
use crux::handle::Handle;
use crux::property::PropertyKey;
use crux::string::JsString;
use crux::value::{Value, ValueKind};
use syntax::ast::{
    AssignOp, BinaryOp, BindingPattern, Class, PropertyName, Stmt, StmtKind, UnaryOp, UpdateOp,
    VarDeclKind, VarDeclarator,
};

use super::core_body::{ClosureSite, CoreBody, DeclSite, GlobalGuard, MemberGuard};
use super::isa::{CALL_APPLY, CALL_CALL, CALL_DIRECT_EVAL, NONE, NONE_A, NONE_B, Op};
use super::*;
use crate::agent::Agent;
use crate::context::{
    Reference, ReferenceBase, get_new_target, get_this_environment, resolve_binding_atom,
    to_property_key,
};
use crate::env::EnvRecord;
use crate::expr::{get_iterator, iterator_close, iterator_step};
use crate::flow::Completion;

/// `ForOfNext`'s `a` when the element stays on the value stack.
const NO_FOR_OF_BIND: u8 = 0xFF;

/// `ArgsSpread`'s `a`: 0 begins the argument build, 1 spreads the top value.
const ARGS_BEGIN: u8 = 0;
const ARGS_SPREAD: u8 = 1;

/// `JumpIfFalse`'s `a` when it is a loop-invariant-read guard.
const GUARD_MEMBER: u8 = 1;
const GUARD_GLOBAL: u8 = 2;

/// `LoadGlobal`/`StoreGlobal`'s `a` when `imm` addresses a `global_pairs` list.
const GLOBAL_PAIRS: u8 = 1;

/// `Op::Destructure` sub-cases. These mirror the lowering's constants: `4` and
/// `5` are unused, and the whole-pattern forms live at `14`/`15`.
const DESTRUCTURE_BEGIN: u8 = 0;
const DESTRUCTURE_NEXT: u8 = 1;
const DESTRUCTURE_REST: u8 = 2;
const DESTRUCTURE_CLOSE: u8 = 3;
const DESTRUCTURE_UNDEF: u8 = 6;
const DESTRUCTURE_OBJ_COERCIBLE: u8 = 7;
const DESTRUCTURE_OBJ_KEY: u8 = 8;
const DESTRUCTURE_OBJ_KEY_COMPUTED: u8 = 9;
const DESTRUCTURE_OBJ_KEY_STORE: u8 = 10;
const DESTRUCTURE_OBJ_KEY_GET: u8 = 11;
const DESTRUCTURE_OBJ_REST: u8 = 12;
const DESTRUCTURE_OBJ_END: u8 = 13;
const DESTRUCTURE_PATTERN: u8 = 14;
const DESTRUCTURE_DECL_INIT: u8 = 15;

/// `Op::Class` sub-cases. `1` and `2` are the lowering's heritage and key
/// conversion; `0` and `3` are the class-begin/class-finish declaration forms.
const CLASS_BEGIN: u8 = 0;
const CLASS_HERITAGE: u8 = 1;
const CLASS_KEY: u8 = 2;
const CLASS_FINISH: u8 = 3;

/// `Op::PerIteration` sub-cases: each-iteration copy, first-entry copy from the
/// capture context, and the head's TDZ scaffolding environment.
const PER_ITERATION_EACH: u8 = 0;
const PER_ITERATION_ENTER: u8 = 1;
const PER_ITERATION_TDZ: u8 = 2;

/// The run-scoped metadata a [`CoreBody`] does not carry: the certified scope
/// (for block-environment transparency), whether the lexical environment is
/// fixed for the whole run, and the body's strictness. The `try` handler table
/// the control machinery indexes by instruction lives on the [`CoreBody`]'s
/// cached handler-only carrier.
#[derive(Clone, Copy)]
pub struct CoreRun<'a> {
    pub scope: Option<&'a ScopeInfo>,
    pub env_constant: bool,
    /// The body's strictness; the carrier a self-tail-call rebinds through must
    /// carry it (`Vm::reset` takes the callee's strict mode).
    pub strict: bool,
}

/// Execute `body` against the VM's current activation (frame, context chain,
/// value stack), returning the same outcome vocabulary `Vm::run_inner` uses.
///
/// The caller owns body entry/exit: the frame must already be set up and the
/// instruction pointer placed at the entry (usually `0`). A tail-call outcome,
/// a withdrawn call, a suspension and a pause are returned unperformed, exactly
/// as `run_inner_inner` returns them to its driver.
pub fn run_core(
    vm: &mut Vm,
    agent: &mut Agent,
    body: &CoreBody,
    run: &CoreRun<'_>,
) -> Result<VmOutcome, JsError> {
    let carrier: &CompiledBody = body.carrier.as_ref();
    let code = &body.code;
    let len = code.len();
    // Core-JIT admission work accounting: only while the tier is active and
    // this body has not been compiled or refused. The guard flushes entry and
    // loop-back-edge work on every return path.
    let track_work =
        super::core_jit_active() && agent.core_jit_hook.is_some() && body.jit_info.get() == 0;
    let mut work = track_work.then(|| super::core_body::CoreWorkGuard::new(body, len));
    loop {
        let at = vm.activation.ip;
        if at >= len {
            return Ok(VmOutcome::Completed(if vm.activation.completion_is_empty {
                Completion::Empty
            } else {
                Completion::Normal(vm.activation.completion)
            }));
        }
        let inst = code[at];
        vm.activation.ip = at + 1;
        if !run.env_constant
            && let Ok(mut context) = agent.running_context_mut()
            && !Handle::ptr_eq(context.lexical_environment, vm.activation.lexical_env)
        {
            context.lexical_environment = vm.activation.lexical_env;
        }
        match inst.op() {
            // ----- stack / constants -----
            Op::Const => vm.stack.push(
                body.consts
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
            Op::InitLocal => {
                let value = vm.pop();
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
            Op::InitContext => {
                let value = vm.pop();
                let env = vm.context_chain_env(0)?;
                env.set_slot(inst.b() as usize, value);
            }

            // ----- globals and identifiers -----
            Op::LoadGlobal => {
                if inst.a() == GLOBAL_PAIRS {
                    let pairs = body
                        .side
                        .global_pairs
                        .get(inst.imm() as usize)
                        .ok_or_else(|| internal(Op::LoadGlobal, "global pairs out of range"))?;
                    for &(slot, name) in pairs.iter() {
                        let value = match vm.try_global_var_cell_read(agent, name) {
                            Some(value) => value,
                            None => vm.load_global_value(agent, name)?,
                        };
                        *vm.frame_get_mut(slot) = value;
                    }
                } else {
                    let name = inst.imm();
                    let value = vm.load_global_value(agent, name)?;
                    vm.stack.push(value);
                }
            }
            Op::StoreGlobal => {
                if inst.a() == GLOBAL_PAIRS {
                    let pairs = body
                        .side
                        .global_pairs
                        .get(inst.imm() as usize)
                        .ok_or_else(|| internal(Op::StoreGlobal, "global pairs out of range"))?;
                    for &(slot, name) in pairs.iter() {
                        let value = *vm.frame_get(slot);
                        if value.is_uninitialized() {
                            return Err(uninitialized());
                        }
                        if !vm.activation.strict
                            && let Some(current) = vm.try_global_var_cell_read(agent, name)
                            && current.bits() == value.bits()
                        {
                            continue;
                        }
                        vm.store_global_value(agent, name, value)?;
                    }
                } else {
                    let name = inst.imm();
                    let value = vm.pop();
                    vm.store_global_value(agent, name, value)?;
                }
            }
            Op::LoadIdent => {
                let value = vm.load_ident_value(agent, inst.imm(), run.env_constant)?;
                vm.stack.push(value);
            }
            Op::UpdateGlobal => {
                let op = update_op(inst.a() & 1)
                    .ok_or_else(|| internal(Op::UpdateGlobal, "unknown update op"))?;
                let prefix = inst.a() & 2 != 0;
                let value = vm.update_global(agent, inst.imm(), op, prefix)?;
                vm.stack.push(value);
            }
            Op::StoreIdent => {
                let name = inst.imm();
                if inst.a() == 1 {
                    let value = vm.pop();
                    // The certified store: a clean chain lets the global store
                    // cell apply (it never pops the reference stack, which may
                    // hold a caller's pending reference); a shadowing chain
                    // takes the pre-resolved reference when the resolve pushed
                    // one.
                    if run.env_constant && vm.activation.globals_unshadowed {
                        vm.store_ident_value(agent, name, value, true)?;
                    } else if let Some(reference) = vm.var_ref_stack.pop() {
                        crate::context::put_value(agent, &reference, value)?;
                    } else {
                        vm.store_ident_value(agent, name, value, true)?;
                    }
                    vm.stack.push(value);
                } else {
                    let value = vm.pop();
                    if inst.a() == 2 {
                        // The logical-assignment store: the short-circuit test
                        // kept the old value below the right-hand side.
                        vm.pop();
                    }
                    let mut roots = crux::heap::RootScope::new();
                    roots.root_value(value);
                    let reference = resolve_binding_atom(agent, name, vm.activation.strict)?;
                    crate::context::put_value(agent, &reference, value)?;
                    vm.stack.push(value);
                }
            }
            Op::Delete => match inst.a() {
                0 => {
                    let name = inst.imm();
                    let reference = resolve_binding_atom(agent, name, vm.activation.strict)?;
                    let deleted = crate::context::delete_property_or_throw(agent, &reference)?;
                    vm.stack.push(Value::Boolean(deleted));
                }
                1 => {
                    let key = if inst.imm() == NONE {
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
                        None => PropertyKey::from_js_string(&crux::lookup(inst.imm())),
                    };
                    let reference = Reference {
                        base: ReferenceBase::Value(object),
                        name,
                        strict: vm.activation.strict,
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
                    let name = inst.imm();
                    let reference = resolve_binding_atom(agent, name, vm.activation.strict)?;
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
            Op::GetMember => match inst.a() {
                0 => {
                    let name = inst.imm();
                    let object = vm.pop();
                    body.record_member_read(at, Vm::member_read_map(&object));
                    let value = vm.get_member_name(agent, object, name)?;
                    body.record_member_read_type(at, value.as_number().is_some());
                    vm.stack.push(value);
                }
                1 => {
                    let key = vm.pop();
                    let object = vm.pop();
                    let value = vm.get_member_computed(agent, object, key)?;
                    vm.stack.push(value);
                }
                2 => {
                    let key = vm.pop();
                    let object = vm.pop();
                    if is_nullish(&object) {
                        return Err(nullish_error("Cannot read properties of null"));
                    }
                    let key = to_property_key(agent, &key)?;
                    let value = crate::context::get_property_key(agent, &object, &key, object)?;
                    let mut roots = crux::heap::RootScope::new();
                    roots.root_value(value);
                    vm.pop();
                    let key = match key {
                        PropertyKey::String(id) => Value::String(Handle::new(crux::lookup(id))),
                        PropertyKey::Symbol(symbol) => Value::Symbol(symbol),
                    };
                    vm.stack.push(key);
                    vm.stack.push(value);
                }
                _ => return Err(internal(Op::GetMember, "unknown member read form")),
            },
            Op::SetMember => {
                if inst.a() != 0 {
                    let value = vm.pop();
                    let key = vm.pop();
                    let object = vm.pop();
                    vm.assign_computed_plain(agent, object, key, value)?;
                } else {
                    let name = inst.imm();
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
            Op::GetSuper => match inst.a() {
                0 => {
                    let name = inst.imm();
                    let base = vm.pop();
                    let this = vm.vm_this_binding(agent)?;
                    let value =
                        crate::context::get_property(agent, &base, &crux::lookup(name), this)?;
                    vm.stack.push(value);
                }
                1 => {
                    let key = vm.pop();
                    let base = vm.pop();
                    let key = to_property_key(agent, &key)?;
                    let this = vm.vm_this_binding(agent)?;
                    let value = crate::context::get_property_key(agent, &base, &key, this)?;
                    vm.stack.push(value);
                }
                2 => {
                    // `GetSuperKeyComputed`: the base is fetched here, after the
                    // key expression and before its conversion.
                    let key = vm.pop();
                    let base = vm.vm_super_base(agent)?;
                    let key = to_property_key(agent, &key)?;
                    let this = vm.vm_this_binding(agent)?;
                    let value = crate::context::get_property_key(agent, &base, &key, this)?;
                    vm.stack.push(value);
                }
                3 => {
                    let key = vm.pop();
                    let base = vm.pop();
                    let key = to_property_key(agent, &key)?;
                    let this = vm.vm_this_binding(agent)?;
                    let value = crate::context::get_property_key(agent, &base, &key, this)?;
                    let mut roots = crux::heap::RootScope::new();
                    roots.root_value(value);
                    vm.pop();
                    let key = match key {
                        PropertyKey::String(id) => Value::String(Handle::new(crux::lookup(id))),
                        PropertyKey::Symbol(symbol) => Value::Symbol(symbol),
                    };
                    vm.stack.push(key);
                    vm.stack.push(value);
                }
                _ => return Err(internal(Op::GetSuper, "unknown super read form")),
            },
            Op::SetSuper => {
                let value = vm.pop();
                if inst.a() != 0 {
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
                    let name = inst.imm();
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
                let value = if vm.activation.body_context.is_some() {
                    vm.active_new_target()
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
                // Mirror the `Step` VM: a Number operand is not a GC edge and
                // no unary op allocates it away, so the root scope is skipped.
                let value = if super::vm::skip_numeric_roots() && operand.as_number().is_some() {
                    crate::expr::eval_unary_value(agent, &op, operand)?
                } else {
                    let mut roots = crux::heap::RootScope::new();
                    roots.root_value(operand);
                    crate::expr::eval_unary_value(agent, &op, operand)?
                };
                vm.stack.push(value);
            }
            Op::Binary => {
                let (left, right) = if inst.b() == NONE_B {
                    let left = vm.pop();
                    let rhs = body
                        .side
                        .compound_rhs
                        .get(inst.imm() as usize)
                        .ok_or_else(|| internal(Op::Binary, "compound rhs out of range"))?;
                    let right = match rhs {
                        CompoundRhs::Imm(number) => Value::Number(*number),
                        CompoundRhs::Slot(slot) => *vm.frame_get(*slot),
                        CompoundRhs::Global(name) => vm.load_global_value(agent, *name)?,
                        CompoundRhs::Counter => Value::Number(vm.activation.loop_counter),
                    };
                    (left, right)
                } else {
                    let right = vm.pop();
                    let left = vm.pop();
                    (left, right)
                };
                let op = binary_op(inst.a())
                    .ok_or_else(|| internal(Op::Binary, "unknown binary operation"))?;
                // Two Numbers are not GC edges and the numeric op allocates
                // nothing: skip the root scope on that path, as `Step::Binary` does.
                let value = if super::vm::skip_numeric_roots()
                    && left.as_number().is_some()
                    && right.as_number().is_some()
                {
                    Vm::binary_inline(agent, op, &left, &right)?
                } else {
                    let mut roots = crux::heap::RootScope::new();
                    roots.root_value(left);
                    roots.root_value(right);
                    Vm::binary_inline(agent, op, &left, &right)?
                };
                vm.stack.push(value);
            }
            Op::Compare => {
                let right = vm.pop();
                let left = vm.pop();
                let op = binary_op(inst.a())
                    .ok_or_else(|| internal(Op::Compare, "unknown binary operation"))?;
                let value = if super::vm::skip_numeric_roots()
                    && left.as_number().is_some()
                    && right.as_number().is_some()
                {
                    Vm::binary_inline(agent, op, &left, &right)?
                } else {
                    let mut roots = crux::heap::RootScope::new();
                    roots.root_value(left);
                    roots.root_value(right);
                    Vm::binary_inline(agent, op, &left, &right)?
                };
                vm.stack.push(value);
            }
            Op::BinaryImm => {
                let left = vm.pop();
                let right = body
                    .consts
                    .get(inst.imm() as usize)
                    .copied()
                    .unwrap_or(Value::Undefined);
                let op = binary_op(inst.a())
                    .ok_or_else(|| internal(Op::BinaryImm, "unknown binary operation"))?;
                // Mirror `Step::BinaryImm`: a Number left operand skips the
                // root scope and inlines the number-number immediate shape.
                let value = match left.as_number() {
                    Some(num) if super::vm::skip_numeric_roots() => match right
                        .as_number()
                        .and_then(|imm| super::vm::imm_binary_inline(op, num, imm))
                    {
                        Some(value) => value,
                        None => crate::expr::apply_binary(agent, op, &left, &right)?,
                    },
                    _ => {
                        let mut roots = crux::heap::RootScope::new();
                        roots.root_value(left);
                        Vm::binary_inline(agent, op, &left, &right)?
                    }
                };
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
                backward_edge(agent, target, vm.activation.ip, &mut work)?;
                vm.activation.ip = target;
            }
            Op::JumpIfTrue => {
                let value = vm.pop();
                if truthy(&value) {
                    let target = inst.jump_target(at);
                    backward_edge(agent, target, vm.activation.ip, &mut work)?;
                    vm.activation.ip = target;
                }
            }
            Op::JumpIfFalse => match inst.a() {
                0 => {
                    let value = vm.pop();
                    if !truthy(&value) {
                        let target = inst.jump_target(at);
                        backward_edge(agent, target, vm.activation.ip, &mut work)?;
                        vm.activation.ip = target;
                    }
                }
                GUARD_MEMBER => {
                    let guard = body
                        .side
                        .member_guards
                        .get(inst.b() as usize)
                        .ok_or_else(|| internal(Op::JumpIfFalse, "member guard out of range"))?;
                    if !member_guard_holds(vm, agent, guard) {
                        vm.activation.ip = inst.jump_target(at);
                    }
                }
                GUARD_GLOBAL => {
                    let guard = body
                        .side
                        .global_guards
                        .get(inst.b() as usize)
                        .ok_or_else(|| internal(Op::JumpIfFalse, "global guard out of range"))?;
                    if !global_guard_holds(vm, agent, guard) {
                        vm.activation.ip = inst.jump_target(at);
                    }
                }
                _ => return Err(internal(Op::JumpIfFalse, "unknown guard kind")),
            },
            Op::JumpIfTrueKeep => {
                let value = vm.pop();
                vm.stack.push(value);
                if truthy(&value) {
                    let target = inst.jump_target(at);
                    backward_edge(agent, target, vm.activation.ip, &mut work)?;
                    vm.activation.ip = target;
                }
            }
            Op::JumpIfFalseKeep => {
                let value = vm.pop();
                vm.stack.push(value);
                if !truthy(&value) {
                    let target = inst.jump_target(at);
                    backward_edge(agent, target, vm.activation.ip, &mut work)?;
                    vm.activation.ip = target;
                }
            }
            Op::JumpIfNullish => {
                // The optional-chain guard: the duplicated receiver is consumed
                // on fall-through and kept (as the chain value) on the jump.
                let value = vm.pop();
                if is_nullish(&value) {
                    vm.stack.push(value);
                    let target = inst.jump_target(at);
                    backward_edge(agent, target, vm.activation.ip, &mut work)?;
                    vm.activation.ip = target;
                }
            }
            Op::JumpIfNotNullish => {
                // The `??`/`??=` guard: the operand is left for the caller's
                // following `Pop` (or store) on both paths.
                let value = vm.pop();
                vm.stack.push(value);
                if !is_nullish(&value) {
                    let target = inst.jump_target(at);
                    backward_edge(agent, target, vm.activation.ip, &mut work)?;
                    vm.activation.ip = target;
                }
            }
            Op::JumpIfCompare => {
                let left = vm.pop();
                let limit =
                    body.side.rel_limits.get(inst.b() as usize).ok_or_else(|| {
                        internal(Op::JumpIfCompare, "relational limit out of range")
                    })?;
                let right = match limit {
                    RelLimit::Imm(number) => Value::Number(*number),
                    RelLimit::Slot(slot) => *vm.frame_get(*slot),
                    RelLimit::Global(name) => vm.load_global_value(agent, *name)?,
                };
                let op = binary_op(inst.a())
                    .ok_or_else(|| internal(Op::JumpIfCompare, "unknown comparison"))?;
                let value = if super::vm::skip_numeric_roots()
                    && left.as_number().is_some()
                    && right.as_number().is_some()
                {
                    Vm::binary_inline(agent, op, &left, &right)?
                } else {
                    let mut roots = crux::heap::RootScope::new();
                    roots.root_value(left);
                    roots.root_value(right);
                    Vm::binary_inline(agent, op, &left, &right)?
                };
                if truthy(&value) {
                    let target = inst.jump_target(at);
                    backward_edge(agent, target, vm.activation.ip, &mut work)?;
                    vm.activation.ip = target;
                }
            }
            Op::JumpIfCompareImm => {
                let left = vm.pop();
                let right = body
                    .consts
                    .get(inst.b() as usize)
                    .copied()
                    .unwrap_or(Value::Undefined);
                let op = binary_op(inst.a())
                    .ok_or_else(|| internal(Op::JumpIfCompareImm, "unknown comparison"))?;
                let value = match left.as_number() {
                    Some(num) if super::vm::skip_numeric_roots() => match right
                        .as_number()
                        .and_then(|imm| super::vm::imm_binary_inline(op, num, imm))
                    {
                        Some(value) => value,
                        None => crate::expr::apply_binary(agent, op, &left, &right)?,
                    },
                    _ => {
                        let mut roots = crux::heap::RootScope::new();
                        roots.root_value(left);
                        Vm::binary_inline(agent, op, &left, &right)?
                    }
                };
                if truthy(&value) {
                    let target = inst.jump_target(at);
                    backward_edge(agent, target, vm.activation.ip, &mut work)?;
                    vm.activation.ip = target;
                }
            }

            // ----- fused loop body and head -----
            Op::RunRegBody => {
                // The same leaf program the `Step` VM's `RunRegBody` runs:
                // address the current frame, truncate the run's transient
                // stack use, and let a call op withdraw to the driver (the
                // record resumes this instruction).
                let ops = body
                    .side
                    .reg_bodies
                    .get(inst.imm() as usize)
                    .ok_or_else(|| internal(Op::RunRegBody, "register body out of range"))?;
                let start = vm.activation.reg_resume.take();
                if start.is_some() {
                    // The driver landed the withdrawn call's result on the
                    // stack, where the call op would have left it in `acc`.
                    vm.activation.acc = vm.pop();
                }
                let stack_len = vm.stack.len();
                match vm.run_leaf_ops::<true, false>(
                    agent,
                    ops.as_ref(),
                    start.unwrap_or(0) as usize,
                    None,
                    work.is_some().then_some(body),
                ) {
                    Ok(_) if vm.activation.reg_resume.is_some() => {
                        // Re-enter this instruction on resume: the record
                        // resumes the ops at its op.
                        vm.activation.ip -= 1;
                        return Ok(VmOutcome::Call);
                    }
                    Ok(_) => vm.stack.truncate(stack_len),
                    Err(error) => {
                        vm.stack.truncate(stack_len);
                        return Err(error);
                    }
                }
            }
            Op::FastLoopHead => {
                // The fused canonical loop back-edge: the same increment,
                // re-test and jump the `Step` head performs, so the loop body
                // runs inline and the back-edge is one dispatch.
                let head = body
                    .side
                    .loop_heads
                    .get(inst.imm() as usize)
                    .ok_or_else(|| internal(Op::FastLoopHead, "loop head out of range"))?;
                backward_edge(agent, head.body_start, vm.activation.ip, &mut work)?;
                vm.fast_loop_inc(agent, head.var, head.inc)?;
                if vm.fast_loop_test(agent, head.var, head.op, head.limit)? {
                    vm.activation.ip = head.body_start;
                } else {
                    vm.activation.ip = head.after;
                }
            }
            Op::FastLoopBind => {
                // Seed the dedicated counter (and, on the `num` route, the
                // loop's Number slot) from the loop binding, exactly like the
                // `Step` VM's `FastLoopBind`.
                let var = *body
                    .side
                    .loop_vars
                    .get(inst.imm() as usize)
                    .ok_or_else(|| internal(Op::FastLoopBind, "loop var out of range"))?;
                vm.fast_loop_bind(agent, var, loop_num_slot(inst.b()))?;
            }
            Op::FastLoopStore => {
                let var = *body
                    .side
                    .loop_vars
                    .get(inst.imm() as usize)
                    .ok_or_else(|| internal(Op::FastLoopStore, "loop var out of range"))?;
                vm.fast_loop_store(agent, var, loop_num_slot(inst.b()))?;
            }
            Op::PushAcc => vm.stack.push(Value::Number(vm.activation.loop_counter)),
            Op::PopAcc => {
                // The accumulator-path counter store is gated to a Number RHS,
                // so the popped value is a Number; the release fallback keeps
                // a gate bug from panicking the process.
                let value = vm.pop();
                debug_assert!(
                    value.is_number(),
                    "the acc-path counter store is gated to a Number"
                );
                vm.activation.loop_counter = value.as_number().unwrap_or(0.0);
            }
            Op::IncAcc => vm.activation.loop_counter += 1.0,
            Op::DecAcc => vm.activation.loop_counter -= 1.0,
            Op::BuilderBind => vm.builder_bind(inst.b() as usize),
            Op::BuilderStore => vm.builder_store(inst.b() as usize),

            // ----- calls -----
            Op::Call => {
                let argc = argument_count(vm, inst.a())?;
                match inst.imm() {
                    CALL_APPLY => vm.do_call_apply(agent, argc, ApplyKind::Apply)?,
                    CALL_CALL => vm.do_call_apply(agent, argc, ApplyKind::Call)?,
                    imm => {
                        let direct_eval = imm == CALL_DIRECT_EVAL;
                        if inst.b() == NONE_B {
                            let n = vm.stack.len();
                            if n > argc {
                                let callee = vm.stack[n - argc - 1];
                                record_core_call_site(agent, body, at, &callee);
                            }
                            vm.do_call_fast(agent, argc, direct_eval)?;
                        } else {
                            let slot = inst.b() as usize;
                            let callee = *vm.frame_get(slot);
                            record_core_call_site(agent, body, at, &callee);
                            vm.do_call_fast_slot(agent, slot, None, argc)?;
                        }
                    }
                }
                if let Some(outcome) = vm.withdrawn_call_outcome() {
                    return Ok(outcome);
                }
            }
            Op::CallGlobal => {
                let argc = inst.a() as usize;
                let name = inst.imm();
                if inst.b() != NONE_B {
                    push_arg_slots(vm, body, inst.b() as u32)?;
                }
                if core_call_recording(agent) {
                    let callee = vm.load_global_value(agent, name)?;
                    record_core_call_site(agent, body, at, &callee);
                }
                vm.do_call_fast_global(agent, name, None, argc, false)?;
                if let Some(outcome) = vm.withdrawn_call_outcome() {
                    return Ok(outcome);
                }
            }
            Op::CallSlot => {
                let argc = inst.a() as usize;
                if inst.imm() != NONE {
                    push_arg_slots(vm, body, inst.imm())?;
                }
                let slot = inst.b() as usize;
                let callee = *vm.frame_get(slot);
                record_core_call_site(agent, body, at, &callee);
                vm.do_call_fast_slot(agent, slot, None, argc)?;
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
                let argc = argument_count(vm, inst.a())?;
                if vm.stack.len() <= argc {
                    return Err(JsError::new(
                        ErrorKind::SyntaxError,
                        "Construct underflowed the value stack".into(),
                    ));
                }
                vm.do_construct_fast_stack(agent, argc)?;
            }
            Op::TailCall => {
                let argc = argument_count(vm, inst.a())?;
                let direct_eval = inst.imm() != NONE;
                return vm.tail_call_fast(agent, argc, direct_eval, carrier);
            }
            Op::Return => {
                let value = vm.pop();
                match vm.control_transfer(agent, carrier, Ctl::Return { value })? {
                    CtlResult::Continue => {}
                    CtlResult::Done(outcome) => return Ok(outcome),
                }
            }
            Op::ReturnUndefined => match vm.control_transfer(
                agent,
                carrier,
                Ctl::Return {
                    value: Value::Undefined,
                },
            )? {
                CtlResult::Continue => {}
                CtlResult::Done(outcome) => return Ok(outcome),
            },

            // ----- object / array literals -----
            Op::NewObject => match inst.a() {
                0 => {
                    let proto = agent
                        .current_realm()?
                        .intrinsics
                        .object_prototype()
                        .and_then(|value| crate::context::as_object(&value));
                    let object = crux::object::JsObject::ordinary_object_create(proto);
                    vm.stack.push(Value::Object(object));
                }
                1 => {
                    // The whole-literal fast create: `imm` addresses a static
                    // key slice and the matching values are already on the
                    // stack in source order.
                    let names = body
                        .side
                        .name_slices
                        .get(inst.imm() as usize)
                        .ok_or_else(|| internal(Op::NewObject, "name slice out of range"))?;
                    let count = names.len();
                    if vm.stack.len() < count {
                        return Err(JsError::new(
                            ErrorKind::SyntaxError,
                            "NewObject underflowed the value stack".into(),
                        ));
                    }
                    let base = vm.stack.len() - count;
                    let object = object_fast_create(agent, names.as_ref(), &vm.stack[base..])?;
                    vm.stack.truncate(base);
                    vm.stack.push(object);
                }
                4 => {
                    let slot = inst.b() as usize;
                    let value = crate::function::create_unmapped_arguments_object(
                        agent,
                        vm.current_call_args(),
                    )?;
                    *vm.frame_get_mut(slot) = value;
                    record_arguments_object(vm, agent, value)?;
                }
                5 => {
                    let slot = inst.b() as usize;
                    let formals =
                        body.side
                            .name_slices
                            .get(inst.imm() as usize)
                            .ok_or_else(|| {
                                internal(Op::NewObject, "arguments name slice out of range")
                            })?;
                    let func = agent
                        .running_context()?
                        .function
                        .unwrap_or(Value::Undefined);
                    let names: Vec<JsString> = formals.iter().map(|id| crux::lookup(*id)).collect();
                    let value = crate::function::create_mapped_arguments_object(
                        agent,
                        func,
                        vm.current_call_args(),
                        &names,
                        vm.activation.lexical_env,
                    )?;
                    *vm.frame_get_mut(slot) = value;
                    record_arguments_object(vm, agent, value)?;
                }
                _ => return Err(internal(Op::NewObject, "unknown new-object form")),
            },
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
                } else if inst.b() == NONE_B {
                    // A pooled `PropertyKey` (`imm`): the atom field cannot carry
                    // a symbol or a pre-resolved key.
                    let key = body
                        .side
                        .property_keys
                        .get(inst.imm() as usize)
                        .ok_or_else(|| internal(Op::ObjectKey, "property key out of range"))?
                        .clone();
                    let value = vm.pop();
                    let object = vm.pop();
                    let mut roots = crux::heap::RootScope::new();
                    roots.root_value(object);
                    roots.root_value(value);
                    let ValueKind::Object(obj) = object.kind() else {
                        return Err(JsError::new(ErrorKind::TypeError, "not an object".into()));
                    };
                    object_init_key(&obj, key, value, set_name)?;
                    vm.stack.push(object);
                } else {
                    let value = vm.pop();
                    let object = vm.pop();
                    let name = inst.imm();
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
                if inst.a() == 0 {
                    let array = crate::builtins::array::array_create(agent, 0.0)?;
                    vm.array_index_stack.push(0);
                    vm.stack.push(Value::Object(array));
                } else {
                    let count = inst.imm() as usize;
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
            Op::ArrayEnd => {
                let array = vm.pop();
                let length = vm.array_index_stack.pop().ok_or_else(|| {
                    JsError::new(ErrorKind::SyntaxError, "ArrayEnd without an array".into())
                })?;
                let mut roots = crux::heap::RootScope::new();
                roots.root_value(array);
                let ValueKind::Object(obj) = array.kind() else {
                    return Err(JsError::new(ErrorKind::TypeError, "not an object".into()));
                };
                let needs_set = match obj.array_length_dense() {
                    Some(current) => current as usize != length,
                    None => true,
                };
                if needs_set {
                    obj.set(
                        &JsString::from_utf8("length"),
                        Value::Number(length as f64),
                        true,
                    )?;
                }
                vm.stack.push(array);
            }

            // ----- closures -----
            Op::CreateClosure | Op::CreateArrow => {
                let site = body
                    .side
                    .closures
                    .get(inst.imm() as usize)
                    .ok_or_else(|| internal(inst.op(), "closure site out of range"))?;
                if let ClosureSite::Declaration {
                    function,
                    frame_slot,
                    context_slot,
                    outer_chain,
                    per_iteration_chain,
                    ..
                } = site
                {
                    let env = agent.running_context()?.lexical_environment;
                    let value = crate::function::instantiate_function(
                        agent,
                        function,
                        env,
                        vm.activation.strict,
                        outer_chain.clone(),
                        per_iteration_chain.clone(),
                        false,
                        None,
                        None,
                    )?;
                    if let Some(slot) = frame_slot {
                        *vm.frame_get_mut(*slot) = value;
                    } else if let Some(index) = context_slot {
                        vm.context_chain_env(0)?.set_slot(*index, value);
                    } else {
                        return Err(internal(
                            inst.op(),
                            "function declaration without a binding slot",
                        ));
                    }
                } else if let ClosureSite::MethodName { name, function } = site {
                    let object = vm.pop();
                    let mut roots = crux::heap::RootScope::new();
                    roots.root_value(object);
                    object_method(
                        agent,
                        vm.activation.lexical_env,
                        &object,
                        PropertyKey::String(*name),
                        function,
                        vm.activation.strict,
                    )?;
                    vm.stack.push(object);
                } else if let ClosureSite::MethodComputed { function } = site {
                    let key = vm.pop();
                    let object = vm.pop();
                    let mut roots = crux::heap::RootScope::new();
                    roots.root_value(object);
                    roots.root_value(key);
                    let key = to_property_key(agent, &key)?;
                    object_method(
                        agent,
                        vm.activation.lexical_env,
                        &object,
                        key,
                        function,
                        vm.activation.strict,
                    )?;
                    vm.stack.push(object);
                } else if let ClosureSite::AccessorName {
                    name,
                    get,
                    param,
                    body: accessor_body,
                    span,
                } = site
                {
                    let object = vm.pop();
                    let mut roots = crux::heap::RootScope::new();
                    roots.root_value(object);
                    object_accessor(
                        agent,
                        vm.activation.lexical_env,
                        &object,
                        PropertyKey::String(*name),
                        *get,
                        param.as_ref(),
                        accessor_body,
                        vm.activation.strict,
                        *span,
                    )?;
                    vm.stack.push(object);
                } else if let ClosureSite::AccessorComputed {
                    get,
                    param,
                    body: accessor_body,
                    span,
                } = site
                {
                    let key = vm.pop();
                    let object = vm.pop();
                    let mut roots = crux::heap::RootScope::new();
                    roots.root_value(object);
                    roots.root_value(key);
                    let key = to_property_key(agent, &key)?;
                    object_accessor(
                        agent,
                        vm.activation.lexical_env,
                        &object,
                        key,
                        *get,
                        param.as_ref(),
                        accessor_body,
                        vm.activation.strict,
                        *span,
                    )?;
                    vm.stack.push(object);
                } else {
                    let env = agent.running_context()?.lexical_environment;
                    let value = match site {
                        ClosureSite::Function {
                            function,
                            strict,
                            named,
                            outer_chain,
                            per_iteration_chain,
                            site,
                        } => crate::function::instantiate_function_expression(
                            agent,
                            function,
                            env,
                            *strict,
                            outer_chain.clone(),
                            per_iteration_chain.clone(),
                            named.clone(),
                            Some(site),
                        )?,
                        ClosureSite::Arrow {
                            is_async,
                            params,
                            body: arrow_body,
                            strict,
                            named,
                            outer_chain,
                            per_iteration_chain,
                            span,
                            site,
                        } => crate::function::instantiate_arrow(
                            agent,
                            *is_async,
                            params.as_slice(),
                            arrow_body,
                            env,
                            *strict,
                            outer_chain.clone(),
                            per_iteration_chain.clone(),
                            *span,
                            named.clone(),
                            Some(site),
                        )?,
                        ClosureSite::Declaration { .. }
                        | ClosureSite::MethodName { .. }
                        | ClosureSite::MethodComputed { .. }
                        | ClosureSite::AccessorName { .. }
                        | ClosureSite::AccessorComputed { .. } => {
                            return Err(internal(inst.op(), "unexpected closure site"));
                        }
                    };
                    vm.stack.push(value);
                }
            }

            // ----- blocks / per-iteration environments -----
            Op::EnterBlock => {
                let site = body
                    .side
                    .declarations
                    .get(inst.imm() as usize)
                    .ok_or_else(|| internal(Op::EnterBlock, "declaration site out of range"))?;
                if let Some(outcome) = enter_declaration(vm, agent, carrier, run, site, at)? {
                    return Ok(outcome);
                }
            }
            Op::LeaveBlock => {
                let popped = vm.env_stack.pop().ok_or_else(|| {
                    JsError::new(ErrorKind::SyntaxError, "Environment stack underflow".into())
                })?;
                let mut resources = popped.drain_disposable_resources();
                resources.reverse();
                vm.activation.lexical_env = popped.outer().unwrap_or(popped);
                if !resources.is_empty() {
                    let completion = Completion::Normal(vm.activation.completion);
                    if let Some(outcome) = vm.start_scope_disposal(
                        agent,
                        carrier,
                        resources,
                        completion,
                        crate::ir::DisposalResume::ApplyCompletion,
                    )? {
                        return Ok(outcome);
                    }
                }
            }
            Op::PerIteration => {
                let names = body
                    .side
                    .name_lists
                    .get(inst.imm() as usize)
                    .ok_or_else(|| internal(Op::PerIteration, "name list out of range"))?;
                match inst.a() {
                    PER_ITERATION_EACH => {
                        let last = vm.activation.lexical_env;
                        let outer = last.outer().ok_or_else(|| {
                            JsError::new(
                                ErrorKind::ReferenceError,
                                "No outer environment for per-iteration bindings".into(),
                            )
                        })?;
                        let env =
                            crate::env::new_per_iteration_environment(Some(outer), &last, names)?;
                        if let EnvRecord::Declarative(declarative) = &*env {
                            declarative.mark_context_transparent();
                        }
                        vm.activation.lexical_env = env;
                    }
                    PER_ITERATION_ENTER => {
                        let source = vm
                            .activation
                            .body_context
                            .unwrap_or(vm.activation.lexical_env);
                        let env = crate::env::new_per_iteration_environment(
                            Some(vm.activation.lexical_env),
                            &source,
                            names,
                        )?;
                        if let EnvRecord::Declarative(declarative) = &*env {
                            declarative.mark_context_transparent();
                        }
                        vm.activation.lexical_env = env;
                        vm.env_stack.push(env);
                    }
                    PER_ITERATION_TDZ => {
                        let old_env = vm.activation.lexical_env;
                        let env = crate::env::new_declarative_environment(Some(old_env));
                        for name in names.iter() {
                            env.create_mutable_binding(name, false)?;
                        }
                        vm.activation.lexical_env = env;
                        vm.env_stack.push(env);
                    }
                    _ => return Err(internal(Op::PerIteration, "unknown per-iteration form")),
                }
            }

            // ----- try / throw / finally -----
            Op::EnterTry => {
                vm.try_stack.push(TryFrame {
                    handler: inst.imm() as usize,
                    saved_env: vm.activation.lexical_env,
                    env_depth: vm.env_stack.len(),
                    saved_strict: vm.activation.strict,
                });
            }
            Op::ExitTry => {
                // The lowering emits `ExitTry` through a relative jump patch,
                // so its `imm` is the displacement to the step after the try.
                let after = inst.jump_target(at);
                match vm.control_transfer(agent, carrier, Ctl::Normal { after })? {
                    CtlResult::Continue => {}
                    CtlResult::Done(outcome) => return Ok(outcome),
                }
            }
            Op::Throw => {
                let value = vm.pop();
                match vm.throw_machinery(agent, carrier, value)? {
                    CtlResult::Continue => {}
                    CtlResult::Done(outcome) => return Ok(outcome),
                }
            }
            Op::ThrowReferenceError => {
                return Err(JsError::new(
                    ErrorKind::ReferenceError,
                    "Invalid left-hand side in assignment".into(),
                ));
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
                        match vm.throw_machinery(agent, carrier, value)? {
                            CtlResult::Continue => continue,
                            CtlResult::Done(outcome) => return Ok(outcome),
                        }
                    }
                };
                match vm.control_transfer(agent, carrier, ctl)? {
                    CtlResult::Continue => {}
                    CtlResult::Done(outcome) => return Ok(outcome),
                }
            }

            // ----- iteration -----
            Op::ForInBegin => {
                let top = inst.b() as usize;
                let end = inst.imm() as usize;
                let rhs = vm.pop();
                vm.for_in_begin(agent, top, end, rhs)?;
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
                        vm.activation.ip = back;
                    } else {
                        vm.for_in_stack.pop();
                        vm.activation.ip = done;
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
                        vm.activation.ip = back;
                    } else {
                        vm.for_in_stack.pop();
                        vm.activation.ip = done;
                    }
                }
            }
            Op::ForOfBegin => {
                let top = inst.b() as usize;
                let end = inst.imm() as usize;
                let cursor = if inst.a() == 0 {
                    None
                } else {
                    body.side.for_of_cursors.get(inst.a() as usize - 1).copied()
                };
                let rhs = vm.pop();
                vm.for_of_begin(agent, top, end, cursor, rhs)?;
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
            Op::AsyncForOfBegin => {
                let top = inst.b() as usize;
                let end = inst.imm() as usize;
                let rhs = vm.pop();
                let iterator = async_from_sync_or_async(agent, &rhs)?;
                vm.async_for_of_stack.push(iterator);
                vm.async_for_of_boundaries.push((top, end));
            }
            Op::AsyncForOfNext => {
                let Some(iterator) = vm.async_for_of_stack.last() else {
                    return Err(JsError::new(
                        ErrorKind::SyntaxError,
                        "AsyncForOfNext without a for-await-of".into(),
                    ));
                };
                let iterator = iterator.clone();
                // A rejection of the in-flight `next()` promise propagates
                // without closing the iterator (spec 14.7.5.5): the flag
                // tells the resume path to drop the record instead.
                vm.async_for_of_stepping = true;
                let next_result =
                    crate::function::call(agent, &iterator.next, iterator.iterator, &[])?;
                return Ok(VmOutcome::Suspended(Suspension::Await(next_result)));
            }
            Op::AsyncForOfTest => {
                vm.async_for_of_stepping = false;
                let result = vm.pop();
                let mut roots = crux::heap::RootScope::new();
                roots.root_value(result);
                if iterator_result_done(agent, &result)? {
                    vm.async_for_of_stack.pop();
                    vm.async_for_of_boundaries.pop();
                    vm.activation.ip = inst.imm() as usize;
                } else {
                    let value = iterator_result_value(agent, &result)?;
                    vm.stack.push(value);
                }
            }
            Op::AsyncForOfBind => {
                let value = vm.pop();
                let mut roots = crux::heap::RootScope::new();
                roots.root_value(value);
                let binding = body
                    .side
                    .for_bindings
                    .get(inst.imm() as usize)
                    .ok_or_else(|| internal(Op::AsyncForOfBind, "for binding out of range"))?;
                vm.for_binding_put(agent, binding, value)?;
            }
            Op::AsyncForOfRestore => vm.restore_per_iteration(agent)?,
            Op::AsyncForOfClose => {
                vm.async_for_of_boundaries.pop();
                if let Some(iterator) = vm.async_for_of_stack.pop() {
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
                // `yield*` delegation entry: begin iterating the operand.
                let value = vm.pop();
                let iterator = match get_iterator(agent, &value) {
                    Ok(iterator) => iterator,
                    Err(error) => match vm.throw_js_error(agent, carrier, error)? {
                        CtlResult::Continue => continue,
                        CtlResult::Done(outcome) => return Ok(outcome),
                    },
                };
                vm.ensure_cold().yield_star_stack.push(YieldStarState {
                    iterator,
                    received: Value::Undefined,
                    resumed_return: false,
                });
            }
            Op::YieldStarNext => {
                let site = body
                    .side
                    .yield_star_sites
                    .get(inst.imm() as usize)
                    .ok_or_else(|| internal(Op::YieldStarNext, "yield-star site out of range"))?;
                let Some(state) = vm.ensure_cold().yield_star_stack.last() else {
                    return Err(JsError::new(
                        ErrorKind::SyntaxError,
                        "YieldStarNext without a delegation".into(),
                    ));
                };
                let received = state.received;
                let iterator = state.iterator.clone();
                let next = match crate::expr::iterator_next_method(agent, &iterator) {
                    Ok(next) => next,
                    Err(error) => match vm.throw_js_error(agent, carrier, error)? {
                        CtlResult::Continue => continue,
                        CtlResult::Done(outcome) => return Ok(outcome),
                    },
                };
                let result =
                    match crate::function::call(agent, &next, iterator.iterator, &[received]) {
                        Ok(result) => result,
                        Err(error) => match vm.throw_js_error(agent, carrier, error)? {
                            CtlResult::Continue => continue,
                            CtlResult::Done(outcome) => return Ok(outcome),
                        },
                    };
                let mut roots = crux::heap::RootScope::new();
                roots.root_value(result);
                if !matches!(result.kind(), ValueKind::Object(_)) {
                    // Spec 15.5.5 normal case step a.iii.
                    let error = JsError::new(
                        ErrorKind::TypeError,
                        "yield*: iterator next() result is not an object".into(),
                    );
                    match vm.throw_js_error(agent, carrier, error)? {
                        CtlResult::Continue => continue,
                        CtlResult::Done(outcome) => return Ok(outcome),
                    }
                }
                let done_flag = match iterator_result_done(agent, &result) {
                    Ok(done_flag) => done_flag,
                    Err(error) => match vm.throw_js_error(agent, carrier, error)? {
                        CtlResult::Continue => continue,
                        CtlResult::Done(outcome) => return Ok(outcome),
                    },
                };
                if done_flag {
                    let value = match iterator_result_value(agent, &result) {
                        Ok(value) => value,
                        Err(error) => match vm.throw_js_error(agent, carrier, error)? {
                            CtlResult::Continue => continue,
                            CtlResult::Done(outcome) => return Ok(outcome),
                        },
                    };
                    vm.ensure_cold().yield_star_stack.pop();
                    vm.stack.push(value);
                    vm.activation.ip = site.done;
                } else {
                    // GeneratorYield(innerResult) yields the inner result
                    // object itself; the consumer reads its fields lazily.
                    vm.stack.push(result);
                }
            }
            Op::YieldStarResume => {
                let site = body
                    .side
                    .yield_star_sites
                    .get(inst.imm() as usize)
                    .ok_or_else(|| internal(Op::YieldStarResume, "yield-star site out of range"))?;
                let received = vm.pop();
                match vm.resume_abrupt.take() {
                    None => {
                        if let Some(state) = vm.ensure_cold().yield_star_stack.last_mut() {
                            state.received = received;
                        }
                        vm.activation.ip = site.loop_top;
                    }
                    Some(ResumeAbrupt::Throw(value)) => {
                        let iterator = match vm.ensure_cold().yield_star_stack.last() {
                            Some(state) => state.iterator.clone(),
                            None => {
                                return Err(JsError::new(
                                    ErrorKind::SyntaxError,
                                    "YieldStarResume without a delegation".into(),
                                ));
                            }
                        };
                        let mut roots = crux::heap::RootScope::new();
                        roots.root_value(value);
                        let throw_method = match crate::context::get_property(
                            agent,
                            &iterator.iterator,
                            &JsString::from_utf8("throw"),
                            iterator.iterator,
                        ) {
                            Ok(method) => method,
                            Err(error) => match vm.throw_js_error(agent, carrier, error)? {
                                CtlResult::Continue => continue,
                                CtlResult::Done(outcome) => return Ok(outcome),
                            },
                        };
                        if is_callable(&throw_method) {
                            let inner = match crate::function::call(
                                agent,
                                &throw_method,
                                iterator.iterator,
                                &[value],
                            ) {
                                Ok(inner) => inner,
                                Err(error) => match vm.throw_js_error(agent, carrier, error)? {
                                    CtlResult::Continue => continue,
                                    CtlResult::Done(outcome) => return Ok(outcome),
                                },
                            };
                            let mut roots = crux::heap::RootScope::new();
                            roots.root_value(inner);
                            if !matches!(inner.kind(), ValueKind::Object(_)) {
                                // Spec 15.5.5 throw case step b.iii.
                                let error = JsError::new(
                                    ErrorKind::TypeError,
                                    "yield*: iterator throw() result is not an object".into(),
                                );
                                match vm.throw_js_error(agent, carrier, error)? {
                                    CtlResult::Continue => continue,
                                    CtlResult::Done(outcome) => return Ok(outcome),
                                }
                            }
                            let done_flag = match iterator_result_done(agent, &inner) {
                                Ok(done_flag) => done_flag,
                                Err(error) => match vm.throw_js_error(agent, carrier, error)? {
                                    CtlResult::Continue => continue,
                                    CtlResult::Done(outcome) => return Ok(outcome),
                                },
                            };
                            if done_flag {
                                let value = match iterator_result_value(agent, &inner) {
                                    Ok(value) => value,
                                    Err(error) => {
                                        match vm.throw_js_error(agent, carrier, error)? {
                                            CtlResult::Continue => continue,
                                            CtlResult::Done(outcome) => return Ok(outcome),
                                        }
                                    }
                                };
                                vm.ensure_cold().yield_star_stack.pop();
                                vm.stack.push(value);
                                vm.activation.ip = site.done;
                            } else {
                                vm.stack.push(inner);
                                vm.activation.ip = site.yield_at;
                            }
                        } else {
                            // No throw method: IteratorClose with a normal
                            // completion, then a protocol-violation TypeError.
                            if let Err(error) = iterator_close(agent, &iterator) {
                                match vm.throw_js_error(agent, carrier, error)? {
                                    CtlResult::Continue => continue,
                                    CtlResult::Done(outcome) => return Ok(outcome),
                                }
                            }
                            vm.ensure_cold().yield_star_stack.pop();
                            let violation = JsError::new(
                                ErrorKind::TypeError,
                                "yield* protocol violation: iterator has no throw method".into(),
                            );
                            match vm.throw_js_error(agent, carrier, violation)? {
                                CtlResult::Continue => continue,
                                CtlResult::Done(outcome) => return Ok(outcome),
                            }
                        }
                    }
                    Some(ResumeAbrupt::Return(value)) => {
                        let iterator = match vm.ensure_cold().yield_star_stack.last() {
                            Some(state) => state.iterator.clone(),
                            None => {
                                return Err(JsError::new(
                                    ErrorKind::SyntaxError,
                                    "YieldStarResume without a delegation".into(),
                                ));
                            }
                        };
                        let mut roots = crux::heap::RootScope::new();
                        roots.root_value(value);
                        let return_method = match crate::context::get_property(
                            agent,
                            &iterator.iterator,
                            &JsString::from_utf8("return"),
                            iterator.iterator,
                        ) {
                            Ok(method) => method,
                            Err(error) => match vm.throw_js_error(agent, carrier, error)? {
                                CtlResult::Continue => continue,
                                CtlResult::Done(outcome) => return Ok(outcome),
                            },
                        };
                        if is_callable(&return_method) {
                            let inner = match crate::function::call(
                                agent,
                                &return_method,
                                iterator.iterator,
                                &[value],
                            ) {
                                Ok(inner) => inner,
                                Err(error) => match vm.throw_js_error(agent, carrier, error)? {
                                    CtlResult::Continue => continue,
                                    CtlResult::Done(outcome) => return Ok(outcome),
                                },
                            };
                            let mut roots = crux::heap::RootScope::new();
                            roots.root_value(inner);
                            if !matches!(inner.kind(), ValueKind::Object(_)) {
                                // Spec 15.5.5 return case step c.vi.
                                let error = JsError::new(
                                    ErrorKind::TypeError,
                                    "yield*: iterator return() result is not an object".into(),
                                );
                                match vm.throw_js_error(agent, carrier, error)? {
                                    CtlResult::Continue => continue,
                                    CtlResult::Done(outcome) => return Ok(outcome),
                                }
                            }
                            let done_flag = match iterator_result_done(agent, &inner) {
                                Ok(done_flag) => done_flag,
                                Err(error) => match vm.throw_js_error(agent, carrier, error)? {
                                    CtlResult::Continue => continue,
                                    CtlResult::Done(outcome) => return Ok(outcome),
                                },
                            };
                            if done_flag {
                                // A done return result completes the generator
                                // with ReturnCompletion of its value.
                                let value = match iterator_result_value(agent, &inner) {
                                    Ok(value) => value,
                                    Err(error) => {
                                        match vm.throw_js_error(agent, carrier, error)? {
                                            CtlResult::Continue => continue,
                                            CtlResult::Done(outcome) => return Ok(outcome),
                                        }
                                    }
                                };
                                vm.ensure_cold().yield_star_stack.pop();
                                match vm.control_transfer(agent, carrier, Ctl::Return { value })? {
                                    CtlResult::Continue => {}
                                    CtlResult::Done(outcome) => return Ok(outcome),
                                }
                            } else {
                                vm.stack.push(inner);
                                vm.activation.ip = site.yield_at;
                            }
                        } else {
                            // No return method: the delegation completes with
                            // the return completion carrying the received value.
                            vm.ensure_cold().yield_star_stack.pop();
                            match vm.control_transfer(agent, carrier, Ctl::Return { value })? {
                                CtlResult::Continue => {}
                                CtlResult::Done(outcome) => return Ok(outcome),
                            }
                        }
                    }
                }
            }
            Op::Await => {
                let value = vm.pop();
                return Ok(VmOutcome::Suspended(Suspension::Await(value)));
            }
            Op::AsyncYieldStarBegin => {
                let value = vm.pop();
                let iterator = get_async_iterator_record(agent, &value)?;
                vm.ensure_cold().yield_star_stack.push(YieldStarState {
                    iterator,
                    received: Value::Undefined,
                    resumed_return: false,
                });
            }
            Op::AsyncYieldStarNext => {
                let Some(state) = vm.ensure_cold().yield_star_stack.last() else {
                    return Err(JsError::new(
                        ErrorKind::SyntaxError,
                        "AsyncYieldStarNext without a delegation".into(),
                    ));
                };
                let received = state.received;
                let iterator = state.iterator.clone();
                let next = crate::expr::iterator_next_method(agent, &iterator)?;
                let result = crate::function::call(agent, &next, iterator.iterator, &[received])?;
                return Ok(VmOutcome::Suspended(Suspension::Await(result)));
            }
            Op::AsyncYieldStarInspect => {
                let result = vm.pop();
                if !matches!(result.kind(), ValueKind::Object(_) | ValueKind::Function(_)) {
                    // The awaited inner result must be an object (spec 15.5.5);
                    // the check runs after the await.
                    let error = JsError::new(
                        ErrorKind::TypeError,
                        "yield*: iterator result is not an object".into(),
                    );
                    match vm.throw_js_error(agent, carrier, error)? {
                        CtlResult::Continue => {}
                        CtlResult::Done(outcome) => return Ok(outcome),
                    }
                    continue;
                }
                let mut roots = crux::heap::RootScope::new();
                roots.root_value(result);
                let done_flag = match iterator_result_done(agent, &result) {
                    Ok(done_flag) => done_flag,
                    Err(error) => match vm.throw_js_error(agent, carrier, error)? {
                        CtlResult::Continue => continue,
                        CtlResult::Done(outcome) => return Ok(outcome),
                    },
                };
                let value = match iterator_result_value(agent, &result) {
                    Ok(value) => value,
                    Err(error) => match vm.throw_js_error(agent, carrier, error)? {
                        CtlResult::Continue => continue,
                        CtlResult::Done(outcome) => return Ok(outcome),
                    },
                };
                if done_flag {
                    let resumed_return = vm
                        .ensure_cold()
                        .yield_star_stack
                        .last()
                        .is_some_and(|state| state.resumed_return);
                    vm.ensure_cold().yield_star_stack.pop();
                    if resumed_return {
                        // spec 15.5.5 return case: a done return result
                        // completes the body with a return completion of its
                        // value.
                        match vm.control_transfer(agent, carrier, Ctl::Return { value })? {
                            CtlResult::Continue => {}
                            CtlResult::Done(outcome) => return Ok(outcome),
                        }
                    } else {
                        vm.stack.push(value);
                        vm.activation.ip = inst.imm() as usize;
                    }
                } else {
                    vm.stack.push(value);
                }
            }
            Op::AsyncYieldStarResume => {
                let received = vm.pop();
                match vm.resume_abrupt.take() {
                    None => {
                        if let Some(state) = vm.ensure_cold().yield_star_stack.last_mut() {
                            state.received = received;
                            state.resumed_return = false;
                        }
                        vm.activation.ip = inst.b() as usize;
                    }
                    Some(ResumeAbrupt::Throw(value)) => {
                        let iterator = match vm.ensure_cold().yield_star_stack.last() {
                            Some(state) => state.iterator.clone(),
                            None => {
                                return Err(JsError::new(
                                    ErrorKind::SyntaxError,
                                    "AsyncYieldStarResume without a delegation".into(),
                                ));
                            }
                        };
                        if let Some(state) = vm.ensure_cold().yield_star_stack.last_mut() {
                            state.resumed_return = false;
                        }
                        let mut roots = crux::heap::RootScope::new();
                        roots.root_value(value);
                        let throw_method = crate::context::get_property(
                            agent,
                            &iterator.iterator,
                            &JsString::from_utf8("throw"),
                            iterator.iterator,
                        )?;
                        if is_callable(&throw_method) {
                            let inner = crate::function::call(
                                agent,
                                &throw_method,
                                iterator.iterator,
                                &[value],
                            )?;
                            vm.activation.ip = inst.imm() as usize;
                            return Ok(VmOutcome::Suspended(Suspension::Await(inner)));
                        }
                        iterator_close(agent, &iterator)?;
                        vm.ensure_cold().yield_star_stack.pop();
                        // spec 15.5.5 throw case, no-throw branch: after
                        // closing, the protocol violation is a TypeError.
                        let violation = JsError::new(
                            ErrorKind::TypeError,
                            "yield* protocol violation: iterator has no throw method".into(),
                        );
                        match vm.throw_js_error(agent, carrier, violation)? {
                            CtlResult::Continue => {}
                            CtlResult::Done(outcome) => return Ok(outcome),
                        }
                    }
                    Some(ResumeAbrupt::Return(value)) => {
                        let iterator = match vm.ensure_cold().yield_star_stack.last() {
                            Some(state) => state.iterator.clone(),
                            None => {
                                return Err(JsError::new(
                                    ErrorKind::SyntaxError,
                                    "AsyncYieldStarResume without a delegation".into(),
                                ));
                            }
                        };
                        if let Some(state) = vm.ensure_cold().yield_star_stack.last_mut() {
                            state.resumed_return = true;
                        }
                        let mut roots = crux::heap::RootScope::new();
                        roots.root_value(value);
                        let return_method = crate::context::get_property(
                            agent,
                            &iterator.iterator,
                            &JsString::from_utf8("return"),
                            iterator.iterator,
                        )?;
                        if is_callable(&return_method) {
                            let inner = crate::function::call(
                                agent,
                                &return_method,
                                iterator.iterator,
                                &[value],
                            )?;
                            vm.activation.ip = inst.imm() as usize;
                            return Ok(VmOutcome::Suspended(Suspension::Await(inner)));
                        }
                        vm.ensure_cold().yield_star_stack.pop();
                        // spec 15.5.5 return case step b: no return method —
                        // await the received value, then return it.
                        return Ok(VmOutcome::Suspended(Suspension::AwaitReturn(value)));
                    }
                }
            }

            // ----- completion register -----
            Op::Completion => {
                let handler = inst.imm() as usize;
                match inst.a() {
                    // set / reset / normalize
                    0 => {
                        let value = vm.pop();
                        vm.activation.completion = value;
                        vm.activation.completion_is_empty = false;
                    }
                    1 => {
                        vm.activation.completion = Value::Undefined;
                        vm.activation.completion_is_empty = true;
                    }
                    2 => {
                        if vm.activation.completion_is_empty {
                            vm.activation.completion = Value::Undefined;
                            vm.activation.completion_is_empty = false;
                        }
                    }
                    // save / restore (a finally's completion and pending-control
                    // snapshot)
                    3 => {
                        vm.completion_stack
                            .push((vm.activation.completion, vm.activation.completion_is_empty));
                        let saved_len = vm.pending.len();
                        let saved_top = vm.pending.last().cloned();
                        if let Some(entry) = vm
                            .ensure_cold()
                            .pending_saves
                            .iter_mut()
                            .find(|(key, _, _)| *key == handler)
                        {
                            entry.1 = saved_len;
                            entry.2 = saved_top;
                        } else {
                            vm.ensure_cold()
                                .pending_saves
                                .push((handler, saved_len, saved_top));
                        }
                    }
                    4 => {
                        if let Some((value, empty)) = vm.completion_stack.pop() {
                            vm.activation.completion = value;
                            vm.activation.completion_is_empty = empty;
                        }
                        if let Some(position) = vm
                            .ensure_cold()
                            .pending_saves
                            .iter()
                            .position(|(key, _, _)| *key == handler)
                        {
                            let (_, saved_len, saved_top) =
                                vm.ensure_cold().pending_saves.swap_remove(position);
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
                    // list-begin / list-end: the statement-list completion
                    // saves (`Vm::list_stack`).
                    5 => {
                        let saved = (vm.activation.completion, vm.activation.completion_is_empty);
                        vm.list_stack_mut().push(saved);
                        vm.activation.completion = Value::Undefined;
                        vm.activation.completion_is_empty = true;
                    }
                    6 => {
                        if let Some((value, empty)) = vm.list_stack_mut().pop()
                            && vm.activation.completion_is_empty
                        {
                            vm.activation.completion = value;
                            vm.activation.completion_is_empty = empty;
                        }
                    }
                    _ => return Err(internal(Op::Completion, "unknown completion sub-case")),
                }
            }

            // ----- destructuring -----
            Op::Destructure => match inst.a() {
                DESTRUCTURE_BEGIN => {
                    let value = vm.pop();
                    let iterator = get_iterator(agent, &value)?;
                    vm.destructure_stack.push(iterator);
                    vm.ensure_cold().destructure_done.push(false);
                }
                DESTRUCTURE_NEXT => {
                    let index = vm.destructure_stack.len().checked_sub(1).ok_or_else(|| {
                        JsError::new(
                            ErrorKind::SyntaxError,
                            "DestructureNext without a destructure".into(),
                        )
                    })?;
                    if vm
                        .ensure_cold()
                        .destructure_done
                        .get(index)
                        .copied()
                        .unwrap_or(false)
                    {
                        vm.stack.push(Value::Undefined);
                    } else {
                        let iterator = vm.destructure_stack[index].clone();
                        vm.destructure_stepping = true;
                        match iterator_step(agent, &iterator) {
                            Ok(Some(value)) => {
                                vm.destructure_stepping = false;
                                vm.stack.push(value);
                            }
                            Ok(None) => {
                                vm.destructure_stepping = false;
                                vm.ensure_cold().destructure_done[index] = true;
                                vm.stack.push(Value::Undefined);
                            }
                            Err(error) => return Err(error),
                        }
                    }
                }
                DESTRUCTURE_REST => {
                    let index = vm.destructure_stack.len().checked_sub(1).ok_or_else(|| {
                        JsError::new(
                            ErrorKind::SyntaxError,
                            "DestructureRest without a destructure".into(),
                        )
                    })?;
                    let iterator = vm.destructure_stack[index].clone();
                    let mut collected = Vec::new();
                    let stepped = if vm
                        .ensure_cold()
                        .destructure_done
                        .get(index)
                        .copied()
                        .unwrap_or(false)
                    {
                        Ok(())
                    } else {
                        vm.destructure_stepping = true;
                        loop {
                            match iterator_step(agent, &iterator) {
                                Ok(Some(value)) => collected.push(value),
                                Ok(None) => break Ok(()),
                                Err(error) => break Err(error),
                            }
                        }
                    };
                    match stepped {
                        Ok(()) => vm.destructure_stepping = false,
                        Err(error) => return Err(error),
                    }
                    vm.destructure_stack.pop();
                    vm.ensure_cold().destructure_done.pop();
                    let array = crate::builtins::array::array_from_values(agent, &collected)?;
                    vm.stack.push(array);
                }
                DESTRUCTURE_CLOSE => {
                    if let Some(index) = vm.destructure_stack.len().checked_sub(1) {
                        let done = vm
                            .ensure_cold()
                            .destructure_done
                            .get(index)
                            .copied()
                            .unwrap_or(false);
                        let iterator = vm.destructure_stack.pop().ok_or_else(|| {
                            JsError::new(
                                ErrorKind::SyntaxError,
                                "DestructureClose without a destructure".into(),
                            )
                        })?;
                        vm.ensure_cold().destructure_done.pop();
                        if !done {
                            iterator_close(agent, &iterator)?;
                        }
                    }
                }
                DESTRUCTURE_PATTERN => {
                    let pattern = body
                        .side
                        .patterns
                        .get(inst.imm() as usize)
                        .ok_or_else(|| internal(Op::Destructure, "pattern out of range"))?;
                    let value = vm.pop();
                    crate::binding::binding_initialization(
                        agent,
                        pattern,
                        value,
                        None,
                        vm.activation.strict,
                    )?;
                    vm.stack.push(value);
                }
                DESTRUCTURE_DECL_INIT => {
                    let pattern = body
                        .side
                        .patterns
                        .get(inst.imm() as usize)
                        .ok_or_else(|| internal(Op::Destructure, "pattern out of range"))?;
                    let value = vm.pop();
                    crate::binding::binding_initialization(
                        agent,
                        pattern,
                        value,
                        Some(&vm.activation.lexical_env),
                        vm.activation.strict,
                    )?;
                    vm.stack.push(value);
                }
                DESTRUCTURE_OBJ_KEY => {
                    let key = body
                        .side
                        .property_keys
                        .get(inst.imm() as usize)
                        .ok_or_else(|| internal(Op::Destructure, "property key out of range"))?;
                    let object = vm
                        .ensure_cold()
                        .destructure_obj_stack
                        .last()
                        .cloned()
                        .ok_or_else(|| {
                            JsError::new(
                                ErrorKind::SyntaxError,
                                "DestructureObjKey without an object".into(),
                            )
                        })?;
                    let value = crate::context::get_property_key(agent, &object, key, object)?;
                    vm.stack.push(value);
                }
                DESTRUCTURE_UNDEF => {
                    let value = vm.pop();
                    if matches!(value.kind(), ValueKind::Undefined) {
                        vm.activation.ip = inst.jump_target(at);
                    } else {
                        vm.stack.push(value);
                    }
                }
                DESTRUCTURE_OBJ_COERCIBLE => {
                    let value = vm.pop();
                    if matches!(value.kind(), ValueKind::Undefined | ValueKind::Null) {
                        return Err(JsError::new(
                            ErrorKind::TypeError,
                            "Cannot destructure null or undefined".into(),
                        ));
                    }
                    vm.ensure_cold().destructure_obj_stack.push(value);
                    vm.ensure_cold().destructure_excluded.push(Vec::new());
                }
                DESTRUCTURE_OBJ_REST => {
                    let excluded = body
                        .side
                        .excluded_keys
                        .get(inst.imm() as usize)
                        .ok_or_else(|| internal(Op::Destructure, "excluded keys out of range"))?;
                    let object = vm
                        .ensure_cold()
                        .destructure_obj_stack
                        .last()
                        .cloned()
                        .ok_or_else(|| {
                            JsError::new(
                                ErrorKind::SyntaxError,
                                "DestructureObjRest without an object".into(),
                            )
                        })?;
                    let mut all = excluded.clone();
                    if let Some(frame) = vm.ensure_cold().destructure_excluded.last() {
                        all.extend(frame.iter().cloned());
                    }
                    let rest = crate::binding::rest_object(agent)?;
                    let mut roots = crux::heap::RootScope::new();
                    roots.root_box(rest);
                    crate::binding::copy_data_properties_excluding(agent, &rest, &object, &all)?;
                    vm.stack.push(Value::Object(rest));
                }
                DESTRUCTURE_OBJ_KEY_COMPUTED => {
                    let key = vm.pop();
                    let object = vm
                        .ensure_cold()
                        .destructure_obj_stack
                        .last()
                        .cloned()
                        .ok_or_else(|| {
                            JsError::new(
                                ErrorKind::SyntaxError,
                                "DestructureObjKeyComputed without an object".into(),
                            )
                        })?;
                    let key = crate::context::to_property_key(agent, &key)?;
                    if let Some(frame) = vm.ensure_cold().destructure_excluded.last_mut() {
                        frame.push(key.clone());
                    }
                    let value = crate::context::get_property_key(agent, &object, &key, object)?;
                    vm.stack.push(value);
                }
                DESTRUCTURE_OBJ_KEY_STORE => {
                    let key = vm.pop();
                    vm.ensure_cold().destructure_assign_keys.push(key);
                }
                DESTRUCTURE_OBJ_KEY_GET => {
                    let key = vm
                        .ensure_cold()
                        .destructure_assign_keys
                        .pop()
                        .ok_or_else(|| {
                            JsError::new(
                                ErrorKind::SyntaxError,
                                "DestructureObjKeyGet without a stored key".into(),
                            )
                        })?;
                    let object = vm
                        .ensure_cold()
                        .destructure_obj_stack
                        .last()
                        .cloned()
                        .ok_or_else(|| {
                            JsError::new(
                                ErrorKind::SyntaxError,
                                "DestructureObjKeyGet without an object".into(),
                            )
                        })?;
                    let key = crate::context::to_property_key(agent, &key)?;
                    if let Some(frame) = vm.ensure_cold().destructure_excluded.last_mut() {
                        frame.push(key.clone());
                    }
                    let value = crate::context::get_property_key(agent, &object, &key, object)?;
                    vm.stack.push(value);
                }
                DESTRUCTURE_OBJ_END => {
                    vm.ensure_cold().destructure_obj_stack.pop();
                    vm.ensure_cold().destructure_excluded.pop();
                }
                _ => return Err(internal(Op::Destructure, "unknown destructure sub-case")),
            },
            Op::Class => match inst.a() {
                CLASS_BEGIN | CLASS_FINISH => {
                    let site =
                        body.side
                            .declarations
                            .get(inst.imm() as usize)
                            .ok_or_else(|| {
                                internal(Op::Class, "class declaration site out of range")
                            })?;
                    if let Some(outcome) = enter_declaration(vm, agent, carrier, run, site, at)? {
                        return Ok(outcome);
                    }
                }
                CLASS_HERITAGE => {
                    let value = vm.pop();
                    let Some(state) = vm.ensure_cold().class_stack.last_mut() else {
                        return Err(JsError::new(
                            ErrorKind::SyntaxError,
                            "ClassHeritage without a pending class".into(),
                        ));
                    };
                    state.heritage = Some(value);
                }
                CLASS_KEY => {
                    let value = vm.pop();
                    let key = to_property_key(agent, &value)?;
                    let key = match key {
                        PropertyKey::String(id) => Value::String(Handle::new(crux::lookup(id))),
                        PropertyKey::Symbol(symbol) => Value::Symbol(symbol),
                    };
                    vm.stack.push(key);
                }
                _ => return Err(internal(Op::Class, "unknown class sub-case")),
            },
            Op::Switch => match inst.a() {
                0 => {
                    let discriminant = vm.pop();
                    vm.activation.switch_disc = discriminant;
                    vm.activation.switch_disc_set = true;
                }
                1 => {
                    let test = vm.pop();
                    if !vm.activation.switch_disc_set {
                        return Err(JsError::new(
                            ErrorKind::SyntaxError,
                            "SwitchTest without a discriminant".into(),
                        ));
                    }
                    // Strict equality of two Numbers is Rust's f64 `==`
                    // (`+0 == -0`, NaN unequal), matching `is_strictly_equal`.
                    let discriminant = vm.activation.switch_disc;
                    let equal = match (discriminant.as_number(), test.as_number()) {
                        (Some(left), Some(right)) => left == right,
                        _ => crux::ops::is_strictly_equal(&discriminant, &test),
                    };
                    if equal {
                        vm.activation.ip = inst.imm() as usize;
                    }
                }
                _ => return Err(internal(Op::Switch, "unknown switch sub-case")),
            },

            // ----- dedicated family ops -----
            Op::NewRegExp => {
                let site = body
                    .side
                    .regexps
                    .get(inst.imm() as usize)
                    .ok_or_else(|| internal(Op::NewRegExp, "regexp site out of range"))?;
                let value = crate::expr::eval_regexp_literal(agent, &site.pattern, &site.flags)?;
                vm.stack.push(value);
            }
            Op::TemplateJoin => {
                let quasis = body
                    .side
                    .templates
                    .get(inst.imm() as usize)
                    .ok_or_else(|| internal(Op::TemplateJoin, "template out of range"))?;
                let subs = quasis.len().saturating_sub(1);
                let base = vm.stack.len().saturating_sub(subs);
                let out = template_join(agent, quasis, &vm.stack[base..])?;
                vm.stack.truncate(base);
                vm.stack.push(out);
            }
            Op::TemplateSub => {
                let value = vm.pop();
                let out = template_sub(agent, &value)?;
                vm.stack.push(out);
            }
            Op::TaggedTemplate => {
                let site = body
                    .side
                    .template_literals
                    .get(inst.imm() as usize)
                    .ok_or_else(|| internal(Op::TaggedTemplate, "template literal out of range"))?;
                let base = vm.args_base_stack.pop().ok_or_else(|| {
                    JsError::new(
                        ErrorKind::SyntaxError,
                        "TaggedTemplate without an argument base".into(),
                    )
                })?;
                let substitutions: Vec<Value> = vm.stack.split_off(base);
                let tag = vm.pop();
                let this = vm.pop();
                let mut roots = crux::heap::RootScope::new();
                roots.root(&substitutions);
                roots.root_value(tag);
                roots.root_value(this);
                let value = tagged_template(agent, vm, this, tag, site, substitutions)?;
                vm.stack.push(value);
            }
            Op::TailTaggedTemplate => {
                let site = body
                    .side
                    .template_literals
                    .get(inst.imm() as usize)
                    .ok_or_else(|| {
                        internal(Op::TailTaggedTemplate, "template literal out of range")
                    })?;
                let base = vm.args_base_stack.pop().ok_or_else(|| {
                    JsError::new(
                        ErrorKind::SyntaxError,
                        "TailTaggedTemplate without an argument base".into(),
                    )
                })?;
                let substitutions: Vec<Value> = vm.stack.split_off(base);
                let tag = vm.pop();
                let this = vm.pop();
                let mut roots = crux::heap::RootScope::new();
                roots.root(&substitutions);
                roots.root_value(tag);
                roots.root_value(this);
                let template_object = crate::expr::get_template_object(agent, site)?;
                roots.root_value(template_object);
                let mut args = vec![template_object];
                args.extend(substitutions);
                let argc = args.len();
                let keep = vm.stack.len();
                vm.stack.push(this);
                vm.stack.push(tag);
                vm.stack.extend(args);
                let n = vm.stack.len();
                return match vm.tail_call_shared(
                    agent,
                    this,
                    tag,
                    argc,
                    n - argc,
                    keep,
                    false,
                    carrier,
                )? {
                    TailOutcome::Returned(outcome) => Ok(outcome),
                    TailOutcome::Replaced(ir) => Ok(VmOutcome::TailCall(ir)),
                };
            }
            Op::ForInBind | Op::ForOfBind => {
                let value = vm.pop();
                match inst.a() {
                    0 => *vm.frame_get_mut(inst.b() as usize) = value,
                    1 => vm.store_global_value(agent, inst.imm(), value)?,
                    2 => {
                        let binding = body
                            .side
                            .for_bindings
                            .get(inst.imm() as usize)
                            .ok_or_else(|| internal(inst.op(), "for binding out of range"))?;
                        vm.for_binding_put(agent, binding, value)?;
                    }
                    _ => return Err(internal(inst.op(), "unknown for-binding kind")),
                }
            }
            Op::ForInRestore | Op::ForOfRestore => {
                vm.restore_per_iteration(agent)?;
            }
            Op::SuperCtor => {
                // GetSuperConstructor (spec 9.2.4.6), evaluated before the
                // argument list: the running constructor's [[Prototype]] may
                // change while the arguments run.
                let super_ctor = vm.vm_super_constructor(agent)?;
                vm.stack.push(super_ctor);
            }
            Op::SuperCall => {
                let base = vm.args_base_stack.pop().ok_or_else(|| {
                    JsError::new(
                        ErrorKind::SyntaxError,
                        "SuperCall without an argument base".into(),
                    )
                })?;
                // The argument copy below is a local `Vec<Value>` and the
                // super constructor's setup allocates.
                let mut roots = crux::heap::RootScope::new();
                let args = vm.stack.split_off(base);
                roots.root(&args);
                // The constructor pushed by `SuperCtor` before the args.
                let super_ctor = vm.pop();
                roots.root_value(super_ctor);
                let certified = vm.activation.body_context.is_some();
                let new_target = if certified {
                    vm.active_new_target()
                } else {
                    get_new_target(agent)?
                };
                roots.root_value(new_target);
                let result = crate::function::construct(agent, &super_ctor, &args, &new_target)?;
                // The legacy env path binds the FunctionEnv; a certified
                // derived frame binds its `this` slot and clears the derived
                // uninitialized state. The slot holds the TDZ marker until here.
                if certified {
                    // BindThisValue (spec 9.2.1.2.4): a derived constructor's
                    // `this` binds once. A second super() runs the superclass
                    // constructor first, then throws ReferenceError here like
                    // the env path's bind_this_value.
                    if !vm.current_frame().is_some_and(|frame| frame.derived_this) {
                        return Err(JsError::new(
                            ErrorKind::ReferenceError,
                            "this binding is already initialized".into(),
                        ));
                    }
                    if let Some(slot) = run.scope.and_then(|scope| scope.this_slot) {
                        *vm.frame_get_mut(slot) = result;
                    }
                } else {
                    let this_env = get_this_environment(agent)?;
                    this_env.bind_this_value(result)?;
                    if let Some(slot) = run.scope.and_then(|scope| scope.this_slot) {
                        *vm.frame_get_mut(slot) = result;
                    }
                }
                vm.mark_derived_this_bound();
                let function_value = agent.running_context()?.function;
                if let Some(function_value) = function_value {
                    crate::function::initialize_instance_elements(agent, &result, &function_value)?;
                }
                vm.stack.push(result);
            }
            Op::CallIdent => {
                let argc = inst.a() as usize;
                vm.do_call_fast_ident(agent, inst.imm(), argc, run.env_constant)?;
                if let Some(outcome) = vm.withdrawn_call_outcome() {
                    return Ok(outcome);
                }
            }
            Op::TailCallGlobal => {
                return vm.do_tail_call_global(agent, inst.imm(), inst.a() as usize, carrier);
            }
            Op::TailCallSlot => {
                return vm.do_tail_call_slot(agent, inst.b() as usize, inst.a() as usize, carrier);
            }
            Op::TailCallSelf => {
                let scope = run.scope.expect(
                    "the compiler emits the self-tail-call steps only for certified bodies",
                );
                vm.tail_call_self_in_scope(agent, inst.a() as usize, scope, run.strict)?;
            }
            Op::TailCallSelfCheck => {
                return vm.tail_call_fast(agent, inst.a() as usize, false, carrier);
            }
            Op::TailCallSelfVector => {
                let scope = run.scope.expect(
                    "the compiler emits the self-tail-call steps only for certified bodies",
                );
                vm.tail_call_self_vector_stack_in_scope(agent, scope, run.strict)?;
            }
            Op::TailCallSelfCheckVector => {
                return vm.tail_call_vector_stack(agent, false, carrier);
            }
            Op::Break => {
                match vm.control_transfer(
                    agent,
                    carrier,
                    Ctl::Break {
                        target: inst.imm() as usize,
                    },
                )? {
                    CtlResult::Continue => {}
                    CtlResult::Done(outcome) => return Ok(outcome),
                }
            }
            Op::Continue => {
                match vm.control_transfer(
                    agent,
                    carrier,
                    Ctl::Continue {
                        target: inst.imm() as usize,
                    },
                )? {
                    CtlResult::Continue => {}
                    CtlResult::Done(outcome) => return Ok(outcome),
                }
            }
            Op::EnterWith => {
                let object = vm.pop();
                let object_value = crate::context::to_object(agent, &object)?;
                let obj = crate::context::as_object(&object_value).ok_or_else(|| {
                    JsError::new(
                        ErrorKind::TypeError,
                        "Cannot use 'with' on a non-object value".into(),
                    )
                })?;
                let with_env =
                    crate::env::new_object_environment(obj, true, Some(vm.activation.lexical_env));
                vm.activation.lexical_env = with_env;
                vm.env_stack.push(with_env);
            }
            Op::TypedArrayLengthHoist => {
                let receiver = vm.pop();
                if let ValueKind::Object(object_ref) = receiver.kind()
                    && let crux::object::ObjectKind::IntegerIndexed(slots) = &object_ref.kind
                    && !object_ref.has_own_property_atom(Vm::length_atom())
                {
                    vm.stack.push(Value::Number(
                        crux::object::typed_array_effective_length(slots) as f64,
                    ));
                } else {
                    vm.activation.ip = inst.imm() as usize;
                }
            }
            Op::ObjectKeyToPropertyKey => {
                let key = vm.pop();
                let key = to_property_key(agent, &key)?;
                let key = match key {
                    PropertyKey::String(id) => Value::String(Handle::new(crux::lookup(id))),
                    PropertyKey::Symbol(symbol) => Value::Symbol(symbol),
                };
                vm.stack.push(key);
            }
            Op::ArgsSpread => match inst.a() {
                ARGS_BEGIN => vm.args_base_stack.push(vm.stack.len()),
                ARGS_SPREAD => {
                    let iterable = vm.pop();
                    let mut roots = crux::heap::RootScope::new();
                    roots.root_value(iterable);
                    let iterator = get_iterator(agent, &iterable)?;
                    roots.root(&iterator);
                    while let Some(value) = iterator_step(agent, &iterator)? {
                        vm.stack.push(value);
                    }
                }
                _ => return Err(internal(Op::ArgsSpread, "unknown argument sub-case")),
            },
            Op::ImportCall => {
                let has_options = inst.a() >= 2;
                let phase = import_phase(inst.imm() as u8)?;
                let options = if has_options { Some(vm.pop()) } else { None };
                let specifier = vm.pop();
                let promise =
                    crate::module::dynamic_import(agent, &specifier, options.as_ref(), phase)?;
                vm.stack.push(promise);
            }
            Op::ImportMeta => {
                let meta = crate::module::import_meta(agent)?;
                vm.stack.push(meta);
            }
            Op::GetPrivate => {
                let object = vm.pop();
                let name_id = crate::context::resolve_private_name(agent, inst.imm())?.id;
                let value = crate::context::private_get(agent, &object, name_id)?;
                vm.stack.push(value);
            }
            Op::AssignPrivate => {
                let value = vm.pop();
                let object = vm.pop();
                let mut roots = crux::heap::RootScope::new();
                roots.root_value(value);
                roots.root_value(object);
                let name_id = crate::context::resolve_private_name(agent, inst.imm())?.id;
                let op = assign_op(inst.a())
                    .ok_or_else(|| internal(Op::AssignPrivate, "unknown assign op"))?;
                let new = match op {
                    AssignOp::Assign
                    | AssignOp::AndAssign
                    | AssignOp::OrAssign
                    | AssignOp::NullishAssign => value,
                    _ => {
                        let old = crate::context::private_get(agent, &object, name_id)?;
                        roots.root_value(old);
                        crate::expr::apply_compound(agent, op, &old, &value)?
                    }
                };
                roots.root_value(new);
                crate::context::private_set(agent, &object, name_id, new)?;
                vm.stack.push(new);
            }
            Op::UpdateMember => {
                let computed = inst.a() & 4 != 0;
                let op = update_op(inst.a() & 1)
                    .ok_or_else(|| internal(Op::UpdateMember, "unknown update op"))?;
                let prefix = inst.a() & 2 != 0;
                let old = vm.pop();
                let key = if computed { Some(vm.pop()) } else { None };
                let object = vm.pop();
                if is_nullish(&object) {
                    return Err(nullish_error("Cannot set properties of null"));
                }
                let mut roots = crux::heap::RootScope::new();
                roots.root_value(object);
                roots.root_value(old);
                let (old_numeric, new) = update_value(agent, &op, &old)?;
                roots.root_value(new);
                let name = match key {
                    Some(key) => PropertyKeyName::Key(to_property_key(agent, &key)?),
                    None => PropertyKeyName::Name(inst.imm()),
                };
                crate::context::put_value(
                    agent,
                    &member_reference(&object, &name, vm.activation.strict),
                    new,
                )?;
                vm.stack.push(if prefix { new } else { old_numeric });
            }
            Op::UpdateValue => {
                let op = update_op(inst.a() & 1)
                    .ok_or_else(|| internal(Op::UpdateValue, "unknown update op"))?;
                let prefix = inst.a() & 2 != 0;
                let old = vm.pop();
                let mut roots = crux::heap::RootScope::new();
                roots.root_value(old);
                let (old_numeric, new) = update_value(agent, &op, &old)?;
                // `[result, new]`: the store consumes the new value on top, the
                // expression's value stays below it.
                vm.stack.push(if prefix { new } else { old_numeric });
                vm.stack.push(new);
            }
            Op::UpdatePrivate => {
                let old = vm.pop();
                let object = vm.pop();
                let op = update_op(inst.a() & 1)
                    .ok_or_else(|| internal(Op::UpdatePrivate, "unknown update op"))?;
                let prefix = inst.a() & 2 != 0;
                let (old_numeric, new) = update_value(agent, &op, &old)?;
                let name_id = crate::context::resolve_private_name(agent, inst.imm())?.id;
                crate::context::private_set(agent, &object, name_id, new)?;
                vm.stack.push(if prefix { new } else { old_numeric });
            }
            Op::PrivateIn => {
                let object = vm.pop();
                if !matches!(object.kind(), ValueKind::Object(_) | ValueKind::Function(_)) {
                    return Err(JsError::new(
                        ErrorKind::TypeError,
                        "Cannot use 'in' operator to search for a property in a non-object".into(),
                    ));
                }
                let name_id = crate::context::resolve_private_name(agent, inst.imm())?.id;
                vm.stack.push(Value::Boolean(crate::context::private_in(
                    &object, name_id,
                )?));
            }

            // ----- reference machinery -----
            Op::ResolveVarIdent => {
                let reference = resolve_binding_atom(agent, inst.imm(), vm.activation.strict)?;
                vm.var_ref_stack.push(reference);
            }
            Op::ResolveIdentStore => {
                if !(run.env_constant && vm.activation.globals_unshadowed) {
                    let reference = resolve_binding_atom(agent, inst.imm(), vm.activation.strict)?;
                    vm.var_ref_stack.push(reference);
                }
            }
            Op::ResolveMemberRefName => {
                let object = vm.pop();
                let reference = member_reference(
                    &object,
                    &PropertyKeyName::Name(inst.imm()),
                    vm.activation.strict,
                );
                vm.var_ref_stack.push(reference);
            }
            Op::ResolveMemberRefComputed => {
                let key = vm.pop();
                let object = vm.pop();
                // RequireObjectCoercible before ToPropertyKey (spec 13.3.3
                // steps 4-5): the key's coercion must not run on a nullish
                // base.
                if is_nullish(&object) {
                    return Err(nullish_error("Cannot convert undefined or null to object"));
                }
                let key = to_property_key(agent, &key)?;
                let reference =
                    member_reference(&object, &PropertyKeyName::Key(key), vm.activation.strict);
                vm.var_ref_stack.push(reference);
            }
            Op::ResolvePrivateRef => {
                let object = vm.pop();
                let mut roots = crux::heap::RootScope::new();
                roots.root_value(object);
                let name_id = crate::context::resolve_private_name(agent, inst.imm())?.id;
                vm.var_ref_stack.push(Reference {
                    base: ReferenceBase::Value(object),
                    name: PropertyKey::from_utf8(""),
                    strict: vm.activation.strict,
                    this_value: None,
                    private_name: Some(name_id),
                });
            }
            Op::ResolveSuperRefName => {
                let this = vm.vm_this_binding(agent)?;
                let base = vm.vm_super_base(agent)?;
                let reference = Reference {
                    base: ReferenceBase::Value(base),
                    name: PropertyKey::from_js_string(&crux::lookup(inst.imm())),
                    strict: vm.activation.strict,
                    this_value: Some(this),
                    private_name: None,
                };
                vm.var_ref_stack.push(reference);
            }
            Op::ResolveSuperRefComputed => {
                let key = vm.pop();
                let base = vm.pop();
                let key = to_property_key(agent, &key)?;
                let this = vm.vm_this_binding(agent)?;
                let reference = Reference {
                    base: ReferenceBase::Value(base),
                    name: key,
                    strict: vm.activation.strict,
                    this_value: Some(this),
                    private_name: None,
                };
                vm.var_ref_stack.push(reference);
            }
            Op::GetVarReference => {
                let reference = vm
                    .var_ref_stack
                    .last()
                    .ok_or_else(|| internal(Op::GetVarReference, "no resolution"))?;
                let value = crate::context::get_value(agent, reference)?;
                vm.stack.push(value);
            }
            Op::GetVarReferenceThis => {
                let reference = vm
                    .var_ref_stack
                    .last()
                    .ok_or_else(|| internal(Op::GetVarReferenceThis, "no resolution"))?;
                vm.stack.push(crate::context::get_this_value(reference));
            }
            Op::PutVarReference => {
                let value = vm.pop();
                let reference = vm
                    .var_ref_stack
                    .pop()
                    .ok_or_else(|| internal(Op::PutVarReference, "no resolution"))?;
                crate::context::put_value(agent, &reference, value)?;
                vm.stack.push(value);
            }
            Op::PutVarReferenceOp => {
                let value = vm.pop();
                let old = vm.pop();
                let reference = vm
                    .var_ref_stack
                    .pop()
                    .ok_or_else(|| internal(Op::PutVarReferenceOp, "no resolution"))?;
                let op = assign_op(inst.a())
                    .ok_or_else(|| internal(Op::PutVarReferenceOp, "unknown assign op"))?;
                let mut roots = crux::heap::RootScope::new();
                roots.root_value(old);
                roots.root_value(value);
                let new = crate::expr::apply_compound(agent, op, &old, &value)?;
                roots.root_value(new);
                crate::context::put_value(agent, &reference, new)?;
                vm.stack.push(new);
            }
            Op::PopVarReference => {
                vm.var_ref_stack
                    .pop()
                    .ok_or_else(|| internal(Op::PopVarReference, "no resolution"))?;
            }
            Op::UpdateVarReference => {
                let op = update_op(inst.a() & 1)
                    .ok_or_else(|| internal(Op::UpdateVarReference, "unknown update op"))?;
                let prefix = inst.a() & 2 != 0;
                let old = vm.pop();
                let mut roots = crux::heap::RootScope::new();
                roots.root_value(old);
                let (old_numeric, new) = update_value(agent, &op, &old)?;
                roots.root_value(new);
                let reference = vm
                    .var_ref_stack
                    .pop()
                    .ok_or_else(|| internal(Op::UpdateVarReference, "no resolution"))?;
                crate::context::put_value(agent, &reference, new)?;
                vm.stack.push(if prefix { new } else { old_numeric });
            }
            Op::SetFunctionName => {
                let value = vm.pop();
                set_function_name_inferred(agent, value, inst.imm())?;
                vm.stack.push(value);
            }
            Op::SetChainShort => {
                vm.activation.chain_short = true;
            }
            Op::ClearChainShort => {
                vm.activation.chain_short = false;
            }
            Op::JumpIfChainShort => {
                if vm.activation.chain_short {
                    let target = inst.jump_target(at);
                    backward_edge(agent, target, vm.activation.ip, &mut work)?;
                    vm.activation.ip = target;
                }
            }
            Op::UsingInit => {
                let pattern = body
                    .side
                    .patterns
                    .get(inst.imm() as usize)
                    .ok_or_else(|| internal(Op::UsingInit, "pattern out of range"))?;
                let kind = if inst.a() != 0 {
                    crate::eval::DisposalKind::Async
                } else {
                    crate::eval::DisposalKind::Sync
                };
                let value = vm.pop();
                let mut roots = crux::heap::RootScope::new();
                roots.root_value(value);
                let resource = crate::eval::create_disposable_resource(agent, &value, kind)?;
                vm.activation.lexical_env.add_disposable_resource(resource);
                crate::binding::binding_initialization(
                    agent,
                    pattern,
                    value,
                    Some(&vm.activation.lexical_env),
                    vm.activation.strict,
                )?;
                vm.stack.push(value);
            }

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

/// The handler carrier the driver's error router takes for a core run. It is
/// built once per [`CoreBody`] with the instruction-indexed `handlers` table,
/// so the router compares them against the `Vm::ip` the core interpreter
/// leaves behind instead of the source body's step-indexed one.
pub(crate) fn carrier_for(body: &CompiledBody) -> std::rc::Rc<CompiledBody> {
    super::core_body::core_body_for(body).carrier.clone()
}

/// Execute the declaration/environment form a [`DeclSite`] names. Returns
/// `Some(outcome)` when the form suspended (a catch whose `using` resources
/// dispose asynchronously); the caller returns it to the driver.
/// Synchronize the running context's lexical environment with the VM's
/// authoritative per-activation environment. The core interpreter does this
/// on every instruction of an env-changing body; compiled core code calls it
/// around helpers that consult the context environment directly.
pub(crate) fn sync_context_env(agent: &mut Agent, vm: &Vm) {
    if let Ok(mut context) = agent.running_context_mut()
        && !Handle::ptr_eq(context.lexical_environment, vm.activation.lexical_env)
    {
        context.lexical_environment = vm.activation.lexical_env;
    }
}

/// Enter a block scope and instantiate its declarations (spec 14.2.3).
/// `certified` mirrors the core interpreter's `run.scope.is_some()`: a
/// certified body's block env is scaffolding to its static capture chain and
/// is marked context-transparent.
pub(crate) fn enter_declaration_block(
    vm: &mut Vm,
    agent: &mut Agent,
    decls: &[Stmt],
    certified: bool,
) -> Result<(), JsError> {
    let old_env = vm.activation.lexical_env;
    let env = crate::env::new_declarative_environment(Some(old_env));
    crate::eval::block_declaration_instantiation(agent, decls, &env, vm.activation.strict)?;
    if certified && let EnvRecord::Declarative(declarative) = &*env {
        declarative.mark_context_transparent();
    }
    vm.activation.lexical_env = env;
    vm.env_stack.push(env);
    Ok(())
}

/// Evaluate a declaration-site function declaration (Annex B statement-position
/// form or the ordinary function declaration evaluation).
pub(crate) fn eval_declaration_function(
    vm: &mut Vm,
    agent: &mut Agent,
    stmt: &Stmt,
) -> Result<(), JsError> {
    let StmtKind::FunctionDecl(function) = &stmt.kind else {
        return Err(internal(
            Op::EnterBlock,
            "declaration site is not a function declaration",
        ));
    };
    sync_context_env(agent, vm);
    if function.statement_position && !vm.activation.strict {
        crate::eval::eval_statement_position_function(agent, function, stmt, vm.activation.strict)
    } else {
        crate::eval::eval_function_declaration(agent, function, vm.activation.strict)
    }
}

/// Set a value's inferred function name (NamedEvaluation, spec 14.2.2 step
/// 2.d), shared by the core interpreter's `SetFunctionName` arm and the core
/// JIT's helper.
pub(crate) fn set_function_name_inferred(
    agent: &mut Agent,
    value: Value,
    name: crux::AtomId,
) -> Result<(), JsError> {
    // The atom's string box may allocate and collect; the popped value is
    // otherwise unrooted until the caller pushes it.
    let mut roots = crux::heap::RootScope::new();
    roots.root_value(value);
    let raw = crux::lookup(name);
    let display = crate::function::default_binding_display_name(Some(raw.clone()))
        .unwrap_or_else(|| raw.clone());
    if display == raw {
        crate::function::set_function_name_value(&value, agent.atom_string_value(name))?;
    } else {
        crate::function::set_function_name(&value, &display, None)?;
    }
    Ok(())
}

fn enter_declaration(
    vm: &mut Vm,
    agent: &mut Agent,
    carrier: &CompiledBody,
    run: &CoreRun<'_>,
    site: &DeclSite,
    at: usize,
) -> Result<Option<VmOutcome>, JsError> {
    match site {
        DeclSite::Block(decls) => {
            enter_declaration_block(vm, agent, decls, run.scope.is_some())?;
            Ok(None)
        }
        DeclSite::Function(stmt) => {
            eval_declaration_function(vm, agent, stmt)?;
            Ok(None)
        }
        DeclSite::Catch { param, decls } => {
            catch_bind(vm, agent, carrier, run, param.as_ref(), decls, at)
        }
        DeclSite::Loop { kind, decls } => {
            enter_loop_env(vm, agent, *kind, decls)?;
            Ok(None)
        }
        DeclSite::ClassBegin { class, .. } => {
            class_begin(vm, agent, class)?;
            Ok(None)
        }
        DeclSite::ClassFinish {
            class,
            binding,
            key_count,
        } => {
            class_finish(vm, agent, class, *binding, *key_count)?;
            Ok(None)
        }
    }
}

/// The catch clause's environment chain and parameter binding (spec 15.1.7),
/// including the `using` disposal of the try block's discarded environments.
fn catch_bind(
    vm: &mut Vm,
    agent: &mut Agent,
    carrier: &CompiledBody,
    run: &CoreRun<'_>,
    param: Option<&BindingPattern>,
    decls: &[Stmt],
    at: usize,
) -> Result<Option<VmOutcome>, JsError> {
    let mut thrown_roots = crux::heap::RootScope::new();
    if let Some(thrown) = vm.thrown {
        thrown_roots.root_value(thrown);
    }
    if let Some((saved_env, depth)) = vm
        .cold_mut()
        .and_then(|cold| cold.pending_catch_disposal.take())
    {
        let mut resources = Vec::new();
        for index in (depth..vm.env_stack.len()).rev() {
            if let Some(env) = vm.env_stack.get(index) {
                resources.extend(env.drain_disposable_resources().into_iter().rev());
            }
        }
        vm.env_stack.truncate(depth);
        if !resources.is_empty() {
            let thrown = vm.thrown.take().unwrap_or(Value::Undefined);
            let completion = Completion::Throw(thrown);
            if let Some(outcome) = vm.start_scope_disposal(
                agent,
                carrier,
                resources,
                completion,
                DisposalResume::DeliverCatch {
                    saved_env,
                    env_depth: depth,
                },
            )? {
                vm.activation.ip = at;
                return Ok(Some(outcome));
            }
        } else {
            vm.restore_env(saved_env, depth);
        }
    }
    let thrown = vm.thrown.take().unwrap_or(Value::Undefined);
    thrown_roots.root_value(thrown);
    let old_env = vm.activation.lexical_env;
    let env = crate::env::new_declarative_environment(Some(old_env));
    if run.scope.is_some()
        && let EnvRecord::Declarative(declarative) = &*env
    {
        declarative.mark_context_transparent();
    }
    let body_env = match param {
        Some(param) => {
            let param_env = crate::env::new_declarative_environment(Some(env));
            param_env.mark_catch_param_env();
            if run.scope.is_some()
                && let EnvRecord::Declarative(declarative) = &*param_env
            {
                declarative.mark_context_transparent();
            }
            vm.env_stack.push(env);
            let mut names = Vec::new();
            crate::script::bound_names(param, &mut names);
            for name in &names {
                param_env.create_mutable_binding(name, false)?;
            }
            if let Ok(mut context) = agent.running_context_mut() {
                context.lexical_environment = param_env;
            }
            crate::binding::binding_initialization(
                agent,
                param,
                thrown,
                Some(&param_env),
                vm.activation.strict,
            )?;
            vm.env_stack.push(param_env);
            crate::env::new_declarative_environment(Some(param_env))
        }
        None => env,
    };
    if run.scope.is_some()
        && let EnvRecord::Declarative(declarative) = &*body_env
    {
        declarative.mark_context_transparent();
    }
    crate::eval::block_declaration_instantiation(agent, decls, &body_env, vm.activation.strict)?;
    vm.activation.lexical_env = body_env;
    vm.env_stack.push(body_env);
    if let Some(scope) = run.scope
        && let Some(param) = param
        && let BindingPattern::Ident(name) = param
        && !scope.shadowed_catch_params.contains(name)
        && let Some(slot) = scope.slots.get(name)
    {
        *vm.frame_get_mut(*slot) = thrown;
    }
    Ok(None)
}

/// The loop head's own environment (spec 14.7.4.2): its declarations bind
/// before the first iteration and a throwing head disposes its resources.
pub(crate) fn enter_loop_env(
    vm: &mut Vm,
    agent: &mut Agent,
    kind: VarDeclKind,
    decls: &[VarDeclarator],
) -> Result<(), JsError> {
    let old_env = vm.activation.lexical_env;
    let env = crate::env::new_declarative_environment(Some(old_env));
    vm.activation.lexical_env = env;
    vm.env_stack.push(env);
    if let Ok(mut context) = agent.running_context_mut() {
        context.lexical_environment = env;
    }
    let head = (|| -> Result<(), JsError> {
        for decl in decls {
            let mut names = Vec::new();
            crate::script::bound_names(&decl.pattern, &mut names);
            for name in &names {
                if kind == VarDeclKind::Const
                    || matches!(kind, VarDeclKind::Using | VarDeclKind::AwaitUsing)
                {
                    env.create_immutable_binding(name, true)?;
                } else {
                    env.create_mutable_binding(name, false)?;
                }
            }
            let value = match &decl.init {
                Some(init) => crate::expr::eval_expr(agent, init, vm.activation.strict)?,
                None => Value::Undefined,
            };
            if matches!(kind, VarDeclKind::Using | VarDeclKind::AwaitUsing) {
                let disposal_kind = if kind == VarDeclKind::AwaitUsing {
                    crate::eval::DisposalKind::Async
                } else {
                    crate::eval::DisposalKind::Sync
                };
                let resource =
                    crate::eval::create_disposable_resource(agent, &value, disposal_kind)?;
                env.add_disposable_resource(resource);
            }
            crate::binding::binding_initialization(
                agent,
                &decl.pattern,
                value,
                Some(&env),
                vm.activation.strict,
            )?;
        }
        Ok(())
    })();
    if let Err(error) = head {
        return Err(
            match crate::eval::dispose_env_resources(agent, &env, Err(error)) {
                Ok(Completion::Throw(value)) => crate::flow::uncaught_error(value),
                Ok(_) => JsError::new(ErrorKind::TypeError, "Uncaught disposal error".into()),
                Err(error) => error,
            },
        );
    }
    Ok(())
}

/// Create and activate the class scope and private environment (spec 15.7.14
/// steps 2-11), so the heritage and computed names run with the class name in
/// the TDZ and `super`/private names visible.
fn class_begin(vm: &mut Vm, agent: &mut Agent, class: &Class) -> Result<(), JsError> {
    let outer_env = vm.activation.lexical_env;
    let class_env = crate::env::new_declarative_environment(Some(outer_env));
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
    if let Ok(mut context) = agent.running_context_mut() {
        context.lexical_environment = class_env;
        context.private_environment = Some(class_private_env);
    }
    vm.activation.lexical_env = class_env;
    let saved_strict = vm.activation.strict;
    vm.activation.strict = true;
    vm.ensure_cold().class_stack.push(ClassEvalState {
        class_env,
        class_private_env,
        outer_private_env,
        outer_env,
        heritage: None,
        saved_strict,
    });
    Ok(())
}

/// Bind the class definition (spec 15.7.14 tail): the collected computed keys
/// and heritage, the surrounding scope restored, and the class value pushed.
fn class_finish(
    vm: &mut Vm,
    agent: &mut Agent,
    class: &Class,
    binding: Option<crux::AtomId>,
    key_count: usize,
) -> Result<(), JsError> {
    let mut keys: Vec<Option<PropertyKey>> = Vec::with_capacity(key_count);
    for _ in 0..key_count {
        let value = vm.pop();
        let key = crate::context::to_property_key(agent, &value)?;
        keys.push(Some(key));
    }
    keys.reverse();
    let state = vm.ensure_cold().class_stack.pop().ok_or_else(|| {
        JsError::new(
            ErrorKind::SyntaxError,
            "ClassFinish without a pending class".into(),
        )
    })?;
    vm.activation.lexical_env = state.outer_env;
    vm.activation.strict = state.saved_strict;
    if let Ok(mut context) = agent.running_context_mut() {
        context.lexical_environment = state.outer_env;
        context.private_environment = state.outer_private_env;
    }
    let class_value = crate::class::class_definition_evaluation_with_scope(
        agent,
        class,
        binding,
        state.class_env,
        state.class_private_env,
        state.outer_private_env,
        state.outer_env,
        state.heritage,
        &keys,
    )?;
    vm.stack.push(class_value);
    Ok(())
}

/// Record an arguments object on the running activation (spec 10.4.4 step
/// 5), but only when that activation is this Vm's `current_function` — a leaf
/// run pushes no execution context of its own.
fn record_arguments_object(vm: &Vm, agent: &mut Agent, value: Value) -> Result<(), JsError> {
    let owns_context = vm.activation.current_function.is_some_and(|current| {
        agent
            .running_context()
            .ok()
            .and_then(|context| context.function)
            .is_some_and(|function| crux::ops::same_value(&function, &current))
    });
    if owns_context {
        let context = agent.running_context_mut()?;
        *context.arguments_object.borrow_mut() = Some(value);
    }
    Ok(())
}

/// The optional `loop_num` frame slot of a `FastLoopBind`/`FastLoopStore`
/// (`NONE_B` means the Number route was not planned).
fn loop_num_slot(b: u16) -> Option<usize> {
    if b == NONE_B { None } else { Some(b as usize) }
}

/// Resolve the argument count of a call-family op: a static `a`, or the
/// dynamic count read from the argument base recorded by `ArgsSpread`.
fn argument_count(vm: &mut Vm, a: u8) -> Result<usize, JsError> {
    if a == NONE_A {
        let base = vm.args_base_stack.pop().ok_or_else(|| {
            JsError::new(
                ErrorKind::SyntaxError,
                "call without an argument base".into(),
            )
        })?;
        vm.stack.len().checked_sub(base).ok_or_else(|| {
            JsError::new(
                ErrorKind::SyntaxError,
                "call argument base past the value stack".into(),
            )
        })
    } else {
        Ok(a as usize)
    }
}

/// Whether the core interpreter should record call-site feedback. The
/// diagnostic switch forces it on; otherwise only a core-JIT run (whose lift
/// may consume the map) records, so `SLAG_IR=core` alone pays nothing.
fn core_call_recording(agent: &Agent) -> bool {
    crate::feedback::enabled()
        || (super::core_body::core_jit_selected()
            && agent.core_jit_hook.is_some()
            && crate::feedback::inliner_wanted())
}

/// Record a call-site observation at core instruction `ip`, keyed by the core
/// instruction index exactly like the `Step` interpreter's `record_call_site`.
fn record_core_call_site(agent: &Agent, body: &CoreBody, ip: usize, callee: &Value) {
    if !core_call_recording(agent) {
        return;
    }
    if body.record_repeat_call(ip, callee) {
        return;
    }
    let (identity, id, value, certified, steps) = Vm::callee_call_info(agent, callee);
    body.record_call(ip, identity, id, value, certified, steps);
}

/// Materialize a fused call-store's argument slots onto the value stack, with
/// the TDZ check the slots' `LoadLocal` would run.
fn push_arg_slots(vm: &mut Vm, body: &CoreBody, index: u32) -> Result<(), JsError> {
    let slots = body
        .side
        .arg_slot_lists
        .get(index as usize)
        .ok_or_else(|| internal(Op::CallSlot, "argument slot list out of range"))?;
    for &slot in slots.iter() {
        let value = *vm.frame_get(slot);
        if value.is_uninitialized() {
            return Err(uninitialized());
        }
        vm.stack.push(value);
    }
    Ok(())
}

/// The loop-invariant member-read guard (`Step::HoistMemberGuard`).
fn member_guard_holds(vm: &mut Vm, agent: &mut Agent, guard: &MemberGuard) -> bool {
    let mut ok = guard.prim_slots.iter().all(|slot| {
        let value = *vm.frame_get(*slot);
        if guard.numbers {
            value.as_number().is_some()
        } else {
            !value.is_object() && !value.is_function()
        }
    }) && guard.int_slots.iter().all(|slot| {
        vm.frame_get(*slot)
            .as_number()
            .is_some_and(|n| n.trunc() == n && (-2147483648.0..=2147483647.0).contains(&n))
    });
    if ok {
        for (recv_slot, name, hoist_slot, strict) in &guard.reads {
            let object = *vm.frame_get(*recv_slot);
            let hit = if object.is_uninitialized() {
                None
            } else {
                Vm::cell_object(&object)
                    .and_then(|cell| Vm::member_cell_warm_probe(agent, &cell, *name))
                    .filter(|value| {
                        !value.is_object()
                            && !value.is_function()
                            && !(*strict && (value.is_bigint() || value.is_symbol()))
                    })
            };
            match hit {
                Some(value) => *vm.frame_get_mut(*hoist_slot) = value,
                None => {
                    ok = false;
                    break;
                }
            }
        }
    }
    ok
}

/// The loop-invariant global-read guard (`Step::HoistGlobalGuard`).
fn global_guard_holds(vm: &mut Vm, agent: &mut Agent, guard: &GlobalGuard) -> bool {
    let mut ok = !guard.env || vm.activation.globals_unshadowed;
    if ok {
        for (name, hoist_slot) in &guard.reads {
            match vm.try_global_cell_read(agent, *name) {
                Some(value) if !value.is_object() && !value.is_function() => {
                    *vm.frame_get_mut(*hoist_slot) = value;
                }
                _ => {
                    ok = false;
                    break;
                }
            }
        }
    }
    ok
}

/// The `syntax::ast::AssignOp` discriminant an `AssignPrivate` `a` carries.
fn assign_op(code: u8) -> Option<AssignOp> {
    Some(match code {
        0 => AssignOp::Assign,
        1 => AssignOp::AddAssign,
        2 => AssignOp::SubAssign,
        3 => AssignOp::MulAssign,
        4 => AssignOp::DivAssign,
        5 => AssignOp::RemAssign,
        6 => AssignOp::ExpAssign,
        7 => AssignOp::LeftShiftAssign,
        8 => AssignOp::RightShiftAssign,
        9 => AssignOp::UnsignedRightShiftAssign,
        10 => AssignOp::BitAndAssign,
        11 => AssignOp::BitXorAssign,
        12 => AssignOp::BitOrAssign,
        13 => AssignOp::AndAssign,
        14 => AssignOp::OrAssign,
        15 => AssignOp::NullishAssign,
        _ => return None,
    })
}

/// The `UpdateOp` an `IncDec`/`UpdatePrivate` low bit carries.
fn update_op(code: u8) -> Option<UpdateOp> {
    Some(match code {
        0 => UpdateOp::Increment,
        1 => UpdateOp::Decrement,
        _ => return None,
    })
}

/// The `syntax::ast::ImportPhase` an `ImportCall` `imm` carries.
fn import_phase(code: u8) -> Result<syntax::ast::ImportPhase, JsError> {
    Ok(match code {
        0 => syntax::ast::ImportPhase::Import,
        1 => syntax::ast::ImportPhase::Source,
        2 => syntax::ast::ImportPhase::Defer,
        _ => {
            return Err(JsError::new(
                ErrorKind::SyntaxError,
                "unknown import phase".into(),
            ));
        }
    })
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
/// A loop back-edge safe point: termination and the GC allocation budget.
/// Inlined into the dispatch loop so a branch pays the two loads and not an
/// outlined call on every jump (the step interpreter's checks are inline).
#[inline(always)]
fn backward_edge(
    agent: &mut Agent,
    target: usize,
    ip: usize,
    work: &mut Option<super::core_body::CoreWorkGuard<'_>>,
) -> Result<(), JsError> {
    if target < ip {
        if let Some(work) = work.as_mut() {
            work.note_back_edge();
        }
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
