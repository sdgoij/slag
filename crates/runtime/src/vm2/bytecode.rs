//! VM2 instruction set and encoding (design of record:
//! `.agents/notes/vm-design.md`, D1 and D7).
//!
//! One instruction is a 32-bit word `op:8 | a:8 | b:8 | c:8`. A, B and C are
//! frame slots (registers). An instruction that needs a 32-bit immediate, a
//! constant-pool index or a jump target is followed by one extra word.
//!
//! `a` is usually the destination; `b` and `c` are sources. The exact roles
//! are documented per op below. Registers are a contiguous frame window shared
//! by every active VM2 call: a function frame's arguments arrive in its first
//! registers and its return value leaves in `r0`.

use std::cell::Cell;
use std::rc::Rc;

use crux::handle::Handle;
use crux::object::JsObject;
use crux::string::JsString;
use crux::value::Value;

/// The VM2 opcodes, documented one line each. These are the low byte of every
/// instruction word.
pub mod op {
    use super::{SuperKind, super_op};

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
    /// `r[a] = resolve_binding(name[imm]).GetValue()` — read an env/global binding.
    pub const LOAD_GLOBAL: u8 = 7;
    /// `resolve_binding(name[imm]).SetValue(r[a])` — write an env/global binding.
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
    /// `r0 = r[a]; return r0`.
    pub const RETURN: u8 = 54;
    /// `throw r[a]`.
    pub const THROW: u8 = 55;
    /// `r[a] = Value::uninitialized()` — start a lexical binding's TDZ.
    pub const INIT_TDZ: u8 = 56;
    /// `r[a] = r[b]` after a TDZ check; imm = the binding's name.
    pub const LOAD_LEXICAL: u8 = 57;
    /// `r[b] = r[a]` after TDZ and const checks; c = 1 mutable, 0 immutable;
    /// imm = the binding's name. The assigned value stays in `r[a]`.
    pub const STORE_LEXICAL: u8 = 58;
    /// `r[b] = r[a]` — initialize a local lexical slot with no checks.
    pub const INIT_LEXICAL: u8 = 59;
    /// `current_env.InitializeBinding(name[imm], r[a])`.
    pub const INIT_BINDING: u8 = 60;
    /// Push the declarative environment described by `scopes[imm]`.
    pub const ENTER_SCOPE: u8 = 61;
    /// Pop the innermost declarative environment pushed by `ENTER_SCOPE`.
    pub const EXIT_SCOPE: u8 = 62;
    /// `r[a]` = instantiate `functions[imm]` with the current environment.
    pub const MAKE_FUNCTION: u8 = 63;
    /// Guarded numeric binary opcodes. Each checks both operands are Numbers
    /// and computes directly; any non-number falls back to the generic helper.
    pub const ADD_NUM: u8 = 64;
    pub const SUB_NUM: u8 = 65;
    pub const MUL_NUM: u8 = 66;
    pub const DIV_NUM: u8 = 67;
    pub const REM_NUM: u8 = 68;
    pub const EXP_NUM: u8 = 69;
    pub const BIT_AND_NUM: u8 = 70;
    pub const BIT_OR_NUM: u8 = 71;
    pub const BIT_XOR_NUM: u8 = 72;
    pub const SHL_NUM: u8 = 73;
    pub const SHR_NUM: u8 = 74;
    pub const USHR_NUM: u8 = 75;
    pub const LT_NUM: u8 = 76;
    pub const GT_NUM: u8 = 77;
    pub const LE_NUM: u8 = 78;
    pub const GE_NUM: u8 = 79;
    /// Execute a fused step sequence from `supers[imm]`.
    pub const SUPER: u8 = 80;
    /// `ints[a] = imm as i32` (an unboxed int-region immediate).
    pub const INT_LOAD_IMM: u8 = 81;
    /// `ints[a] = ints[b]`.
    pub const INT_MOVE: u8 = 82;
    /// Checked int32 binary ops; an overflow exits to the region's boxed
    /// fallback.
    pub const INT_ADD: u8 = 83;
    pub const INT_SUB: u8 = 84;
    pub const INT_MUL: u8 = 85;
    /// Wrapping int32 add/sub for operands consumed by a bitwise op.
    pub const INT_ADD_WRAP: u8 = 86;
    pub const INT_SUB_WRAP: u8 = 87;
    pub const INT_BIT_AND: u8 = 88;
    pub const INT_BIT_OR: u8 = 89;
    pub const INT_BIT_XOR: u8 = 90;
    pub const INT_BIT_NOT: u8 = 91;
    pub const INT_SHL: u8 = 92;
    pub const INT_SHR: u8 = 93;
    /// Checked unary minus / wrapping minus for a bitwise consumer.
    pub const INT_NEG: u8 = 94;
    pub const INT_NEG_WRAP: u8 = 95;
    /// Checked in-place increment/decrement of an int register.
    pub const INT_INC: u8 = 96;
    pub const INT_DEC: u8 = 97;
    /// Int comparisons writing a boxed Boolean to `stack[a]`.
    pub const INT_CMP_LT: u8 = 98;
    pub const INT_CMP_LE: u8 = 99;
    pub const INT_CMP_GT: u8 = 100;
    pub const INT_CMP_GE: u8 = 101;
    /// Entry guard: verify global targets are plain writable data properties,
    /// jumping to the region's boxed fallback on failure.
    pub const INT_CHECK_TARGETS: u8 = 102;
    /// Entry guard: convert the bound boxed registers to int32, jumping to the
    /// boxed fallback when any is not an int32, otherwise activating the
    /// region.
    pub const INT_ENTER: u8 = 103;
    /// Exit guard: validate the region is still holding int32 values, box them
    /// back into their registers, or jump to the boxed fallback.
    pub const INT_EXIT: u8 = 104;

    /// Dedicated opcodes for every fused superinstruction pattern, each with
    /// the pattern's operand record index as its immediate word.
    pub const SUPER_FIRST: u8 = 105;
    pub const SUPER_LAST: u8 = super_op(SuperKind::LoadLoadSetProp);

