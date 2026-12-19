//! The baseline direct emitter (Phase 4, T3a-1).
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
    use runtime::ir::{CompiledBody, CompoundRhs, Step};
    use runtime::jit::{JitCallContext, VM_COMPLETION_IS_EMPTY_OFFSET, VM_COMPLETION_OFFSET};
    use syntax::ast::{BinaryOp, UnaryOp, UpdateOp};

    fn offset_i32(offset: usize) -> Option<i32> {
        i32::try_from(offset).ok()
    }

    fn slot_disp(slot: usize) -> Option<i32> {
        i32::try_from(slot.checked_mul(8)?).ok()
    }

    fn check_forward(index: usize, target: usize, steps: usize) -> Option<()> {
        if target <= index || target > steps {
            return None;
        }
        Some(())
    }

    fn analyze(body: &CompiledBody) -> Option<()> {
        if !body.handlers.is_empty() || body.has_loop {
            return None;
        }
        let steps = body.steps.len();
        for (index, step) in body.steps.iter().enumerate() {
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
                Step::FusedCompoundLocal { rhs, .. } => {
                    if !matches!(rhs, CompoundRhs::Imm(_) | CompoundRhs::Slot(_)) {
                        return None;
                    }
                }
                Step::Jump(target)
                | Step::JumpIfFalse(target)
                | Step::JumpIfTrue(target)
                | Step::JumpIfFalseKeep(target)
                | Step::JumpIfTrueKeep(target) => check_forward(index, *target, steps)?,
                Step::JumpIfEqImm { target, .. }
                | Step::JumpIfNeqImm { target, .. }
                | Step::JumpIfLtImm { target, .. }
                | Step::JumpIfLeImm { target, .. }
                | Step::JumpIfGtImm { target, .. }
                | Step::JumpIfGeImm { target, .. } => check_forward(index, *target, steps)?,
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

        fn stack_sub() -> i32 {
            if Self::is_windows() { 40 } else { 8 }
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
            for (index, arg) in args.iter().enumerate() {
                let dest = Self::abi_arg_reg(index)?;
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

        fn emit_update(
            &mut self,
            slot: usize,
            op: UpdateOp,
            prefix: bool,
            push_result: bool,
        ) -> Option<()> {
            let disp = slot_disp(slot)?;
            self.asm.mov_r64_mem(Reg::R8, Reg::R12, disp);
            if self.slot_is_lexical(slot) {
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
            let cc = match op {
                BinaryOp::LessThan => FloatCmp::LessThan,
                BinaryOp::LessEqual => FloatCmp::LessEqual,
                BinaryOp::GreaterThan => FloatCmp::GreaterThan,
                BinaryOp::GreaterEqual => FloatCmp::GreaterEqual,
                _ => return None,
            };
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
                Step::Inc { slot } => self.emit_update(*slot, UpdateOp::Increment, false, false)?,
                Step::Dec { slot } => self.emit_update(*slot, UpdateOp::Decrement, false, false)?,
                Step::UpdateLocal { slot, op, prefix } => {
                    self.emit_update(*slot, *op, *prefix, true)?
                }
                Step::FusedCompoundLocal { slot, op, rhs } => {
                    let disp = slot_disp(*slot)?;
                    let rhs_op = match rhs {
                        CompoundRhs::Imm(imm) => Operand::Imm(Value::Number(*imm).bits()),
                        CompoundRhs::Slot(rhs_slot) => Operand::Mem {
                            base: Reg::R12,
                            disp: slot_disp(*rhs_slot)?,
                        },
                        _ => return None,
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
            self.emit_prologue();
            let steps = self.body.steps.len();
            for (index, step) in self.body.steps.iter().enumerate() {
                let label = self.step_label(index)?;
                self.asm.bind(label);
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
        let counter_off = if cfg!(target_os = "windows") { 32 } else { 0 };
        let mut emitter = Emitter {
            asm,
            helpers,
            body,
            step_labels,
            error_label,
            uses_error: false,
            builder_unwind: None,
            counter_off,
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
        let info = JitCompiledInfo {
            entry: entry as usize,
            stack_usage: body.max_stack,
            deopts: false,
        };
        Some(Compiled {
            code,
            info,
            maps: Vec::new(),
        })
    }
}
