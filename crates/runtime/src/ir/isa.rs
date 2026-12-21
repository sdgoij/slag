//! The core instruction set: a fixed-width, payload-free encoding.
//!
//! The engine's current `Step` stream is the peephole optimizer's output turned
//! into opcodes. Each fused form carries its own payload, its own interpreter
//! arm and its own JIT lowering, so every optimization adds a special case to
//! four files. This module is the opposite shape: one eight-byte word per
//! instruction, operands are frame slots, context slots, atom ids or pool
//! indices, and no variant holds a heap value.
//!
//! Rare semantic families share an opcode and select their case in the `a`
//! field (`Completion`, `Destructure`, `Class`, `Switch`). Specialization does
//! not live here: feedback cells key off the instruction index, and fusion is a
//! generated layer over these ops, never an authored variant.
//!
//! Encoding, little-endian:
//!
//! | byte | field |
//! |------|-------|
//! | 0    | opcode |
//! | 1    | `a`    |
//! | 2..4 | `b`    |
//! | 4..8 | `imm`  |
//!
//! `imm` is a pool index, a handler/declaration index, or a signed relative
//! jump displacement measured in instructions from the instruction itself.

/// Size of one encoded instruction in bytes.
pub const INST_SIZE: usize = 8;

/// Operand sentinel for "no slot" and "no atom".
pub const NONE: u32 = u32::MAX;

/// Operand sentinel for the 16-bit `b` field.
pub const NONE_B: u16 = u16::MAX;

/// `Call`/`TailCall` `imm` values: a direct eval call. `NONE` is a plain call;
/// the apply/call forms use the next two values.
pub const CALL_DIRECT_EVAL: u32 = 1;
/// `Call` `imm`: `Function.prototype.apply`/`call` site (`a` = step kind).
pub const CALL_APPLY: u32 = 2;
pub const CALL_CALL: u32 = 3;

/// Operand sentinel for the 8-bit `a` field: "argument count is dynamic". A
/// call-family op whose arguments were built by `ArgsSpread` reads the argument
/// base from `Vm::args_base_stack` and uses `stack.len() - base` as the count.
/// A static count can never be 255 (`FAST_CALL_MAX_ARGS` is 64), so the value is
/// unambiguous.
pub const NONE_A: u8 = u8::MAX;