    pub const SUPER_GLOBAL_GLOBAL_IMM_AND_INDEX_ADD_STORE_MOVE_MOVE: u8 =
        super_op(SuperKind::GlobalGlobalImmAndIndexAddStoreMoveMove);
    pub const SUPER_GLOBAL_MOVE_GET_PROP_GLOBAL_IMM_AND_MOVE: u8 =
        super_op(SuperKind::GlobalMoveGetPropGlobalImmAndMove);
    pub const SUPER_GLOBAL_GLOBAL_ADD_IMM_OR_STORE_MOVE_MOVE: u8 =
        super_op(SuperKind::GlobalGlobalAddImmOrStoreMoveMove);
    pub const SUPER_GLOBAL_GLOBAL_IMM_ADD_SET_PROP_MOVE_MOVE: u8 =
        super_op(SuperKind::GlobalGlobalImmAddSetPropMoveMove);
    pub const SUPER_GLOBAL_MOVE_UNDEFINED_GLOBAL_MOVE_GLOBAL_MOVE: u8 =
        super_op(SuperKind::GlobalMoveUndefinedGlobalMoveGlobalMove);
    pub const SUPER_GLOBAL_MOVE_INC_STORE_JUMP: u8 = super_op(SuperKind::GlobalMoveIncStoreJump);
    pub const SUPER_IMM_OR_STORE_MOVE_MOVE: u8 = super_op(SuperKind::ImmOrStoreMoveMove);
    pub const SUPER_GLOBAL_GLOBAL_SET_PROP_MOVE_MOVE: u8 =
        super_op(SuperKind::GlobalGlobalSetPropMoveMove);
    pub const SUPER_ADD_STORE_MOVE_MOVE: u8 = super_op(SuperKind::AddStoreMoveMove);
    pub const SUPER_GLOBAL_IMM_LT_JUMP_IF_FALSE: u8 = super_op(SuperKind::GlobalImmLtJumpIfFalse);
    pub const SUPER_GLOBAL_IMM_GT_JUMP_IF_FALSE: u8 = super_op(SuperKind::GlobalImmGtJumpIfFalse);
    pub const SUPER_GLOBAL_IMM_LE_JUMP_IF_FALSE: u8 = super_op(SuperKind::GlobalImmLeJumpIfFalse);
    pub const SUPER_GLOBAL_IMM_GE_JUMP_IF_FALSE: u8 = super_op(SuperKind::GlobalImmGeJumpIfFalse);
    pub const SUPER_GLOBAL_IMM_LT_JUMP_IF_TRUE: u8 = super_op(SuperKind::GlobalImmLtJumpIfTrue);
    pub const SUPER_GLOBAL_GLOBAL_ADD_STORE: u8 = super_op(SuperKind::GlobalGlobalAddStore);
    pub const SUPER_GLOBAL_GLOBAL_GET_PROP: u8 = super_op(SuperKind::GlobalGlobalGetProp);
    pub const SUPER_GLOBAL_GET_PROP_ADD: u8 = super_op(SuperKind::GlobalGetPropAdd);
    pub const SUPER_GLOBAL_GET_PROP: u8 = super_op(SuperKind::GlobalGetProp);
    pub const SUPER_IMM_ADD_STORE_LOCAL: u8 = super_op(SuperKind::ImmAddStoreLocal);
    pub const SUPER_LOAD_LOCAL_ADD_STORE_LOCAL: u8 = super_op(SuperKind::LoadLocalAddStoreLocal);
    pub const SUPER_IMM_OR_STORE_LOCAL: u8 = super_op(SuperKind::ImmOrStoreLocal);
    pub const SUPER_LT_JUMP_IF_FALSE: u8 = super_op(SuperKind::LtJumpIfFalse);
    pub const SUPER_GT_JUMP_IF_FALSE: u8 = super_op(SuperKind::GtJumpIfFalse);
    pub const SUPER_LE_JUMP_IF_FALSE: u8 = super_op(SuperKind::LeJumpIfFalse);
    pub const SUPER_GE_JUMP_IF_FALSE: u8 = super_op(SuperKind::GeJumpIfFalse);
    pub const SUPER_LT_JUMP_IF_TRUE: u8 = super_op(SuperKind::LtJumpIfTrue);
    /// Fused `INT_GET_PROP` followed by `INT_ADD`.
    pub const SUPER_INT_GET_PROP_ADD: u8 = super_op(SuperKind::IntGetPropAdd);
    /// Fused `INT_GET_INDEX` followed by `INT_ADD`.
    pub const SUPER_INT_GET_INDEX_ADD: u8 = super_op(SuperKind::IntGetIndexAdd);
    pub const SUPER_MEMBER_ADD_IMM_SET_PROP: u8 = super_op(SuperKind::MemberAddImmSetProp);
    pub const SUPER_MEMBER_ADD_REG_SET_PROP: u8 = super_op(SuperKind::MemberAddRegSetProp);
    pub const SUPER_LOCAL_INC_STORE_JUMP: u8 = super_op(SuperKind::LocalIncStoreJump);
    pub const SUPER_GLOBAL_GLOBAL_GET_PROP_ADD_STORE: u8 =
        super_op(SuperKind::GlobalGlobalGetPropAddStore);
    pub const SUPER_ADD_MASKED_INDEX_PROP_STORE: u8 = super_op(SuperKind::AddMaskedIndexPropStore);
    pub const SUPER_SWITCH_COMPARE_JUMP: u8 = super_op(SuperKind::SwitchCompareJump);
    pub const SUPER_LOAD_GET_PROP_STORE: u8 = super_op(SuperKind::LoadGetPropStore);
    pub const SUPER_ADD_SUM_STORE: u8 = super_op(SuperKind::AddSumStore);
    pub const SUPER_ADD_COMPUTED_STORE: u8 = super_op(SuperKind::AddComputedStore);
    pub const SUPER_LOAD_LOAD_AND_STORE: u8 = super_op(SuperKind::LoadLoadAndStore);
    pub const SUPER_ADD_NESTED_MASKED_INDEX: u8 = super_op(SuperKind::AddNestedMaskedIndex);
    pub const SUPER_LOAD_LOAD_SET_PROP: u8 = super_op(SuperKind::LoadLoadSetProp);
    /// Member call to a recognized builtin intrinsic; the immediate packs the
    /// intrinsic index in its low byte and the call-site cache index above it.
    pub const CALL_INTRINSIC: u8 = SUPER_LAST + 1;
    /// Int-region compare-and-branch ops: branch to `imm` when the comparison
    /// of `ints[b]` and `ints[c]` is false. No boxed Boolean is produced.
    pub const INT_JUMP_IF_FALSE_LT: u8 = CALL_INTRINSIC + 1;
    pub const INT_JUMP_IF_FALSE_LE: u8 = INT_JUMP_IF_FALSE_LT + 1;
    pub const INT_JUMP_IF_FALSE_GT: u8 = INT_JUMP_IF_FALSE_LE + 1;
    pub const INT_JUMP_IF_FALSE_GE: u8 = INT_JUMP_IF_FALSE_GT + 1;
    /// Checked int register increment/decrement fused with the loop back edge.
    pub const INT_INC_JUMP: u8 = INT_JUMP_IF_FALSE_GE + 1;
    pub const INT_DEC_JUMP: u8 = INT_INC_JUMP + 1;
    /// Read a named own data property of a boxed object register and store it
    /// as an int register; any non-object, cache miss or non-int32 value exits
    /// to the region's boxed fallback. imm = the property atom, c = site.
    pub const INT_GET_PROP: u8 = INT_DEC_JUMP + 1;
    /// `r[a] = ResolveThisBinding()`.
    pub const LOAD_THIS: u8 = INT_GET_PROP + 1;
    /// `r[a] = Construct(r[b], args = r[b+1 .. b+1+c])`; imm = the call site.
    pub const NEW: u8 = LOAD_THIS + 1;
    /// Replace the current loop environment with a fresh per-iteration copy of
    /// `scopes[imm]`'s bindings.
    pub const ENTER_PER_ITERATION: u8 = NEW + 1;
    /// `r[a] = template_sub(r[b])` — the ToString fence for a template
    /// substitution (spec 13.2.8.6).
    pub const TEMPLATE_SUB: u8 = ENTER_PER_ITERATION + 1;
    /// `r[a] = template_join(templates[imm], r[b..b+n])`, where `n` is
    /// `quasis.len() - 1`.
    pub const TEMPLATE_JOIN: u8 = TEMPLATE_SUB + 1;
    /// `r[a] = RegExp(r[b], r[c])` — a fresh RegExp object per evaluation.
    pub const NEW_REGEXP: u8 = TEMPLATE_JOIN + 1;
    /// Define the method/getter/setter described by `object_sites[imm]` on
    /// `r[a]`; `r[b]` holds the computed key when the site key is computed.
    pub const OBJECT_DEFINE: u8 = NEW_REGEXP + 1;
    /// Copy the own enumerable properties of `r[b]` onto object `r[a]`.
    pub const OBJECT_SPREAD: u8 = OBJECT_DEFINE + 1;
    /// `r[a] = GetTemplateObject(template_objects[imm])`.
    pub const TEMPLATE_OBJECT: u8 = OBJECT_SPREAD + 1;
    /// Guard the region's hoisted member reads before entering an int region:
    /// each receiver must be a plain ordinary object whose named own data
    /// property is an int32, stored to the hoist's int temp; any miss jumps to
    /// the region's boxed fallback. On success it also arms the region's exit
    /// and fallback targets for preheader arithmetic. imm = the region index.
    pub const INT_HOIST_PROPS: u8 = TEMPLATE_OBJECT + 1;
    /// Entry guard: each dense-array receiver register must hold an Array with
    /// dense elements; any miss jumps to the region's boxed fallback. imm = the
    /// region index.
    pub const INT_CHECK_DENSE: u8 = INT_HOIST_PROPS + 1;
    /// Read a dense Array element at a boxed receiver register using an int key
    /// register and store it as an int register; any non-array, non-dense,
    /// out-of-bounds, hole or non-int32 element exits to the region's boxed
    /// fallback. a = int dest, b = boxed receiver register, c = int key.
    pub const INT_GET_INDEX: u8 = INT_CHECK_DENSE + 1;
    /// Flush the slot pairs in `script_flushes[imm]` to their globals.
    pub const SCRIPT_FLUSH: u8 = INT_GET_INDEX + 1;
    /// Reload every declared script slot from its global (`script_slots`).
    pub const SCRIPT_RELOAD: u8 = SCRIPT_FLUSH + 1;
    /// `r[a] = ToNumeric(r[b])`.
    pub const TO_NUMERIC: u8 = SCRIPT_RELOAD + 1;
    /// Convert an object key in `r[b]` to a property-key value, leaving
    /// primitive keys unchanged so repeated reads/writes reuse one conversion.
    pub const TO_PROPERTY_KEY: u8 = TO_NUMERIC + 1;
    /// Resolve `name[imm]` before evaluating an assignment's RHS; `r[a]`
    /// records whether the captured reference was unresolvable.
    pub const RESOLVE_GLOBAL_ASSIGN: u8 = TO_PROPERTY_KEY + 1;
    /// Store `r[a]` through the status captured in `r[b]` by
    /// `RESOLVE_GLOBAL_ASSIGN`; `imm` is the same name index.
    pub const STORE_GLOBAL_CHECKED: u8 = RESOLVE_GLOBAL_ASSIGN + 1;
    /// Set the `name` property of the function in `r[a]`; `imm` is the name's
    /// pooled string constant.
    pub const SET_FUNCTION_NAME: u8 = STORE_GLOBAL_CHECKED + 1;
    /// `r[a] = receiver.apply(r[b+2], r[b+3])` — a member call to
    /// `Function.prototype.apply`; `b` is the call block (callee, receiver,
    /// args), `c` the argument count and `imm` the call site.
    pub const CALL_APPLY: u8 = SET_FUNCTION_NAME + 1;
    /// The `Function.prototype.call` sibling of `CALL_APPLY`.
    pub const CALL_CALL: u8 = CALL_APPLY + 1;
    /// Create an object literal from `r[b..b+c]` with the property names in
    /// `fast_objects[imm]`, in one batched shape adopt.
    pub const OBJECT_FAST: u8 = CALL_CALL + 1;
    /// Numeric region remainder; a zero divisor yields NaN (JS semantics).
    pub const INT_REM: u8 = OBJECT_FAST + 1;
    /// Truncating multiply (ToInt32 of the product) for a truncate context.
    pub const INT_MUL_WRAP: u8 = INT_REM + 1;
    /// Truncating remainder (ToInt32 of the remainder).
    pub const INT_REM_WRAP: u8 = INT_MUL_WRAP + 1;
    /// `ints[a] = ToInt32(ints[b])` as a Number.
    pub const INT_TRUNC: u8 = INT_REM_WRAP + 1;
    /// Guard a planned string-append loop: `r[a]` is a string, `r[b]`/`r[c]`
    /// (255 = unused) are Numbers, else jump to `imm`. On success seed the
    /// frame's builder from `r[a]`.
    pub const BUILDER_ENTER: u8 = INT_TRUNC + 1;
    /// Append `r[b]` to the builder owning register `r[a]` (a `+=` on the
    /// accumulator).
    pub const BUILDER_APPEND: u8 = BUILDER_ENTER + 1;
    /// `r[a] =` live length of the builder owning `r[b]`.
    pub const BUILDER_LENGTH: u8 = BUILDER_APPEND + 1;
    /// Materialize the builder back into `r[a]` at loop exit.
    pub const BUILDER_STORE: u8 = BUILDER_LENGTH + 1;
    /// Enumerate the for-in base in `r[a]` into frame cursor `b`, replacing
    /// `r[a]` with the coerced base object.
    pub const FOR_IN_BEGIN: u8 = BUILDER_STORE + 1;
    /// Advance frame cursor `c` (base object in `r[b]`), writing the next live
    /// key into `r[a]`, or jumping to `imm` when exhausted.
    pub const FOR_IN_NEXT: u8 = FOR_IN_BEGIN + 1;
    /// Enter a catch region: push a handler jumping to `imm` and writing the
    /// thrown value into `r[a]`; snapshots the current environment.
    pub const TRY_PUSH: u8 = FOR_IN_NEXT + 1;
    /// Leave the innermost catch region normally.
    pub const TRY_POP: u8 = TRY_PUSH + 1;
    /// Check `r[a]` is not nullish, then convert `r[b]` in place to a
    /// property-key value; for compound computed references, after the
    /// nullish check and once for both the read and the write.
    pub const CHECK_PROP_KEY: u8 = TRY_POP + 1;
    /// Get the iterator for `r[a]` and push a for-of entry covering the loop
    /// ending at `imm`.
    pub const FOR_OF_BEGIN: u8 = CHECK_PROP_KEY + 1;
    /// Advance the innermost for-of entry, writing the next value into `r[a]`,
    /// or jump to `imm` when exhausted.
    pub const FOR_OF_NEXT: u8 = FOR_OF_BEGIN + 1;
    /// Close the innermost for-of iterator (normal completion) and pop it.
    pub const FOR_OF_CLOSE: u8 = FOR_OF_NEXT + 1;
    /// Like `TRY_PUSH`, but on a throw the handler jumps to `imm` with the
    /// thrown value in `r[a]` to run a `finally` block and rethrow.
    pub const TRY_PUSH_FINALLY: u8 = FOR_OF_CLOSE + 1;
    /// Get the iterator of `r[a]` and push a destructuring iterator covering
    /// the pattern code ending at `imm`.
    pub const ITER_BEGIN: u8 = TRY_PUSH_FINALLY + 1;
    /// Step the innermost destructuring iterator into `r[a]` (undefined once
    /// exhausted).
    pub const ITER_NEXT: u8 = ITER_BEGIN + 1;
    /// Collect the remaining values of the innermost destructuring iterator
    /// into a fresh array in `r[a]`.
    pub const ITER_REST: u8 = ITER_NEXT + 1;
    /// Finish a destructuring pattern, closing the iterator when it was not
    /// exhausted.
    pub const ITER_END: u8 = ITER_REST + 1;
    /// `r[a] =` a fresh object with the own enumerable properties of `r[b]`
    /// except the property keys in the array `r[c]` (object rest).
    pub const OBJECT_REST: u8 = ITER_END + 1;
    /// Throw a TypeError when `r[a]` is null or undefined (RequireObjectCoercible).
    pub const REQUIRE_OBJECT: u8 = OBJECT_REST + 1;
    /// `r[a] = delete r[b][name[imm]]` (strict-mode non-configurable throws).
    pub const DELETE_PROP_NAME: u8 = REQUIRE_OBJECT + 1;
    /// `r[a] = delete r[b][r[c]]`.
    pub const DELETE_PROP_COMPUTED: u8 = DELETE_PROP_NAME + 1;
    /// `r[a] = delete name[imm]` resolved through the scope chain.
    pub const DELETE_IDENT: u8 = DELETE_PROP_COMPUTED + 1;
    /// `r[a] = []` — an empty fresh dense array for a literal with holes or
    /// spread elements.
    pub const ARRAY_BEGIN: u8 = DELETE_IDENT + 1;
    /// Extend the dense array in `r[a]` by one hole.
    pub const ARRAY_HOLE: u8 = ARRAY_BEGIN + 1;
    /// Append `r[b]` to the dense array in `r[a]`.
    pub const ARRAY_APPEND: u8 = ARRAY_HOLE + 1;
    /// Append every element of the iterable `r[b]` to the array in `r[a]`.
    pub const ARRAY_SPREAD: u8 = ARRAY_APPEND + 1;
    /// Call with an argument array: `r[b]` = callee, `r[b+1]` = this,
    /// `r[b+2]` = array of arguments; result in `r[a]`.
    pub const CALL_SPREAD: u8 = ARRAY_SPREAD + 1;
    /// Construct with an argument array: `r[a] = new r[b](...r[c])`.
    pub const NEW_SPREAD: u8 = CALL_SPREAD + 1;
    /// Dynamic import: `r[a] = import(r[b], r[c])` (options in `r[c]` when
    /// `imm` bit 2 is set); `imm` bits 0-1 hold the import phase discriminant.
    pub const IMPORT_CALL: u8 = NEW_SPREAD + 1;
    /// Enter a class definition: create and install the class scope and
    /// private environment for class site `imm`.
    pub const CLASS_BEGIN: u8 = IMPORT_CALL + 1;
    /// Finish class site `imm`, writing the class value to `r[a]` using the
    /// keys held in the site's key registers.
    pub const CLASS_FINISH: u8 = CLASS_BEGIN + 1;
    /// Resolve class site `imm`'s heritage from `r[a]` immediately.
    pub const CLASS_HERITAGE: u8 = CLASS_FINISH + 1;
    /// `r[a] = private_get(r[b], name[imm])`.
    pub const GET_PRIVATE: u8 = CLASS_HERITAGE + 1;
    /// `private_set(r[a], name[imm], r[b])`.
    pub const SET_PRIVATE: u8 = GET_PRIVATE + 1;
    /// `r[a] = #name[imm] in r[b]`.
    pub const PRIVATE_IN: u8 = SET_PRIVATE + 1;
    /// `r[a] = GetNewTarget()`.
    pub const LOAD_NEW_TARGET: u8 = PRIVATE_IN + 1;
    /// Throw a ReferenceError when the running `this` binding is uninitialized.
    pub const SUPER_THIS_CHECK: u8 = LOAD_NEW_TARGET + 1;
    /// `r[a] = GetSuperBase()` after the this-binding check.
    pub const SUPER_BASE: u8 = SUPER_THIS_CHECK + 1;
    /// `r[a] = super[name[imm]]` through base `r[b]`.
    pub const SUPER_GET_NAME: u8 = SUPER_BASE + 1;
    /// `r[a] = super[r[c]]` through base `r[b]`.
    pub const SUPER_GET_COMPUTED: u8 = SUPER_GET_NAME + 1;
    /// `super[name[imm]] = r[b]` through base `r[a]`.
    pub const SUPER_SET_NAME: u8 = SUPER_GET_COMPUTED + 1;
    /// `super[r[b]] = r[c]` through base `r[a]`.
    pub const SUPER_SET_COMPUTED: u8 = SUPER_SET_NAME + 1;
    /// `delete super.x` — throw a ReferenceError.
    pub const SUPER_DELETE: u8 = SUPER_SET_COMPUTED + 1;
    /// `r[a] = GetSuperConstructor()`.
    pub const SUPER_CTOR: u8 = SUPER_DELETE + 1;
    /// Construct `r[b]` with the arguments in `r[b+1..b+1+c]` and the running
    /// `new.target`, then bind and return the constructed `this` in `r[a]`.
    pub const SUPER_CALL: u8 = SUPER_CTOR + 1;
    /// Like `SUPER_CALL`, with the arguments in the array `r[b+1]` and the
    /// constructor in `r[b]`.
    pub const SUPER_CALL_SPREAD: u8 = SUPER_CALL + 1;
    /// Annex B copy (B.3.3.3): store `r[a]` into binding `name[imm]` in the
    /// environment record `b` outer links above the current environment. When
    /// that record is the global environment and binds `name` lexically, the
    /// copy is skipped (the hoist was suppressed).
    pub const ANNEX_B_COPY: u8 = SUPER_CALL_SPREAD + 1;
    /// Create a sync disposable resource for `r[a]` (CreateDisposableResource,
    /// spec 9.3.1) and add it to the current environment's resource stack.
    pub const USING_INIT: u8 = ANNEX_B_COPY + 1;
    /// `env = new_object_environment(ToObject(r[a]), true, Some(env))` — enter
    /// a `with` scope, throwing a TypeError for null/undefined.
    pub const ENTER_WITH: u8 = USING_INIT + 1;
    /// Pop the innermost `with` environment pushed by `ENTER_WITH`.
    pub const LEAVE_WITH: u8 = ENTER_WITH + 1;
    /// Resolve `name[imm]` through the current environment chain and push the
    /// live `Reference` on the frame's reference stack.
    pub const RESOLVE_IDENT_PUSH: u8 = LEAVE_WITH + 1;
    /// `r[a] = GetValue(top reference)`.
    pub const GET_REF_VALUE: u8 = RESOLVE_IDENT_PUSH + 1;
    /// `r[a] = GetThisValue(top reference)`.
    pub const GET_REF_THIS: u8 = GET_REF_VALUE + 1;
    /// Pop the innermost reference without a store (a short-circuited logical
    /// assignment or a discarded resolution).
    pub const POP_REF: u8 = GET_REF_THIS + 1;
    /// `PutValue(pop reference, r[a])` — store through a captured reference.
    pub const STORE_REF_POP: u8 = POP_REF + 1;
    /// Direct eval call: `r[a] = eval_call(r[b], this = r[b+1], args = r[b+2 .. b+2+c])`.
    /// Runs the direct-eval path when `r[b]` is `%eval%`, otherwise a normal call.
    pub const EVAL_CALL: u8 = STORE_REF_POP + 1;
    /// Spread-argument sibling of `EVAL_CALL`: `r[b]` = callee, `r[b+1]` = this,
    /// `r[b+2]` = the argument array.
    pub const EVAL_CALL_SPREAD: u8 = EVAL_CALL + 1;
}

