//! The inline `String.prototype.charCodeAt` fast path, shared by both JIT
//! tiers (`compiler.rs` per-step lowering and `opt_lower.rs` optimizing tier).
//!
//! The measured hot shape (the minified `vscode-oniguruma` UTF-8 encoder)
//! reads a code unit per loop iteration on a `Flat` string; routing each read
//! through the `CharCodeAt` helper dominated the loop. A leaf string (`Flat`
//! or `Small`) carries its code units directly, and `crux::string::JsString`
//! freezes the box layout for this read (`#[repr(C, u8)]` plus the offset
//! constants, checked by `jit_layout_contract` in `crux`):
//!
//! - `Flat`: the payload's first two words are the units pointer and length.
//! - `Small`: the length is the payload's first byte, with up to
//!   `SMALL_STRING_CAP` units inline from the payload's third byte.
//!
//! The arithmetic here must stay identical in both tiers (a fork would drift
//! into a wrong value, not a slow path); every shape the inline path cannot
//! serve — a `ConsString`/`Rope`/`Sliced` receiver, a non-Number position —
//! jumps to the caller's `fallback` block (the narrow helper, which flattens
//! and applies `ToIntegerOrInfinity` exactly like the interpreter) or is
//! already routed there by the caller's gate.

use cranelift_codegen::ir::condcodes::{FloatCC, IntCC};
use cranelift_codegen::ir::immediates::Offset32;
use cranelift_codegen::ir::{Block, InstBuilder, MemFlagsData, Value, types};
use cranelift_frontend::FunctionBuilder;

use crux::string::JsString;

/// Emit the inline read from `string` (a gated String `Value`) at `position`
/// (a gated Number `Value`) in the builder's current block. Returns the
/// `result` block, carrying one `I64` block parameter with the NaN-boxed
/// result: the caller switches to it and delivers the value (per-step pushes
/// it on the call region; the optimizing tier assigns it). A receiver that is
/// not a leaf string jumps to `fallback` without touching the result.
pub(crate) fn emit_char_code_at_inline(
    builder: &mut FunctionBuilder,
    string: Value,
    position: Value,
    fallback: Block,
) -> Block {
    let flat = builder.create_block();
    let tag_check = builder.create_block();
    let small = builder.create_block();
    let probe = builder.create_block();
    builder.append_block_param(probe, types::I64); // units pointer
    builder.append_block_param(probe, types::I64); // length in code units
    let result = builder.create_block();
    builder.append_block_param(result, types::I64);

    // The `JsString` data pointer from the NaN-boxed String `Value` (the same
    // payload-shift-plus-`GCBOX_DATA_OFFSET` scheme as an Object).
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
    let ptr = builder.ins().load(
        types::I64,
        MemFlagsData::new(),
        str_ptr,
        Offset32::new(JsString::FLAT_PTR_OFFSET as i32),
    );
    let len = builder.ins().load(
        types::I64,
        MemFlagsData::new(),
        str_ptr,
        Offset32::new(JsString::FLAT_LEN_OFFSET as i32),
    );
    builder.ins().jump(probe, &[ptr.into(), len.into()]);
    builder.seal_block(flat);

    builder.switch_to_block(small);
    let small_len = builder.ins().load(
        types::I8,
        MemFlagsData::new(),
        str_ptr,
        Offset32::new(JsString::SMALL_LEN_OFFSET as i32),
    );
    let len = builder.ins().uextend(types::I64, small_len);
    let ptr = builder
        .ins()
        .iadd_imm_s(str_ptr, JsString::SMALL_UNITS_OFFSET as i64);
    builder.ins().jump(probe, &[ptr.into(), len.into()]);
    builder.seal_block(small);

    builder.switch_to_block(probe);
    builder.seal_block(probe);
    let ptr = builder.block_params(probe)[0];
    let len = builder.block_params(probe)[1];

    // ToIntegerOrInfinity of the Number position: truncate toward zero and
    // map NaN to +0 (the saturating integer conversions answer NaN
    // themselves, so the select is the spec's +0).
    let num = builder
        .ins()
        .bitcast(types::F64, MemFlagsData::new(), position);
    let zero = builder.ins().f64const(0.0);
    let trunc_i = builder.ins().fcvt_to_sint_sat(types::I64, num);
    let trunc = builder.ins().fcvt_from_sint(types::F64, trunc_i);
    let nan = builder.ins().fcmp(FloatCC::NotEqual, num, num);
    let trunc = builder.ins().select(nan, zero, trunc);

    let len_f = crate::index_gate::number_from_index(builder, len);
    let non_negative = builder.ins().fcmp(FloatCC::GreaterThanOrEqual, trunc, zero);
    let below = builder.ins().fcmp(FloatCC::LessThan, trunc, len_f);
    let in_bounds = builder.ins().band(non_negative, below);
    let hit = builder.create_block();
    let miss = builder.create_block();
    builder.ins().brif(in_bounds, hit, &[], miss, &[]);

    builder.switch_to_block(hit);
    let k = crate::index_gate::index_from_number(builder, trunc);
    let byte_offset = builder.ins().ishl_imm_u(k, 1);
    let addr = builder.ins().iadd(ptr, byte_offset);
    let unit = builder
        .ins()
        .load(types::I16, MemFlagsData::new(), addr, Offset32::new(0));
    let unit = builder.ins().uextend(types::I64, unit);
    let number = builder.ins().fcvt_from_sint(types::F64, unit);
    // A code unit is a finite integer in `[0, 65535]`, so the double's top 16
    // bits can never be `TAG_PREFIX` — no NaN-boxing canonicalization needed.
    let bits = builder
        .ins()
        .bitcast(types::I64, MemFlagsData::new(), number);
    builder.ins().jump(result, &[bits.into()]);
    builder.seal_block(hit);

    builder.switch_to_block(miss);
    let nan_bits = builder
        .ins()
        .iconst(types::I64, crux::value::CANON_NAN as i64);
    builder.ins().jump(result, &[nan_bits.into()]);
    builder.seal_block(miss);

    builder.seal_block(result);
    result
}