/// Opcodes. Family sub-cases live in the `a` field, so the table stays small
/// and every arm of the interpreter is the same shape.
#[allow(dead_code)]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u8)]
pub enum Op {
    /// `imm` addresses the constant pool.
    Const = 0,
    Pop,
    Dup,
    Dup2,
    /// `b` = frame slot.
    LoadLocal,
    StoreLocal,
    /// Pop into a frame slot without the TDZ check — a declaration's first
    /// write. `b` = frame slot.
    InitLocal,
    /// `a` = 0 dec, 1 inc; `b` = frame slot.
    IncLocal,
    /// `a` = context depth, `b` = slot.
    LoadContext,
    StoreContext,
    /// Pop into the current capture-context slot without the TDZ check — a
    /// declaration's first write. `b` = slot.
    InitContext,
    LoadPerIteration,
    StorePerIteration,
    /// `a` = 0 reads/writes the atom in `imm`; `a` = 1 flushes/reloads the
    /// `global_pairs` list in `imm`.
    LoadGlobal,
    StoreGlobal,
    /// `imm` = atom id.
    LoadIdent,
    /// `a` = 1 for the certified store (consume the reference a preceding
    /// `ResolveIdentStore` pushed, else the global store cell); `a` = 0 for
    /// the generic environment resolve; `imm` = atom id.
    StoreIdent,
    /// `a` = kind (ident, member, super), `imm` = atom id or NONE when the
    /// member key is computed.
    Delete,
    /// `a` = kind (ident, member), `imm` = atom id.
    Typeof,
    /// `a` = 1 when the key is computed; otherwise `imm` = atom id.
    GetMember,
    SetMember,
    GetSuper,
    SetSuper,
    SuperBase,
    This,
    NewTarget,
    /// `a` = operation.
    Unary,
    /// `a` = operation. `b` = [`NONE_B`] selects the fused compound form: the
    /// right operand is `SideTables::compound_rhs[imm]` instead of the stack.
    Binary,
    /// `a` = operation, `imm` = constant pool index.
    BinaryImm,
    /// `a` = operation.
    Compare,
    /// `a` = operation, `b` = frame slot or NONE_B (accumulator).
    IncDec,
    /// `imm` = relative displacement.
    Jump,
    JumpIfTrue,
    /// `a` = 0 tests the popped value; `a` = 1/2 is a loop-invariant-read guard
    /// (`b` = `SideTables::member_guards`/`global_guards` index) that jumps when
    /// the guard misses and leaves the value stack untouched.
    JumpIfFalse,
    JumpIfTrueKeep,
    JumpIfFalseKeep,
    JumpIfNullish,
    JumpIfNotNullish,
    /// `a` = comparison; the right operand is `SideTables::rel_limits[b]` and
    /// the left is popped from the stack; `imm` = relative displacement.
    JumpIfCompare,
    /// `a` = comparison, `b` = constant pool index, `imm` = displacement.
    JumpIfCompareImm,
    /// `a` = argument count or [`NONE_A`] (dynamic, from `args_base_stack`);
    /// `b` = callee slot or NONE_B (accumulator); `imm` = [`CALL_DIRECT_EVAL`]
    /// for a direct eval, [`CALL_APPLY`]/[`CALL_CALL`] for the apply/call fast
    /// path, else [`NONE`].
    Call,
    /// `a` = argument count, `imm` = atom id; `b` = an `arg_slot_lists` index
    /// when the fused store form supplies its arguments from frame slots, else
    /// `NONE_B`.
    CallGlobal,
    /// `a` = argument count, `b` = callee slot; `imm` = an
    /// `arg_slot_lists` index when the fused store form supplies its arguments
    /// from frame slots, else [`NONE`].
    CallSlot,
    /// `a` = intrinsic kind, `b` = argument count.
    CallIntrinsic,
    /// `a` = argument count or [`NONE_A`] (dynamic, from `args_base_stack`).
    Construct,
    /// `a` = argument count or [`NONE_A`] (dynamic, from `args_base_stack`);
    /// `imm` = 1 for a direct eval.
    TailCall,
    Return,
    ReturnUndefined,
    /// `a` selects the form: 0 = ordinary object (`imm` = [`NONE`]); 1 = the
    /// whole-literal fast create over `name_slices[imm]`; 4 = the arguments
    /// object (`b` = frame slot, `imm` = `name_slices` of the mapped formals).
    NewObject,
    /// `imm` = atom id, `a` = attributes.
    ObjectKey,
    ObjectSpread,
    /// `a` = 0 for the incremental (hole-bearing) form; `a` = 1 for the fused
    /// fast create with `imm` = element count.
    NewArray,
    ArrayElement,
    ArraySpread,
    ArrayHole,
    /// Finishes a hole-bearing array literal: sets `length` from
    /// `array_index_stack` and pushes the array back.
    ArrayEnd,
    /// `imm` = function template index.
    CreateClosure,
    CreateArrow,
    /// `imm` = declaration site index.
    EnterBlock,
    LeaveBlock,
    /// `imm` = handler index.
    EnterTry,
    ExitTry,
    Throw,
    /// Throws a `ReferenceError` (the Annex B runtime error for a call
    /// expression used as an assignment or update target). The message is
    /// fixed; no operand is read.
    ThrowReferenceError,
    FinallyEnd,
    ForInBegin,
    ForInNext,
    ForOfBegin,
    ForOfNext,
    ForOfClose,
    /// `b` = top, `imm` = end (absolute instruction indices).
    AsyncForOfBegin,
    /// Pops the awaited iterator result and pushes its value; suspends with an
    /// `Await` of the iterator's `next()` promise.
    AsyncForOfNext,
    /// `imm` = absolute done target.
    AsyncForOfTest,
    /// Same encoding as `ForOfBind`.
    AsyncForOfBind,
    AsyncForOfRestore,
    AsyncForOfClose,
    /// `imm` = name-list pool index.
    PerIteration,
    Yield,
    Await,
    YieldStar,
    /// `imm` = `yield_star_sites` index.
    YieldStarNext,
    /// `imm` = `yield_star_sites` index.
    YieldStarResume,
    AsyncYieldStarBegin,
    AsyncYieldStarNext,
    /// `imm` = absolute done target.
    AsyncYieldStarInspect,
    /// `b` = absolute loop top, `imm` = absolute inspect target.
    AsyncYieldStarResume,
    /// `a` = sub-case (save, restore, set, reset, normalize).
    Completion,
    /// `a` = sub-case: begin 0, next 1, rest 2, close 3, undef 6,
    /// object-coercible 7, object-key 8, object-key-computed 9,
    /// object-key-store 10, object-key-get 11, object-rest 12, object-end 13,
    /// pattern 14, decl-init 15. `imm` is a side-table index (a jump target for
    /// undef).
    Destructure,
    /// `a` = sub-case (begin, heritage, finish).
    Class,
    /// `a` = sub-case (discriminant, test).
    Switch,
    /// `imm` = regular-expression site.
    NewRegExp,
    /// `imm` = template quasi list.
    TemplateJoin,
    /// The `a` field is unused; the top of the stack is the substitution.
    TemplateSub,
    /// `a` = update op in bit 0 and prefix flag in bit 1. Pops the old value,
    /// applies `++`/`--` (ToNumeric, spec 13.4.4), and pushes `[result, new]`
    /// so the store consumes the new value and the expression's value (the old
    /// numeric for a postfix form, the new value for a prefix form) remains.
    UpdateValue,
    /// `a` = substitution count, `imm` = tagged-template site. The tag call is
    /// made in tail position.
    TailTaggedTemplate,
    /// `imm` = site index.
    TaggedTemplate,
    /// `a` = 0 local (`b` = slot), 1 global (`imm` = atom), 2 pattern (`imm` = site).
    ForInBind,
    /// Ends the iteration environment.
    ForInRestore,
    /// Same encoding as `ForInBind`.
    ForOfBind,
    ForOfRestore,
    /// Pushes the super constructor.
    SuperCtor,
    /// `a` = [`NONE_A`] (the argument base is in `args_base_stack`); `imm` = 1
    /// for the construct call.
    SuperCall,
    /// `a` = argument count, `imm` = atom id.
    CallIdent,
    /// `a` = argument count, `imm` = atom id.
    TailCallGlobal,
    /// `a` = argument count, `b` = slot.
    TailCallSlot,
    /// `a` = argument count. The callee is the running body itself: rebind the
    /// frame and re-enter instruction 0.
    TailCallSelf,
    /// `a` = argument count. The self-tail-call with a callee identity check.
    TailCallSelfCheck,
    /// The vector argument-base form of the two self-tail calls.
    TailCallSelfVector,
    TailCallSelfCheckVector,
    /// `imm` = absolute instruction target.
    Break,
    /// `imm` = absolute instruction target.
    Continue,
    /// Enters a `with` scope over the value on the stack.
    EnterWith,
    /// `imm` = absolute instruction target.
    TypedArrayLengthHoist,
    /// Converts the accumulator's key to a property key.
    ObjectKeyToPropertyKey,
    /// `a` = 0 begins an argument build (push `stack.len()` onto
    /// `args_base_stack`); `a` = 1 pops the iterable on top and spreads its
    /// elements onto the value stack.
    ArgsSpread,
    /// `a` = argument count (1 specifier, 2 with options); `imm` = the
    /// `syntax::ast::ImportPhase` discriminant.
    ImportCall,
    ImportMeta,
    /// `imm` = private name atom.
    GetPrivate,
    /// `imm` = private name atom, `a` = assigned operation.
    AssignPrivate,
    /// `imm` = private name atom, `a` = update operation and prefix bit.
    UpdatePrivate,
    /// `a` = update operation in bit 0, prefix in bit 1, computed key in bit 2;
    /// `imm` = member name atom. Pops `[object, old]` (computed:
    /// `[object, key, old]`), stores the updated value, and pushes the old
    /// (postfix) or new (prefix) value.
    UpdateMember,
    /// `imm` = private name atom.
    PrivateIn,
    /// `imm` = atom id. Resolve the binding and push its reference onto
    /// `Vm::var_ref_stack` (spec 14.3.2 step 2). No value-stack effect.
    ResolveVarIdent,
    /// `imm` = atom id. Resolve the store target before its right-hand side
    /// only when the runtime chain is not clean (`!(run.env_constant &&
    /// vm.globals_unshadowed)`); the clean path pushes nothing and leaves
    /// `StoreIdent` on its cell fast path. No value-stack effect.
    ResolveIdentStore,
    /// `imm` = atom id. Pop the receiver and push a member reference for it
    /// onto `Vm::var_ref_stack`.
    ResolveMemberRefName,
    /// Pop the key and the receiver (RequireObjectCoercible, then
    /// ToPropertyKey) and push the member reference onto
    /// `Vm::var_ref_stack`.
    ResolveMemberRefComputed,
    /// `imm` = private name atom. Pop the receiver and push a private reference
    /// onto `Vm::var_ref_stack`.
    ResolvePrivateRef,
    /// `imm` = atom id. `GetThisBinding` then `GetSuperBase`, and push a super
    /// property reference with the receiver in `this_value`.
    ResolveSuperRefName,
    /// Pop the key and the base (ToPropertyKey), record `GetThisBinding` as
    /// `this_value`, and push the super property reference.
    ResolveSuperRefComputed,
    /// Push `GetValue` of `Vm::var_ref_stack`'s top without popping it.
    GetVarReference,
    /// Push the call `this` of `Vm::var_ref_stack`'s top without popping it
    /// (the base object, or `undefined` for an unresolvable reference).
    GetVarReferenceThis,
    /// Pop the value and the reference; `PutValue` the value through the
    /// reference and push it back as the expression result.
    PutVarReference,
    /// `a` = `AssignOp` discriminant. Pop the new value, the old value and the
    /// reference; apply the compound assignment and `PutValue` the result,
    /// then push it.
    PutVarReferenceOp,
    /// Pop and discard `Vm::var_ref_stack`'s top.
    PopVarReference,
    /// `a` = update op in bit 0 and prefix flag in bit 1. Pop the old value,
    /// apply `++`/`--`, `PutValue` through the popped reference, and push the
    /// old (postfix) or new (prefix) value.
    UpdateVarReference,
    /// `imm` = atom id. Pop the value, set its inferred `name`, and push it
    /// back (NamedEvaluation, spec 14.2.2 step 2.d).
    SetFunctionName,
    /// Set `Vm::chain_short` (an upstream `?.` short-circuited).
    SetChainShort,
    /// Clear `Vm::chain_short`.
    ClearChainShort,
    /// `imm` = relative displacement. Jump when `Vm::chain_short` is set; the
    /// value stack is untouched.
    JumpIfChainShort,
    /// `a` = 1 for `await using`; `imm` = `patterns` side-table index. Pop the
    /// value, register it as a disposable resource on `Vm::lexical_env`, bind
    /// the pattern, and push the value back (spec 9.3.1 / 14.2.2).
    UsingInit,
    DebugCheck,
    Nop,
    /// Run the fused register-lane body at `SideTables::reg_bodies[imm]`
    /// (the core ISA's pre-built fusion of a certified loop body). The arm
    /// runs the same leaf program the `Step` VM's `RunRegBody` does.
    RunRegBody,
    /// The fused canonical loop back-edge at `SideTables::loop_heads[imm]`:
    /// increment the counter, re-test it against the limit, and jump back to
    /// the body (or forward out of the loop).
    FastLoopHead,
    /// Push the fused loop counter (`Vm::loop_counter`, a raw f64) onto the
    /// value stack as a Number. The core interpreter's accumulator is the
    /// stack top; this op is the explicit bridge from the dedicated counter
    /// field into that stack. No operands.
    PushAcc,
    /// Pop the value stack into the fused loop counter
    /// (`Vm::loop_counter`). The compiler's accumulator gate admits only a
    /// Number, so the popped value is one. No operands.
    PopAcc,
    /// Add one to the fused loop counter in place, with no stack effect. No
    /// operands.
    IncAcc,
    /// Subtract one from the fused loop counter in place, with no stack
    /// effect (see `IncAcc`). No operands.
    DecAcc,
    /// Seed the fused loop counter from the loop's binding: `imm` indexes
    /// [`super::core_body::SideTables::loop_vars`] (a frame slot or a
    /// declared global). When `b` is not [`NONE_B`] it is also the frame
    /// slot whose Number seeds `Vm::loop_num` (the `num: Some(slot)`
    /// route).
    FastLoopBind,
    /// Write the fused loop counter back to the loop's binding: `imm`
    /// indexes [`super::core_body::SideTables::loop_vars`], exactly as
    /// `FastLoopBind`; when `b` is not [`NONE_B`] `Vm::loop_num` is written
    /// back to that frame slot first.
    FastLoopStore,
    /// Seed the per-Vm string builder from the frame slot in `b`. The
    /// `BuilderBind { slot: None }` placeholder lowers to `Nop`.
    BuilderBind,
    /// Materialize the per-Vm string builder back into the frame slot in
    /// `b`. The `BuilderStore { slot: None }` placeholder lowers to `Nop`.
    BuilderStore,
    /// Reached on an invalid opcode byte, never emitted.
    Trap,
    /// `a` = update operation (bit 0) and prefix (bit 1); `imm` = atom id.
    /// Pushes the prefix/postfix result like `Step::UpdateGlobal`.
    UpdateGlobal,
}

