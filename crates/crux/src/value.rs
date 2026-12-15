//! ECMAScript language values (spec 6.1), NaN-boxed into a single machine
//! word (PLAN Phase 18 performance milestone).

use std::fmt;
use std::rc::Rc;

use crate::bigint::BigInt;
use crate::function::Function;
use crate::handle::Handle;
use crate::heap::{Gc, GcAny, Trace};
use crate::object::JsObject;
use crate::string::JsString;
use crate::symbol::Symbol;

/// A value is *tagged* when its top 16 bits are `0x7FF8` — a quiet NaN whose
/// payload bits 50-48 are zero. The tag occupies bits 47-44 and the payload
/// bits 43-0 (an `Rc` pointer for heap values, stored shifted right 4 — the
/// allocation is 16-byte aligned, so this recovers the full 48-bit address
/// space). Every other bit pattern is a double, stored exactly: signaling
/// NaNs and quiet NaNs with bits 50-48 non-zero survive as-is. A quiet NaN
/// whose top 16 bits are exactly `0x7FF8` collides with the tag region and is
/// canonicalized to `0x7FF9_0000_0000_0000` on box; JS cannot observe a NaN
/// payload, so this is unobservable.
/// The tag-region mask and prefix: a value is a double iff its top 16 bits
/// are not `TAG_PREFIX` (`bits & TAG_MASK != TAG_PREFIX`). Public for the JIT
/// crate's inline tag checks — the NaN-boxing layout is frozen, so these are
/// a stable ABI constant.
pub const TAG_MASK: u64 = 0xFFFF_0000_0000_0000;
pub const TAG_PREFIX: u64 = 0x7FF8_0000_0000_0000;
/// The canonical quiet-NaN payload a colliding double boxes as. Public for the
/// JIT's inline TypedArray float read, which loads raw buffer bytes and must
/// apply the same rewrite `Value::Number` does on box — a stored `f64::NAN`
/// (`0x7FF8…`) would otherwise read back as `Value::Undefined`.
pub const CANON_NAN: u64 = 0x7FF9_0000_0000_0000;
/// The low 44 bits of a heap value's NaN-boxing payload (the box address >> 4
/// after the tag). Public for the JIT crate's inline object-pointer
/// extraction — the NaN-boxing layout is frozen.
pub const PAYLOAD_MASK: u64 = (1 << 44) - 1;

const TAG_UNDEFINED: u64 = 0;
const TAG_NULL: u64 = 1;
const TAG_FALSE: u64 = 2;
const TAG_TRUE: u64 = 3;
pub const TAG_BIGINT: u64 = 4;
/// The String tag (public for the JIT crate's inline string-string `Add`
/// fast path — the NaN-boxing layout is frozen).
pub const TAG_STRING: u64 = 5;
pub const TAG_SYMBOL: u64 = 6;
/// The Object tag (public for the JIT crate's inline member-cell probe — the
/// NaN-boxing layout is frozen).
pub const TAG_OBJECT: u64 = 7;
/// The Function tag (public for the JIT crate's compiled `CallApply` fast
/// path — the NaN-boxing layout is frozen).
pub const TAG_FUNCTION: u64 = 8;
/// The frame-slot TDZ marker (tag 9 in the reserved range): a `let`-like
/// binding before its `InitLocal`. It lives only in VM frames; every frame
/// access checks it before the value can reach user-visible ops, so it never
/// escapes (and `kind()`'s reserved-tag `unreachable!` stays unreachable).
const TAG_UNINITIALIZED: u64 = 9;
/// The dense-array hole marker (tag 10 in the reserved range): the element
/// slot of an array with an absent index. A dense buffer stores plain
/// `Value`s (position == index), so a hole must be encoded in-band; tag 10
/// is otherwise unused and no observable value can carry it (the Number
/// constructor canonicalizes doubles whose top 16 bits are `TAG_PREFIX`, and
/// no tagged value uses tag 10), so `kind()`'s reserved-tag `unreachable!`
/// stays unreachable — every dense-buffer reader filters holes first.
const TAG_HOLE: u64 = 10;
/// The inline-small-integer Number tag (tag 11 in the reserved range). Not
/// emitted yet — every Number still boxes as a double — but reserved so the
/// JIT's inline number paths can be made smi-aware before the representation
/// flip that will start using it.
pub const TAG_SMI: u64 = 11;

