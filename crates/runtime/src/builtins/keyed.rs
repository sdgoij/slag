//! The keyed-collection built-ins (spec ch. 24): Map, Set, WeakMap, and
//! WeakSet, their iterators, and the ES2025 set methods (`union`,
//! `intersection`, `difference`, `symmetricDifference`, `isSubsetOf`,
//! `isSupersetOf`, `isDisjointFrom`). Instances are ordinary objects whose
//! `[[MapData]]`-style List lives in the agent's `*_data` tables keyed by
//! object identity; deleted entries stay in the List as ~empty~ (`None`)
//! slots so suspended iterators keep working, exactly like the spec.

use crux::convert::{require_object_coercible, to_boolean, to_integer_or_infinity};
use crux::error::{ErrorKind, JsError};
use crux::function::{Function, NativeFn};
use crux::handle::Handle;
use crux::object::JsObject;
use crux::ops::same_value;
use crux::property::{PropertyDescriptor, PropertyKey};
use crux::string::JsString;
use crux::value::{Value, ValueKind, is_callable};

use std::cell::RefCell;
use std::rc::Rc;

use crate::agent::{Agent, MapCollection, MapEntry, SetCollection, SetEntry, preserve_weak_target};
use crate::context::{as_object, get_property};
use crate::expr::IteratorRecord;
use crate::realm::Realm;

const MAP: &str = "%Map%";
const MAP_PROTO: &str = "%Map.prototype%";
const MAP_CLEAR: &str = "%Map.prototype.clear%";
const MAP_DELETE: &str = "%Map.prototype.delete%";
const MAP_ENTRIES: &str = "%Map.prototype.entries%";
const MAP_FOR_EACH: &str = "%Map.prototype.forEach%";
const MAP_GET: &str = "%Map.prototype.get%";
const MAP_GET_OR_INSERT: &str = "%Map.prototype.getOrInsert%";
const MAP_GET_OR_INSERT_COMPUTED: &str = "%Map.prototype.getOrInsertComputed%";
const MAP_HAS: &str = "%Map.prototype.has%";
const MAP_KEYS: &str = "%Map.prototype.keys%";
const MAP_SET: &str = "%Map.prototype.set%";
const MAP_VALUES: &str = "%Map.prototype.values%";
const MAP_SIZE: &str = "%get Map.prototype.size%";
const MAP_GROUP_BY: &str = "%Map.groupBy%";
const MAP_SPECIES: &str = "%get Map[Symbol.species]%";
const MAP_ITERATOR: &str = "%MapIteratorPrototype%";
const MAP_ITERATOR_NEXT: &str = "%MapIteratorPrototype.next%";

const SET: &str = "%Set%";
const SET_PROTO: &str = "%Set.prototype%";
const SET_ADD: &str = "%Set.prototype.add%";
const SET_CLEAR: &str = "%Set.prototype.clear%";
const SET_DELETE: &str = "%Set.prototype.delete%";
const SET_DIFFERENCE: &str = "%Set.prototype.difference%";
const SET_ENTRIES: &str = "%Set.prototype.entries%";
const SET_FOR_EACH: &str = "%Set.prototype.forEach%";
const SET_HAS: &str = "%Set.prototype.has%";
const SET_INTERSECTION: &str = "%Set.prototype.intersection%";
const SET_IS_DISJOINT_FROM: &str = "%Set.prototype.isDisjointFrom%";
const SET_IS_SUBSET_OF: &str = "%Set.prototype.isSubsetOf%";
const SET_IS_SUPERSET_OF: &str = "%Set.prototype.isSupersetOf%";
const SET_SYMMETRIC_DIFFERENCE: &str = "%Set.prototype.symmetricDifference%";
const SET_UNION: &str = "%Set.prototype.union%";
const SET_VALUES: &str = "%Set.prototype.values%";
const SET_SIZE: &str = "%get Set.prototype.size%";
const SET_SPECIES: &str = "%get Set[Symbol.species]%";
const SET_ITERATOR: &str = "%SetIteratorPrototype%";
const SET_ITERATOR_NEXT: &str = "%SetIteratorPrototype.next%";

const WEAK_MAP: &str = "%WeakMap%";
const WEAK_MAP_PROTO: &str = "%WeakMap.prototype%";
const WEAK_MAP_DELETE: &str = "%WeakMap.prototype.delete%";
const WEAK_MAP_GET: &str = "%WeakMap.prototype.get%";
const WEAK_MAP_GET_OR_INSERT: &str = "%WeakMap.prototype.getOrInsert%";
const WEAK_MAP_GET_OR_INSERT_COMPUTED: &str = "%WeakMap.prototype.getOrInsertComputed%";
const WEAK_MAP_HAS: &str = "%WeakMap.prototype.has%";
const WEAK_MAP_SET: &str = "%WeakMap.prototype.set%";

const WEAK_SET: &str = "%WeakSet%";
const WEAK_SET_PROTO: &str = "%WeakSet.prototype%";
const WEAK_SET_ADD: &str = "%WeakSet.prototype.add%";
const WEAK_SET_DELETE: &str = "%WeakSet.prototype.delete%";
const WEAK_SET_HAS: &str = "%WeakSet.prototype.has%";

/// The [[MapIterationKind]] of a Map iterator (spec 24.1.6.1).
///
/// `pub` so a host-facing reader of an iterator's state — the bridge's
/// `v8::Object::PreviewEntries` — reads the kind through this enum instead of
/// the `u8` code that carries it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MapIterationKind {
    KeyValue,
    Key,
    Value,
}

impl MapIterationKind {
    fn code(self) -> u8 {
        match self {
            MapIterationKind::KeyValue => 0,
            MapIterationKind::Key => 1,
            MapIterationKind::Value => 2,
        }
    }

    pub fn from_code(code: u8) -> Self {
        match code {
            1 => MapIterationKind::Key,
            2 => MapIterationKind::Value,
            _ => MapIterationKind::KeyValue,
        }
    }
}

/// The [[SetIterationKind]] of a Set iterator (spec 24.2.6.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SetIterationKind {
    KeyValue,
    Value,
}

fn placeholder(name: &'static str) -> NativeFn {
    Box::new(move |_, _, _| {
        Err(JsError::new(
            ErrorKind::TypeError,
            format!("{name} must be called through the agent"),
        ))
    })
}

fn str(text: &str) -> Value {
    Value::String(Handle::new(JsString::from_utf8(text)))
}

/// The default prototype (spec OrdinaryCreateFromConstructor): `prototype`
/// from NewTarget when it is an object, else the realm's named prototype.
fn get_prototype_from_constructor(
    agent: &mut Agent,
    constructor: &Value,
    default: &str,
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
                .get(default)
                .and_then(|value| as_object(&value))
                .ok_or_else(|| {
                    JsError::new(ErrorKind::TypeError, format!("{default} is not defined"))
                })?;
            Ok(default)
        }
    }
}

/// CanonicalizeKeyedCollectionKey (spec 24.1.1.1): -0𝔽 → +0𝔽.
fn canonicalize_key(key: Value) -> Value {
    match key.kind() {
        ValueKind::Number(number) if number == 0.0 && number.is_sign_negative() => {
            Value::Number(0.0)
        }
        _ => key,
    }
}

/// The SameValue-consistent hash word of a canonicalized key: two keys that
/// SameValue-match always produce the same word, so the per-collection index
/// (word -> live slot) can never miss a live key. Numbers fold NaN (any
/// payload SameValue-equals any other, spec 7.2.12) and the ±0 pair; strings
/// and BigInts hash content (equal content SameValue-equals across distinct
/// boxes); a Function value and an Object value aliasing the function's
/// object side are SameValue-equal (7.2.12 step 7), so both hash the
/// object's stable id. Words never reference a GC box, so the index needs no
/// tracing. A collision between DISTINCT keys is harmless — the slot probe
/// validates with an exact SameValue compare and falls back to the linear
/// scan — so the mapping only has to be consistent, not collision-free.
fn key_word(key: Value) -> u64 {
    match key.kind() {
        ValueKind::Number(number) => {
            if number.is_nan() {
                0x7ff8_0000_0000_0000
            } else if number == 0.0 {
                0x7ff8_0000_0000_0001
            } else {
                number.to_bits()
            }
        }
        ValueKind::String(text) => {
            let mut hash = 0xcbf2_9ce4_8422_2325u64;
            for &unit in text.as_slice() {
                hash ^= unit as u64;
                hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
            }
            hash | 0x4000_0000_0000_0000
        }
        ValueKind::BigInt(bigint) => {
            use std::hash::{Hash, Hasher};
            let mut hasher = std::collections::hash_map::DefaultHasher::new();
            Hash::hash(&*bigint, &mut hasher);
            hasher.finish() | 0x4000_0000_0000_0000
        }
        ValueKind::Symbol(symbol) => symbol.id | 0x2000_0000_0000_0000,
        ValueKind::Object(object) => object.id(),
        ValueKind::Function(function) => function.object.id(),
        ValueKind::Boolean(true) => 0x1000_0000_0000_0001,
        ValueKind::Boolean(false) => 0x1000_0000_0000_0002,
        ValueKind::Undefined => 0x1000_0000_0000_0003,
        ValueKind::Null => 0x1000_0000_0000_0004,
    }
}

impl crate::agent::MapCollection {
    /// The slot of the live entry whose key SameValue-matches `key`, or
    /// `None` (spec SetDataIndex/MapData scan). Every live key owns exactly
    /// one index row unless a 64-bit word collision shadowed it (`collided`),
    /// so without a collision the row (or its absence) is authoritative; the
    /// exact linear scan runs only as the collision safety net.
    fn slot(&self, key: &Value) -> Option<usize> {
        let word = key_word(*key);
        if let Some(&slot) = self.index.get(&word)
            && let Some(Some((existing, _))) = self.entries.get(slot)
            && same_value(existing, key)
        {
            return Some(slot);
        }
        if self.collided {
            return find_index(&self.entries, key);
        }
        None
    }

    fn contains(&self, key: &Value) -> bool {
        self.slot(key).is_some()
    }

    fn get_value(&self, key: &Value) -> Value {
        match self.slot(key) {
            Some(index) => self.entries[index]
                .as_ref()
                .map(|entry| entry.1)
                .unwrap_or(Value::Undefined),
            None => Value::Undefined,
        }
    }

    /// Set or append one entry (spec Map.prototype.set): an existing live
    /// key updates its value in place; an absent key — including one deleted
    /// to a tombstone — appends a NEW entry at the List's end.
    fn set(&mut self, key: Value, value: Value) {
        if let Some(index) = self.slot(&key) {
            if let Some(entry) = &mut self.entries[index] {
                entry.1 = value;
            }
        } else {
            self.push_new(key, value);
        }
    }

    fn push_new(&mut self, key: Value, value: Value) {
        let word = key_word(key);
        let slot = self.entries.len();
        self.entries.push(Some((key, value)));
        if self.index.insert(word, slot).is_some() {
            // A live entry already carried this word: the single-slot index
            // can no longer serve both, so lookups must use the exact scan.
            self.collided = true;
        }
    }

    /// Remove the live `key` entry (spec Map.prototype.delete): tombstone its
    /// slot (kept so suspended iterators keep scanning) and drop the index
    /// rows that pointed at it.
    fn remove(&mut self, key: &Value) -> bool {
        let word = key_word(*key);
        let found = if let Some(&slot) = self.index.get(&word) {
            if let Some(Some((existing, _))) = self.entries.get(slot)
                && same_value(existing, key)
            {
                Some(slot)
            } else if self.collided {
                find_index(&self.entries, key)
            } else {
                None
            }
        } else if self.collided {
            find_index(&self.entries, key)
        } else {
            None
        };
        if let Some(slot) = found {
            self.entries[slot] = None;
            if self.collided {
                // A collision may have left another live key sharing the
                // deleted word without a row; rebuild so every remaining
                // live key owns one again.
                self.rebuild_index();
            } else {
                self.index.remove(&word);
            }
            true
        } else {
            false
        }
    }

    fn clear(&mut self) {
        self.entries.fill(None);
        self.index.clear();
        self.collided = false;
    }

    fn live_count(&self) -> usize {
        self.entries.iter().filter(|entry| entry.is_some()).count()
    }

    pub(crate) fn rebuild_index(&mut self) {
        self.index.clear();
        self.collided = false;
        for (slot, entry) in self.entries.iter().enumerate() {
            if let Some((key, _)) = entry
                && self.index.insert(key_word(*key), slot).is_some()
            {
                self.collided = true;
            }
        }
    }

    /// A collection over an existing entries list, with every live entry
    /// indexed (the constructors that build the List directly: `groupBy` and
    /// the result sets/maps of the set-methods, and a snapshot's load).
    pub(crate) fn from_entries(entries: Vec<MapEntry>) -> Self {
        let mut collection = crate::agent::MapCollection {
            entries,
            index: Default::default(),
            collided: false,
        };
        collection.rebuild_index();
        collection
    }
}

impl crate::agent::SetCollection {
    /// The slot of the live element SameValue-matching `value`, or `None`.
    fn slot(&self, value: &Value) -> Option<usize> {
        let word = key_word(*value);
        if let Some(&slot) = self.index.get(&word)
            && let Some(Some(existing)) = self.entries.get(slot)
            && same_value(existing, value)
        {
            return Some(slot);
        }
        if self.collided {
            return find_set_index(&self.entries, value);
        }
        None
    }

    fn contains(&self, value: &Value) -> bool {
        self.slot(value).is_some()
    }

    /// Add the element when it is new (spec Set.prototype.add).
    fn add(&mut self, value: Value) {
        if self.slot(&value).is_none() {
            let word = key_word(value);
            let slot = self.entries.len();
            self.entries.push(Some(value));
            if self.index.insert(word, slot).is_some() {
                self.collided = true;
            }
        }
    }

    /// Remove the live `value` element (spec Set.prototype.delete).
    fn remove(&mut self, value: &Value) -> bool {
        let word = key_word(*value);
        let found = if let Some(&slot) = self.index.get(&word) {
            if let Some(Some(existing)) = self.entries.get(slot)
                && same_value(existing, value)
            {
                Some(slot)
            } else if self.collided {
                find_set_index(&self.entries, value)
            } else {
                None
            }
        } else if self.collided {
            find_set_index(&self.entries, value)
        } else {
            None
        };
        if let Some(slot) = found {
            self.entries[slot] = None;
            if self.collided {
                self.rebuild_index();
            } else {
                self.index.remove(&word);
            }
            true
        } else {
            false
        }
    }

    fn clear(&mut self) {
        self.entries.fill(None);
        self.index.clear();
        self.collided = false;
    }

    fn live_count(&self) -> usize {
        self.entries.iter().filter(|entry| entry.is_some()).count()
    }

    pub(crate) fn rebuild_index(&mut self) {
        self.index.clear();
        self.collided = false;
        for (slot, entry) in self.entries.iter().enumerate() {
            if let Some(value) = entry
                && self.index.insert(key_word(*value), slot).is_some()
            {
                self.collided = true;
            }
        }
    }

    pub(crate) fn from_entries(entries: Vec<SetEntry>) -> Self {
        let mut collection = crate::agent::SetCollection {
            entries,
            index: Default::default(),
            collided: false,
        };
        collection.rebuild_index();
        collection
    }
}

/// Find the index of the entry whose key SameValue-matches (after
/// canonicalization), or `None` (spec SetDataIndex/MapData scan). The weak
/// collections and the set-methods' local result Lists keep the exact scan.
fn find_index(map: &[Option<(Value, Value)>], key: &Value) -> Option<usize> {
    map.iter().position(|entry| match entry {
        Some((existing, _)) => same_value(existing, key),
        None => false,
    })
}

/// Find the index of a Set element, or `None` (spec SetDataIndex).
fn find_set_index(set: &[Option<Value>], value: &Value) -> Option<usize> {
    set.iter()
        .position(|entry| matches!(entry, Some(existing) if same_value(existing, value)))
}

/// RequireInternalSlot: `this` is an object registered in the map table.
fn map_of(agent: &Agent, this: &Value) -> Result<Handle<JsObject>, JsError> {
    let ValueKind::Object(object) = this.kind() else {
        return Err(JsError::new(
            ErrorKind::TypeError,
            "Method called on an incompatible receiver".into(),
        ));
    };
    if !agent.has_map(object.id()) {
        return Err(JsError::new(
            ErrorKind::TypeError,
            "Method called on an incompatible receiver".into(),
        ));
    }
    Ok(object)
}

