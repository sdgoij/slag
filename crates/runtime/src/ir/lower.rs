//! De-fusion: translate a compiled [`Step`] body into the core [`isa`]
//! instruction set.
//!
//! The engine's `Step` stream is the optimized form: many instructions are
//! fused combinations of the core operations. This pass expands each `Step`
//! back into core ops that reproduce its interpreter arm, keeping the machine
//! model the VM uses — a value stack, an optional accumulator, frame slots and
//! capture-context slots — and the same pool/side-table indices where the
//! core op documents one.
//!
//! # Two-pass labels
//!
//! A core jump stores a signed relative displacement, but a `Step` jump carries
//! an absolute step index. The pass emits a placeholder with the right opcode,
//! records `(instruction, target-step)`, and patches every placeholder with
//! [`Inst::with_jump`] once the step-to-instruction map is known. A target may
//! be `steps.len()` (the body's end).
//!
//! # Operand conventions the core interpreter must match
//!
//! `isa.rs` defines the field widths but leaves several family encodings open.
//! This pass fixes them as follows:
//!
//! - `Unary`/`Binary`/`Compare` `a` = the `syntax::ast` op discriminant.
//! - `IncDec` `a` = `update_op | (prefix << 1)`; `b` = frame slot.
//! - `IncLocal` `a` = 1 increment / 0 decrement; `b` = frame slot. It is
//!   stack-neutral; `IncDec` (same `a` layout) pushes the old value for a
//!   postfix form and the new value for a prefix form.
//! - `Compare` `a` = comparison; it pops two values and pushes a boolean, which
//!   the `JumpIf*` family consumes from the top of the stack.
//! - `LoadContext`/`StoreContext`/`LoadPerIteration`/`StorePerIteration`
//!   `a` = depth, `b` = slot.
//! - `Delete` `a` = 0 ident / 1 member / 2 super; `b` = atom or `NONE_B`.
//! - `Typeof` `a` = 0 top / 1 ident; `b` = atom or `NONE_B`.
//! - `GetMember`/`SetMember`/`GetSuper`/`SetSuper` `a` = 1 when the key is
//!   computed, else 0; `b` = atom id or `NONE_B`.
//! - `Completion` `a` = set 0 / reset 1 / normalize 2 / save 3 / restore 4 /
//!   list-begin 5 / list-end 6; `imm` = handler index for save/restore.
//! - `Destructure` `a` = begin 0 / next 1 / rest 2 / close 3 / key 4 /
//!   value 5 / undef 6 / object-coercible 7 / object-key 8 /
//!   object-key-computed 9 / object-key-store 10 / object-key-get 11 /
//!   object-rest 12 / object-end 13; `imm` = jump target for undef.
//! - `Class` `a` = begin 0 / heritage 1 / key 2 / finish 3.
//! - `Switch` `a` = discriminant 0 / test 1; `imm` = case target for test.
//! - `Yield` `a` = delegate flag.
//! - `ForInBegin`/`ForOfBegin`: `b` = top, `imm` = end (absolute instruction
//!   indices).
//! - `ForInNext`/`ForOfNext`: `b` = done, `imm` = back (absolute indices).
//!   `ForOfNext` reads a bind slot from `a` when `a != 0xFF`; 0xFF means the
//!   element stays on the value stack.
//! - `ObjectKey` `a` = attributes: bit 0 computed, bit 1 set-name, bit 2
//!   shorthand; `b` = atom id or `NONE_B` when computed.
//! - `NewObject` `imm = NONE` starts the incremental object literal.
//! - `NewArray` `a` = element count from a fast literal, 0 starts the
//!   incremental (hole-bearing) form.
//!
//! Atom and slot operands are narrow (`u16`/`u8`) in the encoding; a payload
//! that does not fit, or a core op that does not exist for a `Step`, lowers to
//! [`Op::Trap`]. The notable families are named at the arm that emits the trap.
//!
//! # Storage
//!
//! [`lower_body`] builds a [`CoreBody`]: the instruction stream plus the pools
//! its operands index. Literals (`Push`, `PushStr`, `BinaryImm` and the
//! `JumpIf*Imm` family) are interned into `consts`, seeded with the source
//! body's pool so an existing `PushConst` index stays valid. Family payloads
//! are stored in [`SideTables`] and addressed by the `imm` field the op
//! documents: `CreateClosure`/`CreateArrow` (closure sites), `EnterBlock`
//! (declaration sites) and `PerIteration` (name lists). Families the core set
//! still has no op for — destructure patterns, for-head bindings, tagged
//! templates, regexp literals, object/class method ASTs, hoist guards, the
//! pre-resolved-reference machinery and the register lane — remain [`Op::Trap`].
#![allow(dead_code)]

use crux::handle::Handle;
use crux::value::Value;
use syntax::ast::{AssignOp, BinaryOp, UpdateOp};

use super::core_body::{ClosureSite, CoreBody, DeclSite, SideTables};
use super::isa::{Inst, NONE, NONE_B, Op};
use super::{CompiledBody, CompoundRhs, FastLoopVar, RelLimit, Step};

