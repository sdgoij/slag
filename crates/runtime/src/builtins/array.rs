//! The Array built-in (spec ch. 23.1): the constructor, the statics
//! (`isArray`/`of`/`from`/`fromAsync`), the full prototype surface, the
//! array iterator, and the `%Array.prototype%` link-up of runtime-created
//! arrays (literals, `Object.entries` pairs, RegExp match arrays, ...).

use std::cell::RefCell;
use std::rc::Rc;

use crux::convert::{
    require_object_coercible, to_boolean, to_integer_or_infinity, to_length, to_number, to_uint32,
};
use crux::error::{ErrorKind, JsError};
use crux::function::{Function, NativeFn};
use crux::handle::Handle;
use crux::heap::{GcAny, Trace};
use crux::object::{JsObject, ObjectKind};
use crux::ops::{is_strictly_equal, same_value_zero};
use crux::property::{PropertyDescriptor, PropertyKey};
use crux::string::{JsString, append_units};
use crux::value::{Value, ValueKind, is_callable};

use crate::agent::Agent;
use crate::context::{as_object, get_property};
use crate::expr::{IteratorRecord, get_method};
use crate::promise::PromiseCapability;
use crate::realm::Realm;

const ARRAY: &str = "%Array%";
const ARRAY_PROTO: &str = "%Array.prototype%";
const IS_ARRAY: &str = "%Array.isArray%";
const OF: &str = "%Array.of%";
const FROM: &str = "%Array.from%";
const FROM_ASYNC: &str = "%Array.fromAsync%";
const AT: &str = "%Array.prototype.at%";
const CONCAT: &str = "%Array.prototype.concat%";
const COPY_WITHIN: &str = "%Array.prototype.copyWithin%";
const ENTRIES: &str = "%Array.prototype.entries%";
const EVERY: &str = "%Array.prototype.every%";
const FILL: &str = "%Array.prototype.fill%";
const FILTER: &str = "%Array.prototype.filter%";
const FIND: &str = "%Array.prototype.find%";
const FIND_INDEX: &str = "%Array.prototype.findIndex%";
const FIND_LAST: &str = "%Array.prototype.findLast%";
const FIND_LAST_INDEX: &str = "%Array.prototype.findLastIndex%";
const FLAT: &str = "%Array.prototype.flat%";
const FLAT_MAP: &str = "%Array.prototype.flatMap%";
const FOR_EACH: &str = "%Array.prototype.forEach%";
const INCLUDES: &str = "%Array.prototype.includes%";
const INDEX_OF: &str = "%Array.prototype.indexOf%";
const JOIN: &str = "%Array.prototype.join%";
const KEYS: &str = "%Array.prototype.keys%";
const LAST_INDEX_OF: &str = "%Array.prototype.lastIndexOf%";
const MAP: &str = "%Array.prototype.map%";
const POP: &str = "%Array.prototype.pop%";
const PUSH: &str = "%Array.prototype.push%";
const REDUCE: &str = "%Array.prototype.reduce%";
const REDUCE_RIGHT: &str = "%Array.prototype.reduceRight%";
const REVERSE: &str = "%Array.prototype.reverse%";
const SHIFT: &str = "%Array.prototype.shift%";
const SLICE: &str = "%Array.prototype.slice%";
const SOME: &str = "%Array.prototype.some%";
const SORT: &str = "%Array.prototype.sort%";
const SPLICE: &str = "%Array.prototype.splice%";
const TO_LOCALE_STRING: &str = "%Array.prototype.toLocaleString%";
const TO_REVERSED: &str = "%Array.prototype.toReversed%";
const TO_SORTED: &str = "%Array.prototype.toSorted%";
const TO_SPLICED: &str = "%Array.prototype.toSpliced%";
const TO_STRING: &str = "%Array.prototype.toString%";
const UNSHIFT: &str = "%Array.prototype.unshift%";
const VALUES: &str = "%Array.prototype.values%";
const WITH: &str = "%Array.prototype.with%";
const ITERATOR: &str = "%Array.prototype[Symbol.iterator]%";
const SPECIES: &str = "%Array.prototype[Symbol.species]%";
const ARRAY_ITERATOR: &str = "%ArrayIteratorPrototype%";
const ARRAY_ITERATOR_NEXT: &str = "%ArrayIteratorPrototype.next%";

/// The [[ArrayIterationKind]] of an array iterator (spec 23.1.5.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArrayIterationKind {
    KeyValue = 0,
    Key = 1,
    Value = 2,
}

fn placeholder(name: &'static str) -> NativeFn {
    Box::new(move |_, _, _| {
        Err(JsError::new(
            ErrorKind::TypeError,
            format!("{name} must be called through the agent"),
        ))
    })
}

pub(crate) fn key(index: u64) -> JsString {
    JsString::from_utf8(&index.to_string())
}

/// The HOF result bulk-extend seam (`SLAG_HOF_BULK=0` restores the per-index
/// define loop). Read once per process: a per-call `std::env::var` would cost
/// far more than the loop it guards.
fn hof_bulk_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("SLAG_HOF_BULK").is_none_or(|v| v != "0"))
}

/// The own dense element at `index` when `value` is a dense Array whose
/// buffer holds it below the current length — a canonical w/e/c own data
/// element, so HasProperty and [[Get]] serve a present own element without
/// consulting the chain. `None` for a hole, a beyond-length index, or a
/// non-dense/exotic receiver: the caller keeps the exact per-element
/// machinery (which observes chain shadowing of holes and proxy traps).
pub(crate) fn dense_own_element(value: &Value, index: u64) -> Option<Value> {
    let ValueKind::Object(object) = value.kind() else {
        return None;
    };
    let ObjectKind::Array(slots) = &object.kind else {
        return None;
    };
    if !slots.dense.get() || (index as f64) >= slots.length.get() {
        return None;
    }
    let elements = slots.elements();
    elements
        .get(index as usize)
        .copied()
        .filter(|value| !value.is_hole())
}

/// The dense fast path of `Array.prototype.indexOf`: `Some(index)` when the
/// receiver is a dense Array whose scanned range has no hole, `None` when the
/// caller must run the exact per-element machinery (a hole, a sparse or
/// non-Array receiver). `n` is the already-coerced `ToIntegerOrInfinity` of
/// `fromIndex`; `this` is the raw receiver (not `ToObject`'d), so a primitive
/// receiver declines here and the caller keeps the exact coercion and throw.
/// The `?` on the hole is the fall-back: a hole's `HasProperty`/`[[Get]]` may
/// observe the prototype chain, which this scan does not model.
pub(crate) fn index_of_dense(object: &Value, search_element: &Value, n: f64) -> Option<f64> {
    let ValueKind::Object(obj) = object.kind() else {
        return None;
    };
    let ObjectKind::Array(slots) = &obj.kind else {
        return None;
    };
    if !slots.dense.get() {
        return None;
    }
    let length = slots.length.get();
    if length == 0.0 {
        return Some(-1.0);
    }
    let start = if n >= 0.0 { n } else { (length + n).max(0.0) };
    if start >= length {
        return Some(-1.0);
    }
    let elements = slots.elements();
    let mut k = start as u64;
    while (k as f64) < length {
        let element = elements
            .get(k as usize)
            .copied()
            .filter(|value| !value.is_hole())?;
        if is_strictly_equal(&element, search_element) {
            return Some(k as f64);
        }
        k += 1;
    }
    Some(-1.0)
}

/// The dense fast path of `Array.prototype.at`: `Some(element)` for a dense
/// Array with a present element at the resolved index, `None` when the caller
/// must run the exact machinery (a hole in range — `Get` walks the prototype
/// chain — a sparse or non-Array receiver). An out-of-range index is
/// `undefined` (spec step 5, before any `Get`); `index` is the already-coerced
/// `ToIntegerOrInfinity`.
pub(crate) fn at_dense(object: &Value, index: f64) -> Option<Value> {
    let ValueKind::Object(obj) = object.kind() else {
        return None;
    };
    let ObjectKind::Array(slots) = &obj.kind else {
        return None;
    };
    if !slots.dense.get() {
        return None;
    }
    let length = slots.length.get();
    let k = if index < 0.0 { length + index } else { index };
    if k < 0.0 || k >= length {
        return Some(Value::Undefined);
    }
    let elements = slots.elements();
    let element = elements.get(k as usize).copied()?;
    if element.is_hole() {
        return None;
    }
    Some(element)
}

/// The dense fast path of `Array.prototype.includes`: `Some(found)` for a dense
/// Array whose scanned range has no hole, `None` otherwise (the same fall-back
/// discipline as [`index_of_dense`], with `SameValueZero` instead of strict
/// equality, so `NaN` matches `NaN`). `n` is the coerced `ToIntegerOrInfinity`
/// of `fromIndex`.
pub(crate) fn includes_dense(object: &Value, search_element: &Value, n: f64) -> Option<bool> {
    let ValueKind::Object(obj) = object.kind() else {
        return None;
    };
    let ObjectKind::Array(slots) = &obj.kind else {
        return None;
    };
    if !slots.dense.get() {
        return None;
    }
    let length = slots.length.get();
    if length == 0.0 {
        return Some(false);
    }
    let start = if n >= 0.0 { n } else { (length + n).max(0.0) };
    if start >= length {
        return Some(false);
    }
    let elements = slots.elements();
    let mut k = start as u64;
    while (k as f64) < length {
        let element = elements
            .get(k as usize)
            .copied()
            .filter(|value| !value.is_hole())?;
        if crux::ops::same_value_zero(&element, search_element) {
            return Some(true);
        }
        k += 1;
    }
    Some(false)
}

/// The write half of [`dense_own_element`]: write `value` at `index` through
/// the engine's own dense index write (`JsObject::array_element_write`, the
/// path `arr[i] = v` takes), or the exact `[[Set]]` when that declines.
///
/// Pairing the two is exact for the same reason the read is: a canonical index
/// on a dense Array is an own writable data property, so an ordinary `[[Set]]`
/// updates it in place and consults nothing else — and `array_element_write`
/// answers `None` for every shape where that is not true (a hole whose
/// prototype chain is not clean, a non-dense receiver, an index past the
/// length), which leaves the caller running the same `[[Set]]` the previous
/// code ran, string key and all.
fn set_own_element(object: &Value, index: u64, value: Value) -> Result<(), JsError> {
    if let ValueKind::Object(obj) = object.kind()
        && obj.array_element_write(index, value)?.is_some()
    {
        return Ok(());
    }
    set_property(object, &key(index), value)
}

/// IsArray (spec 7.2.2): Array exotics and proxies whose target is an
/// array (recursively).
pub fn is_array(value: &Value) -> bool {
    match value.kind() {
        ValueKind::Object(obj) => match &obj.kind {
            ObjectKind::Array(_) => true,
            ObjectKind::Proxy(slots) => slots
                .target
                .borrow()
                .as_ref()
                .map(is_array)
                .unwrap_or(false),
            _ => false,
        },
        ValueKind::Function(function) => matches!(function.object.kind, ObjectKind::Array(_)),
        _ => false,
    }
}

/// IsArray (spec 7.2.2) that reports a revoked proxy as a TypeError (step
/// 3.a) instead of false.
pub fn is_array_or_throw(value: &Value) -> Result<bool, JsError> {
    match value.kind() {
        ValueKind::Object(obj) => match &obj.kind {
            ObjectKind::Array(_) => Ok(true),
            ObjectKind::Proxy(slots) => {
                let Some(target) = slots.target.borrow().as_ref().cloned() else {
                    return Err(JsError::new(
                        ErrorKind::TypeError,
                        "Cannot perform operation on a revoked Proxy".into(),
                    ));
                };
                is_array_or_throw(&target)
            }
            _ => Ok(false),
        },
        ValueKind::Function(function) => Ok(matches!(function.object.kind, ObjectKind::Array(_))),
        _ => Ok(false),
    }
}

/// ArrayCreate with the realm's `%Array.prototype%` (spec 10.4.2.2).
pub fn array_create(agent: &Agent, length: f64) -> Result<Handle<JsObject>, JsError> {
    let proto = agent
        .current_realm()?
        .intrinsics
        .array_prototype()
        .and_then(|value| as_object(&value));
    JsObject::array_create(proto, length)
}

/// CreateArrayFromList (spec 7.3.15): a fresh `%Array.prototype%`-linked
/// array holding the values.
///
/// The fill is one `array_extend_dense` after an *empty* create, not one
/// `create_data_property_index` per element: a per-element define pays the
/// dense store's write barrier, `length` mirror and generation bump each time
/// (~55 ns per element, `slag-dense-arrays` §9), while the extend takes one
/// elements borrow, one buffer grow and one length/generation update. Nothing
/// observes the array between the create and the extend, so the two are the
/// same array; this is the funnel every array-returning builtin uses
/// (`Object.keys`/`values`/`entries`, `String.split`, `map`/`filter`,
/// `Array.from`).
///
/// Do not pre-size the create to `values.len()`: `array_extend_dense` appends
/// at `length`, so a pre-sized array would be padded with holes first.
pub fn array_from_values(agent: &Agent, values: &[Value]) -> Result<Value, JsError> {
    // The caller's `values` slice may live in a native heap buffer the precise
    // collector cannot see (a freshly-built `Vec<Value>`); the array creation
    // and the extend below allocate.
    let mut roots = crux::heap::RootScope::new();
    roots.root_slice(values);
    let array = array_create(agent, 0.0)?;
    roots.root_box(array);
    array.array_extend_dense(values)?;
    Ok(Value::Object(array))
}

/// `ToObject` plus a root for the wrapper it may create. A primitive receiver
/// yields a fresh wrapper that only this local names, and every caller below
/// allocates (a length getter, a species construct, a callback invocation)
/// before the wrapper is otherwise reachable.
fn to_object_rooted(
    agent: &mut Agent,
    this: &Value,
) -> Result<(Value, crux::heap::RootScope), JsError> {
    let object = crate::context::to_object(agent, this)?;
    let mut roots = crux::heap::RootScope::new();
    roots.root_value(object);
    Ok((object, roots))
}

/// Like [`array_from_values`], but for a **lazy** value source. Each value is
/// rooted as the array is built, so a `Handle::new` per element cannot be
/// swept before the array stores it. Use this instead of collecting into a
/// `Vec<Value>` first: that buffer lives on the Rust heap, where the precise
/// collector cannot see it across the next element's allocation.
pub fn array_from_value_iter<I>(agent: &mut Agent, items: I) -> Result<Value, JsError>
where
    I: IntoIterator<Item = Value>,
{
    let array = array_create(agent, 0.0)?;
    let mut roots = crux::heap::RootScope::new();
    roots.root_box(array);
    for (index, value) in items.into_iter().enumerate() {
        roots.root_value(value);
        array.create_data_property_or_throw(&key(index as u64), value)?;
    }
    Ok(Value::Object(array))
}

/// LengthOfArrayLike (spec 7.3.22).
fn length_of_array_like(agent: &mut Agent, value: &Value) -> Result<u64, JsError> {
    // A genuine dense Array's length cell is authoritative (dense keeps the
    // `length` property mirrored — see `JsObject::write_length_mirror`), so the
    // generic [[Get]] — a string build, a prototype-chain walk and a ToNumber —
    // is not needed. Every array builtin's prologue reads this once.
    if let Some(length) = value
        .as_object()
        .and_then(|array| array.array_length_dense())
    {
        return Ok(length);
    }
    let length = get_property(agent, value, &JsString::from_utf8("length"), *value)?;
    Ok(to_length(crate::context::to_number(agent, &length)?))
}

/// The clamped end index of `slice`/`fill`/`copyWithin`: an omitted (or
/// undefined) argument means the full length; otherwise ToIntegerOrInfinity
/// clamped to `[0, len]`.
fn clamped_end(args: &[Value], len: u64) -> Result<u64, JsError> {
    match args.get(1) {
        None => Ok(len),
        Some(_v) if _v.is_undefined() => Ok(len),
        Some(value) => {
            let n = to_integer_or_infinity(to_number(value)?);
            Ok(if n < 0.0 {
                (len as i64).saturating_add(n as i64).max(0) as u64
            } else {
                (n as u64).min(len)
            })
        }
    }
}

/// HasProperty (spec 7.3.13) on a language value.
fn has_property(value: &Value, name: &JsString) -> Result<bool, JsError> {
    match value.kind() {
        ValueKind::Object(obj) => obj.has_property_key(&PropertyKey::from_js_string(name)),
        ValueKind::Function(function) => function
            .object
            .has_property_key(&PropertyKey::from_js_string(name)),
        _ => Ok(false),
    }
}

/// Get (spec 7.3.1) with the base as receiver.
fn get(agent: &mut Agent, value: &Value, name: &JsString) -> Result<Value, JsError> {
    get_property(agent, value, name, *value)
}

/// Set (spec 7.3.3) with `throw = true`.
fn set_property(value: &Value, name: &JsString, v: Value) -> Result<(), JsError> {
    match value.kind() {
        ValueKind::Object(obj) => {
            obj.set(name, v, true)?;
            Ok(())
        }
        ValueKind::Function(function) => {
            function.object.set(name, v, true)?;
            Ok(())
        }
        _ => Ok(()),
    }
}

/// DeletePropertyOrThrow (spec 7.3.6).
fn delete_property_or_throw(value: &Value, name: &JsString) -> Result<(), JsError> {
    let deleted = match value.kind() {
        ValueKind::Object(obj) => obj.delete(name)?,
        ValueKind::Function(function) => function.object.delete(name)?,
        _ => true,
    };
    if deleted {
        Ok(())
    } else {
        Err(JsError::new(
            ErrorKind::TypeError,
            "Cannot delete a non-configurable property".into(),
        ))
    }
}

/// The object half of a value (spec ToObject requires the caller to have
/// coerced primitives already).
fn object_of(value: &Value) -> Result<Handle<JsObject>, JsError> {
    match value.kind() {
        ValueKind::Object(obj) => Ok(obj),
        ValueKind::Function(_) => Err(JsError::new(
            ErrorKind::TypeError,
            "expected an object receiver".into(),
        )),
        _ => Err(JsError::new(
            ErrorKind::TypeError,
            "expected an object receiver".into(),
        )),
    }
}

/// GetPrototypeFromConstructor (spec 10.1.14): `constructor.prototype` when
/// it is an object, else the realm's `%Array.prototype%`.
fn get_prototype_from_constructor(
    agent: &mut Agent,
    constructor: &Value,
) -> Result<Handle<JsObject>, JsError> {
    let proto = crate::context::get_property_key(
        agent,
        constructor,
        &PropertyKey::from_utf8("prototype"),
        *constructor,
    )?;
    match as_object(&proto) {
        Some(object) => Ok(object),
        None => {
            let default = crate::context::get_function_realm(agent, constructor)?
                .intrinsics
                .get(ARRAY_PROTO)
                .and_then(|value| as_object(&value))
                .ok_or_else(|| {
                    JsError::new(
                        ErrorKind::TypeError,
                        "%Array.prototype% is not defined".into(),
                    )
                })?;
            Ok(default)
        }
    }
}

/// The interned "constructor" atom (the species probe's key).
fn species_ctor_atom() -> crux::AtomId {
    use std::sync::OnceLock;
    static ATOM: OnceLock<crux::AtomId> = OnceLock::new();
    *ATOM.get_or_init(|| crux::string::intern_utf8("constructor"))
}

/// The Array-species fast-verdict probe: the cached "this %Array.prototype%
/// still resolves species to its %Array%" verdict holds while the shared
/// objects' generations match and the (%Array.prototype%, "constructor")
/// member value cell still holds the %Array% value — the oracle catches a
/// VALUE write to %Array.prototype%.constructor that the compiled store path
/// makes without a generation bump (the probe mirrors the for-of verdict's
/// oracle, expr.rs).
fn array_species_fast_probe(agent: &mut Agent, array_proto: &crux::object::JsObject) -> bool {
    let index = array_proto.id() as usize & (crate::ir::MEMBER_CELLS - 1);
    let Some(verdict) = agent.roots.species_fast_cells[index].get() else {
        return false;
    };
    if verdict.array_proto.0 != array_proto.id()
        || verdict.array_proto.1 != array_proto.generation()
    {
        return false;
    }
    // %Array%'s own @@species is the stock accessor while its object part's
    // generation is unchanged: only a structural redefinition can change an
    // accessor's getter, and every such change bumps.
    let ValueKind::Function(array_ctor) = verdict.array_ctor_value.kind() else {
        return false;
    };
    if verdict.array_ctor_object.1 != array_ctor.object.generation() {
        return false;
    }
    let vcell = agent.roots.member_value_cells[verdict.ctor_vindex].get();
    vcell.id == array_proto.id()
        && vcell.name == species_ctor_atom()
        && vcell.generation == array_proto.generation()
        && vcell.value == verdict.array_ctor_value
}