/// The NaN-boxing prefix plus the tag nibble (bits 63-44): the tag lives in
/// bits 47-44, so a smi test needs this wider mask, not `TAG_MASK`.
pub const SMI_MASK: u64 = 0xFFFF_F000_0000_0000;
/// The full high-word prefix of a smi (`TAG_PREFIX | (TAG_SMI << 44)`), so the
/// smi test is one mask and one compare. Public for the JIT's inline checks.
pub const SMI_PREFIX: u64 = TAG_PREFIX | (TAG_SMI << 44);

/// The raw bits of the frame-slot TDZ / unset-inline-field marker (tag 9 in
/// the reserved range): `TAG_PREFIX | (9 << 44)`. `pub` so the JIT's inline
/// `in_fields` hole test compares against the frozen pattern with one load
/// and one exact-bits compare.
pub const UNINITIALIZED_BITS: u64 = TAG_PREFIX | (TAG_UNINITIALIZED << 44);

/// The raw bits of the dense-array hole marker (tag 10 in the reserved
/// range): `TAG_PREFIX | (10 << 44)`. `pub` so the JIT's inline dense-element
/// read filters holes against the frozen pattern.
pub const HOLE_BITS: u64 = TAG_PREFIX | (TAG_HOLE << 44);

/// An ECMAScript language value (spec 6.1).
///
/// NaN-boxed: a double when the top 16 bits are not `0x7FF8`, otherwise a tag
/// plus payload (see the layout note above). Heap values store the box base
/// pointer of a GC handle; the collector owns the memory, so there is no
/// refcount bookkeeping — `Clone` is a plain pointer copy. (Making `Value`
/// `Copy` is the GC-5 perf unlock; the flip keeps it `Clone` to avoid
/// churning every `.clone()` site.)
/// `PartialEq` preserves the derived-enum semantics: `Number` compares via
/// `f64::eq` (`NaN != NaN`), objects via their id equality.
#[repr(transparent)]
#[derive(Clone, Copy)]
pub struct Value(u64, std::marker::PhantomData<Rc<()>>);

// The box holds raw `Rc` pointers, so it must not cross threads (the refcount
// is not atomic) — matching the `Rc`-based enum it replaces.

/// The logical variant of a value, mirroring the pre-NaN-boxing enum so
/// `match value.kind()` keeps the old arm shapes (with `ValueKind::` in place
/// of `Value::` in patterns). The heap variants hold clones of the handles.
#[derive(Debug, Clone, PartialEq)]
pub enum ValueKind {
    Undefined,
    Null,
    Boolean(bool),
    Number(f64),
    BigInt(Handle<BigInt>),
    String(Handle<JsString>),
    Symbol(Handle<Symbol>),
    Object(Handle<JsObject>),
    Function(Handle<Function>),
}

#[allow(non_snake_case, non_upper_case_globals)]
impl Value {
    // Constructors keep the pre-NaN-boxing variant spellings so the ~4,500
    // construction sites compile unchanged (clippy wants snake_case).
    pub const Undefined: Value =
        Value(TAG_PREFIX | (TAG_UNDEFINED << 44), std::marker::PhantomData);
    pub const Null: Value = Value(TAG_PREFIX | (TAG_NULL << 44), std::marker::PhantomData);

    /// The frame-slot TDZ / unset-inline-field marker (see
    /// [`crate::value::TAG_UNINITIALIZED`]). A stored property value can
    /// never equal it (the Number constructor canonicalizes doubles whose
    /// top 16 bits are `TAG_PREFIX` away, and no tagged value uses tag 9),
    /// so an `in_fields` slot holding it means "never written".
    pub const fn uninitialized() -> Value {
        Value(UNINITIALIZED_BITS, std::marker::PhantomData)
    }

    pub fn is_uninitialized(&self) -> bool {
        !self.is_double() && self.tag() == TAG_UNINITIALIZED
    }

    /// The dense-array hole marker (see [`HOLE_BITS`]).
    pub const fn hole() -> Value {
        Value(HOLE_BITS, std::marker::PhantomData)
    }

    /// Whether this value is the dense-array hole marker. A dense buffer must
    /// filter holes before `kind()`: the tag is reserved and would panic.
    #[inline]
    pub fn is_hole(&self) -> bool {
        self.0 == HOLE_BITS
    }

