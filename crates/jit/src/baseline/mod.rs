//! The baseline direct emitter (Phase 4, T3a).
//!
//! One analysis pass rejects bodies outside the supported subset; one linear
//! emit pass lowers the remaining `Step`s straight to x86-64 bytes with label
//! fixups, no CLIF and no regalloc. The entry ABI, `Compiled` metadata, working
//! region, helper calling convention, pending-error byte and leaf-epoch bump
//! mirror the per-step tier in `compiler.rs`.

#[cfg(all(target_arch = "x86_64", any(target_os = "windows", unix)))]
mod x64;

#[cfg(all(target_arch = "x86_64", any(target_os = "windows", unix)))]
pub(crate) use emitter::compile;

#[cfg(not(all(target_arch = "x86_64", any(target_os = "windows", unix))))]
pub(crate) fn compile(
    _body: &runtime::ir::CompiledBody,
    _helpers: &crate::helpers::JitHelpers,
) -> Option<crate::Compiled> {
    None
}

#[cfg(all(target_arch = "x86_64", any(target_os = "windows", unix)))]
mod emitter {
    use super::x64::{Assembler, Cc, Label, Reg};
    use crate::helpers::{Helper, JitHelpers};
    use crate::{Compiled, ExecutableCode, JitCompiledInfo, JitEntry};
    use crux::Value;
    use runtime::ir::{
        CompiledBody, CompoundRhs, FastLoopVar, IntRhs, LeafOp, NumRhs, RegOperand, RelLimit, Step,
    };
    use runtime::jit::{JitCallContext, VM_COMPLETION_IS_EMPTY_OFFSET, VM_COMPLETION_OFFSET};
    use syntax::ast::{BinaryOp, UnaryOp, UpdateOp};

    /// Traced working-region spill slots used by the register body and the
    /// loop-head paths (accumulator plus temporaries), placed above the
    /// body's step stack depth. Keeping JS values here (rather than in native
    /// registers or native stack slots) makes them visible to the GC while a
    /// helper runs.
    const SCRATCH_SLOTS: usize = 4;
    const ACC: usize = 0;
    const T0: usize = 1;
    const T1: usize = 2;
    const T2: usize = 3;

    fn offset_i32(offset: usize) -> Option<i32> {
        i32::try_from(offset).ok()
    }

    fn slot_disp(slot: usize) -> Option<i32> {
        i32::try_from(slot.checked_mul(8)?).ok()
    }

    fn step_targets(step: &Step) -> Vec<usize> {
        use Step::*;
        match step {
            Jump(t)
            | JumpIfFalse(t)
            | JumpIfTrue(t)
            | JumpIfFalseKeep(t)
            | JumpIfTrueKeep(t)
            | JumpIfNullishKeep(t)
            | JumpIfNotNullishKeep(t)
            | Break { target: t }
            | Continue { target: t } => vec![*t],
            JumpIfEqImm { target, .. }
            | JumpIfNeqImm { target, .. }
            | JumpIfLtImm { target, .. }
            | JumpIfLeImm { target, .. }
            | JumpIfGtImm { target, .. }
            | JumpIfGeImm { target, .. }
            | JumpIfRelLimit { target, .. } => vec![*target],
            FastLoopHead {
                body_start, after, ..
            } => vec![*body_start, *after],
            _ => Vec::new(),
        }
    }

    fn reg_operand_supported(operand: &RegOperand) -> bool {
        match operand {
            RegOperand::Acc
            | RegOperand::Reg { .. }
            | RegOperand::Const(_)
            | RegOperand::Counter
            | RegOperand::PostInc { .. }
            | RegOperand::PerIter { .. } => true,
            RegOperand::Ctx { depth, .. } => *depth == 0,
            RegOperand::Spilled => false,
        }
    }

    fn leaf_op_supported(op: &LeafOp) -> bool {
        use LeafOp::*;
        match op {
            LoadReg { .. }
            | LoadCounter
            | LoadConst(_)
            | LoadPerIter { .. }
            | BinReg { .. }
            | BinPerIter { .. }
            | BinImm { .. }
            | BinImmLocal { .. }
            | BinAccPop { .. }
            | UpdateAcc { .. }
            | UpdateReg { .. }
            | BinLeftReg { .. }
            | BinStoreReg { .. }
            | BinRemConst { .. }
            | StoreReg { .. }
            | GetMemberName { .. }
            | GetMemberNameLocal { .. }
            | StoreMemberNameLocal { .. } => true,
            StoreMemberComputedSlot { key, value, .. } => {
                reg_operand_supported(key) && reg_operand_supported(value)
            }
            StoreMemberComputed { key, value } => {
                reg_operand_supported(key) && reg_operand_supported(value)
            }
            StoreMemberComputedLocal { key, .. } => reg_operand_supported(key),
            CompoundMemberNameLocal { rhs, .. } => reg_operand_supported(rhs),
            CompoundMemberComputedLocal { key, rhs, .. } => {
                reg_operand_supported(key) && reg_operand_supported(rhs)
            }
            UpdateMemberComputedLocal { key, .. } => reg_operand_supported(key),
            StoreMemberName { value, .. } => reg_operand_supported(value),
            GetMemberComputed { key } => reg_operand_supported(key),
            GetMemberComputedLocal { key, .. } => reg_operand_supported(key),
            BinConst { value, .. } => {
                let _ = value;
                true
            }
            BinContext { depth, .. } | BinCtxReg { depth, .. } => *depth == 0,
            LoadContext { depth, .. } => *depth == 0,
            BinStoreNum { op, .. } => matches!(
                op,
                BinaryOp::Add | BinaryOp::Sub | BinaryOp::Mul | BinaryOp::Div
            ),
            BinStoreInt { op, rhs, .. } => {
                matches!(op, BinaryOp::Add | BinaryOp::Sub | BinaryOp::Mul)
                    && match rhs {
                        IntRhs::Imm(_) | IntRhs::Counter | IntRhs::CounterChecked | IntRhs::Acc => {
                            true
                        }
                        IntRhs::CounterBit { op: bit, .. } => matches!(
                            bit,
                            BinaryOp::BitAnd
                                | BinaryOp::BitXor
                                | BinaryOp::BitOr
                                | BinaryOp::LeftShift
                                | BinaryOp::RightShift
                                | BinaryOp::UnsignedRightShift
                        ),
                    }
            }
            PushAcc
            | PushReg { .. }
            | BuilderAppend { .. }
            | BuilderLength { .. }
            | Jump(_)
            | JumpIfFalsy(_) => true,
            // Inside `Step::RunRegBody` the interpreter discards the
            // register program's `Completion`, while the compiled tiers
            // return from the function; decline until the tiers agree.
            ReturnAcc => false,
            _ => false,
        }
    }

    fn analyze(body: &CompiledBody) -> Option<()> {
        if !body.handlers.is_empty() {
            return None;
        }
        let steps = body.steps.len();
        for step in body.steps.iter() {
            match step {
                Step::DebugCheck { .. }
                | Step::Push(_)
                | Step::PushStr(_)
                | Step::Pop
                | Step::Dup
                | Step::Dup2
                | Step::Unary(_)
                | Step::Binary(_)
                | Step::BinaryImm { .. }
                | Step::LoadLocal { .. }
                | Step::StoreLocal { .. }
                | Step::FusedStoreLocal { .. }
                | Step::InitLocal { .. }
                | Step::Inc { .. }
                | Step::Dec { .. }
                | Step::UpdateLocal { .. }
                | Step::PushAcc
                | Step::PopAcc
                | Step::IncAcc
                | Step::DecAcc
                | Step::Return
                | Step::SetCompletion
                | Step::ResetCompletion
                | Step::NormalizeCompletion
                | Step::ListBegin
                | Step::ListEnd => {}
                Step::PushConst(pool) => {
                    if (*pool as usize) >= body.consts.len() {
                        return None;
                    }
                }
                Step::FusedCompoundLocal { rhs, .. } => match rhs {
                    CompoundRhs::Imm(_) | CompoundRhs::Slot(_) | CompoundRhs::Counter => {}
                    CompoundRhs::Global(_) => return None,
                },
                Step::Jump(target)
                | Step::JumpIfFalse(target)
                | Step::JumpIfTrue(target)
                | Step::JumpIfFalseKeep(target)
                | Step::JumpIfTrueKeep(target)
                | Step::JumpIfNullishKeep(target)
                | Step::JumpIfNotNullishKeep(target)
                | Step::Break { target }
                | Step::Continue { target } => {
                    if *target > steps {
                        return None;
                    }
                }
                Step::JumpIfEqImm { target, .. }
                | Step::JumpIfNeqImm { target, .. }
                | Step::JumpIfLtImm { target, .. }
                | Step::JumpIfLeImm { target, .. }
                | Step::JumpIfGtImm { target, .. }
                | Step::JumpIfGeImm { target, .. } => {
                    if *target > steps {
                        return None;
                    }
                }
                Step::JumpIfRelLimit {
                    op, limit, target, ..
                } => {
                    if !matches!(
                        op,
                        BinaryOp::LessThan
                            | BinaryOp::LessEqual
                            | BinaryOp::GreaterThan
                            | BinaryOp::GreaterEqual
                    ) {
                        return None;
                    }
                    if !matches!(limit, RelLimit::Imm(_) | RelLimit::Slot(_)) {
                        return None;
                    }
                    if *target > steps {
                        return None;
                    }
                }
                Step::FastLoopBind { var, .. } | Step::FastLoopStore { var, .. } => {
                    if !matches!(var, FastLoopVar::Slot(_)) {
                        return None;
                    }
                }
                Step::FastLoopHead {
                    var,
                    op,
                    limit,
                    body_start,
                    after,
                    ..
                } => {
                    if !matches!(var, FastLoopVar::Slot(_) | FastLoopVar::Counter) {
                        return None;
                    }
                    if !matches!(
                        op,
                        BinaryOp::LessThan
                            | BinaryOp::LessEqual
                            | BinaryOp::GreaterThan
                            | BinaryOp::GreaterEqual
                    ) {
                        return None;
                    }
                    if !matches!(limit, RelLimit::Imm(_) | RelLimit::Slot(_)) {
                        return None;
                    }
                    if *body_start > steps || *after > steps {
                        return None;
                    }
                }
                Step::BuilderBind { .. } | Step::BuilderStore { .. } => {}
                Step::RunRegBody { ops } => {
                    for (op_index, op) in ops.iter().enumerate() {
                        if !leaf_op_supported(op) {
                            return None;
                        }
                        match op {
                            // Backward/self register jumps would bypass the
                            // loop-header GC safepoint (probes sit only at
                            // `Step` labels in T3a-2).
                            LeafOp::Jump(target) | LeafOp::JumpIfFalsy(target)
                                if *target <= op_index || *target > ops.len() =>
                            {
                                return None;
                            }
                            _ => {}
                        }
                    }
                }
                _ => return None,
            }
        }
        Some(())
    }

    #[derive(Clone, Copy)]
    enum Operand {
        Mem { base: Reg, disp: i32 },
        Imm(u64),
    }

    #[derive(Clone, Copy)]
    enum Arg {
        Imm(u64),
        Reg(Reg),
        Mem(Reg, i32),
    }

    impl Arg {
        fn from_operand(operand: Operand) -> Self {
            match operand {
                Operand::Mem { base, disp } => Arg::Mem(base, disp),
                Operand::Imm(bits) => Arg::Imm(bits),
            }
        }
    }

    #[derive(Clone, Copy)]
    enum FloatCmp {
        Equal,
        NotEqual,
        LessThan,
        LessEqual,
        GreaterThan,
        GreaterEqual,
        Unordered,
    }

    #[derive(Clone, Copy)]
    enum ArithFast {
        Add,
        Sub,
        Mul,
        Div,
    }

    #[derive(Clone, Copy)]
    enum FastBinary {
        Arith(ArithFast),
        Compare(FloatCmp),
    }

    fn fast_binary(op: BinaryOp) -> Option<FastBinary> {
        use BinaryOp::*;
        Some(match op {
            Add => FastBinary::Arith(ArithFast::Add),
            Sub => FastBinary::Arith(ArithFast::Sub),
            Mul => FastBinary::Arith(ArithFast::Mul),
            Div => FastBinary::Arith(ArithFast::Div),
            LessThan => FastBinary::Compare(FloatCmp::LessThan),
            LessEqual => FastBinary::Compare(FloatCmp::LessEqual),
            GreaterThan => FastBinary::Compare(FloatCmp::GreaterThan),
            GreaterEqual => FastBinary::Compare(FloatCmp::GreaterEqual),
            Equal | StrictEqual => FastBinary::Compare(FloatCmp::Equal),
            NotEqual | StrictNotEqual => FastBinary::Compare(FloatCmp::NotEqual),
            _ => return None,
        })
    }

    fn rel_fcmp(op: BinaryOp) -> Option<FloatCmp> {
        match op {
            BinaryOp::LessThan => Some(FloatCmp::LessThan),
            BinaryOp::LessEqual => Some(FloatCmp::LessEqual),
            BinaryOp::GreaterThan => Some(FloatCmp::GreaterThan),
            BinaryOp::GreaterEqual => Some(FloatCmp::GreaterEqual),
            _ => None,
        }
    }