/// Resolve and cache the Array-species fast verdict: `%Array.prototype%`'s
/// own data `constructor` is this realm's %Array%, and %Array%'s own @@species
/// is the stock accessor (getter = the SPECIES intrinsic, which returns
/// `this`, so the species resolution is always the receiver %Array%).
/// `Some(())` = stock (now cached); `None` = not (the caller falls to the
/// exact species machinery below).
fn array_species_fast_resolve(
    agent: &mut Agent,
    array_proto: &crux::object::JsObject,
) -> Result<Option<()>, JsError> {
    let Some(realm) = agent.current_realm().ok() else {
        return Ok(None);
    };
    let Some(array_ctor_value) = realm.intrinsics.get(ARRAY) else {
        return Ok(None);
    };
    let ValueKind::Function(array_ctor) = array_ctor_value.kind() else {
        return Ok(None);
    };
    let ctor_atom = species_ctor_atom();
    let Some(constructor_prop) =
        array_proto.get_own_property_key(&PropertyKey::String(ctor_atom))?
    else {
        return Ok(None);
    };
    let Some(constructor_value) = constructor_prop.value() else {
        return Ok(None);
    };
    if constructor_value != array_ctor_value {
        return Ok(None);
    }
    let species_key = PropertyKey::Symbol(crux::symbol::well_known("species"));
    let Some(species_prop) = array_ctor.object.get_own_property_key(&species_key)? else {
        return Ok(None);
    };
    if species_prop.getter() != realm.intrinsics.get(SPECIES) {
        return Ok(None);
    }
    let index = array_proto.id() as usize & (crate::ir::MEMBER_CELLS - 1);
    // Warm the (%Array.prototype%, "constructor") member value cell with the
    // stock value and record its slot in the verdict: the probe re-reads the
    // constructor through that oracle, so a warm no-bump VALUE write to it
    // (compiled member store) is caught by the probe's value compare.
    let ctor_vindex =
        (array_proto.id() as usize ^ ctor_atom as usize) & (crate::ir::MEMBER_CELLS - 1);
    agent.roots.member_value_cells[ctor_vindex].set(crate::ir::MemberValueCell {
        id: array_proto.id(),
        name: ctor_atom,
        generation: array_proto.generation(),
        value: constructor_value,
    });
    agent.roots.species_fast_cells[index].set(Some(crate::agent::ArraySpeciesVerdict {
        array_proto: (array_proto.id(), array_proto.generation()),
        array_ctor_object: (array_ctor.object.id(), array_ctor.object.generation()),
        array_ctor_value: constructor_value,
        ctor_vindex,
    }));
    Ok(Some(()))
}

/// The stock-species verdict: `Some(realm %Array.prototype%)` when
/// `original_array` is a plain Array whose own proto is the CURRENT realm's
/// %Array.prototype% (so the chain `constructor` resolves to this realm's
/// %Array%, never a foreign-array collapse) and which has no own `constructor`
/// — exactly the identity `array_species_create`'s fast tier proves, whose
/// species resolution is that %Array% and whose construct is an ArrayCreate
/// with that prototype. `None` means the caller must run the exact species
/// machinery. The per-array cell (id, generation, realm prototype id) makes
/// the hot result-building loop skip the own-property scan; the shared stock
/// verdict's re-probe plus the realm-proto compare are the per-call cost
/// after the first. The realm gate is exact because the species collapse
/// (spec 9.4.2.3 steps 4-6) and the construct are realm-sensitive: a foreign
/// realm's slice called on this array would create with THIS realm's
/// prototype, so the fast tier only ever runs when the array's proto IS the
/// current realm's %Array.prototype%.
fn array_species_stock_proto(
    agent: &mut Agent,
    original_array: &Value,
) -> Result<Option<Handle<JsObject>>, JsError> {
    let ValueKind::Object(object) = original_array.kind() else {
        return Ok(None);
    };
    if !matches!(object.kind, ObjectKind::Array(_)) {
        return Ok(None);
    }
    let Some(realm_array_proto) = agent
        .current_realm()
        .ok()
        .and_then(|realm| realm.intrinsics.array_prototype())
        .and_then(|value| as_object(&value))
    else {
        return Ok(None);
    };
    let index = object.id() as usize & (crate::ir::MEMBER_CELLS - 1);
    let realm_proto_id = realm_array_proto.id();
    if let Some((cached_array, cached_generation, cached_proto)) = agent.species_array_cells[index]
        && cached_array == object.id()
        && cached_generation == object.generation()
        && cached_proto == realm_proto_id
        && array_species_fast_probe(agent, &realm_array_proto)
    {
        return Ok(Some(realm_array_proto));
    }
    let ctor_key = PropertyKey::String(species_ctor_atom());
    if object.get_own_property_key(&ctor_key)?.is_none()
        && object
            .get_prototype_of()?
            .as_ref()
            .is_some_and(|proto| proto.id() == realm_proto_id)
        && (array_species_fast_probe(agent, &realm_array_proto)
            || array_species_fast_resolve(agent, &realm_array_proto)?.is_some())
    {
        agent.species_array_cells[index] = Some((object.id(), object.generation(), realm_proto_id));
        return Ok(Some(realm_array_proto));
    }
    Ok(None)
}

/// ArraySpeciesCreate (spec 9.4.2.3): the species constructor of
/// `original_array`, or a plain `%Array.prototype%`-linked ArrayCreate.
/// A null or primitive `constructor` throws; an object's `@@species` of
/// null/undefined falls back to ArrayCreate; anything else must be a
/// constructor.
fn array_species_create(
    agent: &mut Agent,
    original_array: &Value,
    length: f64,
) -> Result<Handle<JsObject>, JsError> {
    if !is_array(original_array) {
        return array_create(agent, length);
    }
    if let Some(realm_array_proto) = array_species_stock_proto(agent, original_array)? {
        return JsObject::array_create(Some(realm_array_proto), length);
    }
    let mut c = get(agent, original_array, &JsString::from_utf8("constructor"))?;
    // spec 9.4.2.3 steps 6-7: a constructor from another realm that *is*
    // that realm's %Array% collapses to undefined — the foreign species
    // getter is skipped and the result uses this realm's prototype.
    if matches!(c.kind(), ValueKind::Object(_) | ValueKind::Function(_)) {
        let realm_c = crate::context::get_function_realm(agent, &c).ok();
        let this_realm = agent.current_realm().ok();
        let different_realm = match (&this_realm, &realm_c) {
            (Some(this_realm), Some(realm_c)) => {
                this_realm.global_object.id() != realm_c.global_object.id()
            }
            _ => false,
        };
        let foreign_array = realm_c
            .as_ref()
            .and_then(|realm| realm.intrinsics.get(ARRAY))
            .is_some_and(|array| crux::ops::same_value(&array, &c));
        if different_realm && foreign_array {
            c = Value::Undefined;
        }
    }
    let species = match c.kind() {
        ValueKind::Undefined => return array_create(agent, length),
        ValueKind::Object(_) | ValueKind::Function(_) => {
            let species_key = PropertyKey::Symbol(crux::symbol::well_known("species"));
            crate::context::get_property_key(agent, &c, &species_key, c)?
        }
        _ => {
            return Err(JsError::new(
                ErrorKind::TypeError,
                "Array species constructor is not an object".into(),
            ));
        }
    };
    let ctor = match species.kind() {
        ValueKind::Null | ValueKind::Undefined => return array_create(agent, length),
        _ if crate::function::is_constructor(agent, &species) => species,
        _ => {
            return Err(JsError::new(
                ErrorKind::TypeError,
                "Array species constructor returned a non-constructible value".into(),
            ));
        }
    };
    let result = crate::function::construct(agent, &ctor, &[Value::Number(length)], &ctor)?;
    object_of(&result)
}

/// The Array constructor (spec 23.1.1.1), used for both call and construct.
fn array_construct(
    agent: &mut Agent,
    callee: &Value,
    args: &[Value],
    new_target: &Value,
) -> Result<Value, JsError> {
    // GetPrototypeFromConstructor reads `new_target.prototype` (spec
    // 10.1.14), after spec 23.1.1.1 step 1 promotes an undefined NewTarget
    // to the active function. Every dispatch arm reaches `array_construct`
    // with `callee` = %Array% (the construct/call handlers match the
    // intrinsic by identity) or the call form's Undefined placeholder, so
    // the active-function case is exactly an undefined new target or
    // `callee == new_target` — and %Array%.prototype is non-writable and
    // non-configurable (install), so that read is always the realm's cached
    // %Array.prototype%. The member read is left only for a genuinely
    // derived new target (a subclass or Reflect.construct).
    let proto = if matches!(new_target.kind(), ValueKind::Undefined) || callee == new_target {
        agent
            .current_realm()?
            .intrinsics
            .array_prototype()
            .and_then(|value| as_object(&value))
    } else {
        Some(get_prototype_from_constructor(agent, new_target)?)
    };
    if args.is_empty() {
        return Ok(Value::Object(JsObject::array_create(proto, 0.0)?));
    }
    if args.len() == 1
        && let ValueKind::Number(number) = args[0].kind()
    {
        let int_length = to_uint32(number);
        if !same_value_zero(&Value::Number(int_length as f64), &Value::Number(number)) {
            return Err(JsError::new(
                ErrorKind::RangeError,
                "Invalid array length".into(),
            ));
        }
        return Ok(Value::Object(JsObject::array_create(
            proto,
            int_length as f64,
        )?));
    }
    let array = JsObject::array_create(proto, args.len() as f64)?;
    for (index, item) in args.iter().enumerate() {
        array.create_data_property_or_throw(&key(index as u64), *item)?;
    }
    Ok(Value::Object(array))
}

/// spec 23.1.2.2 Array.isArray.
fn array_is_array(_agent: &mut Agent, _this: &Value, args: &[Value]) -> Result<Value, JsError> {
    let result = args
        .first()
        .map(is_array_or_throw)
        .transpose()?
        .unwrap_or(false);
    Ok(Value::Boolean(result))
}

/// spec 23.1.2.3 Array.of.
/// spec 23.2.2.2 Array.of: the receiver is the constructor (not the
/// species); a non-constructor receiver makes a plain ArrayCreate.
fn array_of(agent: &mut Agent, this: &Value, args: &[Value]) -> Result<Value, JsError> {
    // spec steps 3-5: Construct(C, « len ») or ArrayCreate(len).
    let length = args.len() as f64;
    let array = if crate::function::is_constructor(agent, this) {
        crate::function::construct(agent, this, &[Value::Number(length)], this)?
    } else {
        Value::Object(array_create(agent, length)?)
    };
    // The result array is a Rust local across the per-item defines below.
    let mut roots = crux::heap::RootScope::new();
    roots.root_value(array);
    let obj = as_object(&array).ok_or_else(|| {
        JsError::new(
            ErrorKind::TypeError,
            "Array.of result is not an object".into(),
        )
    })?;
    // spec steps 7-8: CreateDataPropertyOrThrow per item, then Set the
    // length (which invokes an own length setter).
    for (index, item) in args.iter().enumerate() {
        obj.create_data_property_or_throw(&key(index as u64), *item)?;
    }
    obj.set(&JsString::from_utf8("length"), Value::Number(length), true)?;
    Ok(array)
}

/// spec 23.1.2.1 Array.from.
fn array_from(agent: &mut Agent, this: &Value, args: &[Value]) -> Result<Value, JsError> {
    let items = args.first().cloned().unwrap_or(Value::Undefined);
    let mapfn = args.get(1).cloned().unwrap_or(Value::Undefined);
    let this_arg = args.get(2).cloned().unwrap_or(Value::Undefined);
    // The source, callbacks, result array, iterator record, and each element
    // are Rust locals across the user-code/compose calls below.
    let mut roots = crux::heap::RootScope::new();
    roots.root_value(items);
    roots.root_value(mapfn);
    roots.root_value(this_arg);
    let mapping = if matches!(mapfn.kind(), ValueKind::Undefined) {
        false
    } else {
        if !is_callable(&mapfn) {
            return Err(JsError::new(
                ErrorKind::TypeError,
                "Array.from: mapfn is not a function".into(),
            ));
        }
        true
    };
    let using_iterator = get_method(agent, &items, "@@iterator")?;
    if let Some(iterator_method) = using_iterator {
        // spec 23.1.2.2 step 4.a: the constructor is invoked (with no
        // arguments) before the iterator method runs.
        let array = if crate::function::is_constructor(agent, this) {
            crate::function::construct(agent, this, &[], this)?
        } else {
            Value::Object(array_create(agent, 0.0)?)
        };
        roots.root_value(array);
        let iterator = crate::function::call_callback(agent, &iterator_method, items, &[])?;
        if !matches!(iterator.kind(), ValueKind::Object(_)) {
            return Err(JsError::new(
                ErrorKind::TypeError,
                "Iterator is not an object".into(),
            ));
        }
        let next = get_property(agent, &iterator, &JsString::from_utf8("next"), iterator)?;
        if !is_callable(&next) {
            return Err(JsError::new(
                ErrorKind::TypeError,
                "Iterator's next method is not callable".into(),
            ));
        }
        let iterator_record = IteratorRecord { iterator, next };
        roots.root(&iterator_record);
        let mut k = 0u64;
        loop {
            let next_value = match crate::expr::iterator_step(agent, &iterator_record)? {
                Some(value) => value,
                None => {
                    set_property(
                        &array,
                        &JsString::from_utf8("length"),
                        Value::Number(k as f64),
                    )?;
                    return Ok(array);
                }
            };
            roots.root_value(next_value);
            // The mapfn receives « nextValue, k » and an abrupt completion
            // closes the iterator (spec 23.1.2.2 step 4.g).
            let mapped_value = if mapping {
                match crate::function::call_callback(
                    agent,
                    &mapfn,
                    this_arg,
                    &[next_value, Value::Number(k as f64)],
                ) {
                    Ok(value) => value,
                    Err(error) => {
                        let _ = crate::expr::iterator_close_throw(agent, &iterator_record);
                        return Err(error);
                    }
                }
            } else {
                next_value
            };
            roots.root_value(mapped_value);
            if let Err(error) =
                object_of(&array)?.create_data_property_or_throw(&key(k), mapped_value)
            {
                let _ = crate::expr::iterator_close_throw(agent, &iterator_record);
                return Err(error);
            }
            k += 1;
        }
    }
    let array_like = crate::context::to_object(agent, &items)?;
    roots.root_value(array_like);
    let length = length_of_array_like(agent, &array_like)?;
    let array = if crate::function::is_constructor(agent, this) {
        crate::function::construct(agent, this, &[Value::Number(length as f64)], this)?
    } else {
        Value::Object(array_create(agent, length as f64)?)
    };
    roots.root_value(array);
    for k in 0..length {
        let k_value = get(agent, &array_like, &key(k))?;
        roots.root_value(k_value);
        let mapped_value = if mapping {
            crate::function::call_callback(
                agent,
                &mapfn,
                this_arg,
                &[k_value, Value::Number(k as f64)],
            )?
        } else {
            k_value
        };
        roots.root_value(mapped_value);
        object_of(&array)?.create_data_property_or_throw(&key(k), mapped_value)?;
    }
    set_property(
        &array,
        &JsString::from_utf8("length"),
        Value::Number(length as f64),
    )?;
    Ok(array)
}

/// spec 23.1.3.1 Array.prototype.at.
fn at(agent: &mut Agent, this: &Value, args: &[Value]) -> Result<Value, JsError> {
    require_object_coercible(this)?;
    let (object, _roots) = to_object_rooted(agent, this)?;
    let length = length_of_array_like(agent, &object)?;
    let relative = to_integer_or_infinity(to_number(
        &args.first().cloned().unwrap_or(Value::Undefined),
    )?);
    let k = if relative >= 0.0 {
        relative as u64
    } else {
        // A negative index that stays negative after the length is added is
        // out of range (spec step 6) — do not clamp it to 0.
        let offset = (length as i64).saturating_add(relative as i64);
        if offset < 0 {
            return Ok(Value::Undefined);
        }
        offset as u64
    };
    if k >= length {
        return Ok(Value::Undefined);
    }
    match dense_own_element(&object, k) {
        Some(value) => Ok(value),
        None => get(agent, &object, &key(k)),
    }
}

/// IsConcatSpreadable (spec 23.1.3.2.2).
fn is_concat_spreadable(agent: &mut Agent, value: &Value) -> Result<bool, JsError> {
    if !matches!(value.kind(), ValueKind::Object(_) | ValueKind::Function(_)) {
        return Ok(false);
    }
    let spreadable_key = PropertyKey::Symbol(crux::symbol::well_known("isConcatSpreadable"));
    let spreadable = crate::context::get_property_key(agent, value, &spreadable_key, *value)?;
    if !matches!(spreadable.kind(), ValueKind::Undefined) {
        return Ok(to_boolean(&spreadable));
    }
    is_array_or_throw(value)
}

/// The concat-spread fast-verdict probe: the cached "this %Array.prototype%'s
/// chain to %Object.prototype% (which is null-prototyped) carries no own
/// @@isConcatSpreadable" verdict holds while the two shared objects'
/// generations match — an absent own property can only appear by a define
/// (bump), and symbol-keyed stores never take the compiled no-bump path.
fn concat_spread_probe(agent: &mut Agent, array_proto: &crux::object::JsObject) -> bool {
    let index = array_proto.id() as usize & (crate::ir::MEMBER_CELLS - 1);
    let Some(verdict) = agent.roots.spread_cells[index].get() else {
        return false;
    };
    verdict.array_proto.0 == array_proto.id()
        && verdict.array_proto.1 == array_proto.generation()
        && verdict.object_proto.1 == verdict.object_proto_handle.generation()
}

/// Resolve and cache the concat-spread verdict: `%Array.prototype%` and its
/// %Object.prototype% (whose own prototype is null) both lack an own
/// @@isConcatSpreadable, so a plain Array on that chain spreads in `concat`
/// without consulting the symbol. `Some(())` = cached; `None` = not (the
/// caller keeps the exact per-element spreadable read).
fn concat_spread_resolve(
    agent: &mut Agent,
    array_proto: &crux::object::JsObject,
) -> Result<Option<()>, JsError> {
    let key = PropertyKey::Symbol(crux::symbol::well_known("isConcatSpreadable"));
    if array_proto.get_own_property_key(&key)?.is_some() {
        return Ok(None);
    }
    let Some(object_proto) = array_proto.get_prototype_of()? else {
        return Ok(None);
    };
    if object_proto.get_own_property_key(&key)?.is_some() {
        return Ok(None);
    }
    if object_proto.get_prototype_of()?.is_some() {
        return Ok(None);
    }
    let index = array_proto.id() as usize & (crate::ir::MEMBER_CELLS - 1);
    agent.roots.spread_cells[index].set(Some(crate::agent::ConcatSpreadVerdict {
        array_proto: (array_proto.id(), array_proto.generation()),
        object_proto: (object_proto.id(), object_proto.generation()),
        object_proto_handle: object_proto,
    }));
    Ok(Some(()))
}

/// The concat element fast verdict: when `element` is a real dense Array on a
/// certified clean @@isConcatSpreadable chain with no own @@isConcatSpreadable,
/// its spread is trivially true and its length is the dense cell — skipping the
/// per-element symbol chain read and the general length [[Get]]. `None` keeps
/// the exact machinery.
fn concat_fast_length(agent: &mut Agent, element: &Value) -> Result<Option<u64>, JsError> {
    let ValueKind::Object(object) = element.kind() else {
        return Ok(None);
    };
    if !matches!(object.kind, ObjectKind::Array(_)) {
        return Ok(None);
    }
    let Some(proto) = object.get_prototype_of()? else {
        return Ok(None);
    };
    if !concat_spread_probe(agent, &proto) && concat_spread_resolve(agent, &proto)?.is_none() {
        return Ok(None);
    }
    let spreadable_key = PropertyKey::Symbol(crux::symbol::well_known("isConcatSpreadable"));
    if object.get_own_property_key(&spreadable_key)?.is_some() {
        return Ok(None);
    }
    match object.array_length_dense() {
        Some(length) => Ok(Some(length)),
        None => Ok(None),
    }
}

/// spec 23.1.3.2 Array.prototype.concat.
fn concat(agent: &mut Agent, this: &Value, args: &[Value]) -> Result<Value, JsError> {
    require_object_coercible(this)?;
    let (object, _roots) = to_object_rooted(agent, this)?;
    let array = array_species_create(agent, &object, 0.0)?;
    let mut roots = crux::heap::RootScope::new();
    roots.root_box(array);
    let mut n = 0u64;
    let mut elements = vec![object];
    elements.extend_from_slice(args);
    // Tracks whether every spread/append defined densely into the result: a
    // fully-dense concat leaves the result length == n, so the trailing
    // [[Set]] is skipped.
    let mut dense_copy = true;
    for element in elements {
        let fast_length = concat_fast_length(agent, &element)?;
        if fast_length.is_some() || is_concat_spreadable(agent, &element)? {
            let length = match fast_length {
                Some(length) => length,
                None => length_of_array_like(agent, &element)?,
            };
            if n + length > 9007199254740991.0 as u64 {
                return Err(JsError::new(
                    ErrorKind::TypeError,
                    "Array length overflow".into(),
                ));
            }
            // Dense fast path (mirrors slice): a spreadable element that is
            // a dense Array whose whole [0, length) range is dense-present
            // (no holes, so no prototype-chain HasProperty consultation can
            // matter) copies by index into the dense result. Holes or
            // non-dense receivers keep the exact per-element path.
            let element_obj = match element.kind() {
                ValueKind::Object(obj)
                    if obj.array_length_dense() == Some(length)
                        && array.array_length_dense().is_some()
                        && (0..length).all(|i| obj.dense_element(i).is_some()) =>
                {
                    Some(obj)
                }
                _ => None,
            };
            match element_obj {
                Some(obj) => {
                    for k in 0..length {
                        // The range was verified dense-present.
                        let value = obj.dense_element(k).expect("range verified dense");
                        array.create_data_property_index(n + k, value)?;
                    }
                }
                None => {
                    dense_copy = false;
                    for k in 0..length {
                        if has_property(&element, &key(k))? {
                            let value = get(agent, &element, &key(k))?;
                            roots.root_value(value);
                            array.create_data_property_or_throw(&key(n + k), value)?;
                        }
                    }
                }
            }
            n += length;
        } else {
            if n >= 9007199254740991.0 as u64 {
                return Err(JsError::new(
                    ErrorKind::TypeError,
                    "Array length overflow".into(),
                ));
            }
            array.create_data_property_or_throw(&key(n), element)?;
            n += 1;
        }
    }
    // A fully-dense concat's defines already grew the result length to n.
    if !dense_copy || array.array_length_dense().is_none() {
        array.set(
            &JsString::from_utf8("length"),
            Value::Number(n as f64),
            true,
        )?;
    }
    Ok(Value::Object(array))
}