fn set_of(agent: &Agent, this: &Value) -> Result<Handle<JsObject>, JsError> {
    let ValueKind::Object(object) = this.kind() else {
        return Err(JsError::new(
            ErrorKind::TypeError,
            "Method called on an incompatible receiver".into(),
        ));
    };
    if !agent.has_set(object.id()) {
        return Err(JsError::new(
            ErrorKind::TypeError,
            "Method called on an incompatible receiver".into(),
        ));
    }
    Ok(object)
}

/// The spec's incompatible-receiver TypeError (`RequireInternalSlot`).
fn incompatible_receiver() -> JsError {
    JsError::new(
        ErrorKind::TypeError,
        "Method called on an incompatible receiver".into(),
    )
}

/// The receiver's [[MapData]] with `map_of`'s brand check folded into the SAME
/// table lookup: both key on the object id, so a builtin that needs the data
/// would otherwise hash it twice per call.
fn map_data_of(agent: &Agent, this: &Value) -> Result<Rc<RefCell<MapCollection>>, JsError> {
    let ValueKind::Object(object) = this.kind() else {
        return Err(incompatible_receiver());
    };
    agent
        .map_collection(object.id())
        .ok_or_else(incompatible_receiver)
}

/// The `[[SetData]]` twin of [`map_data_of`].
fn set_data_of(agent: &Agent, this: &Value) -> Result<Rc<RefCell<SetCollection>>, JsError> {
    let ValueKind::Object(object) = this.kind() else {
        return Err(incompatible_receiver());
    };
    agent
        .set_collection(object.id())
        .ok_or_else(incompatible_receiver)
}

/// The fast path of `Map.prototype.get`: `Some(value)` for a Map receiver
/// (including `undefined` for a missing key), `None` when the receiver is not a
/// Map — the caller then runs the exact builtin, which throws the TypeError.
pub(crate) fn map_get_fast(agent: &Agent, this: &Value, key: &Value) -> Option<Value> {
    // The data table IS the brand: a live collection record for the receiver's
    // id means it is a Map `map_of` would accept, so one lookup answers both
    // questions (and `None` still sends the caller to the exact builtin, which
    // throws the spec's TypeError).
    let ValueKind::Object(object) = this.kind() else {
        return None;
    };
    let data = agent.map_collection(object.id())?;
    let key = canonicalize_key(*key);
    let data = data.borrow();
    Some(data.get_value(&key))
}

/// The fast path of `Set.prototype.has`: `Some(has)` for a Set receiver, `None`
/// when the receiver is not a Set (the caller runs the exact builtin).
pub(crate) fn set_has_fast(agent: &Agent, this: &Value, value: &Value) -> Option<bool> {
    // See `map_get_fast`: the collection record is the brand.
    let ValueKind::Object(object) = this.kind() else {
        return None;
    };
    let data = agent.set_collection(object.id())?;
    let value = canonicalize_key(*value);
    let data = data.borrow();
    Some(data.contains(&value))
}

/// The fast path of `Set.prototype.add`: `Some(this)` (the Set, the spec's
/// return) for a Set receiver, `None` when the receiver is not a Set (the
/// caller runs the exact builtin, which throws the TypeError). The collection
/// record folds the brand check and the data lookup into one table probe, as
/// `set_has_fast` does.
pub(crate) fn set_add_fast(agent: &Agent, this: &Value, value: &Value) -> Option<Value> {
    let ValueKind::Object(object) = this.kind() else {
        return None;
    };
    let data = agent.set_collection(object.id())?;
    let value = canonicalize_key(*value);
    data.borrow_mut().add(value);
    Some(*this)
}

/// The fast path of `Map.prototype.has`: `Some(has)` for a Map receiver, `None`
/// when the receiver is not a Map (the caller runs the exact builtin, which
/// throws the spec's TypeError). The `SetHas` intrinsic lane recognizes
/// `%Map.prototype.has%` as its alternate identity and routes here.
pub(crate) fn map_has_fast(agent: &Agent, this: &Value, key: &Value) -> Option<bool> {
    let ValueKind::Object(object) = this.kind() else {
        return None;
    };
    let data = agent.map_collection(object.id())?;
    let key = canonicalize_key(*key);
    let data = data.borrow();
    Some(data.contains(&key))
}

/// The fast path of `Map.prototype.set`: `Some(this)` (the receiver, the
/// spec's return) for a Map receiver, `None` when the receiver is not a Map
/// (the caller runs the exact builtin). `this` must be rooted by the caller for
/// the duration — it is the entry's key/value lives that the insert adds edges
/// to.
pub(crate) fn map_set_fast(
    agent: &Agent,
    this: &Value,
    key: &Value,
    value: &Value,
) -> Option<Value> {
    let ValueKind::Object(object) = this.kind() else {
        return None;
    };
    let data = agent.map_collection(object.id())?;
    let key = canonicalize_key(*key);
    let mut data = data.borrow_mut();
    data.set(key, *value);
    Some(*this)
}

/// The number of live elements of a Set's [[SetData]].
fn set_data_count(agent: &Agent, id: u64) -> usize {
    agent.set_entries(id).map_or(0, |entries| {
        entries.iter().filter(|entry| entry.is_some()).count()
    })
}

/// The length of the [[SetData]] List, empty (deleted) slots included. The
/// spec's per-element loops bound their index by "the number of elements in
/// set.[[SetData]]" — the List length, re-read each step — while the size
/// predicates use SetDataSize (the non-empty count).
fn set_data_len(agent: &Agent, id: u64) -> usize {
    agent.set_entries(id).map_or(0, |entries| entries.len())
}

/// The raw [[SetData]] slot at `index`: `Some(None)` is a deleted (empty)
/// entry, `None` is past the end. The spec's per-element loops advance an
/// index (an empty entry is skipped, it does not end the walk) and compare
/// it against SetDataSize, so they need the two cases apart.
fn set_data_entry(agent: &Agent, id: u64, index: usize) -> Option<Option<Value>> {
    agent
        .set_collection(id)?
        .borrow()
        .entries
        .get(index)
        .copied()
}

/// Whether the live [[SetData]] contains `value`.
fn set_data_contains(agent: &Agent, id: u64, value: &Value) -> bool {
    let data = agent.set_collection(id).unwrap();
    let data = data.borrow();
    data.contains(value)
}

fn weak_map_of(agent: &Agent, this: &Value) -> Result<Handle<JsObject>, JsError> {
    let ValueKind::Object(object) = this.kind() else {
        return Err(JsError::new(
            ErrorKind::TypeError,
            "Method called on an incompatible receiver".into(),
        ));
    };
    if !agent.has_weak_map(object.id()) {
        return Err(JsError::new(
            ErrorKind::TypeError,
            "Method called on an incompatible receiver".into(),
        ));
    }
    Ok(object)
}

fn weak_set_of(agent: &Agent, this: &Value) -> Result<Handle<JsObject>, JsError> {
    let ValueKind::Object(object) = this.kind() else {
        return Err(JsError::new(
            ErrorKind::TypeError,
            "Method called on an incompatible receiver".into(),
        ));
    };
    if !agent.has_weak_set(object.id()) {
        return Err(JsError::new(
            ErrorKind::TypeError,
            "Method called on an incompatible receiver".into(),
        ));
    }
    Ok(object)
}

/// CanBeHeldWeakly (spec 26.1.1): Object, or a Symbol without a global
/// registry entry (`Symbol.for` symbols lack language identity).
pub(crate) fn can_be_held_weakly(agent: &Agent, value: &Value) -> bool {
    match value.kind() {
        ValueKind::Object(_) | ValueKind::Function(_) => true,
        ValueKind::Symbol(symbol) => {
            let registry = agent.roots.global_symbol_registry.borrow();
            !registry.iter().any(|(_, s)| s.id == symbol.id)
        }
        _ => false,
    }
}

/// A CreateIteratorResultObject (spec 7.4.7.2).
fn iter_result(agent: &Agent, value: Value, done: bool) -> Result<Value, JsError> {
    crate::context::create_iter_result_object(agent, value, done).map(Value::Object)
}

/// Map.prototype.set (spec 24.1.3.11): update in place or append.
fn map_set(agent: &mut Agent, this: &Value, args: &[Value]) -> Result<Value, JsError> {
    let data = map_data_of(agent, this)?;
    let key = canonicalize_key(args.first().cloned().unwrap_or(Value::Undefined));
    let value = args.get(1).cloned().unwrap_or(Value::Undefined);
    let mut data = data.borrow_mut();
    data.set(key, value);
    Ok(*this)
}

/// Map.prototype.delete (spec 24.1.3.3): mark the entry ~empty~.
fn map_delete(agent: &mut Agent, this: &Value, args: &[Value]) -> Result<Value, JsError> {
    let data = map_data_of(agent, this)?;
    let key = canonicalize_key(args.first().cloned().unwrap_or(Value::Undefined));
    let mut data = data.borrow_mut();
    Ok(Value::Boolean(data.remove(&key)))
}

/// Map.prototype.get (spec 24.1.3.6).
fn map_get(agent: &mut Agent, this: &Value, args: &[Value]) -> Result<Value, JsError> {
    let data = map_data_of(agent, this)?;
    let key = canonicalize_key(args.first().cloned().unwrap_or(Value::Undefined));
    let data = data.borrow();
    Ok(data.get_value(&key))
}

/// Map.prototype.has (spec 24.1.3.7).
fn map_has(agent: &mut Agent, this: &Value, args: &[Value]) -> Result<Value, JsError> {
    let data = map_data_of(agent, this)?;
    let key = canonicalize_key(args.first().cloned().unwrap_or(Value::Undefined));
    let data = data.borrow();
    Ok(Value::Boolean(data.contains(&key)))
}

/// Map.prototype.clear (spec 24.1.3.1): every entry becomes ~empty~ but the
/// List is preserved for suspended iterators.
fn map_clear(agent: &mut Agent, this: &Value, _args: &[Value]) -> Result<Value, JsError> {
    let object = map_of(agent, this)?;
    let data = agent.map_collection(object.id()).unwrap();
    let mut data = data.borrow_mut();
    data.clear();
    Ok(Value::Undefined)
}

/// get Map.prototype.size (spec 24.1.3.9).
fn map_size(agent: &mut Agent, this: &Value, _args: &[Value]) -> Result<Value, JsError> {
    let data = map_data_of(agent, this)?;
    let data = data.borrow();
    Ok(Value::Number(data.live_count() as f64))
}

/// Map.prototype.getOrInsert (spec 24.1.3.6.1).
fn map_get_or_insert(agent: &mut Agent, this: &Value, args: &[Value]) -> Result<Value, JsError> {
    let object = map_of(agent, this)?;
    let key = canonicalize_key(args.first().cloned().unwrap_or(Value::Undefined));
    let value = args.get(1).cloned().unwrap_or(Value::Undefined);
    let data = agent.map_collection(object.id()).unwrap();
    let mut data = data.borrow_mut();
    if let Some(index) = data.slot(&key) {
        let value = data.entries[index]
            .as_ref()
            .map(|entry| entry.1)
            .unwrap_or(Value::Undefined);
        return Ok(value);
    }
    data.push_new(key, value);
    Ok(value)
}

/// Map.prototype.getOrInsertComputed (spec 24.1.3.7.1): the callback runs
/// only on a miss; the Map may change while it runs.
fn map_get_or_insert_computed(
    agent: &mut Agent,
    this: &Value,
    args: &[Value],
) -> Result<Value, JsError> {
    let object = map_of(agent, this)?;
    let key = canonicalize_key(args.first().cloned().unwrap_or(Value::Undefined));
    let callback = args.get(1).cloned().unwrap_or(Value::Undefined);
    if !is_callable(&callback) {
        return Err(JsError::new(
            ErrorKind::TypeError,
            "getOrInsertComputed: callback is not a function".into(),
        ));
    }
    {
        let data = agent.map_collection(object.id()).unwrap();
        let data = data.borrow();
        if let Some(index) = data.slot(&key) {
            let value = data.entries[index]
                .as_ref()
                .map(|entry| entry.1)
                .unwrap_or(Value::Undefined);
            return Ok(value);
        }
    }
    let value = crate::function::call_callback(
        agent,
        &callback,
        Value::Undefined,
        std::slice::from_ref(&key),
    )?;
    let data = agent.map_collection(object.id()).unwrap();
    let mut data = data.borrow_mut();
    data.set(key, value);
    Ok(value)
}

/// Map.prototype.forEach (spec 24.1.3.5): visit live entries in insertion
/// order; the count refreshes after each callback so new keys are visited.
fn map_for_each(agent: &mut Agent, this: &Value, args: &[Value]) -> Result<Value, JsError> {
    let object = map_of(agent, this)?;
    let callback = args.first().cloned().unwrap_or(Value::Undefined);
    if !is_callable(&callback) {
        return Err(JsError::new(
            ErrorKind::TypeError,
            "Map.prototype.forEach: callback is not a function".into(),
        ));
    }
    let this_arg = args.get(1).cloned().unwrap_or(Value::Undefined);
    let mut index = 0usize;
    crate::builtins::function::CallbackVm::with(agent, |agent, leaf| {
        loop {
            let (entry, count) = {
                let data = agent.map_collection(object.id()).unwrap();
                let data = data.borrow();
                (
                    data.entries.get(index).cloned().flatten(),
                    data.entries.len(),
                )
            };
            if index >= count {
                break;
            }
            index += 1;
            if let Some((key, value)) = entry {
                leaf.call(agent, &callback, this_arg, &[value, key, *this])?;
            }
        }
        Ok(Value::Undefined)
    })
}

/// CreateMapIterator (spec 24.1.6.1): an ordinary object holding the map,
/// the next index, and the kind in the agent's `map_iter_data`.
fn create_map_iterator(
    agent: &mut Agent,
    map: &Value,
    kind: MapIterationKind,
) -> Result<Value, JsError> {
    map_of(agent, map)?;
    let proto = agent
        .current_realm()?
        .intrinsics
        .get(MAP_ITERATOR)
        .and_then(|value| as_object(&value))
        .ok_or_else(|| {
            JsError::new(
                ErrorKind::TypeError,
                "%MapIteratorPrototype% missing".into(),
            )
        })?;
    let iterator = JsObject::ordinary_object_create(Some(proto));
    // The record is keyed by the iterator's id but does not trace the iterator
    // itself, and `register_map_iter` allocates: root the fresh object across
    // it or its slot is recycled before `next` reads the id.
    let mut roots = crux::heap::RootScope::new();
    roots.root_box(iterator);
    agent.register_map_iter(iterator.id(), (Some(*map), 0usize, kind.code()));
    Ok(Value::Object(iterator))
}

/// %MapIteratorPrototype%.next (spec 24.1.6.1): scan forward from the next
/// index, skipping ~empty~ slots and wrapping within the current List length;
/// a full pass without a live entry finishes the iterator.
fn map_iterator_next(agent: &mut Agent, this: &Value, _args: &[Value]) -> Result<Value, JsError> {
    let ValueKind::Object(iterator) = this.kind() else {
        return Err(JsError::new(
            ErrorKind::TypeError,
            "%MapIteratorPrototype%.next called on an incompatible receiver".into(),
        ));
    };
    let id = iterator.id();
    if agent.map_iter_record(id).is_none() {
        return Err(JsError::new(
            ErrorKind::TypeError,
            "%MapIteratorPrototype%.next called on an incompatible receiver".into(),
        ));
    }
    let (map, mut index, kind_code) = {
        let record = agent.map_iter_record(id).unwrap();
        *record.borrow()
    };
    let Some(map_value) = map else {
        return iter_result(agent, Value::Undefined, true);
    };
    let kind = MapIterationKind::from_code(kind_code);
    let map_object = as_object(&map_value).ok_or_else(|| {
        JsError::new(ErrorKind::TypeError, "Iterated Map is not an object".into())
    })?;
    // A per-call snapshot: no user code runs between the read and the
    // result, so entries added after this call are seen by the next one.
    let data = agent
        .map_entries(map_object.id())
        .ok_or_else(|| JsError::new(ErrorKind::TypeError, "Iterated Map is not a Map".into()))?;
    let len = data.len();
    while index < len {
        let entry = data[index];
        index += 1;
        if let Some((key, value)) = entry {
            let result = match kind {
                MapIterationKind::KeyValue => {
                    crate::builtins::array::array_from_values(agent, &[key, value])?
                }
                MapIterationKind::Key => key,
                MapIterationKind::Value => value,
            };
            // The record's guard ends before the result object is built: an
            // allocation under it would abort the collection that traces the
            // table.
            {
                let record = agent.map_iter_record(id).unwrap();
                let mut state = record.borrow_mut();
                state.0 = Some(map_value);
                state.1 = index;
            }
            return iter_result(agent, result, false);
        }
    }
    agent.map_iter_record(id).unwrap().borrow_mut().0 = None;
    iter_result(agent, Value::Undefined, true)
}