    struct Emitter<'a> {
        asm: Assembler,
        helpers: &'a JitHelpers,
        body: &'a CompiledBody,
        step_labels: Vec<Label>,
        error_label: Label,
        uses_error: bool,
        builder_unwind: Option<u64>,
        counter_off: i32,
        undef_bits: u64,
        null_bits: u64,
        false_bits: u64,
        true_bits: u64,
        uninit_bits: u64,
        canon_nan_bits: u64,
    }

    impl<'a> Emitter<'a> {
        fn is_windows() -> bool {
            cfg!(target_os = "windows")
        }

        fn shadow_space() -> i32 {
            if Self::is_windows() { 32 } else { 0 }
        }

        fn stack_arg_offset() -> i32 {
            Self::shadow_space()
        }

        fn locals_base() -> i32 {
            Self::shadow_space() + if Self::is_windows() { 8 } else { 0 }
        }

        fn counter_slot() -> i32 {
            Self::locals_base()
        }

        fn num_slot() -> i32 {
            Self::locals_base() + 8
        }

        fn tmp0_slot() -> i32 {
            Self::locals_base() + 16
        }

        fn tmp1_slot() -> i32 {
            Self::locals_base() + 24
        }

        fn stack_sub() -> i32 {
            Self::shadow_space() + 40
        }

        fn slot_is_lexical(&self, slot: usize) -> bool {
            self.body
                .scope
                .as_ref()
                .and_then(|scope| scope.tdz_store.get(slot).copied())
                .unwrap_or(false)
        }

        fn step_label(&self, target: usize) -> Option<Label> {
            self.step_labels.get(target).copied()
        }

        fn scratch_disp(&self, index: usize) -> Option<i32> {
            slot_disp(self.body.max_stack.checked_add(index)?)
        }

        fn store_scratch(&mut self, index: usize, reg: Reg) -> Option<()> {
            let disp = self.scratch_disp(index)?;
            self.asm.mov_mem_r64(Reg::R13, disp, reg);
            Some(())
        }

        fn load_scratch(&mut self, dst: Reg, index: usize) -> Option<()> {
            let disp = self.scratch_disp(index)?;
            self.asm.mov_r64_mem(dst, Reg::R13, disp);
            Some(())
        }

        fn emit_prologue(&mut self) {
            self.asm.push_r64(Reg::R12);
            self.asm.push_r64(Reg::R13);
            self.asm.push_r64(Reg::R14);
            self.asm.push_r64(Reg::R15);
            self.asm.sub_r64_imm32(Reg::Rsp, Self::stack_sub());
            let (frame_arg, stack_arg, ctx_arg) = if Self::is_windows() {
                (Reg::Rcx, Reg::Rdx, Reg::R8)
            } else {
                (Reg::Rdi, Reg::Rsi, Reg::Rdx)
            };
            self.asm.mov_r64_r64(Reg::R12, frame_arg);
            self.asm.mov_r64_r64(Reg::R13, stack_arg);
            self.asm.mov_r64_r64(Reg::R14, ctx_arg);
            self.asm.mov_r64_r64(Reg::R15, Reg::R13);
            self.asm.xor_r32_self(Reg::Rax);
            self.asm.mov_mem_r64(Reg::Rsp, self.counter_off, Reg::Rax);
            self.asm.mov_mem_r64(Reg::Rsp, Self::num_slot(), Reg::Rax);
        }

        fn emit_return(&mut self) {
            self.asm.add_r64_imm32(Reg::Rsp, Self::stack_sub());
            self.asm.pop_r64(Reg::R15);
            self.asm.pop_r64(Reg::R14);
            self.asm.pop_r64(Reg::R13);
            self.asm.pop_r64(Reg::R12);
            self.asm.ret();
        }

        fn push_reg(&mut self, reg: Reg) {
            self.asm.mov_mem_r64(Reg::R15, 0, reg);
            self.asm.add_r64_imm32(Reg::R15, 8);
        }

        fn load_operand(&mut self, dst: Reg, operand: Operand) {
            match operand {
                Operand::Mem { base, disp } => self.asm.mov_r64_mem(dst, base, disp),
                Operand::Imm(bits) => self.asm.mov_r64_imm64(dst, bits),
            }
        }

        fn abi_arg_reg(index: usize) -> Option<Reg> {
            if Self::is_windows() {
                match index {
                    0 => Some(Reg::Rcx),
                    1 => Some(Reg::Rdx),
                    2 => Some(Reg::R8),
                    3 => Some(Reg::R9),
                    _ => None,
                }
            } else {
                match index {
                    0 => Some(Reg::Rdi),
                    1 => Some(Reg::Rsi),
                    2 => Some(Reg::Rdx),
                    3 => Some(Reg::Rcx),
                    4 => Some(Reg::R8),
                    5 => Some(Reg::R9),
                    _ => None,
                }
            }
        }

        fn ensure_error_path(&mut self) -> Option<u64> {
            if self.builder_unwind.is_none() {
                self.builder_unwind = Some(self.helpers.get(Helper::BuilderUnwind)?);
            }
            self.uses_error = true;
            self.builder_unwind
        }

        fn emit_raw_helper_call(&mut self, addr: u64, args: &[Arg]) -> Option<()> {
            // Store Windows stack arguments first so a source register that
            // an earlier register-argument load overwrites keeps its value.
            if Self::is_windows() {
                for (index, arg) in args.iter().enumerate().skip(4) {
                    if index != 4 {
                        return None;
                    }
                    let source = match *arg {
                        Arg::Imm(value) => {
                            self.asm.mov_r64_imm64(Reg::R11, value);
                            Reg::R11
                        }
                        Arg::Reg(source) => source,
                        Arg::Mem(base, disp) => {
                            self.asm.mov_r64_mem(Reg::R11, base, disp);
                            Reg::R11
                        }
                    };
                    self.asm
                        .mov_mem_r64(Reg::Rsp, Self::stack_arg_offset(), source);
                }
            }
            for (index, arg) in args.iter().enumerate() {
                let Some(dest) = Self::abi_arg_reg(index) else {
                    if Self::is_windows() && index == 4 {
                        continue;
                    }
                    return None;
                };
                match *arg {
                    Arg::Imm(value) => self.asm.mov_r64_imm64(dest, value),
                    Arg::Reg(source) => self.asm.mov_r64_r64(dest, source),
                    Arg::Mem(base, disp) => self.asm.mov_r64_mem(dest, base, disp),
                }
            }
            self.asm.mov_r64_imm64(Reg::Rax, addr);
            self.asm.call_r64(Reg::Rax);
            Some(())
        }

        /// Call a helper with the pending-error ABI and the leaf-eligibility
        /// epoch bump the per-step tier applies after a disturbing helper.
        fn emit_call_slow(&mut self, helper: Helper, args: &[Arg]) -> Option<()> {
            let addr = self.helpers.get(helper)?;
            self.ensure_error_path()?;
            self.emit_raw_helper_call(addr, args)?;
            let pending_off = offset_i32(std::mem::offset_of!(JitCallContext, pending))?;
            self.asm.movzx_r32_byte_mem(Reg::Rcx, Reg::R14, pending_off);
            self.asm.test_r64_r64(Reg::Rcx, Reg::Rcx);
            self.asm.jcc(Cc::NotEqual, self.error_label);
            if helper.disturbs_leaf_eligibility() {
                let epoch_off = offset_i32(std::mem::offset_of!(JitCallContext, leaf_epoch))?;
                self.asm.mov_r32_mem(Reg::Rcx, Reg::R14, epoch_off);
                self.asm.add_r64_imm32(Reg::Rcx, 1);
                self.asm.mov_mem_r32(Reg::R14, epoch_off, Reg::Rcx);
            }
            Some(())
        }

        fn is_number(&mut self, src: Reg, out: Reg) {
            debug_assert!(src != out);
            self.asm.xor_r32_self(out);
            self.asm.mov_r64_imm64(Reg::R10, crux::TAG_MASK);
            self.asm.mov_r64_r64(Reg::R11, src);
            self.asm.and_r64_r64(Reg::R11, Reg::R10);
            self.asm.mov_r64_imm64(Reg::R10, crux::TAG_PREFIX);
            self.asm.cmp_r64_r64(Reg::R11, Reg::R10);
            self.asm.setcc_r8(Cc::NotEqual, out);
        }

        fn canon(&mut self, src: Reg, out: Reg) {
            self.asm.mov_r64_imm64(Reg::R10, crux::TAG_MASK);
            self.asm.mov_r64_r64(Reg::R11, src);
            self.asm.and_r64_r64(Reg::R11, Reg::R10);
            self.asm.mov_r64_imm64(Reg::R10, crux::TAG_PREFIX);
            self.asm.cmp_r64_r64(Reg::R11, Reg::R10);
            self.asm.mov_r64_r64(out, src);
            self.asm.mov_r64_imm64(Reg::R10, self.canon_nan_bits);
            self.asm.cmovcc_r64(Cc::Equal, out, Reg::R10);
        }

        fn eq_imm64(&mut self, src: Reg, imm: u64) {
            self.asm.xor_r32_self(Reg::Rax);
            self.asm.mov_r64_imm64(Reg::R10, imm);
            self.asm.cmp_r64_r64(src, Reg::R10);
            self.asm.setcc_r8(Cc::Equal, Reg::Rax);
        }

        /// Emit an ordered scalar-double compare into `rax` (0/1), clobbering
        /// `rax`, `rdx` and flags.
        fn fcmp(&mut self, cc: FloatCmp, a: u8, b: u8) {
            self.asm.xor_r32_self(Reg::Rax);
            self.asm.xor_r32_self(Reg::Rdx);
            self.asm.ucomisd(a, b);
            match cc {
                FloatCmp::Equal | FloatCmp::NotEqual => {
                    self.asm.setcc_r8(Cc::Equal, Reg::Rax);
                    self.asm.setcc_r8(Cc::NotParity, Reg::Rdx);
                    self.asm.and_r64_r64(Reg::Rax, Reg::Rdx);
                    if matches!(cc, FloatCmp::NotEqual) {
                        self.asm.xor_r64_imm32(Reg::Rax, 1);
                    }
                }
                FloatCmp::LessThan | FloatCmp::LessEqual => {
                    let flag = if matches!(cc, FloatCmp::LessThan) {
                        Cc::Below
                    } else {
                        Cc::BelowEqual
                    };
                    self.asm.setcc_r8(flag, Reg::Rax);
                    self.asm.setcc_r8(Cc::NotParity, Reg::Rdx);
                    self.asm.and_r64_r64(Reg::Rax, Reg::Rdx);
                }
                FloatCmp::GreaterThan => self.asm.setcc_r8(Cc::Above, Reg::Rax),
                FloatCmp::GreaterEqual => self.asm.setcc_r8(Cc::AboveEqual, Reg::Rax),
                FloatCmp::Unordered => self.asm.setcc_r8(Cc::Parity, Reg::Rax),
            }
        }

        /// JS `ToBoolean` falsiness (1 = falsy) into `rax`, mirroring
        /// `Lowerer::emit_truthiness`.
        fn emit_truthiness(&mut self, src: Operand) -> Option<()> {
            self.load_operand(Reg::R8, src);
            self.is_number(Reg::R8, Reg::Rcx);
            self.asm.movq_xmm_r64(0, Reg::R8);
            self.asm.pxor(1, 1);
            self.fcmp(FloatCmp::Unordered, 0, 0);
            self.asm.mov_r64_r64(Reg::R9, Reg::Rax);
            self.fcmp(FloatCmp::Equal, 0, 1);
            self.asm.or_r64_r64(Reg::Rax, Reg::R9);
            self.asm.mov_r64_r64(Reg::R11, Reg::Rax);
            self.asm.xor_r32_self(Reg::R9);
            for bits in [self.false_bits, self.null_bits, self.undef_bits] {
                self.eq_imm64(Reg::R8, bits);
                self.asm.or_r64_r64(Reg::R9, Reg::Rax);
            }
            self.eq_imm64(Reg::R8, self.true_bits);
            self.asm.mov_r64_r64(Reg::R10, Reg::Rax);
            self.asm.or_r64_r64(Reg::R10, Reg::R9);
            self.asm.mov_r64_r64(Reg::Rax, Reg::R9);
            self.asm.test_r64_r64(Reg::Rcx, Reg::Rcx);
            self.asm.cmovcc_r64(Cc::NotEqual, Reg::Rax, Reg::R11);
            self.asm.mov_r64_r64(Reg::Rdx, Reg::Rcx);
            self.asm.xor_r64_imm32(Reg::Rdx, 1);
            self.asm.xor_r64_imm32(Reg::R10, 1);
            self.asm.and_r64_r64(Reg::Rdx, Reg::R10);
            self.asm.test_r64_r64(Reg::Rdx, Reg::Rdx);
            let merge = self.asm.new_label();
            self.asm.jcc(Cc::Equal, merge);
            let src_arg = Arg::from_operand(src);
            self.emit_call_slow(Helper::ToBooleanSlow, &[Arg::Reg(Reg::R14), src_arg])?;
            self.asm.xor_r32_self(Reg::Rcx);
            self.asm.test_r64_r64(Reg::Rax, Reg::Rax);
            self.asm.setcc_r8(Cc::Equal, Reg::Rcx);
            self.asm.mov_r64_r64(Reg::Rax, Reg::Rcx);
            self.asm.bind(merge);
            Some(())
        }

        /// `null`-or-`undefined` test into `rax` (1 when nullish).
        fn emit_nullish(&mut self, src: Operand) -> Option<()> {
            self.load_operand(Reg::R8, src);
            self.eq_imm64(Reg::R8, self.null_bits);
            self.asm.mov_r64_r64(Reg::R9, Reg::Rax);
            self.eq_imm64(Reg::R8, self.undef_bits);
            self.asm.or_r64_r64(Reg::Rax, Reg::R9);
            Some(())
        }

        fn emit_tdz_check(&mut self, value: Reg) -> Option<()> {
            self.asm.mov_r64_imm64(Reg::R10, self.uninit_bits);
            self.asm.cmp_r64_r64(value, Reg::R10);
            let cont = self.asm.new_label();
            self.asm.jcc(Cc::NotEqual, cont);
            self.emit_call_slow(Helper::TdzError, &[Arg::Reg(Reg::R14)])?;
            self.asm.ud2();
            self.asm.bind(cont);
            Some(())
        }

        /// Emit the compiled GC safe point: the heap's allocation counter
        /// (pacing collections exactly like the interpreter's back edge) or
        /// the per-run termination ticker underflow polls `GcSafepoint`.
        fn emit_gc_probe(&mut self) -> Option<()> {
            let alloc_off = offset_i32(std::mem::offset_of!(JitCallContext, alloc_count))?;
            let ticks_off = offset_i32(std::mem::offset_of!(JitCallContext, gc_ticks))?;
            self.asm.mov_r64_mem(Reg::R8, Reg::R14, alloc_off);
            self.asm.mov_r64_mem(Reg::R8, Reg::R8, 0);
            self.asm.mov_r64_imm64(Reg::R10, crux::heap::ALLOC_BUDGET);
            self.asm.cmp_r64_r64(Reg::R8, Reg::R10);
            self.asm.xor_r32_self(Reg::R11);
            self.asm.setcc_r8(Cc::AboveEqual, Reg::R11);
            self.asm.mov_r64_mem(Reg::R8, Reg::R14, ticks_off);
            self.asm.sub_r64_imm32(Reg::R8, 1);
            self.asm.mov_mem_r64(Reg::R14, ticks_off, Reg::R8);
            self.asm.xor_r32_self(Reg::R9);
            self.asm.test_r64_r64(Reg::R8, Reg::R8);
            self.asm.setcc_r8(Cc::Equal, Reg::R9);
            self.asm.or_r64_r64(Reg::R11, Reg::R9);
            self.asm.test_r64_r64(Reg::R11, Reg::R11);
            let cont = self.asm.new_label();
            self.asm.jcc(Cc::Equal, cont);
            self.asm
                .mov_r64_imm64(Reg::R10, runtime::jit::JIT_GC_PROBE_INTERVAL);
            self.asm.mov_mem_r64(Reg::R14, ticks_off, Reg::R10);
            self.emit_call_slow(Helper::GcSafepoint, &[Arg::Reg(Reg::R14)])?;
            self.asm.bind(cont);
            Some(())
        }

        fn emit_binary(&mut self, op: BinaryOp, lhs: Operand, rhs: Operand) -> Option<()> {
            let Some(fast) = fast_binary(op) else {
                return self.emit_call_slow(
                    Helper::BinarySlow,
                    &[
                        Arg::Reg(Reg::R14),
                        Arg::Imm(op as u64),
                        Arg::from_operand(lhs),
                        Arg::from_operand(rhs),
                    ],
                );
            };
            self.load_operand(Reg::R8, lhs);
            self.load_operand(Reg::R9, rhs);
            self.is_number(Reg::R8, Reg::Rcx);
            self.is_number(Reg::R9, Reg::Rdx);
            self.asm.and_r64_r64(Reg::Rcx, Reg::Rdx);
            self.asm.movq_xmm_r64(0, Reg::R8);
            self.asm.movq_xmm_r64(1, Reg::R9);
            match fast {
                FastBinary::Arith(arith) => {
                    match arith {
                        ArithFast::Add => self.asm.addsd(0, 1),
                        ArithFast::Sub => self.asm.subsd(0, 1),
                        ArithFast::Mul => self.asm.mulsd(0, 1),
                        ArithFast::Div => self.asm.divsd(0, 1),
                    }
                    self.asm.movq_r64_xmm(Reg::Rax, 0);
                    self.canon(Reg::Rax, Reg::Rax);
                }
                FastBinary::Compare(cc) => {
                    self.fcmp(cc, 0, 1);
                    self.asm.mov_r64_r64(Reg::Rdx, Reg::Rax);
                    self.asm.mov_r64_imm64(Reg::Rax, self.false_bits);
                    self.asm.mov_r64_imm64(Reg::R10, self.true_bits);
                    self.asm.test_r64_r64(Reg::Rdx, Reg::Rdx);
                    self.asm.cmovcc_r64(Cc::NotEqual, Reg::Rax, Reg::R10);
                }
            }
            let merge = self.asm.new_label();
            self.asm.test_r64_r64(Reg::Rcx, Reg::Rcx);
            self.asm.jcc(Cc::NotEqual, merge);
            self.emit_call_slow(
                Helper::BinarySlow,
                &[
                    Arg::Reg(Reg::R14),
                    Arg::Imm(op as u64),
                    Arg::from_operand(lhs),
                    Arg::from_operand(rhs),
                ],
            )?;
            self.asm.bind(merge);
            Some(())
        }

        /// Relational test into `rax` (0/1) with the inline both-number fast
        /// path and `RelationalSlow` fallback.
        fn emit_rel_test2(&mut self, op: BinaryOp, lhs: Operand, rhs: Operand) -> Option<()> {
            let cc = rel_fcmp(op)?;
            self.load_operand(Reg::R8, lhs);
            self.load_operand(Reg::R9, rhs);
            self.is_number(Reg::R8, Reg::Rcx);
            self.is_number(Reg::R9, Reg::Rdx);
            self.asm.and_r64_r64(Reg::Rcx, Reg::Rdx);
            self.asm.movq_xmm_r64(0, Reg::R8);
            self.asm.movq_xmm_r64(1, Reg::R9);
            self.fcmp(cc, 0, 1);
            let merge = self.asm.new_label();
            self.asm.test_r64_r64(Reg::Rcx, Reg::Rcx);
            self.asm.jcc(Cc::NotEqual, merge);
            self.emit_call_slow(
                Helper::RelationalSlow,
                &[
                    Arg::Reg(Reg::R14),
                    Arg::Imm(op as u64),
                    Arg::from_operand(lhs),
                    Arg::from_operand(rhs),
                ],
            )?;
            self.asm.bind(merge);
            Some(())
        }

        fn emit_update(
            &mut self,
            slot: usize,
            op: UpdateOp,
            tdz: bool,
            prefix: bool,
            push_result: bool,
        ) -> Option<()> {
            let disp = slot_disp(slot)?;
            self.asm.mov_r64_mem(Reg::R8, Reg::R12, disp);
            if tdz {
                self.emit_tdz_check(Reg::R8)?;
            }
            self.is_number(Reg::R8, Reg::Rcx);
            self.asm.movq_xmm_r64(0, Reg::R8);
            let delta = if matches!(op, UpdateOp::Increment) {
                1.0f64
            } else {
                -1.0f64
            };
            self.asm.mov_r64_imm64(Reg::R10, delta.to_bits());
            self.asm.movq_xmm_r64(1, Reg::R10);
            self.asm.addsd(0, 1);
            self.asm.movq_r64_xmm(Reg::Rax, 0);
            self.canon(Reg::Rax, Reg::Rax);
            let postfix = push_result && !prefix;
            if postfix {
                // A Number's raw bits are its own ToNumeric value; the slow
                // helper overwrites this push slot with ToNumeric(old).
                self.asm.mov_mem_r64(Reg::R15, 0, Reg::R8);
            }
            let merge = self.asm.new_label();
            self.asm.test_r64_r64(Reg::Rcx, Reg::Rcx);
            self.asm.jcc(Cc::NotEqual, merge);
            if postfix {
                self.emit_call_slow(
                    Helper::UpdateValueSlowWithOld,
                    &[
                        Arg::Reg(Reg::R14),
                        Arg::Imm(op as u64),
                        Arg::Mem(Reg::R12, disp),
                        Arg::Reg(Reg::R15),
                    ],
                )?;
            } else {
                self.emit_call_slow(
                    Helper::UpdateValueSlow,
                    &[
                        Arg::Reg(Reg::R14),
                        Arg::Imm(op as u64),
                        Arg::Mem(Reg::R12, disp),
                    ],
                )?;
            }
            self.asm.bind(merge);
            self.asm.mov_mem_r64(Reg::R12, disp, Reg::Rax);
            if push_result {
                if prefix {
                    self.push_reg(Reg::Rax);
                } else {
                    // The result is already in the push slot ([r15]).
                    self.asm.add_r64_imm32(Reg::R15, 8);
                }
            }
            Some(())
        }

        fn emit_update_acc(&mut self, op: UpdateOp) -> Option<()> {
            let acc_disp = self.scratch_disp(ACC)?;
            self.asm.mov_r64_mem(Reg::R8, Reg::R13, acc_disp);
            self.is_number(Reg::R8, Reg::Rcx);
            self.asm.movq_xmm_r64(0, Reg::R8);
            let delta = if matches!(op, UpdateOp::Increment) {
                1.0f64
            } else {
                -1.0f64
            };
            self.asm.mov_r64_imm64(Reg::R10, delta.to_bits());
            self.asm.movq_xmm_r64(1, Reg::R10);
            self.asm.addsd(0, 1);
            self.asm.movq_r64_xmm(Reg::Rax, 0);
            self.canon(Reg::Rax, Reg::Rax);
            let merge = self.asm.new_label();
            self.asm.test_r64_r64(Reg::Rcx, Reg::Rcx);
            self.asm.jcc(Cc::NotEqual, merge);
            self.emit_call_slow(
                Helper::UpdateValueSlow,
                &[
                    Arg::Reg(Reg::R14),
                    Arg::Imm(op as u64),
                    Arg::Mem(Reg::R13, acc_disp),
                ],
            )?;
            self.asm.bind(merge);
            self.asm.mov_mem_r64(Reg::R13, acc_disp, Reg::Rax);
            Some(())
        }

        /// Read a frame slot, apply postfix `++`/`--`, store the new value,
        /// and leave the yielded `ToNumeric(old)` in the scratch slot.
        fn emit_post_inc_operand(
            &mut self,
            slot: usize,
            op: UpdateOp,
            tdz: bool,
            dest_scratch: usize,
        ) -> Option<()> {
            let disp = slot_disp(slot)?;
            let out_disp = self.scratch_disp(dest_scratch)?;
            self.asm.mov_r64_mem(Reg::R8, Reg::R12, disp);
            if tdz {
                self.emit_tdz_check(Reg::R8)?;
            }
            // The Number fast path yields the raw old bits; the slow helper
            // replaces the slot with ToNumeric(old).
            self.asm.mov_mem_r64(Reg::R13, out_disp, Reg::R8);
            self.is_number(Reg::R8, Reg::Rcx);
            self.asm.movq_xmm_r64(0, Reg::R8);
            let delta = if matches!(op, UpdateOp::Increment) {
                1.0f64
            } else {
                -1.0f64
            };
            self.asm.mov_r64_imm64(Reg::R10, delta.to_bits());
            self.asm.movq_xmm_r64(1, Reg::R10);
            self.asm.addsd(0, 1);
            self.asm.movq_r64_xmm(Reg::Rax, 0);
            self.canon(Reg::Rax, Reg::Rax);
            let merge = self.asm.new_label();
            self.asm.test_r64_r64(Reg::Rcx, Reg::Rcx);
            self.asm.jcc(Cc::NotEqual, merge);
            self.asm.lea_r64_mem(Reg::R10, Reg::R13, out_disp);
            self.emit_call_slow(
                Helper::UpdateValueSlowWithOld,
                &[
                    Arg::Reg(Reg::R14),
                    Arg::Imm(op as u64),
                    Arg::Mem(Reg::R12, disp),
                    Arg::Reg(Reg::R10),
                ],
            )?;
            self.asm.bind(merge);
            self.asm.mov_mem_r64(Reg::R12, disp, Reg::Rax);
            Some(())
        }

        fn load_reg_operand_to_scratch(
            &mut self,
            operand: &RegOperand,
            scratch: usize,
        ) -> Option<()> {
            match operand {
                RegOperand::Acc => {
                    if scratch != ACC {
                        self.load_scratch(Reg::R8, ACC)?;
                        self.store_scratch(scratch, Reg::R8)?;
                    }
                }
                RegOperand::Reg { slot, tdz } => {
                    let disp = slot_disp(*slot)?;
                    self.asm.mov_r64_mem(Reg::R8, Reg::R12, disp);
                    if *tdz {
                        self.emit_tdz_check(Reg::R8)?;
                    }
                    self.store_scratch(scratch, Reg::R8)?;
                }
                RegOperand::Const(value) => {
                    self.asm.mov_r64_imm64(Reg::R8, value.bits());
                    self.store_scratch(scratch, Reg::R8)?;
                }
                RegOperand::Counter => {
                    self.asm.mov_r64_mem(Reg::R8, Reg::Rsp, self.counter_off);
                    self.canon(Reg::R8, Reg::R8);
                    self.store_scratch(scratch, Reg::R8)?;
                }
                RegOperand::PostInc { slot, tdz, op } => {
                    self.emit_post_inc_operand(*slot, *op, *tdz, scratch)?;
                }
                RegOperand::Ctx { depth, index } => {
                    if *depth != 0 {
                        return None;
                    }
                    self.emit_call_slow(
                        Helper::LoadContext,
                        &[Arg::Reg(Reg::R14), Arg::Imm(0), Arg::Imm(*index as u64)],
                    )?;
                    self.store_scratch(scratch, Reg::Rax)?;
                }
                RegOperand::PerIter { index } => {
                    self.emit_call_slow(
                        Helper::LoadPerIter,
                        &[Arg::Reg(Reg::R14), Arg::Imm(0), Arg::Imm(*index as u64)],
                    )?;
                    self.store_scratch(scratch, Reg::Rax)?;
                }
                RegOperand::Spilled => return None,
            }
            Some(())
        }

        fn emit_completion_store(&mut self, value: Reg, is_empty: bool) -> Option<()> {
            let vm_off = offset_i32(std::mem::offset_of!(JitCallContext, vm))?;
            let completion_off = offset_i32(VM_COMPLETION_OFFSET)?;
            let empty_off = offset_i32(VM_COMPLETION_IS_EMPTY_OFFSET)?;
            self.asm.mov_r64_mem(Reg::Rax, Reg::R14, vm_off);
            self.asm.test_r64_r64(Reg::Rax, Reg::Rax);
            let skip = self.asm.new_label();
            self.asm.jcc(Cc::Equal, skip);
            self.asm.mov_mem_r64(Reg::Rax, completion_off, value);
            self.asm
                .mov_mem8_imm8(Reg::Rax, empty_off, u8::from(is_empty));
            self.asm.bind(skip);
            Some(())
        }

        fn emit_rel_jump(
            &mut self,
            slot: usize,
            imm: f64,
            op: BinaryOp,
            target: usize,
        ) -> Option<()> {
            let disp = slot_disp(slot)?;
            let cc = rel_fcmp(op)?;
            self.asm.mov_r64_mem(Reg::R8, Reg::R12, disp);
            if self.slot_is_lexical(slot) {
                self.emit_tdz_check(Reg::R8)?;
            }
            self.is_number(Reg::R8, Reg::Rcx);
            self.asm.movq_xmm_r64(0, Reg::R8);
            self.asm.mov_r64_imm64(Reg::R10, imm.to_bits());
            self.asm.movq_xmm_r64(1, Reg::R10);
            self.fcmp(cc, 0, 1);
            let merge = self.asm.new_label();
            self.asm.test_r64_r64(Reg::Rcx, Reg::Rcx);
            self.asm.jcc(Cc::NotEqual, merge);
            let imm_bits = Value::Number(imm).bits();
            self.emit_call_slow(
                Helper::RelationalSlow,
                &[
                    Arg::Reg(Reg::R14),
                    Arg::Imm(op as u64),
                    Arg::Mem(Reg::R12, disp),
                    Arg::Imm(imm_bits),
                ],
            )?;
            self.asm.bind(merge);
            self.asm.test_r64_r64(Reg::Rax, Reg::Rax);
            self.asm.jcc(Cc::Equal, self.step_label(target)?);
            Some(())
        }

        fn emit_jump_if_rel_limit(
            &mut self,
            op: BinaryOp,
            slot: usize,
            limit: RelLimit,
            target: usize,
        ) -> Option<()> {
            match limit {
                RelLimit::Imm(imm) => return self.emit_rel_jump(slot, imm, op, target),
                RelLimit::Slot(limit_slot) => {
                    let cdisp = slot_disp(slot)?;
                    let ldisp = slot_disp(limit_slot)?;
                    self.asm.mov_r64_mem(Reg::R8, Reg::R12, cdisp);
                    if self.slot_is_lexical(slot) {
                        self.emit_tdz_check(Reg::R8)?;
                    }
                    self.asm.mov_r64_mem(Reg::R9, Reg::R12, ldisp);
                    if self.slot_is_lexical(limit_slot) {
                        self.emit_tdz_check(Reg::R9)?;
                    }
                    self.emit_rel_test2(
                        op,
                        Operand::Mem {
                            base: Reg::R12,
                            disp: cdisp,
                        },
                        Operand::Mem {
                            base: Reg::R12,
                            disp: ldisp,
                        },
                    )?;
                    self.asm.test_r64_r64(Reg::Rax, Reg::Rax);
                    self.asm.jcc(Cc::Equal, self.step_label(target)?);
                }
                RelLimit::Global(_) => return None,
            }
            Some(())
        }

        fn emit_strict_eq_jump(
            &mut self,
            slot: usize,
            imm: f64,
            jump_when_equal: bool,
            target: usize,
        ) -> Option<()> {
            let disp = slot_disp(slot)?;
            self.asm.mov_r64_mem(Reg::R8, Reg::R12, disp);
            if self.slot_is_lexical(slot) {
                self.emit_tdz_check(Reg::R8)?;
            }
            self.is_number(Reg::R8, Reg::Rcx);
            self.asm.movq_xmm_r64(0, Reg::R8);
            self.asm.mov_r64_imm64(Reg::R10, imm.to_bits());
            self.asm.movq_xmm_r64(1, Reg::R10);
            self.fcmp(FloatCmp::Equal, 0, 1);
            self.asm.and_r64_r64(Reg::Rax, Reg::Rcx);
            self.asm.test_r64_r64(Reg::Rax, Reg::Rax);
            let cc = if jump_when_equal {
                Cc::NotEqual
            } else {
                Cc::Equal
            };
            self.asm.jcc(cc, self.step_label(target)?);
            Some(())
        }

        fn emit_counter_add(&mut self, delta_bits: u64) {
            self.asm.mov_r64_mem(Reg::Rax, Reg::Rsp, self.counter_off);
            self.asm.movq_xmm_r64(0, Reg::Rax);
            self.asm.mov_r64_imm64(Reg::R10, delta_bits);
            self.asm.movq_xmm_r64(1, Reg::R10);
            self.asm.addsd(0, 1);
            self.asm.movq_r64_xmm(Reg::Rax, 0);
            self.asm.mov_mem_r64(Reg::Rsp, self.counter_off, Reg::Rax);
        }

        fn emit_fast_loop_bind(&mut self, var: FastLoopVar, num: Option<usize>) -> Option<()> {
            let slot = match var {
                FastLoopVar::Slot(slot) => slot,
                _ => return None,
            };
            let disp = slot_disp(slot)?;
            self.asm.mov_r64_mem(Reg::R8, Reg::R12, disp);
            self.is_number(Reg::R8, Reg::Rcx);
            self.asm.xor_r32_self(Reg::R9);
            self.asm.mov_r64_r64(Reg::Rax, Reg::R8);
            self.asm.test_r64_r64(Reg::Rcx, Reg::Rcx);
            self.asm.cmovcc_r64(Cc::Equal, Reg::Rax, Reg::R9);
            self.asm.mov_mem_r64(Reg::Rsp, self.counter_off, Reg::Rax);
            if let Some(num_slot) = num {
                let ndisp = slot_disp(num_slot)?;
                self.asm.mov_r64_mem(Reg::R8, Reg::R12, ndisp);
                self.is_number(Reg::R8, Reg::Rcx);
                self.asm.xor_r32_self(Reg::R9);
                self.asm.mov_r64_r64(Reg::Rax, Reg::R8);
                self.asm.test_r64_r64(Reg::Rcx, Reg::Rcx);
                self.asm.cmovcc_r64(Cc::Equal, Reg::Rax, Reg::R9);
                self.asm.mov_mem_r64(Reg::Rsp, Self::num_slot(), Reg::Rax);
            }
            Some(())
        }

        fn emit_fast_loop_store(&mut self, var: FastLoopVar, num: Option<usize>) -> Option<()> {
            let slot = match var {
                FastLoopVar::Slot(slot) => slot,
                _ => return None,
            };
            if let Some(num_slot) = num {
                let ndisp = slot_disp(num_slot)?;
                self.asm.mov_r64_mem(Reg::Rax, Reg::Rsp, Self::num_slot());
                self.canon(Reg::Rax, Reg::Rax);
                self.asm.mov_mem_r64(Reg::R12, ndisp, Reg::Rax);
            }
            let disp = slot_disp(slot)?;
            self.asm.mov_r64_mem(Reg::Rax, Reg::Rsp, self.counter_off);
            self.canon(Reg::Rax, Reg::Rax);
            self.asm.mov_mem_r64(Reg::R12, disp, Reg::Rax);
            Some(())
        }

        fn emit_fast_loop_head(
            &mut self,
            var: FastLoopVar,
            op: BinaryOp,
            limit: RelLimit,
            inc: UpdateOp,
            body_start: usize,
            after: usize,
        ) -> Option<()> {
            let body_label = self.step_label(body_start)?;
            let after_label = self.step_label(after)?;
            let cc = rel_fcmp(op)?;
            let delta = if matches!(inc, UpdateOp::Increment) {
                1.0f64
            } else {
                -1.0f64
            };
            match var {
                FastLoopVar::Counter => {
                    self.asm.mov_r64_mem(Reg::Rax, Reg::Rsp, self.counter_off);
                    self.asm.movq_xmm_r64(0, Reg::Rax);
                    self.asm.mov_r64_imm64(Reg::R10, delta.to_bits());
                    self.asm.movq_xmm_r64(1, Reg::R10);
                    self.asm.addsd(0, 1);
                    self.asm.movq_r64_xmm(Reg::Rax, 0);
                    self.asm.mov_mem_r64(Reg::Rsp, self.counter_off, Reg::Rax);
                    match limit {
                        RelLimit::Imm(imm) => {
                            self.asm.movq_xmm_r64(0, Reg::Rax);
                            self.asm.mov_r64_imm64(Reg::R10, imm.to_bits());
                            self.asm.movq_xmm_r64(1, Reg::R10);
                            self.fcmp(cc, 0, 1);
                            self.asm.test_r64_r64(Reg::Rax, Reg::Rax);
                            self.asm.jcc(Cc::NotEqual, body_label);
                            self.asm.jmp(after_label);
                        }
                        RelLimit::Slot(limit_slot) => {
                            let ldisp = slot_disp(limit_slot)?;
                            // Canonical counter bits for the slow helper.
                            self.asm.mov_r64_mem(Reg::R8, Reg::Rsp, self.counter_off);
                            self.canon(Reg::R8, Reg::Rax);
                            let spill0 = self.scratch_disp(T1)?;
                            let spill1 = self.scratch_disp(T2)?;
                            self.asm.mov_mem_r64(Reg::R13, spill0, Reg::Rax);
                            // Read the limit (TDZ-checked like the interpreter).
                            self.asm.mov_r64_mem(Reg::R9, Reg::R12, ldisp);
                            if self.slot_is_lexical(limit_slot) {
                                self.emit_tdz_check(Reg::R9)?;
                            }
                            self.asm.mov_mem_r64(Reg::R13, spill1, Reg::R9);
                            self.is_number(Reg::R9, Reg::Rdx);
                            self.asm.mov_mem_r64(Reg::Rsp, Self::tmp1_slot(), Reg::Rdx);
                            // Fast compare of the raw counter f64 vs the limit.
                            self.asm.mov_r64_mem(Reg::R8, Reg::Rsp, self.counter_off);
                            self.asm.movq_xmm_r64(0, Reg::R8);
                            self.asm.mov_r64_mem(Reg::R8, Reg::R13, spill1);
                            self.asm.movq_xmm_r64(1, Reg::R8);
                            self.fcmp(cc, 0, 1);
                            self.asm.mov_mem_r64(Reg::Rsp, Self::tmp0_slot(), Reg::Rax);
                            self.asm.mov_r64_mem(Reg::Rdx, Reg::Rsp, Self::tmp1_slot());
                            self.asm.test_r64_r64(Reg::Rdx, Reg::Rdx);
                            let slow = self.asm.new_label();
                            let merge = self.asm.new_label();
                            self.asm.jcc(Cc::Equal, slow);
                            self.asm.jmp(merge);
                            self.asm.bind(slow);
                            self.emit_call_slow(
                                Helper::RelationalSlow,
                                &[
                                    Arg::Reg(Reg::R14),
                                    Arg::Imm(op as u64),
                                    Arg::Mem(Reg::R13, spill0),
                                    Arg::Mem(Reg::R13, spill1),
                                ],
                            )?;
                            self.asm.mov_mem_r64(Reg::Rsp, Self::tmp0_slot(), Reg::Rax);
                            self.asm.bind(merge);
                            self.asm.mov_r64_mem(Reg::Rax, Reg::Rsp, Self::tmp0_slot());
                            self.asm.test_r64_r64(Reg::Rax, Reg::Rax);
                            self.asm.jcc(Cc::NotEqual, body_label);
                            self.asm.jmp(after_label);
                        }
                        RelLimit::Global(_) => return None,
                    }
                }
                FastLoopVar::Slot(slot) => {
                    let disp = slot_disp(slot)?;
                    let spill0 = self.scratch_disp(T1)?;
                    let spill1 = self.scratch_disp(T2)?;
                    // Load the old value and check its TDZ marker.
                    self.asm.mov_r64_mem(Reg::R8, Reg::R12, disp);
                    if self.slot_is_lexical(slot) {
                        self.emit_tdz_check(Reg::R8)?;
                    }
                    // Pre-seed spill0 with a valid Value in case the slow path
                    // runs; the fast path overwrites it with the new Number.
                    self.asm.mov_mem_r64(Reg::R13, spill0, Reg::R8);
                    self.is_number(Reg::R8, Reg::Rcx);
                    // Fast new value.
                    self.asm.movq_xmm_r64(0, Reg::R8);
                    self.asm.mov_r64_imm64(Reg::R10, delta.to_bits());
                    self.asm.movq_xmm_r64(1, Reg::R10);
                    self.asm.addsd(0, 1);
                    self.asm.movq_r64_xmm(Reg::Rax, 0);
                    self.canon(Reg::Rax, Reg::Rax);
                    let slow = self.asm.new_label();
                    let merge = self.asm.new_label();
                    self.asm.test_r64_r64(Reg::Rcx, Reg::Rcx);
                    self.asm.jcc(Cc::Equal, slow);
                    // Fast block: new value, limit, test.
                    self.asm.mov_mem_r64(Reg::R13, spill0, Reg::Rax);
                    match limit {
                        RelLimit::Imm(imm) => {
                            self.asm.mov_r64_imm64(Reg::R10, Value::Number(imm).bits());
                            self.asm.mov_mem_r64(Reg::R13, spill1, Reg::R10);
                            self.asm.mov_r64_imm64(Reg::Rdx, 1);
                        }
                        RelLimit::Slot(limit_slot) => {
                            if limit_slot == slot {
                                // The interpreter stores the incremented counter
                                // before re-reading the slot as the limit.
                                self.asm.mov_r64_mem(Reg::R9, Reg::R13, spill0);
                                self.asm.mov_mem_r64(Reg::R13, spill1, Reg::R9);
                                self.asm.mov_r64_imm64(Reg::Rdx, 1);
                            } else {
                                let ldisp = slot_disp(limit_slot)?;
                                self.asm.mov_r64_mem(Reg::R9, Reg::R12, ldisp);
                                if self.slot_is_lexical(limit_slot) {
                                    self.emit_tdz_check(Reg::R9)?;
                                }
                                self.asm.mov_mem_r64(Reg::R13, spill1, Reg::R9);
                                self.is_number(Reg::R9, Reg::Rdx);
                            }
                        }
                        RelLimit::Global(_) => return None,
                    }
                    self.asm.and_r64_r64(Reg::Rcx, Reg::Rdx);
                    self.asm.mov_mem_r64(Reg::Rsp, Self::tmp1_slot(), Reg::Rcx);
                    // Compare the new Number with the limit.
                    self.asm.mov_r64_mem(Reg::R8, Reg::R13, spill0);
                    self.asm.movq_xmm_r64(0, Reg::R8);
                    self.asm.mov_r64_mem(Reg::R8, Reg::R13, spill1);
                    self.asm.movq_xmm_r64(1, Reg::R8);
                    self.fcmp(cc, 0, 1);
                    self.asm.mov_mem_r64(Reg::Rsp, Self::tmp0_slot(), Reg::Rax);
                    self.asm.mov_r64_mem(Reg::Rdx, Reg::Rsp, Self::tmp1_slot());
                    self.asm.test_r64_r64(Reg::Rdx, Reg::Rdx);
                    self.asm.jcc(Cc::Equal, slow);
                    self.asm.jmp(merge);
                    // Slow block: general update, then the limit is read (the
                    // interpreter reads the limit after the increment).
                    self.asm.bind(slow);
                    self.emit_call_slow(
                        Helper::UpdateValueSlow,
                        &[
                            Arg::Reg(Reg::R14),
                            Arg::Imm(inc as u64),
                            Arg::Mem(Reg::R12, disp),
                        ],
                    )?;
                    self.asm.mov_mem_r64(Reg::R13, spill0, Reg::Rax);
                    match limit {
                        RelLimit::Imm(imm) => {
                            self.asm.mov_r64_imm64(Reg::R10, Value::Number(imm).bits());
                            self.asm.mov_mem_r64(Reg::R13, spill1, Reg::R10);
                        }
                        RelLimit::Slot(limit_slot) => {
                            if limit_slot == slot {
                                self.asm.mov_r64_mem(Reg::R9, Reg::R13, spill0);
                                self.asm.mov_mem_r64(Reg::R13, spill1, Reg::R9);
                            } else {
                                let ldisp = slot_disp(limit_slot)?;
                                self.asm.mov_r64_mem(Reg::R9, Reg::R12, ldisp);
                                if self.slot_is_lexical(limit_slot) {
                                    self.emit_tdz_check(Reg::R9)?;
                                }
                                self.asm.mov_mem_r64(Reg::R13, spill1, Reg::R9);
                            }
                        }
                        RelLimit::Global(_) => return None,
                    }
                    self.emit_call_slow(
                        Helper::RelationalSlow,
                        &[
                            Arg::Reg(Reg::R14),
                            Arg::Imm(op as u64),
                            Arg::Mem(Reg::R13, spill0),
                            Arg::Mem(Reg::R13, spill1),
                        ],
                    )?;
                    self.asm.mov_mem_r64(Reg::Rsp, Self::tmp0_slot(), Reg::Rax);
                    self.asm.bind(merge);
                    // Store the new value and take the branch.
                    self.asm.mov_r64_mem(Reg::Rax, Reg::R13, spill0);
                    self.asm.mov_mem_r64(Reg::R12, disp, Reg::Rax);
                    self.asm.mov_r64_mem(Reg::Rax, Reg::Rsp, Self::tmp0_slot());
                    self.asm.test_r64_r64(Reg::Rax, Reg::Rax);
                    self.asm.jcc(Cc::NotEqual, body_label);
                    self.asm.jmp(after_label);
                }
                FastLoopVar::Global(_) => return None,
            }
            Some(())
        }

        fn emit_arith_xmm(&mut self, op: BinaryOp, dst: u8, rhs: u8) -> Option<()> {
            match op {
                BinaryOp::Add => self.asm.addsd(dst, rhs),
                BinaryOp::Sub => self.asm.subsd(dst, rhs),
                BinaryOp::Mul => self.asm.mulsd(dst, rhs),
                BinaryOp::Div => self.asm.divsd(dst, rhs),
                _ => return None,
            }
            Some(())
        }

        fn emit_bin_store_num(&mut self, op: BinaryOp, slot: usize, rhs: NumRhs) -> Option<()> {
            let acc_disp = self.scratch_disp(ACC)?;
            let _ = slot;
            self.asm.mov_r64_mem(Reg::R8, Reg::Rsp, Self::num_slot());
            self.asm.movq_xmm_r64(0, Reg::R8);
            let load_f64_bits = |asm: &mut Assembler, reg: Reg, imm: f64| {
                asm.mov_r64_imm64(reg, imm.to_bits());
            };
            match rhs {
                NumRhs::Acc => {
                    self.asm.mov_r64_mem(Reg::R8, Reg::R13, acc_disp);
                    self.asm.movq_xmm_r64(1, Reg::R8);
                }
                NumRhs::Imm(imm) => {
                    load_f64_bits(&mut self.asm, Reg::R8, imm);
                    self.asm.movq_xmm_r64(1, Reg::R8);
                }
                NumRhs::Counter => {
                    self.asm.mov_r64_mem(Reg::R8, Reg::Rsp, self.counter_off);
                    self.asm.movq_xmm_r64(1, Reg::R8);
                }
                NumRhs::CounterImm { op: inner, imm } => {
                    self.asm.mov_r64_mem(Reg::R8, Reg::Rsp, self.counter_off);
                    self.asm.movq_xmm_r64(1, Reg::R8);
                    load_f64_bits(&mut self.asm, Reg::R8, imm);
                    self.asm.movq_xmm_r64(2, Reg::R8);
                    self.emit_arith_xmm(inner, 1, 2)?;
                }
                NumRhs::CounterImm2 {
                    op1,
                    imm1,
                    op2,
                    imm2,
                } => {
                    self.asm.mov_r64_mem(Reg::R8, Reg::Rsp, self.counter_off);
                    self.asm.movq_xmm_r64(1, Reg::R8);
                    load_f64_bits(&mut self.asm, Reg::R8, imm1);
                    self.asm.movq_xmm_r64(2, Reg::R8);
                    self.emit_arith_xmm(op1, 1, 2)?;
                    load_f64_bits(&mut self.asm, Reg::R8, imm2);
                    self.asm.movq_xmm_r64(2, Reg::R8);
                    self.emit_arith_xmm(op2, 1, 2)?;
                }
                NumRhs::Slot(slot) => {
                    let disp = slot_disp(slot)?;
                    self.asm.mov_r64_mem(Reg::R8, Reg::R12, disp);
                    self.asm.movq_xmm_r64(1, Reg::R8);
                }
            }
            self.emit_arith_xmm(op, 0, 1)?;
            self.asm.movq_r64_xmm(Reg::Rax, 0);
            self.asm.mov_mem_r64(Reg::Rsp, Self::num_slot(), Reg::Rax);
            self.canon(Reg::Rax, Reg::Rax);
            self.asm.mov_mem_r64(Reg::R13, acc_disp, Reg::Rax);
            Some(())
        }

        fn load_num_i32(&mut self, dst: Reg) -> Option<()> {
            self.asm.mov_r64_mem(dst, Reg::Rsp, Self::num_slot());
            self.asm.movq_xmm_r64(0, dst);
            self.asm.cvttsd2si_r32_xmm(dst, 0);
            Some(())
        }

        fn load_counter_i32(&mut self, dst: Reg) -> Option<()> {
            self.asm.mov_r64_mem(dst, Reg::Rsp, self.counter_off);
            self.asm.movq_xmm_r64(0, dst);
            self.asm.cvttsd2si_r32_xmm(dst, 0);
            Some(())
        }

        fn emit_store_int_result(&mut self, left: Reg, mask: i32) -> Option<()> {
            let acc_disp = self.scratch_disp(ACC)?;
            if mask != -1 {
                self.asm.and_r32_imm32(left, mask);
            }
            self.asm.cvtsi2sd_xmm_r32(0, left);
            self.asm.movq_r64_xmm(Reg::Rax, 0);
            self.asm.mov_mem_r64(Reg::Rsp, Self::num_slot(), Reg::Rax);
            self.canon(Reg::Rax, Reg::Rax);
            self.asm.mov_mem_r64(Reg::R13, acc_disp, Reg::Rax);
            Some(())
        }

        fn emit_wrap_i32(&mut self, op: BinaryOp, dst: Reg, rhs: Reg) -> Option<()> {
            match op {
                BinaryOp::Add => self.asm.add_r32_r32(dst, rhs),
                BinaryOp::Sub => self.asm.sub_r32_r32(dst, rhs),
                BinaryOp::Mul => self.asm.imul_r32_r32(dst, rhs),
                _ => return None,
            }
            Some(())
        }

        fn emit_bin_store_int(&mut self, op: BinaryOp, rhs: IntRhs, mask: i32) -> Option<()> {
            let checked = matches!(rhs, IntRhs::CounterChecked);
            if checked {
                // The counter is not proven integral, so the exact f64 op +
                // ToInt32 (binary_slow(BitOr, 0)) path is the only semantically
                // safe one; it also covers NaN and out-of-range counters.
                self.asm.mov_r64_mem(Reg::Rax, Reg::Rsp, Self::num_slot());
                self.asm.movq_xmm_r64(0, Reg::Rax);
                self.asm.mov_r64_mem(Reg::Rax, Reg::Rsp, self.counter_off);
                self.asm.movq_xmm_r64(1, Reg::Rax);
                self.emit_arith_xmm(op, 0, 1)?;
                self.asm.movq_r64_xmm(Reg::Rax, 0);
                self.canon(Reg::Rax, Reg::Rax);
                self.emit_call_slow(
                    Helper::BinarySlow,
                    &[
                        Arg::Reg(Reg::R14),
                        Arg::Imm(BinaryOp::BitOr as u64),
                        Arg::Reg(Reg::Rax),
                        Arg::Imm(Value::Number(0.0).bits()),
                    ],
                )?;
                self.asm.movq_xmm_r64(0, Reg::Rax);
                self.asm.cvttsd2si_r32_xmm(Reg::R8, 0);
                return self.emit_store_int_result(Reg::R8, mask);
            }
            self.load_num_i32(Reg::R8)?;
            match rhs {
                IntRhs::Imm(i) => {
                    self.asm.mov_r64_imm64(Reg::R9, i as i64 as u64);
                    self.emit_wrap_i32(op, Reg::R8, Reg::R9)?;
                }
                IntRhs::Counter => {
                    self.load_counter_i32(Reg::R9)?;
                    self.emit_wrap_i32(op, Reg::R8, Reg::R9)?;
                }
                IntRhs::CounterBit { op: bit, imm } => {
                    self.load_counter_i32(Reg::R9)?;
                    match bit {
                        BinaryOp::BitAnd => self.asm.and_r32_imm32(Reg::R9, imm),
                        BinaryOp::BitXor => self.asm.xor_r32_imm32(Reg::R9, imm),
                        BinaryOp::BitOr => self.asm.or_r32_imm32(Reg::R9, imm),
                        BinaryOp::LeftShift => {
                            self.asm.mov_r64_imm64(Reg::Rcx, imm as i64 as u64);
                            self.asm.shl_r32_cl(Reg::R9);
                        }
                        BinaryOp::RightShift => {
                            self.asm.mov_r64_imm64(Reg::Rcx, imm as i64 as u64);
                            self.asm.sar_r32_cl(Reg::R9);
                        }
                        BinaryOp::UnsignedRightShift => {
                            self.asm.mov_r64_imm64(Reg::Rcx, imm as i64 as u64);
                            self.asm.shr_r32_cl(Reg::R9);
                        }
                        _ => return None,
                    }
                    self.emit_wrap_i32(op, Reg::R8, Reg::R9)?;
                }
                IntRhs::Acc => {
                    let acc_disp = self.scratch_disp(ACC)?;
                    self.asm.mov_r64_mem(Reg::R9, Reg::R13, acc_disp);
                    self.asm.movq_xmm_r64(0, Reg::R9);
                    self.asm.cvttsd2si_r32_xmm(Reg::R9, 0);
                    self.emit_wrap_i32(op, Reg::R8, Reg::R9)?;
                }
                IntRhs::CounterChecked => unreachable!("handled above"),
            }
            self.emit_store_int_result(Reg::R8, mask)
        }

        fn emit_leaf_op(&mut self, op: &LeafOp, op_labels: &[Label]) -> Option<()> {
            let acc_disp = self.scratch_disp(ACC)?;
            let acc = Operand::Mem {
                base: Reg::R13,
                disp: acc_disp,
            };
            match op {
                LeafOp::LoadReg { slot, tdz } => {
                    let disp = slot_disp(*slot)?;
                    self.asm.mov_r64_mem(Reg::R8, Reg::R12, disp);
                    if *tdz {
                        self.emit_tdz_check(Reg::R8)?;
                    }
                    self.store_scratch(ACC, Reg::R8)?;
                }
                LeafOp::LoadCounter => {
                    self.asm.mov_r64_mem(Reg::R8, Reg::Rsp, self.counter_off);
                    self.canon(Reg::R8, Reg::R8);
                    self.store_scratch(ACC, Reg::R8)?;
                }
                LeafOp::LoadConst(value) => {
                    self.asm.mov_r64_imm64(Reg::R8, value.bits());
                    self.store_scratch(ACC, Reg::R8)?;
                }
                LeafOp::LoadContext { depth, index } => {
                    if *depth != 0 {
                        return None;
                    }
                    self.emit_call_slow(
                        Helper::LoadContext,
                        &[Arg::Reg(Reg::R14), Arg::Imm(0), Arg::Imm(*index as u64)],
                    )?;
                    self.store_scratch(ACC, Reg::Rax)?;
                }
                LeafOp::LoadPerIter { index } => {
                    self.emit_call_slow(
                        Helper::LoadPerIter,
                        &[Arg::Reg(Reg::R14), Arg::Imm(0), Arg::Imm(*index as u64)],
                    )?;
                    self.store_scratch(ACC, Reg::Rax)?;
                }
                LeafOp::BinReg { op, slot, tdz } => {
                    let disp = slot_disp(*slot)?;
                    self.asm.mov_r64_mem(Reg::R8, Reg::R12, disp);
                    if *tdz {
                        self.emit_tdz_check(Reg::R8)?;
                    }
                    self.store_scratch(T0, Reg::R8)?;
                    let t0 = Operand::Mem {
                        base: Reg::R13,
                        disp: self.scratch_disp(T0)?,
                    };
                    self.emit_binary(*op, acc, t0)?;
                    self.store_scratch(ACC, Reg::Rax)?;
                }
                LeafOp::BinContext { op, depth, index } => {
                    if *depth != 0 {
                        return None;
                    }
                    self.emit_call_slow(
                        Helper::LoadContext,
                        &[Arg::Reg(Reg::R14), Arg::Imm(0), Arg::Imm(*index as u64)],
                    )?;
                    self.store_scratch(T0, Reg::Rax)?;
                    let t0 = Operand::Mem {
                        base: Reg::R13,
                        disp: self.scratch_disp(T0)?,
                    };
                    self.emit_binary(*op, acc, t0)?;
                    self.store_scratch(ACC, Reg::Rax)?;
                }
                LeafOp::BinPerIter { op, index } => {
                    self.emit_call_slow(
                        Helper::LoadPerIter,
                        &[Arg::Reg(Reg::R14), Arg::Imm(0), Arg::Imm(*index as u64)],
                    )?;
                    self.store_scratch(T0, Reg::Rax)?;
                    let t0 = Operand::Mem {
                        base: Reg::R13,
                        disp: self.scratch_disp(T0)?,
                    };
                    self.emit_binary(*op, acc, t0)?;
                    self.store_scratch(ACC, Reg::Rax)?;
                }
                LeafOp::BinCtxReg {
                    op,
                    depth,
                    index,
                    slot,
                    tdz,
                } => {
                    if *depth != 0 {
                        return None;
                    }
                    self.emit_call_slow(
                        Helper::LoadContext,
                        &[Arg::Reg(Reg::R14), Arg::Imm(0), Arg::Imm(*index as u64)],
                    )?;
                    self.store_scratch(T0, Reg::Rax)?;
                    let disp = slot_disp(*slot)?;
                    self.asm.mov_r64_mem(Reg::R8, Reg::R12, disp);
                    if *tdz {
                        self.emit_tdz_check(Reg::R8)?;
                    }
                    self.store_scratch(T1, Reg::R8)?;
                    let t0 = Operand::Mem {
                        base: Reg::R13,
                        disp: self.scratch_disp(T0)?,
                    };
                    let t1 = Operand::Mem {
                        base: Reg::R13,
                        disp: self.scratch_disp(T1)?,
                    };
                    self.emit_binary(*op, t0, t1)?;
                    self.store_scratch(ACC, Reg::Rax)?;
                }
                LeafOp::BinImm { op, imm } => {
                    let rhs = Operand::Imm(Value::Number(*imm).bits());
                    self.emit_binary(*op, acc, rhs)?;
                    self.store_scratch(ACC, Reg::Rax)?;
                }
                LeafOp::BinConst { op, value } => {
                    self.emit_binary(*op, acc, Operand::Imm(value.bits()))?;
                    self.store_scratch(ACC, Reg::Rax)?;
                }
                LeafOp::BinImmLocal { op, slot, tdz, imm } => {
                    let disp = slot_disp(*slot)?;
                    self.asm.mov_r64_mem(Reg::R8, Reg::R12, disp);
                    if *tdz {
                        self.emit_tdz_check(Reg::R8)?;
                    }
                    self.store_scratch(T0, Reg::R8)?;
                    let t0 = Operand::Mem {
                        base: Reg::R13,
                        disp: self.scratch_disp(T0)?,
                    };
                    let rhs = Operand::Imm(Value::Number(*imm).bits());
                    self.emit_binary(*op, t0, rhs)?;
                    self.store_scratch(ACC, Reg::Rax)?;
                }
                LeafOp::BinAccPop { op } => {
                    self.emit_binary(
                        *op,
                        Operand::Mem {
                            base: Reg::R15,
                            disp: -8,
                        },
                        acc,
                    )?;
                    self.asm.sub_r64_imm32(Reg::R15, 8);
                    self.store_scratch(ACC, Reg::Rax)?;
                }
                LeafOp::UpdateAcc { op } => self.emit_update_acc(*op)?,
                LeafOp::UpdateReg { slot, tdz, op } => {
                    self.emit_update(*slot, *op, *tdz, false, false)?;
                }
                LeafOp::BinLeftReg { op, slot } => {
                    let disp = slot_disp(*slot)?;
                    self.asm.mov_r64_mem(Reg::R8, Reg::R12, disp);
                    self.store_scratch(T0, Reg::R8)?;
                    let t0 = Operand::Mem {
                        base: Reg::R13,
                        disp: self.scratch_disp(T0)?,
                    };
                    self.emit_binary(*op, t0, acc)?;
                    self.store_scratch(ACC, Reg::Rax)?;
                }
                LeafOp::BinStoreReg { op, slot } => {
                    let disp = slot_disp(*slot)?;
                    self.asm.mov_r64_mem(Reg::R8, Reg::R12, disp);
                    self.store_scratch(T0, Reg::R8)?;
                    let t0 = Operand::Mem {
                        base: Reg::R13,
                        disp: self.scratch_disp(T0)?,
                    };
                    self.emit_binary(*op, t0, acc)?;
                    self.asm.mov_mem_r64(Reg::R12, disp, Reg::Rax);
                    self.store_scratch(ACC, Reg::Rax)?;
                }
                LeafOp::BinStoreNum { op, slot, rhs } => {
                    self.emit_bin_store_num(*op, *slot, *rhs)?;
                }
                LeafOp::BinStoreInt { op, rhs, mask, .. } => {
                    self.emit_bin_store_int(*op, *rhs, *mask)?;
                }
                LeafOp::BinRemConst { divisor } => {
                    let rhs = Operand::Imm(Value::Number(f64::from(*divisor)).bits());
                    self.emit_binary(BinaryOp::Rem, acc, rhs)?;
                    self.store_scratch(ACC, Reg::Rax)?;
                }
                LeafOp::StoreReg { slot, tdz } => {
                    let disp = slot_disp(*slot)?;
                    if *tdz {
                        self.asm.mov_r64_mem(Reg::R9, Reg::R12, disp);
                        self.emit_tdz_check(Reg::R9)?;
                    }
                    self.load_scratch(Reg::R8, ACC)?;
                    self.asm.mov_mem_r64(Reg::R12, disp, Reg::R8);
                }
                LeafOp::GetMemberName { name } => {
                    self.emit_call_slow(
                        Helper::GetMemberName,
                        &[
                            Arg::Reg(Reg::R14),
                            Arg::Mem(Reg::R13, acc_disp),
                            Arg::Imm(*name as u64),
                        ],
                    )?;
                    self.store_scratch(ACC, Reg::Rax)?;
                }
                LeafOp::GetMemberNameLocal {
                    object_slot,
                    tdz,
                    name,
                } => {
                    let disp = slot_disp(*object_slot)?;
                    self.asm.mov_r64_mem(Reg::R8, Reg::R12, disp);
                    if *tdz {
                        self.emit_tdz_check(Reg::R8)?;
                    }
                    self.store_scratch(T0, Reg::R8)?;
                    let t0 = self.scratch_disp(T0)?;
                    self.emit_call_slow(
                        Helper::GetMemberName,
                        &[
                            Arg::Reg(Reg::R14),
                            Arg::Mem(Reg::R13, t0),
                            Arg::Imm(*name as u64),
                        ],
                    )?;
                    self.store_scratch(ACC, Reg::Rax)?;
                }
                LeafOp::GetMemberComputed { key } => {
                    self.load_reg_operand_to_scratch(key, T1)?;
                    let t1 = self.scratch_disp(T1)?;
                    self.emit_call_slow(
                        Helper::GetMemberComputed,
                        &[
                            Arg::Reg(Reg::R14),
                            Arg::Mem(Reg::R13, acc_disp),
                            Arg::Mem(Reg::R13, t1),
                        ],
                    )?;
                    self.store_scratch(ACC, Reg::Rax)?;
                }
                LeafOp::GetMemberComputedLocal {
                    object_slot,
                    tdz,
                    key,
                } => {
                    let disp = slot_disp(*object_slot)?;
                    self.asm.mov_r64_mem(Reg::R8, Reg::R12, disp);
                    if *tdz {
                        self.emit_tdz_check(Reg::R8)?;
                    }
                    self.store_scratch(T0, Reg::R8)?;
                    self.load_reg_operand_to_scratch(key, T1)?;
                    let t0 = self.scratch_disp(T0)?;
                    let t1 = self.scratch_disp(T1)?;
                    self.emit_call_slow(
                        Helper::GetMemberComputed,
                        &[
                            Arg::Reg(Reg::R14),
                            Arg::Mem(Reg::R13, t0),
                            Arg::Mem(Reg::R13, t1),
                        ],
                    )?;
                    self.store_scratch(ACC, Reg::Rax)?;
                }
                LeafOp::StoreMemberName { name, value } => {
                    // Capture the accumulator object before resolving the value.
                    self.load_scratch(Reg::R8, ACC)?;
                    self.store_scratch(T0, Reg::R8)?;
                    self.load_reg_operand_to_scratch(value, T1)?;
                    let t0 = self.scratch_disp(T0)?;
                    let t1 = self.scratch_disp(T1)?;
                    self.emit_call_slow(
                        Helper::SetMemberName,
                        &[
                            Arg::Reg(Reg::R14),
                            Arg::Mem(Reg::R13, t0),
                            Arg::Imm(*name as u64),
                            Arg::Mem(Reg::R13, t1),
                        ],
                    )?;
                }
                LeafOp::StoreMemberNameLocal { object_slot, name } => {
                    let disp = slot_disp(*object_slot)?;
                    self.asm.mov_r64_mem(Reg::R8, Reg::R12, disp);
                    self.store_scratch(T0, Reg::R8)?;
                    let t0 = self.scratch_disp(T0)?;
                    self.emit_call_slow(
                        Helper::SetMemberName,
                        &[
                            Arg::Reg(Reg::R14),
                            Arg::Mem(Reg::R13, t0),
                            Arg::Imm(*name as u64),
                            Arg::Mem(Reg::R13, acc_disp),
                        ],
                    )?;
                }
                LeafOp::CompoundMemberNameLocal {
                    object_slot,
                    name,
                    op,
                    rhs,
                } => {
                    let disp = slot_disp(*object_slot)?;
                    self.asm.mov_r64_mem(Reg::R8, Reg::R12, disp);
                    self.store_scratch(T0, Reg::R8)?;
                    let t0 = self.scratch_disp(T0)?;
                    self.emit_call_slow(
                        Helper::GetMemberName,
                        &[
                            Arg::Reg(Reg::R14),
                            Arg::Mem(Reg::R13, t0),
                            Arg::Imm(*name as u64),
                        ],
                    )?;
                    self.store_scratch(T1, Reg::Rax)?;
                    self.load_reg_operand_to_scratch(rhs, T2)?;
                    let t1 = self.scratch_disp(T1)?;
                    let t2 = self.scratch_disp(T2)?;
                    self.emit_binary(
                        *op,
                        Operand::Mem {
                            base: Reg::R13,
                            disp: t1,
                        },
                        Operand::Mem {
                            base: Reg::R13,
                            disp: t2,
                        },
                    )?;
                    self.store_scratch(ACC, Reg::Rax)?;
                    self.emit_call_slow(
                        Helper::SetMemberName,
                        &[
                            Arg::Reg(Reg::R14),
                            Arg::Mem(Reg::R13, t0),
                            Arg::Imm(*name as u64),
                            Arg::Mem(Reg::R13, acc_disp),
                        ],
                    )?;
                }
                LeafOp::StoreMemberComputed { key, value } => {
                    self.load_scratch(Reg::R8, ACC)?;
                    self.store_scratch(T0, Reg::R8)?;
                    self.load_reg_operand_to_scratch(key, T1)?;
                    self.load_reg_operand_to_scratch(value, T2)?;
                    let t0 = self.scratch_disp(T0)?;
                    let t1 = self.scratch_disp(T1)?;
                    let t2 = self.scratch_disp(T2)?;
                    self.emit_call_slow(
                        Helper::SetMemberComputed,
                        &[
                            Arg::Reg(Reg::R14),
                            Arg::Mem(Reg::R13, t0),
                            Arg::Mem(Reg::R13, t1),
                            Arg::Mem(Reg::R13, t2),
                        ],
                    )?;
                }
                LeafOp::StoreMemberComputedSlot {
                    object_slot,
                    key,
                    value,
                } => {
                    let disp = slot_disp(*object_slot)?;
                    self.asm.mov_r64_mem(Reg::R8, Reg::R12, disp);
                    self.store_scratch(T0, Reg::R8)?;
                    self.load_reg_operand_to_scratch(key, T1)?;
                    self.load_reg_operand_to_scratch(value, T2)?;
                    let t0 = self.scratch_disp(T0)?;
                    let t1 = self.scratch_disp(T1)?;
                    let t2 = self.scratch_disp(T2)?;
                    self.emit_call_slow(
                        Helper::SetMemberComputed,
                        &[
                            Arg::Reg(Reg::R14),
                            Arg::Mem(Reg::R13, t0),
                            Arg::Mem(Reg::R13, t1),
                            Arg::Mem(Reg::R13, t2),
                        ],
                    )?;
                }
                LeafOp::StoreMemberComputedLocal { object_slot, key } => {
                    let disp = slot_disp(*object_slot)?;
                    self.asm.mov_r64_mem(Reg::R8, Reg::R12, disp);
                    self.store_scratch(T0, Reg::R8)?;
                    self.load_reg_operand_to_scratch(key, T1)?;
                    let t0 = self.scratch_disp(T0)?;
                    let t1 = self.scratch_disp(T1)?;
                    self.emit_call_slow(
                        Helper::SetMemberComputed,
                        &[
                            Arg::Reg(Reg::R14),
                            Arg::Mem(Reg::R13, t0),
                            Arg::Mem(Reg::R13, t1),
                            Arg::Mem(Reg::R13, acc_disp),
                        ],
                    )?;
                }
                LeafOp::CompoundMemberComputedLocal {
                    object_slot,
                    key,
                    op,
                    rhs,
                } => {
                    let disp = slot_disp(*object_slot)?;
                    self.asm.mov_r64_mem(Reg::R8, Reg::R12, disp);
                    self.store_scratch(T0, Reg::R8)?;
                    self.load_reg_operand_to_scratch(key, T1)?;
                    self.load_reg_operand_to_scratch(rhs, T2)?;
                    let t0 = self.scratch_disp(T0)?;
                    let t1 = self.scratch_disp(T1)?;
                    let t2 = self.scratch_disp(T2)?;
                    self.emit_call_slow(
                        Helper::RmwCompoundComputed,
                        &[
                            Arg::Reg(Reg::R14),
                            Arg::Mem(Reg::R13, t0),
                            Arg::Mem(Reg::R13, t1),
                            Arg::Mem(Reg::R13, t2),
                            Arg::Imm(*op as u64),
                        ],
                    )?;
                }
                LeafOp::UpdateMemberComputedLocal {
                    object_slot,
                    key,
                    op,
                } => {
                    let disp = slot_disp(*object_slot)?;
                    self.asm.mov_r64_mem(Reg::R8, Reg::R12, disp);
                    self.store_scratch(T0, Reg::R8)?;
                    self.load_reg_operand_to_scratch(key, T1)?;
                    let t0 = self.scratch_disp(T0)?;
                    let t1 = self.scratch_disp(T1)?;
                    self.emit_call_slow(
                        Helper::RmwUpdateComputed,
                        &[
                            Arg::Reg(Reg::R14),
                            Arg::Mem(Reg::R13, t0),
                            Arg::Mem(Reg::R13, t1),
                            Arg::Imm(*op as u64),
                        ],
                    )?;
                }
                LeafOp::PushAcc => {
                    self.load_scratch(Reg::R8, ACC)?;
                    self.push_reg(Reg::R8);
                }
                LeafOp::PushReg { slot, tdz } => {
                    let disp = slot_disp(*slot)?;
                    self.asm.mov_r64_mem(Reg::R8, Reg::R12, disp);
                    if *tdz {
                        self.emit_tdz_check(Reg::R8)?;
                    }
                    self.push_reg(Reg::R8);
                }
                LeafOp::BuilderAppend { slot } => {
                    self.emit_call_slow(
                        Helper::BuilderAppend,
                        &[
                            Arg::Reg(Reg::R14),
                            Arg::Imm(*slot as u64),
                            Arg::Mem(Reg::R13, acc_disp),
                        ],
                    )?;
                    self.store_scratch(ACC, Reg::Rax)?;
                }
                LeafOp::BuilderLength { slot } => {
                    self.emit_call_slow(
                        Helper::BuilderLength,
                        &[Arg::Reg(Reg::R14), Arg::Imm(*slot as u64)],
                    )?;
                    self.store_scratch(ACC, Reg::Rax)?;
                }
                LeafOp::ReturnAcc => {
                    self.load_scratch(Reg::Rax, ACC)?;
                    self.emit_return();
                }
                LeafOp::Jump(target) => {
                    let label = *op_labels.get(*target)?;
                    self.asm.jmp(label);
                }
                LeafOp::JumpIfFalsy(target) => {
                    let label = *op_labels.get(*target)?;
                    self.emit_truthiness(acc)?;
                    self.asm.test_r64_r64(Reg::Rax, Reg::Rax);
                    self.asm.jcc(Cc::NotEqual, label);
                }
                _ => return None,
            }
            Some(())
        }

        fn emit_step(&mut self, index: usize, step: &Step) -> Option<()> {
            match step {
                Step::DebugCheck { .. } | Step::NormalizeCompletion => {}
                Step::Push(value) => {
                    self.asm.mov_r64_imm64(Reg::R8, value.bits());
                    self.push_reg(Reg::R8);
                }
                Step::PushConst(pool) => {
                    let value = *self.body.consts.get(*pool as usize)?;
                    self.asm.mov_r64_imm64(Reg::R8, value.bits());
                    self.push_reg(Reg::R8);
                }
                Step::PushStr(_) => {
                    self.emit_call_slow(
                        Helper::PushStr,
                        &[Arg::Reg(Reg::R14), Arg::Imm(index as u64)],
                    )?;
                    self.push_reg(Reg::Rax);
                }
                Step::Pop => self.asm.sub_r64_imm32(Reg::R15, 8),
                Step::Dup => {
                    self.asm.mov_r64_mem(Reg::R8, Reg::R15, -8);
                    self.asm.mov_mem_r64(Reg::R15, 0, Reg::R8);
                    self.asm.add_r64_imm32(Reg::R15, 8);
                }
                Step::Dup2 => {
                    self.asm.mov_r64_mem(Reg::R8, Reg::R15, -16);
                    self.asm.mov_r64_mem(Reg::R9, Reg::R15, -8);
                    self.asm.mov_mem_r64(Reg::R15, 0, Reg::R8);
                    self.asm.mov_mem_r64(Reg::R15, 8, Reg::R9);
                    self.asm.add_r64_imm32(Reg::R15, 16);
                }
                Step::Binary(op) => {
                    self.emit_binary(
                        *op,
                        Operand::Mem {
                            base: Reg::R15,
                            disp: -16,
                        },
                        Operand::Mem {
                            base: Reg::R15,
                            disp: -8,
                        },
                    )?;
                    self.asm.mov_mem_r64(Reg::R15, -16, Reg::Rax);
                    self.asm.sub_r64_imm32(Reg::R15, 8);
                }
                Step::BinaryImm { op, imm } => {
                    let bits = Value::Number(*imm).bits();
                    self.emit_binary(
                        *op,
                        Operand::Mem {
                            base: Reg::R15,
                            disp: -8,
                        },
                        Operand::Imm(bits),
                    )?;
                    self.asm.mov_mem_r64(Reg::R15, -8, Reg::Rax);
                }
                Step::Unary(op) => match op {
                    UnaryOp::Not => {
                        self.emit_truthiness(Operand::Mem {
                            base: Reg::R15,
                            disp: -8,
                        })?;
                        self.asm.mov_r64_r64(Reg::Rdx, Reg::Rax);
                        self.asm.mov_r64_imm64(Reg::Rax, self.false_bits);
                        self.asm.mov_r64_imm64(Reg::R10, self.true_bits);
                        self.asm.test_r64_r64(Reg::Rdx, Reg::Rdx);
                        self.asm.cmovcc_r64(Cc::NotEqual, Reg::Rax, Reg::R10);
                        self.asm.mov_mem_r64(Reg::R15, -8, Reg::Rax);
                    }
                    _ => {
                        self.emit_call_slow(
                            Helper::UnarySlow,
                            &[
                                Arg::Reg(Reg::R14),
                                Arg::Imm(*op as u64),
                                Arg::Mem(Reg::R15, -8),
                            ],
                        )?;
                        self.asm.mov_mem_r64(Reg::R15, -8, Reg::Rax);
                    }
                },
                Step::LoadLocal { slot } => {
                    let disp = slot_disp(*slot)?;
                    self.asm.mov_r64_mem(Reg::R8, Reg::R12, disp);
                    if self.slot_is_lexical(*slot) {
                        self.emit_tdz_check(Reg::R8)?;
                    }
                    self.push_reg(Reg::R8);
                }
                Step::StoreLocal { slot } | Step::FusedStoreLocal { slot } => {
                    let disp = slot_disp(*slot)?;
                    self.asm.mov_r64_mem(Reg::R8, Reg::R15, -8);
                    self.asm.sub_r64_imm32(Reg::R15, 8);
                    if self.slot_is_lexical(*slot) {
                        self.asm.mov_r64_mem(Reg::Rax, Reg::R12, disp);
                        self.emit_tdz_check(Reg::Rax)?;
                    }
                    self.asm.mov_mem_r64(Reg::R12, disp, Reg::R8);
                    if matches!(step, Step::FusedStoreLocal { .. }) {
                        self.emit_completion_store(Reg::R8, false)?;
                    }
                }
                Step::InitLocal { slot } => {
                    let disp = slot_disp(*slot)?;
                    self.asm.mov_r64_mem(Reg::R8, Reg::R15, -8);
                    self.asm.sub_r64_imm32(Reg::R15, 8);
                    self.asm.mov_mem_r64(Reg::R12, disp, Reg::R8);
                }
                Step::Inc { slot } => self.emit_update(
                    *slot,
                    UpdateOp::Increment,
                    self.slot_is_lexical(*slot),
                    false,
                    false,
                )?,
                Step::Dec { slot } => self.emit_update(
                    *slot,
                    UpdateOp::Decrement,
                    self.slot_is_lexical(*slot),
                    false,
                    false,
                )?,
                Step::UpdateLocal { slot, op, prefix } => {
                    self.emit_update(*slot, *op, self.slot_is_lexical(*slot), *prefix, true)?
                }
                Step::FusedCompoundLocal { slot, op, rhs } => {
                    let disp = slot_disp(*slot)?;
                    let rhs_op = match rhs {
                        CompoundRhs::Imm(imm) => Operand::Imm(Value::Number(*imm).bits()),
                        CompoundRhs::Slot(rhs_slot) => Operand::Mem {
                            base: Reg::R12,
                            disp: slot_disp(*rhs_slot)?,
                        },
                        CompoundRhs::Counter => {
                            self.asm.mov_r64_mem(Reg::R8, Reg::Rsp, self.counter_off);
                            self.canon(Reg::R8, Reg::R8);
                            self.store_scratch(T0, Reg::R8)?;
                            Operand::Mem {
                                base: Reg::R13,
                                disp: self.scratch_disp(T0)?,
                            }
                        }
                        CompoundRhs::Global(_) => return None,
                    };
                    self.emit_binary(
                        *op,
                        Operand::Mem {
                            base: Reg::R12,
                            disp,
                        },
                        rhs_op,
                    )?;
                    self.asm.mov_mem_r64(Reg::R12, disp, Reg::Rax);
                }
                Step::Jump(target) => {
                    self.asm.jmp(self.step_label(*target)?);
                }
                Step::JumpIfFalse(target) => {
                    self.asm.sub_r64_imm32(Reg::R15, 8);
                    self.emit_truthiness(Operand::Mem {
                        base: Reg::R15,
                        disp: 0,
                    })?;
                    self.asm.test_r64_r64(Reg::Rax, Reg::Rax);
                    self.asm.jcc(Cc::NotEqual, self.step_label(*target)?);
                }
                Step::JumpIfTrue(target) => {
                    self.asm.sub_r64_imm32(Reg::R15, 8);
                    self.emit_truthiness(Operand::Mem {
                        base: Reg::R15,
                        disp: 0,
                    })?;
                    self.asm.test_r64_r64(Reg::Rax, Reg::Rax);
                    self.asm.jcc(Cc::Equal, self.step_label(*target)?);
                }
                Step::JumpIfFalseKeep(target) => {
                    self.emit_truthiness(Operand::Mem {
                        base: Reg::R15,
                        disp: -8,
                    })?;
                    self.asm.test_r64_r64(Reg::Rax, Reg::Rax);
                    self.asm.jcc(Cc::NotEqual, self.step_label(*target)?);
                }
                Step::JumpIfTrueKeep(target) => {
                    self.emit_truthiness(Operand::Mem {
                        base: Reg::R15,
                        disp: -8,
                    })?;
                    self.asm.test_r64_r64(Reg::Rax, Reg::Rax);
                    self.asm.jcc(Cc::Equal, self.step_label(*target)?);
                }
                Step::JumpIfNullishKeep(target) => {
                    // The interpreter pops unconditionally and re-pushes only
                    // on the nullish branch, so the non-nullish fallthrough
                    // observes the value consumed.
                    self.asm.sub_r64_imm32(Reg::R15, 8);
                    self.emit_nullish(Operand::Mem {
                        base: Reg::R15,
                        disp: 0,
                    })?;
                    let popped = self.asm.new_label();
                    self.asm.test_r64_r64(Reg::Rax, Reg::Rax);
                    self.asm.jcc(Cc::Equal, popped);
                    self.asm.add_r64_imm32(Reg::R15, 8);
                    self.asm.jmp(self.step_label(*target)?);
                    self.asm.bind(popped);
                }
                Step::JumpIfNotNullishKeep(target) => {
                    self.emit_nullish(Operand::Mem {
                        base: Reg::R15,
                        disp: -8,
                    })?;
                    self.asm.test_r64_r64(Reg::Rax, Reg::Rax);
                    self.asm.jcc(Cc::Equal, self.step_label(*target)?);
                }
                Step::JumpIfEqImm { slot, imm, target } => {
                    self.emit_strict_eq_jump(*slot, *imm, false, *target)?;
                }
                Step::JumpIfNeqImm { slot, imm, target } => {
                    self.emit_strict_eq_jump(*slot, *imm, true, *target)?;
                }
                Step::JumpIfLtImm { slot, imm, target } => {
                    self.emit_rel_jump(*slot, *imm, BinaryOp::LessThan, *target)?;
                }
                Step::JumpIfLeImm { slot, imm, target } => {
                    self.emit_rel_jump(*slot, *imm, BinaryOp::LessEqual, *target)?;
                }
                Step::JumpIfGtImm { slot, imm, target } => {
                    self.emit_rel_jump(*slot, *imm, BinaryOp::GreaterThan, *target)?;
                }
                Step::JumpIfGeImm { slot, imm, target } => {
                    self.emit_rel_jump(*slot, *imm, BinaryOp::GreaterEqual, *target)?;
                }
                Step::JumpIfRelLimit {
                    op,
                    slot,
                    limit,
                    target,
                } => {
                    self.emit_jump_if_rel_limit(*op, *slot, *limit, *target)?;
                }
                Step::Break { target } | Step::Continue { target } => {
                    self.asm.jmp(self.step_label(*target)?);
                }
                Step::FastLoopBind { var, num } => {
                    self.emit_fast_loop_bind(*var, *num)?;
                }
                Step::FastLoopStore { var, num } => {
                    self.emit_fast_loop_store(*var, *num)?;
                }
                Step::FastLoopHead {
                    var,
                    op,
                    limit,
                    inc,
                    body_start,
                    after,
                } => {
                    self.emit_fast_loop_head(*var, *op, *limit, *inc, *body_start, *after)?;
                }
                Step::BuilderBind { slot } => {
                    if let Some(slot) = slot {
                        self.emit_call_slow(
                            Helper::BuilderBind,
                            &[Arg::Reg(Reg::R14), Arg::Imm(*slot as u64)],
                        )?;
                    }
                }
                Step::BuilderStore { slot } => {
                    if let Some(slot) = slot {
                        self.emit_call_slow(
                            Helper::BuilderStore,
                            &[Arg::Reg(Reg::R14), Arg::Imm(*slot as u64)],
                        )?;
                    }
                }
                Step::RunRegBody { ops } => {
                    self.asm.mov_mem_r64(Reg::Rsp, Self::tmp1_slot(), Reg::R15);
                    self.asm.mov_r64_imm64(Reg::R8, self.undef_bits);
                    self.store_scratch(ACC, Reg::R8)?;
                    let op_labels: Vec<Label> =
                        (0..=ops.len()).map(|_| self.asm.new_label()).collect();
                    for (op_index, op) in ops.iter().enumerate() {
                        self.asm.bind(op_labels[op_index]);
                        self.emit_leaf_op(op, &op_labels)?;
                    }
                    self.asm.bind(op_labels[ops.len()]);
                    self.asm.mov_r64_mem(Reg::R15, Reg::Rsp, Self::tmp1_slot());
                }
                Step::PushAcc => {
                    self.asm.mov_r64_mem(Reg::Rax, Reg::Rsp, self.counter_off);
                    self.canon(Reg::Rax, Reg::Rax);
                    self.push_reg(Reg::Rax);
                }
                Step::PopAcc => {
                    self.asm.mov_r64_mem(Reg::R8, Reg::R15, -8);
                    self.asm.sub_r64_imm32(Reg::R15, 8);
                    self.is_number(Reg::R8, Reg::Rcx);
                    self.asm.mov_r64_r64(Reg::Rdx, Reg::R8);
                    self.asm.xor_r32_self(Reg::R10);
                    self.asm.test_r64_r64(Reg::Rcx, Reg::Rcx);
                    self.asm.cmovcc_r64(Cc::Equal, Reg::Rdx, Reg::R10);
                    self.asm.mov_mem_r64(Reg::Rsp, self.counter_off, Reg::Rdx);
                }
                Step::IncAcc => self.emit_counter_add(1.0f64.to_bits()),
                Step::DecAcc => self.emit_counter_add((-1.0f64).to_bits()),
                Step::Return => {
                    self.asm.mov_r64_mem(Reg::Rax, Reg::R15, -8);
                    self.emit_return();
                }
                Step::SetCompletion => {
                    self.asm.mov_r64_mem(Reg::R8, Reg::R15, -8);
                    self.asm.sub_r64_imm32(Reg::R15, 8);
                    self.emit_completion_store(Reg::R8, false)?;
                }
                Step::ResetCompletion => {
                    self.asm.mov_r64_imm64(Reg::R8, self.undef_bits);
                    self.emit_completion_store(Reg::R8, true)?;
                }
                Step::ListBegin | Step::ListEnd => {}
                _ => return None,
            }
            Some(())
        }

        fn emit_all(&mut self) -> Option<()> {
            let steps = self.body.steps.len();
            let mut back_targets = std::collections::HashSet::new();
            let mut back_edge_count = std::collections::HashMap::new();
            let mut head_body_starts = std::collections::HashSet::new();
            for (index, step) in self.body.steps.iter().enumerate() {
                if let Step::FastLoopHead { body_start, .. } = step {
                    head_body_starts.insert(*body_start);
                }
                for target in step_targets(step) {
                    if target <= index {
                        *back_edge_count.entry(target).or_insert(0usize) += 1;
                        back_targets.insert(target);
                    }
                }
            }
            let mut probe_suppressed = std::collections::HashSet::new();
            for body_start in head_body_starts {
                if back_edge_count.get(&body_start) == Some(&1) {
                    probe_suppressed.insert(body_start);
                }
            }
            self.emit_prologue();
            for (index, step) in self.body.steps.iter().enumerate() {
                let label = self.step_label(index)?;
                self.asm.bind(label);
                if (matches!(step, Step::FastLoopHead { .. }) || back_targets.contains(&index))
                    && !probe_suppressed.contains(&index)
                {
                    self.emit_gc_probe()?;
                }
                self.emit_step(index, step)?;
            }
            let end_label = self.step_label(steps)?;
            self.asm.bind(end_label);
            self.asm.mov_r64_imm64(Reg::Rax, self.undef_bits);
            self.emit_return();
            if self.uses_error {
                let unwind = self.builder_unwind?;
                self.asm.bind(self.error_label);
                self.emit_raw_helper_call(unwind, &[Arg::Reg(Reg::R14)])?;
                self.asm.mov_r64_imm64(Reg::Rax, self.undef_bits);
                self.emit_return();
            }
            Some(())
        }
    }

    pub(crate) fn compile(body: &CompiledBody, helpers: &JitHelpers) -> Option<Compiled> {
        analyze(body)?;
        let mut asm = Assembler::new();
        let step_labels: Vec<Label> = (0..=body.steps.len()).map(|_| asm.new_label()).collect();
        let error_label = asm.new_label();
        let mut emitter = Emitter {
            asm,
            helpers,
            body,
            step_labels,
            error_label,
            uses_error: false,
            builder_unwind: None,
            counter_off: Emitter::counter_slot(),
            undef_bits: Value::Undefined.bits(),
            null_bits: Value::Null.bits(),
            false_bits: Value::Boolean(false).bits(),
            true_bits: Value::Boolean(true).bits(),
            uninit_bits: Value::uninitialized().bits(),
            canon_nan_bits: Value::Number(f64::NAN).bits(),
        };
        emitter.emit_all()?;
        let bytes = emitter.asm.finish()?;
        let code = ExecutableCode::new(&bytes).ok()?;
        // SAFETY: the allocation outlives the cast and is executable; a code
        // pointer is pointer-sized on every supported target.
        let entry: JitEntry = unsafe { std::mem::transmute(code.as_ptr()) };
        let scratch_slots = if body.steps.iter().any(|step| {
            matches!(
                step,
                Step::RunRegBody { .. }
                    | Step::FastLoopHead { .. }
                    | Step::FusedCompoundLocal {
                        rhs: CompoundRhs::Counter,
                        ..
                    }
            )
        }) {
            SCRATCH_SLOTS
        } else {
            0
        };
        let stack_usage = body.max_stack.checked_add(scratch_slots)?;
        let info = JitCompiledInfo {
            entry: entry as usize,
            stack_usage,
            deopts: false,
        };
        Some(Compiled {
            code,
            info,
            maps: Vec::new(),
        })
    }
}