/// spec 23.1.3.3 Array.prototype.copyWithin.
fn copy_within(agent: &mut Agent, this: &Value, args: &[Value]) -> Result<Value, JsError> {
    require_object_coercible(this)?;
    let (object, _roots) = to_object_rooted(agent, this)?;
    let length = length_of_array_like(agent, &object)?;
    let relative_target = to_integer_or_infinity(to_number(
        &args.first().cloned().unwrap_or(Value::Undefined),
    )?);
    let to = if relative_target < 0.0 {
        (length as i64)
            .saturating_add(relative_target as i64)
            .max(0) as u64
    } else {
        (relative_target as u64).min(length)
    };
    let relative_start = to_integer_or_infinity(to_number(
        &args.get(1).cloned().unwrap_or(Value::Undefined),
    )?);
    let from = if relative_start < 0.0 {
        (length as i64).saturating_add(relative_start as i64).max(0) as u64
    } else {
        (relative_start as u64).min(length)
    };
    let final_index = clamped_end(args.get(1..).unwrap_or(&[]), length)?;
    let count = final_index
        .saturating_sub(from)
        .min(length.saturating_sub(to));
    if count > 0 {
        let mut from = from;
        let mut to = to;
        let direction = if from < to && to < from + count {
            from = from + count - 1;
            to = to + count - 1;
            -1i64
        } else {
            1i64
        };
        for _ in 0..count {
            let from_value = match dense_own_element(&object, from) {
                Some(value) => Some(value),
                None => {
                    if has_property(&object, &key(from))? {
                        Some(get(agent, &object, &key(from))?)
                    } else {
                        None
                    }
                }
            };
            if let Some(value) = from_value {
                set_own_element(&object, to, value)?;
            } else {
                delete_property_or_throw(&object, &key(to))?;
            }
            from = (from as i64 + direction) as u64;
            to = (to as i64 + direction) as u64;
        }
    }
    Ok(object)
}

/// spec 23.1.5.1 CreateArrayIterator.
pub(crate) fn create_array_iterator(
    agent: &mut Agent,
    array: Value,
    kind: ArrayIterationKind,
) -> Result<Value, JsError> {
    let proto = agent
        .current_realm()?
        .intrinsics
        .get(ARRAY_ITERATOR)
        .and_then(|value| as_object(&value));
    let iterator = JsObject::ordinary_object_create(proto);
    agent.roots.array_iter_data.borrow_mut().insert(
        iterator.id(),
        (array, 0usize, kind as u32, iterator.as_any()),
    );
    Ok(Value::Object(iterator))
}

/// spec 23.1.3.4 Array.prototype.entries.
fn entries(agent: &mut Agent, this: &Value, _args: &[Value]) -> Result<Value, JsError> {
    require_object_coercible(this)?;
    let (object, _roots) = to_object_rooted(agent, this)?;
    create_array_iterator(agent, object, ArrayIterationKind::KeyValue)
}

/// spec 23.1.3.5 Array.prototype.every.
fn every(agent: &mut Agent, this: &Value, args: &[Value]) -> Result<Value, JsError> {
    require_object_coercible(this)?;
    let (object, _roots) = to_object_rooted(agent, this)?;
    // spec: the length is read before the callback is checked.
    let length = length_of_array_like(agent, &object)?;
    let callbackfn = args.first().cloned().unwrap_or(Value::Undefined);
    if !is_callable(&callbackfn) {
        return Err(JsError::new(
            ErrorKind::TypeError,
            "Array.prototype.every: callbackfn is not a function".into(),
        ));
    }
    let this_arg = args.get(1).cloned().unwrap_or(Value::Undefined);
    crate::builtins::function::CallbackVm::with(agent, |agent, callback| {
        for k in 0..length {
            let k_value = match dense_own_element(&object, k) {
                Some(value) => value,
                None => {
                    if !has_property(&object, &key(k))? {
                        continue;
                    }
                    get(agent, &object, &key(k))?
                }
            };
            let test = callback.call(
                agent,
                &callbackfn,
                this_arg,
                &[k_value, Value::Number(k as f64), object],
            )?;
            if !to_boolean(&test) {
                return Ok(Value::Boolean(false));
            }
        }
        Ok(Value::Boolean(true))
    })
}

/// spec 23.1.3.6 Array.prototype.fill.
fn fill(agent: &mut Agent, this: &Value, args: &[Value]) -> Result<Value, JsError> {
    require_object_coercible(this)?;
    let (object, _roots) = to_object_rooted(agent, this)?;
    let value = args.first().cloned().unwrap_or(Value::Undefined);
    let length = length_of_array_like(agent, &object)?;
    let relative_start = to_integer_or_infinity(to_number(
        &args.get(1).cloned().unwrap_or(Value::Undefined),
    )?);
    let k = if relative_start < 0.0 {
        (length as i64).saturating_add(relative_start as i64).max(0) as u64
    } else {
        (relative_start as u64).min(length)
    };
    let final_index = clamped_end(args.get(1..).unwrap_or(&[]), length)?;
    for k in k..final_index {
        set_own_element(&object, k, value)?;
    }
    Ok(object)
}

/// spec 23.1.3.7 Array.prototype.filter.
fn filter(agent: &mut Agent, this: &Value, args: &[Value]) -> Result<Value, JsError> {
    require_object_coercible(this)?;
    let (object, _roots) = to_object_rooted(agent, this)?;
    // spec: the length is read before the callback is checked.
    let length = length_of_array_like(agent, &object)?;
    let callbackfn = args.first().cloned().unwrap_or(Value::Undefined);
    if !is_callable(&callbackfn) {
        return Err(JsError::new(
            ErrorKind::TypeError,
            "Array.prototype.filter: callbackfn is not a function".into(),
        ));
    }
    let this_arg = args.get(1).cloned().unwrap_or(Value::Undefined);
    // Stock species: the selected run is a plain dense array and the callback
    // never sees it, so one bulk extend replaces the per-selected-index
    // CreateDataPropertyOrThrow define. Any other species (a subclass, a user
    // constructor) keeps the exact per-index path.
    if hof_bulk_on() && array_species_stock_proto(agent, &object)?.is_some() {
        let mut roots = crux::heap::RootScope::new();
        let mut values: Vec<Value> = Vec::with_capacity(length.min(4096) as usize);
        crate::builtins::function::CallbackVm::with(agent, |agent, callback| {
            for k in 0..length {
                let k_value = match dense_own_element(&object, k) {
                    Some(value) => value,
                    None => {
                        if !has_property(&object, &key(k))? {
                            continue;
                        }
                        get(agent, &object, &key(k))?
                    }
                };
                roots.root_value(k_value);
                let selected = callback.call(
                    agent,
                    &callbackfn,
                    this_arg,
                    &[k_value, Value::Number(k as f64), object],
                )?;
                if to_boolean(&selected) {
                    values.push(k_value);
                }
            }
            Ok(())
        })?;
        return array_from_values(agent, &values);
    }
    let array = array_species_create(agent, &object, 0.0)?;
    let mut to_index = 0u64;
    crate::builtins::function::CallbackVm::with(agent, |agent, callback| {
        let mut roots = crux::heap::RootScope::new();
        roots.root_box(array);
        for k in 0..length {
            let k_value = match dense_own_element(&object, k) {
                Some(value) => value,
                None => {
                    if !has_property(&object, &key(k))? {
                        continue;
                    }
                    get(agent, &object, &key(k))?
                }
            };
            roots.root_value(k_value);
            let selected = callback.call(
                agent,
                &callbackfn,
                this_arg,
                &[k_value, Value::Number(k as f64), object],
            )?;
            if to_boolean(&selected) {
                if !array.create_data_property_index(to_index, k_value)? {
                    array.create_data_property_or_throw(&key(to_index), k_value)?;
                }
                to_index += 1;
            }
        }
        Ok(())
    })?;
    Ok(Value::Object(array))
}

/// spec 23.1.3.8 Array.prototype.find.
fn find(agent: &mut Agent, this: &Value, args: &[Value]) -> Result<Value, JsError> {
    require_object_coercible(this)?;
    let (object, _roots) = to_object_rooted(agent, this)?;
    // spec: the length is read before the predicate is checked.
    let length = length_of_array_like(agent, &object)?;
    let predicate = args.first().cloned().unwrap_or(Value::Undefined);
    if !is_callable(&predicate) {
        return Err(JsError::new(
            ErrorKind::TypeError,
            "Array.prototype.find: predicate is not a function".into(),
        ));
    }
    let this_arg = args.get(1).cloned().unwrap_or(Value::Undefined);
    crate::builtins::function::CallbackVm::with(agent, |agent, callback| {
        for k in 0..length {
            let k_value = match dense_own_element(&object, k) {
                Some(value) => value,
                None => get(agent, &object, &key(k))?,
            };
            let test = callback.call(
                agent,
                &predicate,
                this_arg,
                &[k_value, Value::Number(k as f64), object],
            )?;
            if to_boolean(&test) {
                return Ok(k_value);
            }
        }
        Ok(Value::Undefined)
    })
}

/// spec 23.1.3.9 Array.prototype.findIndex.
fn find_index(agent: &mut Agent, this: &Value, args: &[Value]) -> Result<Value, JsError> {
    require_object_coercible(this)?;
    let (object, _roots) = to_object_rooted(agent, this)?;
    // spec: the length is read before the predicate is checked.
    let length = length_of_array_like(agent, &object)?;
    let predicate = args.first().cloned().unwrap_or(Value::Undefined);
    if !is_callable(&predicate) {
        return Err(JsError::new(
            ErrorKind::TypeError,
            "Array.prototype.findIndex: predicate is not a function".into(),
        ));
    }
    let this_arg = args.get(1).cloned().unwrap_or(Value::Undefined);
    crate::builtins::function::CallbackVm::with(agent, |agent, callback| {
        for k in 0..length {
            let k_value = match dense_own_element(&object, k) {
                Some(value) => value,
                None => get(agent, &object, &key(k))?,
            };
            let test = callback.call(
                agent,
                &predicate,
                this_arg,
                &[k_value, Value::Number(k as f64), object],
            )?;
            if to_boolean(&test) {
                return Ok(Value::Number(k as f64));
            }
        }
        Ok(Value::Number(-1.0))
    })
}

/// The shared descending search of findLast/findLastIndex.
fn find_last_common(
    agent: &mut Agent,
    this: &Value,
    args: &[Value],
    want_index: bool,
) -> Result<Value, JsError> {
    require_object_coercible(this)?;
    let (object, _roots) = to_object_rooted(agent, this)?;
    // spec: the length is read before the predicate is checked.
    let length = length_of_array_like(agent, &object)?;
    let predicate = args.first().cloned().unwrap_or(Value::Undefined);
    if !is_callable(&predicate) {
        return Err(JsError::new(
            ErrorKind::TypeError,
            "Array.prototype.findLast: predicate is not a function".into(),
        ));
    }
    let this_arg = args.get(1).cloned().unwrap_or(Value::Undefined);
    crate::builtins::function::CallbackVm::with(agent, |agent, callback| {
        let mut k = length as i64 - 1;
        while k >= 0 {
            let k_value = match dense_own_element(&object, k as u64) {
                Some(value) => value,
                None => get(agent, &object, &key(k as u64))?,
            };
            let test = callback.call(
                agent,
                &predicate,
                this_arg,
                &[k_value, Value::Number(k as f64), object],
            )?;
            if to_boolean(&test) {
                return Ok(if want_index {
                    Value::Number(k as f64)
                } else {
                    k_value
                });
            }
            k -= 1;
        }
        Ok(if want_index {
            Value::Number(-1.0)
        } else {
            Value::Undefined
        })
    })
}

/// spec 23.1.3.10 Array.prototype.findLast.
fn find_last(agent: &mut Agent, this: &Value, args: &[Value]) -> Result<Value, JsError> {
    find_last_common(agent, this, args, false)
}

/// spec 23.1.3.11 Array.prototype.findLastIndex.
fn find_last_index(agent: &mut Agent, this: &Value, args: &[Value]) -> Result<Value, JsError> {
    find_last_common(agent, this, args, true)
}

/// A bound on `flat`/`flatMap` recursion. `flat(Infinity)` on a cyclic array
/// otherwise recurses until the native stack overflows. The count is a ceiling;
/// the stack probe is what holds, because a frame's cost is profile-dependent.
const MAX_FLAT_DEPTH: u32 = 1000;

/// FlattenIntoArray (spec 23.1.3.12.1).
#[allow(clippy::too_many_arguments)]
fn flatten_into_array(
    agent: &mut Agent,
    target: &Handle<JsObject>,
    source: &Value,
    source_len: u64,
    start: u64,
    depth: u64,
    mapper: Option<(&Value, &Value)>,
    recursion: u32,
) -> Result<u64, JsError> {
    if recursion >= MAX_FLAT_DEPTH || !crux::stack::has_headroom() {
        return Err(JsError::new(
            ErrorKind::RangeError,
            "Maximum call stack size exceeded".into(),
        ));
    }
    let mut target_index = start;
    for source_index in 0..source_len {
        let name = key(source_index);
        if !has_property(source, &name)? {
            continue;
        }
        let mut element = get(agent, source, &name)?;
        if let Some((mapfn, this_arg)) = mapper {
            element = crate::function::call_callback(
                agent,
                mapfn,
                *this_arg,
                &[element, Value::Number(source_index as f64), *source],
            )?;
        }
        if depth > 0 && is_array(&element) {
            let element_len = length_of_array_like(agent, &element)?;
            target_index = flatten_into_array(
                agent,
                target,
                &element,
                element_len,
                target_index,
                depth - 1,
                None,
                recursion + 1,
            )?;
        } else {
            target.create_data_property_or_throw(&key(target_index), element)?;
            target_index += 1;
        }
    }
    Ok(target_index)
}

/// spec 23.1.3.12 Array.prototype.flat.
fn flat(agent: &mut Agent, this: &Value, args: &[Value]) -> Result<Value, JsError> {
    require_object_coercible(this)?;
    let (object, _roots) = to_object_rooted(agent, this)?;
    let source_len = length_of_array_like(agent, &object)?;
    let depth_number = match args.first() {
        None => 1.0,
        Some(_v) if _v.is_undefined() => 1.0,
        Some(value) => to_integer_or_infinity(to_number(value)?),
    };
    let array = array_species_create(agent, &object, 0.0)?;
    let mut roots = crux::heap::RootScope::new();
    roots.root_box(array);
    let depth = depth_number.max(0.0) as u64;
    flatten_into_array(agent, &array, &object, source_len, 0, depth, None, 0)?;
    Ok(Value::Object(array))
}

/// spec 23.1.3.13 Array.prototype.flatMap.
fn flat_map(agent: &mut Agent, this: &Value, args: &[Value]) -> Result<Value, JsError> {
    require_object_coercible(this)?;
    let (object, _roots) = to_object_rooted(agent, this)?;
    let mapfn = args.first().cloned().unwrap_or(Value::Undefined);
    if !is_callable(&mapfn) {
        return Err(JsError::new(
            ErrorKind::TypeError,
            "Array.prototype.flatMap: mapfn is not a function".into(),
        ));
    }
    let this_arg = args.get(1).cloned().unwrap_or(Value::Undefined);
    let source_len = length_of_array_like(agent, &object)?;
    let array = array_species_create(agent, &object, 0.0)?;
    let mut roots = crux::heap::RootScope::new();
    roots.root_box(array);
    flatten_into_array(
        agent,
        &array,
        &object,
        source_len,
        0,
        1,
        Some((&mapfn, &this_arg)),
        0,
    )?;
    Ok(Value::Object(array))
}

/// spec 23.1.3.14 Array.prototype.forEach.
fn for_each(agent: &mut Agent, this: &Value, args: &[Value]) -> Result<Value, JsError> {
    require_object_coercible(this)?;
    let (object, _roots) = to_object_rooted(agent, this)?;
    // spec: the length is read before the callback is checked.
    let length = length_of_array_like(agent, &object)?;
    let callbackfn = args.first().cloned().unwrap_or(Value::Undefined);
    if !is_callable(&callbackfn) {
        return Err(JsError::new(
            ErrorKind::TypeError,
            "Array.prototype.forEach: callbackfn is not a function".into(),
        ));
    }
    let this_arg = args.get(1).cloned().unwrap_or(Value::Undefined);
    crate::builtins::function::CallbackVm::with(agent, |agent, callback| {
        for k in 0..length {
            let k_value = match dense_own_element(&object, k) {
                Some(value) => value,
                None => {
                    if !has_property(&object, &key(k))? {
                        continue;
                    }
                    get(agent, &object, &key(k))?
                }
            };
            callback.call(
                agent,
                &callbackfn,
                this_arg,
                &[k_value, Value::Number(k as f64), object],
            )?;
        }
        Ok(Value::Undefined)
    })
}

/// spec 23.1.3.15 Array.prototype.includes.
fn includes(agent: &mut Agent, this: &Value, args: &[Value]) -> Result<Value, JsError> {
    require_object_coercible(this)?;
    let (object, _roots) = to_object_rooted(agent, this)?;
    let search_element = args.first().cloned().unwrap_or(Value::Undefined);
    let length = length_of_array_like(agent, &object)?;
    if length == 0 {
        return Ok(Value::Boolean(false));
    }
    let n = to_integer_or_infinity(to_number(
        &args.get(1).cloned().unwrap_or(Value::Undefined),
    )?);
    let k = if n >= 0.0 {
        n as u64
    } else {
        (length as i64).saturating_add(n as i64).max(0) as u64
    };
    for k in k..length {
        let element = match dense_own_element(&object, k) {
            Some(value) => value,
            None => get(agent, &object, &key(k))?,
        };
        if same_value_zero(&element, &search_element) {
            return Ok(Value::Boolean(true));
        }
    }
    Ok(Value::Boolean(false))
}

/// spec 23.1.3.16 Array.prototype.indexOf.
fn index_of(agent: &mut Agent, this: &Value, args: &[Value]) -> Result<Value, JsError> {
    require_object_coercible(this)?;
    let (object, _roots) = to_object_rooted(agent, this)?;
    let search_element = args.first().cloned().unwrap_or(Value::Undefined);
    let length = length_of_array_like(agent, &object)?;
    if length == 0 {
        return Ok(Value::Number(-1.0));
    }
    let n = to_integer_or_infinity(to_number(
        &args.get(1).cloned().unwrap_or(Value::Undefined),
    )?);
    let k = if n >= 0.0 {
        n as u64
    } else {
        (length as i64).saturating_add(n as i64).max(0) as u64
    };
    for k in k..length {
        let element = match dense_own_element(&object, k) {
            Some(value) => value,
            None => {
                if !has_property(&object, &key(k))? {
                    continue;
                }
                get(agent, &object, &key(k))?
            }
        };
        if is_strictly_equal(&element, &search_element) {
            return Ok(Value::Number(k as f64));
        }
    }
    Ok(Value::Number(-1.0))
}

/// spec 23.1.3.17 Array.prototype.join.
fn join(agent: &mut Agent, this: &Value, args: &[Value]) -> Result<Value, JsError> {
    require_object_coercible(this)?;
    let (object, _roots) = to_object_rooted(agent, this)?;
    // spec 23.1.3.18: the length is read before the separator is coerced, so
    // a separator ToString that resizes a backing resizable buffer (shrinking
    // a fixed-length view out of bounds) does not change the iteration count.
    let length = length_of_array_like(agent, &object)?;
    // The separator is coerced once, as units: a lossy UTF-8 round trip would
    // both cost an encoding per call and mangle a lone surrogate.
    let separator: Vec<u16> = match args.first() {
        Some(value) if !value.is_undefined() => {
            crate::context::to_string(agent, value)?.as_slice().to_vec()
        }
        _ => vec![b',' as u16],
    };
    // Assemble in UTF-16. Each element appends its units directly, so nothing
    // is encoded to UTF-8 and decoded back per element — the same defect the
    // JSON stringifier carried (see `.notes/archive/perf/perf.md`'s string records).
    //
    // A floor on the result length (one unit per element plus one separator
    // between each pair) sizes the buffer once for the common short-element
    // case; it is capped because `length` is an arbitrary array-like length,
    // and a sparse one must not turn into a huge reservation.
    let hint = (length as usize)
        .saturating_add(
            separator
                .len()
                .saturating_mul(length.saturating_sub(1) as usize),
        )
        .min(4096);
    let mut result: Vec<u16> = Vec::with_capacity(hint);
    for k in 0..length {
        if k > 0 {
            append_units(&mut result, &separator)?;
        }
        let element = match dense_own_element(&object, k) {
            Some(value) => value,
            None => get(agent, &object, &key(k))?,
        };
        // A String element appends its units directly: `to_string` would hand
        // back an owned clone (a fresh flatten cache on a rope) just to read it.
        if let Some(text) = element.as_string() {
            append_units(&mut result, text.as_slice())?;
            continue;
        }
        if matches!(element.kind(), ValueKind::Undefined | ValueKind::Null) {
            continue;
        }
        let text = crate::context::to_string(agent, &element)?;
        append_units(&mut result, text.as_slice())?;
    }
    Ok(Value::String(Handle::new(JsString::from_utf16(&result))))
}

/// spec 23.1.3.18 Array.prototype.keys.
fn keys(agent: &mut Agent, this: &Value, _args: &[Value]) -> Result<Value, JsError> {
    require_object_coercible(this)?;
    let (object, _roots) = to_object_rooted(agent, this)?;
    create_array_iterator(agent, object, ArrayIterationKind::Key)
}