const COMPLETION_SET: u8 = 0;
const COMPLETION_RESET: u8 = 1;
const COMPLETION_NORMALIZE: u8 = 2;
const COMPLETION_SAVE: u8 = 3;
const COMPLETION_RESTORE: u8 = 4;
const COMPLETION_LIST_BEGIN: u8 = 5;
const COMPLETION_LIST_END: u8 = 6;

const DESTRUCTURE_BEGIN: u8 = 0;
const DESTRUCTURE_NEXT: u8 = 1;
const DESTRUCTURE_REST: u8 = 2;
const DESTRUCTURE_CLOSE: u8 = 3;
const DESTRUCTURE_UNDEF: u8 = 6;
const DESTRUCTURE_OBJ_COERCIBLE: u8 = 7;
const DESTRUCTURE_OBJ_KEY_COMPUTED: u8 = 9;
const DESTRUCTURE_OBJ_KEY_STORE: u8 = 10;
const DESTRUCTURE_OBJ_KEY_GET: u8 = 11;
const DESTRUCTURE_OBJ_END: u8 = 13;

const CLASS_HERITAGE: u8 = 1;
const CLASS_KEY: u8 = 2;

const SWITCH_DISC: u8 = 0;
const SWITCH_TEST: u8 = 1;

/// `ForOfNext`'s `a` when the element stays on the value stack.
const NO_FOR_OF_BIND: u8 = 0xFF;

/// Translate a whole `Step` body into a [`CoreBody`]: the core instructions
/// plus the constant pool and side tables their operands index.
pub fn lower_body(body: &CompiledBody) -> CoreBody {
    let mut lower = Lowerer {
        consts: body.consts.clone(),
        out: Vec::with_capacity(body.steps.len()),
        side: SideTables::default(),
        step_start: vec![0; body.steps.len() + 1],
        patches: Vec::new(),
    };
    for (index, step) in body.steps.iter().enumerate() {
        lower.step_start[index] = lower.out.len();
        lower.lower_step(step);
    }
    lower.step_start[body.steps.len()] = lower.out.len();
    lower.patch();
    CoreBody {
        code: lower.out,
        consts: lower.consts,
        side: lower.side,
    }
}

#[derive(Clone, Copy)]
enum PatchField {
    /// Signed instruction-relative displacement in `imm`.
    ImmRel,
    /// Absolute instruction index in `b`.
    BAbs,
    /// Absolute instruction index in `imm`.
    ImmAbs,
}

struct Patch {
    at: usize,
    field: PatchField,
    target: usize,
}

struct Lowerer {
    consts: Vec<Value>,
    out: Vec<Inst>,
    side: SideTables,
    step_start: Vec<usize>,
    patches: Vec<Patch>,
}

impl Lowerer {
    fn op(&mut self, op: Op) {
        self.out.push(Inst::new(op));
    }

    fn op_a(&mut self, op: Op, a: u8) {
        self.out.push(Inst::new(op).with_a(a));
    }

    fn op_b(&mut self, op: Op, b: u16) {
        self.out.push(Inst::new(op).with_b(b));
    }

    fn op_ab(&mut self, op: Op, a: u8, b: u16) {
        self.out.push(Inst::new(op).with_a(a).with_b(b));
    }

    fn op_imm(&mut self, op: Op, imm: u32) {
        self.out.push(Inst::new(op).with_imm(imm));
    }

    fn op_a_imm(&mut self, op: Op, a: u8, imm: u32) {
        self.out.push(Inst::new(op).with_a(a).with_imm(imm));
    }

    fn trap(&mut self) {
        self.out.push(Inst::new(Op::Trap));
    }

    /// Emit a frame-slot addressing op.
    fn slot_op(&mut self, op: Op, slot: usize) {
        self.slot_op_a(op, 0, slot);
    }

    fn slot_op_a(&mut self, op: Op, a: u8, slot: usize) {
        match u16::try_from(slot) {
            Ok(b) => self.op_ab(op, a, b),
            Err(_) => self.trap(),
        }
    }

    /// Emit an atom-addressing op.
    fn atom_op(&mut self, op: Op, atom: u32) {
        self.atom_op_a(op, 0, atom);
    }

    fn atom_op_a(&mut self, op: Op, a: u8, atom: u32) {
        match u16::try_from(atom) {
            Ok(b) => self.op_ab(op, a, b),
            Err(_) => self.trap(),
        }
    }

    fn context_op(&mut self, op: Op, depth: usize, index: usize) {
        match (u8::try_from(depth), u16::try_from(index)) {
            (Ok(a), Ok(b)) => self.op_ab(op, a, b),
            _ => self.trap(),
        }
    }

    fn jump(&mut self, op: Op, target: usize) {
        let at = self.out.len();
        self.out.push(Inst::new(op));
        self.patches.push(Patch {
            at,
            field: PatchField::ImmRel,
            target,
        });
    }

    fn jump_a(&mut self, op: Op, a: u8, target: usize) {
        let at = self.out.len();
        self.out.push(Inst::new(op).with_a(a));
        self.patches.push(Patch {
            at,
            field: PatchField::ImmRel,
            target,
        });
    }