impl Op {
    /// Every opcode, in discriminant order. `from_u8` relies on that order.
    pub const ALL: &'static [Op] = &[
        Op::Const,
        Op::Pop,
        Op::Dup,
        Op::Dup2,
        Op::LoadLocal,
        Op::StoreLocal,
        Op::InitLocal,
        Op::IncLocal,
        Op::LoadContext,
        Op::StoreContext,
        Op::InitContext,
        Op::LoadPerIteration,
        Op::StorePerIteration,
        Op::LoadGlobal,
        Op::StoreGlobal,
        Op::LoadIdent,
        Op::StoreIdent,
        Op::Delete,
        Op::Typeof,
        Op::GetMember,
        Op::SetMember,
        Op::GetSuper,
        Op::SetSuper,
        Op::SuperBase,
        Op::This,
        Op::NewTarget,
        Op::Unary,
        Op::Binary,
        Op::BinaryImm,
        Op::Compare,
        Op::IncDec,
        Op::Jump,
        Op::JumpIfTrue,
        Op::JumpIfFalse,
        Op::JumpIfTrueKeep,
        Op::JumpIfFalseKeep,
        Op::JumpIfNullish,
        Op::JumpIfNotNullish,
        Op::JumpIfCompare,
        Op::JumpIfCompareImm,
        Op::Call,
        Op::CallGlobal,
        Op::CallSlot,
        Op::CallIntrinsic,
        Op::Construct,
        Op::TailCall,
        Op::Return,
        Op::ReturnUndefined,
        Op::NewObject,
        Op::ObjectKey,
        Op::ObjectSpread,
        Op::NewArray,
        Op::ArrayElement,
        Op::ArraySpread,
        Op::ArrayHole,
        Op::ArrayEnd,
        Op::CreateClosure,
        Op::CreateArrow,
        Op::EnterBlock,
        Op::LeaveBlock,
        Op::EnterTry,
        Op::ExitTry,
        Op::Throw,
        Op::ThrowReferenceError,
        Op::FinallyEnd,
        Op::ForInBegin,
        Op::ForInNext,
        Op::ForOfBegin,
        Op::ForOfNext,
        Op::ForOfClose,
        Op::AsyncForOfBegin,
        Op::AsyncForOfNext,
        Op::AsyncForOfTest,
        Op::AsyncForOfBind,
        Op::AsyncForOfRestore,
        Op::AsyncForOfClose,
        Op::PerIteration,
        Op::Yield,
        Op::Await,
        Op::YieldStar,
        Op::YieldStarNext,
        Op::YieldStarResume,
        Op::AsyncYieldStarBegin,
        Op::AsyncYieldStarNext,
        Op::AsyncYieldStarInspect,
        Op::AsyncYieldStarResume,
        Op::Completion,
        Op::Destructure,
        Op::Class,
        Op::Switch,
        Op::NewRegExp,
        Op::TemplateJoin,
        Op::TemplateSub,
        Op::UpdateValue,
        Op::TailTaggedTemplate,
        Op::TaggedTemplate,
        Op::ForInBind,
        Op::ForInRestore,
        Op::ForOfBind,
        Op::ForOfRestore,
        Op::SuperCtor,
        Op::SuperCall,
        Op::CallIdent,
        Op::TailCallGlobal,
        Op::TailCallSlot,
        Op::TailCallSelf,
        Op::TailCallSelfCheck,
        Op::TailCallSelfVector,
        Op::TailCallSelfCheckVector,
        Op::Break,
        Op::Continue,
        Op::EnterWith,
        Op::TypedArrayLengthHoist,
        Op::ObjectKeyToPropertyKey,
        Op::ArgsSpread,
        Op::ImportCall,
        Op::ImportMeta,
        Op::GetPrivate,
        Op::AssignPrivate,
        Op::UpdatePrivate,
        Op::UpdateMember,
        Op::PrivateIn,
        Op::ResolveVarIdent,
        Op::ResolveIdentStore,
        Op::ResolveMemberRefName,
        Op::ResolveMemberRefComputed,
        Op::ResolvePrivateRef,
        Op::ResolveSuperRefName,
        Op::ResolveSuperRefComputed,
        Op::GetVarReference,
        Op::GetVarReferenceThis,
        Op::PutVarReference,
        Op::PutVarReferenceOp,
        Op::PopVarReference,
        Op::UpdateVarReference,
        Op::SetFunctionName,
        Op::SetChainShort,
        Op::ClearChainShort,
        Op::JumpIfChainShort,
        Op::UsingInit,
        Op::DebugCheck,
        Op::Nop,
        Op::RunRegBody,
        Op::FastLoopHead,
        Op::PushAcc,
        Op::PopAcc,
        Op::IncAcc,
        Op::DecAcc,
        Op::FastLoopBind,
        Op::FastLoopStore,
        Op::BuilderBind,
        Op::BuilderStore,
        Op::Trap,
        Op::UpdateGlobal,
    ];

    /// The opcode for a byte. Bytes that are not opcodes map to [`Op::Trap`].
    #[inline]
    pub fn from_u8(byte: u8) -> Op {
        OPCODE_TABLE[byte as usize]
    }

    /// The opcode's encoded byte.
    pub const fn as_u8(self) -> u8 {
        self as u8
    }
}