/// Map.prototype.entries (spec 24.1.3.4).
fn map_entries(agent: &mut Agent, this: &Value, _args: &[Value]) -> Result<Value, JsError> {
    map_of(agent, this)?;
    create_map_iterator(agent, this, MapIterationKind::KeyValue)
}

/// Map.prototype.keys (spec 24.1.3.8).
fn map_keys(agent: &mut Agent, this: &Value, _args: &[Value]) -> Result<Value, JsError> {
    map_of(agent, this)?;
    create_map_iterator(agent, this, MapIterationKind::Key)
}

/// Map.prototype.values (spec 24.1.3.12).
fn map_values(agent: &mut Agent, this: &Value, _args: &[Value]) -> Result<Value, JsError> {
    map_of(agent, this)?;
    create_map_iterator(agent, this, MapIterationKind::Value)
}

/// The `get Map.prototype[Symbol.species]` accessor (spec 24.1.2.2): `this`.
fn species_getter(_agent: &mut Agent, this: &Value, _args: &[Value]) -> Result<Value, JsError> {
    Ok(*this)
}

/// Set.prototype.add (spec 24.2.3.1): append when the value is new.
fn set_add(agent: &mut Agent, this: &Value, args: &[Value]) -> Result<Value, JsError> {
    let data = set_data_of(agent, this)?;
    let value = canonicalize_key(args.first().cloned().unwrap_or(Value::Undefined));
    let mut data = data.borrow_mut();
    data.add(value);
    Ok(*this)
}

/// Set.prototype.delete (spec 24.2.3.4).
fn set_delete(agent: &mut Agent, this: &Value, args: &[Value]) -> Result<Value, JsError> {
    let data = set_data_of(agent, this)?;
    let value = canonicalize_key(args.first().cloned().unwrap_or(Value::Undefined));
    let mut data = data.borrow_mut();
    Ok(Value::Boolean(data.remove(&value)))
}

/// Set.prototype.has (spec 24.2.3.8).
fn set_has(agent: &mut Agent, this: &Value, args: &[Value]) -> Result<Value, JsError> {
    let data = set_data_of(agent, this)?;
    let value = canonicalize_key(args.first().cloned().unwrap_or(Value::Undefined));
    let data = data.borrow();
    Ok(Value::Boolean(data.contains(&value)))
}

/// Set.prototype.clear (spec 24.2.3.2).
fn set_clear(agent: &mut Agent, this: &Value, _args: &[Value]) -> Result<Value, JsError> {
    let object = set_of(agent, this)?;
    let data = agent.set_collection(object.id()).unwrap();
    let mut data = data.borrow_mut();
    data.clear();
    Ok(Value::Undefined)
}

/// get Set.prototype.size (spec 24.2.3.9).
fn set_size(agent: &mut Agent, this: &Value, _args: &[Value]) -> Result<Value, JsError> {
    let object = set_of(agent, this)?;
    let data = agent.set_collection(object.id()).unwrap();
    let data = data.borrow();
    Ok(Value::Number(data.live_count() as f64))
}

/// Set.prototype.forEach (spec 24.2.3.6): callback(value, value, set).
fn set_for_each(agent: &mut Agent, this: &Value, args: &[Value]) -> Result<Value, JsError> {
    let object = set_of(agent, this)?;
    let callback = args.first().cloned().unwrap_or(Value::Undefined);
    if !is_callable(&callback) {
        return Err(JsError::new(
            ErrorKind::TypeError,
            "Set.prototype.forEach: callback is not a function".into(),
        ));
    }
    let this_arg = args.get(1).cloned().unwrap_or(Value::Undefined);
    let mut index = 0usize;
    crate::builtins::function::CallbackVm::with(agent, |agent, leaf| {
        loop {
            let (entry, count) = {
                let data = agent.set_collection(object.id()).unwrap();
                let data = data.borrow();
                (
                    data.entries.get(index).cloned().flatten(),
                    data.entries.len(),
                )
            };
            if index >= count {
                break;
            }
            index += 1;
            if let Some(value) = entry {
                leaf.call(agent, &callback, this_arg, &[value, value, *this])?;
            }
        }
        Ok(Value::Undefined)
    })
}

/// CreateSetIterator (spec 24.2.6.1).
fn create_set_iterator(
    agent: &mut Agent,
    set: &Value,
    kind: SetIterationKind,
) -> Result<Value, JsError> {
    set_of(agent, set)?;
    let proto = agent
        .current_realm()?
        .intrinsics
        .get(SET_ITERATOR)
        .and_then(|value| as_object(&value))
        .ok_or_else(|| {
            JsError::new(
                ErrorKind::TypeError,
                "%SetIteratorPrototype% missing".into(),
            )
        })?;
    let iterator = JsObject::ordinary_object_create(Some(proto));
    let kind_code = match kind {
        SetIterationKind::KeyValue => 0u8,
        SetIterationKind::Value => 1u8,
    };
    // The record is keyed by the iterator's id but does not trace the iterator
    // itself, and `register_set_iter` allocates: root the fresh object across
    // it or its slot is recycled before `next` reads the id.
    let mut roots = crux::heap::RootScope::new();
    roots.root_box(iterator);
    agent.register_set_iter(iterator.id(), (Some(*set), 0usize, kind_code));
    Ok(Value::Object(iterator))
}

/// %SetIteratorPrototype%.next (spec 24.2.6.1).
fn set_iterator_next(agent: &mut Agent, this: &Value, _args: &[Value]) -> Result<Value, JsError> {
    let ValueKind::Object(iterator) = this.kind() else {
        return Err(JsError::new(
            ErrorKind::TypeError,
            "%SetIteratorPrototype%.next called on an incompatible receiver".into(),
        ));
    };
    let id = iterator.id();
    if agent.set_iter_record(id).is_none() {
        return Err(JsError::new(
            ErrorKind::TypeError,
            "%SetIteratorPrototype%.next called on an incompatible receiver".into(),
        ));
    }
    let (set, mut index, kind_code) = {
        let record = agent.set_iter_record(id).unwrap();
        *record.borrow()
    };
    let Some(set_value) = set else {
        return iter_result(agent, Value::Undefined, true);
    };
    let set_object = as_object(&set_value).ok_or_else(|| {
        JsError::new(ErrorKind::TypeError, "Iterated Set is not an object".into())
    })?;
    let data = agent
        .set_entries(set_object.id())
        .ok_or_else(|| JsError::new(ErrorKind::TypeError, "Iterated Set is not a Set".into()))?;
    let len = data.len();
    while index < len {
        let entry = data[index];
        index += 1;
        if let Some(value) = entry {
            let result = match kind_code {
                0 => crate::builtins::array::array_from_values(agent, &[value, value])?,
                _ => value,
            };
            {
                let record = agent.set_iter_record(id).unwrap();
                let mut state = record.borrow_mut();
                state.0 = Some(set_value);
                state.1 = index;
            }
            return iter_result(agent, result, false);
        }
    }
    agent.set_iter_record(id).unwrap().borrow_mut().0 = None;
    iter_result(agent, Value::Undefined, true)
}

/// Set.prototype.entries (spec 24.2.3.5).
fn set_entries(agent: &mut Agent, this: &Value, _args: &[Value]) -> Result<Value, JsError> {
    set_of(agent, this)?;
    create_set_iterator(agent, this, SetIterationKind::KeyValue)
}

/// Set.prototype.values (spec 24.2.3.11); `keys` aliases it.
fn set_values(agent: &mut Agent, this: &Value, _args: &[Value]) -> Result<Value, JsError> {
    set_of(agent, this)?;
    create_set_iterator(agent, this, SetIterationKind::Value)
}

/// GetSetRecord (spec 24.2.1.1): the `size`/`has`/`keys` surface of `other`.
struct SetRecord {
    object: Value,
    size: usize,
    has: Value,
    keys: Value,
}

fn get_set_record(agent: &mut Agent, other: &Value) -> Result<SetRecord, JsError> {
    if !matches!(other.kind(), ValueKind::Object(_) | ValueKind::Function(_)) {
        return Err(JsError::new(
            ErrorKind::TypeError,
            "Set method argument is not an object".into(),
        ));
    }
    let raw_size = get(agent, other, &JsString::from_utf8("size"))?;
    let number_size = crate::context::to_number(agent, &raw_size)?;
    if number_size.is_nan() {
        return Err(JsError::new(
            ErrorKind::TypeError,
            "Set-like object has no valid size".into(),
        ));
    }
    let int_size = to_integer_or_infinity(number_size);
    if int_size < 0.0 {
        return Err(JsError::new(
            ErrorKind::RangeError,
            "Set size is negative".into(),
        ));
    }
    let has = get(agent, other, &JsString::from_utf8("has"))?;
    if !is_callable(&has) {
        return Err(JsError::new(
            ErrorKind::TypeError,
            "Set-like object's has is not a function".into(),
        ));
    }
    let keys = get(agent, other, &JsString::from_utf8("keys"))?;
    if !is_callable(&keys) {
        return Err(JsError::new(
            ErrorKind::TypeError,
            "Set-like object's keys is not a function".into(),
        ));
    }
    Ok(SetRecord {
        object: *other,
        size: int_size as usize,
        has,
        keys,
    })
}

fn get(agent: &mut Agent, value: &Value, name: &JsString) -> Result<Value, JsError> {
    get_property(agent, value, name, *value)
}

/// GetIteratorFromMethod (spec 7.4.3): call `method` on `obj` and extract
/// `next`.
fn get_iterator_from_method(
    agent: &mut Agent,
    obj: &Value,
    method: &Value,
) -> Result<IteratorRecord, JsError> {
    let iterator = crate::function::call_callback(agent, method, *obj, &[])?;
    if !matches!(iterator.kind(), ValueKind::Object(_)) {
        return Err(JsError::new(
            ErrorKind::TypeError,
            "Iterator must be an object".into(),
        ));
    }
    let next = get(agent, &iterator, &JsString::from_utf8("next"))?;
    if !is_callable(&next) {
        return Err(JsError::new(
            ErrorKind::TypeError,
            "Iterator's next method is not callable".into(),
        ));
    }
    Ok(IteratorRecord { iterator, next })
}

/// A fresh Set instance backed by `%Set.prototype%` (spec OrdinaryObjectCreate
/// with « [[SetData]] »): the result of the ES2025 set-methods.
fn new_set_from_data(agent: &mut Agent, data: Vec<Option<Value>>) -> Result<Value, JsError> {
    let proto = agent
        .current_realm()?
        .intrinsics
        .get(SET_PROTO)
        .and_then(|value| as_object(&value))
        .ok_or_else(|| JsError::new(ErrorKind::TypeError, "%Set.prototype% missing".into()))?;
    let set = JsObject::ordinary_object_create(Some(proto));
    agent.register_set(set.id(), crate::agent::SetCollection::from_entries(data));
    Ok(Value::Object(set))
}

/// Set.prototype.union (spec 24.2.4.16): a copy of `this` plus every element
/// of `other` that is not already present.
fn set_union(agent: &mut Agent, this: &Value, args: &[Value]) -> Result<Value, JsError> {
    let object = set_of(agent, this)?;
    let other = args.first().cloned().unwrap_or(Value::Undefined);
    let record = get_set_record(agent, &other)?;
    // spec steps 4-5: the keys iterator is obtained first (its `next` lookup
    // can run user code, which may mutate the receiver) and only then is
    // [[SetData]] copied.
    let keys = get_iterator_from_method(agent, &record.object, &record.keys)?;
    let mut result = agent.set_entries(object.id()).unwrap();
    while let Some(next) = crate::expr::iterator_step(agent, &keys)? {
        let value = canonicalize_key(next);
        if find_set_index(&result, &value).is_none() {
            result.push(Some(value));
        }
    }
    new_set_from_data(agent, result)
}

/// Set.prototype.intersection (spec 24.2.4.9): elements of `this` present in
/// `other` (scanning the smaller side).
fn set_intersection(agent: &mut Agent, this: &Value, args: &[Value]) -> Result<Value, JsError> {
    let object = set_of(agent, this)?;
    let other = args.first().cloned().unwrap_or(Value::Undefined);
    let record = get_set_record(agent, &other)?;
    let id = object.id();
    let this_size = set_data_count(agent, id);
    let mut result: Vec<Option<Value>> = Vec::new();
    // `result` (and the element just read) stay live across the `has` /
    // iterator user calls below, which allocate and can collect.
    let mut roots = crux::heap::RootScope::new();
    if this_size <= record.size {
        // spec 24.2.4.9 steps 6.a-6.d: walk the live [[SetData]] by index (a
        // `has` call can delete or re-add an element) and re-read the List
        // length as the bound after each element.
        let mut bound = set_data_len(agent, id);
        let mut index = 0usize;
        while index < bound {
            let entry = set_data_entry(agent, id, index);
            index += 1;
            if let Some(value) = entry.flatten() {
                roots.root_value(value);
                let in_other = to_boolean(&crate::function::call(
                    agent,
                    &record.has,
                    record.object,
                    std::slice::from_ref(&value),
                )?);
                if in_other && find_set_index(&result, &value).is_none() {
                    result.push(Some(value));
                }
            }
            bound = set_data_len(agent, id);
        }
    } else {
        let keys = get_iterator_from_method(agent, &record.object, &record.keys)?;
        while let Some(next) = crate::expr::iterator_step(agent, &keys)? {
            roots.root_value(next);
            let value = canonicalize_key(next);
            roots.root_value(value);
            // spec step 9.c.i: membership is tested against the *live* set.
            if set_data_contains(agent, id, &value) && find_set_index(&result, &value).is_none() {
                result.push(Some(value));
            }
        }
    }
    new_set_from_data(agent, result)
}

/// Set.prototype.difference (spec 24.2.4.4): a copy of `this` minus every
/// element present in `other`.
fn set_difference(agent: &mut Agent, this: &Value, args: &[Value]) -> Result<Value, JsError> {
    let object = set_of(agent, this)?;
    let other = args.first().cloned().unwrap_or(Value::Undefined);
    let record = get_set_record(agent, &other)?;
    let data = agent.set_entries(object.id()).unwrap();
    let this_size = data.iter().filter(|e| e.is_some()).count();
    let mut result = data.clone();
    // The copied elements are a Rust buffer; they must survive the `has` /
    // iterator user calls below.
    let mut roots = crux::heap::RootScope::new();
    for value in result.iter().flatten() {
        roots.root_value(*value);
    }
    if this_size <= record.size {
        let mut index = 0usize;
        while index < result.len() {
            let entry = result[index];
            index += 1;
            if let Some(value) = entry {
                let in_other = to_boolean(&crate::function::call(
                    agent,
                    &record.has,
                    record.object,
                    &[value],
                )?);
                if in_other {
                    result[index - 1] = None;
                }
            }
        }
    } else {
        let keys = get_iterator_from_method(agent, &record.object, &record.keys)?;
        while let Some(next) = crate::expr::iterator_step(agent, &keys)? {
            roots.root_value(next);
            let value = canonicalize_key(next);
            roots.root_value(value);
            if let Some(index) = find_set_index(&result, &value) {
                result[index] = None;
            }
        }
    }
    new_set_from_data(agent, result)
}

/// Set.prototype.symmetricDifference (spec 24.2.4.8): elements of either set
/// not in both.
fn set_symmetric_difference(
    agent: &mut Agent,
    this: &Value,
    args: &[Value],
) -> Result<Value, JsError> {
    let object = set_of(agent, this)?;
    let other = args.first().cloned().unwrap_or(Value::Undefined);
    let record = get_set_record(agent, &other)?;
    let id = object.id();
    // spec 24.2.4.15 steps 3-4: the keys iterator (whose `next` lookup runs
    // user code) is obtained before [[SetData]] is copied.
    let keys = get_iterator_from_method(agent, &record.object, &record.keys)?;
    let mut result = agent.set_entries(id).unwrap();
    // The set's own entries and every iterated key are a Rust buffer across
    // the iterator `next` user calls.
    let mut roots = crux::heap::RootScope::new();
    for value in result.iter().flatten() {
        roots.root_value(*value);
    }
    while let Some(next) = crate::expr::iterator_step(agent, &keys)? {
        roots.root_value(next);
        let value = canonicalize_key(next);
        roots.root_value(value);
        if find_set_index(&result, &value).is_none() {
            result.push(Some(value));
        }
        if set_data_contains(agent, id, &value)
            && let Some(index) = find_set_index(&result, &value)
        {
            result[index] = None;
        }
    }
    new_set_from_data(agent, result)
}