    /// Emit `op` with `a`, patching `b` to `first` and `imm` to `second`.
    fn two_target(&mut self, op: Op, a: u8, first: usize, second: usize) {
        let at = self.out.len();
        self.out.push(Inst::new(op).with_a(a));
        self.patches.push(Patch {
            at,
            field: PatchField::BAbs,
            target: first,
        });
        self.patches.push(Patch {
            at,
            field: PatchField::ImmAbs,
            target: second,
        });
    }

    fn patch(&mut self) {
        let end = self.out.len();
        let starts = &self.step_start;
        for patch in std::mem::take(&mut self.patches) {
            let to = starts.get(patch.target).copied().unwrap_or(end);
            let inst = self.out[patch.at];
            self.out[patch.at] = match patch.field {
                PatchField::ImmRel => inst.with_jump(patch.at, to),
                PatchField::BAbs => inst.with_b(u16::try_from(to).unwrap_or(NONE_B)),
                PatchField::ImmAbs => inst.with_imm(to as u32),
            };
        }
    }

    /// Intern a value into the constant pool, reusing an entry with identical
    /// bits.
    fn intern(&mut self, value: Value) -> u32 {
        let bits = value.bits();
        if let Some(index) = self.consts.iter().position(|pooled| pooled.bits() == bits) {
            return index as u32;
        }
        let index = self.consts.len() as u32;
        self.consts.push(value);
        index
    }

    /// Push a pooled constant.
    fn push_value(&mut self, value: Value) {
        let index = self.intern(value);
        self.op_imm(Op::Const, index);
    }

    /// Push a relational loop limit: a pooled literal, a frame slot or a
    /// declared global.
    fn push_limit(&mut self, limit: RelLimit) {
        match limit {
            RelLimit::Imm(number) => self.push_value(Value::Number(number)),
            RelLimit::Slot(slot) => self.slot_op(Op::LoadLocal, slot),
            RelLimit::Global(name) => self.atom_op(Op::LoadGlobal, name),
        }
    }

    /// Compare the value on the stack against `imm`, jumping over the following
    /// unconditional jump when `op` holds and to `target` when it does not.
    fn compare_imm_jump(&mut self, op: BinaryOp, imm: f64, target: usize) {
        let index = self.intern(Value::Number(imm));
        let Ok(b) = u16::try_from(index) else {
            self.trap();
            return;
        };
        let at = self.out.len();
        let skip = at + 2;
        self.out.push(
            Inst::new(Op::JumpIfCompareImm)
                .with_a(op as u8)
                .with_b(b)
                .with_jump(at, skip),
        );
        self.jump(Op::Jump, target);
    }

    /// `slot <op> imm`, jumping to `target` when the test is false.
    fn compare_slot_imm(&mut self, slot: usize, op: BinaryOp, imm: f64, target: usize) {
        self.slot_op(Op::LoadLocal, slot);
        self.compare_imm_jump(op, imm, target);
    }

    /// `name <op> imm`, jumping to `target` when the test is false.
    fn compare_global_imm(&mut self, name: u32, op: BinaryOp, imm: f64, target: usize) {
        self.atom_op(Op::LoadGlobal, name);
        self.compare_imm_jump(op, imm, target);
    }

    fn assign_ident(&mut self, name: u32, op: AssignOp, set_name: bool) {
        if set_name {
            // NamedEvaluation has no core op.
            self.trap();
            return;
        }
        match op {
            AssignOp::Assign => self.atom_op(Op::StoreIdent, name),
            AssignOp::AndAssign | AssignOp::OrAssign | AssignOp::NullishAssign => self.trap(),
            compound => match assign_binary(compound) {
                Some(binary) => {
                    self.op_a(Op::Binary, binary as u8);
                    self.atom_op(Op::StoreIdent, name);
                }
                None => self.trap(),
            },
        }
    }

    fn assign_member(&mut self, name: Option<u32>, op: AssignOp) {
        let computed = name.is_none();
        let a = u8::from(computed);
        match op {
            AssignOp::Assign => match name {
                Some(name) => self.atom_op(Op::SetMember, name),
                None => self.op_ab(Op::SetMember, a, NONE_B),
            },
            AssignOp::AndAssign | AssignOp::OrAssign | AssignOp::NullishAssign => self.trap(),
            compound => match assign_binary(compound) {
                Some(binary) => {
                    self.op_a(Op::Binary, binary as u8);
                    match name {
                        Some(name) => self.atom_op(Op::SetMember, name),
                        None => self.op_ab(Op::SetMember, a, NONE_B),
                    }
                }
                None => self.trap(),
            },
        }
    }

    fn assign_super(&mut self, name: Option<u32>, op: AssignOp) {
        let computed = name.is_none();
        let a = u8::from(computed);
        match op {
            AssignOp::Assign => match name {
                Some(name) => self.atom_op(Op::SetSuper, name),
                None => self.op_ab(Op::SetSuper, a, NONE_B),
            },
            AssignOp::AndAssign | AssignOp::OrAssign | AssignOp::NullishAssign => self.trap(),
            compound => match assign_binary(compound) {
                Some(binary) => {
                    self.op_a(Op::Binary, binary as u8);
                    match name {
                        Some(name) => self.atom_op(Op::SetSuper, name),
                        None => self.op_ab(Op::SetSuper, a, NONE_B),
                    }
                }
                None => self.trap(),
            },
        }
    }

