//! Call-path census (`SLAG_CALL_CENSUS`): process-wide counters for the
//! phase-6 call lanes. Instrument only: when the variable is unset (or zero)
//! every counter site costs one cached-bool branch, and nothing changes what
//! the paths do.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};

pub(crate) const STEP_LEAF: usize = 0;
pub(crate) const REG_LEAF: usize = 1;
pub(crate) const JIT_LEAF: usize = 2;
pub(crate) const INLINE_PUSH_OK: usize = 3;
pub(crate) const INLINE_PUSH_FAIL: usize = 4;
pub(crate) const CERT_NESTED_OK: usize = 5;
pub(crate) const CERT_NESTED_FAIL: usize = 6;
pub(crate) const POOL_TAKE: usize = 7;
pub(crate) const POOL_RETURN: usize = 8;
pub(crate) const NESTED_OK: usize = 9;
pub(crate) const NESTED_FAIL: usize = 10;
pub(crate) const NESTED_CONSTRUCT_OK: usize = 11;
pub(crate) const NESTED_CONSTRUCT_FAIL: usize = 12;

const NAMES: [&str; 13] = [
    "step_leaf",
    "reg_leaf",
    "jit_leaf",
    "inline_push_ok",
    "inline_push_fail",
    "cert_nested_ok",
    "cert_nested_fail",
    "pool_take",
    "pool_return",
    "nested_ok",
    "nested_fail",
    "nested_construct_ok",
    "nested_construct_fail",
];

static COUNTS: [AtomicU64; NAMES.len()] = [const { AtomicU64::new(0) }; NAMES.len()];

/// Whether the census is armed. A once-read flag: the default path pays the
/// cached load and one predictable branch.
#[inline]
pub(crate) fn enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        std::env::var("SLAG_CALL_CENSUS").ok().is_some_and(|value| {
            let value = value.trim();
            !value.is_empty() && value != "0"
        })
    })
}

#[inline]
pub(crate) fn count(slot: usize) {
    if enabled() {
        COUNTS[slot].fetch_add(1, Ordering::Relaxed);
    }
}

/// Print the cumulative census as one `call-census` line.
pub(crate) fn dump() {
    if !enabled() {
        return;
    }
    print!("call-census");
    for (name, count) in NAMES.iter().zip(COUNTS.iter()) {
        print!("\t{name}={}", count.load(Ordering::Relaxed));
    }
    println!();
}