/// One encoded instruction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Inst {
    raw: [u8; INST_SIZE],
}

impl Inst {
    pub const fn new(op: Op) -> Self {
        Self {
            raw: [op.as_u8(), 0, 0, 0, 0, 0, 0, 0],
        }
    }

    pub const fn with_a(mut self, a: u8) -> Self {
        self.raw[1] = a;
        self
    }

    pub const fn with_b(mut self, b: u16) -> Self {
        let [low, high] = b.to_le_bytes();
        self.raw[2] = low;
        self.raw[3] = high;
        self
    }

    pub const fn with_imm(mut self, imm: u32) -> Self {
        let [b0, b1, b2, b3] = imm.to_le_bytes();
        self.raw[4] = b0;
        self.raw[5] = b1;
        self.raw[6] = b2;
        self.raw[7] = b3;
        self
    }

    /// A jump whose target is instruction index `to`, encoded from `from`.
    pub fn with_jump(self, from: usize, to: usize) -> Self {
        let delta = to as i64 - from as i64;
        self.with_imm(delta as i32 as u32)
    }

    #[inline]
    pub fn op(self) -> Op {
        Op::from_u8(self.raw[0])
    }

    #[inline]
    pub fn a(self) -> u8 {
        self.raw[1]
    }

    #[inline]
    pub fn b(self) -> u16 {
        u16::from_le_bytes([self.raw[2], self.raw[3]])
    }

