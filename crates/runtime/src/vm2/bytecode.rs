//! VM2 instruction set and encoding (design of record:
//! `.agents/notes/vm-design.md`, D1 and D7).
//!
//! One instruction is a 32-bit word `op:8 | a:8 | b:8 | c:8`. A, B and C are
//! frame slots (registers). An instruction that needs a 32-bit immediate, a
//! constant-pool index or a jump target is followed by one extra word.
//!
//! `a` is usually the destination; `b` and `c` are sources. The exact roles
//! are documented per op below. Registers are a contiguous frame window:
//! named locals and temporaries share the same slot space, and script-level
//! `var` bindings resolve through the environment (the global object) so a
//! script's own `var`s stay observable to the rest of the engine.

use crux::value::Value;

/// The VM2 opcodes, documented one line each. These are the low byte of every
/// instruction word.
pub mod op {
    /// `r[a] = constants[imm]` — load a constant-pool value.
    pub const LOAD_CONST: u8 = 0;
    /// `r[a] = Number(imm as i32)` — load a small integer immediate.
    pub const LOAD_IMM: u8 = 1;
    /// `r[a] = undefined`.
    pub const LOAD_UNDEFINED: u8 = 2;
    /// `r[a] = null`.
    pub const LOAD_NULL: u8 = 3;
    /// `r[a] = true`.
    pub const LOAD_TRUE: u8 = 4;
    /// `r[a] = false`.
    pub const LOAD_FALSE: u8 = 5;
    /// `r[a] = r[b]` — register copy.
    pub const MOVE: u8 = 6;
    /// `r[a] = resolve_binding(name[imm]).GetValue()` — read a global/lexical binding.
    pub const LOAD_GLOBAL: u8 = 7;
    /// `resolve_binding(name[imm]).SetValue(r[a])` — write a global/lexical binding; the value stays in `r[a]`.
    pub const STORE_GLOBAL: u8 = 8;
    /// `r[a] = r[b]` — copy a local slot (locals are low registers).
    pub const LOAD_LOCAL: u8 = 9;
    /// `r[a] = r[b]` — store into a local slot (locals are low registers).
    pub const STORE_LOCAL: u8 = 10;
    /// `r[a] = r[b] + r[c]` (ApplyStringOrNumericBinaryOperator).
    pub const ADD: u8 = 11;
    /// `r[a] = r[b] - r[c]`.
    pub const SUB: u8 = 12;
    /// `r[a] = r[b] * r[c]`.
    pub const MUL: u8 = 13;
    /// `r[a] = r[b] / r[c]`.
    pub const DIV: u8 = 14;
    /// `r[a] = r[b] % r[c]`.
    pub const REM: u8 = 15;
    /// `r[a] = r[b] ** r[c]`.
    pub const EXP: u8 = 16;
    /// `r[a] = r[b] & r[c]`.
    pub const BIT_AND: u8 = 17;
    /// `r[a] = r[b] | r[c]`.
    pub const BIT_OR: u8 = 18;
    /// `r[a] = r[b] ^ r[c]`.
    pub const BIT_XOR: u8 = 19;
    /// `r[a] = r[b] << r[c]`.
    pub const SHL: u8 = 20;
    /// `r[a] = r[b] >> r[c]`.
    pub const SHR: u8 = 21;
    /// `r[a] = r[b] >>> r[c]`.
    pub const USHR: u8 = 22;
    /// `r[a] = r[b] < r[c]`.
    pub const LT: u8 = 23;
    /// `r[a] = r[b] > r[c]`.
    pub const GT: u8 = 24;
    /// `r[a] = r[b] <= r[c]`.
    pub const LE: u8 = 25;
    /// `r[a] = r[b] >= r[c]`.
    pub const GE: u8 = 26;
    /// `r[a] = r[b] == r[c]`.
    pub const EQ: u8 = 27;
    /// `r[a] = r[b] != r[c]`.
    pub const NE: u8 = 28;
    /// `r[a] = r[b] === r[c]`.
    pub const STRICT_EQ: u8 = 29;
    /// `r[a] = r[b] !== r[c]`.
    pub const STRICT_NE: u8 = 30;
    /// `r[a] = r[b] in r[c]`.
    pub const IN: u8 = 31;
    /// `r[a] = r[b] instanceof r[c]`.
    pub const INSTANCEOF: u8 = 32;
    /// `r[a] = -r[b]`.
    pub const NEG: u8 = 33;
    /// `r[a] = +r[b]`.
    pub const PLUS: u8 = 34;
    /// `r[a] = ~r[b]`.
    pub const BIT_NOT: u8 = 35;
    /// `r[a] = !r[b]`.
    pub const NOT: u8 = 36;
    /// `r[a] = typeof r[b]`.
    pub const TYPEOF: u8 = 37;
    /// `r[a] = typeof name[imm]`, answering `"undefined"` for an unresolvable name.
    pub const TYPEOF_NAME: u8 = 38;
    /// `ip = imm` — unconditional jump to an absolute word index.
    pub const JUMP: u8 = 39;
    /// `if (!ToBoolean(r[a])) ip = imm` — forward/backward conditional jump.
    pub const JUMP_IF_FALSE: u8 = 40;
    /// `if (ToBoolean(r[a])) ip = imm`.
    pub const JUMP_IF_TRUE: u8 = 41;
    /// `if (r[a] is not undefined/null) ip = imm`.
    pub const JUMP_IF_NOT_NULLISH: u8 = 42;
    /// `r[a] = r[b][name[imm]]`.
    pub const GET_PROP_NAME: u8 = 43;
    /// `r[a] = r[b][r[c]]`.
    pub const GET_PROP_COMPUTED: u8 = 44;
    /// `r[a][name[imm]] = r[b]`.
    pub const SET_PROP_NAME: u8 = 45;
    /// `r[a][r[b]] = r[c]`.
    pub const SET_PROP_COMPUTED: u8 = 46;
    /// `r[a] = {}` — a fresh ordinary object with `%Object.prototype%`.
    pub const NEW_OBJECT: u8 = 47;
    /// `r[a] = [ r[b], r[b+1], ... r[b+c-1] ]` — a fresh dense array.
    pub const NEW_ARRAY: u8 = 48;
    /// `r[a] = r[b][r[c]]` — computed read with the integer-index fast key.
    pub const GET_INDEX: u8 = 49;
    /// `r[a][r[b]] = r[c]` — computed write with the integer-index fast key.
    pub const SET_INDEX: u8 = 50;
    /// `r[a] = ToNumeric(r[a]) + 1`.
    pub const INC: u8 = 51;
    /// `r[a] = ToNumeric(r[a]) - 1`.
    pub const DEC: u8 = 52;
    /// `r[a] = Call(r[b], this = r[b+1], args = r[b+2 .. b+2+c])`.
    pub const CALL: u8 = 53;
    /// `return r[a]`.
    pub const RETURN: u8 = 54;
    /// `throw r[a]`.
    pub const THROW: u8 = 55;
}