const MAX_SUPER_STEPS: usize = 9;

pub const fn super_op(kind: SuperKind) -> u8 {
    op::SUPER_FIRST + kind as u8
}

/// A compiled function body: instructions, constant pool, and register count.
///
/// `consts` holds every pooled `Value` (string literals, global names, and
/// literal constants). The executor roots each active frame's constant pool
/// and register window so a collection inside a builtin keeps them alive.
#[derive(Debug)]
pub struct Chunk {
    pub code: Vec<u32>,
    pub consts: Vec<Value>,
    /// Number of frame slots the body uses, `0..=256`.
    pub registers: u16,
    pub strict: bool,
    /// The body contains a `with` statement or was compiled inside a body
    /// whose closure environment may contain a `with` record. Per-chunk
    /// binding-path and global-cell caches stay disabled so a cached chain
    /// shape can never bypass a `with` binding object.
    pub dynamic_env: bool,
    /// Number of leading argument registers for a function body.
    pub params: u16,
    /// Captured-binding environment shapes addressed by `ENTER_SCOPE`.
    pub scopes: Vec<ScopeDef>,
    /// Nested function bodies addressed by `MAKE_FUNCTION`.
    pub functions: Vec<Rc<FunctionTemplate>>,
    /// Top-level script function declarations whose existing global function
    /// objects must be associated with their VM2 chunk before the body runs.
    pub hoisted: Vec<HoistedFunction>,
    /// Per-site member inline caches, addressed by the `c` byte of a
    /// `GET_PROP_NAME`/`SET_PROP_NAME` instruction. `map_id` 0 is empty.
    pub member_cells: Vec<Cell<MemberCell>>,
    /// Per-site primitive-receiver caches for the member sites.
    pub member_primitives: Vec<Cell<PrimitiveCell>>,
    /// Global binding names addressed by the immediate of a
    /// `LOAD_GLOBAL`/`STORE_GLOBAL` instruction.
    pub global_names: Vec<GlobalName>,
    /// Per-name cache of the captured environment binding a `LOAD_GLOBAL`/
    /// `STORE_GLOBAL` resolves to: outer-link count and slot index in its
    /// record. Parallel to `global_names`; an empty cache means unresolved.
    pub binding_cells: Vec<Cell<BindingCell>>,
    /// The per-site call inline caches, addressed by the immediate of `CALL`.
    /// A resolved chunk pointer stays valid because the VM2 function registry
    /// pins every instantiated template for the thread's lifetime.
    pub call_cells: Vec<Cell<CallCell>>,
    /// Fused step sequences addressed by the immediate of `SUPER`.
    pub supers: Vec<SuperInsn>,
    /// Compiled unboxed int32 loop regions addressed by `INT_ENTER`/
    /// `INT_EXIT`/`INT_CHECK_TARGETS`.
    pub int_regions: Vec<IntRegion>,
    /// Whether `int_regions` is non-empty; frames without a region skip the
    /// int-register window resize.
    pub has_int_regions: bool,
    /// Cooked quasi lists addressed by the immediate of `TEMPLATE_JOIN`.
    pub templates: Vec<Box<[JsString]>>,
    /// Method and accessor definitions addressed by the immediate of
    /// `OBJECT_DEFINE`.
    pub object_sites: Vec<ObjectSite>,
    /// Property-name lists addressed by the immediate of `OBJECT_FAST`.
    pub fast_objects: Vec<Box<[crux::AtomId]>>,
    /// Tagged-template parse sites addressed by the immediate of
    /// `TEMPLATE_OBJECT`.
    pub template_objects: Vec<syntax::ast::TemplateLiteral>,
    /// Class definition sites addressed by the immediate of `CLASS_BEGIN`,
    /// `CLASS_HERITAGE` and `CLASS_FINISH`.
    pub classes: Vec<ClassSite>,
    /// A function body that creates no capture environment and only performs
    /// numeric register arithmetic on its parameters, local registers and
    /// immediates. With number arguments such a call cannot observe or need a
    /// running execution context, so the executor may skip pushing one.
    pub context_free: bool,
    /// Like `context_free`, but the body may also read captured bindings via
    /// `LOAD_GLOBAL` once the binding path cache resolves. Such a body still
    /// executes only on registers, constants and direct environment slots, so
    /// the call lane may inline it without a frame or execution context.
    pub env_leaf: bool,
    /// A small method body using only direct `this` slot loads, numeric ops
    /// and named own-field reads/writes on `this`. The call lane may inline it
    /// once the member sites validate against the receiver's shape.
    pub method_leaf: bool,
    /// The body observes `this` itself or through a nested arrow function, so
    /// an ordinary function call must create and bind a function environment.
    pub needs_this: bool,
    /// The frame slot holding `this` directly when the body has no nested
    /// arrow observing it; `None` when `this` resolves through the environment.
    pub this_slot: Option<u8>,
    /// The declared script slots and their global names, in slot order, for
    /// `SCRIPT_RELOAD` and intrinsic fallback syncs.
    pub script_slots: Box<[ScriptSlotPair]>,
    /// Flush sets addressed by the immediate of `SCRIPT_FLUSH` and by the
    /// high bits of `CALL_INTRINSIC`'s immediate.
    pub script_flushes: Vec<Box<[ScriptSlotPair]>>,
    /// When the function has a rest parameter, the frame register that
    /// receives the array of arguments from this index onward.
    pub rest_param: Option<(u8, u16)>,
}