    fn inc_global(&mut self, name: u32, op: BinaryOp) {
        self.atom_op(Op::LoadGlobal, name);
        self.push_value(Value::Number(1.0));
        self.op_a(Op::Binary, op as u8);
        self.atom_op(Op::StoreGlobal, name);
    }

    fn call_slot_store(&mut self, callee_slot: usize, arg_slots: &[usize], store_slot: usize) {
        let argc = match u8::try_from(arg_slots.len()) {
            Ok(argc) => argc,
            Err(_) => {
                self.trap();
                return;
            }
        };
        for slot in arg_slots {
            self.slot_op(Op::LoadLocal, *slot);
        }
        self.slot_op_a(Op::CallSlot, argc, callee_slot);
        self.slot_op(Op::StoreLocal, store_slot);
    }

    fn call_global_store(&mut self, name: u32, arg_slots: &[usize], store_slot: usize) {
        let argc = match u8::try_from(arg_slots.len()) {
            Ok(argc) => argc,
            Err(_) => {
                self.trap();
                return;
            }
        };
        for slot in arg_slots {
            self.slot_op(Op::LoadLocal, *slot);
        }
        self.atom_op_a(Op::CallGlobal, argc, name);
        self.slot_op(Op::StoreLocal, store_slot);
    }

    fn fast_loop_head(
        &mut self,
        var: FastLoopVar,
        op: BinaryOp,
        limit: RelLimit,
        inc: UpdateOp,
        body_start: usize,
        after: usize,
    ) {
        match var {
            FastLoopVar::Slot(slot) => {
                self.slot_op_a(Op::IncLocal, inc_local(inc), slot);
                self.slot_op(Op::LoadLocal, slot);
            }
            FastLoopVar::Global(_) | FastLoopVar::Counter => {
                // No core op increments a global or the accumulator counter.
                self.trap();
                return;
            }
        }
        self.push_limit(limit);
        self.op_a(Op::Compare, op as u8);
        self.jump(Op::JumpIfTrue, body_start);
        self.jump(Op::Jump, after);
    }

