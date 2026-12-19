//! Minimal x86-64 encoder for the baseline direct emitter.
//!
//! Only the instruction forms the emitter needs are encoded: 64-bit integer
//! moves, ALU and compares, SSE2 scalar double arithmetic and ordered
//! compares, register-indirect calls, and rel32 jumps patched from labels.

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Reg {
    Rax = 0,
    Rcx = 1,
    Rdx = 2,
    Rsp = 4,
    Rsi = 6,
    Rdi = 7,
    R8 = 8,
    R9 = 9,
    R10 = 10,
    R11 = 11,
    R12 = 12,
    R13 = 13,
    R14 = 14,
    R15 = 15,
}

impl Reg {
    fn enc(self) -> u8 {
        self as u8
    }

    fn low(self) -> u8 {
        self as u8 & 7
    }

    fn ext(self) -> bool {
        (self as u8) >= 8
    }
}

#[derive(Clone, Copy, Debug)]
pub enum Cc {
    Below = 0x2,
    AboveEqual = 0x3,
    Equal = 0x4,
    NotEqual = 0x5,
    BelowEqual = 0x6,
    Above = 0x7,
    Parity = 0xA,
    NotParity = 0xB,
}

impl Cc {
    fn code(self) -> u8 {
        self as u8
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Label(usize);

pub struct Assembler {
    code: Vec<u8>,
    labels: Vec<Option<usize>>,
    fixups: Vec<(usize, Label)>,
}

impl Assembler {
    pub fn new() -> Self {
        Self {
            code: Vec::new(),
            labels: Vec::new(),
            fixups: Vec::new(),
        }
    }

    pub fn new_label(&mut self) -> Label {
        self.labels.push(None);
        Label(self.labels.len() - 1)
    }

    pub fn bind(&mut self, label: Label) {
        if let Some(slot) = self.labels.get_mut(label.0) {
            *slot = Some(self.code.len());
        }
    }

    /// Resolve every rel32 fixup into the final code bytes.
    pub fn finish(mut self) -> Option<Vec<u8>> {
        for (at, label) in self.fixups {
            let target = self.labels.get(label.0).copied().flatten()?;
            let target = i64::try_from(target).ok()?;
            let at_i64 = i64::try_from(at).ok()?;
            let rel = i32::try_from(target - (at_i64 + 4)).ok()?;
            self.code
                .get_mut(at..at + 4)?
                .copy_from_slice(&rel.to_le_bytes());
        }
        Some(self.code)
    }

    fn rex(&mut self, w: bool, r: bool, x: bool, b: bool) {
        let mut byte = 0x40u8;
        if w {
            byte |= 0x08;
        }
        if r {
            byte |= 0x04;
        }
        if x {
            byte |= 0x02;
        }
        if b {
            byte |= 0x01;
        }
        if byte != 0x40 {
            self.code.push(byte);
        }
    }

    fn modrm_rr(&mut self, reg_field: u8, rm_field: u8) {
        self.code
            .push(0xC0 | ((reg_field & 7) << 3) | (rm_field & 7));
    }

    fn modrm_mem(&mut self, reg_field: u8, base: Reg, disp: i32) {
        let base_enc = base.enc();
        let base_low = base_enc & 7;
        let (mod_bits, disp_len) = if disp == 0 && base_low != 5 {
            (0u8, 0u8)
        } else if i8::try_from(disp).is_ok() {
            (1u8, 1u8)
        } else {
            (2u8, 4u8)
        };
        self.code
            .push((mod_bits << 6) | ((reg_field & 7) << 3) | base_low);
        // rsp/r12 as a base needs a SIB byte with no index register.
        if base_low == 4 {
            self.code.push(0x24);
        }
        if disp_len == 1 {
            self.code.push(disp as i8 as u8);
        } else if disp_len == 4 {
            self.code.extend_from_slice(&disp.to_le_bytes());
        }
    }

    fn rel32(&mut self, label: Label) {
        let at = self.code.len();
        self.code.extend_from_slice(&[0; 4]);
        self.fixups.push((at, label));
    }

    pub fn mov_r64_mem(&mut self, dst: Reg, base: Reg, disp: i32) {
        self.rex(true, dst.ext(), false, base.ext());
        self.code.push(0x8B);
        self.modrm_mem(dst.low(), base, disp);
    }

    pub fn mov_mem_r64(&mut self, base: Reg, disp: i32, src: Reg) {
        self.rex(true, src.ext(), false, base.ext());
        self.code.push(0x89);
        self.modrm_mem(src.low(), base, disp);
    }

    pub fn mov_r32_mem(&mut self, dst: Reg, base: Reg, disp: i32) {
        self.rex(false, dst.ext(), false, base.ext());
        self.code.push(0x8B);
        self.modrm_mem(dst.low(), base, disp);
    }

    pub fn mov_mem_r32(&mut self, base: Reg, disp: i32, src: Reg) {
        self.rex(false, src.ext(), false, base.ext());
        self.code.push(0x89);
        self.modrm_mem(src.low(), base, disp);
    }

    pub fn movzx_r32_byte_mem(&mut self, dst: Reg, base: Reg, disp: i32) {
        self.rex(false, dst.ext(), false, base.ext());
        self.code.push(0x0F);
        self.code.push(0xB6);
        self.modrm_mem(dst.low(), base, disp);
    }

    pub fn mov_mem8_imm8(&mut self, base: Reg, disp: i32, imm: u8) {
        self.rex(false, false, false, base.ext());
        self.code.push(0xC6);
        self.modrm_mem(0, base, disp);
        self.code.push(imm);
    }

    pub fn mov_r64_imm64(&mut self, dst: Reg, imm: u64) {
        self.rex(true, false, false, dst.ext());
        self.code.push(0xB8 | dst.low());
        self.code.extend_from_slice(&imm.to_le_bytes());
    }

    pub fn mov_r64_r64(&mut self, dst: Reg, src: Reg) {
        if dst == src {
            return;
        }
        self.rex(true, src.ext(), false, dst.ext());
        self.code.push(0x89);
        self.modrm_rr(src.low(), dst.low());
    }

    pub fn lea_r64_mem(&mut self, dst: Reg, base: Reg, disp: i32) {
        self.rex(true, dst.ext(), false, base.ext());
        self.code.push(0x8D);
        self.modrm_mem(dst.low(), base, disp);
    }

    fn alu_rr(&mut self, opcode: u8, dst: Reg, src: Reg) {
        self.rex(true, src.ext(), false, dst.ext());
        self.code.push(opcode);
        self.modrm_rr(src.low(), dst.low());
    }

    fn alu32_rr(&mut self, opcode: u8, dst: Reg, src: Reg) {
        self.rex(false, src.ext(), false, dst.ext());
        self.code.push(opcode);
        self.modrm_rr(src.low(), dst.low());
    }

    pub fn add_r32_r32(&mut self, dst: Reg, src: Reg) {
        self.alu32_rr(0x01, dst, src);
    }

    pub fn sub_r32_r32(&mut self, dst: Reg, src: Reg) {
        self.alu32_rr(0x29, dst, src);
    }

    pub fn imul_r32_r32(&mut self, dst: Reg, src: Reg) {
        self.rex(false, dst.ext(), false, src.ext());
        self.code.push(0x0F);
        self.code.push(0xAF);
        self.modrm_rr(dst.low(), src.low());
    }

    fn group1_r32_imm32(&mut self, ext: u8, dst: Reg, imm: i32) {
        self.rex(false, false, false, dst.ext());
        self.code.push(0x81);
        self.modrm_rr(ext, dst.low());
        self.code.extend_from_slice(&imm.to_le_bytes());
    }

    pub fn and_r32_imm32(&mut self, dst: Reg, imm: i32) {
        self.group1_r32_imm32(4, dst, imm);
    }

    pub fn or_r32_imm32(&mut self, dst: Reg, imm: i32) {
        self.group1_r32_imm32(1, dst, imm);
    }

    pub fn xor_r32_imm32(&mut self, dst: Reg, imm: i32) {
        self.group1_r32_imm32(6, dst, imm);
    }

    fn shift_r32_cl(&mut self, ext: u8, dst: Reg) {
        self.rex(false, false, false, dst.ext());
        self.code.push(0xD3);
        self.modrm_rr(ext, dst.low());
    }

    pub fn shl_r32_cl(&mut self, dst: Reg) {
        self.shift_r32_cl(4, dst);
    }

    pub fn shr_r32_cl(&mut self, dst: Reg) {
        self.shift_r32_cl(5, dst);
    }

    pub fn sar_r32_cl(&mut self, dst: Reg) {
        self.shift_r32_cl(7, dst);
    }

    pub fn and_r64_r64(&mut self, dst: Reg, src: Reg) {
        self.alu_rr(0x21, dst, src);
    }

    pub fn or_r64_r64(&mut self, dst: Reg, src: Reg) {
        self.alu_rr(0x09, dst, src);
    }

    /// `cmp dst, src` — computes `dst - src`.
    pub fn cmp_r64_r64(&mut self, dst: Reg, src: Reg) {
        self.alu_rr(0x39, dst, src);
    }

    pub fn test_r64_r64(&mut self, dst: Reg, src: Reg) {
        self.alu_rr(0x85, dst, src);
    }

    pub fn xor_r32_self(&mut self, reg: Reg) {
        self.rex(false, reg.ext(), false, reg.ext());
        self.code.push(0x31);
        self.modrm_rr(reg.low(), reg.low());
    }

    fn group1_imm64(&mut self, ext: u8, dst: Reg, imm: i32) {
        self.rex(true, false, false, dst.ext());
        self.code.push(0x81);
        self.modrm_rr(ext, dst.low());
        self.code.extend_from_slice(&imm.to_le_bytes());
    }

    pub fn add_r64_imm32(&mut self, dst: Reg, imm: i32) {
        self.group1_imm64(0, dst, imm);
    }

    pub fn sub_r64_imm32(&mut self, dst: Reg, imm: i32) {
        self.group1_imm64(5, dst, imm);
    }

    pub fn xor_r64_imm32(&mut self, dst: Reg, imm: i32) {
        self.group1_imm64(6, dst, imm);
    }

    pub fn push_r64(&mut self, reg: Reg) {
        if reg.ext() {
            self.code.push(0x41);
        }
        self.code.push(0x50 | reg.low());
    }

    pub fn pop_r64(&mut self, reg: Reg) {
        if reg.ext() {
            self.code.push(0x41);
        }
        self.code.push(0x58 | reg.low());
    }

    pub fn call_r64(&mut self, reg: Reg) {
        if reg.ext() {
            self.code.push(0x41);
        }
        self.code.push(0xFF);
        self.modrm_rr(2, reg.low());
    }

    pub fn ret(&mut self) {
        self.code.push(0xC3);
    }

    pub fn ud2(&mut self) {
        self.code.push(0x0F);
        self.code.push(0x0B);
    }

    pub fn jmp(&mut self, label: Label) {
        self.code.push(0xE9);
        self.rel32(label);
    }

    pub fn jcc(&mut self, cc: Cc, label: Label) {
        self.code.push(0x0F);
        self.code.push(0x80 | cc.code());
        self.rel32(label);
    }

    pub fn setcc_r8(&mut self, cc: Cc, reg: Reg) {
        if reg.ext() {
            self.code.push(0x41);
        }
        self.code.push(0x0F);
        self.code.push(0x90 | cc.code());
        self.code.push(0xC0 | reg.low());
    }

    pub fn cmovcc_r64(&mut self, cc: Cc, dst: Reg, src: Reg) {
        self.rex(true, dst.ext(), false, src.ext());
        self.code.push(0x0F);
        self.code.push(0x40 | cc.code());
        self.modrm_rr(dst.low(), src.low());
    }

    pub fn movq_xmm_r64(&mut self, xmm: u8, gpr: Reg) {
        self.code.push(0x66);
        self.rex(true, xmm >= 8, false, gpr.ext());
        self.code.push(0x0F);
        self.code.push(0x6E);
        self.code.push(0xC0 | ((xmm & 7) << 3) | gpr.low());
    }

    pub fn movq_r64_xmm(&mut self, gpr: Reg, xmm: u8) {
        self.code.push(0x66);
        self.rex(true, xmm >= 8, false, gpr.ext());
        self.code.push(0x0F);
        self.code.push(0x7E);
        self.code.push(0xC0 | ((xmm & 7) << 3) | gpr.low());
    }

    pub fn cvtsi2sd_xmm_r32(&mut self, xmm: u8, src: Reg) {
        self.code.push(0xF2);
        self.rex(false, xmm >= 8, false, src.ext());
        self.code.push(0x0F);
        self.code.push(0x2A);
        self.code.push(0xC0 | ((xmm & 7) << 3) | src.low());
    }

    pub fn cvttsd2si_r32_xmm(&mut self, dst: Reg, xmm: u8) {
        self.code.push(0xF2);
        self.rex(false, dst.ext(), false, xmm >= 8);
        self.code.push(0x0F);
        self.code.push(0x2C);
        self.code.push(0xC0 | (dst.low() << 3) | (xmm & 7));
    }

    fn sse_rr(&mut self, prefix: u8, opcode: u8, dst: u8, src: u8) {
        self.code.push(prefix);
        self.rex(false, dst >= 8, false, src >= 8);
        self.code.push(0x0F);
        self.code.push(opcode);
        self.code.push(0xC0 | ((dst & 7) << 3) | (src & 7));
    }

    pub fn addsd(&mut self, dst: u8, src: u8) {
        self.sse_rr(0xF2, 0x58, dst, src);
    }

    pub fn subsd(&mut self, dst: u8, src: u8) {
        self.sse_rr(0xF2, 0x5C, dst, src);
    }

    pub fn mulsd(&mut self, dst: u8, src: u8) {
        self.sse_rr(0xF2, 0x59, dst, src);
    }

    pub fn divsd(&mut self, dst: u8, src: u8) {
        self.sse_rr(0xF2, 0x5E, dst, src);
    }

    pub fn ucomisd(&mut self, a: u8, b: u8) {
        self.sse_rr(0x66, 0x2E, a, b);
    }

    pub fn pxor(&mut self, a: u8, b: u8) {
        self.sse_rr(0x66, 0xEF, a, b);
    }
}