/// Set.prototype.isSubsetOf (spec 24.2.4.6): every element of `this` is in
/// `other`.
fn set_is_subset_of(agent: &mut Agent, this: &Value, args: &[Value]) -> Result<Value, JsError> {
    let object = set_of(agent, this)?;
    let other = args.first().cloned().unwrap_or(Value::Undefined);
    let record = get_set_record(agent, &other)?;
    let id = object.id();
    // The size is read once (spec step 3), then the loop walks the live
    // [[SetData]]: `has` can delete from the receiver mid-iteration, and
    // deleted entries must not be visited (set-like-class-mutation).
    if set_data_count(agent, id) > record.size {
        return Ok(Value::Boolean(false));
    }
    // spec 24.2.4.11 steps 6.a-6.d: advance an index over the live
    // [[SetData]] (an empty entry is skipped, not an end of data), re-reading
    // the List length as the bound after each element.
    let mut bound = set_data_len(agent, id);
    let mut index = 0usize;
    while index < bound {
        let entry = set_data_entry(agent, id, index);
        index += 1;
        if let Some(value) = entry.flatten() {
            let in_other = to_boolean(&crate::function::call(
                agent,
                &record.has,
                record.object,
                std::slice::from_ref(&value),
            )?);
            if !in_other {
                return Ok(Value::Boolean(false));
            }
        }
        bound = set_data_len(agent, id);
    }
    Ok(Value::Boolean(true))
}

/// Set.prototype.isSupersetOf (spec 24.2.4.7): every element of `other` is in
/// `this`.
fn set_is_superset_of(agent: &mut Agent, this: &Value, args: &[Value]) -> Result<Value, JsError> {
    let object = set_of(agent, this)?;
    let other = args.first().cloned().unwrap_or(Value::Undefined);
    let record = get_set_record(agent, &other)?;
    let id = object.id();
    let this_size = set_data_count(agent, id);
    if this_size < record.size {
        return Ok(Value::Boolean(false));
    }
    let keys = get_iterator_from_method(agent, &record.object, &record.keys)?;
    while let Some(next) = crate::expr::iterator_step(agent, &keys)? {
        // spec 24.2.4.7 step 8.a: membership is tested against the live set
        // (the key iterator's `next` can add elements to it).
        if !set_data_contains(agent, id, &canonicalize_key(next)) {
            crate::expr::iterator_close(agent, &keys)?;
            return Ok(Value::Boolean(false));
        }
    }
    Ok(Value::Boolean(true))
}

/// Set.prototype.isDisjointFrom (spec 24.2.4.5): no element in both sets.
fn set_is_disjoint_from(agent: &mut Agent, this: &Value, args: &[Value]) -> Result<Value, JsError> {
    let object = set_of(agent, this)?;
    let other = args.first().cloned().unwrap_or(Value::Undefined);
    let record = get_set_record(agent, &other)?;
    let id = object.id();
    // The size is read once; the element loop walks the live [[SetData]]
    // (set-like-class-mutation: `has` deletes and re-adds mid-iteration).
    if set_data_count(agent, id) <= record.size {
        let mut bound = set_data_len(agent, id);
        let mut index = 0usize;
        while index < bound {
            let entry = set_data_entry(agent, id, index);
            index += 1;
            if let Some(value) = entry.flatten() {
                let in_other = to_boolean(&crate::function::call(
                    agent,
                    &record.has,
                    record.object,
                    std::slice::from_ref(&value),
                )?);
                if in_other {
                    return Ok(Value::Boolean(false));
                }
            }
            bound = set_data_len(agent, id);
        }
        return Ok(Value::Boolean(true));
    }
    let keys = get_iterator_from_method(agent, &record.object, &record.keys)?;
    while let Some(next) = crate::expr::iterator_step(agent, &keys)? {
        if set_data_contains(agent, id, &canonicalize_key(next)) {
            crate::expr::iterator_close(agent, &keys)?;
            return Ok(Value::Boolean(false));
        }
    }
    Ok(Value::Boolean(true))
}

/// WeakMap.prototype.set (spec 26.3.3.7).
fn weak_map_set(agent: &mut Agent, this: &Value, args: &[Value]) -> Result<Value, JsError> {
    let object = weak_map_of(agent, this)?;
    let key = args.first().cloned().unwrap_or(Value::Undefined);
    if !can_be_held_weakly(agent, &key) {
        return Err(JsError::new(
            ErrorKind::TypeError,
            "Invalid value used as weak map key".into(),
        ));
    }
    preserve_weak_target(&key);
    let value = args.get(1).cloned().unwrap_or(Value::Undefined);
    let data = agent.weak_map_entries(object.id()).unwrap();
    data.borrow_mut().set(key, value);
    Ok(*this)
}

/// WeakMap.prototype.get (spec 26.3.3.4): undefined for non-weak keys.
fn weak_map_get(agent: &mut Agent, this: &Value, args: &[Value]) -> Result<Value, JsError> {
    let object = weak_map_of(agent, this)?;
    let key = args.first().cloned().unwrap_or(Value::Undefined);
    if !can_be_held_weakly(agent, &key) {
        return Ok(Value::Undefined);
    }
    let data = agent.weak_map_entries(object.id()).unwrap();
    Ok(data.borrow().get_value(&key))
}

/// WeakMap.prototype.has (spec 26.3.3.5): false for non-weak keys.
fn weak_map_has(agent: &mut Agent, this: &Value, args: &[Value]) -> Result<Value, JsError> {
    let object = weak_map_of(agent, this)?;
    let key = args.first().cloned().unwrap_or(Value::Undefined);
    if !can_be_held_weakly(agent, &key) {
        return Ok(Value::Boolean(false));
    }
    let data = agent.weak_map_entries(object.id()).unwrap();
    Ok(Value::Boolean(data.borrow().contains(&key)))
}

/// WeakMap.prototype.delete (spec 26.3.3.2): false for non-weak keys.
fn weak_map_delete(agent: &mut Agent, this: &Value, args: &[Value]) -> Result<Value, JsError> {
    let object = weak_map_of(agent, this)?;
    let key = args.first().cloned().unwrap_or(Value::Undefined);
    if !can_be_held_weakly(agent, &key) {
        return Ok(Value::Boolean(false));
    }
    let data = agent.weak_map_entries(object.id()).unwrap();
    Ok(Value::Boolean(data.borrow_mut().remove(&key)))
}

/// WeakMap.prototype.getOrInsert (spec 26.3.3.4.1).
fn weak_map_get_or_insert(
    agent: &mut Agent,
    this: &Value,
    args: &[Value],
) -> Result<Value, JsError> {
    let object = weak_map_of(agent, this)?;
    let key = args.first().cloned().unwrap_or(Value::Undefined);
    if !can_be_held_weakly(agent, &key) {
        return Err(JsError::new(
            ErrorKind::TypeError,
            "Invalid value used as weak map key".into(),
        ));
    }
    preserve_weak_target(&key);
    let value = args.get(1).cloned().unwrap_or(Value::Undefined);
    let data = agent.weak_map_entries(object.id()).unwrap();
    let mut data = data.borrow_mut();
    match data.slot(&key) {
        Some(index) => Ok(data.entries[index]
            .as_ref()
            .map(|entry| entry.1)
            .unwrap_or(Value::Undefined)),
        None => {
            data.push_new(key, value);
            Ok(value)
        }
    }
}

/// WeakMap.prototype.getOrInsertComputed (spec 26.3.3.5.1).
fn weak_map_get_or_insert_computed(
    agent: &mut Agent,
    this: &Value,
    args: &[Value],
) -> Result<Value, JsError> {
    let object = weak_map_of(agent, this)?;
    let key = args.first().cloned().unwrap_or(Value::Undefined);
    if !can_be_held_weakly(agent, &key) {
        return Err(JsError::new(
            ErrorKind::TypeError,
            "Invalid value used as weak map key".into(),
        ));
    }
    preserve_weak_target(&key);
    let callback = args.get(1).cloned().unwrap_or(Value::Undefined);
    if !is_callable(&callback) {
        return Err(JsError::new(
            ErrorKind::TypeError,
            "getOrInsertComputed: callback is not a function".into(),
        ));
    }
    {
        let data = agent.weak_map_entries(object.id()).unwrap();
        let data = data.borrow();
        if let Some(index) = data.slot(&key) {
            let value = data.entries[index]
                .as_ref()
                .map(|entry| entry.1)
                .unwrap_or(Value::Undefined);
            return Ok(value);
        }
    }
    let value = crate::function::call_callback(
        agent,
        &callback,
        Value::Undefined,
        std::slice::from_ref(&key),
    )?;
    let data = agent.weak_map_entries(object.id()).unwrap();
    data.borrow_mut().set(key, value);
    Ok(value)
}

/// WeakSet.prototype.add (spec 26.4.3.1).
fn weak_set_add(agent: &mut Agent, this: &Value, args: &[Value]) -> Result<Value, JsError> {
    let object = weak_set_of(agent, this)?;
    let value = args.first().cloned().unwrap_or(Value::Undefined);
    if !can_be_held_weakly(agent, &value) {
        return Err(JsError::new(
            ErrorKind::TypeError,
            "Invalid value used in weak set".into(),
        ));
    }
    preserve_weak_target(&value);
    let data = agent.weak_set_entries(object.id()).unwrap();
    data.borrow_mut().add(value);
    Ok(*this)
}

/// WeakSet.prototype.has (spec 26.4.3.3).
fn weak_set_has(agent: &mut Agent, this: &Value, args: &[Value]) -> Result<Value, JsError> {
    let object = weak_set_of(agent, this)?;
    let value = args.first().cloned().unwrap_or(Value::Undefined);
    if !can_be_held_weakly(agent, &value) {
        return Ok(Value::Boolean(false));
    }
    let data = agent.weak_set_entries(object.id()).unwrap();
    Ok(Value::Boolean(data.borrow().contains(&value)))
}

/// WeakSet.prototype.delete (spec 26.4.3.2).
fn weak_set_delete(agent: &mut Agent, this: &Value, args: &[Value]) -> Result<Value, JsError> {
    let object = weak_set_of(agent, this)?;
    let value = args.first().cloned().unwrap_or(Value::Undefined);
    if !can_be_held_weakly(agent, &value) {
        return Ok(Value::Boolean(false));
    }
    let data = agent.weak_set_entries(object.id()).unwrap();
    Ok(Value::Boolean(data.borrow_mut().remove(&value)))
}

/// AddEntriesFromIterable (spec 24.1.1.1): iterate `[key, value]` pairs and
/// call the adder; any abrupt completion closes the iterator.
fn add_entries_from_iterable(
    agent: &mut Agent,
    target: &Value,
    iterable: &Value,
    adder: &Value,
) -> Result<Value, JsError> {
    let iterator = crate::expr::get_iterator(agent, iterable)?;
    // The target, the adder call's operands and the iterator record are Rust
    // locals across the per-entry user code (the entry's `0`/`1` getters and
    // the adder call), which allocates.
    let mut roots = crux::heap::RootScope::new();
    roots.root_value(*target);
    roots.root_value(*iterable);
    roots.root_value(*adder);
    roots.root(&iterator);
    loop {
        let next = match crate::expr::iterator_step(agent, &iterator)? {
            Some(value) => value,
            None => return Ok(*target),
        };
        roots.root_value(next);
        if !matches!(next.kind(), ValueKind::Object(_)) {
            let error = JsError::new(
                ErrorKind::TypeError,
                "Iterator value is not an object".into(),
            );
            let _ = crate::expr::iterator_close(agent, &iterator);
            return Err(error);
        }
        // IfAbruptCloseIterator around each step: Get("0"), Get("1"), and
        // the adder call all close the iterator on failure (spec 24.1.1.1).
        let key = match get(agent, &next, &JsString::from_utf8("0")) {
            Ok(key) => key,
            Err(error) => {
                let _ = crate::expr::iterator_close(agent, &iterator);
                return Err(error);
            }
        };
        roots.root_value(key);
        let value = match get(agent, &next, &JsString::from_utf8("1")) {
            Ok(value) => value,
            Err(error) => {
                let _ = crate::expr::iterator_close(agent, &iterator);
                return Err(error);
            }
        };
        roots.root_value(value);
        if let Err(error) = crate::function::call(agent, adder, *target, &[key, value]) {
            let _ = crate::expr::iterator_close(agent, &iterator);
            return Err(error);
        }
    }
}

/// GroupBy (spec 7.3.38): iterate `items` with GetIterator, call
/// `callback(value, k)` for each element, and group by the coerced key. The
/// callback and key-coercion completions close the iterator (IfAbruptCloseIterator);
/// a step-count overflow closes it with a TypeError. `coerce` maps a callback
/// result to the group key: ~property~ (ToPropertyKey) for Object.groupBy,
/// ~collection~ (CanonicalizeKeyedCollectionKey) for Map.groupBy.
pub(crate) fn group_by<F>(
    agent: &mut Agent,
    items: &Value,
    callback: &Value,
    coerce: F,
) -> Result<Vec<(Value, Vec<Value>)>, JsError>
where
    F: Fn(&mut Agent, Value) -> Result<Value, JsError>,
{
    require_object_coercible(items)?;
    if !is_callable(callback) {
        return Err(JsError::new(
            ErrorKind::TypeError,
            "groupBy: callback is not a function".into(),
        ));
    }
    let iterator = crate::expr::get_iterator(agent, items)?;
    // The group keys and element Values accumulate in a local Vec while the
    // next iterator step / callback call allocates.
    let mut roots = crux::heap::RootScope::new();
    let mut groups: Vec<(Value, Vec<Value>)> = Vec::new();
    let mut k = 0u64;
    loop {
        // spec step 6.a: a step-count overflow closes the iterator with a
        // TypeError.
        if k >= 9007199254740991 {
            let error = JsError::new(ErrorKind::TypeError, "Too many elements to group".into());
            let _ = crate::expr::iterator_close(agent, &iterator);
            return Err(error);
        }
        let next = match crate::expr::iterator_step(agent, &iterator)? {
            Some(value) => value,
            None => break,
        };
        let key = match crate::function::call_callback(
            agent,
            callback,
            Value::Undefined,
            &[next, Value::Number(k as f64)],
        ) {
            Ok(key) => key,
            Err(error) => {
                let _ = crate::expr::iterator_close(agent, &iterator);
                return Err(error);
            }
        };
        let key = match coerce(agent, key) {
            Ok(key) => key,
            Err(error) => {
                let _ = crate::expr::iterator_close(agent, &iterator);
                return Err(error);
            }
        };
        match groups
            .iter_mut()
            .find(|(existing, _)| same_value(existing, &key))
        {
            Some((_, elements)) => {
                roots.root_value(next);
                elements.push(next);
            }
            None => {
                roots.root_value(key);
                roots.root_value(next);
                groups.push((key, vec![next]));
            }
        }
        k += 1;
    }
    Ok(groups)
}

/// GroupBy (spec 7.3.38) with ~collection~ key coercion: `Map.groupBy`.
fn map_group_by(agent: &mut Agent, _this: &Value, args: &[Value]) -> Result<Value, JsError> {
    let items = args.first().cloned().unwrap_or(Value::Undefined);
    let callback = args.get(1).cloned().unwrap_or(Value::Undefined);
    let groups = group_by(agent, &items, &callback, |_agent, key| {
        Ok(canonicalize_key(key))
    })?;
    // The collected groups are a local Vec once `group_by` returns; root every
    // key and element across the map build below.
    let mut roots = crux::heap::RootScope::new();
    for (key, elements) in &groups {
        roots.root_value(*key);
        roots.root_slice(elements);
    }
    let proto = agent
        .current_realm()?
        .intrinsics
        .get(MAP_PROTO)
        .and_then(|value| as_object(&value))
        .ok_or_else(|| JsError::new(ErrorKind::TypeError, "%Map.prototype% missing".into()))?;
    let map = JsObject::ordinary_object_create(Some(proto));
    roots.root_box(map);
    let mut data = Vec::with_capacity(groups.len());
    for (key, elements) in groups {
        let array = crate::builtins::array::array_from_values(agent, &elements)?;
        roots.root_value(array);
        data.push(Some((key, array)));
    }
    agent.register_map(map.id(), crate::agent::MapCollection::from_entries(data));
    Ok(Value::Object(map))
}