/// A captured-binding resolution: the environment record holding the binding
/// sits `hops` outer links above the frame's starting environment, at `slot`.
/// Only the path is cached, never the record or value, so closures sharing a
/// chunk with different captured values read their own environments.
#[derive(Debug, Clone, Copy, Default)]
pub struct BindingCell {
    /// `0` marks an unresolved cache; otherwise `hops + 1`.
    hops: u8,
    slot: u16,
}

impl BindingCell {
    pub const fn new(hops: u8, slot: u16) -> Self {
        Self {
            hops: hops.saturating_add(1),
            slot,
        }
    }

    pub const fn is_env(&self) -> bool {
        self.hops != 0
    }

    pub const fn hops(&self) -> u8 {
        self.hops.saturating_sub(1)
    }

    pub const fn slot(&self) -> u16 {
        self.slot
    }
}

/// One decoded step inside a fused superinstruction.
#[derive(Debug, Clone, Copy)]
pub struct SuperStep {
    pub opcode: u8,
    pub a: u8,
    pub b: u8,
    pub c: u8,
    pub imm: u32,
}

impl SuperStep {
    const EMPTY: SuperStep = SuperStep {
        opcode: 0,
        a: 0,
        b: 0,
        c: 0,
        imm: 0,
    };
}

/// The pattern a fused instruction was built from, so the executor can run
/// each sub-op directly instead of dispatching over `SuperStep::opcode`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SuperKind {
    GlobalGlobalImmAndIndexAddStoreMoveMove,
    GlobalMoveGetPropGlobalImmAndMove,
    GlobalGlobalAddImmOrStoreMoveMove,
    GlobalGlobalImmAddSetPropMoveMove,
    GlobalMoveUndefinedGlobalMoveGlobalMove,
    GlobalMoveIncStoreJump,
    ImmOrStoreMoveMove,
    GlobalGlobalSetPropMoveMove,
    AddStoreMoveMove,
    GlobalImmLtJumpIfFalse,
    GlobalImmGtJumpIfFalse,
    GlobalImmLeJumpIfFalse,
    GlobalImmGeJumpIfFalse,
    GlobalImmLtJumpIfTrue,
    GlobalGlobalAddStore,
    GlobalGlobalGetProp,
    GlobalGetPropAdd,
    GlobalGetProp,
    ImmAddStoreLocal,
    LoadLocalAddStoreLocal,
    ImmOrStoreLocal,
    LtJumpIfFalse,
    GtJumpIfFalse,
    LeJumpIfFalse,
    GeJumpIfFalse,
    LtJumpIfTrue,
    IntGetPropAdd,
    IntGetIndexAdd,
    MemberAddImmSetProp,
    MemberAddRegSetProp,
    LocalIncStoreJump,
    GlobalGlobalGetPropAddStore,
    AddMaskedIndexPropStore,
    SwitchCompareJump,
    LoadGetPropStore,
    AddSumStore,
    AddComputedStore,
    LoadLoadAndStore,
    AddNestedMaskedIndex,
    LoadLoadSetProp,
}