/// spec 23.1.3.19 Array.prototype.lastIndexOf.
fn last_index_of(agent: &mut Agent, this: &Value, args: &[Value]) -> Result<Value, JsError> {
    require_object_coercible(this)?;
    let (object, _roots) = to_object_rooted(agent, this)?;
    let search_element = args.first().cloned().unwrap_or(Value::Undefined);
    let length = length_of_array_like(agent, &object)?;
    if length == 0 {
        return Ok(Value::Number(-1.0));
    }
    let n = if args.len() < 2 {
        length as f64 - 1.0
    } else {
        to_integer_or_infinity(to_number(&args[1])?)
    };
    let mut k = if n >= 0.0 {
        (n as u64).min(length - 1)
    } else {
        // spec step 8: a negative fromIndex is added to the length; a
        // still-negative result means "not found" (15.4.4.15-5-13.js).
        let kf = length as f64 + n;
        if kf < 0.0 {
            return Ok(Value::Number(-1.0));
        }
        kf as u64
    };
    loop {
        let present_element = match dense_own_element(&object, k) {
            Some(value) => Some(value),
            None => {
                if has_property(&object, &key(k))? {
                    Some(get(agent, &object, &key(k))?)
                } else {
                    None
                }
            }
        };
        if let Some(element) = present_element
            && is_strictly_equal(&element, &search_element)
        {
            return Ok(Value::Number(k as f64));
        }
        if k == 0 {
            break;
        }
        k -= 1;
    }
    Ok(Value::Number(-1.0))
}

/// spec 23.1.3.20 Array.prototype.map.
fn map(agent: &mut Agent, this: &Value, args: &[Value]) -> Result<Value, JsError> {
    require_object_coercible(this)?;
    let (object, _roots) = to_object_rooted(agent, this)?;
    // spec steps 3-4: the length is read before the callback is checked, so
    // a length getter's side effects and errors are visible when the
    // callback is missing or non-callable.
    let length = length_of_array_like(agent, &object)?;
    let callbackfn = args.first().cloned().unwrap_or(Value::Undefined);
    if !is_callable(&callbackfn) {
        return Err(JsError::new(
            ErrorKind::TypeError,
            "Array.prototype.map: callbackfn is not a function".into(),
        ));
    }
    let this_arg = args.get(1).cloned().unwrap_or(Value::Undefined);
    // A plain Array whose species resolution is the stock %Array% allocates an
    // ordinary dense result, and the callback can never observe that result
    // array, so the per-index CreateDataPropertyOrThrow loop is the same array
    // as one bulk extend. Building a value run keeps each callback result
    // rooted and pays one elements borrow/grow/length update instead of a
    // define per element (a define costs the dense store's barrier, length
    // mirror and generation bump, ~55 ns; `slag-dense-arrays` §9). Any other
    // species (a subclass, a user constructor, a foreign realm) keeps the
    // exact per-index path.
    if hof_bulk_on() && array_species_stock_proto(agent, &object)?.is_some() {
        let mut roots = crux::heap::RootScope::new();
        let mut values: Vec<Value> = Vec::with_capacity(length.min(4096) as usize);
        crate::builtins::function::CallbackVm::with(agent, |agent, callback| {
            for k in 0..length {
                // A hole is spec-absent: the result gets a hole too unless the
                // prototype chain shadows it, which is the only case that needs
                // the HasProperty/[[Get]] fallback.
                let present = match dense_own_element(&object, k) {
                    Some(value) => Some(value),
                    None => {
                        if has_property(&object, &key(k))? {
                            Some(get(agent, &object, &key(k))?)
                        } else {
                            None
                        }
                    }
                };
                match present {
                    Some(k_value) => {
                        roots.root_value(k_value);
                        let mapped = callback.call(
                            agent,
                            &callbackfn,
                            this_arg,
                            &[k_value, Value::Number(k as f64), object],
                        )?;
                        roots.root_value(mapped);
                        values.push(mapped);
                    }
                    None => values.push(Value::hole()),
                }
            }
            Ok(())
        })?;
        return array_from_values(agent, &values);
    }
    let array = array_species_create(agent, &object, length as f64)?;
    crate::builtins::function::CallbackVm::with(agent, |agent, callback| {
        let mut roots = crux::heap::RootScope::new();
        roots.root_box(array);
        for k in 0..length {
            let k_value = match dense_own_element(&object, k) {
                Some(value) => value,
                None => {
                    if !has_property(&object, &key(k))? {
                        continue;
                    }
                    get(agent, &object, &key(k))?
                }
            };
            roots.root_value(k_value);
            let mapped = callback.call(
                agent,
                &callbackfn,
                this_arg,
                &[k_value, Value::Number(k as f64), object],
            )?;
            roots.root_value(mapped);
            if !array.create_data_property_index(k, mapped)? {
                array.create_data_property_or_throw(&key(k), mapped)?;
            }
        }
        Ok(Value::Object(array))
    })
}

/// spec 23.1.3.21 Array.prototype.pop.
fn pop(agent: &mut Agent, this: &Value, _args: &[Value]) -> Result<Value, JsError> {
    require_object_coercible(this)?;
    let (object, _roots) = to_object_rooted(agent, this)?;
    // Fast path: a dense Array whose last slot holds an own data element —
    // pop is exactly a truncate there (see `array_pop_dense`). A hole at the
    // end (whose [[Get]] must consult the prototype chain) or a non-dense
    // receiver falls through to the exact machinery below.
    if let Some(array) = object.as_object()
        && let Some(value) = array.array_pop_dense()?
    {
        return Ok(value);
    }
    let length = length_of_array_like(agent, &object)?;
    if length == 0 {
        set_property(&object, &JsString::from_utf8("length"), Value::Number(0.0))?;
        return Ok(Value::Undefined);
    }
    let index = length - 1;
    let element = match dense_own_element(&object, index) {
        Some(value) => value,
        None => get(agent, &object, &key(index))?,
    };
    delete_property_or_throw(&object, &key(index))?;
    set_property(
        &object,
        &JsString::from_utf8("length"),
        Value::Number(index as f64),
    )?;
    Ok(element)
}

/// spec 23.1.3.22 Array.prototype.push.
/// Array.prototype.push (spec 23.1.3.22): append each argument, returning
/// the new length. Exposed for the embedding API (`Context::array_push`).
pub(crate) fn push(agent: &mut Agent, this: &Value, args: &[Value]) -> Result<Value, JsError> {
    require_object_coercible(this)?;
    let (object, _roots) = to_object_rooted(agent, this)?;
    // A genuine dense Array's length cell is authoritative (dense keeps the
    // length property mirrored), so read it directly instead of the generic
    // LengthOfArrayLike [[Get]]. Each argument appends through
    // `array_element_write` (which maintains the length + mirror), and when
    // EVERY argument took that path the trailing full [[Set]] of `length`
    // writes the value it already has — skip it. Any element that needed the
    // generic [[Set]] (a non-Array receiver, a spill, a dirty chain, ...)
    // keeps the final length set, byte-identical to before.
    let dense_length = object
        .as_object()
        .and_then(|array| array.array_length_dense());
    let mut length = match dense_length {
        Some(length) => length,
        None => length_of_array_like(agent, &object)?,
    };
    // spec 23.1.3.22 step 5: len + argCount > 2^53-1 throws before any
    // write (throws-if-integer-limit-exceeded.js).
    if length.saturating_add(args.len() as u64) > 9007199254740991 {
        return Err(JsError::new(
            ErrorKind::TypeError,
            "Array length exceeds 2^53-1".into(),
        ));
    }
    let mut all_dense = dense_length.is_some();
    for item in args {
        // A plain Array's element write goes through the dense fast path
        // (chain-checked create, length bump included); anything else falls
        // back to the full `[[Set]]`.
        if let Some(array) = object.as_object()
            && matches!(array.kind, crux::object::ObjectKind::Array(_))
            && array.array_element_write(length, *item)?.is_some()
        {
            length += 1;
            continue;
        }
        all_dense = false;
        set_property(&object, &key(length), *item)?;
        length += 1;
    }
    if !all_dense {
        set_property(
            &object,
            &JsString::from_utf8("length"),
            Value::Number(length as f64),
        )?;
    }
    Ok(Value::Number(length as f64))
}

/// The fast path of `Array.prototype.push` for a SINGLE appended element on a
/// dense Array: append through the engine's dense element write (which maintains
/// the length cell and its mirror) and return the new length. `None` declines —
/// a non-Array/non-dense receiver, a length overflow, or a write that needed the
/// generic `[[Set]]` — leaving the collection untouched, so the caller re-runs
/// the exact builtin from scratch.
pub(crate) fn push_fast(object: &Value, value: Value) -> Option<f64> {
    let ValueKind::Object(array) = object.kind() else {
        return None;
    };
    if !matches!(&array.kind, ObjectKind::Array(_)) {
        return None;
    }
    let length = array.array_length_dense()?;
    if length >= 9007199254740991 {
        return None;
    }
    if array.array_element_write(length, value).ok()?.is_some() {
        Some((length + 1) as f64)
    } else {
        None
    }
}

/// `Array.prototype.pop`'s dense fast path for the compiled intrinsic: the last
/// own element of a dense Array, or `None` when the receiver needs the exact
/// machinery (a non-dense/non-Array receiver, or a hole at the end).
pub(crate) fn pop_fast(object: &Value) -> Option<Value> {
    let ValueKind::Object(array) = object.kind() else {
        return None;
    };
    array.array_pop_dense().ok().flatten()
}

/// `Array.prototype.reverse`'s dense fast path for the compiled intrinsic:
/// `Some(())` when the in-place reversal ran, `None` when the exact machinery
/// must (a non-dense/non-Array receiver, or a hole). Returns the receiver, the
/// spec's answer.
pub(crate) fn reverse_fast(object: &Value) -> Option<()> {
    let ValueKind::Object(array) = object.kind() else {
        return None;
    };
    array.array_reverse_dense()
}

/// spec 23.1.3.23 Array.prototype.reduce.
fn reduce(agent: &mut Agent, this: &Value, args: &[Value]) -> Result<Value, JsError> {
    require_object_coercible(this)?;
    let (object, _roots) = to_object_rooted(agent, this)?;
    // spec: the length is read before the callback is checked.
    let length = length_of_array_like(agent, &object)?;
    let callbackfn = args.first().cloned().unwrap_or(Value::Undefined);
    if !is_callable(&callbackfn) {
        return Err(JsError::new(
            ErrorKind::TypeError,
            "Array.prototype.reduce: callbackfn is not a function".into(),
        ));
    }
    let mut k = 0u64;
    let mut accumulator: Option<Value> = None;
    if args.len() >= 2 {
        accumulator = Some(args[1]);
    } else {
        let mut k_present = false;
        while k < length && !k_present {
            let found = match dense_own_element(&object, k) {
                Some(value) => Some(value),
                None => {
                    if has_property(&object, &key(k))? {
                        Some(get(agent, &object, &key(k))?)
                    } else {
                        None
                    }
                }
            };
            k_present = found.is_some();
            if let Some(value) = found {
                accumulator = Some(value);
            }
            k += 1;
        }
        if !k_present {
            return Err(JsError::new(
                ErrorKind::TypeError,
                "Reduce of empty array with no initial value".into(),
            ));
        }
    }
    crate::builtins::function::CallbackVm::with(agent, |agent, callback| {
        while k < length {
            // The accumulator is a Rust local across the element read (which
            // allocates), and both it and the element are across the callback.
            let mut roots = crux::heap::RootScope::new();
            roots.root_value(accumulator.unwrap_or(Value::Undefined));
            let k_value = match dense_own_element(&object, k) {
                Some(value) => value,
                None => {
                    if !has_property(&object, &key(k))? {
                        k += 1;
                        continue;
                    }
                    get(agent, &object, &key(k))?
                }
            };
            roots.root_value(k_value);
            let current = accumulator.take().unwrap_or(Value::Undefined);
            accumulator = Some(callback.call(
                agent,
                &callbackfn,
                Value::Undefined,
                &[current, k_value, Value::Number(k as f64), object],
            )?);
            k += 1;
        }
        Ok(())
    })?;
    Ok(accumulator.unwrap_or(Value::Undefined))
}

/// spec 23.1.3.24 Array.prototype.reduceRight.
fn reduce_right(agent: &mut Agent, this: &Value, args: &[Value]) -> Result<Value, JsError> {
    require_object_coercible(this)?;
    let (object, _roots) = to_object_rooted(agent, this)?;
    // spec: the length is read before the callback is checked.
    let length = length_of_array_like(agent, &object)?;
    let callbackfn = args.first().cloned().unwrap_or(Value::Undefined);
    if !is_callable(&callbackfn) {
        return Err(JsError::new(
            ErrorKind::TypeError,
            "Array.prototype.reduceRight: callbackfn is not a function".into(),
        ));
    }
    let mut k = length as i64 - 1;
    let mut accumulator: Option<Value> = None;
    if args.len() >= 2 {
        accumulator = Some(args[1]);
    } else {
        let mut k_present = false;
        while k >= 0 && !k_present {
            let found = match dense_own_element(&object, k as u64) {
                Some(value) => Some(value),
                None => {
                    if has_property(&object, &key(k as u64))? {
                        Some(get(agent, &object, &key(k as u64))?)
                    } else {
                        None
                    }
                }
            };
            k_present = found.is_some();
            if let Some(value) = found {
                accumulator = Some(value);
            }
            k -= 1;
        }
        if !k_present {
            return Err(JsError::new(
                ErrorKind::TypeError,
                "Reduce of empty array with no initial value".into(),
            ));
        }
    }
    crate::builtins::function::CallbackVm::with(agent, |agent, callback| {
        while k >= 0 {
            // The accumulator is a Rust local across the element read (which
            // allocates), and both it and the element are across the callback.
            let mut roots = crux::heap::RootScope::new();
            roots.root_value(accumulator.unwrap_or(Value::Undefined));
            let k_value = match dense_own_element(&object, k as u64) {
                Some(value) => value,
                None => {
                    if !has_property(&object, &key(k as u64))? {
                        k -= 1;
                        continue;
                    }
                    get(agent, &object, &key(k as u64))?
                }
            };
            roots.root_value(k_value);
            let current = accumulator.take().unwrap_or(Value::Undefined);
            accumulator = Some(callback.call(
                agent,
                &callbackfn,
                Value::Undefined,
                &[current, k_value, Value::Number(k as f64), object],
            )?);
            k -= 1;
        }
        Ok(())
    })?;
    Ok(accumulator.unwrap_or(Value::Undefined))
}

/// spec 23.1.3.25 Array.prototype.reverse.
fn reverse(agent: &mut Agent, this: &Value, _args: &[Value]) -> Result<Value, JsError> {
    require_object_coercible(this)?;
    let (object, _roots) = to_object_rooted(agent, this)?;
    let length = length_of_array_like(agent, &object)?;
    let mut lower = 0u64;
    while lower < length / 2 {
        let upper = length - 1 - lower;
        let lower_name = key(lower);
        let upper_name = key(upper);
        // spec steps 7.d-7.i: the lower value is read before HasProperty of
        // the upper index, so a getter that mutates the array (e.g. its
        // length) is observed (get_if_present_with_delete.js).
        // The dense fast path answers both questions at once: a dense own
        // element is present and is its own value, so neither HasProperty nor
        // [[Get]] can run user code for it — which is why reading the lower
        // before the upper is observable only in the cases that keep the exact
        // pair below.
        let lower_value = match dense_own_element(&object, lower) {
            Some(value) => Some(value),
            None => {
                if has_property(&object, &lower_name)? {
                    Some(get(agent, &object, &lower_name)?)
                } else {
                    None
                }
            }
        };
        let upper_value = match dense_own_element(&object, upper) {
            Some(value) => Some(value),
            None => {
                if has_property(&object, &upper_name)? {
                    Some(get(agent, &object, &upper_name)?)
                } else {
                    None
                }
            }
        };
        match (lower_value, upper_value) {
            (Some(lower_value), Some(upper_value)) => {
                set_own_element(&object, lower, upper_value)?;
                set_own_element(&object, upper, lower_value)?;
            }
            (Some(lower_value), None) => {
                // spec 23.1.3.25 step 5.10: DeletePropertyOrThrow of the lower
                // index runs before Set of the upper (delete-first ordering is
                // observable through proxies, see
                // length-exceeding-integer-limit-with-proxy.js).
                delete_property_or_throw(&object, &lower_name)?;
                set_own_element(&object, upper, lower_value)?;
            }
            (None, Some(upper_value)) => {
                set_own_element(&object, lower, upper_value)?;
                delete_property_or_throw(&object, &upper_name)?;
            }
            (None, None) => {}
        }
        lower += 1;
    }
    Ok(object)
}

/// spec 23.1.3.26 Array.prototype.shift.
fn shift(agent: &mut Agent, this: &Value, _args: &[Value]) -> Result<Value, JsError> {
    require_object_coercible(this)?;
    let (object, _roots) = to_object_rooted(agent, this)?;
    let length = length_of_array_like(agent, &object)?;
    if length == 0 {
        set_property(&object, &JsString::from_utf8("length"), Value::Number(0.0))?;
        return Ok(Value::Undefined);
    }
    let first = match dense_own_element(&object, 0) {
        Some(value) => value,
        None => get(agent, &object, &key(0))?,
    };
    for k in 1..length {
        let value = match dense_own_element(&object, k) {
            Some(value) => Some(value),
            None => {
                let from_name = key(k);
                if has_property(&object, &from_name)? {
                    Some(get(agent, &object, &from_name)?)
                } else {
                    None
                }
            }
        };
        match value {
            Some(value) => set_own_element(&object, k - 1, value)?,
            None => delete_property_or_throw(&object, &key(k - 1))?,
        }
    }
    delete_property_or_throw(&object, &key(length - 1))?;
    set_property(
        &object,
        &JsString::from_utf8("length"),
        Value::Number((length - 1) as f64),
    )?;
    Ok(first)
}

/// spec 23.1.3.27 Array.prototype.slice.
fn slice(agent: &mut Agent, this: &Value, args: &[Value]) -> Result<Value, JsError> {
    require_object_coercible(this)?;
    let (object, _roots) = to_object_rooted(agent, this)?;
    let length = length_of_array_like(agent, &object)?;
    let relative_start = to_integer_or_infinity(to_number(
        &args.first().cloned().unwrap_or(Value::Undefined),
    )?);
    let mut k = if relative_start < 0.0 {
        (length as i64).saturating_add(relative_start as i64).max(0) as u64
    } else {
        (relative_start as u64).min(length)
    };
    let final_index = clamped_end(args, length)?;
    let count = final_index.saturating_sub(k);
    let array = array_species_create(agent, &object, count as f64)?;
    let mut roots = crux::heap::RootScope::new();
    roots.root_box(array);
    let mut n = 0u64;
    // Dense fast path: when the source is a dense Array and the WHOLE
    // copied range is dense-present (no holes), each index's HasProperty is
    // trivially true and Get reads the own element — the prototype chain is
    // never consulted, so a chain that shadows a hole (e.g. a property on
    // %Array.prototype%) cannot change the result. Holes (or a non-dense
    // result) keep the exact per-element HasProperty/Get path. The result's
    // length is already `count` from the species create, so its trailing
    // [[Set]] is skipped on the dense path.
    let dense = match object.kind() {
        ValueKind::Object(src) => {
            src.array_length_dense().is_some()
                // The bulk copy replaces the result's whole run, so the result
                // must already be exactly the copied length: a species
                // constructor may hand back a pre-existing array of any length
                // (`slice/create-species.js`), and that case needs the
                // per-index defines to grow it.
                && array.array_length_dense() == Some(final_index - k)
                && (k..final_index).all(|i| src.dense_element(i).is_some())
        }
        _ => false,
    };
    if dense {
        let ValueKind::Object(src) = object.kind() else {
            unreachable!("dense gate matched an object")
        };
        // One bulk copy instead of a define per index: the range was verified
        // dense-present, so its elements are the result's elements in order.
        // (An intermediate `Vec` per call measured +5.7% on a 4-element slice —
        // it cost more than the four defines it replaced — so the copy happens
        // inside crux, straight from the source's element vector.)
        array.array_copy_dense_from(&src, k as usize, final_index as usize)?;
    } else {
        while k < final_index {
            if has_property(&object, &key(k))? {
                let value = get(agent, &object, &key(k))?;
                roots.root_value(value);
                array.create_data_property_or_throw(&key(n), value)?;
            }
            k += 1;
            n += 1;
        }
        array.set(
            &JsString::from_utf8("length"),
            Value::Number(n as f64),
            true,
        )?;
    }
    Ok(Value::Object(array))
}

/// spec 23.1.3.28 Array.prototype.some.
fn some(agent: &mut Agent, this: &Value, args: &[Value]) -> Result<Value, JsError> {
    require_object_coercible(this)?;
    let (object, _roots) = to_object_rooted(agent, this)?;
    // spec: the length is read before the callback is checked.
    let length = length_of_array_like(agent, &object)?;
    let callbackfn = args.first().cloned().unwrap_or(Value::Undefined);
    if !is_callable(&callbackfn) {
        return Err(JsError::new(
            ErrorKind::TypeError,
            "Array.prototype.some: callbackfn is not a function".into(),
        ));
    }
    let this_arg = args.get(1).cloned().unwrap_or(Value::Undefined);
    crate::builtins::function::CallbackVm::with(agent, |agent, callback| {
        for k in 0..length {
            let k_value = match dense_own_element(&object, k) {
                Some(value) => value,
                None => {
                    if !has_property(&object, &key(k))? {
                        continue;
                    }
                    get(agent, &object, &key(k))?
                }
            };
            let test = callback.call(
                agent,
                &callbackfn,
                this_arg,
                &[k_value, Value::Number(k as f64), object],
            )?;
            if to_boolean(&test) {
                return Ok(Value::Boolean(true));
            }
        }
        Ok(Value::Boolean(false))
    })
}