    #[inline]
    pub fn Boolean(b: bool) -> Value {
        let tag = if b { TAG_TRUE } else { TAG_FALSE };
        Value(TAG_PREFIX | (tag << 44), std::marker::PhantomData)
    }

    /// Always a double. [`Value::smi`], `as_smi` and the JIT's `is_smi` are
    /// scaffolding for a future representation flip; boxing whole numbers here
    /// measured ~25% slower on an integer loop, so nothing produces an smi.
    #[inline]
    pub fn Number(n: f64) -> Value {
        let bits = n.to_bits();
        // Colliding quiet NaNs (top 16 bits 0x7FF8) would read as a tag.
        let bits = if bits & TAG_MASK == TAG_PREFIX {
            CANON_NAN
        } else {
            bits
        };
        Value(bits, std::marker::PhantomData)
    }

    /// An inline 32-bit integer Number.
    #[inline]
    pub const fn smi(n: i32) -> Value {
        Value(
            TAG_PREFIX | (TAG_SMI << 44) | (n as u32 as u64),
            std::marker::PhantomData,
        )
    }

    pub fn BigInt(h: Handle<BigInt>) -> Value {
        Value::box_heap(TAG_BIGINT, h)
    }

    pub fn String(h: Handle<JsString>) -> Value {
        Value::box_heap(TAG_STRING, h)
    }

    pub fn Symbol(h: Handle<Symbol>) -> Value {
        Value::box_heap(TAG_SYMBOL, h)
    }

    pub fn Object(h: Handle<JsObject>) -> Value {
        Value::box_heap(TAG_OBJECT, h)
    }

    pub fn Function(h: Handle<Function>) -> Value {
        Value::box_heap(TAG_FUNCTION, h)
    }

    /// Leak one strong ref into the box and store its pointer in the payload.
    ///
    /// The payload is only 44 bits, so the pointer is stored shifted right 4:
    /// the `GcBox` allocation base is 16-byte aligned, which recovers a full
    /// 48-bit address space.
    fn box_heap<T: Trace>(tag: u64, h: Handle<T>) -> Value {
        let ptr = h.box_ptr() as u64;
        debug_assert!(
            ptr & 0xF == 0,
            "heap value is not 16-byte aligned (the payload shift would lose bits)"
        );
        debug_assert!(
            (ptr >> 4) & !PAYLOAD_MASK == 0,
            "pointer exceeds the 48-bit payload"
        );
        Value(
            TAG_PREFIX | (tag << 44) | ((ptr >> 4) & PAYLOAD_MASK),
            std::marker::PhantomData,
        )
    }

    #[inline]
    fn tag(&self) -> u64 {
        (self.0 >> 44) & 0xF
    }

    #[inline]
    fn payload(&self) -> u64 {
        self.0 & PAYLOAD_MASK
    }

    /// The payload bits of a heap value — the leaked Rc pointer (shifted),
    /// the raw identity of the underlying allocation. `None` for a double
    /// (whose bits are not a payload). The runtime compares heap-value
    /// identity without dereferencing (Cut 35 slice 12's slot-callee leaf
    /// cache); sound because the comparison only ever sees live values, and
    /// two live allocations never share an address.
    #[inline]
    pub fn heap_payload(&self) -> Option<u64> {
        if self.is_double() {
            None
        } else {
            Some(self.0 & PAYLOAD_MASK)
        }
    }

    /// If `bits` is a tagged heap value (an encoded box pointer), the box
    /// address; `None` for doubles and the non-heap tags. The conservative
    /// native-stack scan (heap.rs) uses this to recognize `Value` locals
    /// whose payload is the only reference to a box.
    #[inline]
    pub(crate) fn encoded_box_address(bits: u64) -> Option<usize> {
        if bits & TAG_MASK == TAG_PREFIX {
            let tag = (bits >> 44) & 0xF;
            if (TAG_BIGINT..=TAG_FUNCTION).contains(&tag) {
                return Some(((bits & PAYLOAD_MASK) << 4) as usize);
            }
        }
        None
    }

    /// Whether the bits hold a double (anything outside the tag region).
    #[inline]
    fn is_double(&self) -> bool {
        Self::bits_are_double(self.0)
    }

    /// The raw NaN-boxed bits (the whole `u64`), for JIT codegen and any
    /// other consumer that needs the boxed representation.
    #[inline]
    pub fn bits(&self) -> u64 {
        self.0
    }