/// The Map constructor (spec 24.1.1.1): NewTarget required; fill from the
/// iterable via the `set` adder.
fn map_construct(agent: &mut Agent, args: &[Value], new_target: &Value) -> Result<Value, JsError> {
    let proto = get_prototype_from_constructor(agent, new_target, MAP_PROTO)?;
    let map = JsObject::ordinary_object_create(Some(proto));
    // The collection is a side table keyed by id that does not trace the
    // object, and building entries from the iterable runs user code: root it
    // for the constructor.
    let mut roots = crux::heap::RootScope::new();
    roots.root_box(map);
    agent.register_map(map.id(), crate::agent::MapCollection::default());
    let map_value = Value::Object(map);
    let iterable = args.first().cloned().unwrap_or(Value::Undefined);
    if matches!(iterable.kind(), ValueKind::Undefined | ValueKind::Null) {
        return Ok(map_value);
    }
    let adder = get(agent, &map_value, &JsString::from_utf8("set"))?;
    if !is_callable(&adder) {
        return Err(JsError::new(
            ErrorKind::TypeError,
            "Map constructor: set is not a function".into(),
        ));
    }
    add_entries_from_iterable(agent, &map_value, &iterable, &adder)
}

/// The Set constructor (spec 24.2.1.1): fill from the iterable via `add`.
fn set_construct(agent: &mut Agent, args: &[Value], new_target: &Value) -> Result<Value, JsError> {
    let proto = get_prototype_from_constructor(agent, new_target, SET_PROTO)?;
    let set = JsObject::ordinary_object_create(Some(proto));
    // The collection is a side table keyed by id that does not trace the
    // object, and building entries from the iterable runs user code: root it
    // for the constructor.
    let mut roots = crux::heap::RootScope::new();
    roots.root_box(set);
    agent.register_set(set.id(), crate::agent::SetCollection::default());
    let set_value = Value::Object(set);
    let iterable = args.first().cloned().unwrap_or(Value::Undefined);
    if matches!(iterable.kind(), ValueKind::Undefined | ValueKind::Null) {
        return Ok(set_value);
    }
    let adder = get(agent, &set_value, &JsString::from_utf8("add"))?;
    if !is_callable(&adder) {
        return Err(JsError::new(
            ErrorKind::TypeError,
            "Set constructor: add is not a function".into(),
        ));
    }
    let iterator = crate::expr::get_iterator(agent, &iterable)?;
    roots.root(&iterator);
    roots.root_value(adder);
    loop {
        let next = match crate::expr::iterator_step(agent, &iterator)? {
            Some(value) => value,
            None => return Ok(set_value),
        };
        roots.root_value(next);
        if let Err(error) = crate::function::call(agent, &adder, set_value, &[next]) {
            let _ = crate::expr::iterator_close(agent, &iterator);
            return Err(error);
        }
    }
}

/// The WeakMap constructor (spec 26.3.1.1).
fn weak_map_construct(
    agent: &mut Agent,
    args: &[Value],
    new_target: &Value,
) -> Result<Value, JsError> {
    let proto = get_prototype_from_constructor(agent, new_target, WEAK_MAP_PROTO)?;
    let map = JsObject::ordinary_object_create(Some(proto));
    // The weak-map record is keyed by the object's id but does not trace the
    // object, and `register_weak_map` allocates: root it across the insert.
    let mut roots = crux::heap::RootScope::new();
    roots.root_box(map);
    agent.register_weak_map(map.id(), crate::agent::MapCollection::default());
    let map_value = Value::Object(map);
    let iterable = args.first().cloned().unwrap_or(Value::Undefined);
    if matches!(iterable.kind(), ValueKind::Undefined | ValueKind::Null) {
        return Ok(map_value);
    }
    let adder = get(agent, &map_value, &JsString::from_utf8("set"))?;
    if !is_callable(&adder) {
        return Err(JsError::new(
            ErrorKind::TypeError,
            "WeakMap constructor: set is not a function".into(),
        ));
    }
    add_entries_from_iterable(agent, &map_value, &iterable, &adder)
}

/// The WeakSet constructor (spec 26.4.1.1).
fn weak_set_construct(
    agent: &mut Agent,
    args: &[Value],
    new_target: &Value,
) -> Result<Value, JsError> {
    let proto = get_prototype_from_constructor(agent, new_target, WEAK_SET_PROTO)?;
    let set = JsObject::ordinary_object_create(Some(proto));
    // The weak-set record is keyed by the object's id but does not trace the
    // object, and `register_weak_set` allocates: root it across the insert.
    let mut roots = crux::heap::RootScope::new();
    roots.root_box(set);
    agent.register_weak_set(set.id(), crate::agent::SetCollection::default());
    let set_value = Value::Object(set);
    let iterable = args.first().cloned().unwrap_or(Value::Undefined);
    if matches!(iterable.kind(), ValueKind::Undefined | ValueKind::Null) {
        return Ok(set_value);
    }
    let adder = get(agent, &set_value, &JsString::from_utf8("add"))?;
    if !is_callable(&adder) {
        return Err(JsError::new(
            ErrorKind::TypeError,
            "WeakSet constructor: add is not a function".into(),
        ));
    }
    let iterator = crate::expr::get_iterator(agent, &iterable)?;
    roots.root(&iterator);
    roots.root_value(adder);
    loop {
        let next = match crate::expr::iterator_step(agent, &iterator)? {
            Some(value) => value,
            None => return Ok(set_value),
        };
        roots.root_value(next);
        if let Err(error) = crate::function::call(agent, &adder, set_value, &[next]) {
            let _ = crate::expr::iterator_close(agent, &iterator);
            return Err(error);
        }
    }
}