/// SortCompare (spec 23.1.3.29.2).
/// A stable merge sort with a fallible comparator. `slice::sort_by` panics
/// when a JS comparator violates a total order — a legal, attacker-reachable
/// input — so the engine cannot use it directly.
pub(crate) fn stable_sort_by<T: Copy, F>(items: &mut [T], mut compare: F) -> Result<(), JsError>
where
    F: FnMut(&T, &T) -> Result<std::cmp::Ordering, JsError>,
{
    let len = items.len();
    if len < 2 {
        return Ok(());
    }
    let mut src = items.to_vec();
    let mut dst = items.to_vec();
    let mut width = 1usize;
    while width < len {
        let mut start = 0;
        while start < len {
            let mid = (start + width).min(len);
            let end = (start + width.saturating_mul(2)).min(len);
            let (mut left, mut right, mut out) = (start, mid, start);
            while left < mid && right < end {
                if compare(&src[left], &src[right])? == std::cmp::Ordering::Greater {
                    dst[out] = src[right];
                    right += 1;
                } else {
                    dst[out] = src[left];
                    left += 1;
                }
                out += 1;
            }
            while left < mid {
                dst[out] = src[left];
                left += 1;
                out += 1;
            }
            while right < end {
                dst[out] = src[right];
                right += 1;
                out += 1;
            }
            start = end;
        }
        std::mem::swap(&mut src, &mut dst);
        width = width.saturating_mul(2);
    }
    items.copy_from_slice(&src);
    Ok(())
}

fn sort_compare(
    agent: &mut Agent,
    comparefn: &Value,
    x: &Value,
    y: &Value,
) -> Result<f64, JsError> {
    if matches!(x.kind(), ValueKind::Undefined) && matches!(y.kind(), ValueKind::Undefined) {
        return Ok(0.0);
    }
    if matches!(x.kind(), ValueKind::Undefined) {
        return Ok(1.0);
    }
    if matches!(y.kind(), ValueKind::Undefined) {
        return Ok(-1.0);
    }
    if !matches!(comparefn.kind(), ValueKind::Undefined) {
        let v = crate::function::call_callback(agent, comparefn, Value::Undefined, &[*x, *y])?;
        let v = to_number(&v)?;
        return Ok(if v.is_nan() { 0.0 } else { v });
    }
    let x_text = crate::context::to_string(agent, x)?;
    let y_text = crate::context::to_string(agent, y)?;
    Ok(match x_text.as_slice().cmp(y_text.as_slice()) {
        std::cmp::Ordering::Less => -1.0,
        std::cmp::Ordering::Greater => 1.0,
        std::cmp::Ordering::Equal => 0.0,
    })
}

/// SortIndexedProperties (spec 23.1.3.29.1): collect the present elements,
/// sort them stably with SortCompare, write them back, and delete the tail.
fn sort_indexed_properties(
    agent: &mut Agent,
    object: &Value,
    length: u64,
    comparefn: &Value,
) -> Result<(), JsError> {
    // Fast path: a dense Array whose every index is a present primitive and
    // whose comparator is the default. A primitive's `ToString` runs no user
    // code, so nothing can mutate the receiver between collection and
    // write-back, and the generic per-element `HasProperty`/`Get`/`Set`
    // string-key machinery is equivalent to direct slot access. Holes,
    // object elements (their `ToString` can mutate the array), symbols (the
    // throw order is observable) and a supplied `comparefn` keep the generic
    // path.
    if matches!(comparefn.kind(), ValueKind::Undefined)
        && let ValueKind::Object(object_ref) = object.kind()
        && let crux::object::ObjectKind::Array(slots) = &object_ref.kind
        && slots.dense.get()
    {
        let direct = {
            let elements = slots.elements();
            (elements.len() as u64 == length
                && elements
                    .iter()
                    .all(|value| !value.is_hole() && pure_default_sort_element(value)))
            .then(|| elements.to_vec())
        };
        if let Some(items) = direct {
            // Precompute the default comparator's text once per element: the
            // spec calls ToString per comparison, but for these primitives it
            // is pure and deterministic, so the reduction is unobservable.
            let mut keyed: Vec<(Value, JsString)> = Vec::with_capacity(items.len());
            for value in items {
                let text = crate::context::to_string(agent, &value)?;
                keyed.push((value, text));
            }
            keyed.sort_by(|(_, a), (_, b)| a.as_slice().cmp(b.as_slice()));
            let mut elements = slots.elements_mut();
            for (j, (value, _)) in keyed.iter().enumerate() {
                crux::heap::write_barrier_element(&**slots, *value, j as u64);
                elements[j] = *value;
            }
            drop(elements);
            object_ref.bump_generation();
            return Ok(());
        }
    }
    // The generic path collects elements into a local Vec and then runs the
    // comparator (user code that allocates) and write-back, so each collected
    // value is rooted across those calls.
    let mut roots = crux::heap::RootScope::new();
    let mut items: Vec<Value> = Vec::new();
    for k in 0..length {
        let name = key(k);
        if has_property(object, &name)? {
            let value = get(agent, object, &name)?;
            roots.root_value(value);
            items.push(value);
        }
    }
    stable_sort_by(&mut items, |a, b| {
        // comparefn-stop-after-error.js: no further calls once a comparison
        // returned an abrupt completion.
        let value = sort_compare(agent, comparefn, a, b)?;
        Ok(value.partial_cmp(&0.0).unwrap_or(std::cmp::Ordering::Equal))
    })?;
    for (j, item) in items.iter().enumerate() {
        set_property(object, &key(j as u64), *item)?;
    }
    for k in items.len() as u64..length {
        delete_property_or_throw(object, &key(k))?;
    }
    Ok(())
}

/// Whether a value's default `ToString` runs no user code and cannot mutate
/// the array being sorted: every primitive except a Symbol (whose ToString
/// throws, and the throw order is observable, so it keeps the generic path).
fn pure_default_sort_element(value: &Value) -> bool {
    matches!(
        value.kind(),
        ValueKind::Number(_)
            | ValueKind::String(_)
            | ValueKind::Boolean(_)
            | ValueKind::Undefined
            | ValueKind::Null
            | ValueKind::BigInt(_)
    )
}

/// spec 23.1.3.29 Array.prototype.sort.
fn sort(agent: &mut Agent, this: &Value, args: &[Value]) -> Result<Value, JsError> {
    require_object_coercible(this)?;
    let (object, _roots) = to_object_rooted(agent, this)?;
    let comparefn = args.first().cloned().unwrap_or(Value::Undefined);
    if !matches!(comparefn.kind(), ValueKind::Undefined) && !is_callable(&comparefn) {
        return Err(JsError::new(
            ErrorKind::TypeError,
            "Array.prototype.sort: comparefn is not a function".into(),
        ));
    }
    let length = length_of_array_like(agent, &object)?;
    sort_indexed_properties(agent, &object, length, &comparefn)?;
    Ok(object)
}

/// spec 23.1.3.30 Array.prototype.splice.
fn splice(agent: &mut Agent, this: &Value, args: &[Value]) -> Result<Value, JsError> {
    require_object_coercible(this)?;
    let (object, _roots) = to_object_rooted(agent, this)?;
    let length = length_of_array_like(agent, &object)?;
    let relative_start = to_integer_or_infinity(to_number(
        &args.first().cloned().unwrap_or(Value::Undefined),
    )?);
    let actual_start = if relative_start < 0.0 {
        (length as i64).saturating_add(relative_start as i64).max(0) as u64
    } else {
        (relative_start as u64).min(length)
    };
    let item_count = args.len().saturating_sub(2) as u64;
    let actual_delete_count = if args.is_empty() {
        // spec step 5: no arguments deletes nothing (clamps-length-to-
        // integer-limit.js).
        0
    } else if args.len() < 2 {
        length - actual_start
    } else {
        let delete_count = to_integer_or_infinity(to_number(&args[1])?);
        (delete_count.max(0.0) as u64).min(length - actual_start)
    };
    // spec 23.1.3.30 step 8: the new length must not exceed 2^53-1 (the
    // fixture `throws-if-integer-limit-exceeded` relies on this throwing
    // before any shifting, which would otherwise loop over the huge tail).
    let new_length = length + item_count - actual_delete_count;
    if new_length > 9007199254740991 {
        return Err(JsError::new(
            ErrorKind::TypeError,
            "Array length exceeds 2^53-1".into(),
        ));
    }
    let removed = array_species_create(agent, &object, actual_delete_count as f64)?;
    let mut roots = crux::heap::RootScope::new();
    roots.root_box(removed);
    for k in 0..actual_delete_count {
        let value = match dense_own_element(&object, actual_start + k) {
            Some(value) => Some(value),
            None => {
                let from_name = key(actual_start + k);
                if has_property(&object, &from_name)? {
                    Some(get(agent, &object, &from_name)?)
                } else {
                    None
                }
            }
        };
        if let Some(value) = value {
            roots.root_value(value);
            if !removed.create_data_property_index(k, value)? {
                removed.create_data_property_or_throw(&key(k), value)?;
            }
        }
    }
    removed.set(
        &JsString::from_utf8("length"),
        Value::Number(actual_delete_count as f64),
        true,
    )?;
    if item_count < actual_delete_count {
        for k in actual_start..(length - actual_delete_count) {
            let from = k + actual_delete_count;
            let to = k + item_count;
            let value = match dense_own_element(&object, from) {
                Some(value) => Some(value),
                None => {
                    let from_name = key(from);
                    if has_property(&object, &from_name)? {
                        Some(get(agent, &object, &from_name)?)
                    } else {
                        None
                    }
                }
            };
            match value {
                Some(value) => {
                    roots.root_value(value);
                    set_own_element(&object, to, value)?;
                }
                None => delete_property_or_throw(&object, &key(to))?,
            }
        }
        let mut k = length;
        while k > length - actual_delete_count + item_count {
            k -= 1;
            delete_property_or_throw(&object, &key(k))?;
        }
    } else if item_count > actual_delete_count {
        // spec steps 13.a-b: shift the tail up backwards (k decrements after
        // the copy, so the last iteration moves O[actualStart + count]).
        let mut k = length - actual_delete_count;
        while k > actual_start {
            let from = k + actual_delete_count - 1;
            let to = k + item_count - 1;
            let value = match dense_own_element(&object, from) {
                Some(value) => Some(value),
                None => {
                    let from_name = key(from);
                    if has_property(&object, &from_name)? {
                        Some(get(agent, &object, &from_name)?)
                    } else {
                        None
                    }
                }
            };
            match value {
                Some(value) => {
                    roots.root_value(value);
                    set_own_element(&object, to, value)?;
                }
                None => delete_property_or_throw(&object, &key(to))?,
            }
            k -= 1;
        }
    }
    for (j, item) in args.iter().skip(2).enumerate() {
        set_own_element(&object, actual_start + j as u64, *item)?;
    }
    let new_length = length - actual_delete_count + item_count;
    set_property(
        &object,
        &JsString::from_utf8("length"),
        Value::Number(new_length as f64),
    )?;
    Ok(Value::Object(removed))
}

/// spec 23.1.3.31 Array.prototype.toLocaleString (ECMA-402 §20.5.1: the
/// element's toLocaleString is invoked with the locales/options arguments).
fn to_locale_string(agent: &mut Agent, this: &Value, args: &[Value]) -> Result<Value, JsError> {
    require_object_coercible(this)?;
    let (object, _roots) = to_object_rooted(agent, this)?;
    let length = length_of_array_like(agent, &object)?;
    let locales = args.first().cloned().unwrap_or(Value::Undefined);
    let options = args.get(1).cloned().unwrap_or(Value::Undefined);
    let mut result: Vec<u16> = Vec::new();
    for k in 0..length {
        if k > 0 {
            append_units(&mut result, &[b',' as u16])?;
        }
        let element = match dense_own_element(&object, k) {
            Some(value) => value,
            None => get(agent, &object, &key(k))?,
        };
        if matches!(element.kind(), ValueKind::Undefined | ValueKind::Null) {
            continue;
        }
        let boxed = crate::context::to_object(agent, &element)?;
        // GetV (spec 7.3.2): the *receiver* is the primitive, so a
        // `toLocaleString` accessor observes a primitive `this`.
        let method = crate::context::get_property_key(
            agent,
            &boxed,
            &PropertyKey::from_utf8("toLocaleString"),
            element,
        )?;
        // spec steps 10-12: the method is invoked with the *element* as the
        // receiver (not the box), so a primitives' overridden toString sees
        // the primitive (primitive_this_value.js); the locales and options
        // arguments pass through.
        let text = crate::function::call_callback(agent, &method, element, &[locales, options])?;
        let text = crate::context::to_string(agent, &text)?;
        append_units(&mut result, text.as_slice())?;
    }
    Ok(Value::String(Handle::new(JsString::from_utf16(&result))))
}

/// spec 23.1.3.32 Array.prototype.toReversed.
fn to_reversed(agent: &mut Agent, this: &Value, _args: &[Value]) -> Result<Value, JsError> {
    require_object_coercible(this)?;
    let (object, _roots) = to_object_rooted(agent, this)?;
    let length = length_of_array_like(agent, &object)?;
    // spec step 3: ArrayCreate — @@species is ignored (ignores-species.js).
    let array = array_create(agent, length as f64)?;
    for k in 0..length {
        let from_name = key(length - 1 - k);
        let value = get(agent, &object, &from_name)?;
        array.create_data_property_or_throw(&key(k), value)?;
    }
    Ok(Value::Object(array))
}

/// spec 23.1.3.33 Array.prototype.toSorted.
fn to_sorted(agent: &mut Agent, this: &Value, args: &[Value]) -> Result<Value, JsError> {
    require_object_coercible(this)?;
    let (object, _roots) = to_object_rooted(agent, this)?;
    let comparefn = args.first().cloned().unwrap_or(Value::Undefined);
    if !matches!(comparefn.kind(), ValueKind::Undefined) && !is_callable(&comparefn) {
        return Err(JsError::new(
            ErrorKind::TypeError,
            "Array.prototype.toSorted: comparefn is not a function".into(),
        ));
    }
    let length = length_of_array_like(agent, &object)?;
    // spec step 6: ArrayCreate — @@species is ignored (ignores-species.js).
    let array = array_create(agent, length as f64)?;
    // A dense-present source copies its run in one pass: the per-index define
    // loop below was 11.8% of a `slice` profile, and it is the same work here.
    // A hole (or a non-dense source) keeps the loop: its `[[Get]]` must consult
    // the prototype chain, which the bulk copy cannot do.
    let dense_source = match object.kind() {
        ValueKind::Object(src)
            if src.array_length_dense().is_some()
                && (0..length).all(|index| src.dense_element(index).is_some()) =>
        {
            Some(src)
        }
        _ => None,
    };
    if let Some(src) = dense_source {
        array.array_copy_dense_from(&src, 0, length as usize)?;
    } else {
        for k in 0..length {
            let value = match dense_own_element(&object, k) {
                Some(value) => value,
                None => get(agent, &object, &key(k))?,
            };
            if !array.create_data_property_index(k, value)? {
                array.create_data_property_or_throw(&key(k), value)?;
            }
        }
    }
    let copy = Value::Object(array);
    sort_indexed_properties(agent, &copy, length, &comparefn)?;
    Ok(copy)
}

/// spec 23.1.3.34 Array.prototype.toSpliced.
fn to_spliced(agent: &mut Agent, this: &Value, args: &[Value]) -> Result<Value, JsError> {
    require_object_coercible(this)?;
    let (object, _roots) = to_object_rooted(agent, this)?;
    let length = length_of_array_like(agent, &object)?;
    let relative_start = to_integer_or_infinity(to_number(
        &args.first().cloned().unwrap_or(Value::Undefined),
    )?);
    let actual_start = if relative_start < 0.0 {
        (length as i64).saturating_add(relative_start as i64).max(0) as u64
    } else {
        (relative_start as u64).min(length)
    };
    let insert_count = args.len().saturating_sub(2) as u64;
    // spec steps 8-9: no arguments delete nothing; a missing deleteCount
    // (start only) deletes the tail — unlike splice's no-arg case.
    let actual_delete_count = if args.is_empty() {
        0
    } else if args.len() < 2 {
        length - actual_start
    } else {
        let delete_count = to_integer_or_infinity(to_number(&args[1])?);
        (delete_count.max(0.0) as u64).min(length - actual_start)
    };
    let new_length = length - actual_delete_count + insert_count;
    // spec step 12: the new length must not exceed 2^53-1 (TypeError), and
    // ArrayCreate rejects lengths over 2^32-1 with a RangeError
    // (length-exceeding-array-length-limit.js).
    if new_length > 9007199254740991 {
        return Err(JsError::new(
            ErrorKind::TypeError,
            "Array length exceeds 2^53-1".into(),
        ));
    }
    // spec step 13: ArrayCreate — @@species is ignored (ignores-species.js).
    let array = array_create(agent, new_length as f64)?;
    // spec steps 11-14: copy the prefix, insert the items, copy the suffix.
    let mut i = 0u64;
    while i < actual_start {
        let value = match dense_own_element(&object, i) {
            Some(value) => value,
            None => get(agent, &object, &key(i))?,
        };
        if !array.create_data_property_index(i, value)? {
            array.create_data_property_or_throw(&key(i), value)?;
        }
        i += 1;
    }
    for item in args.iter().skip(2) {
        if !array.create_data_property_index(i, *item)? {
            array.create_data_property_or_throw(&key(i), *item)?;
        }
        i += 1;
    }
    let mut r = actual_start + actual_delete_count;
    while r < length {
        let value = match dense_own_element(&object, r) {
            Some(value) => value,
            None => get(agent, &object, &key(r))?,
        };
        if !array.create_data_property_index(i, value)? {
            array.create_data_property_or_throw(&key(i), value)?;
        }
        i += 1;
        r += 1;
    }
    Ok(Value::Object(array))
}

/// spec 23.1.3.35 Array.prototype.toString.
fn to_string_method(agent: &mut Agent, this: &Value, _args: &[Value]) -> Result<Value, JsError> {
    require_object_coercible(this)?;
    let (object, _roots) = to_object_rooted(agent, this)?;
    let join_method = get(agent, &object, &JsString::from_utf8("join"))?;
    let func = if is_callable(&join_method) {
        join_method
    } else {
        agent
            .current_realm()?
            .intrinsics
            .get("%Object.prototype.toString%")
            .unwrap_or(Value::Undefined)
    };
    crate::function::call_callback(agent, &func, object, &[])
}

/// spec 23.1.3.36 Array.prototype.unshift.
fn unshift(agent: &mut Agent, this: &Value, args: &[Value]) -> Result<Value, JsError> {
    require_object_coercible(this)?;
    let (object, _roots) = to_object_rooted(agent, this)?;
    let length = length_of_array_like(agent, &object)?;
    let arg_count = args.len() as u64;
    if arg_count > 0 {
        if length + arg_count > 9007199254740991.0 as u64 {
            return Err(JsError::new(
                ErrorKind::TypeError,
                "Array length overflow".into(),
            ));
        }
        let mut k = length;
        while k > 0 {
            k -= 1;
            let to = k + arg_count;
            let value = match dense_own_element(&object, k) {
                Some(value) => Some(value),
                None => {
                    let from_name = key(k);
                    if has_property(&object, &from_name)? {
                        Some(get(agent, &object, &from_name)?)
                    } else {
                        None
                    }
                }
            };
            match value {
                Some(value) => set_own_element(&object, to, value)?,
                None => delete_property_or_throw(&object, &key(to))?,
            }
        }
        for (j, item) in args.iter().enumerate() {
            set_own_element(&object, j as u64, *item)?;
        }
    }
    let new_length = length + arg_count;
    set_property(
        &object,
        &JsString::from_utf8("length"),
        Value::Number(new_length as f64),
    )?;
    Ok(Value::Number(new_length as f64))
}

/// spec 23.1.3.37 Array.prototype.values.
fn values(agent: &mut Agent, this: &Value, _args: &[Value]) -> Result<Value, JsError> {
    require_object_coercible(this)?;
    let (object, _roots) = to_object_rooted(agent, this)?;
    create_array_iterator(agent, object, ArrayIterationKind::Value)
}

/// spec 23.1.3.38 Array.prototype.with.
fn with(agent: &mut Agent, this: &Value, args: &[Value]) -> Result<Value, JsError> {
    require_object_coercible(this)?;
    let (object, _roots) = to_object_rooted(agent, this)?;
    let length = length_of_array_like(agent, &object)?;
    let relative_index = to_integer_or_infinity(to_number(
        &args.first().cloned().unwrap_or(Value::Undefined),
    )?);
    let actual_index = if relative_index >= 0.0 {
        relative_index as u64
    } else {
        (length as i64).saturating_add(relative_index as i64) as u64
    };
    if actual_index >= length {
        return Err(JsError::new(
            ErrorKind::RangeError,
            "Index out of range".into(),
        ));
    }
    let value = args.get(1).cloned().unwrap_or(Value::Undefined);
    // spec step 8: ArrayCreate — @@species is ignored (ignores-species.js).
    let array = array_create(agent, length as f64)?;
    for i in 0..length {
        let name = key(i);
        let new_value = if i == actual_index {
            value
        } else {
            get(agent, &object, &name)?
        };
        array.create_data_property_or_throw(&name, new_value)?;
    }
    Ok(Value::Object(array))
}

/// CreateIterResultObject (spec 7.3.17).
fn iter_result(agent: &Agent, value: Value, done: bool) -> Result<Value, JsError> {
    crate::context::create_iter_result_object(agent, value, done).map(Value::Object)
}