    /// Reconstruct a value from raw NaN-boxed bits (the inverse of
    /// [`Value::bits`]). No canonicalization: a tag-region pattern is
    /// preserved as-is, so the result may be a tag value or a NaN whose bits
    /// collide with the tag region. Use [`Value::Number`] when constructing a
    /// Number from an `f64`.
    #[inline]
    pub fn from_bits(bits: u64) -> Value {
        Value(bits, std::marker::PhantomData)
    }

    /// Whether the raw bits hold a double (anything outside the tag region).
    /// The JIT's inline tag check.
    #[inline]
    pub fn bits_are_double(bits: u64) -> bool {
        bits & TAG_MASK != TAG_PREFIX
    }

    /// Reconstruct the handle from the boxed pointer (a plain cast — the
    /// collector owns the box, so there is no refcount to manage).
    #[inline]
    unsafe fn take_ref<T: Trace>(&self, tag: u64) -> Option<Handle<T>> {
        // A double's bits 47-44 can collide with a heap tag (e.g. 65.0 reads
        // as TAG_BIGINT), so the tag check alone is not enough: only tagged
        // (non-double) bit patterns hold a valid payload pointer.
        if !self.is_double() && self.tag() == tag {
            // SAFETY: the payload was written by `box_heap` and holds a live
            // box pointer (the rooting discipline keeps every encoded value
            // reachable from a root while it is observable).
            Some(unsafe { Gc::from_box_ptr((self.payload() << 4) as usize) })
        } else {
            None
        }
    }

    /// The logical variant (cloned handles for heap values).
    #[inline]
    pub fn kind(&self) -> ValueKind {
        if self.is_double() {
            ValueKind::Number(f64::from_bits(self.0))
        } else {
            match self.tag() {
                TAG_UNDEFINED => ValueKind::Undefined,
                TAG_NULL => ValueKind::Null,
                TAG_FALSE => ValueKind::Boolean(false),
                TAG_TRUE => ValueKind::Boolean(true),
                TAG_BIGINT => ValueKind::BigInt(unsafe { self.take_ref(TAG_BIGINT) }.unwrap()),
                TAG_STRING => ValueKind::String(unsafe { self.take_ref(TAG_STRING) }.unwrap()),
                TAG_SYMBOL => ValueKind::Symbol(unsafe { self.take_ref(TAG_SYMBOL) }.unwrap()),
                TAG_OBJECT => ValueKind::Object(unsafe { self.take_ref(TAG_OBJECT) }.unwrap()),
                TAG_FUNCTION => {
                    ValueKind::Function(unsafe { self.take_ref(TAG_FUNCTION) }.unwrap())
                }
                TAG_SMI => ValueKind::Number(self.payload() as u32 as i32 as f64),
                _ => unreachable!("reserved tag"),
            }
        }
    }

    #[inline]
    pub fn is_undefined(&self) -> bool {
        !self.is_double() && self.tag() == TAG_UNDEFINED
    }

    #[inline]
    pub fn is_null(&self) -> bool {
        !self.is_double() && self.tag() == TAG_NULL
    }

    #[inline]
    pub fn is_boolean(&self) -> bool {
        !self.is_double() && matches!(self.tag(), TAG_FALSE | TAG_TRUE)
    }

    #[inline]
    pub fn is_number(&self) -> bool {
        self.is_double() || self.is_smi()
    }

    #[inline]
    pub fn is_smi(&self) -> bool {
        !self.is_double() && self.tag() == TAG_SMI
    }

    #[inline]
    pub fn is_bigint(&self) -> bool {
        !self.is_double() && self.tag() == TAG_BIGINT
    }

    #[inline]
    pub fn is_string(&self) -> bool {
        !self.is_double() && self.tag() == TAG_STRING
    }

    #[inline]
    pub fn is_symbol(&self) -> bool {
        !self.is_double() && self.tag() == TAG_SYMBOL
    }

    #[inline]
    pub fn is_object(&self) -> bool {
        !self.is_double() && self.tag() == TAG_OBJECT
    }

    #[inline]
    pub fn is_function(&self) -> bool {
        !self.is_double() && self.tag() == TAG_FUNCTION
    }

    #[inline]
    pub fn as_number(&self) -> Option<f64> {
        if self.is_double() {
            Some(f64::from_bits(self.0))
        } else if self.is_smi() {
            Some(self.payload() as u32 as i32 as f64)
        } else {
            None
        }
    }

