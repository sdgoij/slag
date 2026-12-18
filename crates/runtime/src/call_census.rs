//! Call-path census (`SLAG_CALL_CENSUS`): process-wide counters for the
//! phase-6 call lanes. Instrument only: when the variable is unset (or zero)
//! every counter site costs one cached-bool branch, and nothing changes what
//! the paths do.

use std::cell::Cell;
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
pub(crate) const NESTED_NO_FUNCTION: usize = 13;
pub(crate) const NESTED_DEBUG: usize = 14;
pub(crate) const NESTED_NON_ECMA: usize = 15;
pub(crate) const NESTED_BOUND_UNWRAP: usize = 16;
pub(crate) const NESTED_REALM_TERM: usize = 17;
pub(crate) const NESTED_RESUMABLE: usize = 18;
pub(crate) const NESTED_CLASS: usize = 19;
pub(crate) const NESTED_NO_RECORD: usize = 20;
pub(crate) const NESTED_TAIL: usize = 21;
pub(crate) const NESTED_SUPER: usize = 22;
pub(crate) const NESTED_SUSPEND: usize = 23;
pub(crate) const NESTED_INELIGIBLE: usize = 24;
pub(crate) const NESTED_ERROR: usize = 25;
pub(crate) const CTOR_NO_FUNCTION: usize = 26;
pub(crate) const CTOR_DEBUG: usize = 27;
pub(crate) const CTOR_NON_ECMA: usize = 28;
pub(crate) const CTOR_BOUND: usize = 29;
pub(crate) const CTOR_REALM_TERM: usize = 30;
pub(crate) const CTOR_RESUMABLE: usize = 31;
pub(crate) const CTOR_LEXICAL: usize = 32;
pub(crate) const CTOR_METHOD: usize = 33;
pub(crate) const CTOR_FIELD_INIT: usize = 34;
// Slot 35 (`ctor_derived`) is retired: derived constructors now run on the
// nested construct lane. Slots 36, 37, and 52 are retired too (`ctor_fields`,
// `ctor_private_methods`, `ctor_decorators`); their names stay in `NAMES` so
// the printed schema keeps its indices.
pub(crate) const CTOR_ENV_AST: usize = 38;
pub(crate) const CTOR_ENV_IR: usize = 39;
pub(crate) const CTOR_INELIGIBLE: usize = 40;
pub(crate) const CTOR_NO_RECORD: usize = 41;
pub(crate) const CTOR_ERROR: usize = 42;
pub(crate) const POOL_CALL_VM_FALLBACK: usize = 43;
pub(crate) const POOL_CALL_BOUND_FORWARD: usize = 44;
pub(crate) const POOL_CALL_HOST: usize = 45;
pub(crate) const POOL_CTOR_CERT: usize = 46;
pub(crate) const POOL_CTOR_SLOW: usize = 47;
pub(crate) const POOL_ASYNC: usize = 48;
pub(crate) const POOL_EVAL: usize = 49;
pub(crate) const POOL_MODULE: usize = 50;
pub(crate) const POOL_LEAF: usize = 51;
pub(crate) const POOL_CALL_CALLBACK: usize = 53;
pub(crate) const POOL_CALL_APPLY: usize = 54;
pub(crate) const HOST_NESTED_OK: usize = 55;
pub(crate) const HOST_NESTED_FAIL: usize = 56;
pub(crate) const HOST_LEAF_ACTIVE: usize = 57;

const NAMES: [&str; 58] = [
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
    "nested_no_function",
    "nested_debug",
    "nested_non_ecma",
    "nested_bound_unwrap",
    "nested_realm_term",
    "nested_resumable",
    "nested_class",
    "nested_no_record",
    "nested_tail",
    "nested_super",
    "nested_suspend",
    "nested_ineligible",
    "nested_error",
    "ctor_no_function",
    "ctor_debug",
    "ctor_non_ecma",
    "ctor_bound",
    "ctor_realm_term",
    "ctor_resumable",
    "ctor_lexical",
    "ctor_method",
    "ctor_field_init",
    "ctor_derived",
    "ctor_fields",
    "ctor_private_methods",
    "ctor_env_ast",
    "ctor_env_ir",
    "ctor_ineligible",
    "ctor_no_record",
    "ctor_error",
    "pool_call_vm_fallback",
    "pool_call_bound_forward",
    "pool_call_host",
    "pool_ctor_cert",
    "pool_ctor_slow",
    "pool_async",
    "pool_eval",
    "pool_module",
    "pool_leaf",
    "ctor_decorators",
    "pool_call_callback",
    "pool_call_apply",
    "host_nested_ok",
    "host_nested_fail",
    "host_leaf_active",
];

static COUNTS: [AtomicU64; NAMES.len()] = [const { AtomicU64::new(0) }; NAMES.len()];

/// The class of the call that is about to enter `call_inner`: 0 is an origin
/// without a marker (host/builtin/getter/callback), 1 a VM call site's
/// fallback from the nested lanes, 2 a bound function forwarding to its target.
pub(crate) const ORIGIN_HOST: u8 = 0;
pub(crate) const ORIGIN_VM_FALLBACK: u8 = 1;
pub(crate) const ORIGIN_BOUND_FORWARD: u8 = 2;
pub(crate) const ORIGIN_CALLBACK: u8 = 3;
pub(crate) const ORIGIN_APPLY: u8 = 4;

thread_local! {
    static CALL_ORIGIN: Cell<u8> = const { Cell::new(ORIGIN_HOST) };
}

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

/// Tag the next `call_inner` entry with its caller class.
#[inline]
pub(crate) fn mark_call_origin(origin: u8) {
    if enabled() {
        CALL_ORIGIN.with(|cell| cell.set(origin));
    }
}

/// Consume the origin tag an enclosing call site set, if any.
#[inline]
pub(crate) fn take_call_origin() -> u8 {
    if enabled() {
        CALL_ORIGIN.with(|cell| cell.replace(ORIGIN_HOST))
    } else {
        ORIGIN_HOST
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