/// A fused instruction: its pattern tag and constituent steps in execution
/// order.
#[derive(Debug)]
pub struct SuperInsn {
    pub kind: SuperKind,
    pub len: u8,
    pub steps: [SuperStep; MAX_SUPER_STEPS],
}

impl SuperInsn {
    pub fn steps(&self) -> &[SuperStep] {
        &self.steps[..self.len as usize]
    }

    pub fn make(kind: SuperKind, steps: &[SuperStep]) -> SuperInsn {
        debug_assert!(steps.len() <= MAX_SUPER_STEPS);
        let mut fixed = [SuperStep::EMPTY; MAX_SUPER_STEPS];
        fixed[..steps.len()].copy_from_slice(steps);
        SuperInsn {
            kind,
            len: steps.len() as u8,
            steps: fixed,
        }
    }
}

/// A member inline-cache cell: the receiver's map identity and the property's
/// descriptor offset (the vector slot and inline-field index).
#[derive(Debug, Clone, Copy, Default)]
pub struct MemberCell {
    pub map_id: u64,
    pub slot: usize,
}

/// A primitive-receiver member cell: the kind, prototype and prototype-vector
/// slot of the cached own data property.
#[derive(Debug, Clone, Copy, Default)]
pub struct PrimitiveCell {
    pub primitive: u8,
    pub proto_generation: u32,
    pub slot: usize,
    pub proto: Option<Handle<JsObject>>,
}