    #[inline]
    pub fn as_smi(&self) -> Option<i32> {
        if self.is_smi() {
            Some(self.payload() as u32 as i32)
        } else {
            None
        }
    }

    pub fn as_boolean(&self) -> Option<bool> {
        if self.is_double() {
            return None;
        }
        match self.tag() {
            TAG_FALSE => Some(false),
            TAG_TRUE => Some(true),
            _ => None,
        }
    }

    #[inline]
    pub fn as_bigint(&self) -> Option<Handle<BigInt>> {
        unsafe { self.take_ref(TAG_BIGINT) }
    }

    #[inline]
    pub fn as_string(&self) -> Option<Handle<JsString>> {
        unsafe { self.take_ref(TAG_STRING) }
    }

    #[inline]
    pub fn as_symbol(&self) -> Option<Handle<Symbol>> {
        unsafe { self.take_ref(TAG_SYMBOL) }
    }

    /// The object handle when `self` is an Object value; `None` otherwise.
    /// Function values wrap their object side separately and report `None`.
    #[inline]
    pub fn as_object(&self) -> Option<Handle<JsObject>> {
        unsafe { self.take_ref(TAG_OBJECT) }
    }

    #[inline]
    pub fn as_function(&self) -> Option<Handle<Function>> {
        unsafe { self.take_ref(TAG_FUNCTION) }
    }
}

impl Trace for Value {
    /// Visit the boxed heap value (if any): decode the tag and forward to the
    /// typed handle's `Trace`, which re-erasures to a `GcAny` for the mark
    /// phase. Doubles and primitives have no edges.
    fn trace(&self, visit: &mut dyn FnMut(GcAny)) {
        if self.is_double() {
            return;
        }
        // SAFETY: the payload holds a live box pointer (see `take_ref`).
        unsafe {
            match self.tag() {
                TAG_BIGINT => {
                    Gc::<BigInt>::from_box_ptr((self.payload() << 4) as usize).trace(visit)
                }
                TAG_STRING => {
                    Gc::<JsString>::from_box_ptr((self.payload() << 4) as usize).trace(visit)
                }
                TAG_SYMBOL => {
                    Gc::<Symbol>::from_box_ptr((self.payload() << 4) as usize).trace(visit)
                }
                TAG_OBJECT => {
                    Gc::<JsObject>::from_box_ptr((self.payload() << 4) as usize).trace(visit)
                }
                TAG_FUNCTION => {
                    Gc::<Function>::from_box_ptr((self.payload() << 4) as usize).trace(visit)
                }
                _ => {}
            }
        }
    }
}

impl Trace for ValueKind {
    fn trace(&self, visit: &mut dyn FnMut(GcAny)) {
        match self {
            ValueKind::BigInt(h) => h.trace(visit),
            ValueKind::String(h) => h.trace(visit),
            ValueKind::Symbol(h) => h.trace(visit),
            ValueKind::Object(h) => h.trace(visit),
            ValueKind::Function(h) => h.trace(visit),
            _ => {}
        }
    }
}

impl PartialEq for Value {
    fn eq(&self, other: &Value) -> bool {
        self.kind() == other.kind()
    }
}

impl fmt::Debug for Value {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(&self.kind(), f)
    }
}

impl fmt::Display for Value {
    /// Diagnostics-only rendering; JavaScript string conversion is
    /// `convert::to_string`.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.kind() {
            ValueKind::Undefined => f.write_str("undefined"),
            ValueKind::Null => f.write_str("null"),
            ValueKind::Boolean(b) => write!(f, "{b}"),
            ValueKind::Number(n) => write!(f, "{n}"),
            ValueKind::BigInt(b) => write!(f, "{}", b.0),
            ValueKind::String(s) => write!(f, "{s}"),
            ValueKind::Symbol(s) => write!(f, "{}", crate::symbol::descriptive_string(&s)),
            ValueKind::Object(_) => f.write_str("[object Object]"),
            ValueKind::Function(fun) => match &fun.name {
                Some(name) => write!(f, "function {name}"),
                None => f.write_str("function"),
            },
        }
    }
}

/// The `Type` abstract operation (spec 7.2.1), as an indexable kind: `typeof`
/// answers one of eight constant strings, so a caller that must hand back a
/// `Value` can cache one arena box per kind instead of materializing the
/// constant on every evaluation.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum TypeOfKind {
    Undefined,
    Object,
    Boolean,
    Number,
    String,
    Function,
    Symbol,
    BigInt,
}