/// spec 23.1.5.2.1 ArrayIterator.prototype.next.
fn array_iterator_next(agent: &mut Agent, this: &Value, _args: &[Value]) -> Result<Value, JsError> {
    let ValueKind::Object(obj) = this.kind() else {
        return Err(JsError::new(
            ErrorKind::TypeError,
            "Array Iterator.prototype.next requires an Array Iterator".into(),
        ));
    };
    let Some((array, index, kind, _)) =
        agent.roots.array_iter_data.borrow().get(&obj.id()).cloned()
    else {
        return Err(JsError::new(
            ErrorKind::TypeError,
            "Incompatible receiver".into(),
        ));
    };
    if matches!(array.kind(), ValueKind::Undefined) {
        return iter_result(agent, Value::Undefined, true);
    }
    // spec %ArrayIteratorPrototype%.next step 5.a: iterating a TypedArray
    // whose view is out of bounds (detached, or resized past the view's
    // bounds) throws (resizable-buffer iterator fixtures).
    if let ValueKind::Object(iter_obj) = array.kind()
        && let crux::object::ObjectKind::IntegerIndexed(slots) = &iter_obj.kind
        && (slots.buffer.is_detached() || crate::builtins::typed_array::view_out_of_bounds(slots))
    {
        return Err(JsError::new(
            ErrorKind::TypeError,
            "TypedArray view is out of bounds".into(),
        ));
    }
    let length = if let ValueKind::Object(iter_obj) = array.kind()
        && let crux::object::ObjectKind::IntegerIndexed(slots) = &iter_obj.kind
    {
        // spec 23.1.5.2.1 step 8.b: a typed array's iteration length is its
        // [[ArrayLength]], never the (shadowable) `length` property.
        crux::object::typed_array_effective_length(slots) as u64
    } else {
        length_of_array_like(agent, &array)?
    };
    let next_index = index as u64;
    if next_index >= length {
        agent
            .roots
            .array_iter_data
            .borrow_mut()
            .insert(obj.id(), (Value::Undefined, index, kind, obj.as_any()));
        return iter_result(agent, Value::Undefined, true);
    }
    let name = key(next_index);
    let value = match kind {
        0 => {
            let element = get_property(agent, &array, &name, array)?;
            array_from_values(agent, &[Value::Number(next_index as f64), element])?
        }
        1 => Value::Number(next_index as f64),
        _ => get_property(agent, &array, &name, array)?,
    };
    agent.roots.array_iter_data.borrow_mut().insert(
        obj.id(),
        (array, next_index as usize + 1, kind, obj.as_any()),
    );
    iter_result(agent, value, false)
}

/// The `Array.fromAsync` continuation phases (spec 23.1.2.4.1): which Await
/// the pending handler is waiting on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FromAsyncPhase {
    /// Awaiting the IteratorStep result.
    Step,
    /// Awaiting a raw array-like element value (before mapping).
    Element,
    /// Awaiting the mapped value.
    Mapped,
}

/// The mutable state of the `Array.fromAsync` closure, shared across the
/// job-queue continuations.
#[derive(Debug)]
pub struct FromAsyncState {
    pub array: Value,
    pub items: Value,
    pub mapfn: Value,
    pub this_arg: Value,
    pub is_array_like: bool,
    pub len: u64,
    pub iterator: Option<IteratorRecord>,
    pub k: u64,
    pub capability: PromiseCapability,
    pub(crate) phase: FromAsyncPhase,
}

impl Trace for FromAsyncState {
    fn trace(&self, visit: &mut dyn FnMut(GcAny)) {
        self.array.trace(visit);
        self.items.trace(visit);
        self.mapfn.trace(visit);
        self.this_arg.trace(visit);
        if let Some(record) = &self.iterator {
            record.iterator.trace(visit);
            record.next.trace(visit);
        }
        self.capability.trace(visit);
    }
}

/// AsyncIteratorClose with a throw completion (spec 27.1.4.1 steps 6-7),
/// best-effort: the original error always wins, so a throwing `return` (or a
/// non-object `return` result) is swallowed.
fn from_async_iterator_close(agent: &mut Agent, iterator: &IteratorRecord) {
    let _ = crate::expr::iterator_close_throw(agent, iterator);
}

/// Attach the next Await of the fromAsync loop: `value` becomes a promise,
/// and the fresh handlers resume `state` (or reject the capability).
fn attach_from_async_await(
    agent: &mut Agent,
    state: Rc<RefCell<FromAsyncState>>,
    value: Value,
) -> Result<(), JsError> {
    // The state (whose fields include the array and the capability's promise)
    // is only registered in the traced handler table once the first handler is
    // made below; `promise_resolve` and the handler builds allocate before that.
    let mut roots = crux::heap::RootScope::new();
    roots.root(&state);
    let promise_ctor = agent
        .current_realm()?
        .intrinsics
        .get("%Promise%")
        .unwrap_or(Value::Undefined);
    let promise = crate::promise::promise_resolve(agent, &promise_ctor, value)?;
    roots.root_value(promise);
    let on_fulfilled = make_from_async_handler(agent, state.clone(), false)?;
    roots.root_value(on_fulfilled);
    let on_rejected = make_from_async_handler(agent, state.clone(), true)?;
    roots.root_value(on_rejected);
    crate::promise::perform_promise_then(
        agent,
        &promise,
        Some(on_fulfilled),
        Some(on_rejected),
        None,
    )?;
    Ok(())
}

fn make_from_async_handler(
    agent: &mut Agent,
    state: Rc<RefCell<FromAsyncState>>,
    is_reject: bool,
) -> Result<Value, JsError> {
    let closure = Function::create_builtin(
        Some(JsString::from_utf8("")),
        1,
        placeholder("fromAsync handler"),
        None,
        None,
    )?;
    agent
        .roots
        .array_from_async
        .borrow_mut()
        .insert(closure.id(), (state, is_reject));
    Ok(Value::Function(closure))
}

/// Reject the fromAsync capability with `error`, closing the iterator first
/// when it is being driven (IfAbruptCloseAsyncIterator with a throw
/// completion: the original error wins, a throwing `return` is swallowed).
fn from_async_reject(
    agent: &mut Agent,
    state: &Rc<RefCell<FromAsyncState>>,
    error: JsError,
) -> Result<(), JsError> {
    let (reject, iterator) = {
        let state = state.borrow();
        (state.capability.reject, state.iterator.clone())
    };
    if let Some(record) = iterator {
        from_async_iterator_close(agent, &record);
    }
    let rejection = crate::promise::error_value(agent, &error);
    crate::function::call_callback(agent, &reject, Value::Undefined, &[rejection])?;
    Ok(())
}

/// Set the result's `length` (spec 23.1.2.4.1 steps 13.d.i / 14.j) and
/// resolve the capability. A failing Set (e.g. a read-only length or a
/// throwing setter) rejects instead.
fn from_async_finish(
    agent: &mut Agent,
    state: &Rc<RefCell<FromAsyncState>>,
    len: u64,
) -> Result<Value, JsError> {
    let (array, resolve) = {
        let state = state.borrow();
        (state.array, state.capability.resolve)
    };
    if let Err(error) = object_of(&array)?.set(
        &JsString::from_utf8("length"),
        Value::Number(len as f64),
        true,
    ) {
        from_async_reject(agent, state, error)?;
        return Ok(Value::Undefined);
    }
    crate::function::call_callback(agent, &resolve, Value::Undefined, &[array])?;
    Ok(Value::Undefined)
}

/// Define `array[k] = value`, advance k, and continue the loop: the
/// array-like path awaits the next raw element, the iterator path takes the
/// next IteratorStep (spec 23.1.2.4.1 steps 13.g-i / 14.h-i).
fn from_async_define_and_advance(
    agent: &mut Agent,
    state: &Rc<RefCell<FromAsyncState>>,
    value: Value,
) -> Result<Value, JsError> {
    let k = state.borrow().k;
    let array = state.borrow().array;
    if let Err(error) = object_of(&array)?.create_data_property_or_throw(&key(k), value) {
        from_async_reject(agent, state, error)?;
        return Ok(Value::Undefined);
    }
    state.borrow_mut().k = k + 1;
    let (is_array_like, len, items) = {
        let state = state.borrow();
        (state.is_array_like, state.len, state.items)
    };
    if is_array_like {
        let k = state.borrow().k;
        if k >= len {
            return from_async_finish(agent, state, len);
        }
        let next = match get(agent, &items, &key(k)) {
            Ok(next) => next,
            Err(error) => {
                from_async_reject(agent, state, error)?;
                return Ok(Value::Undefined);
            }
        };
        state.borrow_mut().phase = FromAsyncPhase::Element;
        if let Err(error) = attach_from_async_await(agent, state.clone(), next) {
            from_async_reject(agent, state, error)?;
        }
        return Ok(Value::Undefined);
    }
    // Iterator path: Await(IteratorStep(iteratorRecord)).
    let (iterator, next) = {
        let state = state.borrow();
        let record = state.iterator.as_ref().ok_or_else(|| {
            JsError::new(ErrorKind::TypeError, "fromAsync iterator missing".into())
        })?;
        (record.iterator, record.next)
    };
    let step_promise = match crate::function::call_callback(agent, &next, iterator, &[]) {
        Ok(promise) => promise,
        Err(error) => {
            from_async_reject(agent, state, error)?;
            return Ok(Value::Undefined);
        }
    };
    state.borrow_mut().phase = FromAsyncPhase::Step;
    if let Err(error) = attach_from_async_await(agent, state.clone(), step_promise) {
        from_async_reject(agent, state, error)?;
    }
    Ok(Value::Undefined)
}

/// Resume the fromAsync loop with the resolved await value.
fn from_async_resume(
    agent: &mut Agent,
    state: Rc<RefCell<FromAsyncState>>,
    value: Value,
) -> Result<Value, JsError> {
    let phase = state.borrow().phase;
    match phase {
        FromAsyncPhase::Step => {
            // `value` is the resolved iterator result object.
            let done = to_boolean(&get_property(
                agent,
                &value,
                &JsString::from_utf8("done"),
                value,
            )?);
            if done {
                // spec step 13.d: Set(A, "length", k, true) before returning.
                let k = state.borrow().k;
                return from_async_finish(agent, &state, k);
            }
            let step_value = get_property(agent, &value, &JsString::from_utf8("value"), value)?;
            let mapping = !matches!(state.borrow().mapfn.kind(), ValueKind::Undefined);
            if mapping {
                from_async_map_and_await(agent, &state, step_value)
            } else {
                // spec steps 13.f-g: without a mapper the iterator value is
                // defined directly — it must not be awaited.
                from_async_define_and_advance(agent, &state, step_value)
            }
        }
        FromAsyncPhase::Element => {
            // `value` is the resolved array-like element (spec step 14.e);
            // map it when a mapper is present, else define it directly.
            let mapping = !matches!(state.borrow().mapfn.kind(), ValueKind::Undefined);
            if mapping {
                from_async_map_and_await(agent, &state, value)
            } else {
                from_async_define_and_advance(agent, &state, value)
            }
        }
        FromAsyncPhase::Mapped => from_async_define_and_advance(agent, &state, value),
    }
}

/// Map the step/element value (when a mapper is present) and await it. The
/// array-like path defines its element directly after the raw-element await
/// (spec 23.1.2.4.1 steps 14.e-h), and the iterator path without a mapper
/// defines its value without awaiting at all (steps 13.f-g); both skip this
/// when no mapper is present, so the mapfn here is always defined.
fn from_async_map_and_await(
    agent: &mut Agent,
    state: &Rc<RefCell<FromAsyncState>>,
    value: Value,
) -> Result<Value, JsError> {
    let (mapfn, this_arg, k, array) = {
        let state = state.borrow();
        (state.mapfn, state.this_arg, state.k, state.array)
    };
    let mapped = if matches!(mapfn.kind(), ValueKind::Undefined) {
        value
    } else {
        match crate::function::call_callback(
            agent,
            &mapfn,
            this_arg,
            &[value, Value::Number(k as f64), array],
        ) {
            Ok(mapped) => mapped,
            Err(error) => {
                from_async_reject(agent, state, error)?;
                return Ok(Value::Undefined);
            }
        }
    };
    state.borrow_mut().phase = FromAsyncPhase::Mapped;
    if let Err(error) = attach_from_async_await(agent, state.clone(), mapped) {
        from_async_reject(agent, state, error)?;
    }
    Ok(Value::Undefined)
}

/// spec 23.1.2.4 Array.fromAsync. Any failure rejects the capability — the
/// call never throws synchronously (an async-test harness asserts that).
fn from_async(agent: &mut Agent, this: &Value, args: &[Value]) -> Result<Value, JsError> {
    let promise_ctor = agent
        .current_realm()?
        .intrinsics
        .get("%Promise%")
        .unwrap_or(Value::Undefined);
    let capability = crate::promise::new_promise_capability(agent, &promise_ctor)?;
    // The capability is a Rust local until the state takes it, across the array
    // construction and iterator setup below.
    let mut roots = crux::heap::RootScope::new();
    roots.root(&capability);
    let reject = capability.reject;
    let promise = capability.promise;
    let result = (|| -> Result<(), JsError> {
        let items = args.first().cloned().unwrap_or(Value::Undefined);
        let mapfn = args.get(1).cloned().unwrap_or(Value::Undefined);
        let this_arg = args.get(2).cloned().unwrap_or(Value::Undefined);
        let mapping = !matches!(mapfn.kind(), ValueKind::Undefined);
        if mapping && !is_callable(&mapfn) {
            return Err(JsError::new(
                ErrorKind::TypeError,
                "Array.fromAsync: mapfn is not a function".into(),
            ));
        }
        // spec 23.1.2.4 steps 3-7: @@asyncIterator, then @@iterator (wrapped
        // in an AsyncFromSyncIterator), then the array-like path over
        // ToObject(items).
        let using_async = get_method(agent, &items, "@@asyncIterator")?;
        let using_sync = if using_async.is_some() {
            None
        } else {
            get_method(agent, &items, "@@iterator")?
        };
        let mut iterator = None;
        let (is_array_like, len, items, array) = if using_async.is_some() || using_sync.is_some() {
            // GetIterator with the already-obtained method: the spec reads
            // @@asyncIterator / @@iterator once (Array.fromAsync step 3.b/
            // 4.b) and passes the method into GetIterator, which must not
            // re-read the property (the observer fixtures assert the exact
            // read count).
            iterator = Some(async_iterator_from(agent, &items, using_async, using_sync)?);
            // spec step 4: Construct(C) with no arguments (no @@species).
            let array = if crate::function::is_constructor(agent, this) {
                crate::function::construct(agent, this, &[], this)?
            } else {
                Value::Object(array_create(agent, 0.0)?)
            };
            (false, 0, items, array)
        } else {
            // Array-like path: ToObject, then LengthOfArrayLike (primitives
            // get their wrapper, so Number.prototype[0] etc. are visible),
            // then Construct(C, « len ») or ArrayCreate(len).
            let array_like = crate::context::to_object(agent, &items)?;
            let len = length_of_array_like(agent, &array_like)?;
            let array = if crate::function::is_constructor(agent, this) {
                crate::function::construct(agent, this, &[Value::Number(len as f64)], this)?
            } else {
                Value::Object(array_create(agent, len as f64)?)
            };
            (true, len, array_like, array)
        };
        let state = Rc::new(RefCell::new(FromAsyncState {
            array,
            items,
            mapfn,
            this_arg,
            is_array_like,
            len,
            iterator,
            k: 0,
            capability,
            phase: FromAsyncPhase::Mapped,
        }));
        roots.root(&state);
        // Kick the loop: the first Await is on the raw element 0
        // (array-like) or on the first IteratorStep (iterator path).
        if is_array_like {
            if len == 0 {
                // spec step 14.j: no elements are read for a 0-length
                // array-like; the length is set and the loop resolves.
                let (array, resolve) = {
                    let state = state.borrow();
                    (state.array, state.capability.resolve)
                };
                if let Err(error) =
                    object_of(&array)?.set(&JsString::from_utf8("length"), Value::Number(0.0), true)
                {
                    from_async_reject(agent, &state, error)?;
                } else {
                    crate::function::call_callback(agent, &resolve, Value::Undefined, &[array])?;
                }
                return Ok(());
            }
            let items = state.borrow().items;
            let next = get(agent, &items, &key(0))?;
            state.borrow_mut().phase = FromAsyncPhase::Element;
            if let Err(error) = attach_from_async_await(agent, state.clone(), next) {
                from_async_reject(agent, &state, error)?;
            }
        } else {
            state.borrow_mut().phase = FromAsyncPhase::Step;
            let (iterator, next) = {
                let state = state.borrow();
                let record = state.iterator.as_ref().ok_or_else(|| {
                    JsError::new(ErrorKind::TypeError, "fromAsync iterator missing".into())
                })?;
                (record.iterator, record.next)
            };
            let step_promise = crate::function::call_callback(agent, &next, iterator, &[])?;
            attach_from_async_await(agent, state.clone(), step_promise)?;
        }
        Ok(())
    })();
    if let Err(error) = result {
        let rejection = crate::promise::error_value(agent, &error);
        crate::function::call_callback(agent, &reject, Value::Undefined, &[rejection])?;
    }
    Ok(promise)
}

/// GetIterator for fromAsync: prefer the obtained @@asyncIterator, fall back
/// to the obtained @@iterator wrapped in an AsyncFromSyncIterator (spec
/// 23.1.2.4.1 steps 3-4; the methods come from the caller so the properties
/// are read exactly once).
fn async_iterator_from(
    agent: &mut Agent,
    items: &Value,
    async_method: Option<Value>,
    sync_method: Option<Value>,
) -> Result<IteratorRecord, JsError> {
    if let Some(method) = async_method {
        let iterator = crate::function::call_callback(agent, &method, *items, &[])?;
        let next = get_property(agent, &iterator, &JsString::from_utf8("next"), iterator)?;
        if !is_callable(&next) {
            return Err(JsError::new(
                ErrorKind::TypeError,
                "Async iterator's next method is not callable".into(),
            ));
        }
        return Ok(IteratorRecord { iterator, next });
    }
    let Some(sync_method) = sync_method else {
        return Err(JsError::new(
            ErrorKind::TypeError,
            "Value is not async iterable or iterable".into(),
        ));
    };
    let sync_iterator = crate::function::call_callback(agent, &sync_method, *items, &[])?;
    let next = get_property(
        agent,
        &sync_iterator,
        &JsString::from_utf8("next"),
        sync_iterator,
    )?;
    if !is_callable(&next) {
        return Err(JsError::new(
            ErrorKind::TypeError,
            "Iterator's next method is not callable".into(),
        ));
    }
    let sync_record = IteratorRecord {
        iterator: sync_iterator,
        next,
    };
    let async_iterator = crate::async_await::async_from_sync_iterator(agent, &sync_record)?;
    let mut roots = crux::heap::RootScope::new();
    roots.root_box(async_iterator);
    let async_value = Value::Object(async_iterator);
    let next = get_property(
        agent,
        &async_value,
        &JsString::from_utf8("next"),
        async_value,
    )?;
    if !is_callable(&next) {
        return Err(JsError::new(
            ErrorKind::TypeError,
            "Async iterator's next method is not callable".into(),
        ));
    }
    Ok(IteratorRecord {
        iterator: Value::Object(async_iterator),
        next,
    })
}

/// The `%Array.prototype[@@species]%` getter (spec 23.1.3.41): returns `this`.
fn species_getter(_agent: &mut Agent, this: &Value, _args: &[Value]) -> Result<Value, JsError> {
    Ok(*this)
}