    #[allow(clippy::too_many_lines)]
    fn lower_step(&mut self, step: &Step) {
        match step {
            Step::DebugCheck { .. } => self.op(Op::DebugCheck),

            Step::Push(value) => self.push_value(*value),
            Step::Pop => self.op(Op::Pop),
            Step::Dup => self.op(Op::Dup),
            Step::Dup2 => self.op(Op::Dup2),

            Step::Unary(op) => self.op_a(Op::Unary, *op as u8),
            Step::Binary(op) => self.op_a(Op::Binary, *op as u8),
            Step::BinaryImm { op, imm } => {
                let index = self.intern(Value::Number(*imm));
                self.op_a_imm(Op::BinaryImm, *op as u8, index);
            }

            Step::GetMemberName { name } => self.atom_op(Op::GetMember, *name),
            Step::GetMemberComputed => self.op_ab(Op::GetMember, 1, NONE_B),
            // The core `GetMember` has no "leave the converted key" flag.
            Step::GetMemberComputedKeep => self.op_ab(Op::GetMember, 1, NONE_B),
            Step::GetSuperName { name } => self.atom_op(Op::GetSuper, *name),
            Step::GetSuperComputed => self.op_ab(Op::GetSuper, 1, NONE_B),
            Step::GetSuperComputedKeep => self.op_ab(Op::GetSuper, 1, NONE_B),
            Step::GetSuperKeyComputed => self.op_ab(Op::GetSuper, 1, NONE_B),
            Step::GetPrivate { .. } => self.trap(),
            Step::ThisValue => self.op(Op::This),

            Step::LoadIdent { name } => self.atom_op(Op::LoadIdent, *name),
            Step::LoadLocal { slot } => self.slot_op(Op::LoadLocal, *slot),
            Step::StoreLocal { slot } => self.slot_op(Op::StoreLocal, *slot),
            Step::FusedStoreLocal { slot } => {
                self.op(Op::Dup);
                self.slot_op(Op::StoreLocal, *slot);
                self.op_a(Op::Completion, COMPLETION_SET);
            }
            Step::FusedStoreGlobal { name } => {
                self.op(Op::Dup);
                self.atom_op(Op::StoreGlobal, *name);
                self.op_a(Op::Completion, COMPLETION_SET);
            }
            // The core store has no "skip the TDZ check" flag.
            Step::InitLocal { slot } => self.slot_op(Op::StoreLocal, *slot),
            Step::FusedCompoundLocal { slot, op, rhs } => {
                self.slot_op(Op::LoadLocal, *slot);
                match rhs {
                    CompoundRhs::Slot(rhs_slot) => self.slot_op(Op::LoadLocal, *rhs_slot),
                    CompoundRhs::Global(name) => self.atom_op(Op::LoadGlobal, *name),
                    CompoundRhs::Imm(imm) => self.push_value(Value::Number(*imm)),
                    CompoundRhs::Counter => self.trap(),
                }
                self.op_a(Op::Binary, *op as u8);
                self.slot_op(Op::StoreLocal, *slot);
            }
            Step::UpdateLocal { slot, op, prefix } => {
                self.slot_op_a(Op::IncDec, update_a(*op, *prefix), *slot);
            }
            Step::Inc { slot } => self.slot_op_a(Op::IncLocal, 1, *slot),
            Step::Dec { slot } => self.slot_op_a(Op::IncLocal, 0, *slot),

            Step::GetSuperBase => self.op(Op::SuperBase),
            // The this-check has no core op; it is folded into the following
            // super access.
            Step::SuperThisCheck => self.op(Op::Nop),

            Step::AssignIdent { name, op, set_name } => {
                self.assign_ident(*name, *op, *set_name);
            }
            Step::AssignMemberName { name, op } => self.assign_member(Some(*name), *op),
            Step::AssignMemberComputed { op } => self.assign_member(None, *op),
            Step::AssignSuperName { name, op } => self.assign_super(Some(*name), *op),
            Step::AssignSuperComputed { op } => self.assign_super(None, *op),
            Step::AssignPrivate { .. } => self.trap(),

            // The destructure family. Patterns and key lists need a side table.
            Step::Destructure { .. } => self.trap(),
            Step::DestructureBegin => self.op_a(Op::Destructure, DESTRUCTURE_BEGIN),
            Step::DestructureNext => self.op_a(Op::Destructure, DESTRUCTURE_NEXT),
            Step::DestructureUndef { use_default } => {
                self.jump_a(Op::Destructure, DESTRUCTURE_UNDEF, *use_default);
            }
            Step::DestructureRest => self.op_a(Op::Destructure, DESTRUCTURE_REST),
            Step::DestructureObjCoercible => {
                self.op_a(Op::Destructure, DESTRUCTURE_OBJ_COERCIBLE);
            }
            Step::DestructureObjKey { .. } => self.trap(),
            Step::DestructureObjKeyComputed => {
                self.op_a(Op::Destructure, DESTRUCTURE_OBJ_KEY_COMPUTED);
            }
            Step::DestructureObjKeyStore => {
                self.op_a(Op::Destructure, DESTRUCTURE_OBJ_KEY_STORE);
            }
            Step::DestructureObjKeyGet => self.op_a(Op::Destructure, DESTRUCTURE_OBJ_KEY_GET),
            Step::DestructureObjRest { .. } => self.trap(),
            Step::DestructureClose => self.op_a(Op::Destructure, DESTRUCTURE_CLOSE),
            Step::DestructureObjEnd => self.op_a(Op::Destructure, DESTRUCTURE_OBJ_END),
            Step::DeclInit { .. } => self.trap(),

            // The pre-resolved-reference machinery has no core operations.
            Step::ResolveVarIdent { .. }
            | Step::ResolvePrivateRef { .. }
            | Step::ResolveMemberRefName { .. }
            | Step::ResolveMemberRefComputed
            | Step::GetVarReference
            | Step::GetVarReferenceThis
            | Step::PutVarReference
            | Step::PopVarReference
            | Step::ResolveSuperRefName { .. }
            | Step::ResolveSuperRefComputed
            | Step::PutVarReferenceOp { .. }
            | Step::UpdateVarReference { .. }
            | Step::UsingInit { .. }
            | Step::SetFunctionName { .. }
            | Step::SetChainShort
            | Step::ClearChainShort
            | Step::JumpIfChainShort(_) => self.trap(),

            Step::UpdateIdent { .. }
            | Step::UpdateMemberName { .. }
            | Step::UpdateMemberComputed { .. }
            | Step::UpdateSuperName { .. }
            | Step::UpdateSuperComputed { .. }
            | Step::UpdatePrivate { .. } => self.trap(),

            Step::DeleteIdent { name } => self.atom_op(Op::Delete, *name),
            Step::DeleteMemberName { name } => self.atom_op_a(Op::Delete, 1, *name),
            Step::DeleteMemberComputed => self.op_ab(Op::Delete, 1, NONE_B),
            Step::DeleteSuper => self.op_ab(Op::Delete, 2, NONE_B),
            Step::TypeofTop => self.op_ab(Op::Typeof, 0, NONE_B),
            Step::TypeofIdent { name } => self.atom_op_a(Op::Typeof, 1, *name),
            Step::PrivateIn { .. } => self.trap(),

            Step::Call { .. } => self.trap(),
            Step::CallFast { argc, .. } => self.op_ab(Op::Call, *argc, NONE_B),
            Step::CallIntrinsic { kind, argc, .. } => {
                self.op_ab(Op::CallIntrinsic, *kind as u8, *argc as u16);
            }
            Step::CallApply { .. } => self.trap(),
            Step::CallFastGlobal { name, argc, .. } => {
                self.atom_op_a(Op::CallGlobal, *argc, *name);
            }
            Step::CallFastSlot { slot, argc, .. } => {
                self.slot_op_a(Op::CallSlot, *argc, *slot);
            }
            Step::CallFastIdent { .. } => self.trap(),
            Step::CallFastSlotStore {
                callee_slot,
                arg_slots,
                store_slot,
                ..
            } => self.call_slot_store(*callee_slot, arg_slots, *store_slot),
            Step::CallFastGlobalStore {
                name,
                arg_slots,
                store_slot,
                ..
            } => self.call_global_store(*name, arg_slots, *store_slot),
            Step::TailCallFast { argc, .. } => self.op_a(Op::TailCall, *argc),
            Step::TailCall { .. }
            | Step::TailCallFastGlobal { .. }
            | Step::TailCallFastSlot { .. }
            | Step::TailCallSelf { .. }
            | Step::TailCallSelfCheck { .. }
            | Step::TailCallSelfVector
            | Step::TailCallSelfCheckVector
            | Step::TailTaggedTemplate(_)
            | Step::TaggedTemplate(_) => self.trap(),
            Step::PushSuperCtor | Step::SuperCall | Step::Construct { .. } => self.trap(),

            Step::RegExpLiteral { .. } => self.trap(),
            Step::CreateFunction {
                function,
                strict,
                named,
                outer_chain,
                per_iteration_chain,
                site,
            } => {
                let index = self.side.push_closure(ClosureSite::Function {
                    function: function.clone(),
                    strict: *strict,
                    named: named.clone(),
                    outer_chain: outer_chain.clone(),
                    per_iteration_chain: per_iteration_chain.clone(),
                    site: site.clone(),
                });
                self.op_imm(Op::CreateClosure, index);
            }
            Step::CreateArrow {
                is_async,
                params,
                body,
                strict,
                named,
                outer_chain,
                per_iteration_chain,
                span,
                site,
            } => {
                let index = self.side.push_closure(ClosureSite::Arrow {
                    is_async: *is_async,
                    params: params.clone(),
                    body: body.clone(),
                    strict: *strict,
                    named: named.clone(),
                    outer_chain: outer_chain.clone(),
                    per_iteration_chain: per_iteration_chain.clone(),
                    span: *span,
                    site: site.clone(),
                });
                self.op_imm(Op::CreateArrow, index);
            }
            Step::NewTarget => self.op(Op::NewTarget),

            Step::ArrayBegin => self.op_a(Op::NewArray, 0),
            Step::ArrayElement => self.op(Op::ArrayElement),
            Step::ArraySpread => self.op(Op::ArraySpread),
            Step::ArrayHole => self.op(Op::ArrayHole),
            // The length is established by the create/element ops.
            Step::ArrayEnd => self.op(Op::Nop),
            Step::ArrayFast { count } => match u8::try_from(*count) {
                Ok(a) => self.op_a(Op::NewArray, a),
                Err(_) => self.trap(),
            },

            Step::ClassBegin { .. } | Step::ClassFinish { .. } => self.trap(),
            Step::ClassHeritage => self.op_a(Op::Class, CLASS_HERITAGE),
            Step::ClassKeyToPropertyKey => self.op_a(Op::Class, CLASS_KEY),

            Step::ObjectBegin => self.op_imm(Op::NewObject, NONE),
            Step::ObjectFast { .. } => self.trap(),
            Step::ObjectInitName {
                name,
                set_name,
                shorthand,
            } => {
                let attrs = (u8::from(*set_name) << 1) | (u8::from(*shorthand) << 2);
                self.atom_op_a(Op::ObjectKey, attrs, *name);
            }
            Step::ObjectInitComputed { set_name } => {
                let attrs = 1 | (u8::from(*set_name) << 1);
                self.op_ab(Op::ObjectKey, attrs, NONE_B);
            }
            Step::ObjectKeyToPropertyKey => self.trap(),
            Step::ObjectMethodName { .. }
            | Step::ObjectMethodComputed { .. }
            | Step::ObjectAccessorName { .. }
            | Step::ObjectAccessorComputed { .. } => self.trap(),
            Step::ObjectSpread => self.op(Op::ObjectSpread),

            Step::PushStr(text) => {
                self.push_value(Value::String(Handle::new(text.clone())));
            }
            Step::PushConst(index) => self.op_imm(Op::Const, *index),
            Step::TemplateSub => self.trap(),
            Step::TemplateJoin { .. } => self.trap(),

            Step::ArgsBase | Step::ArgsPush => self.op(Op::Nop),
            Step::ArgsSpread => self.trap(),

            Step::EnterBlock { decls } => {
                let index = self.side.push_declaration(DeclSite::Block(decls.clone()));
                self.op_imm(Op::EnterBlock, index);
            }
            Step::LeaveBlock => self.op(Op::LeaveBlock),
            Step::FunctionDecl { .. } => self.trap(),
            Step::FunctionDeclInit { .. } => self.trap(),

            Step::ResetCompletion => self.op_a(Op::Completion, COMPLETION_RESET),
            Step::NormalizeCompletion => self.op_a(Op::Completion, COMPLETION_NORMALIZE),
            Step::ListBegin => self.op_a(Op::Completion, COMPLETION_LIST_BEGIN),
            Step::ListEnd => self.op_a(Op::Completion, COMPLETION_LIST_END),
            Step::SaveCompletion { handler } => {
                self.op_a_imm(Op::Completion, COMPLETION_SAVE, *handler as u32);
            }
            Step::RestoreCompletion { handler } => {
                self.op_a_imm(Op::Completion, COMPLETION_RESTORE, *handler as u32);
            }
            Step::SetCompletion => self.op_a(Op::Completion, COMPLETION_SET),

            Step::EnterTry { handler } => self.op_imm(Op::EnterTry, *handler as u32),
            Step::Exit { after } => self.jump(Op::ExitTry, *after),
            Step::CatchBind { .. } => self.trap(),
            Step::FinallyEnd => self.op(Op::FinallyEnd),
            Step::EnterWith => self.trap(),

            Step::PerIteration { names } => {
                let index = self.side.push_name_list(names.clone());
                self.op_imm(Op::PerIteration, index);
            }
            Step::EnterPerIteration { .. } => self.trap(),
            Step::EnterLoopEnv { .. } => self.trap(),
            Step::EnterIterTdzEnv { .. } => self.trap(),
            // Popping a TDZ env matches the block leave's stack effect.
            Step::LeaveIterTdzEnv => self.op(Op::LeaveBlock),

            Step::ForInBegin { top, end } => self.two_target(Op::ForInBegin, 0, *top, *end),
            Step::ForInNext { done, back } => self.two_target(Op::ForInNext, 0, *done, *back),
            Step::ForInBind { .. } | Step::ForInRestore => self.trap(),
            Step::ForOfBegin { top, end, .. } => self.two_target(Op::ForOfBegin, 0, *top, *end),
            Step::ForOfNext { done, back } => {
                self.two_target(Op::ForOfNext, NO_FOR_OF_BIND, *done, *back);
            }
            Step::ForOfNextBindLocal {
                slot, done, back, ..
            } => match u8::try_from(*slot) {
                Ok(a) => self.two_target(Op::ForOfNext, a, *done, *back),
                Err(_) => self.trap(),
            },
            Step::ForOfBind { .. } => self.trap(),
            Step::ForOfBindLocal { slot } => self.slot_op(Op::StoreLocal, *slot),
            Step::ForOfBindGlobal { name } => self.atom_op(Op::StoreGlobal, *name),
            Step::ForOfRestore => self.trap(),
            Step::ForOfClose => self.op(Op::ForOfClose),

            Step::AsyncForOfBegin { .. }
            | Step::AsyncForOfNext
            | Step::AsyncForOfTest { .. }
            | Step::AsyncForOfBind { .. }
            | Step::AsyncForOfRestore
            | Step::AsyncForOfClose => self.trap(),

            Step::SwitchDisc => self.op_a(Op::Switch, SWITCH_DISC),
            Step::SwitchTest { case } => {
                let at = self.out.len();
                self.out.push(Inst::new(Op::Switch).with_a(SWITCH_TEST));
                self.patches.push(Patch {
                    at,
                    field: PatchField::ImmAbs,
                    target: *case,
                });
            }

            Step::Jump(target) => self.jump(Op::Jump, *target),
            Step::JumpIfFalse(target) => self.jump(Op::JumpIfFalse, *target),
            Step::JumpIfTrue(target) => self.jump(Op::JumpIfTrue, *target),
            Step::JumpIfFalseKeep(target) => self.jump(Op::JumpIfFalseKeep, *target),
            Step::JumpIfTrueKeep(target) => self.jump(Op::JumpIfTrueKeep, *target),
            Step::JumpIfNullishKeep(target) => self.jump(Op::JumpIfNullish, *target),
            Step::JumpIfNotNullishKeep(target) => self.jump(Op::JumpIfNotNullish, *target),
            Step::JumpIfLtImm { slot, imm, target } => {
                self.compare_slot_imm(*slot, BinaryOp::LessThan, *imm, *target);
            }
            Step::JumpIfLeImm { slot, imm, target } => {
                self.compare_slot_imm(*slot, BinaryOp::LessEqual, *imm, *target);
            }
            Step::JumpIfGtImm { slot, imm, target } => {
                self.compare_slot_imm(*slot, BinaryOp::GreaterThan, *imm, *target);
            }
            Step::JumpIfGeImm { slot, imm, target } => {
                self.compare_slot_imm(*slot, BinaryOp::GreaterEqual, *imm, *target);
            }
            Step::JumpIfEqImm { slot, imm, target } => {
                self.compare_slot_imm(*slot, BinaryOp::StrictEqual, *imm, *target);
            }
            Step::JumpIfNeqImm { slot, imm, target } => {
                self.compare_slot_imm(*slot, BinaryOp::StrictNotEqual, *imm, *target);
            }
            Step::JumpIfRelLimit {
                op,
                slot,
                limit,
                target,
            } => {
                self.slot_op(Op::LoadLocal, *slot);
                self.push_limit(*limit);
                self.op_a(Op::Compare, *op as u8);
                self.jump(Op::JumpIfFalse, *target);
            }

            // The hoisting guards have no core operations.
            Step::TypedArrayLengthHoist { .. }
            | Step::HoistMemberGuard { .. }
            | Step::HoistGlobalGuard { .. } => self.trap(),

            Step::LoadGlobal { name } => self.atom_op(Op::LoadGlobal, *name),
            Step::StoreGlobal { name } => self.atom_op(Op::StoreGlobal, *name),
            Step::ScriptGlobalFlush { .. } | Step::ScriptGlobalReload { .. } => self.trap(),
            Step::ResolveIdentStore { .. } => self.trap(),
            Step::StoreIdent { name } => self.atom_op(Op::StoreIdent, *name),
            Step::UpdateGlobal { .. } => self.trap(),
            Step::IncGlobal { name } => self.inc_global(*name, BinaryOp::Add),
            Step::DecGlobal { name } => self.inc_global(*name, BinaryOp::Sub),
            Step::JumpIfLtGlobalImm { name, imm, target } => {
                self.compare_global_imm(*name, BinaryOp::LessThan, *imm, *target);
            }
            Step::JumpIfLeGlobalImm { name, imm, target } => {
                self.compare_global_imm(*name, BinaryOp::LessEqual, *imm, *target);
            }
            Step::JumpIfGtGlobalImm { name, imm, target } => {
                self.compare_global_imm(*name, BinaryOp::GreaterThan, *imm, *target);
            }
            Step::JumpIfGeGlobalImm { name, imm, target } => {
                self.compare_global_imm(*name, BinaryOp::GreaterEqual, *imm, *target);
            }

            Step::FastLoopHead {
                var,
                op,
                limit,
                inc,
                body_start,
                after,
            } => self.fast_loop_head(*var, *op, *limit, *inc, *body_start, *after),
            Step::FastLoopBind { num: None, .. } | Step::FastLoopStore { num: None, .. } => {
                self.op(Op::Nop);
            }
            Step::FastLoopBind { num: Some(_), .. } | Step::FastLoopStore { num: Some(_), .. } => {
                self.trap()
            }
            Step::BuilderBind { slot: None } | Step::BuilderStore { slot: None } => {
                self.op(Op::Nop);
            }
            Step::BuilderBind { slot: Some(_) } | Step::BuilderStore { slot: Some(_) } => {
                self.trap();
            }

            // The register-lowered body and the accumulator loop counter have
            // no core representation.
            Step::RunRegBody { .. }
            | Step::PushAcc
            | Step::PopAcc
            | Step::IncAcc
            | Step::DecAcc => self.trap(),

            Step::LoadContextSlot { depth, index } => {
                self.context_op(Op::LoadContext, *depth, *index);
            }
            Step::StoreContextSlot { depth, index } => {
                self.context_op(Op::StoreContext, *depth, *index);
            }
            Step::InitContextSlot { index } => self.context_op(Op::StoreContext, 0, *index),
            Step::UpdateContextSlot { .. } => self.trap(),
            Step::LoadPerIteration { depth, index } => {
                self.context_op(Op::LoadPerIteration, *depth, *index);
            }
            Step::StorePerIteration { depth, index } => {
                self.context_op(Op::StorePerIteration, *depth, *index);
            }
            Step::UpdatePerIteration { .. } => self.trap(),
            Step::CreateArguments { .. } => self.trap(),

            // Abrupt control that routes through pending finallys has no core
            // op; a plain jump would skip the unwind.
            Step::Break { .. } | Step::Continue { .. } | Step::InvalidAssignmentTarget => {
                self.trap();
            }
            Step::Return => self.op(Op::Return),
            Step::Throw { .. } => self.op(Op::Throw),

            Step::Yield { delegate } => self.op_a(Op::Yield, u8::from(*delegate)),
            Step::Await { .. } => self.op(Op::Await),
            Step::YieldStarBegin => self.op(Op::YieldStar),
            Step::YieldStarNext { .. }
            | Step::YieldStarResume { .. }
            | Step::AsyncYieldStarBegin
            | Step::AsyncYieldStarNext { .. }
            | Step::AsyncYieldStarInspect { .. }
            | Step::AsyncYieldStarResume { .. } => self.trap(),

            Step::ImportCall { .. } | Step::ImportMeta => self.trap(),
        }
    }
}