/// One declared script slot paired with the global binding name it mirrors.
#[derive(Debug, Clone, Copy)]
pub struct ScriptSlotPair {
    pub slot: u8,
    pub name_index: u32,
}

/// A global binding's pooled name and the atom that keys the agent's shared
/// generation-validated global value cell.
#[derive(Debug, Clone, Copy)]
pub struct GlobalName {
    pub atom: crux::AtomId,
    pub name: Handle<JsString>,
}

/// The original storage a fast-loop variable commits back to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IntBindingTarget {
    Local { register: u8 },
    Global { name_index: u32 },
}

/// One loop variable bound into the int register bank.
#[derive(Debug, Clone, Copy)]
pub struct IntBinding {
    pub temp: u8,
    pub target: IntBindingTarget,
    /// A global read that the loop never writes: it is loaded once into the
    /// number bank, so the entry guard only needs a plain binding, and the
    /// exit never stores it back.
    pub read_only: bool,
    /// The binding's value is not read at region entry: a loop-body `var`
    /// declaration assigns it before any use in the iteration.
    pub has_entry: bool,
}

/// One loop-invariant member read hoisted before an int region: the value of
/// `name` on the plain ordinary object in boxed register `receiver`, required
/// to be an int32 own data property, stored to `ints[temp]`.
#[derive(Debug, Clone, Copy)]
pub struct IntHoist {
    pub receiver: u8,
    pub temp: u8,
    pub name: crux::AtomId,
}