/// Install the Array intrinsics and the global `Array` binding (spec 23.1)
/// during SetDefaultGlobalBindings. `%Object.prototype%` must exist first.
pub fn install(realm: &Handle<Realm>) -> Result<(), JsError> {
    let object_proto = realm
        .intrinsics
        .get("%Object.prototype%")
        .and_then(|value| as_object(&value));
    let array_proto = JsObject::array_create(object_proto, 0.0)?;
    // The prototype is only a Rust local across the constructor's creation, and
    // the intrinsics define below comes after it.
    let mut roots = crux::heap::RootScope::new();
    roots.root_box(array_proto);
    let array_proto_value = Value::Object(array_proto);

    let array_ctor = Function::create_builtin(
        Some(JsString::from_utf8("Array")),
        1,
        placeholder("Array"),
        Some(Box::new(placeholder("Array"))),
        None,
    )?;
    roots.root_box(array_ctor);
    let array_ctor_value = Value::Function(array_ctor);

    realm.intrinsics.define(ARRAY, array_ctor_value);
    realm.intrinsics.define(ARRAY_PROTO, array_proto_value);

    array_ctor.define_property(
        &JsString::from_utf8("prototype"),
        &PropertyDescriptor {
            value: Some(array_proto_value),
            writable: Some(false),
            get: None,
            set: None,
            enumerable: Some(false),
            configurable: Some(false),
        },
    )?;
    array_proto.define_property(
        &JsString::from_utf8("constructor"),
        &PropertyDescriptor {
            value: Some(array_ctor_value),
            writable: Some(true),
            get: None,
            set: None,
            enumerable: Some(false),
            configurable: Some(true),
        },
    )?;

    // spec 23.1.2: the statics.
    let statics: [(&str, &str, u64); 4] = [
        ("isArray", IS_ARRAY, 1),
        ("of", OF, 0),
        ("from", FROM, 1),
        ("fromAsync", FROM_ASYNC, 1),
    ];
    for (name, intrinsic, length) in statics {
        let func = Function::create_builtin(
            Some(JsString::from_utf8(name)),
            length,
            placeholder(name),
            None,
            None,
        )?;
        realm.intrinsics.define(intrinsic, Value::Function(func));
        array_ctor.define_property(
            &JsString::from_utf8(name),
            &PropertyDescriptor {
                value: Some(Value::Function(func)),
                writable: Some(true),
                get: None,
                set: None,
                enumerable: Some(false),
                configurable: Some(true),
            },
        )?;
    }

    // spec 23.1.3: the prototype methods, all agent-dispatched.
    let methods: [(&str, &str, u64); 33] = [
        ("at", AT, 1),
        ("concat", CONCAT, 1),
        ("copyWithin", COPY_WITHIN, 2),
        ("entries", ENTRIES, 0),
        ("every", EVERY, 1),
        ("fill", FILL, 1),
        ("filter", FILTER, 1),
        ("find", FIND, 1),
        ("findIndex", FIND_INDEX, 1),
        ("findLast", FIND_LAST, 1),
        ("findLastIndex", FIND_LAST_INDEX, 1),
        ("flat", FLAT, 0),
        ("flatMap", FLAT_MAP, 1),
        ("forEach", FOR_EACH, 1),
        ("includes", INCLUDES, 1),
        ("indexOf", INDEX_OF, 1),
        ("join", JOIN, 1),
        ("keys", KEYS, 0),
        ("lastIndexOf", LAST_INDEX_OF, 1),
        ("map", MAP, 1),
        ("pop", POP, 0),
        ("push", PUSH, 1),
        ("reduce", REDUCE, 1),
        ("reduceRight", REDUCE_RIGHT, 1),
        ("reverse", REVERSE, 0),
        ("shift", SHIFT, 0),
        ("slice", SLICE, 2),
        ("some", SOME, 1),
        ("sort", SORT, 1),
        ("splice", SPLICE, 2),
        ("toSpliced", TO_SPLICED, 2),
        ("toString", TO_STRING, 0),
        ("unshift", UNSHIFT, 1),
    ];
    for (name, intrinsic, length) in methods {
        let func = Function::create_builtin(
            Some(JsString::from_utf8(name)),
            length,
            placeholder(name),
            None,
            None,
        )?;
        realm.intrinsics.define(intrinsic, Value::Function(func));
        array_proto.define_property(
            &JsString::from_utf8(name),
            &PropertyDescriptor {
                value: Some(Value::Function(func)),
                writable: Some(true),
                get: None,
                set: None,
                enumerable: Some(false),
                configurable: Some(true),
            },
        )?;
    }
    let second_wave: [(&str, &str, u64); 5] = [
        ("values", VALUES, 0),
        ("with", WITH, 2),
        ("toLocaleString", TO_LOCALE_STRING, 0),
        ("toReversed", TO_REVERSED, 0),
        ("toSorted", TO_SORTED, 1),
    ];
    for (name, intrinsic, length) in second_wave {
        let func = Function::create_builtin(
            Some(JsString::from_utf8(name)),
            length,
            placeholder(name),
            None,
            None,
        )?;
        realm.intrinsics.define(intrinsic, Value::Function(func));
        array_proto.define_property(
            &JsString::from_utf8(name),
            &PropertyDescriptor {
                value: Some(Value::Function(func)),
                writable: Some(true),
                get: None,
                set: None,
                enumerable: Some(false),
                configurable: Some(true),
            },
        )?;
    }

    // spec 23.1.2.5: get Array [ @@species ]
    // spec 23.1.3.39: @@iterator is %Array.prototype.values%.
    let values_func = realm.intrinsics.get(VALUES).ok_or_else(|| {
        JsError::new(
            ErrorKind::TypeError,
            "%Array.prototype.values% missing".into(),
        )
    })?;
    realm.intrinsics.define(ITERATOR, values_func);
    array_proto.define_property_key(
        &PropertyKey::Symbol(crux::symbol::well_known("iterator")),
        &PropertyDescriptor {
            value: Some(values_func),
            writable: Some(true),
            get: None,
            set: None,
            enumerable: Some(false),
            configurable: Some(true),
        },
    )?;

    // spec 23.1.2.5: get Array [ @@species ] — an accessor on the Array
    // constructor returning `this` (the species-using methods consult
    // constructor[@@species] through ArraySpeciesCreate).
    let species_func = Function::create_builtin(
        Some(JsString::from_utf8("get [Symbol.species]")),
        0,
        placeholder("species"),
        None,
        None,
    )?;
    realm
        .intrinsics
        .define(SPECIES, Value::Function(species_func));
    array_ctor.define_property_key(
        &PropertyKey::Symbol(crux::symbol::well_known("species")),
        &PropertyDescriptor {
            value: None,
            writable: None,
            get: Some(Value::Function(species_func)),
            set: Some(Value::Undefined),
            enumerable: Some(false),
            configurable: Some(true),
        },
    )?;

    // spec 23.1.3.40: @@unscopables, an ordinary object with a null prototype.
    // Only the methods the spec names are here — anything else (indexOf, map,
    // join, …) stays visible to a `with` statement.
    let unscopables = JsObject::ordinary_object_create(None);
    for name in [
        "at",
        "copyWithin",
        "entries",
        "fill",
        "find",
        "findIndex",
        "findLast",
        "findLastIndex",
        "flat",
        "flatMap",
        "includes",
        "keys",
        "toReversed",
        "toSorted",
        "toSpliced",
        "values",
    ] {
        unscopables.create_data_property(&JsString::from_utf8(name), Value::Boolean(true))?;
    }
    array_proto.define_property_key(
        &PropertyKey::Symbol(crux::symbol::well_known("unscopables")),
        &PropertyDescriptor {
            value: Some(Value::Object(unscopables)),
            writable: Some(false),
            get: None,
            set: None,
            enumerable: Some(false),
            configurable: Some(true),
        },
    )?;

    // spec 23.1.5: %ArrayIteratorPrototype%.
    let iterator_proto = JsObject::ordinary_object_create(object_proto);
    let iterator_proto_value = Value::Object(iterator_proto);
    realm
        .intrinsics
        .define(ARRAY_ITERATOR, iterator_proto_value);
    let next_func = Function::create_builtin(
        Some(JsString::from_utf8("next")),
        0,
        placeholder("next"),
        None,
        None,
    )?;
    realm
        .intrinsics
        .define(ARRAY_ITERATOR_NEXT, Value::Function(next_func));
    iterator_proto.define_property(
        &JsString::from_utf8("next"),
        &PropertyDescriptor {
            value: Some(Value::Function(next_func)),
            writable: Some(true),
            get: None,
            set: None,
            enumerable: Some(false),
            configurable: Some(true),
        },
    )?;
    iterator_proto.define_property_key(
        &PropertyKey::Symbol(crux::symbol::well_known("toStringTag")),
        &PropertyDescriptor {
            value: Some(Value::String(Handle::new(JsString::from_utf8(
                "Array Iterator",
            )))),
            writable: Some(false),
            get: None,
            set: None,
            enumerable: Some(false),
            configurable: Some(true),
        },
    )?;

    realm.global_object.define_property_or_throw(
        &JsString::from_utf8("Array"),
        &PropertyDescriptor {
            value: Some(array_ctor_value),
            writable: Some(true),
            get: None,
            set: None,
            enumerable: Some(false),
            configurable: Some(true),
        },
    )?;
    Ok(())
}

/// The O(1) dispatch table for the Array members that need the agent:
/// `Intrinsics::define` registers each builtin function's id against its
/// native handler here, so a warm call skips the linear intrinsic-identity
/// scan in [`dispatch_call`] (which runs ~50 `intrinsics.get` lookups per
/// call). The adapter closures reconcile the few handlers that ignore
/// `this` (the Array constructor) with the uniform `BuiltinHandler` shape.
/// The fromAsync continuations are keyed by runtime state, not by an
/// intrinsic name, so they stay on the chain path.
pub(crate) fn handler_for(name: &str) -> Option<crate::function::BuiltinHandler> {
    match name {
        ARRAY => Some(|agent, _this, args| {
            array_construct(agent, &Value::Undefined, args, &Value::Undefined)
        }),
        IS_ARRAY => Some(array_is_array),
        OF => Some(array_of),
        FROM => Some(array_from),
        FROM_ASYNC => Some(from_async),
        AT => Some(at),
        CONCAT => Some(concat),
        COPY_WITHIN => Some(copy_within),
        ENTRIES => Some(entries),
        EVERY => Some(every),
        FILL => Some(fill),
        FILTER => Some(filter),
        FIND => Some(find),
        FIND_INDEX => Some(find_index),
        FIND_LAST => Some(find_last),
        FIND_LAST_INDEX => Some(find_last_index),
        FLAT => Some(flat),
        FLAT_MAP => Some(flat_map),
        FOR_EACH => Some(for_each),
        INCLUDES => Some(includes),
        INDEX_OF => Some(index_of),
        JOIN => Some(join),
        KEYS => Some(keys),
        LAST_INDEX_OF => Some(last_index_of),
        MAP => Some(map),
        POP => Some(pop),
        PUSH => Some(push),
        REDUCE => Some(reduce),
        REDUCE_RIGHT => Some(reduce_right),
        REVERSE => Some(reverse),
        SHIFT => Some(shift),
        SLICE => Some(slice),
        SOME => Some(some),
        SORT => Some(sort),
        SPLICE => Some(splice),
        TO_LOCALE_STRING => Some(to_locale_string),
        TO_REVERSED => Some(to_reversed),
        TO_SORTED => Some(to_sorted),
        TO_SPLICED => Some(to_spliced),
        TO_STRING => Some(to_string_method),
        UNSHIFT => Some(unshift),
        VALUES | ITERATOR => Some(values),
        WITH => Some(with),
        SPECIES => Some(species_getter),
        ARRAY_ITERATOR_NEXT => Some(array_iterator_next),
        _ => None,
    }
}

/// The registered construct handler for the module's constructible
/// intrinsic (the construct-side mirror of `handler_for`): %Array%'s `new`
/// dispatches O(1) from the construct fast path.
pub(crate) fn construct_handler_for(name: &str) -> Option<crate::function::BuiltinCtor> {
    match name {
        ARRAY => Some(array_construct),
        _ => None,
    }
}

/// The Array members that need the agent, dispatched by intrinsic identity
/// from `runtime::function::call`/`construct`.
pub fn dispatch_call(
    agent: &mut Agent,
    callee: &Value,
    this: &Value,
    args: &[Value],
) -> Option<Result<Value, JsError>> {
    let realm = agent.current_realm().ok()?;
    let intrinsics = &realm.intrinsics;
    if intrinsics.get(ARRAY).as_ref() == Some(callee) {
        return Some(array_construct(agent, callee, args, &Value::Undefined));
    }
    if intrinsics.get(IS_ARRAY).as_ref() == Some(callee) {
        return Some(array_is_array(agent, this, args));
    }
    if intrinsics.get(OF).as_ref() == Some(callee) {
        return Some(array_of(agent, this, args));
    }
    if intrinsics.get(FROM).as_ref() == Some(callee) {
        return Some(array_from(agent, this, args));
    }
    if intrinsics.get(FROM_ASYNC).as_ref() == Some(callee) {
        return Some(from_async(agent, this, args));
    }
    if intrinsics.get(AT).as_ref() == Some(callee) {
        return Some(at(agent, this, args));
    }
    if intrinsics.get(CONCAT).as_ref() == Some(callee) {
        return Some(concat(agent, this, args));
    }
    if intrinsics.get(COPY_WITHIN).as_ref() == Some(callee) {
        return Some(copy_within(agent, this, args));
    }
    if intrinsics.get(ENTRIES).as_ref() == Some(callee) {
        return Some(entries(agent, this, args));
    }
    if intrinsics.get(EVERY).as_ref() == Some(callee) {
        return Some(every(agent, this, args));
    }
    if intrinsics.get(FILL).as_ref() == Some(callee) {
        return Some(fill(agent, this, args));
    }
    if intrinsics.get(FILTER).as_ref() == Some(callee) {
        return Some(filter(agent, this, args));
    }
    if intrinsics.get(FIND).as_ref() == Some(callee) {
        return Some(find(agent, this, args));
    }
    if intrinsics.get(FIND_INDEX).as_ref() == Some(callee) {
        return Some(find_index(agent, this, args));
    }
    if intrinsics.get(FIND_LAST).as_ref() == Some(callee) {
        return Some(find_last(agent, this, args));
    }
    if intrinsics.get(FIND_LAST_INDEX).as_ref() == Some(callee) {
        return Some(find_last_index(agent, this, args));
    }
    if intrinsics.get(FLAT).as_ref() == Some(callee) {
        return Some(flat(agent, this, args));
    }
    if intrinsics.get(FLAT_MAP).as_ref() == Some(callee) {
        return Some(flat_map(agent, this, args));
    }
    if intrinsics.get(FOR_EACH).as_ref() == Some(callee) {
        return Some(for_each(agent, this, args));
    }
    if intrinsics.get(INCLUDES).as_ref() == Some(callee) {
        return Some(includes(agent, this, args));
    }
    if intrinsics.get(INDEX_OF).as_ref() == Some(callee) {
        return Some(index_of(agent, this, args));
    }
    if intrinsics.get(JOIN).as_ref() == Some(callee) {
        return Some(join(agent, this, args));
    }
    if intrinsics.get(KEYS).as_ref() == Some(callee) {
        return Some(keys(agent, this, args));
    }
    if intrinsics.get(LAST_INDEX_OF).as_ref() == Some(callee) {
        return Some(last_index_of(agent, this, args));
    }
    if intrinsics.get(MAP).as_ref() == Some(callee) {
        return Some(map(agent, this, args));
    }
    if intrinsics.get(POP).as_ref() == Some(callee) {
        return Some(pop(agent, this, args));
    }
    if intrinsics.get(PUSH).as_ref() == Some(callee) {
        return Some(push(agent, this, args));
    }
    if intrinsics.get(REDUCE).as_ref() == Some(callee) {
        return Some(reduce(agent, this, args));
    }
    if intrinsics.get(REDUCE_RIGHT).as_ref() == Some(callee) {
        return Some(reduce_right(agent, this, args));
    }
    if intrinsics.get(REVERSE).as_ref() == Some(callee) {
        return Some(reverse(agent, this, args));
    }
    if intrinsics.get(SHIFT).as_ref() == Some(callee) {
        return Some(shift(agent, this, args));
    }
    if intrinsics.get(SLICE).as_ref() == Some(callee) {
        return Some(slice(agent, this, args));
    }
    if intrinsics.get(SOME).as_ref() == Some(callee) {
        return Some(some(agent, this, args));
    }
    if intrinsics.get(SORT).as_ref() == Some(callee) {
        return Some(sort(agent, this, args));
    }
    if intrinsics.get(SPLICE).as_ref() == Some(callee) {
        return Some(splice(agent, this, args));
    }
    if intrinsics.get(TO_LOCALE_STRING).as_ref() == Some(callee) {
        return Some(to_locale_string(agent, this, args));
    }
    if intrinsics.get(TO_REVERSED).as_ref() == Some(callee) {
        return Some(to_reversed(agent, this, args));
    }
    if intrinsics.get(TO_SORTED).as_ref() == Some(callee) {
        return Some(to_sorted(agent, this, args));
    }
    if intrinsics.get(TO_SPLICED).as_ref() == Some(callee) {
        return Some(to_spliced(agent, this, args));
    }
    if intrinsics.get(TO_STRING).as_ref() == Some(callee) {
        return Some(to_string_method(agent, this, args));
    }
    if intrinsics.get(UNSHIFT).as_ref() == Some(callee) {
        return Some(unshift(agent, this, args));
    }
    if intrinsics.get(VALUES).as_ref() == Some(callee) {
        return Some(values(agent, this, args));
    }
    if intrinsics.get(WITH).as_ref() == Some(callee) {
        return Some(with(agent, this, args));
    }
    if intrinsics.get(ITERATOR).as_ref() == Some(callee) {
        return Some(values(agent, this, args));
    }
    if intrinsics.get(SPECIES).as_ref() == Some(callee) {
        return Some(species_getter(agent, this, args));
    }
    if intrinsics.get(ARRAY_ITERATOR_NEXT).as_ref() == Some(callee) {
        return Some(array_iterator_next(agent, this, args));
    }
    // The fromAsync continuations, keyed by function identity. The entry is
    // cloned out of the table first: the resume allocates, and a guard held
    // across it would abort that collection.
    let from_async = match callee.kind() {
        ValueKind::Function(function) => agent
            .roots
            .array_from_async
            .borrow()
            .get(&function.id())
            .cloned(),
        _ => None,
    };
    if let Some((state, is_reject)) = from_async {
        if is_reject {
            // Reject the capability with the awaited value, closing the
            // iterator first (IfAbruptCloseAsyncIterator, spec 23.1.2.4.1).
            let rejection = args.first().cloned().unwrap_or(Value::Undefined);
            let error = JsError::new(ErrorKind::TypeError, "fromAsync rejected".into())
                .with_value(rejection);
            return Some(from_async_reject(agent, &state, error).map(|_| Value::Undefined));
        }
        let value = args.first().cloned().unwrap_or(Value::Undefined);
        return Some(from_async_resume(agent, state, value));
    }
    None
}

