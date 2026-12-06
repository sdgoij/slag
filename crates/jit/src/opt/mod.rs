//! The optimizing front end: a JS-level SSA control-flow IR, its builder and
//! verifier, and — later — the lift out of the interpreter's `Step` stream and
//! the passes that specialize a body.
//!
//! The module is deliberately Cranelift-free: the lowering lives in
//! `crate::opt_lower`, so the IR and its passes can be tested without a
//! backend. See `.notes/archive/perf/optimizing-tier-impl.md` for the layering and the
//! increment plan.
//!
//! Status: I0–I2 (the IR core, the lift, the lowering) plus the fold + DCE
//! pass pipeline.

pub mod builder;
pub mod census;
pub mod ir;
pub mod lift;
pub mod live;
pub mod pass;
pub mod print;
pub mod verify;

pub use ir::{BlockId, Effects, Function, Heap, Imm, Inst, Op, Term, Type, ValueId};

/// Whether an element key proven an int32 rides in its i32 register into the
/// dense/typed element read instead of being materialized as a `Value` and
/// re-canonicalized. `SLAG_ELEM_INT=0` disables both halves (the key keeps its
/// `Value` form) — the same-binary seam for measuring the lane.
pub(crate) fn elem_int_enabled() -> bool {
    use std::sync::OnceLock;
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        std::env::var("SLAG_ELEM_INT")
            .map(|value| value != "0")
            .unwrap_or(true)
    })
}

/// Whether the int32 comparison lane runs: an ordering/equality compare whose
/// operands are both `Int` lowers to an `icmp` instead of converting both to
/// f64, and `narrow` keeps the operands typed `Int` so the lane can fire.
/// `SLAG_INT_CMP=0` disables both halves — the same-binary seam for measuring
/// the lane's marginal effect.
pub(crate) fn int_cmp_enabled() -> bool {
    use std::sync::OnceLock;
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        std::env::var("SLAG_INT_CMP")
            .map(|value| value != "0")
            .unwrap_or(true)
    })
}

/// Whether the member guard's chain probe skips its object/function gate: the
/// guard's slow path already proved `is_plain_object`, so the receiver cannot
/// be a Function and the probe can start directly at the pointer it holds.
/// `SLAG_CHAIN_SLIM=0` makes the probe rebuild the full gate — the same-binary
/// seam for measuring the slim entry.
pub(crate) fn chain_slim_enabled() -> bool {
    use std::sync::OnceLock;
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        std::env::var("SLAG_CHAIN_SLIM")
            .map(|value| value != "0")
            .unwrap_or(true)
    })
}