impl TypeOfKind {
    /// The string `typeof` answers for this kind (spec 13.5.3.2).
    pub fn name(self) -> &'static str {
        match self {
            TypeOfKind::Undefined => "undefined",
            TypeOfKind::Object => "object",
            TypeOfKind::Boolean => "boolean",
            TypeOfKind::Number => "number",
            TypeOfKind::String => "string",
            TypeOfKind::Function => "function",
            TypeOfKind::Symbol => "symbol",
            TypeOfKind::BigInt => "bigint",
        }
    }

    /// The cache slot for this kind.
    pub fn index(self) -> usize {
        self as usize
    }
}

/// The `Type` abstract operation (spec 7.2.1). Proxies over callable
/// functions report `function` like the spec's typeof.
pub fn type_of(value: &Value) -> &'static str {
    type_of_kind(value).name()
}

/// [`type_of`] as a [`TypeOfKind`], for a caller that caches the boxed string.
pub fn type_of_kind(value: &Value) -> TypeOfKind {
    if value.is_number() {
        return TypeOfKind::Number;
    }
    match value.tag() {
        TAG_UNDEFINED => TypeOfKind::Undefined,
        TAG_NULL => TypeOfKind::Object,
        TAG_FALSE | TAG_TRUE => TypeOfKind::Boolean,
        TAG_BIGINT => TypeOfKind::BigInt,
        TAG_STRING => TypeOfKind::String,
        TAG_SYMBOL => TypeOfKind::Symbol,
        TAG_FUNCTION => TypeOfKind::Function,
        TAG_OBJECT => match value.as_object() {
            Some(obj) => match &obj.kind {
                crate::object::ObjectKind::IsHTMLDDA => TypeOfKind::Undefined,
                crate::object::ObjectKind::Proxy(slots) if slots.callable.get() => {
                    TypeOfKind::Function
                }
                crate::object::ObjectKind::Host(ops) if ops.is_callable() => TypeOfKind::Function,
                _ => TypeOfKind::Object,
            },
            None => TypeOfKind::Object,
        },
        _ => unreachable!("reserved tag"),
    }
}

/// `IsCallable` (spec 7.2.3): function values and proxies whose target was
/// callable at creation (ProxyCreate, spec 10.5.15 step 10 — revocation
/// does not remove the proxy's [[Call]] internal method).
pub fn is_callable(value: &Value) -> bool {
    if value.is_function() {
        return true;
    }
    if let Some(obj) = value.as_object() {
        return match &obj.kind {
            crate::object::ObjectKind::IsHTMLDDA => true,
            crate::object::ObjectKind::Proxy(slots) => slots.callable.get(),
            crate::object::ObjectKind::Host(ops) => ops.is_callable(),
            _ => false,
        };
    }
    false
}