/// `IncLocal`'s `a`: increment is 1, decrement is 0.
fn inc_local(op: UpdateOp) -> u8 {
    match op {
        UpdateOp::Increment => 1,
        UpdateOp::Decrement => 0,
    }
}

/// `IncDec`'s `a`: the update op in bit 0 and the prefix flag in bit 1.
fn update_a(op: UpdateOp, prefix: bool) -> u8 {
    u8::from(op == UpdateOp::Decrement) | (u8::from(prefix) << 1)
}

fn assign_binary(op: AssignOp) -> Option<BinaryOp> {
    Some(match op {
        AssignOp::AddAssign => BinaryOp::Add,
        AssignOp::SubAssign => BinaryOp::Sub,
        AssignOp::MulAssign => BinaryOp::Mul,
        AssignOp::DivAssign => BinaryOp::Div,
        AssignOp::RemAssign => BinaryOp::Rem,
        AssignOp::ExpAssign => BinaryOp::Exp,
        AssignOp::LeftShiftAssign => BinaryOp::LeftShift,
        AssignOp::RightShiftAssign => BinaryOp::RightShift,
        AssignOp::UnsignedRightShiftAssign => BinaryOp::UnsignedRightShift,
        AssignOp::BitAndAssign => BinaryOp::BitAnd,
        AssignOp::BitXorAssign => BinaryOp::BitXor,
        AssignOp::BitOrAssign => BinaryOp::BitOr,
        AssignOp::Assign | AssignOp::AndAssign | AssignOp::OrAssign | AssignOp::NullishAssign => {
            return None;
        }
    })
}