/// Install the Map/Set/WeakMap/WeakSet intrinsics and global bindings during
/// SetDefaultGlobalBindings (spec 24.1, 24.2, 26.3, 26.4).
pub fn install(realm: &Handle<Realm>) -> Result<(), JsError> {
    let mut roots = crux::heap::RootScope::new();
    let object_proto = realm
        .intrinsics
        .get("%Object.prototype%")
        .and_then(|value| as_object(&value));
    let function_proto = realm
        .intrinsics
        .get("%Function.prototype%")
        .and_then(|value| match value.kind() {
            ValueKind::Function(function) => function.object.handle(),
            _ => None,
        });

    // ---- Map ----
    let map_proto = JsObject::ordinary_object_create(object_proto);
    roots.root_box(map_proto);
    let map_proto_value = Value::Object(map_proto);
    let map_ctor = Function::create_builtin(
        Some(JsString::from_utf8("Map")),
        0,
        Box::new(placeholder("Map")),
        Some(Box::new(placeholder("Map"))),
        None,
    )?;
    roots.root_box(map_ctor);
    let map_ctor_value = Value::Function(map_ctor);
    realm.intrinsics.define(MAP, map_ctor_value);
    realm.intrinsics.define(MAP_PROTO, map_proto_value);
    map_ctor.define_property(
        &JsString::from_utf8("prototype"),
        &PropertyDescriptor {
            value: Some(map_proto_value),
            writable: Some(false),
            get: None,
            set: None,
            enumerable: Some(false),
            configurable: Some(false),
        },
    )?;
    map_proto.define_property(
        &JsString::from_utf8("constructor"),
        &PropertyDescriptor {
            value: Some(map_ctor_value),
            writable: Some(true),
            get: None,
            set: None,
            enumerable: Some(false),
            configurable: Some(true),
        },
    )?;

    // Map statics: groupBy + @@species.
    let group_by = Function::create_builtin(
        Some(JsString::from_utf8("groupBy")),
        2,
        Box::new(placeholder("groupBy")),
        None,
        None,
    )?;
    roots.root_box(group_by);
    realm
        .intrinsics
        .define(MAP_GROUP_BY, Value::Function(group_by));
    map_ctor.define_property(
        &JsString::from_utf8("groupBy"),
        &PropertyDescriptor {
            value: Some(Value::Function(group_by)),
            writable: Some(true),
            get: None,
            set: None,
            enumerable: Some(false),
            configurable: Some(true),
        },
    )?;
    let map_species = Function::create_builtin(
        Some(JsString::from_utf8("get [Symbol.species]")),
        0,
        Box::new(placeholder("species")),
        None,
        None,
    )?;
    roots.root_box(map_species);
    realm
        .intrinsics
        .define(MAP_SPECIES, Value::Function(map_species));
    map_ctor.define_property_key(
        &PropertyKey::Symbol(crux::symbol::well_known("species")),
        &PropertyDescriptor {
            value: None,
            writable: None,
            get: Some(Value::Function(map_species)),
            set: Some(Value::Undefined),
            enumerable: Some(false),
            configurable: Some(true),
        },
    )?;

    // Map prototype methods.
    let map_methods: [(&str, &str, u64); 13] = [
        ("clear", MAP_CLEAR, 0),
        ("delete", MAP_DELETE, 1),
        ("entries", MAP_ENTRIES, 0),
        ("forEach", MAP_FOR_EACH, 1),
        ("get", MAP_GET, 1),
        ("getOrInsert", MAP_GET_OR_INSERT, 2),
        ("getOrInsertComputed", MAP_GET_OR_INSERT_COMPUTED, 2),
        ("has", MAP_HAS, 1),
        ("keys", MAP_KEYS, 0),
        ("set", MAP_SET, 2),
        ("values", MAP_VALUES, 0),
        ("[Symbol.iterator]", MAP_ENTRIES, 0),
        ("[Symbol.toStringTag]", MAP_PROTO, 0),
    ];
    let mut entries_func = None;
    for (name, intrinsic, length) in map_methods {
        let is_tag = name == "[Symbol.toStringTag]";
        let is_iterator = name == "[Symbol.iterator]";
        if is_tag {
            map_proto.define_property_key(
                &PropertyKey::Symbol(crux::symbol::well_known("toStringTag")),
                &PropertyDescriptor {
                    value: Some(str("Map")),
                    writable: Some(false),
                    get: None,
                    set: None,
                    enumerable: Some(false),
                    configurable: Some(true),
                },
            )?;
            continue;
        }
        // @@iterator is %Map.prototype.entries%: the same function value.
        if is_iterator && let Some(entries) = entries_func {
            map_proto.define_property_key(
                &PropertyKey::Symbol(crux::symbol::well_known("iterator")),
                &PropertyDescriptor {
                    value: Some(entries),
                    writable: Some(true),
                    get: None,
                    set: None,
                    enumerable: Some(false),
                    configurable: Some(true),
                },
            )?;
            continue;
        }
        let func = Function::create_builtin(
            Some(JsString::from_utf8(name.trim_matches(['[', ']']))),
            length,
            Box::new(placeholder(intrinsic)),
            None,
            None,
        )?;
        roots.root_box(func);
        realm.intrinsics.define(intrinsic, Value::Function(func));
        if name == "entries" {
            entries_func = Some(Value::Function(func));
        }
        map_proto.define_property(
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
    // The size accessor.
    let size_getter = Function::create_builtin(
        Some(JsString::from_utf8("get size")),
        0,
        Box::new(placeholder("size")),
        None,
        None,
    )?;
    roots.root_box(size_getter);
    realm
        .intrinsics
        .define(MAP_SIZE, Value::Function(size_getter));
    map_proto.define_property(
        &JsString::from_utf8("size"),
        &PropertyDescriptor {
            value: None,
            writable: None,
            get: Some(Value::Function(size_getter)),
            set: Some(Value::Undefined),
            enumerable: Some(false),
            configurable: Some(true),
        },
    )?;

    // %MapIteratorPrototype%.
    let map_iterator_proto = JsObject::ordinary_object_create(object_proto);
    roots.root_box(map_iterator_proto);
    let map_iterator_proto_value = Value::Object(map_iterator_proto);
    realm
        .intrinsics
        .define(MAP_ITERATOR, map_iterator_proto_value);
    let map_next = Function::create_builtin(
        Some(JsString::from_utf8("next")),
        0,
        Box::new(placeholder("next")),
        None,
        None,
    )?;
    roots.root_box(map_next);
    realm
        .intrinsics
        .define(MAP_ITERATOR_NEXT, Value::Function(map_next));
    map_iterator_proto.define_property(
        &JsString::from_utf8("next"),
        &PropertyDescriptor {
            value: Some(Value::Function(map_next)),
            writable: Some(true),
            get: None,
            set: None,
            enumerable: Some(false),
            configurable: Some(true),
        },
    )?;
    // %Iterator.prototype% (Phase 15) provides @@iterator = a function
    // returning `this`; until then, define it directly so `for..of` and
    // spread work over Map iterators.
    let map_self = Function::create_builtin(
        Some(JsString::from_utf8("[Symbol.iterator]")),
        0,
        Box::new(|_, this, _| Ok(*this)),
        None,
        function_proto,
    )?;
    roots.root_box(map_self);
    map_iterator_proto.define_property_key(
        &PropertyKey::Symbol(crux::symbol::well_known("iterator")),
        &PropertyDescriptor {
            value: Some(Value::Function(map_self)),
            writable: Some(true),
            get: None,
            set: None,
            enumerable: Some(false),
            configurable: Some(true),
        },
    )?;
    map_iterator_proto.define_property_key(
        &PropertyKey::Symbol(crux::symbol::well_known("toStringTag")),
        &PropertyDescriptor {
            value: Some(str("Map Iterator")),
            writable: Some(false),
            get: None,
            set: None,
            enumerable: Some(false),
            configurable: Some(true),
        },
    )?;

    // ---- Set ----
    let set_proto = JsObject::ordinary_object_create(object_proto);
    roots.root_box(set_proto);
    let set_proto_value = Value::Object(set_proto);
    let set_ctor = Function::create_builtin(
        Some(JsString::from_utf8("Set")),
        0,
        Box::new(placeholder("Set")),
        Some(Box::new(placeholder("Set"))),
        None,
    )?;
    roots.root_box(set_ctor);
    let set_ctor_value = Value::Function(set_ctor);
    realm.intrinsics.define(SET, set_ctor_value);
    realm.intrinsics.define(SET_PROTO, set_proto_value);
    set_ctor.define_property(
        &JsString::from_utf8("prototype"),
        &PropertyDescriptor {
            value: Some(set_proto_value),
            writable: Some(false),
            get: None,
            set: None,
            enumerable: Some(false),
            configurable: Some(false),
        },
    )?;
    set_proto.define_property(
        &JsString::from_utf8("constructor"),
        &PropertyDescriptor {
            value: Some(set_ctor_value),
            writable: Some(true),
            get: None,
            set: None,
            enumerable: Some(false),
            configurable: Some(true),
        },
    )?;
    let set_species = Function::create_builtin(
        Some(JsString::from_utf8("get [Symbol.species]")),
        0,
        Box::new(placeholder("species")),
        None,
        None,
    )?;
    roots.root_box(set_species);
    realm
        .intrinsics
        .define(SET_SPECIES, Value::Function(set_species));
    set_ctor.define_property_key(
        &PropertyKey::Symbol(crux::symbol::well_known("species")),
        &PropertyDescriptor {
            value: None,
            writable: None,
            get: Some(Value::Function(set_species)),
            set: Some(Value::Undefined),
            enumerable: Some(false),
            configurable: Some(true),
        },
    )?;

    let set_methods: [(&str, &str, u64); 15] = [
        ("add", SET_ADD, 1),
        ("clear", SET_CLEAR, 0),
        ("delete", SET_DELETE, 1),
        ("difference", SET_DIFFERENCE, 1),
        ("entries", SET_ENTRIES, 0),
        ("forEach", SET_FOR_EACH, 1),
        ("has", SET_HAS, 1),
        ("intersection", SET_INTERSECTION, 1),
        ("isDisjointFrom", SET_IS_DISJOINT_FROM, 1),
        ("isSubsetOf", SET_IS_SUBSET_OF, 1),
        ("isSupersetOf", SET_IS_SUPERSET_OF, 1),
        ("symmetricDifference", SET_SYMMETRIC_DIFFERENCE, 1),
        ("union", SET_UNION, 1),
        ("values", SET_VALUES, 0),
        ("[Symbol.iterator]", SET_VALUES, 0),
    ];
    let mut values_func_opt = None;
    for (name, intrinsic, length) in set_methods {
        let is_iterator = name == "[Symbol.iterator]";
        // @@iterator is %Set.prototype.values%: the same function value.
        if is_iterator && let Some(values) = values_func_opt {
            set_proto.define_property_key(
                &PropertyKey::Symbol(crux::symbol::well_known("iterator")),
                &PropertyDescriptor {
                    value: Some(values),
                    writable: Some(true),
                    get: None,
                    set: None,
                    enumerable: Some(false),
                    configurable: Some(true),
                },
            )?;
            continue;
        }
        let func = Function::create_builtin(
            Some(JsString::from_utf8(name.trim_matches(['[', ']']))),
            length,
            Box::new(placeholder(intrinsic)),
            None,
            None,
        )?;
        roots.root_box(func);
        realm.intrinsics.define(intrinsic, Value::Function(func));
        if name == "values" {
            values_func_opt = Some(Value::Function(func));
        }
        set_proto.define_property(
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
    // `keys` aliases `values`; @@toStringTag.
    let values_func = realm.intrinsics.get(SET_VALUES).ok_or_else(|| {
        JsError::new(
            ErrorKind::TypeError,
            "%Set.prototype.values% missing".into(),
        )
    })?;
    realm.intrinsics.define("%Set.prototype.keys%", values_func);
    set_proto.define_property(
        &JsString::from_utf8("keys"),
        &PropertyDescriptor {
            value: Some(values_func),
            writable: Some(true),
            get: None,
            set: None,
            enumerable: Some(false),
            configurable: Some(true),
        },
    )?;
    set_proto.define_property_key(
        &PropertyKey::Symbol(crux::symbol::well_known("toStringTag")),
        &PropertyDescriptor {
            value: Some(str("Set")),
            writable: Some(false),
            get: None,
            set: None,
            enumerable: Some(false),
            configurable: Some(true),
        },
    )?;
    let set_size_getter = Function::create_builtin(
        Some(JsString::from_utf8("get size")),
        0,
        Box::new(placeholder("size")),
        None,
        None,
    )?;
    roots.root_box(set_size_getter);
    realm
        .intrinsics
        .define(SET_SIZE, Value::Function(set_size_getter));
    set_proto.define_property(
        &JsString::from_utf8("size"),
        &PropertyDescriptor {
            value: None,
            writable: None,
            get: Some(Value::Function(set_size_getter)),
            set: Some(Value::Undefined),
            enumerable: Some(false),
            configurable: Some(true),
        },
    )?;

    // %SetIteratorPrototype%.
    let set_iterator_proto = JsObject::ordinary_object_create(object_proto);
    roots.root_box(set_iterator_proto);
    let set_iterator_proto_value = Value::Object(set_iterator_proto);
    realm
        .intrinsics
        .define(SET_ITERATOR, set_iterator_proto_value);
    let set_next = Function::create_builtin(
        Some(JsString::from_utf8("next")),
        0,
        Box::new(placeholder("next")),
        None,
        None,
    )?;
    roots.root_box(set_next);
    realm
        .intrinsics
        .define(SET_ITERATOR_NEXT, Value::Function(set_next));
    set_iterator_proto.define_property(
        &JsString::from_utf8("next"),
        &PropertyDescriptor {
            value: Some(Value::Function(set_next)),
            writable: Some(true),
            get: None,
            set: None,
            enumerable: Some(false),
            configurable: Some(true),
        },
    )?;
    let set_self = Function::create_builtin(
        Some(JsString::from_utf8("[Symbol.iterator]")),
        0,
        Box::new(|_, this, _| Ok(*this)),
        None,
        function_proto,
    )?;
    roots.root_box(set_self);
    set_iterator_proto.define_property_key(
        &PropertyKey::Symbol(crux::symbol::well_known("iterator")),
        &PropertyDescriptor {
            value: Some(Value::Function(set_self)),
            writable: Some(true),
            get: None,
            set: None,
            enumerable: Some(false),
            configurable: Some(true),
        },
    )?;
    set_iterator_proto.define_property_key(
        &PropertyKey::Symbol(crux::symbol::well_known("toStringTag")),
        &PropertyDescriptor {
            value: Some(str("Set Iterator")),
            writable: Some(false),
            get: None,
            set: None,
            enumerable: Some(false),
            configurable: Some(true),
        },
    )?;

    // ---- WeakMap ----
    let weak_map_proto = JsObject::ordinary_object_create(object_proto);
    roots.root_box(weak_map_proto);
    let weak_map_proto_value = Value::Object(weak_map_proto);
    let weak_map_ctor = Function::create_builtin(
        Some(JsString::from_utf8("WeakMap")),
        0,
        Box::new(placeholder("WeakMap")),
        Some(Box::new(placeholder("WeakMap"))),
        None,
    )?;
    roots.root_box(weak_map_ctor);
    let weak_map_ctor_value = Value::Function(weak_map_ctor);
    realm.intrinsics.define(WEAK_MAP, weak_map_ctor_value);
    realm
        .intrinsics
        .define(WEAK_MAP_PROTO, weak_map_proto_value);
    weak_map_ctor.define_property(
        &JsString::from_utf8("prototype"),
        &PropertyDescriptor {
            value: Some(weak_map_proto_value),
            writable: Some(false),
            get: None,
            set: None,
            enumerable: Some(false),
            configurable: Some(false),
        },
    )?;
    weak_map_proto.define_property(
        &JsString::from_utf8("constructor"),
        &PropertyDescriptor {
            value: Some(weak_map_ctor_value),
            writable: Some(true),
            get: None,
            set: None,
            enumerable: Some(false),
            configurable: Some(true),
        },
    )?;
    let weak_map_methods: [(&str, &str, u64); 6] = [
        ("delete", WEAK_MAP_DELETE, 1),
        ("get", WEAK_MAP_GET, 1),
        ("getOrInsert", WEAK_MAP_GET_OR_INSERT, 2),
        ("getOrInsertComputed", WEAK_MAP_GET_OR_INSERT_COMPUTED, 2),
        ("has", WEAK_MAP_HAS, 1),
        ("set", WEAK_MAP_SET, 2),
    ];
    for (name, intrinsic, length) in weak_map_methods {
        let func = Function::create_builtin(
            Some(JsString::from_utf8(name)),
            length,
            Box::new(placeholder(intrinsic)),
            None,
            None,
        )?;
        roots.root_box(func);
        realm.intrinsics.define(intrinsic, Value::Function(func));
        weak_map_proto.define_property(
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
    weak_map_proto.define_property_key(
        &PropertyKey::Symbol(crux::symbol::well_known("toStringTag")),
        &PropertyDescriptor {
            value: Some(str("WeakMap")),
            writable: Some(false),
            get: None,
            set: None,
            enumerable: Some(false),
            configurable: Some(true),
        },
    )?;

    // ---- WeakSet ----
    let weak_set_proto = JsObject::ordinary_object_create(object_proto);
    roots.root_box(weak_set_proto);
    let weak_set_proto_value = Value::Object(weak_set_proto);
    let weak_set_ctor = Function::create_builtin(
        Some(JsString::from_utf8("WeakSet")),
        0,
        Box::new(placeholder("WeakSet")),
        Some(Box::new(placeholder("WeakSet"))),
        None,
    )?;
    roots.root_box(weak_set_ctor);
    let weak_set_ctor_value = Value::Function(weak_set_ctor);
    realm.intrinsics.define(WEAK_SET, weak_set_ctor_value);
    realm
        .intrinsics
        .define(WEAK_SET_PROTO, weak_set_proto_value);
    weak_set_ctor.define_property(
        &JsString::from_utf8("prototype"),
        &PropertyDescriptor {
            value: Some(weak_set_proto_value),
            writable: Some(false),
            get: None,
            set: None,
            enumerable: Some(false),
            configurable: Some(false),
        },
    )?;
    weak_set_proto.define_property(
        &JsString::from_utf8("constructor"),
        &PropertyDescriptor {
            value: Some(weak_set_ctor_value),
            writable: Some(true),
            get: None,
            set: None,
            enumerable: Some(false),
            configurable: Some(true),
        },
    )?;
    let weak_set_methods: [(&str, &str, u64); 3] = [
        ("add", WEAK_SET_ADD, 1),
        ("delete", WEAK_SET_DELETE, 1),
        ("has", WEAK_SET_HAS, 1),
    ];
    for (name, intrinsic, length) in weak_set_methods {
        let func = Function::create_builtin(
            Some(JsString::from_utf8(name)),
            length,
            Box::new(placeholder(intrinsic)),
            None,
            None,
        )?;
        roots.root_box(func);
        realm.intrinsics.define(intrinsic, Value::Function(func));
        weak_set_proto.define_property(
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
    weak_set_proto.define_property_key(
        &PropertyKey::Symbol(crux::symbol::well_known("toStringTag")),
        &PropertyDescriptor {
            value: Some(str("WeakSet")),
            writable: Some(false),
            get: None,
            set: None,
            enumerable: Some(false),
            configurable: Some(true),
        },
    )?;

    // Global bindings.
    for (name, value) in [
        ("Map", map_ctor_value),
        ("Set", set_ctor_value),
        ("WeakMap", weak_map_ctor_value),
        ("WeakSet", weak_set_ctor_value),
    ] {
        realm.global_object.define_property_or_throw(
            &JsString::from_utf8(name),
            &PropertyDescriptor {
                value: Some(value),
                writable: Some(true),
                get: None,
                set: None,
                enumerable: Some(false),
                configurable: Some(true),
            },
        )?;
    }
    Ok(())
}

/// The O(1) dispatch table for the Map/Set/WeakMap/WeakSet members that need
/// the agent: `Intrinsics::define` registers each builtin function's id
/// against its native handler so a warm call dispatches by function id
/// instead of scanning this module's ~55-intrinsic identity chain
/// (`dispatch_call` below — every arm allocates a JsString and hash-looks-up
/// the intrinsic). The measured removal: Map.get ~2.9 -> ~1.9µs/call and
/// Set.has ~5.5 -> ~5.2µs/call were the index landing's residual (perf.md,
/// 2026-09-04); the chain cost is the rest. See the String `handler_for`
/// note (4.2) for the shared pattern. Every arm here is the named
/// `(agent, this, args)` handler the chain already calls; the four
/// constructors register their call-without-new TypeError (their construct
/// path keeps `dispatch_construct` — `new` cannot be a warm call-by-id
/// dispatch).
pub(crate) fn handler_for(name: &str) -> Option<crate::function::BuiltinHandler> {
    match name {
        MAP => Some(|_, _, _| {
            Err(JsError::new(
                ErrorKind::TypeError,
                "Map constructor cannot be called without 'new'".into(),
            ))
        }),
        SET => Some(|_, _, _| {
            Err(JsError::new(
                ErrorKind::TypeError,
                "Set constructor cannot be called without 'new'".into(),
            ))
        }),
        WEAK_MAP => Some(|_, _, _| {
            Err(JsError::new(
                ErrorKind::TypeError,
                "WeakMap constructor cannot be called without 'new'".into(),
            ))
        }),
        WEAK_SET => Some(|_, _, _| {
            Err(JsError::new(
                ErrorKind::TypeError,
                "WeakSet constructor cannot be called without 'new'".into(),
            ))
        }),
        MAP_GROUP_BY => Some(map_group_by),
        MAP_CLEAR => Some(map_clear),
        MAP_DELETE => Some(map_delete),
        MAP_ENTRIES => Some(map_entries),
        MAP_FOR_EACH => Some(map_for_each),
        MAP_GET => Some(map_get),
        MAP_GET_OR_INSERT => Some(map_get_or_insert),
        MAP_GET_OR_INSERT_COMPUTED => Some(map_get_or_insert_computed),
        MAP_HAS => Some(map_has),
        MAP_KEYS => Some(map_keys),
        MAP_SET => Some(map_set),
        MAP_VALUES => Some(map_values),
        MAP_SIZE => Some(map_size),
        MAP_SPECIES => Some(species_getter),
        MAP_ITERATOR_NEXT => Some(map_iterator_next),
        SET_ADD => Some(set_add),
        SET_CLEAR => Some(set_clear),
        SET_DELETE => Some(set_delete),
        SET_DIFFERENCE => Some(set_difference),
        SET_ENTRIES => Some(set_entries),
        SET_FOR_EACH => Some(set_for_each),
        SET_HAS => Some(set_has),
        SET_INTERSECTION => Some(set_intersection),
        SET_IS_DISJOINT_FROM => Some(set_is_disjoint_from),
        SET_IS_SUBSET_OF => Some(set_is_subset_of),
        SET_IS_SUPERSET_OF => Some(set_is_superset_of),
        SET_SYMMETRIC_DIFFERENCE => Some(set_symmetric_difference),
        SET_UNION => Some(set_union),
        SET_VALUES => Some(set_values),
        SET_SIZE => Some(set_size),
        SET_SPECIES => Some(species_getter),
        SET_ITERATOR_NEXT => Some(set_iterator_next),
        WEAK_MAP_DELETE => Some(weak_map_delete),
        WEAK_MAP_GET => Some(weak_map_get),
        WEAK_MAP_GET_OR_INSERT => Some(weak_map_get_or_insert),
        WEAK_MAP_GET_OR_INSERT_COMPUTED => Some(weak_map_get_or_insert_computed),
        WEAK_MAP_HAS => Some(weak_map_has),
        WEAK_MAP_SET => Some(weak_map_set),
        WEAK_SET_ADD => Some(weak_set_add),
        WEAK_SET_DELETE => Some(weak_set_delete),
        WEAK_SET_HAS => Some(weak_set_has),
        _ => None,
    }
}

/// The registered construct handler for the module's constructible
/// intrinsics (the construct-side mirror of `handler_for`): the keyed
/// collections' `new` dispatches O(1) from the construct fast path.
pub(crate) fn construct_handler_for(name: &str) -> Option<crate::function::BuiltinCtor> {
    match name {
        MAP => Some(|agent, _callee, args, new_target| map_construct(agent, args, new_target)),
        SET => Some(|agent, _callee, args, new_target| set_construct(agent, args, new_target)),
        WEAK_MAP => {
            Some(|agent, _callee, args, new_target| weak_map_construct(agent, args, new_target))
        }
        WEAK_SET => {
            Some(|agent, _callee, args, new_target| weak_set_construct(agent, args, new_target))
        }
        _ => None,
    }
}

/// Dispatch by intrinsic identity from `runtime::function::call`.
pub fn dispatch_call(
    agent: &mut Agent,
    callee: &Value,
    this: &Value,
    args: &[Value],
) -> Option<Result<Value, JsError>> {
    let realm = agent.current_realm().ok()?;
    let intrinsics = &realm.intrinsics;
    if intrinsics.get(MAP).as_ref() == Some(callee) {
        return Some(Err(JsError::new(
            ErrorKind::TypeError,
            "Map constructor cannot be called without 'new'".into(),
        )));
    }
    if intrinsics.get(SET).as_ref() == Some(callee) {
        return Some(Err(JsError::new(
            ErrorKind::TypeError,
            "Set constructor cannot be called without 'new'".into(),
        )));
    }
    if intrinsics.get(WEAK_MAP).as_ref() == Some(callee) {
        return Some(Err(JsError::new(
            ErrorKind::TypeError,
            "WeakMap constructor cannot be called without 'new'".into(),
        )));
    }
    if intrinsics.get(WEAK_SET).as_ref() == Some(callee) {
        return Some(Err(JsError::new(
            ErrorKind::TypeError,
            "WeakSet constructor cannot be called without 'new'".into(),
        )));
    }
    if intrinsics.get(MAP_GROUP_BY).as_ref() == Some(callee) {
        return Some(map_group_by(agent, this, args));
    }
    if intrinsics.get(MAP_CLEAR).as_ref() == Some(callee) {
        return Some(map_clear(agent, this, args));
    }
    if intrinsics.get(MAP_DELETE).as_ref() == Some(callee) {
        return Some(map_delete(agent, this, args));
    }
    if intrinsics.get(MAP_ENTRIES).as_ref() == Some(callee) {
        return Some(map_entries(agent, this, args));
    }
    if intrinsics.get(MAP_FOR_EACH).as_ref() == Some(callee) {
        return Some(map_for_each(agent, this, args));
    }
    if intrinsics.get(MAP_GET).as_ref() == Some(callee) {
        return Some(map_get(agent, this, args));
    }
    if intrinsics.get(MAP_GET_OR_INSERT).as_ref() == Some(callee) {
        return Some(map_get_or_insert(agent, this, args));
    }
    if intrinsics.get(MAP_GET_OR_INSERT_COMPUTED).as_ref() == Some(callee) {
        return Some(map_get_or_insert_computed(agent, this, args));
    }
    if intrinsics.get(MAP_HAS).as_ref() == Some(callee) {
        return Some(map_has(agent, this, args));
    }
    if intrinsics.get(MAP_KEYS).as_ref() == Some(callee) {
        return Some(map_keys(agent, this, args));
    }
    if intrinsics.get(MAP_SET).as_ref() == Some(callee) {
        return Some(map_set(agent, this, args));
    }
    if intrinsics.get(MAP_VALUES).as_ref() == Some(callee) {
        return Some(map_values(agent, this, args));
    }
    if intrinsics.get(MAP_SIZE).as_ref() == Some(callee) {
        return Some(map_size(agent, this, args));
    }
    if intrinsics.get(MAP_SPECIES).as_ref() == Some(callee) {
        return Some(species_getter(agent, this, args));
    }
    if intrinsics.get(MAP_ITERATOR_NEXT).as_ref() == Some(callee) {
        return Some(map_iterator_next(agent, this, args));
    }
    if intrinsics.get(SET_ADD).as_ref() == Some(callee) {
        return Some(set_add(agent, this, args));
    }
    if intrinsics.get(SET_CLEAR).as_ref() == Some(callee) {
        return Some(set_clear(agent, this, args));
    }
    if intrinsics.get(SET_DELETE).as_ref() == Some(callee) {
        return Some(set_delete(agent, this, args));
    }
    if intrinsics.get(SET_DIFFERENCE).as_ref() == Some(callee) {
        return Some(set_difference(agent, this, args));
    }
    if intrinsics.get(SET_ENTRIES).as_ref() == Some(callee) {
        return Some(set_entries(agent, this, args));
    }
    if intrinsics.get(SET_FOR_EACH).as_ref() == Some(callee) {
        return Some(set_for_each(agent, this, args));
    }
    if intrinsics.get(SET_HAS).as_ref() == Some(callee) {
        return Some(set_has(agent, this, args));
    }
    if intrinsics.get(SET_INTERSECTION).as_ref() == Some(callee) {
        return Some(set_intersection(agent, this, args));
    }
    if intrinsics.get(SET_IS_DISJOINT_FROM).as_ref() == Some(callee) {
        return Some(set_is_disjoint_from(agent, this, args));
    }
    if intrinsics.get(SET_IS_SUBSET_OF).as_ref() == Some(callee) {
        return Some(set_is_subset_of(agent, this, args));
    }
    if intrinsics.get(SET_IS_SUPERSET_OF).as_ref() == Some(callee) {
        return Some(set_is_superset_of(agent, this, args));
    }
    if intrinsics.get(SET_SYMMETRIC_DIFFERENCE).as_ref() == Some(callee) {
        return Some(set_symmetric_difference(agent, this, args));
    }
    if intrinsics.get(SET_UNION).as_ref() == Some(callee) {
        return Some(set_union(agent, this, args));
    }
    if intrinsics.get(SET_VALUES).as_ref() == Some(callee) {
        return Some(set_values(agent, this, args));
    }
    if intrinsics.get(SET_SIZE).as_ref() == Some(callee) {
        return Some(set_size(agent, this, args));
    }
    if intrinsics.get(SET_SPECIES).as_ref() == Some(callee) {
        return Some(species_getter(agent, this, args));
    }
    if intrinsics.get(SET_ITERATOR_NEXT).as_ref() == Some(callee) {
        return Some(set_iterator_next(agent, this, args));
    }
    if intrinsics.get(WEAK_MAP_DELETE).as_ref() == Some(callee) {
        return Some(weak_map_delete(agent, this, args));
    }
    if intrinsics.get(WEAK_MAP_GET).as_ref() == Some(callee) {
        return Some(weak_map_get(agent, this, args));
    }
    if intrinsics.get(WEAK_MAP_GET_OR_INSERT).as_ref() == Some(callee) {
        return Some(weak_map_get_or_insert(agent, this, args));
    }
    if intrinsics.get(WEAK_MAP_GET_OR_INSERT_COMPUTED).as_ref() == Some(callee) {
        return Some(weak_map_get_or_insert_computed(agent, this, args));
    }
    if intrinsics.get(WEAK_MAP_HAS).as_ref() == Some(callee) {
        return Some(weak_map_has(agent, this, args));
    }
    if intrinsics.get(WEAK_MAP_SET).as_ref() == Some(callee) {
        return Some(weak_map_set(agent, this, args));
    }
    if intrinsics.get(WEAK_SET_ADD).as_ref() == Some(callee) {
        return Some(weak_set_add(agent, this, args));
    }
    if intrinsics.get(WEAK_SET_DELETE).as_ref() == Some(callee) {
        return Some(weak_set_delete(agent, this, args));
    }
    if intrinsics.get(WEAK_SET_HAS).as_ref() == Some(callee) {
        return Some(weak_set_has(agent, this, args));
    }
    None
}

/// Dispatch by intrinsic identity from `runtime::function::construct`.
pub fn dispatch_construct(
    agent: &mut Agent,
    callee: &Value,
    args: &[Value],
    new_target: &Value,
) -> Option<Result<Value, JsError>> {
    let realm = agent.current_realm().ok()?;
    let intrinsics = &realm.intrinsics;
    if intrinsics.get(MAP).as_ref() == Some(callee) {
        return Some(map_construct(agent, args, new_target));
    }
    if intrinsics.get(SET).as_ref() == Some(callee) {
        return Some(set_construct(agent, args, new_target));
    }
    if intrinsics.get(WEAK_MAP).as_ref() == Some(callee) {
        return Some(weak_map_construct(agent, args, new_target));
    }
    if intrinsics.get(WEAK_SET).as_ref() == Some(callee) {
        return Some(weak_set_construct(agent, args, new_target));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::Agent;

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

    /// The compaction renumbers the entry slots, so the index has to be rebuilt
    /// with it: a `has` served from a stale row would answer for the wrong
    /// element, or for none. Every second element is dropped here, so every
    /// survivor moves down a slot.
    ///
    /// The dying elements are added from a call whose frame is gone by the time
    /// the collection runs. An element a script still names through a live
    /// binding stays reachable — a `var` holding an array of them outlives the
    /// script that made it — so a table that keeps them all says nothing about
    /// the compaction.
    #[test]
    fn the_compaction_keeps_a_weak_sets_survivors_findable() {
        let mut agent = Agent::new();
        agent.initialize_host_defined_realm().unwrap();
        agent
            .run_script(
                "var ws = new WeakSet, live = [];
                 for (var i = 0; i < 500; i++) {
                   var kept = {}; live.push(kept); ws.add(kept);
                   (function () { ws.add({}); })();
                 }",
            )
            .unwrap();
        let ws = agent.run_script("ws").unwrap();
        let id = match ws.kind() {
            ValueKind::Object(object) => object.id(),
            other => panic!("expected an object, got {other:?}"),
        };

        agent.collect_garbage();
        assert_eq!(
            agent.weak_set_entries(id).unwrap().borrow().live_count(),
            500,
            "the array holds half the elements, so half the entries survive"
        );
        assert_eq!(
            agent
                .run_script("live.every(function (o) { return ws.has(o); })")
                .unwrap(),
            Value::Boolean(true),
            "every survivor is still found after the slots were renumbered"
        );
    }

    /// A `WeakSet`'s elements are reachable only through whatever else holds
    /// them: the table withholds them from the trace (each is its own ephemeron
    /// key) and the compaction drops an entry once its element's box is swept.
    ///
    /// The elements are made here rather than by a script because a script's
    /// own machinery outlives it: the Vm's operand stack and the compiled body's
    /// feedback vectors still name the objects after the `var` that held them is
    /// reassigned, and neither is a native stack word `scrub_stack` can reach. A
    /// script-driven version of this test measures those caches instead of the
    /// weak table — it reads 1000 survivors however correct the table is. A
    /// helper's frame is retired and the region below it scrubbed, which is the
    /// pattern `.notes/host-object-gc.md` §5 records.
    #[test]
    fn a_weak_set_holds_its_elements_only_weakly() {
        let mut agent = Agent::new();
        agent.initialize_host_defined_realm().unwrap();
        agent.run_script("var ws = new WeakSet;").unwrap();
        let ws = agent.run_script("ws").unwrap();
        let id = match ws.kind() {
            ValueKind::Object(object) => object.id(),
            other => panic!("expected an object, got {other:?}"),
        };

        #[inline(never)]
        fn fill(agent: &mut Agent, ws: &Value) {
            for _ in 0..1000 {
                let object = crux::object::JsObject::ordinary_object_create(None);
                weak_set_add(agent, ws, &[Value::Object(object)]).unwrap();
            }
        }

        fill(&mut agent, &ws);
        assert_eq!(
            agent.weak_set_entries(id).unwrap().borrow().live_count(),
            1000,
            "the set holds every element it was given"
        );

        crate::test_support::scrub_stack(32);
        agent.collect_garbage();
        assert_eq!(
            agent.weak_set_entries(id).unwrap().borrow().live_count(),
            0,
            "nothing else holds the elements, so the set must not keep them alive"
        );
    }

    #[test]
    fn weak_set_operations_use_same_value_identity() {
        assert_eq!(
            text(
                "(function(){ var ws = new WeakSet(); var a = {}, b = {};
                   ws.add(a).add(a).add(b);
                   return ws.has(a) + '|' + ws.has(b) + '|' + ws.delete(a) + '|' + ws.has(a) + '|' + ws.delete(a);
                 })()"
            ),
            "true|true|true|false|false"
        );
    }

    /// A `WeakMap` used as a linked list: every entry's value is the next
    /// entry's key, so the chain hangs off the original root through the
    /// ephemerons alone. A collection has to promote the whole chain and drop
    /// none of it.
    ///
    /// This is the shape the fixpoint's cost is decided by. A pass per level
    /// marks one more link each time, so a 100 000-deep chain re-scanned
    /// 100 000 edges 100 000 times — minutes for one collection. A worklist
    /// makes it linear, and the chain here pins that it still reaches the end
    /// (a worklist that consumed the registrations instead of leaving them for
    /// the conservative pass broke the chain after ~3 000 links).
    #[test]
    fn a_weak_map_chain_survives_a_collection() {
        let mut agent = Agent::new();
        agent.initialize_host_defined_realm().unwrap();
        agent
            .run_script(
                "var chain = new WeakMap;
                 var head = new Object;
                 for (var key = head, i = 0; i < 5000; i++, key = chain.get(key)) {
                   chain.set(key, new Object);
                 }",
            )
            .unwrap();
        agent.collect_garbage();
        agent.collect_garbage();
        let walked = agent
            .run_script(
                "var seen = 0;
                 for (var k = head; k !== undefined; k = chain.get(k)) seen++;
                 seen",
            )
            .unwrap();
        assert_eq!(
            walked.as_number(),
            Some(5001.0),
            "the head plus every link it reaches through the weak map"
        );
    }

    #[test]
    fn map_basics_and_key_semantics() {
        assert_eq!(number("new Map().size"), 0.0);
        assert_eq!(
            text(
                "(function(){ var m = new Map(); m.set('a', 1).set('b', 2); return m.get('a') + '|' + m.get('b') + '|' + m.size; })()"
            ),
            "1|2|2"
        );
        // set overwrites in place; delete/clear shrink the live count.
        assert_eq!(
            text(
                "(function(){ var m = new Map([['a', 1]]); m.set('a', 9); var d = m.delete('a'); m.set('b', 2); m.clear(); return d + '|' + m.size; })()"
            ),
            "true|0"
        );
        // NaN and ±0 key behavior (CanonicalizeKeyedCollectionKey).
        assert_eq!(
            text(
                "(function(){ var m = new Map(); m.set(NaN, 1); m.set(-0, 2); return m.get(NaN) + '|' + m.get(0) + '|' + m.has(-0); })()"
            ),
            "1|2|true"
        );
        // Object keys use identity.
        assert_eq!(
            text(
                "(function(){ var k = {}; var m = new Map(); m.set(k, 'v'); return m.get(k) + '|' + m.has({}); })()"
            ),
            "v|false"
        );
    }

    /// The number of resident entries in the WeakMap `map` names.
    fn weak_map_len(agent: &Agent, map: &Value) -> usize {
        let id = match map.kind() {
            ValueKind::Object(object) => object.id(),
            _ => panic!("the WeakMap is not an object"),
        };
        agent.weak_map_entries(id).map_or(0, |entries| {
            entries.borrow().entries.iter().flatten().count()
        })
    }

    /// The number of resident elements in the WeakSet `set` names.
    fn weak_set_len(agent: &Agent, set: &Value) -> usize {
        let id = match set.kind() {
            ValueKind::Object(object) => object.id(),
            _ => panic!("the WeakSet is not an object"),
        };
        agent.weak_set_entries(id).map_or(0, |entries| {
            entries.borrow().entries.iter().flatten().count()
        })
    }

    #[test]
    fn weak_map_ephemeron_lifetime() {
        // GC-3: a WeakMap value lives only while its key is reachable from
        // other roots, and an entry whose key dies is dropped. The dead key is
        // created in a scope — a top-level `var` is a *global object property*,
        // so such a key is reachable and its entry rightly survives (see
        // `slag-weak-tables`). The assertion is on the entry list rather than a
        // whole-heap `live_count()` delta, which unrelated boxes can satisfy.
        let mut agent = Agent::new();
        agent.initialize_host_defined_realm().unwrap();
        agent.run_script("globalThis.wm = new WeakMap();").unwrap();
        let map = agent.run_script("wm").unwrap();
        // A live key keeps its entry (and value) across a collection.
        agent
            .run_script("var live = {}; wm.set(live, { tag: 'kept' }); globalThis.live = live;")
            .unwrap();
        agent.collect_garbage();
        let value = agent.run_script("wm.get(live).tag").unwrap();
        assert!(matches!(value.kind(), ValueKind::String(s) if s.to_string_lossy() == "kept"));
        assert_eq!(
            weak_map_len(&agent, &map),
            1,
            "the live key's entry survives"
        );
        // An unreferenced key's entry — key and value both — is dropped.
        agent
            .run_script("(function () { var dead = {}; wm.set(dead, {}); })()")
            .unwrap();
        assert_eq!(
            weak_map_len(&agent, &map),
            2,
            "the dead key's entry is resident"
        );
        agent.collect_garbage();
        assert_eq!(
            weak_map_len(&agent, &map),
            1,
            "the dead-key entry must be dropped, not retained"
        );
        // The live entry still works after the collection.
        let has = agent.run_script("wm.has(live)").unwrap();
        assert!(matches!(has.kind(), ValueKind::Boolean(true)));
    }

    #[test]
    fn weak_set_ephemeron_lifetime() {
        let mut agent = Agent::new();
        agent.initialize_host_defined_realm().unwrap();
        agent.run_script("globalThis.ws = new WeakSet();").unwrap();
        let set = agent.run_script("ws").unwrap();
        agent
            .run_script("var live = {}; ws.add(live); globalThis.live = live;")
            .unwrap();
        agent.collect_garbage();
        let has = agent.run_script("ws.has(live)").unwrap();
        assert!(matches!(has.kind(), ValueKind::Boolean(true)));
        assert_eq!(weak_set_len(&agent, &set), 1, "the live element survives");
        // A dead element is dropped from the set.
        agent
            .run_script("(function () { var dead = {}; ws.add(dead); })()")
            .unwrap();
        assert_eq!(
            weak_set_len(&agent, &set),
            2,
            "the dead element is resident"
        );
        agent.collect_garbage();
        assert_eq!(
            weak_set_len(&agent, &set),
            1,
            "the dead element must be dropped"
        );
    }

    #[test]
    fn weak_map_ephemeron_lifetime_under_minor() {
        // A4: the GC-3 weak-table semantics under a *minor* collection — a
        // young dead key's entry is dropped, and a live key's entry survives.
        let mut agent = Agent::new();
        agent.initialize_host_defined_realm().unwrap();
        agent.run_script("globalThis.wm = new WeakMap();").unwrap();
        let map = agent.run_script("wm").unwrap();
        agent
            .run_script("var live = {}; wm.set(live, { tag: 'kept' }); globalThis.live = live;")
            .unwrap();
        agent.collect_minor_garbage_with(None);
        let value = agent.run_script("wm.get(live).tag").unwrap();
        assert!(matches!(value.kind(), ValueKind::String(s) if s.to_string_lossy() == "kept"));
        assert_eq!(
            weak_map_len(&agent, &map),
            1,
            "the live key's entry survives"
        );
        agent
            .run_script("(function () { var dead = {}; wm.set(dead, {}); })()")
            .unwrap();
        assert_eq!(
            weak_map_len(&agent, &map),
            2,
            "the dead key's entry is resident"
        );
        agent.collect_minor_garbage_with(None);
        assert_eq!(
            weak_map_len(&agent, &map),
            1,
            "the young dead-key entry must be dropped by the minor"
        );
        let has = agent.run_script("wm.has(live)").unwrap();
        assert!(matches!(has.kind(), ValueKind::Boolean(true)));
    }

    #[test]
    fn an_old_weak_map_key_keeps_a_young_value_across_a_minor() {
        // A4: a minor never sweeps the old generation, so an old key counts as
        // marked for the ephemeron fixpoint and its young value must be
        // promoted rather than swept. Reading mark bits alone (the major's
        // rule) would call the old key unreachable and collect the value.
        let mut agent = Agent::new();
        agent.initialize_host_defined_realm().unwrap();
        agent
            .run_script("globalThis.wm = new WeakMap(); globalThis.key = {};")
            .unwrap();
        // The major promotes the WeakMap, the key, and the global holder.
        agent.collect_garbage();
        // The value is young and reachable only through the old key's entry.
        agent
            .run_script("var fresh = { tag: 'kept' }; wm.set(key, fresh);")
            .unwrap();
        agent.collect_minor_garbage_with(None);
        let value = agent.run_script("wm.get(key).tag").unwrap();
        assert!(matches!(value.kind(), ValueKind::String(s) if s.to_string_lossy() == "kept"));
    }

    #[test]
    fn weak_set_ephemeron_lifetime_under_minor() {
        let mut agent = Agent::new();
        agent.initialize_host_defined_realm().unwrap();
        agent.run_script("globalThis.ws = new WeakSet();").unwrap();
        let set = agent.run_script("ws").unwrap();
        agent
            .run_script("var live = {}; ws.add(live); globalThis.live = live;")
            .unwrap();
        agent.collect_minor_garbage_with(None);
        let has = agent.run_script("ws.has(live)").unwrap();
        assert!(matches!(has.kind(), ValueKind::Boolean(true)));
        assert_eq!(weak_set_len(&agent, &set), 1, "the live element survives");
        agent
            .run_script("(function () { var dead = {}; ws.add(dead); })()")
            .unwrap();
        assert_eq!(
            weak_set_len(&agent, &set),
            2,
            "the dead element is resident"
        );
        agent.collect_minor_garbage_with(None);
        assert_eq!(
            weak_set_len(&agent, &set),
            1,
            "the young dead element must be dropped by the minor"
        );
    }

    #[test]
    fn map_get_or_insert_and_group_by() {
        assert_eq!(
            text(
                "(function(){ var m = new Map(); var a = m.getOrInsert('k', 1); var b = m.getOrInsert('k', 2); return a + '|' + b + '|' + m.size; })()"
            ),
            "1|1|1"
        );
        assert_eq!(
            text(
                "(function(){ var m = new Map(); var a = m.getOrInsertComputed('k', function(k){ return k + '!'; }); var b = m.getOrInsertComputed('k', function(){ return 'no'; }); return a + '|' + b + '|' + m.get('k'); })()"
            ),
            "k!|k!|k!"
        );
        // groupBy groups by callback key, in first-seen order.
        assert_eq!(
            text(
                "(function(){ var g = Map.groupBy([1, 2, 3, 4], function(n){ return n % 2; }); var out = []; g.forEach(function(v, k){ out.push(k + ':' + v.join('+')); }); return out.join(','); })()"
            ),
            "1:1+3,0:2+4"
        );
    }

    #[test]
    fn map_iterators_and_mutation() {
        // entries/keys/values and for..of.
        assert_eq!(
            text(
                "(function(){ var m = new Map([['a', 1], ['b', 2]]); var out = []; for (var e of m) out.push(e.join(':')); return out.join(','); })()"
            ),
            "a:1,b:2"
        );
        assert_eq!(
            text(
                "(function(){ var m = new Map([['a', 1], ['b', 2]]); var k = m.keys(); var v = m.values(); return k.next().value + '|' + v.next().value; })()"
            ),
            "a|1"
        );
        // Deleted entries are skipped by suspended iterators.
        assert_eq!(
            text(
                "(function(){ var m = new Map([['a', 1], ['b', 2], ['c', 3]]); var it = m.entries(); it.next(); m.delete('b'); var e2 = it.next(); var e3 = it.next(); return (e2.done ? 'd' : e2.value.join(':')) + '|' + (e3.done ? 'd' : e3.value.join(':')); })()"
            ),
            "c:3|d"
        );
        // forEach visits entries added during iteration (spec refreshes the
        // count after each callback).
        assert_eq!(
            text(
                "(function(){ var m = new Map([['a', 1]]); var out = []; m.forEach(function(v, k){ out.push(k); if (k === 'a') m.set('b', 2); }); return out.join(','); })()"
            ),
            "a,b"
        );
        assert_eq!(
            text(
                "Object.prototype.toString.call(new Map()) + '|' + Object.prototype.toString.call(new Map().keys())"
            ),
            "[object Map]|[object Map Iterator]"
        );
    }

    #[test]
    fn set_methods_and_predicates() {
        assert_eq!(
            text(
                "(function(){ var s = new Set([1, 2, 2, 3]); return s.size + '|' + Array.from(s).join(','); })()"
            ),
            "3|1,2,3"
        );
        assert_eq!(
            text(
                "(function(){ var a = new Set([1, 2, 3]); var b = new Set([2, 3, 4]); return a.union(b).size + '|' + a.intersection(b).size + '|' + a.difference(b).size + '|' + a.symmetricDifference(b).size; })()"
            ),
            "4|2|1|2"
        );
        assert_eq!(
            text(
                "(function(){ var a = new Set([1, 2]); var b = new Set([1, 2, 3]); return a.isSubsetOf(b) + '|' + b.isSupersetOf(a) + '|' + a.isDisjointFrom(new Set([4])) + '|' + a.isDisjointFrom(new Set([1])); })()"
            ),
            "true|true|true|false"
        );
        // The set-methods accept array-likes via GetSetRecord.
        assert_eq!(
            number(
                "(function(){ var a = new Set([1, 2]); return a.union({size: 1, has: function(){ return false; }, keys: function(){ return [3][Symbol.iterator](); }}).size; })()"
            ),
            3.0
        );
    }

    #[test]
    fn weak_map_and_weak_set() {
        assert_eq!(
            text(
                "(function(){ var wm = new WeakMap(); var o = {}; wm.set(o, 42); var r = wm.get(o) + '|' + wm.has(o) + '|' + wm.delete(o) + '|' + wm.has(o); try { wm.set(5, 1); return r + '|no'; } catch (e) { return r + '|' + e.name; } })()"
            ),
            "42|true|true|false|TypeError"
        );
        assert_eq!(
            text(
                "(function(){ var wm = new WeakMap(); var o = {}; wm.set(o, 1); var a = wm.getOrInsert(o, 2); var b = wm.getOrInsertComputed(o, function(){ return 'x'; }); return a + '|' + b + '|' + wm.get(o); })()"
            ),
            "1|1|1"
        );
        assert_eq!(
            text(
                "(function(){ var ws = new WeakSet(); var o = {}; ws.add(o); var r = ws.has(o) + '|' + ws.delete(o) + '|' + ws.has(o); try { ws.add(1); return r + '|no'; } catch (e) { return r + '|' + e.name; } })()"
            ),
            "true|true|false|TypeError"
        );
        assert_eq!(
            text(
                "Object.prototype.toString.call(new WeakMap()) + '|' + Object.prototype.toString.call(new WeakSet())"
            ),
            "[object WeakMap]|[object WeakSet]"
        );
    }

    #[test]
    fn constructors_require_new_and_iterables() {
        assert!(run("Map()").is_err());
        assert!(run("Set()").is_err());
        assert!(run("WeakMap()").is_err());
        assert!(run("WeakSet()").is_err());
        assert_eq!(number("new Set([1, 2, 3]).size"), 3.0);
        assert_eq!(
            number(
                "(function(){ var wm = new WeakMap(); var a = {}; wm.set(a, 1); wm.set(a, 9); return wm.get(a); })()"
            ),
            9.0
        );
    }

    #[test]
    fn hash_indexed_collections_agree_with_the_exact_scan() {
        // The key index must be observationally identical to the exact
        // SameValue linear scan over the tombstoned entries List: same live
        // membership, same slot for every key, same insertion order, and the
        // same append-not-reuse semantics after a delete. Drive a Map and a
        // Set with a deterministic pseudo-random op sequence over keys that
        // cover every SameValue subtlety the word function folds: NaN
        // payloads, the ±0 pair, equal-content strings in DISTINCT boxes,
        // and object identity.
        use crate::agent::{MapCollection, SetCollection};

        fn mix(state: &mut u64) -> u64 {
            *state ^= *state << 13;
            *state ^= *state >> 7;
            *state ^= *state << 17;
            *state
        }
        fn model_map_find(model: &[Option<(Value, Value)>], key: &Value) -> Option<usize> {
            model
                .iter()
                .position(|e| matches!(e, Some((existing, _)) if same_value(existing, key)))
        }
        fn model_set_find(model: &[Option<Value>], value: &Value) -> Option<usize> {
            model
                .iter()
                .position(|e| matches!(e, Some(existing) if same_value(existing, value)))
        }
        // A fresh box per call: equal content, distinct allocation.
        let string_key = |content: &str| Value::String(Handle::new(JsString::from_utf8(content)));
        // Distinct NaN bit patterns SameValue-equal (any payload) and unequal
        // to every non-NaN. `Value::Number(NaN)` canonicalizes colliding
        // quiet NaNs; a sign-set NaN payload passes through as a double.
        let nan_a = Value::Number(f64::NAN);
        let nan_b = Value::from_bits(0xfff8_0000_0000_0001);
        assert!(nan_a.as_number().unwrap().is_nan());
        assert!(nan_b.as_number().unwrap().is_nan());
        assert_ne!(nan_a.bits(), nan_b.bits());
        assert!(same_value(&nan_a, &nan_b));
        let object_keys = [
            Value::Object(JsObject::ordinary_object_create(None)),
            Value::Object(JsObject::ordinary_object_create(None)),
            Value::Object(JsObject::ordinary_object_create(None)),
        ];
        // 24 distinct contents; every probe passes a fresh box so a hit must
        // come from content hashing, never pointer equality.
        let contents: Vec<String> = (0..24).map(|i| format!("key-{i}")).collect();
        // Non-string fixed keys drawn by index: undefined, null, two
        // booleans, two NaN payloads, ±0, and twelve numbers.
        let fixed = [
            Value::Undefined,
            Value::Null,
            Value::Boolean(true),
            Value::Boolean(false),
            nan_a,
            nan_b,
            Value::Number(0.0),
            Value::Number(-0.0),
        ];
        let fixed_numbers: Vec<Value> = (1..=12).map(|i| Value::Number(i as f64)).collect();

        let draw_key = |state: &mut u64| -> Value {
            let r = mix(state);
            match (r % 16) as usize {
                0..=7 => fixed[r as usize % fixed.len()],
                8..=11 => string_key(&contents[r as usize % contents.len()]),
                12..=14 => object_keys[r as usize % object_keys.len()],
                _ => fixed_numbers[r as usize % fixed_numbers.len()],
            }
        };

        let mut state: u64 = 0x9e37_79b9_7f4a_7c15;
        let mut map = MapCollection::default();
        let mut map_model: Vec<Option<(Value, Value)>> = Vec::new();
        let mut set = SetCollection::default();
        let mut set_model: Vec<Option<Value>> = Vec::new();
        for _ in 0..3000 {
            let op = mix(&mut state) % 5;
            match op {
                0 | 1 => {
                    let key = draw_key(&mut state);
                    let value = Value::Number((mix(&mut state) % 1000) as f64);
                    map.set(key, value);
                    match model_map_find(&map_model, &key) {
                        Some(i) => map_model[i] = Some((map_model[i].as_ref().unwrap().0, value)),
                        None => map_model.push(Some((key, value))),
                    }
                }
                2 => {
                    let key = draw_key(&mut state);
                    let removed = map.remove(&key);
                    let expected = match model_map_find(&map_model, &key) {
                        Some(i) => {
                            map_model[i] = None;
                            true
                        }
                        None => false,
                    };
                    assert_eq!(removed, expected);
                }
                3 => {
                    map.clear();
                    map_model.fill(None);
                }
                _ => {
                    let value = draw_key(&mut state);
                    set.add(value);
                    if model_set_find(&set_model, &value).is_none() {
                        set_model.push(Some(value));
                    }
                }
            }
            if mix(&mut state).is_multiple_of(4) {
                let value = draw_key(&mut state);
                let removed = set.remove(&value);
                let expected = match model_set_find(&set_model, &value) {
                    Some(i) => {
                        set_model[i] = None;
                        true
                    }
                    None => false,
                };
                assert_eq!(removed, expected);
            }
            // Both collections must mirror their model exactly after every
            // op: identical Vec length (tombstones preserved), identical
            // live membership in insertion order, and identical slot answers
            // for every probe key (fresh boxes included).
            assert_eq!(map.entries.len(), map_model.len());
            let map_live: Vec<(Value, Value)> = map
                .entries
                .iter()
                .flatten()
                .map(|(k, v)| (*k, *v))
                .collect();
            let model_live: Vec<(Value, Value)> = map_model.iter().flatten().copied().collect();
            assert_eq!(map_live.len(), model_live.len());
            for (actual, expected) in map_live.iter().zip(&model_live) {
                assert!(same_value(&actual.0, &expected.0));
                assert!(same_value(&actual.1, &expected.1));
            }
            assert_eq!(set.entries.len(), set_model.len());
            for content in &contents {
                let probe = string_key(content);
                assert_eq!(map.slot(&probe), model_map_find(&map_model, &probe));
                assert_eq!(set.slot(&probe), model_set_find(&set_model, &probe));
            }
            for probe in [nan_a, nan_b, Value::Number(0.0), Value::Number(-0.0)] {
                assert_eq!(map.slot(&probe), model_map_find(&map_model, &probe));
                assert_eq!(set.slot(&probe), model_set_find(&set_model, &probe));
            }
            for key in &object_keys {
                assert_eq!(map.slot(key), model_map_find(&map_model, key));
                assert_eq!(set.slot(key), model_set_find(&set_model, key));
            }
        }
    }

    #[test]
    fn indexed_map_and_set_survive_gc_stress() {
        // The index holds no GC references; a collection in the middle of an
        // indexed op must tolerate a per-allocation collection (the swept
        // data cell aborts the trace) and the next op must still find every
        // key. Rope keys (>16 units) exercise the content-hash flatten;
        // object keys the id path; NaN and -0 the number fold. Keys are
        // re-set and deleted so tombstones accumulate under stress.
        let mut agent = Agent::new();
        agent.initialize_host_defined_realm().unwrap();
        agent.set_gc_stress(true);
        let value = agent
            .run_script(
                "(function(){ var m = new Map(); var s = new Set(); \
                  var obj = {}; \
                  for (var i = 0; i < 200; i++) { \
                    var longKey = 'k' + i + '-abcdefghijklmnopqrstuvwxyz'; \
                    var again = 'k' + i + '-abcdefghijklmnopqrstuvwxyz'; \
                    m.set(longKey, i); s.add(again); m.set(obj, i); m.set(NaN, i); m.set(-0, i); \
                    if (i % 3 === 0) { m.delete(longKey); s.delete(again); } \
                  } \
                  var out = 0; \
                  for (var i = 0; i < 200; i++) { \
                    var probe = 'k' + i + '-abcdefghijklmnopqrstuvwxyz'; \
                    out += (m.has(probe) ? 1 : 0) + (s.has(probe) ? 2 : 0); \
                  } \
                  return out + '|' + m.get(obj) + '|' + m.get(NaN) + '|' + m.get(0) + '|' + m.size + '|' + s.size; \
                })()",
            )
            .unwrap();
        let ValueKind::String(s) = value.kind() else {
            panic!("expected a string, got {value:?}")
        };
        // 200 keys minus the 67 deleted every i%3==0, plus the three
        // repeated obj/NaN/-0 keys.
        assert_eq!(
            s.to_string_lossy(),
            "399|199|199|199|136|133",
            "gc-stress Map/Set behavior diverged"
        );
    }
}