/// A compiled function body: instructions, constant pool, and register count.
///
/// `consts` holds every pooled `Value` (string literals and global names).
/// `exec::run` roots both the pool and the register window for the lifetime of
/// a run, so a collection inside a builtin keeps them alive.
#[derive(Debug)]
pub struct Chunk {
    pub code: Vec<u32>,
    pub consts: Vec<Value>,
    /// Number of frame slots the body uses, `0..=256`.
    pub registers: u16,
    pub strict: bool,
}

/// Pack an instruction word: `op:8 | a:8 | b:8 | c:8`.
pub const fn pack(op: u8, a: u8, b: u8, c: u8) -> u32 {
    (op as u32) | ((a as u32) << 8) | ((b as u32) << 16) | ((c as u32) << 24)
}

/// Unpack an instruction word into `(op, a, b, c)`.
pub const fn unpack(word: u32) -> (u8, u8, u8, u8) {
    (
        (word & 0xFF) as u8,
        ((word >> 8) & 0xFF) as u8,
        ((word >> 16) & 0xFF) as u8,
        ((word >> 24) & 0xFF) as u8,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pack_and_unpack_round_trip() {
        let word = pack(op::CALL, 1, 2, 3);
        assert_eq!(unpack(word), (op::CALL, 1, 2, 3));
    }
}