/// The Array constructor's [[Construct]] (spec 23.1.1.1 with the given
/// newTarget).
pub fn dispatch_construct(
    agent: &mut Agent,
    callee: &Value,
    args: &[Value],
    new_target: &Value,
) -> Option<Result<Value, JsError>> {
    let realm = agent.current_realm().ok()?;
    if realm.intrinsics.get(ARRAY).as_ref() == Some(callee) {
        return Some(array_construct(agent, callee, args, new_target));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::Agent;
    use crate::promise::PromiseState;

    fn run(source: &str) -> Result<Value, JsError> {
        let mut agent = Agent::new();
        agent.initialize_host_defined_realm()?;
        agent.run_script(source)
    }

    fn text(source: &str) -> String {
        match run(source).unwrap().kind() {
            ValueKind::String(s) => s.to_string_lossy(),
            other => panic!("expected a string, got {other:?}"),
        }
    }

    fn number(source: &str) -> f64 {
        match run(source).unwrap().kind() {
            ValueKind::Number(n) => n,
            other => panic!("expected a number, got {other:?}"),
        }
    }

    fn bool(source: &str) -> bool {
        match run(source).unwrap().kind() {
            ValueKind::Boolean(b) => b,
            other => panic!("expected a boolean, got {other:?}"),
        }
    }

    fn joined(source: &str) -> String {
        text(&format!("{source}.join(\",\")"))
    }

    #[test]
    fn array_from_values_builds_a_dense_array_of_the_same_elements() {
        // The fill is one `array_extend_dense` after an empty create, so the
        // result must still be the dense array CreateArrayFromList describes:
        // the exact length, every element present in order, no holes, and the
        // `length` mirror in step with the cell (a mirror reader observes it).
        assert_eq!(joined("Object.keys({ a: 1, b: 2, c: 3 })"), "a,b,c");
        assert_eq!(number("Object.keys({ a: 1, b: 2 }).length"), 2.0);
        assert_eq!(number("Object.keys({}).length"), 0.0);
        assert_eq!(number("Object.keys({ a: 1 }).length"), 1.0);
        assert_eq!(
            number(
                "var o = { a: 1 }; Object.keys(o).length + Object.getOwnPropertyDescriptor(Object.keys(o), 'length').value"
            ),
            2.0
        );
        assert!(bool(
            "var o = { a: 1, b: 2 }; Object.keys(o).every(function (k) { return typeof k === 'string'; })"
        ));
        // Large results take the same path: 100 keys, all present, in order.
        assert_eq!(
            number(
                "var o = {}; for (var i = 0; i < 100; i++) { o['k' + i] = i; } \
                    var ks = Object.keys(o); ks.length === 100 && ks[0] === 'k0' && ks[99] === 'k99' ? 1 : 0"
            ),
            1.0
        );
    }

    #[test]
    fn map_filter_bulk_path_preserves_semantics() {
        // The stock-species fast path builds a value run and extends once; the
        // result must still be exactly what the per-index define loop builds.
        assert_eq!(
            joined("[1, 2, 3].map(function (x) { return x * 2; })"),
            "2,4,6"
        );
        assert_eq!(
            joined("[1, 2, 3, 4].filter(function (x) { return x & 1; })"),
            "1,3"
        );
        // A hole the prototype chain does not shadow stays a hole in the result.
        assert_eq!(
            number(
                "var m = [1, , 3].map(function (x) { return x + 1; }); m.length === 3 && !(1 in m) && m[0] === 2 && m[2] === 4 ? 1 : 0"
            ),
            1.0
        );
        // A hole the prototype chain shadows is present, so the callback runs.
        assert_eq!(
            number(
                "Array.prototype[1] = 99; var m = [1, , 3].map(function (x) { return x * 10; }); var ok = m[1] === 990; delete Array.prototype[1]; ok ? 1 : 0"
            ),
            1.0
        );
        // A subclass species keeps the exact per-index path and the subclass.
        assert_eq!(
            number(
                "class A extends Array {}; var a = A.from([1, 2, 3]); var m = a.map(function (x) { return x + 1; }); m instanceof A && m.length === 3 && m[2] === 4 ? 1 : 0"
            ),
            1.0
        );
        // An own constructor with a custom @@species is honored, not overridden.
        assert_eq!(
            number(
                "var a = [1, 2, 3]; a.constructor = { [Symbol.species]: function (n) { var r = []; r.tag = n; return r; } }; var r = a.map(function (x) { return x; }); r.tag === 3 && r[1] === 2 ? 1 : 0"
            ),
            1.0
        );
        // A callback that mutates a later element is observed by the iteration.
        assert_eq!(
            number(
                "var seen = []; [1, 2, 3].map(function (x, i, a) { if (i === 0) { a[1] = 20; } seen.push(a[i]); return x; }); seen[0] === 1 && seen[1] === 20 && seen[2] === 3 ? 1 : 0"
            ),
            1.0
        );
    }

    /// Evaluate a script ending in a promise, drain the jobs, and return the
    /// settled value.
    fn settle(source: &str) -> Result<Value, JsError> {
        let mut agent = Agent::new();
        agent.initialize_host_defined_realm()?;
        let value = agent.run_script(source)?;
        agent.run_jobs()?;
        settled(&agent, &value)
    }

    fn settled(agent: &Agent, value: &Value) -> Result<Value, JsError> {
        let ValueKind::Object(obj) = value.kind() else {
            return Ok(*value);
        };
        let Some(data) = agent.promise_data(&obj) else {
            return Ok(*value);
        };
        match &data.borrow().state {
            PromiseState::Fulfilled(v) => Ok(*v),
            PromiseState::Rejected(v) => Ok(*v),
            PromiseState::Pending { .. } => Err(JsError::new(
                ErrorKind::TypeError,
                "promise still pending".into(),
            )),
        }
    }

    #[test]
    fn constructor_and_is_array() {
        assert_eq!(run("typeof Array").unwrap().to_string(), "function");
        assert_eq!(number("Array(3).length"), 3.0);
        assert_eq!(number("new Array(1, 2, 3).length"), 3.0);
        assert_eq!(number("Array(\"3\").length"), 1.0);
        assert_eq!(joined("Array.of(1, 2, 3)"), "1,2,3");
        assert_eq!(number("Array.of().length"), 0.0);
        assert!(bool("Array.isArray([])"));
        assert!(!bool("Array.isArray({})"));
        assert!(bool("Array.isArray(new Array(3))"));
        assert!(!bool("Array.isArray(\"abc\")"));
        assert!(run("Array(3.5)").is_err());
        assert_eq!(joined("[1, 2, 3]"), "1,2,3");
        assert_eq!(number("[1, 2, 3].length"), 3.0);
    }

    #[test]
    fn array_construct_respects_derived_new_target() {
        // Cut 85: the active-%Array% construct (callee == new_target) takes
        // the realm's cached %Array.prototype% instead of the
        // GetPrototypeFromConstructor member read. A direct `new`/call must
        // land on %Array.prototype%; a derived new target (a subclass or
        // Reflect.construct) must still read ITS prototype.
        assert_eq!(
            text(concat!(
                "(function(){\n",
                "  var ok1 = Object.getPrototypeOf(new Array(3)) === Array.prototype;\n",
                "  var ok2 = Object.getPrototypeOf(Array(3)) === Array.prototype;\n",
                "  class A extends Array {}\n",
                "  var a = new A(3);\n",
                "  var ok3 = a instanceof A && Object.getPrototypeOf(a) === A.prototype;\n",
                "  var ok4 = Array.isArray(a) && a.length === 3;\n",
                "  var r = Reflect.construct(Array, [3], A);\n",
                "  var ok5 = Object.getPrototypeOf(r) === A.prototype && r.length === 3;\n",
                "  return ok1 + '|' + ok2 + '|' + ok3 + '|' + ok4 + '|' + ok5;\n",
                "})()"
            )),
            "true|true|true|true|true"
        );
    }

    #[test]
    fn from_uses_iterator_and_array_like_paths() {
        assert_eq!(joined("Array.from(\"ab\")"), "a,b");
        assert_eq!(joined("Array.from([1, 2, 3])"), "1,2,3");
        assert_eq!(joined("Array.from([1, 2, 3], x => x * 2)"), "2,4,6");
        assert_eq!(
            joined("Array.from({length: 3}, (_, i) => i * 10)"),
            "0,10,20"
        );
        assert_eq!(joined("Array.from({length: 2, 0: \"a\"})"), "a,");
        assert_eq!(number("Array.from([1,,3]).length"), 3.0);
        // Holes in the source read as undefined through the iterator.
        assert_eq!(
            joined("Array.from([1,,3]).map(x => x === undefined ? \"u\" : x)"),
            "1,u,3"
        );
    }

    #[test]
    fn mutation_methods() {
        assert_eq!(number("[1, 2].push(3)"), 3.0);
        assert_eq!(
            joined("(function(){ var a = [1, 2]; a.push(3); return a; })()"),
            "1,2,3"
        );
        assert_eq!(
            joined("(function(){ var a = [1, 2]; a.unshift(0); return a; })()"),
            "0,1,2"
        );
        assert_eq!(number("[1, 2, 3].pop()"), 3.0);
        assert_eq!(number("[1, 2, 3].shift()"), 1.0);
        assert_eq!(joined("[1, 2, 3].reverse()"), "3,2,1");
        assert_eq!(joined("[1, 2, 3, 4].copyWithin(0, 2)"), "3,4,3,4");
        assert_eq!(joined("[1, 2, 3].fill(9, 1)"), "1,9,9");
        assert_eq!(joined("[1, 2, 3].fill(0)"), "0,0,0");
        assert_eq!(joined("[1, 2, 3, 4, 5].splice(1, 2)"), "2,3");
        assert_eq!(
            joined("(function(){ var a = [1, 2, 3, 4]; a.splice(1, 1, 9); return a; })()"),
            "1,9,3,4"
        );
    }

    #[test]
    fn iteration_methods() {
        assert_eq!(joined("[1, 2, 3].map(x => x + 1)"), "2,3,4");
        assert_eq!(joined("[1, 2, 3, 4].filter(x => x % 2 === 0)"), "2,4");
        assert_eq!(number("[1, 2, 3].reduce((a, b) => a + b)"), 6.0);
        assert_eq!(number("[5, 4, 3].reduceRight((a, b) => a - b)"), -6.0);
        assert_eq!(number("[].reduce((a, b) => a + b, 7)"), 7.0);
        assert!(bool("[1, 2, 3].every(x => x > 0)"));
        assert!(!bool("[1, 2, 3].every(x => x > 1)"));
        assert!(bool("[1, 2, 3].some(x => x > 2)"));
        assert_eq!(number("[1, 2, 3].find(x => x > 1)"), 2.0);
        assert_eq!(number("[1, 2, 3].findIndex(x => x > 1)"), 1.0);
        assert_eq!(number("[1, 2, 3, 4, 5].findLast(x => x < 4)"), 3.0);
        assert_eq!(number("[1, 2, 3, 4, 5].findLastIndex(x => x > 2)"), 4.0);
        // Holes are skipped by the iteration methods that check HasProperty.
        assert_eq!(joined("[1,,3].map(x => x)"), "1,,3");
        assert!(bool("[1,,3].every(x => true)"));
        assert_eq!(joined("[1,,3].filter(x => true)"), "1,3");
        // find reads holes as undefined.
        assert_eq!(
            joined("[1,,3].find(x => x === undefined) === undefined ? \"y\" : \"n\""),
            "y"
        );
    }

    #[test]
    fn search_methods() {
        assert!(bool("[1, 2, 3].includes(2)"));
        assert!(!bool("[1, 2, 3].includes(2, 2)"));
        assert_eq!(number("[1, 2, 3, 4].indexOf(3)"), 2.0);
        assert_eq!(number("[1, 2, 3, 4].indexOf(2, 2)"), -1.0);
        assert_eq!(number("[1, 2, 3].lastIndexOf(1)"), 0.0);
        assert_eq!(number("[1, 2, 3, 4, 5].lastIndexOf(5)"), 4.0);
        assert!(!bool("[1, 2, 3].includes(undefined)"));
    }

    #[test]
    fn slicing_and_joining() {
        assert_eq!(joined("[1, 2, 3, 4, 5].slice(1, 3)"), "2,3");
        assert_eq!(joined("[1, 2, 3, 4, 5].slice(1)"), "2,3,4,5");
        assert_eq!(joined("[1, 2, 3].slice(-2)"), "2,3");
        assert_eq!(number("[1, 2, 3].slice(1).length"), 2.0);
        assert_eq!(joined("[1, 2, 3].concat([4, 5], 6)"), "1,2,3,4,5,6");
        assert_eq!(joined("[0].concat([1, 2, 3])"), "0,1,2,3");
        assert_eq!(text("[1, 2, 3].join(\"-\")"), "1-2-3");
        assert_eq!(text("[1, 2, 3].join()"), "1,2,3");
        assert_eq!(text("[1, [2, 3]].toString()"), "1,2,3");
        assert_eq!(text("[].toString()"), "");
        assert_eq!(text("[1, 2, 3] + \"\""), "1,2,3");
        assert_eq!(text("String([1, 2, 3])"), "1,2,3");
    }

    #[test]
    fn join_appends_string_elements_directly_and_empty_for_nullish() {
        // A String element appends its units without a ToString round trip; a
        // nullish or hole element contributes the empty string but keeps its
        // separator; any other element still goes through ToString.
        assert_eq!(text("[\"a\", \"b\", \"c\"].join(\"-\")"), "a-b-c");
        assert_eq!(text("[1, null, 2, undefined, 3].join(\",\")"), "1,,2,,3");
        assert_eq!(text("[1, , 3].join(\"-\")"), "1--3");
        assert_eq!(
            text("var o = { toString: function () { return 'Z'; } }; [o, 'q'].join('/')"),
            "Z/q"
        );
        assert_eq!(text("[\"é\", \"è\"].join(\"\")"), "éè");
    }

    #[test]
    fn sort_is_stable_and_spec_ordered() {
        assert_eq!(joined("[3, 1, 2].sort()"), "1,2,3");
        assert_eq!(joined("[3, 1, 2].sort((a, b) => b - a)"), "3,2,1");
        assert_eq!(joined("[10, 9, 8].sort()"), "10,8,9");
        assert_eq!(number("[undefined, 2, undefined].sort().length"), 3.0);
        assert_eq!(joined("[undefined, 1].sort()"), "1,");
        // Stability: equal keys keep their relative order.
        assert_eq!(
            number("[[1,3],[1,2],[1,1],[2,0]].sort((a, b) => a[0] - b[0])[1][1]"),
            2.0
        );
        assert_eq!(joined("[1, 2, 3].toSorted((a, b) => b - a)"), "3,2,1");
        assert_eq!(joined("[1, 2, 3].toReversed()"), "3,2,1");
        assert_eq!(joined("[1, 2, 3, 4].toSpliced(1, 2, 9, 9)"), "1,9,9,4");
        assert_eq!(joined("[1, 2, 3].with(1, 99)"), "1,99,3");
    }

    #[test]
    fn flattening() {
        assert_eq!(joined("[1, [2, [3]]].flat()"), "1,2,3");
        assert_eq!(joined("[1, [2, [3]]].flat(2)"), "1,2,3");
        assert_eq!(joined("[1, [2, [3]]].flat(0)"), "1,2,3");
        assert_eq!(joined("[1, 2].flatMap(x => [x, x])"), "1,1,2,2");
        assert_eq!(number("[1, [2, [3]]].flat().length"), 3.0);
        // Holes in the source are skipped by flat.
        assert_eq!(joined("[1,,3].flat()"), "1,3");
    }

    #[test]
    fn array_iterator_protocol() {
        assert_eq!(number("[1, 2, 3].values().next().value"), 1.0);
        assert_eq!(number("[1, 2, 3].keys().next().value"), 0.0);
        assert_eq!(joined("[10, 20].entries().next().value"), "0,10");
        assert_eq!(number("[10, 20].entries().next().value[1]"), 10.0);
        assert_eq!(
            text(
                "(function(){ var it = [7, 8].values(); it.next(); return String(it.next().value); })()"
            ),
            "8"
        );
        assert!(bool("[].values().next().done"));
        assert!(!bool("[1].values().next().done"));
        assert!(bool(
            "(function(){ var it = [1].values(); it.next(); return it.next().done; })()"
        ));
        // for-of over arrays and strings.
        assert_eq!(
            number(
                "(function(){ var s = 0; for (var x of [1, 2, 3, 4]) { s += x; } return s; })()"
            ),
            10.0
        );
        assert_eq!(
            text("(function(){ var s = \"\"; for (var x of \"ab\") { s += x; } return s; })()"),
            "ab"
        );
    }

    #[test]
    fn prototype_surface() {
        assert_eq!(text("[1, 2, 3].constructor === Array ? \"y\" : \"n\""), "y");
        assert_eq!(
            text("Array.prototype.constructor === Array ? \"y\" : \"n\""),
            "y"
        );
        assert_eq!(number("[1, 2, 3].at(-1)"), 3.0);
        assert_eq!(text("String([1, 2, 3].at(9))"), "undefined");
        assert_eq!(text("[1, 2, 3].constructor.name"), "Array");
        assert_eq!(
            text("Object.prototype.toString.call([1, 2])"),
            "[object Array]"
        );
        // The literal's prototype is %Array.prototype%.
        assert!(bool("Array.prototype.isPrototypeOf([1, 2])"));
        assert!(bool("[1, 2] instanceof Array"));
    }

    #[test]
    fn from_async_resolves_with_the_mapped_values() {
        let value = settle("Array.fromAsync([1, 2, 3])").unwrap();
        assert_eq!(joined_value(&value), "1,2,3");
        let value = settle("Array.fromAsync([1, 2, 3], x => x * 2)").unwrap();
        assert_eq!(joined_value(&value), "2,4,6");
        // Non-array array-likes are not (async) iterable: rejected per spec.
        assert!(matches!(
            settle("Array.fromAsync({length: 2}, (_, i) => i + 1)"),
            Ok(v) if matches!(v.kind(), ValueKind::Object(_))
        ));
        // A sync iterable is wrapped in an AsyncFromSyncIterator.
        let value = settle("Array.fromAsync(\"ab\")").unwrap();
        assert_eq!(joined_value(&value), "a,b");
        // The mapper may return a promise.
        let value = settle("Array.fromAsync([1, 2], x => Promise.resolve(x + 1))").unwrap();
        assert_eq!(joined_value(&value), "2,3");
    }

    fn joined_value(value: &Value) -> String {
        let ValueKind::Object(obj) = value.kind() else {
            panic!("expected an array");
        };
        let length = obj.get(&JsString::from_utf8("length")).unwrap();
        let ValueKind::Number(n) = length.kind() else {
            panic!("expected a numeric length");
        };
        let mut parts = Vec::new();
        for i in 0..n as u64 {
            let element = obj.get(&key(i)).unwrap();
            parts.push(
                crux::convert::to_string(&element)
                    .unwrap()
                    .to_string_lossy(),
            );
        }
        parts.join(",")
    }

    #[test]
    fn holes_and_sparse_arrays() {
        // `Array(3)` has length 3 and no own elements.
        assert_eq!(number("Array(3).length"), 3.0);
        assert_eq!(text("JSON.stringify(Array(3))"), "[null,null,null]");
        assert!(!bool("Array(3).hasOwnProperty(0)"));
        // map preserves holes but keeps the length.
        assert_eq!(joined("[,1,,3].map(x => x)"), ",1,,3");
        assert_eq!(number("[,1,,3].map(x => x).length"), 4.0);
        // join renders holes as empty segments.
        assert_eq!(text("[,,].join('-')"), "-");
        assert_eq!(text("[1,,3].join('-')"), "1--3");
        // for-of reads holes as undefined.
        assert_eq!(
            text(
                "(function(){ var s = ''; for (var x of [1,,3]) { s += x === undefined ? 'u' : x; } return s; })()"
            ),
            "1u3"
        );
        // forEach skips holes.
        assert_eq!(
            number("(function(){ var c = 0; [1,,3].forEach(function(){ c++; }); return c; })()"),
            2.0
        );
        assert!(!bool("[1,,3].hasOwnProperty(1)"));
        // Array.from and spread materialize holes as undefined.
        assert_eq!(joined("Array.from({length: 3})"), ",,");
        assert!(bool(
            "(function(){ var a = [...Array(3)]; return a.length === 3 && a[0] === undefined && a[2] === undefined; })()"
        ));
    }

    #[test]
    fn length_mutation_during_iteration() {
        // forEach captures the length up front: elements pushed beyond it are
        // never visited.
        assert_eq!(
            number(
                "(function(){ var a = [1, 2, 3]; var c = 0; a.forEach(function(){ c++; a.push(4); }); return c; })()"
            ),
            3.0
        );
        assert_eq!(
            number(
                "(function(){ var a = [1, 2, 3]; a.forEach(function(){ a.push(4); }); return a.length; })()"
            ),
            6.0
        );
        // Popping during forEach can remove elements before the iteration
        // reaches them (the captured length stays 3, but hasProperty fails).
        assert_eq!(
            number(
                "(function(){ var a = [1, 2, 3]; var c = 0; a.forEach(function(){ c++; a.pop(); }); return c; })()"
            ),
            2.0
        );
        assert_eq!(
            joined(
                "(function(){ var a = [1, 2, 3]; a.forEach(function(){ a.pop(); }); return a; })()"
            ),
            "1"
        );
        // The values iterator reads the current index each step, so shifting
        // during for-of skips the elements that move past it (1, then 3).
        assert_eq!(
            number(
                "(function(){ var a = [1, 2, 3]; var s = 0; for (var v of a) { s += v; a.shift(); } return s; })()"
            ),
            4.0
        );
    }

    #[test]
    fn species_constructor() {
        // The default species of an Array subclass is the subclass itself.
        assert!(bool(
            "class MyArr extends Array {}; new MyArr(1, 2, 3).map(x => x) instanceof MyArr"
        ));
        assert!(bool(
            "class MyArr extends Array {}; new MyArr(1, 2, 3).map(x => x).constructor === MyArr"
        ));
        // concat on a plain array keeps the plain-array species; the subclass
        // argument is spread in.
        assert_eq!(
            joined(
                "(function(){ class MyArr extends Array {}; return [1, 2, 3].concat(new MyArr([4])); })()"
            ),
            "1,2,3,4"
        );
        assert!(!bool(
            "(function(){ class MyArr extends Array {}; return [1, 2, 3].concat(new MyArr([4])) instanceof MyArr; })()"
        ));
    }

    #[test]
    fn species_accessor_lives_on_the_constructor() {
        // spec 23.1.2.5: get Array [ @@species ] returns the constructor.
        assert!(bool("Array[Symbol.species] === Array"));
        assert_eq!(
            run("typeof Array[Symbol.species]").unwrap().to_string(),
            "function"
        );
        // Array.prototype has no @@species of its own.
        assert_eq!(
            run("Object.hasOwn(Array.prototype, Symbol.species)").unwrap(),
            Value::Boolean(false)
        );
        // An overridden @@species is honored by species-creating methods.
        assert!(bool(
            "class MyArr extends Array { static get [Symbol.species]() { return Array; } } !(new MyArr(1,2,3).map(x => x) instanceof MyArr)"
        ));
        assert!(bool(
            "class MyArr extends Array { static get [Symbol.species]() { return Array; } } new MyArr(1,2,3).map(x => x) instanceof Array"
        ));
        assert!(bool(
            "class MyArr extends Array { static get [Symbol.species]() { return Array; } } new MyArr(1,2).slice(0) instanceof Array"
        ));
    }

    #[test]
    fn splice_rejects_lengths_beyond_2_pow_53() {
        // spec 23.1.3.30 step 8: a resulting length above 2^53-1 throws
        // TypeError before any shifting (which would loop over the huge
        // tail).
        for source in [
            "(function(){ var a = {}; a.length = 2 ** 53 - 1; Array.prototype.splice.call(a, 0, 0, null); })()",
            "(function(){ var a = {}; a.length = 2 ** 53; Array.prototype.splice.call(a, 0, 0, null); })()",
            "(function(){ var a = {}; a.length = 2 ** 53 + 2; Array.prototype.splice.call(a, 0, 0, null); })()",
            "(function(){ var a = {}; a.length = Infinity; Array.prototype.splice.call(a, 0, 0, null); })()",
        ] {
            assert!(matches!(
                run(source),
                Err(error) if error.kind == crux::ErrorKind::TypeError
            ));
        }
    }

    #[test]
    fn sort_comparator_and_hole_edge_cases() {
        // Stability: equal keys keep their relative order.
        assert_eq!(
            text(
                "(function(){ var a = [{k:1,v:'a'},{k:1,v:'b'}]; a.sort(function(x,y){ return x.k - y.k; }); return a[0].v + a[1].v; })()"
            ),
            "ab"
        );
        // A comparator returning NaN treats the pair as equal.
        assert_eq!(joined("[2, 1, 3].sort(function(){ return NaN; })"), "2,1,3");
        // The default sort is lexicographic.
        assert_eq!(joined("[10, 1, 3].sort()"), "1,10,3");
        // undefined sinks to the end; null sorts as the string "null".
        assert_eq!(joined("[undefined, null, 1].sort()"), "1,,");
        // A non-callable comparator throws a TypeError.
        assert!(run("[1, 2, 3].sort(null)").is_err());
        // Holes are skipped and land at the tail of the sorted array.
        assert_eq!(number("[,1].sort().length"), 2.0);
        assert_eq!(number("[,1].sort()[0]"), 1.0);
        assert!(!bool("[,1].sort().hasOwnProperty(1)"));
    }

    #[test]
    fn from_iteration_and_reduce_edge_cases() {
        assert_eq!(joined("Array.from('abc')"), "a,b,c");
        assert_eq!(joined("Array.from(new Set([1, 2]))"), "1,2");
        assert_eq!(joined("Array.from({0:'a', 1:'b', length: 2})"), "a,b");
        // mapFn with an explicit thisArg.
        assert_eq!(
            joined("Array.from([1, 2, 3], function(x){ return x + this.base; }, {base: 10})"),
            "11,12,13"
        );
        // flat with an explicit depth.
        assert!(bool("[[1],[2,[3]]].flat(1)[2] instanceof Array"));
        assert!(!bool("[[1],[2,[3]]].flat(2)[2] instanceof Array"));
        assert_eq!(joined("[[1],[2,[3]]].flat(2)"), "1,2,3");
        // flatMap skips holes.
        assert_eq!(joined("[1,,2].flatMap(x => [x])"), "1,2");
        // %Array.prototype[@@iterator]% is the values method.
        assert!(bool("[1, 2, 3][Symbol.iterator] === [1, 2, 3].values"));
        // reduce without an initial value on an empty array throws.
        assert!(run("[].reduce(function(a, b){ return a + b; })").is_err());
        // reduceRight folds from the right.
        assert_eq!(
            number("[1, 2, 3].reduceRight(function(a, b){ return a - b; })"),
            0.0
        );
        // indexOf uses strict equality; includes uses SameValueZero.
        assert_eq!(number("[NaN].indexOf(NaN)"), -1.0);
        assert!(bool("[NaN].includes(NaN)"));
        // lastIndexOf with a negative fromIndex.
        assert_eq!(number("[1, 2, 3].lastIndexOf(1, -1)"), 0.0);
        // find returns undefined both for a found undefined and for no match.
        assert!(bool("[undefined].find(x => x === undefined) === undefined"));
        assert!(bool("[1, 2].find(x => x > 9) === undefined"));
    }

    #[test]
    fn an_inconsistent_comparator_does_not_panic() {
        assert_eq!(
            number(
                "let a=[]; for(let i=0;i<2000;i++)a.push(i); \
                 a.sort(()=>Math.random()-0.5); a.length"
            ),
            2000.0
        );
    }

    #[test]
    fn a_cyclic_flat_throws_instead_of_overflowing() {
        assert!(matches!(
            run("let a=[]; a[0]=a; a.flat(Infinity)"),
            Err(e) if e.kind == ErrorKind::RangeError
        ));
    }
}
