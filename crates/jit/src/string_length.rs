//! The inline `String.length` read, shared by both JIT tiers.
//!
//! `length` on a String primitive is an own virtual property (no prototype
//! cell), so the compiled read used to call the narrow `string_length` helper
//! on every read — a helper call in every `i < s.length` loop bound. The box
//! layout frozen for the inline `charCodeAt` read (`#[repr(C, u8)]` on
//! `crux::string::JsString`, checked by `jit_layout_contract` in `crux`) also
//! carries the length: `Flat`'s length is the payload's second word, `Small`'s
//! the payload's first byte. Any other variant (a rope or a sliced view) jumps
//! to the caller's `fallback` block (the helper); `JsString::len` is O(1) for
//! every variant, so the helper never flattens.

use cranelift_codegen::ir::condcodes::IntCC;
use cranelift_codegen::ir::immediates::Offset32;
use cranelift_codegen::ir::{Block, InstBuilder, MemFlagsData, Value, types};
use cranelift_frontend::FunctionBuilder;

use crux::string::JsString;

/// Emit the inline length read for `string` (a gated String `Value`) in the
/// builder's current block. Returns the `result` block, carrying one `I64`
/// block parameter with the NaN-boxed Number result: the caller switches to it
/// and delivers the value. A non-leaf receiver jumps to `fallback`.
pub(crate) fn emit_string_length_inline(
    builder: &mut FunctionBuilder,
    string: Value,
    fallback: Block,
) -> Block {
    let flat = builder.create_block();
    let tag_check = builder.create_block();
    let small = builder.create_block();
    let result = builder.create_block();
    builder.append_block_param(result, types::I64);

    let base = builder.ins().band_imm_u(string, crux::PAYLOAD_MASK as i64);
    let base = builder.ins().ishl_imm_u(base, 4);
    let str_ptr = builder
        .ins()
        .iadd_imm_s(base, crux::heap::GCBOX_DATA_OFFSET as i64);
    let tag = builder.ins().load(
        types::I8,
        MemFlagsData::new(),
        str_ptr,
        Offset32::new(JsString::TAG_OFFSET as i32),
    );
    let is_flat = builder
        .ins()
        .icmp_imm_u(IntCC::Equal, tag, i64::from(JsString::TAG_FLAT));
    builder.ins().brif(is_flat, flat, &[], tag_check, &[]);
    builder.seal_block(tag_check);

    builder.switch_to_block(tag_check);
    let is_small = builder
        .ins()
        .icmp_imm_u(IntCC::Equal, tag, i64::from(JsString::TAG_SMALL));
    builder.ins().brif(is_small, small, &[], fallback, &[]);

    builder.switch_to_block(flat);
    let len = builder.ins().load(
        types::I64,
        MemFlagsData::new(),
        str_ptr,
        Offset32::new(JsString::FLAT_LEN_OFFSET as i32),
    );
    let bits = number_bits(builder, len);
    builder.ins().jump(result, &[bits.into()]);
    builder.seal_block(flat);

    builder.switch_to_block(small);
    let small_len = builder.ins().load(
        types::I8,
        MemFlagsData::new(),
        str_ptr,
        Offset32::new(JsString::SMALL_LEN_OFFSET as i32),
    );
    let len = builder.ins().uextend(types::I64, small_len);
    let bits = number_bits(builder, len);
    builder.ins().jump(result, &[bits.into()]);
    builder.seal_block(small);

    builder.seal_block(result);
    result
}

/// A code-unit count as its NaN-boxed double bits. The length is a
/// non-negative integer below the string length cap (2^30-1), so the double's
/// top 16 bits can never be `TAG_PREFIX` — no NaN-boxing canonicalization.
fn number_bits(builder: &mut FunctionBuilder, len: Value) -> Value {
    let number = builder.ins().fcvt_from_sint(types::F64, len);
    builder
        .ins()
        .bitcast(types::I64, MemFlagsData::new(), number)
}