    #[inline]
    pub fn imm(self) -> u32 {
        u32::from_le_bytes([self.raw[4], self.raw[5], self.raw[6], self.raw[7]])
    }

    /// The absolute target of a jump at index `at`.
    #[inline]
    pub fn jump_target(self, at: usize) -> usize {
        let delta = self.imm() as i32 as i64;
        (at as i64 + delta) as usize
    }

    pub const fn encode(self) -> [u8; INST_SIZE] {
        self.raw
    }

    pub fn decode(raw: [u8; INST_SIZE]) -> Option<Self> {
        if (raw[0] as usize) < Op::ALL.len() {
            Some(Self { raw })
        } else {
            None
        }
    }
}

/// Opcode byte -> [`Op`], filled from [`Op::ALL`] at compile time. Its 256
/// entries make every `u8` a direct in-bounds index (no `Option`, no slice
/// bounds check); the unused tail decodes to [`Op::Trap`].
const OPCODE_TABLE: [Op; 256] = {
    let mut table = [Op::Trap; 256];
    let mut index = 0;
    while index < Op::ALL.len() {
        table[index] = Op::ALL[index];
        index += 1;
    }
    table
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_instruction_is_eight_bytes() {
        assert_eq!(std::mem::size_of::<Inst>(), INST_SIZE);
        assert_eq!(INST_SIZE, 8);
    }

    #[test]
    fn the_table_fits_a_byte_and_the_discriminants_match_their_index() {
        assert!(Op::ALL.len() <= 256);
        for (index, op) in Op::ALL.iter().enumerate() {
            assert_eq!(op.as_u8() as usize, index);
            assert_eq!(Op::from_u8(op.as_u8()), *op);
        }
    }

    #[test]
    fn fields_round_trip() {
        let inst = Inst::new(Op::BinaryImm)
            .with_a(7)
            .with_b(513)
            .with_imm(0xDEAD_BEEF);
        assert_eq!(inst.op(), Op::BinaryImm);
        assert_eq!(inst.a(), 7);
        assert_eq!(inst.b(), 513);
        assert_eq!(inst.imm(), 0xDEAD_BEEF);
        assert_eq!(Inst::decode(inst.encode()), Some(inst));
    }

    #[test]
    fn jumps_are_relative_in_both_directions() {
        let forward = Inst::new(Op::Jump).with_jump(10, 42);
        assert_eq!(forward.jump_target(10), 42);
        let backward = Inst::new(Op::Jump).with_jump(42, 10);
        assert_eq!(backward.jump_target(42), 10);
    }

    #[test]
    fn an_unknown_opcode_does_not_decode() {
        let mut raw = Inst::new(Op::Nop).encode();
        raw[0] = 255;
        assert_eq!(Inst::decode(raw), None);
        assert_eq!(Op::from_u8(255), Op::Trap);
    }
}