/// A compiled unboxed int32 loop region. `fallback` is the boxed loop's first
/// word and `exit` is the `INT_EXIT` instruction reached on normal loop exit
/// or a checked-overflow bailout.
#[derive(Debug)]
pub struct IntRegion {
    pub binds: Box<[IntBinding]>,
    /// The region body has no member or element access: only int arithmetic,
    /// so no allocation can happen during the region.
    pub pure_arith: bool,
    /// Global name indices whose plain-data status the entry guard verifies
    /// before boxed object registers are loaded for member reads.
    pub globals: Box<[u32]>,
    pub hoists: Box<[IntHoist]>,
    /// Boxed receiver registers that must hold dense Arrays on entry.
    pub dense: Box<[u8]>,
    pub fallback: u32,
    pub exit: u32,
}

/// A call-site inline-cache cell: the monomorphic callee's function identity
/// and its resolved chunk. `fn_id == 0` and a null chunk is empty.
#[derive(Debug, Clone, Copy)]
pub struct CallCell {
    pub fn_id: u64,
    pub chunk: *const Chunk,
    /// The callee id was checked and is not a VM2 function; skips the
    /// function-table probe on repeated calls to the same builtin site.
    pub negative: bool,
}

impl Default for CallCell {
    fn default() -> Self {
        Self {
            fn_id: 0,
            chunk: std::ptr::null(),
            negative: false,
        }
    }
}

/// One captured-binding environment shape.
#[derive(Debug)]
pub struct ScopeDef {
    pub bindings: Vec<EnvBindingDef>,
    /// This is a catch clause's parameter environment (Annex B.3.5 exempts it
    /// from direct eval's var/lexical collision check).
    pub catch_param: bool,
}

/// One binding created uninitialized when a captured scope is entered.
#[derive(Debug, Clone, Copy)]
pub struct EnvBindingDef {
    pub name: crux::AtomId,
    pub mutable: bool,
    pub strict: bool,
}