/// `IsConstructor` (spec 7.2.4): built-ins with a [[Construct]], ECMAScript
/// (non-arrow) functions, bound functions, and proxies whose target was a
/// constructor at creation.
pub fn is_constructor(value: &Value) -> bool {
    if value.is_function() {
        return value
            .as_function()
            .map(|function| function.is_constructor())
            .unwrap_or(false);
    }
    if let Some(obj) = value.as_object() {
        return match &obj.kind {
            crate::object::ObjectKind::Proxy(slots) => slots.constructible.get(),
            crate::object::ObjectKind::Host(ops) => ops.is_constructible(),
            _ => false,
        };
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    fn number(n: f64) -> Value {
        Value::Number(n)
    }

    #[test]
    fn type_of_all_variants() {
        assert_eq!(type_of(&Value::Undefined), "undefined");
        assert_eq!(type_of(&Value::Null), "object");
        assert_eq!(type_of(&Value::Boolean(true)), "boolean");
        assert_eq!(type_of(&number(1.0)), "number");
        assert_eq!(
            type_of(&Value::BigInt(Handle::new(BigInt::from(1)))),
            "bigint"
        );
        assert_eq!(
            type_of(&Value::String(Handle::new(JsString::from_utf8("x")))),
            "string"
        );
        assert_eq!(
            type_of(&Value::Symbol(Handle::new(Symbol::new(None)))),
            "symbol"
        );
        assert_eq!(
            type_of(&Value::Object(JsObject::ordinary_object_create(None))),
            "object"
        );
        assert_eq!(type_of(&Value::Function(Function::new(None))), "function");
    }

    #[test]
    fn primitives_are_not_callable_or_constructible() {
        for v in [
            Value::Undefined,
            Value::Null,
            Value::Boolean(false),
            number(0.0),
            Value::BigInt(Handle::new(BigInt::from(0))),
            Value::String(Handle::new(JsString::from_utf8(""))),
            Value::Symbol(Handle::new(Symbol::new(None))),
        ] {
            assert!(!is_callable(&v));
            assert!(!is_constructor(&v));
        }
    }

    #[test]
    fn display_for_diagnostics() {
        assert_eq!(Value::Undefined.to_string(), "undefined");
        assert_eq!(Value::Null.to_string(), "null");
        assert_eq!(Value::Boolean(true).to_string(), "true");
        assert_eq!(number(1.5).to_string(), "1.5");
        assert_eq!(
            Value::String(Handle::new(JsString::from_utf8("hi"))).to_string(),
            "hi"
        );
        assert_eq!(
            Value::Symbol(Handle::new(Symbol::new(Some(JsString::from_utf8("k"))))).to_string(),
            "Symbol(k)"
        );
    }

    #[test]
    fn numbers_round_trip_including_nan_and_negative_zero() {
        for n in [
            0.0,
            -0.0,
            1.5,
            -1e300,
            f64::INFINITY,
            f64::NEG_INFINITY,
            f64::NAN,
        ] {
            let v = Value::Number(n);
            assert!(v.is_number());
            let back = v.as_number().unwrap();
            if n.is_nan() {
                assert!(back.is_nan());
            } else {
                assert_eq!(back, n);
            }
        }
        assert_eq!(
            Value::Number(-0.0).as_number().unwrap().to_bits(),
            (-0.0f64).to_bits()
        );
        // Signaling NaNs and quiet NaNs outside the tag region survive as-is.
        for bits in [
            0x7FF0_0000_0000_0001u64,
            0x7FF9_0000_0000_0001u64,
            0xFFFF_FFFF_FFFF_FFFFu64,
        ] {
            let v = Value::Number(f64::from_bits(bits));
            assert!(v.is_number());
            assert_eq!(v.as_number().unwrap().to_bits(), bits);
        }
    }

    #[test]
    fn canonical_nan_is_never_mistagged() {
        // f64::NAN's bit pattern (0x7FF8_0000_0000_0000) is the undefined tag
        // region; boxing must canonicalize it so it unboxes as NaN, not a tag.
        let n = Value::Number(f64::NAN);
        assert!(n.is_number());
        assert!(n.as_number().unwrap().is_nan());
        assert_ne!(n.as_number().unwrap().to_bits(), f64::NAN.to_bits());
    }

    #[test]
    fn doubles_whose_bits_collide_with_a_tag_are_not_heap_values() {
        // A double's bits 47-44 can match a tag even though the value is a
        // plain number: 65.0 (0x4050_4000_0000_0000) reads as TAG_BIGINT, and
        // 100.0 (0x4059_0000_0000_0000) as TAG_STRING. The is_*/as_* tag
        // accessors must reject these — an unguarded as_bigint() would build
        // an Rc from the double's low 44 bits and crash on drop.
        for n in [65.0f64, 100.0, 64.0, 128.0, 2.0_f64.powi(52)] {
            let v = Value::Number(n);
            assert!(v.is_number(), "{n} must be a number");
            assert!(!v.is_null());
            assert!(!v.is_boolean());
            assert!(!v.is_bigint());
            assert!(!v.is_string());
            assert!(!v.is_symbol());
            assert!(!v.is_object());
            assert!(!v.is_function());
            assert!(v.as_boolean().is_none());
            assert!(v.as_bigint().is_none());
            assert!(v.as_string().is_none());
            assert!(v.as_symbol().is_none());
            assert!(v.as_object().is_none());
            assert!(v.as_function().is_none());
            assert_eq!(v.as_number(), Some(n));
        }
    }

    #[test]
    fn tags_round_trip() {
        assert!(Value::Undefined.is_undefined());
        assert!(!Value::Undefined.is_null());
        assert!(Value::Null.is_null());
        assert!(Value::Boolean(true).is_boolean());
        assert_eq!(Value::Boolean(true).as_boolean(), Some(true));
        assert_eq!(Value::Boolean(false).as_boolean(), Some(false));
        assert!(Value::Number(3.0).is_number());
        assert!(!Value::Number(3.0).is_object());

        let b = Value::BigInt(Handle::new(BigInt::from(7)));
        assert!(b.is_bigint());
        assert_eq!(b.as_bigint().unwrap().0, num_bigint::BigInt::from(7));

        let s = Value::String(Handle::new(JsString::from_utf8("x")));
        assert!(s.is_string());
        assert_eq!(*s.as_string().unwrap(), JsString::from_utf8("x"));

        let sym = Value::Symbol(Handle::new(Symbol::new(None)));
        assert!(sym.is_symbol());
        assert!(sym.as_symbol().is_some());

        let o = Value::Object(JsObject::ordinary_object_create(None));
        assert!(o.is_object());
        assert!(o.as_object().is_some());
        assert!(o.as_function().is_none());

        let f = Value::Function(Function::new(None));
        assert!(f.is_function());
        assert!(f.as_function().is_some());
        assert!(is_callable(&f));
        assert!(matches!(f.kind(), ValueKind::Function(_)));
    }

    #[test]
    fn values_are_copy_and_clones_share_the_payload() {
        let obj = JsObject::ordinary_object_create(None);
        let v = Value::Object(obj);
        // Value is Copy under the GC model: clones are copies, and the boxed
        // payload address is unchanged (there is no refcount to observe).
        let c = v;
        assert_eq!(v.heap_payload(), c.heap_payload());
        assert!(v.as_object().is_some());
        assert!(c.as_object().is_some());
    }

    #[test]
    fn bits_round_trip_and_raw_tag_checks() {
        // `bits`/`from_bits` are exact inverses for every value.
        for v in [
            Value::Undefined,
            Value::Null,
            Value::Boolean(false),
            Value::Boolean(true),
            Value::Number(0.0),
            Value::Number(-0.0),
            Value::Number(f64::NAN),
            Value::Number(3.5),
            Value::uninitialized(),
        ] {
            assert_eq!(Value::from_bits(v.bits()).bits(), v.bits());
        }
        // `Value::Number` boxes a double even for a whole number, so the smi
        // encoding is only reachable through `Value::smi`.
        assert!(Value::bits_are_double(Value::Number(1.0).bits()));
        assert!(!Value::Number(1.0).is_smi());
        assert_eq!(Value::Number(1.0).as_smi(), None);
        assert_eq!(Value::Number(1.0).as_number(), Some(1.0));
        assert!(Value::bits_are_double(Value::Number(3.5).bits()));
        assert!(Value::bits_are_double(Value::Number(-0.0).bits()));
        let smi = Value::smi(-7);
        assert!(smi.is_smi());
        assert_eq!(smi.as_smi(), Some(-7));
        assert_eq!(smi.as_number(), Some(-7.0));
        assert!(!Value::bits_are_double(smi.bits()));
        assert_eq!(Value::from_bits(smi.bits()).bits(), smi.bits());
        assert!(!Value::bits_are_double(Value::Undefined.bits()));
        assert!(!Value::bits_are_double(Value::Boolean(true).bits()));
        assert!(!Value::bits_are_double(Value::uninitialized().bits()));
        // `Value::Number` canonicalizes a tag-colliding quiet NaN, so the
        // constructed bits never read as a tag.
        assert!(Value::bits_are_double(Value::Number(f64::NAN).bits()));
        assert_eq!(Value::Number(f64::NAN).bits(), 0x7FF9_0000_0000_0000);
    }

    #[test]
    fn partial_eq_matches_enum_semantics() {
        assert_eq!(Value::Undefined, Value::Undefined);
        assert_ne!(Value::Undefined, Value::Null);
        assert_eq!(Value::Boolean(true), Value::Boolean(true));
        assert_ne!(Value::Boolean(true), Value::Boolean(false));
        assert_eq!(Value::Number(-0.0), Value::Number(0.0));
        assert_ne!(Value::Number(f64::NAN), Value::Number(f64::NAN));
        let a = JsObject::ordinary_object_create(None);
        assert_eq!(Value::Object(a), Value::Object(a));
        let b = JsObject::ordinary_object_create(None);
        assert_ne!(Value::Object(a), Value::Object(b));
    }
}