/// A class definition site: the AST, the NamedEvaluation/binding name, the
/// precompiled element templates indexed by element position (methods,
/// accessors, field initializers and static blocks; `None` only for a field
/// with no initializer), the synthesized base default constructor template,
/// and the registers holding the computed public keys in source order.
#[derive(Debug)]
pub struct ClassSite {
    pub class: syntax::ast::Class,
    pub binding: Option<crux::AtomId>,
    pub elements: Box<[Option<usize>]>,
    pub default_constructor: usize,
    pub key_base: u8,
    pub key_count: u16,
    pub has_heritage: bool,
    pub heritage_proto_reg: u8,
    pub heritage_super_reg: u8,
}

/// A method or accessor property definition site for `OBJECT_DEFINE`.
#[derive(Debug, Clone, Copy)]
pub struct ObjectSite {
    pub key: ObjectSiteKey,
    pub template: usize,
    pub kind: ObjectSiteKind,
    /// The data-property value is an anonymous function definition, so its
    /// name is inferred from the property key (NamedEvaluation).
    pub named: bool,
}

/// Whether an object literal property key is a static atom or a register.
#[derive(Debug, Clone, Copy)]
pub enum ObjectSiteKey {
    Atom(crux::AtomId),
    Computed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ObjectSiteKind {
    Method,
    Get,
    Set,
    Data,
    ProtoSetter,
}

/// A top-level script function declaration name and its template index.
#[derive(Debug, Clone, Copy)]
pub struct HoistedFunction {
    pub name: crux::AtomId,
    pub function: usize,
}

/// A function template: its compiled chunk, creation form and source AST.
#[derive(Debug)]
pub struct FunctionTemplate {
    pub chunk: Rc<Chunk>,
    pub source: FunctionSource,
    pub creation: FunctionCreation,
    /// Strictness of the code surrounding the function's definition site.
    pub enclosing_strict: bool,
    /// The body contains a construct VM2 does not lower; the closure falls back
    /// to the default IR body instead of registering a VM2 chunk.
    pub fallback: bool,
    /// The `this.<name> = ...` writes the body performs, for constructor
    /// presize and store-cache pre-warm (same shape as the default body's
    /// `this_writes`).
    pub this_writes: (usize, [crux::AtomId; 4]),
    /// Set when the template's chunk has been added to the thread's unique
    /// root-tracing list, so closures from the same site do not register or
    /// trace it again.
    pub registered: std::cell::Cell<bool>,
    /// Per-site creation facts (shared body, params, source, compiled body)
    /// so closures from this template reuse the first creation's resolution
    /// instead of re-probing the runtime caches.
    pub site: crate::function::SiteCell,
}

/// How a function template is instantiated when its expression is evaluated.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FunctionCreation {
    Declaration,
    Expression,
    Arrow,
    Method,
    Accessor,
}

/// The AST source retained for the existing function-object constructors.
#[derive(Debug, Clone)]
pub enum FunctionSource {
    Ordinary(syntax::ast::Function),
    Arrow {
        is_async: bool,
        params: Vec<syntax::ast::BindingElement>,
        body: syntax::ast::ArrowBody,
        span: crux::Span,
    },
    Accessor {
        params: Vec<syntax::ast::BindingElement>,
        body: syntax::ast::Block,
        span: crux::Span,
    },
}

/// Whether an instruction is followed by one immediate word.
pub const fn has_imm(opcode: u8) -> bool {
    matches!(
        opcode,
        op::LOAD_CONST
            | op::LOAD_IMM
            | op::LOAD_GLOBAL
            | op::STORE_GLOBAL
            | op::TYPEOF_NAME
            | op::JUMP
            | op::JUMP_IF_FALSE
            | op::JUMP_IF_TRUE
            | op::JUMP_IF_NOT_NULLISH
            | op::GET_PROP_NAME
            | op::SET_PROP_NAME
            | op::LOAD_LEXICAL
            | op::STORE_LEXICAL
            | op::INIT_BINDING
            | op::ENTER_SCOPE
            | op::MAKE_FUNCTION
            | op::CALL
            | op::CALL_INTRINSIC
            | op::CALL_APPLY
            | op::CALL_CALL
            | op::OBJECT_FAST
            | op::SUPER
            | op::INT_LOAD_IMM
            | op::INT_CHECK_TARGETS
            | op::INT_ENTER
            | op::INT_EXIT
            | op::INT_JUMP_IF_FALSE_LT
            | op::INT_JUMP_IF_FALSE_LE
            | op::INT_JUMP_IF_FALSE_GT
            | op::INT_JUMP_IF_FALSE_GE
            | op::INT_INC_JUMP
            | op::INT_DEC_JUMP
            | op::INT_GET_PROP
            | op::NEW
            | op::ENTER_PER_ITERATION
            | op::TEMPLATE_JOIN
            | op::OBJECT_DEFINE
            | op::TEMPLATE_OBJECT
            | op::INT_HOIST_PROPS
            | op::INT_CHECK_DENSE
            | op::SCRIPT_FLUSH
            | op::RESOLVE_GLOBAL_ASSIGN
            | op::STORE_GLOBAL_CHECKED
            | op::SET_FUNCTION_NAME
            | op::BUILDER_ENTER
            | op::FOR_IN_NEXT
            | op::TRY_PUSH
            | op::TRY_PUSH_FINALLY
            | op::FOR_OF_BEGIN
            | op::FOR_OF_NEXT
            | op::ITER_BEGIN
            | op::DELETE_PROP_NAME
            | op::DELETE_IDENT
            | op::IMPORT_CALL
            | op::CLASS_BEGIN
            | op::CLASS_FINISH
            | op::CLASS_HERITAGE
            | op::GET_PRIVATE
            | op::SET_PRIVATE
            | op::PRIVATE_IN
            | op::SUPER_GET_NAME
            | op::SUPER_SET_NAME
            | op::ANNEX_B_COPY
            | op::RESOLVE_IDENT_PUSH
    ) || (opcode >= op::SUPER_FIRST && opcode <= op::SUPER_LAST)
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
