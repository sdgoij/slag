//! The `%RegExp%` intrinsic (spec 22.2): the constructor (RegExpAlloc +
//! RegExpInitialize), the prototype (exec/test/toString, the flag accessors,
//! and the `@@match`/`@@matchAll`/`@@replace`/`@@search`/`@@split` methods),
//! `RegExp.escape`, and `RegExp.prototype[Symbol.toStringTag]`. The compiled
//! pattern lives in the agent's `regexp_data` table; `lastIndex` is an own
//! data property on each instance.

use crux::convert::{to_boolean, to_length, to_number, to_string, to_uint32};
use crux::error::{ErrorKind, JsError};
use crux::function::{Function, NativeFn};
use crux::handle::Handle;
use crux::heap::{GcAny, Trace};
use crux::object::JsObject;
use crux::ops::same_value;
use crux::property::{PropertyDescriptor, PropertyKey};
use crux::string::{JsString, append_units};
use crux::value::{Value, ValueKind, is_callable, is_constructor};

use crate::agent::Agent;
use crate::context::{as_object, get_property_key};
use crate::realm::{LegacySpans, Realm};

const REGEXP: &str = "%RegExp%";
const REGEXP_PROTO: &str = "%RegExp.prototype%";
const EXEC: &str = "%RegExp.prototype.exec%";
const TEST: &str = "%RegExp.prototype.test%";
const TO_STRING: &str = "%RegExp.prototype.toString%";
const COMPILE: &str = "%RegExp.prototype.compile%";
const GET_SOURCE: &str = "%RegExp.prototype.source%";
const GET_FLAGS: &str = "%RegExp.prototype.flags%";
const GET_GLOBAL: &str = "%RegExp.prototype.global%";
const GET_DOT_ALL: &str = "%RegExp.prototype.dotAll%";
const GET_HAS_INDICES: &str = "%RegExp.prototype.hasIndices%";
const GET_IGNORE_CASE: &str = "%RegExp.prototype.ignoreCase%";
const GET_MULTILINE: &str = "%RegExp.prototype.multiline%";
const GET_STICKY: &str = "%RegExp.prototype.sticky%";
const GET_UNICODE: &str = "%RegExp.prototype.unicode%";
const GET_UNICODE_SETS: &str = "%RegExp.prototype.unicodeSets%";
const MATCH: &str = "%RegExp.prototype[@@match]%";
const MATCH_ALL: &str = "%RegExp.prototype[@@matchAll]%";
const REPLACE: &str = "%RegExp.prototype[@@replace]%";
const SEARCH: &str = "%RegExp.prototype[@@search]%";
const SPLIT: &str = "%RegExp.prototype[@@split]%";
const ESCAPE: &str = "%RegExp.escape%";
const SPECIES: &str = "%get RegExp[Symbol.species]%";
const STRING_ITERATOR: &str = "%RegExpStringIteratorPrototype%";
const STRING_ITERATOR_NEXT: &str = "%RegExpStringIteratorPrototype.next%";

/// The RegExp instance state (the spec's [[OriginalSource]],
/// [[OriginalFlags]], [[RegExpRecord]], [[RegExpMatcher]], and
/// [[RegExpConstructor]]).
#[derive(Debug, Clone)]
pub struct RegExpState {
    pub source: JsString,
    pub flags_text: String,
    pub flags: regexp::Flags,
    /// The compiled program, shared across the per-exec state clones (the
    /// `regexp_data` clones on every exec would otherwise copy the whole
    /// `Node` AST). Never mutated after construction: `compile` re-runs
    /// `regexp_initialize`, which inserts a fresh state.
    pub compiled: std::rc::Rc<regexp::Regex>,
    /// The NewTarget that allocated this instance (spec [[RegExpConstructor]]);
    /// RegExp.prototype.compile brand-checks it against %RegExp%.
    pub constructor: Value,
    /// The address of the RegExp object this state belongs to. The object is
    /// not otherwise referenced from here, so the state outlives it; the
    /// collection's swept-address list is compared against this to drop the
    /// state once the object is gone (see `AgentRoots::reap_dead_regexps`).
    /// `0` means "no recorded object" and is never pruned (no box lives at 0).
    pub object_addr: usize,
}

impl Trace for RegExpState {
    fn trace(&self, visit: &mut dyn FnMut(GcAny)) {
        self.source.trace(visit);
        self.constructor.trace(visit);
    }
}

fn placeholder(name: &'static str) -> NativeFn {
    Box::new(move |_, _, _| {
        Err(JsError::new(
            ErrorKind::TypeError,
            format!("{name} must be called through the agent"),
        ))
    })
}

/// The TypeError a flag/source getter raises on a receiver with no
/// [[OriginalFlags]] slot.
fn incompatible_receiver_error() -> JsError {
    JsError::new(
        ErrorKind::TypeError,
        "Method called on an incompatible receiver".into(),
    )
}

/// The `lastIndex` own data property RegExpAlloc installs on every instance.
fn define_last_index(object: &Handle<JsObject>) -> Result<(), JsError> {
    object.define_property_key(
        &last_index_key(),
        &PropertyDescriptor {
            value: Some(Value::Number(0.0)),
            writable: Some(true),
            get: None,
            set: None,
            enumerable: Some(false),
            configurable: Some(false),
        },
    )?;
    Ok(())
}

/// spec 22.2.4.2 RegExpAlloc: OrdinaryCreateFromConstructor with the four
/// internal slots, plus the `lastIndex` own data property.
fn regexp_alloc(agent: &mut Agent, new_target: &Value) -> Result<Handle<JsObject>, JsError> {
    let proto = get_property_key(agent, new_target, &prototype_key(), *new_target)?;
    let proto = match as_object(&proto) {
        Some(object) => object,
        None => {
            // GetPrototypeFromConstructor fallback (spec 22.2.4.2): the
            // newTarget's realm's %RegExp.prototype%.
            crate::context::get_function_realm(agent, new_target)?
                .intrinsics
                .get("%RegExp.prototype%")
                .and_then(|value| as_object(&value))
                .ok_or_else(|| {
                    JsError::new(
                        ErrorKind::TypeError,
                        "%RegExp.prototype% is not defined".into(),
                    )
                })?
        }
    };
    let object = JsObject::ordinary_object_create(Some(proto));
    // The `lastIndex` define allocates the fresh object's property vector, so
    // the object is a Rust local across an allocating call.
    let mut roots = crux::heap::RootScope::new();
    roots.root_box(object);
    define_last_index(&object)?;
    Ok(object)
}

/// The compile-and-register tail shared by `regexp_initialize` and literal
/// creation: validate the flags, obtain the shared program, and record the
/// instance state.
fn initialize_regexp_state(
    agent: &mut Agent,
    object: &Handle<JsObject>,
    pattern_text: JsString,
    flags_text: JsString,
    constructor: Value,
) -> Result<(), JsError> {
    let parsed_flags = regexp::Flags::parse(flags_text.as_slice())
        .map_err(|e| JsError::new(ErrorKind::SyntaxError, e.message.clone()))?;
    let compiled = agent.compile_regexp(pattern_text.as_slice(), parsed_flags)?;
    agent.register_regexp(
        object.id(),
        RegExpState {
            source: pattern_text,
            flags_text: flags_text.to_string_lossy(),
            flags: parsed_flags,
            compiled,
            constructor,
            object_addr: object.as_any().addr(),
        },
    );
    Ok(())
}

/// spec 22.2.5 RegExpInitialize: validate the flags, parse the pattern, and
/// reset `lastIndex`.
pub fn regexp_initialize(
    agent: &mut Agent,
    object: &Handle<JsObject>,
    pattern: &Value,
    flags: &Value,
    constructor: Value,
) -> Result<Value, JsError> {
    let pattern_text = if matches!(pattern.kind(), ValueKind::Undefined) {
        JsString::from_utf8("")
    } else {
        crate::context::to_string(agent, pattern)?
    };
    let flags_text = if matches!(flags.kind(), ValueKind::Undefined) {
        JsString::from_utf8("")
    } else {
        crate::context::to_string(agent, flags)?
    };
    initialize_regexp_state(agent, object, pattern_text, flags_text, constructor)?;
    set_last_index(object, 0.0)?;
    Ok(Value::Object(*object))
}

/// RegExpCreate (spec 22.2.3.3) for a regexp literal: allocate directly
/// against the realm's intrinsic `%RegExp.prototype%` and initialize against
/// its intrinsic `%RegExp%`, without the constructor funnel's user-observable
/// `IsRegExp` and prototype Gets.
pub(crate) fn regexp_create_literal(
    agent: &mut Agent,
    pattern: &JsString,
    flags: &JsString,
) -> Result<Value, JsError> {
    let realm = agent.current_realm()?;
    let ctor = realm
        .intrinsics
        .get(REGEXP)
        .ok_or_else(|| JsError::new(ErrorKind::TypeError, "%RegExp% is not defined".into()))?;
    let proto = realm
        .intrinsics
        .get(REGEXP_PROTO)
        .and_then(|value| as_object(&value))
        .ok_or_else(|| {
            JsError::new(
                ErrorKind::TypeError,
                "%RegExp.prototype% is not defined".into(),
            )
        })?;
    let object = JsObject::ordinary_object_create(Some(proto));
    let mut roots = crux::heap::RootScope::new();
    roots.root_box(object);
    define_last_index(&object)?;
    // A fresh literal's own `lastIndex` is already 0, so no Set is needed: the
    // own writable data property shadows the prototype and no user code runs.
    initialize_regexp_state(agent, &object, pattern.clone(), flags.clone(), ctor)?;
    Ok(Value::Object(object))
}

/// spec 22.2.4.1 RegExp(patternOrRegexp, flags). `new_target` is `undefined`
/// for the call form (dispatch passes the callee's intrinsic for allocation).
fn regexp_construct(
    agent: &mut Agent,
    args: &[Value],
    new_target: &Value,
) -> Result<Value, JsError> {
    let pattern_or_regexp = args.first().cloned().unwrap_or(Value::Undefined);
    let flags = args.get(1).cloned().unwrap_or(Value::Undefined);
    let pattern_is_regexp = crate::builtins::string::is_regexp(agent, &pattern_or_regexp)?;
    let is_construct = !matches!(new_target.kind(), ValueKind::Undefined);
    let realm = agent.current_realm()?;
    if !is_construct && pattern_is_regexp && matches!(flags.kind(), ValueKind::Undefined) {
        // RegExp(regexp) as a call: the active function is %RegExp%; return
        // the same object when its constructor matches.
        let pattern_ctor = get_property_key(
            agent,
            &pattern_or_regexp,
            &constructor_key(),
            pattern_or_regexp,
        )?;
        let active = realm.intrinsics.get(REGEXP).unwrap_or(Value::Undefined);
        if crux::ops::same_value(&active, &pattern_ctor) {
            return Ok(pattern_or_regexp);
        }
    }
    let effective_new_target = if is_construct {
        *new_target
    } else {
        realm
            .intrinsics
            .get(REGEXP)
            .ok_or_else(|| JsError::new(ErrorKind::TypeError, "%RegExp% is not defined".into()))?
    };
    let mut roots = crux::heap::RootScope::new();
    let (pattern_source, effective_flags) = if let ValueKind::Object(obj) = pattern_or_regexp.kind()
        && agent.has_regexp(obj.id())
    {
        let state = agent.regexp_state(obj.id()).unwrap();
        let source = Value::String(Handle::new(state.source));
        let flags_value = if matches!(flags.kind(), ValueKind::Undefined) {
            Value::String(Handle::new(JsString::from_utf8(&state.flags_text)))
        } else {
            flags
        };
        (source, flags_value)
    } else if pattern_is_regexp {
        let source = get_property_key(agent, &pattern_or_regexp, &source_key(), pattern_or_regexp)?;
        let flags_value = if matches!(flags.kind(), ValueKind::Undefined) {
            get_property_key(agent, &pattern_or_regexp, &flags_key(), pattern_or_regexp)?
        } else {
            flags
        };
        (source, flags_value)
    } else {
        (pattern_or_regexp, flags)
    };
    // The source and flags are fresh boxes held across `regexp_alloc` (which
    // allocates the object and its `lastIndex` property), and the object is
    // held across `regexp_initialize`'s compile.
    roots.root_value(pattern_source);
    roots.root_value(effective_flags);
    let object = regexp_alloc(agent, &effective_new_target)?;
    roots.root_box(object);
    regexp_initialize(
        agent,
        &object,
        &pattern_source,
        &effective_flags,
        effective_new_target,
    )
}

/// The legacy slots, selected by the accessor the caller invoked.
#[derive(Clone, Copy)]
enum LegacySlot {
    Input,
    LastMatch,
    LastParen,
    LeftContext,
    RightContext,
    /// `$1`..`$9`, zero-based.
    Capture(usize),
}

/// GetLegacyRegExpStaticProperty (spec B.2.5.2.1): only %RegExp% itself
/// (SameValue) may read the legacy slots; a slot no match has written reads
/// as *undefined*. The derived slots materialize their substring from the
/// last match's recorded source and spans here, on the read itself.
fn legacy_static_getter(
    agent: &mut Agent,
    this: &Value,
    slot: LegacySlot,
) -> Result<Value, JsError> {
    let realm = agent.current_realm()?;
    let regexp = realm
        .intrinsics
        .get(REGEXP)
        .ok_or_else(|| JsError::new(ErrorKind::TypeError, "%RegExp% is not defined".into()))?;
    if !same_value(&regexp, this) {
        return Err(JsError::new(
            ErrorKind::TypeError,
            "RegExp legacy accessor called on a non-%RegExp% receiver".into(),
        ));
    }
    if let LegacySlot::Input = slot {
        return Ok(realm
            .regexp_legacy
            .borrow()
            .input
            .unwrap_or(Value::Undefined));
    }
    // Copy the `Copy` description out and drop the cell borrow before any
    // allocation: a collection during `Handle::new` traces the cell, and the
    // source string must stay reachable from the realm while the new string is
    // allocated.
    let (source, spans, capturing_groups) = {
        let legacy = realm.regexp_legacy.borrow();
        (legacy.source, legacy.spans, legacy.capturing_groups)
    };
    let Some(source) = source else {
        return Ok(Value::Undefined);
    };
    let ValueKind::String(source_text) = source.kind() else {
        return Ok(Value::Undefined);
    };
    let span = match slot {
        LegacySlot::Input => unreachable!("handled above"),
        LegacySlot::LastMatch => Some(spans.whole),
        LegacySlot::LastParen => {
            if capturing_groups == 0 {
                None
            } else {
                spans.last_paren
            }
        }
        LegacySlot::LeftContext => Some((0, spans.whole.0)),
        LegacySlot::RightContext => Some((spans.whole.1, source_text.len())),
        LegacySlot::Capture(index) => spans.captures.get(index).copied().flatten(),
    };
    let text = match span {
        Some((from, to)) => substring(&source_text, from, to),
        None => JsString::from_utf8(""),
    };
    let mut roots = crux::heap::RootScope::new();
    roots.root_box(source_text);
    Ok(Value::String(Handle::new(text)))
}

/// SetLegacyRegExpStaticProperty (spec B.2.5.2.2): the same receiver check as
/// the getter, then `ToString(value)` into the `input` slot. The conversion
/// runs before the slot is borrowed, so a `toString` that allocates (or reads
/// `RegExp.input`) sees the old value.
fn legacy_input_setter(agent: &mut Agent, this: &Value, value: &Value) -> Result<Value, JsError> {
    let realm = agent.current_realm()?;
    let regexp = realm
        .intrinsics
        .get(REGEXP)
        .ok_or_else(|| JsError::new(ErrorKind::TypeError, "%RegExp% is not defined".into()))?;
    if !same_value(&regexp, this) {
        return Err(JsError::new(
            ErrorKind::TypeError,
            "RegExp legacy accessor called on a non-%RegExp% receiver".into(),
        ));
    }
    let string = crate::context::to_string(agent, value)?;
    let string = Value::String(Handle::new(string));
    // Only the input slot changes; the source the derived slots index stays
    // the last successful match's string.
    realm.regexp_legacy.borrow_mut().input = Some(string);
    // The realm is old and the string is young; record the edge explicitly.
    crux::heap::write_barrier_box(&*realm);
    Ok(Value::Undefined)
}

/// Annex B.2.5.1 RegExp.prototype.compile(pattern, flags): recompile this
/// RegExp in place — a RegExp pattern reuses its source and (absent an
/// explicit `flags` argument, which is a TypeError) its flags; otherwise both
/// coerce through ToString. `lastIndex` resets to 0 (immutable-lastindex.js).
pub fn compile(agent: &mut Agent, this: &Value, args: &[Value]) -> Result<Value, JsError> {
    let ValueKind::Object(obj) = this.kind() else {
        return Err(JsError::new(
            ErrorKind::TypeError,
            "RegExp.prototype.compile requires a RegExp receiver".into(),
        ));
    };
    let current_state = agent.regexp_state(obj.id()).ok_or_else(|| {
        JsError::new(
            ErrorKind::TypeError,
            "RegExp.prototype.compile requires a RegExp receiver".into(),
        )
    })?;
    // Annex B.2.5.1 step 4: SameValue(O.[[RegExpConstructor]], %RegExp%) must
    // hold; a subclass instance throws (this-subclass-instance.js).
    let regexp_ctor = agent
        .current_realm()?
        .intrinsics
        .get(REGEXP)
        .ok_or_else(|| JsError::new(ErrorKind::TypeError, "%RegExp% is not defined".into()))?;
    if !crux::ops::same_value(&current_state.constructor, &regexp_ctor) {
        return Err(JsError::new(
            ErrorKind::TypeError,
            "RegExp.prototype.compile requires a %RegExp% receiver".into(),
        ));
    }
    let pattern = args.first().cloned().unwrap_or(Value::Undefined);
    let flags = args.get(1).cloned().unwrap_or(Value::Undefined);
    let (pattern_source, effective_flags) = if let ValueKind::Object(pat) = pattern.kind()
        && agent.has_regexp(pat.id())
    {
        if !matches!(flags.kind(), ValueKind::Undefined) {
            return Err(JsError::new(
                ErrorKind::TypeError,
                "cannot supply flags when compiling from another RegExp".into(),
            ));
        }
        let state = agent.regexp_state(pat.id()).unwrap();
        (
            Value::String(Handle::new(state.source)),
            Value::String(Handle::new(JsString::from_utf8(&state.flags_text))),
        )
    } else {
        (pattern, flags)
    };
    regexp_initialize(
        agent,
        &obj,
        &pattern_source,
        &effective_flags,
        current_state.constructor,
    )?;
    Ok(*this)
}

/// The receiver and the two fields a match needs, without the `RegExpState`
/// clone (`regexp_state` copies the source string and its heap-allocated
/// flag text on every call). Both the brand check and the fields come from one
/// table lookup; `test` builds no result array, so it never needs either.
fn regexp_match_parts(
    agent: &Agent,
    regexp: &Value,
) -> Result<(Handle<JsObject>, std::rc::Rc<regexp::Regex>, regexp::Flags), JsError> {
    let ValueKind::Object(obj) = regexp.kind() else {
        return Err(regexp_receiver_error());
    };
    let Some((compiled, flags)) = agent.regexp_program(obj.id()) else {
        return Err(regexp_receiver_error());
    };
    Ok((obj, compiled, flags))
}

/// `lastIndex` as an interned property key: the protocol reads and writes it on
/// every match, so the name must never be encoded per call.
fn last_index_key() -> PropertyKey {
    PropertyKey::String(crux::string::last_index_atom())
}

/// The interned `exec` key: RegExpExec reads `Get(R, "exec")` on every call.
fn exec_key() -> PropertyKey {
    PropertyKey::String(crux::string::exec_atom())
}

/// The interned `length` key: `@@replace`/`@@split` read LengthOfArrayLike on
/// every match result.
fn length_key() -> PropertyKey {
    PropertyKey::String(crux::string::length_atom())
}

/// An interned property key for a fixed builtin name, resolved once per process
/// (the interner id is stable). The RegExp protocol touches these names on
/// every match; encoding the text and interning it per access is fixed cost in
/// the hottest builtin loop.
macro_rules! cached_key {
    ($name:ident, $text:literal) => {
        fn $name() -> PropertyKey {
            use std::sync::OnceLock;
            static ATOM: OnceLock<crux::AtomId> = OnceLock::new();
            PropertyKey::String(*ATOM.get_or_init(|| crux::string::intern_utf8($text)))
        }
    };
}

cached_key!(constructor_key, "constructor");
cached_key!(prototype_key, "prototype");
cached_key!(source_key, "source");
cached_key!(match_index_key, "index");
cached_key!(groups_key, "groups");
cached_key!(indices_key, "indices");
cached_key!(input_key, "input");
cached_key!(value_key, "value");
cached_key!(done_key, "done");

/// The interned `flags` key: `@@replace`/`@@split`/`@@match` read
/// `Get(rx, "flags")` on every call (and `String.prototype.replaceAll`/
/// `matchAll` read it too).
pub(crate) fn flags_key() -> PropertyKey {
    use std::sync::OnceLock;
    static ATOM: OnceLock<crux::AtomId> = OnceLock::new();
    PropertyKey::String(*ATOM.get_or_init(|| crux::string::intern_utf8("flags")))
}

/// The value of `obj`'s OWN `lastIndex` when it is a data property. A data own
/// property shadows the rest of the chain for [[Get]], so this is the exact
/// read with none of the chain machinery; `None` (absent or an accessor) means
/// the caller must take the general [[Get]].
fn own_data_value(obj: &Handle<JsObject>, key: &PropertyKey) -> Result<Option<Value>, JsError> {
    let Some(property) = obj.get_own_property_key(key)? else {
        return Ok(None);
    };
    Ok(match property.kind {
        crux::object::PropertyKind::Data { value, .. } => Some(value),
        crux::object::PropertyKind::Accessor { .. } => None,
    })
}

/// Write `lastIndex`, in place when the receiver's own property is a writable
/// data property (the shape a RegExp is born with); anything else takes the
/// exact [[Set]].
fn set_last_index(obj: &Handle<JsObject>, value: f64) -> Result<(), JsError> {
    // `set_key` is the spec's [[Set]] with the own-writable-data in-place write
    // as its fast path, and unlike the compiled store's `write_data_property`
    // entry it also bumps the generation, which is what the read-side value
    // cell needs: nothing here refreshes that cell.
    obj.set_key(&last_index_key(), Value::Number(value), true)?;
    Ok(())
}

fn regexp_receiver_error() -> JsError {
    JsError::new(
        ErrorKind::TypeError,
        "RegExp exec called on an incompatible receiver".into(),
    )
}

/// The raw outcome of a successful match, before the result array exists.
struct MatchSpans {
    /// The whole match and each capture; `None` for an unmatched group.
    captures: Vec<Option<(usize, usize)>>,
    /// The match start — the array's `index`.
    index: usize,
}

/// A successful intrinsic match: the spans plus the compiled program whose
/// named-group metadata the protocol needs to materialize `groups` when it
/// skips building the result array.
struct ExecSpans {
    spans: MatchSpans,
    compiled: std::rc::Rc<regexp::Regex>,
}

/// The lastIndex protocol and the match of RegExpBuiltinExec (spec 22.2.7.2),
/// before the result array or the legacy statics are handled.
fn regexp_match_spans(
    agent: &mut Agent,
    regexp: &Value,
    string: &JsString,
) -> Result<Option<(MatchSpans, std::rc::Rc<regexp::Regex>, regexp::Flags)>, JsError> {
    let (obj, compiled, flags) = regexp_match_parts(agent, regexp)?;
    // spec step 4 first: ToLength(Get(R, "lastIndex")). A `valueOf` may call
    // `compile()`, so the pattern and flags are re-read afterwards — the exec
    // must run the NEW program (`match-local-tolength-recompilation`). Only
    // when that read CAN have run user code must the program be re-fetched; an
    // own data property holding a primitive cannot recompile.
    let (last_index, user_code) = read_last_index(agent, regexp, &obj)?;
    let (compiled, flags) = if user_code {
        let (_, compiled, flags) = regexp_match_parts(agent, regexp)?;
        (compiled, flags)
    } else {
        (compiled, flags)
    };
    let matched = regexp_builtin_match(&obj, last_index, &compiled, flags, string)?;
    Ok(matched.map(|matched| (matched, compiled, flags)))
}

/// spec 22.2.2.2 RegExpBuiltinExec: the lastIndex protocol and the match
/// array. Returns `Ok(None)` for a failed match (null).
fn regexp_builtin_exec(
    agent: &mut Agent,
    regexp: &Value,
    string: &JsString,
) -> Result<Option<Value>, JsError> {
    match regexp_match_spans(agent, regexp, string)? {
        Some((matched, compiled, flags)) => {
            // One boxed copy of the input string is shared by the legacy
            // statics' `input`/`source` and the result array's `input`
            // property, so a successful exec boxes it once, not three times.
            let input = Value::String(Handle::new(string.clone()));
            let mut roots = crux::heap::RootScope::new();
            roots.root_value(input);
            update_legacy_statics(agent, input, &compiled, &matched)?;
            Ok(Some(regexp_match_array(
                agent, string, input, &compiled, flags, &matched,
            )?))
        }
        None => Ok(None),
    }
}

/// The internal result of RegExpBuiltinExec for the RegExp protocol loops: the
/// match spans (and the compiled program for its named groups) without the
/// result array, its properties, or the `d` indices array. The legacy statics
/// still update exactly as the value path's do.
fn regexp_builtin_exec_spans(
    agent: &mut Agent,
    regexp: &Value,
    string: &JsString,
) -> Result<Option<ExecSpans>, JsError> {
    match regexp_match_spans(agent, regexp, string)? {
        Some((spans, compiled, _flags)) => {
            let input = Value::String(Handle::new(string.clone()));
            let mut roots = crux::heap::RootScope::new();
            roots.root_value(input);
            update_legacy_statics(agent, input, &compiled, &spans)?;
            Ok(Some(ExecSpans { spans, compiled }))
        }
        None => Ok(None),
    }
}

/// Refresh Annex B.2.5.2's legacy statics after a successful
/// RegExpBuiltinExec. The update rule is implementation-defined; this follows
/// V8: every derived slot is overwritten, `$1`..`$9` (and `lastParen`, which
/// is the value of the *last* group) read `""` for a group that did not
/// participate, and a failed match leaves the previous state intact.
///
/// Only spans and the shared input string are recorded: the derived strings
/// are materialized lazily by [`legacy_static_getter`], so a match that never
/// reads a legacy slot allocates none of them (and boxes no string besides the
/// shared input).
fn update_legacy_statics(
    agent: &mut Agent,
    input: Value,
    compiled: &regexp::Regex,
    matched: &MatchSpans,
) -> Result<(), JsError> {
    let whole = matched
        .captures
        .first()
        .copied()
        .flatten()
        .unwrap_or((matched.index, matched.index));
    let mut captures = [None; 9];
    for (index, slot) in captures.iter_mut().enumerate() {
        *slot = matched.captures.get(index + 1).copied().flatten();
    }
    let last_paren = if compiled.capturing_groups == 0 {
        None
    } else {
        matched
            .captures
            .get(compiled.capturing_groups)
            .copied()
            .flatten()
    };
    let realm = agent.current_realm()?;
    {
        let mut legacy = realm.regexp_legacy.borrow_mut();
        legacy.input = Some(input);
        legacy.source = Some(input);
        legacy.spans = LegacySpans {
            whole,
            captures,
            last_paren,
        };
        legacy.capturing_groups = compiled.capturing_groups;
    }
    // The realm is old and the statics are young; record the edge explicitly
    // (the cell is traced every cycle, but the barrier verifier requires the
    // old holder to be remembered).
    crux::heap::write_barrier_box(&*realm);
    Ok(())
}

/// The `lastIndex` read of RegExpBuiltinExec (spec 22.2.7.2 step 4): the own
/// data property when present, else the exact [[Get]], then ToLength. It runs
/// unconditionally, before the flags/pattern are read, so a `valueOf` that
/// recompiles the regexp is observable.
fn read_last_index(
    agent: &mut Agent,
    regexp: &Value,
    obj: &Handle<JsObject>,
) -> Result<(usize, bool), JsError> {
    let key = last_index_key();
    // Whether reading `lastIndex` may have run user code (a getter further up
    // the chain, or a `ToNumber` valueOf on a heap value). Only then can it
    // recompile the regexp, so the caller must re-read the program; an own
    // data property holding a primitive cannot.
    let (value, user_code) = match own_data_value(obj, &key)? {
        Some(value) => (
            value,
            matches!(value.kind(), ValueKind::Object(_) | ValueKind::Function(_)),
        ),
        // No own data property: the read may resolve a getter further up the
        // chain, so take the exact [[Get]].
        None => (get_property_key(agent, regexp, &key, *regexp)?, true),
    };
    Ok((to_length(to_number(&value)?) as usize, user_code))
}

/// The matching half of RegExpBuiltinExec (spec 22.2.7.2 steps 1-12): the
/// `lastIndex` protocol, the search, and the `lastIndex` write. It stops
/// before the result array, so a caller that keeps only a boolean does not
/// build one. `last_index` is the ToLength'd value the caller read BEFORE
/// choosing the pattern (a `valueOf` may recompile the regexp, so the read
/// and the pattern fetch must stay in that order).
fn regexp_builtin_match(
    obj: &Handle<JsObject>,
    last_index: usize,
    compiled: &regexp::Regex,
    flags: regexp::Flags,
    string: &JsString,
) -> Result<Option<MatchSpans>, JsError> {
    let input = string.as_slice();
    let Some((index, captures)) = regexp_exec_protocol(
        obj,
        flags,
        last_index,
        string.len(),
        |i| compiled.exec_at_checked(input, i),
        |i| compiled.search_at_checked(input, i),
        |start, captures| captures[0].map(|(_, end)| end).unwrap_or(start),
    )?
    else {
        return Ok(None);
    };
    Ok(Some(MatchSpans { captures, index }))
}

/// The `lastIndex` protocol of RegExpBuiltinExec (spec 22.2.7.2 steps 1-12)
/// around a match: the sticky attempt or the leftmost search, and the
/// `lastIndex` write. `last_index` is the ToLength'd value the caller read
/// before choosing the pattern (step 4 precedes the flag test, and a `valueOf`
/// may recompile the regexp, so the order is observable). `at`/`search` are the
/// two match shapes (with captures for `exec`, end-only for `test`) and `end`
/// reports the match end of whatever they returned.
fn regexp_budget_error(_: regexp::BudgetExceeded) -> JsError {
    JsError::new(
        ErrorKind::RangeError,
        "Regular expression is too complex".into(),
    )
}

#[allow(clippy::too_many_arguments)]
fn regexp_exec_protocol<M>(
    obj: &Handle<JsObject>,
    flags: regexp::Flags,
    last_index: usize,
    length: usize,
    at: impl FnOnce(usize) -> Result<Option<M>, regexp::BudgetExceeded>,
    search: impl FnOnce(usize) -> Result<Option<(usize, M)>, regexp::BudgetExceeded>,
    end: impl FnOnce(usize, &M) -> usize,
) -> Result<Option<(usize, M)>, JsError> {
    let mut last_index = last_index;
    let global = flags.g;
    let sticky = flags.y;
    if !global && !sticky {
        last_index = 0;
    }
    let matched = if sticky {
        if last_index > length {
            set_last_index(obj, 0.0)?;
            return Ok(None);
        }
        match at(last_index).map_err(regexp_budget_error)? {
            Some(m) => m,
            None => {
                set_last_index(obj, 0.0)?;
                return Ok(None);
            }
        }
    } else {
        // Leftmost search; the engine's leading-char prefilter skips
        // positions where no match can start.
        match search(last_index).map_err(regexp_budget_error)? {
            Some((index, m)) => {
                last_index = index;
                m
            }
            None => {
                if global {
                    set_last_index(obj, 0.0)?;
                }
                return Ok(None);
            }
        }
    };
    if global || sticky {
        let end_index = end(last_index, &matched);
        set_last_index(obj, end_index as f64)?;
    }
    Ok(Some((last_index, matched)))
}

/// The match result array (spec 22.2.7.2 step 13 onward). `input` is the
/// shared `Value::String` for the array's `input` property (and, via
/// [`update_legacy_statics`], the legacy statics' source): the caller roots it
/// for the duration of this call.
fn regexp_match_array(
    agent: &mut Agent,
    string: &JsString,
    input: Value,
    compiled: &regexp::Regex,
    flags: regexp::Flags,
    matched: &MatchSpans,
) -> Result<Value, JsError> {
    let result = &matched.captures;
    let last_index = matched.index;
    let has_indices = flags.d;
    let capturing_groups = compiled.capturing_groups;
    // The result array and the nested groups/indices objects are Rust locals
    // across every property define below, each of which allocates.
    let array = crate::builtins::array::array_create(agent, 0.0)?;
    let mut roots = crux::heap::RootScope::new();
    roots.root_box(array);
    array.dense_reserve_fresh(result.len());
    // Group 0 and each capture: `dense_append_fresh` pushes each element
    // straight into the array (which roots it as soon as it is stored), so
    // there is no Rust-heap staging `Vec` invisible to precise roots and no
    // per-element length mirror / generation bump; `publish_dense_length`
    // does those once after the fill. A `false` means the receiver no longer
    // has the fresh dense shape, so that element takes the exact define.
    for (i, capture) in result.iter().enumerate() {
        let value = match capture {
            Some((s, e)) => Value::String(Handle::new(substring(string, *s, *e))),
            None => Value::Undefined,
        };
        if !array.dense_append_fresh(i as u64, value) {
            array.create_data_property_index(i as u64, value)?;
        }
    }
    array.publish_dense_length();
    debug_assert_eq!(
        array.array_length_dense(),
        Some((capturing_groups + 1) as u64)
    );
    // The string keys are defined after the dense elements; observable
    // [[OwnPropertyKeys]] order is integer indices ascending first, then
    // strings in insertion order, so `index, input, groups, indices` is
    // unchanged regardless of when the dense run was filled.
    array.create_data_property_key(&match_index_key(), Value::Number(last_index as f64))?;
    array.create_data_property_key(&input_key(), input)?;
    // The `groups` object (only when the pattern has any GroupName). Keys
    // appear in source order; a duplicate name reports the last of its
    // groups that matched.
    let groups = if compiled.has_group_names {
        named_groups_object(compiled, string, result)?
    } else {
        Value::Undefined
    };
    roots.root_value(groups);
    array.create_data_property_key(&groups_key(), groups)?;
    // `d` flag: the indices array with named groups (spec MakeIndicesArray).
    if has_indices {
        let indices_obj = crate::builtins::array::array_create(agent, 0.0)?;
        roots.root_box(indices_obj);
        indices_obj.dense_reserve_fresh(result.len());
        for (i, capture) in result.iter().enumerate() {
            let pair = match capture {
                Some((s, e)) => pair_array(agent, *s, *e)?,
                None => Value::Undefined,
            };
            if !indices_obj.dense_append_fresh(i as u64, pair) {
                indices_obj.create_data_property_index(i as u64, pair)?;
            }
        }
        indices_obj.publish_dense_length();
        let groups_indices = if compiled.has_group_names {
            let groups_indices = JsObject::ordinary_object_create(None);
            roots.root_box(groups_indices);
            for name in &compiled.named_group_order {
                let pair = match last_named_span(compiled, result, name) {
                    Some((s, e)) => pair_array(agent, s, e)?,
                    None => Value::Undefined,
                };
                roots.root_value(pair);
                groups_indices
                    .create_data_property_key(&PropertyKey::from_utf16(&to_utf16(name)), pair)?;
            }
            Value::Object(groups_indices)
        } else {
            Value::Undefined
        };
        indices_obj.create_data_property_key(&groups_key(), groups_indices)?;
        array.create_data_property_key(&indices_key(), Value::Object(indices_obj))?;
    }
    Ok(Value::Object(array))
}

/// Materialize a match result's `groups` object: an ordinary object whose keys
/// are the pattern's named groups in source order, a duplicate name reporting
/// the last of its groups that matched. Shared by the result array and the
/// protocol's spans path.
fn named_groups_object(
    compiled: &regexp::Regex,
    string: &JsString,
    result: &[Option<(usize, usize)>],
) -> Result<Value, JsError> {
    let mut roots = crux::heap::RootScope::new();
    let groups_obj = JsObject::ordinary_object_create(None);
    roots.root_box(groups_obj);
    for name in &compiled.named_group_order {
        let value = match last_named_span(compiled, result, name) {
            Some((s, e)) => Value::String(Handle::new(substring(string, s, e))),
            None => Value::Undefined,
        };
        roots.root_value(value);
        groups_obj.create_data_property_key(&PropertyKey::from_utf16(&to_utf16(name)), value)?;
    }
    Ok(Value::Object(groups_obj))
}

fn pair_array(agent: &mut Agent, start: usize, end: usize) -> Result<Value, JsError> {
    let pair = crate::builtins::array::array_create(agent, 0.0)?;
    let mut roots = crux::heap::RootScope::new();
    roots.root_box(pair);
    pair.dense_reserve_fresh(2);
    for (i, bound) in [start, end].into_iter().enumerate() {
        let value = Value::Number(if bound == usize::MAX {
            f64::NAN
        } else {
            bound as f64
        });
        if !pair.dense_append_fresh(i as u64, value) {
            pair.create_data_property_index(i as u64, value)?;
        }
    }
    pair.publish_dense_length();
    Ok(Value::Object(pair))
}

/// The span of the last of `name`'s groups that matched, for the `groups`
/// object (spec: a duplicate name reports the last matching group).
fn last_named_span(
    compiled: &regexp::Regex,
    result: &[Option<(usize, usize)>],
    name: &[u32],
) -> Option<(usize, usize)> {
    compiled
        .named_groups
        .get(name)?
        .iter()
        .rev()
        .find_map(|&index| result[index])
}

fn substring(s: &JsString, from: usize, to: usize) -> JsString {
    let len = s.len();
    let from = from.min(len);
    let to = to.min(len).max(from);
    JsString::from_utf16(&s.as_slice()[from..to])
}

fn to_utf16(cps: &[u32]) -> Vec<u16> {
    let mut out = Vec::new();
    for &cp in cps {
        if cp <= 0xFFFF {
            out.push(cp as u16);
        } else {
            let x = cp - 0x10000;
            out.push(0xD800 + (x >> 10) as u16);
            out.push(0xDC00 + (x & 0x3FF) as u16);
        }
    }
    out
}

/// spec 22.2.5.1 RegExp.prototype.exec(string).
fn exec(agent: &mut Agent, this: &Value, args: &[Value]) -> Result<Value, JsError> {
    let string =
        crate::context::to_string(agent, &args.first().cloned().unwrap_or(Value::Undefined))?;
    match regexp_builtin_exec(agent, this, &string)? {
        Some(array) => Ok(array),
        None => Ok(Value::Null),
    }
}

/// spec 22.2.5.2 RegExp.prototype.test(string).
fn test(agent: &mut Agent, this: &Value, args: &[Value]) -> Result<Value, JsError> {
    // spec 22.2.6.16 step 2: only `Type(R) is Object` is required, and the
    // `exec` lookup is observable (spec 22.2.7.1 step 1) — a receiver with
    // its own `exec` serves the match.
    if !matches!(this.kind(), ValueKind::Object(_) | ValueKind::Function(_)) {
        return Err(JsError::new(
            ErrorKind::TypeError,
            "RegExp.prototype.test called on a non-object".into(),
        ));
    }
    let string =
        crate::context::to_string(agent, &args.first().cloned().unwrap_or(Value::Undefined))?;
    // Get(R, "exec") with the interned atom: the name is resolved on every
    // call, so a fresh `JsString` encode + intern would be fixed cost per test.
    let exec = get_property_key(
        agent,
        this,
        &PropertyKey::String(crux::string::exec_atom()),
        *this,
    )?;
    let builtin_exec = agent.current_realm()?.intrinsics.regexp_exec();
    if is_callable(&exec)
        && !builtin_exec.is_some_and(|intrinsic| crux::ops::same_value(&intrinsic, &exec))
    {
        let result =
            crate::function::call(agent, &exec, *this, &[Value::String(Handle::new(string))])?;
        return match result.kind() {
            ValueKind::Null => Ok(Value::Boolean(false)),
            ValueKind::Object(_) | ValueKind::Function(_) => Ok(Value::Boolean(true)),
            _ => Err(JsError::new(
                ErrorKind::TypeError,
                "RegExp exec must return an object or null".into(),
            )),
        };
    }
    // The builtin exec's match half only: `test` keeps the boolean, so the
    // result array — an array object, the `index`/`input`/`groups`
    // properties and a substring per capture — would be built and thrown
    // away. The `lastIndex` protocol is unchanged, because it lives in the
    // match half.
    let (obj, compiled, flags) = regexp_match_parts(agent, this)?;
    // spec 22.2.7.2 step 4 before the flag test: a `lastIndex` valueOf may
    // recompile the regexp, and the match must use the new program. Only a
    // read that could have run user code can recompile; otherwise the program
    // fetched above (after the receiver brand check) is still current.
    let (last_index, user_code) = read_last_index(agent, this, &obj)?;
    let (compiled, flags) = if user_code {
        let (_, compiled, flags) = regexp_match_parts(agent, this)?;
        (compiled, flags)
    } else {
        (compiled, flags)
    };
    let input = string.as_slice();
    let matched = regexp_exec_protocol(
        &obj,
        flags,
        last_index,
        string.len(),
        |i| compiled.match_end_at_checked(input, i),
        |i| compiled.search_end_at_checked(input, i),
        |_, end| *end,
    )?
    .is_some();
    Ok(Value::Boolean(matched))
}

/// spec 22.2.5.10 RegExp.prototype.toString: compose from Get(R, "source")
/// and Get(R, "flags") so overridden accessors are honored and the flags
/// come back in the canonical (sorted) order.
fn to_string_method(agent: &mut Agent, this: &Value, _args: &[Value]) -> Result<Value, JsError> {
    // spec 22.2.5.10 step 2: only `Type(R) is Object` is checked — any object
    // composes from its own `source`/`flags` (so `{}` renders
    // "/undefined/undefined" and %RegExp.prototype% "/"+"(?:)").
    if !matches!(this.kind(), ValueKind::Object(_) | ValueKind::Function(_)) {
        return Err(JsError::new(
            ErrorKind::TypeError,
            "RegExp.prototype.toString called on a non-object".into(),
        ));
    }
    // spec 22.2.5.10 steps 3-4: ToString(Get(R, "source")) runs to
    // completion before Get(R, "flags") — a proxy observes the order.
    let source = get_property_key(agent, this, &source_key(), *this)?;
    let source_text = crate::context::to_string(agent, &source)?;
    let flags = get_property_key(agent, this, &flags_key(), *this)?;
    let flags_text = crate::context::to_string(agent, &flags)?;
    let mut units = Vec::with_capacity(source_text.len() + flags_text.len() + 2);
    units.push(b'/' as u16);
    units.extend_from_slice(source_text.as_slice());
    units.push(b'/' as u16);
    units.extend_from_slice(flags_text.as_slice());
    Ok(Value::String(Handle::new(JsString::from_utf16(&units))))
}

/// EscapeRegExpPattern (spec 22.2.4.4): escape `/` and line terminators so
/// the literal round-trips; empty patterns render as `(?:)`. A slash that is
/// already part of an escape sequence is left alone.
/// The source getter's output: the original pattern text, with a literal
/// `/` outside an escape escaped, and lone surrogates preserved as raw code
/// units (a UTF-8 round-trip would replace them with U+FFFD).
fn escape_source(source: &JsString) -> Vec<u16> {
    if source.is_empty() {
        return "(?:)".encode_utf16().collect();
    }
    let units = source.as_slice();
    let mut out: Vec<u16> = Vec::with_capacity(units.len());
    let mut i = 0;
    // A `/` only needs escaping outside a character class: inside `[...]`
    // it cannot terminate the literal, and test262 pins `/[/]`'s source as
    // `[/]` while `/[\/]/` keeps its backslash.
    let mut in_class = false;
    // Whether the current unit follows an odd run of backslashes.
    let mut escaped = false;
    while i < units.len() {
        let u = units[i];
        match u {
            0x5B if !escaped => {
                in_class = true;
                out.push(u);
            }
            0x5D if !escaped => {
                in_class = false;
                out.push(u);
            }
            0x2F if !escaped && !in_class => out.extend_from_slice(&[b'\\' as u16, b'/' as u16]),
            // An escaped line terminator (`\` + LF, which the pattern
            // grammar reads as the LF itself) renders as the canonical
            // escape: the backslash that escaped it is replaced.
            0x0A | 0x0D | 0x2028 | 0x2029 => {
                if escaped {
                    out.pop();
                }
                match u {
                    0x0A => out.extend_from_slice(&[b'\\' as u16, b'n' as u16]),
                    0x0D => out.extend_from_slice(&[b'\\' as u16, b'r' as u16]),
                    0x2028 => {
                        out.extend_from_slice(&"\\u2028".encode_utf16().collect::<Vec<u16>>())
                    }
                    _ => out.extend_from_slice(&"\\u2029".encode_utf16().collect::<Vec<u16>>()),
                }
            }
            _ => out.push(u),
        }
        escaped = u == b'\\' as u16 && !escaped;
        i += 1;
    }
    out
}

/// The flag getters (spec 22.2.5.3-22.2.5.9, 22.2.5.14-15).
fn get_flag(agent: &mut Agent, this: &Value, name: &str) -> Result<Value, JsError> {
    // Fast path: a RegExp instance's flags are a Copy record, so the accessor
    // needs neither the full `RegExpState` clone (whose `flags_text` String is
    // a heap allocation) nor the %RegExp.prototype% identity check.
    if let ValueKind::Object(obj) = this.kind()
        && let Some(flags) = agent.regexp_flags(obj.id())
    {
        let value = match name {
            "global" => flags.g,
            "dotAll" => flags.s,
            "hasIndices" => flags.d,
            "ignoreCase" => flags.i,
            "multiline" => flags.m,
            "sticky" => flags.y,
            "unicode" => flags.u,
            "unicodeSets" => flags.v,
            _ => return Ok(Value::Undefined),
        };
        return Ok(Value::Boolean(value));
    }
    // spec: a receiver that is %RegExp.prototype% itself (no [[OriginalFlags]]
    // slot) returns undefined; any other object without the slot throws.
    if agent
        .current_realm()
        .ok()
        .and_then(|realm| realm.intrinsics.get(REGEXP_PROTO))
        .is_some_and(|proto| crux::ops::same_value(&proto, this))
    {
        return Ok(Value::Undefined);
    }
    Err(incompatible_receiver_error())
}

/// The eight flag properties in spec 22.2.5.14 order paired with the letter
/// each contributes to the `flags` string; interned once per process.
fn flag_entries() -> &'static [(char, crux::AtomId)] {
    use std::sync::OnceLock;
    static ENTRIES: OnceLock<[(char, crux::AtomId); 8]> = OnceLock::new();
    ENTRIES.get_or_init(|| {
        [
            ('d', "hasIndices"),
            ('g', "global"),
            ('i', "ignoreCase"),
            ('m', "multiline"),
            ('s', "dotAll"),
            ('u', "unicode"),
            ('v', "unicodeSets"),
            ('y', "sticky"),
        ]
        .map(|(flag, name)| (flag, crux::string::intern_utf8(name)))
    })
}

/// spec 22.2.5.14 RegExp.prototype.flags.
fn get_flags(agent: &mut Agent, this: &Value) -> Result<Value, JsError> {
    // spec 22.2.4.2: the flags getter composes by reading each flag property
    // via Get, in the spec order (hasIndices, global, ignoreCase, multiline,
    // dotAll, unicode, unicodeSets, sticky), so an overridden accessor or
    // own data property is honored.
    if !matches!(this.kind(), ValueKind::Object(_) | ValueKind::Function(_)) {
        return Err(JsError::new(
            ErrorKind::TypeError,
            "RegExp.prototype.flags called on a non-object".into(),
        ));
    }
    let mut text = String::new();
    for &(flag, atom) in flag_entries() {
        let value = match get_property_key(agent, this, &PropertyKey::String(atom), *this) {
            Ok(value) => value,
            // The built-in flag accessors reject receivers without
            // [[RegExpMatcher]]; %RegExp.prototype% and similar objects
            // report every flag as false (the flags getter returns "").
            Err(e)
                if e.kind == ErrorKind::TypeError
                    && e.message.contains("incompatible receiver") =>
            {
                Value::Undefined
            }
            Err(e) => return Err(e),
        };
        if to_boolean(&value) {
            text.push(flag);
        }
    }
    Ok(Value::String(Handle::new(JsString::from_utf8(&text))))
}

/// spec 22.2.5.13 RegExp.prototype.source.
fn get_source(agent: &mut Agent, this: &Value) -> Result<Value, JsError> {
    // Fast path: an instance's source is all the getter needs; the full state
    // clone would copy `flags_text` too.
    if let ValueKind::Object(obj) = this.kind()
        && let Some(source) = agent.regexp_source(obj.id())
    {
        let text = escape_source(&source);
        return Ok(Value::String(Handle::new(JsString::from_utf16(&text))));
    }
    // spec: %RegExp.prototype% itself reports "(?:)".
    if agent
        .current_realm()
        .ok()
        .and_then(|realm| realm.intrinsics.get(REGEXP_PROTO))
        .is_some_and(|proto| crux::ops::same_value(&proto, this))
    {
        return Ok(Value::String(Handle::new(JsString::from_utf8("(?:)"))));
    }
    Err(incompatible_receiver_error())
}

/// spec 22.2.7.1 RegExp.prototype[@@match](string).
fn symbol_match(agent: &mut Agent, this: &Value, args: &[Value]) -> Result<Value, JsError> {
    if !matches!(this.kind(), ValueKind::Object(_)) {
        return Err(JsError::new(
            ErrorKind::TypeError,
            "RegExp.prototype[Symbol.match] called on non-object".into(),
        ));
    }
    let string =
        crate::context::to_string(agent, &args.first().cloned().unwrap_or(Value::Undefined))?;
    // spec 22.2.7.4 steps 3-5: the flags come from Get(rx, "flags") (whose
    // accessor composes global/unicode/etc.); a non-global result returns
    // RegExpExec directly.
    let flags_value = get_property_key(agent, this, &flags_key(), *this)?;
    let flags = crate::context::to_string(agent, &flags_value)?;
    let global = flags.as_slice().contains(&(b'g' as u16));
    if !global {
        return match regexp_exec(agent, this, &string)? {
            Some(array) => Ok(array),
            None => Ok(Value::Null),
        };
    }
    let full_unicode =
        flags.as_slice().contains(&(b'u' as u16)) || flags.as_slice().contains(&(b'v' as u16));
    let this_obj = as_object(this).unwrap();
    set_last_index(&this_obj, 0.0)?;
    // The freshly-boxed match strings accumulate in a local Vec while the
    // next `regexp_exec`/`Handle::new` allocates.
    let mut roots = crux::heap::RootScope::new();
    let mut result: Vec<Value> = Vec::new();
    loop {
        match regexp_exec_outcome(agent, this, &string)? {
            ExecOutcome::Spans(None) | ExecOutcome::Custom(None) => break,
            ExecOutcome::Spans(Some(exec_spans)) => {
                let (start, end) = exec_spans
                    .spans
                    .captures
                    .first()
                    .copied()
                    .flatten()
                    .unwrap_or((exec_spans.spans.index, exec_spans.spans.index));
                let matched = substring(&string, start, end);
                let value = Value::String(Handle::new(matched));
                roots.root_value(value);
                result.push(value);
                if start == end {
                    let this_index = to_length(to_number(&get_property_key(
                        agent,
                        this,
                        &last_index_key(),
                        *this,
                    )?)?) as usize;
                    let next_index = simple_advance(&string, this_index, full_unicode);
                    set_last_index(&this_obj, next_index as f64)?;
                }
            }
            ExecOutcome::Custom(Some(array)) => {
                roots.root_value(array);
                let matched_value =
                    get_property_key(agent, &array, &PropertyKey::from_index(0), array)?;
                let matched = crate::context::to_string(agent, &matched_value)?;
                let value = Value::String(Handle::new(matched.clone()));
                roots.root_value(value);
                result.push(value);
                if matched.is_empty() {
                    let this_index = to_length(to_number(&get_property_key(
                        agent,
                        this,
                        &last_index_key(),
                        *this,
                    )?)?) as usize;
                    let next_index = simple_advance(&string, this_index, full_unicode);
                    set_last_index(&this_obj, next_index as f64)?;
                }
            }
        }
    }
    if result.is_empty() {
        return Ok(Value::Null);
    }
    array_from_values(agent, &result)
}

/// spec 22.2.7.6 RegExp.prototype[@@matchAll](string).
fn symbol_match_all(agent: &mut Agent, this: &Value, args: &[Value]) -> Result<Value, JsError> {
    if !matches!(this.kind(), ValueKind::Object(_)) {
        return Err(JsError::new(
            ErrorKind::TypeError,
            "RegExp.prototype[Symbol.matchAll] called on non-object".into(),
        ));
    }
    let string =
        crate::context::to_string(agent, &args.first().cloned().unwrap_or(Value::Undefined))?;
    // spec 22.2.7.6 steps 4-6: the matcher is a clone built through
    // SpeciesConstructor with the Get(rx, "flags") string; global/fullUnicode
    // for the iterator come from the flags string, never from the matcher's
    // own accessors.
    let realm = agent.current_realm()?;
    let default_ctor = realm
        .intrinsics
        .get(REGEXP)
        .ok_or_else(|| JsError::new(ErrorKind::TypeError, "%RegExp% is not defined".into()))?;
    let ctor = species_constructor(agent, this, default_ctor)?;
    let flags_value = get_property_key(agent, this, &flags_key(), *this)?;
    let flags = crate::context::to_string(agent, &flags_value)?;
    let global = flags.as_slice().contains(&(b'g' as u16));
    let full_unicode =
        flags.as_slice().contains(&(b'u' as u16)) || flags.as_slice().contains(&(b'v' as u16));
    let matcher = crate::function::construct(
        agent,
        &ctor,
        &[*this, Value::String(Handle::new(flags))],
        &ctor,
    )?;
    // The matcher is a Rust local across the lastIndex set and the iterator's
    // own allocation before the traced record stores it; a swept matcher makes
    // every later exec report an incompatible receiver.
    let mut roots = crux::heap::RootScope::new();
    roots.root_value(matcher);
    // The pinned fixtures keep the 2018 MatchAllIterator step: the initial
    // lastIndex is read and length-coerced here (a throwing valueOf
    // propagates from matchAll itself) and cached onto the matcher, so later
    // writes to the original regexp's lastIndex do not move the iterator
    // (`this-lastindex-cached.js`).
    let last_index = get_property_key(agent, this, &last_index_key(), *this)?;
    let last_index = to_length(to_number(&last_index)?);
    let matcher_obj = as_object(&matcher)
        .ok_or_else(|| JsError::new(ErrorKind::TypeError, "matcher is not an object".into()))?;
    set_last_index(&matcher_obj, last_index as f64)?;
    let proto = realm
        .intrinsics
        .get(STRING_ITERATOR)
        .and_then(|value| as_object(&value));
    let iterator = JsObject::ordinary_object_create(proto);
    agent.roots.regexp_string_iter_data.borrow_mut().insert(
        iterator.id(),
        (matcher, string, global, full_unicode, false),
    );
    Ok(Value::Object(iterator))
}

/// spec 22.2.7.4 RegExp.prototype[@@search](string).
fn symbol_search(agent: &mut Agent, this: &Value, args: &[Value]) -> Result<Value, JsError> {
    if !matches!(this.kind(), ValueKind::Object(_)) {
        return Err(JsError::new(
            ErrorKind::TypeError,
            "RegExp.prototype[Symbol.search] called on non-object".into(),
        ));
    }
    let string =
        crate::context::to_string(agent, &args.first().cloned().unwrap_or(Value::Undefined))?;
    // spec 22.2.7.4: preserve and restore lastIndex around the exec; the
    // restore is skipped when the exec itself throws (match-err fixtures).
    let previous = get_property_key(agent, this, &last_index_key(), *this)?;
    let this_obj = as_object(this).unwrap();
    if !crux::ops::same_value(&previous, &Value::Number(0.0)) {
        set_last_index(&this_obj, 0.0)?;
    }
    let result = regexp_exec(agent, this, &string)?;
    let current = get_property_key(agent, this, &last_index_key(), *this)?;
    if !crux::ops::same_value(&current, &previous) {
        let mut roots = crux::heap::RootScope::new();
        roots.root_value(previous);
        this_obj.set_key(&last_index_key(), previous, true)?;
    }
    match result {
        None => Ok(Value::Number(-1.0)),
        Some(array) => {
            let index = get_property_key(agent, &array, &match_index_key(), array)?;
            Ok(Value::Number(to_integer_or_infinity(to_number(&index)?)))
        }
    }
}

/// One `@@split` match: the spans of an intrinsic match, or an object returned
/// by a user-supplied `exec`.
enum SplitMatch {
    Spans(ExecSpans),
    Custom(Value),
}

/// AdvanceStringIndex for a splitter whose compiled program is known (or
/// `simple_advance` when a custom species returned an arbitrary object).
fn advance_split_index(
    compiled: &Option<std::rc::Rc<regexp::Regex>>,
    string: &JsString,
    index: usize,
    unicode: bool,
) -> usize {
    match compiled {
        Some(compiled) => compiled.advance_string_index(string.as_slice(), index),
        None => simple_advance(string, index, unicode),
    }
}

/// spec 22.2.7.5 RegExp.prototype[@@split](string, limit).
fn symbol_split(agent: &mut Agent, this: &Value, args: &[Value]) -> Result<Value, JsError> {
    if !matches!(this.kind(), ValueKind::Object(_)) {
        return Err(JsError::new(
            ErrorKind::TypeError,
            "RegExp.prototype[Symbol.split] called on non-object".into(),
        ));
    }
    let string =
        crate::context::to_string(agent, &args.first().cloned().unwrap_or(Value::Undefined))?;
    // spec 22.2.7.15 steps 4-10: the splitter is a sticky clone built through
    // SpeciesConstructor; the flags come from Get(rx, "flags") so a custom
    // flags property or getter is honored. The splitter must be constructed
    // before the limit is coerced: a side-effectful ToUint32 (e.g. a
    // valueOf that recompiles rx) must not change the splitter's pattern
    // (toint32-limit-recompiles-source.js).
    let realm = agent.current_realm()?;
    let default_ctor = realm
        .intrinsics
        .get(REGEXP)
        .ok_or_else(|| JsError::new(ErrorKind::TypeError, "%RegExp% is not defined".into()))?;
    let ctor = species_constructor(agent, this, default_ctor)?;
    let flags_value = get_property_key(agent, this, &flags_key(), *this)?;
    let flags = crate::context::to_string(agent, &flags_value)?;
    let unicode_matching =
        flags.as_slice().contains(&(b'u' as u16)) || flags.as_slice().contains(&(b'v' as u16));
    let mut new_flags = flags.as_slice().to_vec();
    if !new_flags.contains(&(b'y' as u16)) {
        new_flags.push(b'y' as u16);
    }
    let splitter = crate::function::construct(
        agent,
        &ctor,
        &[
            *this,
            Value::String(Handle::new(JsString::from_utf16(&new_flags))),
        ],
        &ctor,
    )?;
    let mut roots = crux::heap::RootScope::new();
    roots.root_value(splitter);
    let limit = args.get(1).cloned().unwrap_or(Value::Undefined);
    let lim = if matches!(limit.kind(), ValueKind::Undefined) {
        u32::MAX
    } else {
        to_uint32(to_number(&limit)?)
    };
    let mut array: Vec<Value> = Vec::new();
    // The split segments/captures accumulate in a local Vec while the next
    // exec/substring boxes.
    let size = string.len();
    if lim == 0 {
        return array_from_values(agent, &[]);
    }
    if string.is_empty() {
        let matched = !matches!(
            regexp_exec_outcome(agent, &splitter, &string)?,
            ExecOutcome::Spans(None) | ExecOutcome::Custom(None)
        );
        if matched {
            return array_from_values(agent, &[]);
        }
        return array_from_values(agent, &[Value::String(Handle::new(string))]);
    }
    let splitter_compiled = regexp_match_parts(agent, &splitter)
        .ok()
        .map(|(_, compiled, _)| compiled);
    let mut last_match_end = 0usize;
    let mut search_index = last_match_end;
    while search_index < size {
        if let Some(splitter_obj) = as_object(&splitter) {
            set_last_index(&splitter_obj, search_index as f64)?;
        }
        let matched = match regexp_exec_outcome(agent, &splitter, &string)? {
            ExecOutcome::Spans(None) | ExecOutcome::Custom(None) => None,
            ExecOutcome::Spans(Some(exec_spans)) => Some(SplitMatch::Spans(exec_spans)),
            ExecOutcome::Custom(Some(result)) => {
                roots.root_value(result);
                Some(SplitMatch::Custom(result))
            }
        };
        let Some(matched) = matched else {
            search_index =
                advance_split_index(&splitter_compiled, &string, search_index, unicode_matching);
            continue;
        };
        let match_end_value = get_property_key(agent, &splitter, &last_index_key(), splitter)?;
        let match_end = (to_length(to_number(&match_end_value)?) as usize).min(size);
        if match_end == last_match_end {
            search_index =
                advance_split_index(&splitter_compiled, &string, search_index, unicode_matching);
            continue;
        }
        let segment = substring(&string, last_match_end, search_index);
        let value = Value::String(Handle::new(segment));
        roots.root_value(value);
        array.push(value);
        if array.len() == lim as usize {
            return array_from_values(agent, &array);
        }
        last_match_end = match_end;
        match matched {
            SplitMatch::Spans(exec_spans) => {
                let captures_count = exec_spans.spans.captures.len().saturating_sub(1);
                for i in 1..=captures_count {
                    let capture = match exec_spans.spans.captures.get(i).copied().flatten() {
                        Some((s, e)) => Value::String(Handle::new(substring(&string, s, e))),
                        None => Value::Undefined,
                    };
                    roots.root_value(capture);
                    array.push(capture);
                    if array.len() == lim as usize {
                        return array_from_values(agent, &array);
                    }
                }
            }
            SplitMatch::Custom(match_result) => {
                let result_length = array_length(agent, &match_result)?;
                let captures_count = result_length.saturating_sub(1);
                for i in 1..=captures_count {
                    let capture = get_property_key(
                        agent,
                        &match_result,
                        &PropertyKey::from_index(i as u64),
                        match_result,
                    )?;
                    roots.root_value(capture);
                    array.push(capture);
                    if array.len() == lim as usize {
                        return array_from_values(agent, &array);
                    }
                }
            }
        }
        search_index = last_match_end;
    }
    let tail = substring(&string, last_match_end, size);
    let value = Value::String(Handle::new(tail));
    roots.root_value(value);
    array.push(value);
    array_from_values(agent, &array)
}

/// The outcome of one RegExpExec call for the protocol loops: the intrinsic
/// path's match spans (no result array is built), or a user-supplied `exec`'s
/// result (which the protocol reads through generic property gets).
enum ExecOutcome {
    /// The intrinsic path: `Some` on a match, `None` on a failed match.
    Spans(Option<ExecSpans>),
    /// A user-supplied `exec`: `None` when it returned null.
    Custom(Option<Value>),
}

/// RegExpExec (spec 22.2.6.2.1) with the intrinsic fast path: when `exec`
/// resolves to the realm's %RegExp.prototype.exec%, run RegExpBuiltinExec
/// without building the result array. The `Get(R, "exec")` is always performed
/// (observable even on the intrinsic path), and a custom `exec` is called and
/// validated exactly as `regexp_exec` does.
fn regexp_exec_outcome(
    agent: &mut Agent,
    rx: &Value,
    string: &JsString,
) -> Result<ExecOutcome, JsError> {
    let exec = get_property_key(agent, rx, &exec_key(), *rx)?;
    if is_callable(&exec) {
        let builtin_exec = agent.current_realm()?.intrinsics.regexp_exec();
        if !builtin_exec.is_some_and(|intrinsic| crux::ops::same_value(&intrinsic, &exec)) {
            let result = crate::function::call(
                agent,
                &exec,
                *rx,
                &[Value::String(Handle::new(string.clone()))],
            )?;
            return match result.kind() {
                ValueKind::Null => Ok(ExecOutcome::Custom(None)),
                ValueKind::Object(_) | ValueKind::Function(_) => {
                    Ok(ExecOutcome::Custom(Some(result)))
                }
                _ => Err(JsError::new(
                    ErrorKind::TypeError,
                    "RegExp exec must return an object or null".into(),
                )),
            };
        }
    }
    Ok(ExecOutcome::Spans(regexp_builtin_exec_spans(
        agent, rx, string,
    )?))
}

/// RegExpExec (spec 22.2.6.2.1): call the `exec` method when present, else
/// RegExpBuiltinExec.
fn regexp_exec(agent: &mut Agent, rx: &Value, string: &JsString) -> Result<Option<Value>, JsError> {
    let exec = get_property_key(agent, rx, &exec_key(), *rx)?;
    if is_callable(&exec) {
        // The builtin exec's only work is RegExpBuiltinExec (the string is
        // already coerced in every caller), so call it directly instead of
        // going through the call funnel and rebuilding the argument string.
        let builtin_exec = agent.current_realm()?.intrinsics.regexp_exec();
        if !builtin_exec.is_some_and(|intrinsic| crux::ops::same_value(&intrinsic, &exec)) {
            let result = crate::function::call(
                agent,
                &exec,
                *rx,
                &[Value::String(Handle::new(string.clone()))],
            )?;
            return match result.kind() {
                ValueKind::Null => Ok(None),
                ValueKind::Object(_) | ValueKind::Function(_) => Ok(Some(result)),
                _ => Err(JsError::new(
                    ErrorKind::TypeError,
                    "RegExp exec must return an object or null".into(),
                )),
            };
        }
    }
    regexp_builtin_exec(agent, rx, string)
}

/// SpeciesConstructor (spec 7.3.24): the exemplar's `constructor`, then its
/// `[Symbol.species]` (a null/undefined species means the constructor
/// itself).
fn species_constructor(
    agent: &mut Agent,
    exemplar: &Value,
    default_ctor: Value,
) -> Result<Value, JsError> {
    let ctor = get_property_key(agent, exemplar, &constructor_key(), *exemplar)?;
    if matches!(ctor.kind(), ValueKind::Undefined) {
        return Ok(default_ctor);
    }
    if !is_constructor(&ctor) && !is_callable(&ctor) && !matches!(ctor.kind(), ValueKind::Object(_))
    {
        return Err(JsError::new(
            ErrorKind::TypeError,
            "constructor is not an object".into(),
        ));
    }
    let species_key = PropertyKey::Symbol(crux::symbol::well_known("species"));
    let species = get_property_key(agent, &ctor, &species_key, ctor)?;
    match species.kind() {
        // The pinned fixtures follow the ES6 text: a null/undefined species
        // falls back to the default constructor (an inherited `constructor`
        // like %Object% must not become the splitter's constructor).
        ValueKind::Null | ValueKind::Undefined => Ok(default_ctor),
        _ if crate::function::is_constructor(agent, &species) => Ok(species),
        _ => Err(JsError::new(
            ErrorKind::TypeError,
            "species is not a constructor".into(),
        )),
    }
}

/// AdvanceStringIndex (spec 22.2.6.2.5) for a splitter without a compiled
/// regex (a custom species may return an arbitrary object).
fn simple_advance(string: &JsString, index: usize, unicode: bool) -> usize {
    if index >= string.len() {
        return index + 1;
    }
    let unit = string.as_slice()[index];
    if unicode
        && (0xD800..=0xDBFF).contains(&unit)
        && let Some(&next) = string.as_slice().get(index + 1)
        && (0xDC00..=0xDFFF).contains(&next)
    {
        return index + 2;
    }
    index + 1
}

fn to_integer_or_infinity(n: f64) -> f64 {
    if n.is_nan() || n == 0.0 {
        0.0
    } else if n.is_infinite() {
        n
    } else {
        n.trunc()
    }
}

fn array_from_values(agent: &Agent, values: &[Value]) -> Result<Value, JsError> {
    crate::builtins::array::array_from_values(agent, values)
}

/// One collected `@@replace` match: the spans of an intrinsic match, or an
/// object returned by a user-supplied `exec`.
enum ReplaceHit {
    Spans(ExecSpans),
    Value(Value),
}

/// spec 22.2.7.3 RegExp.prototype[@@replace](string, replaceValue).
fn symbol_replace(agent: &mut Agent, this: &Value, args: &[Value]) -> Result<Value, JsError> {
    if !matches!(this.kind(), ValueKind::Object(_)) {
        return Err(JsError::new(
            ErrorKind::TypeError,
            "RegExp.prototype[Symbol.replace] called on non-object".into(),
        ));
    }
    let string =
        crate::context::to_string(agent, &args.first().cloned().unwrap_or(Value::Undefined))?;
    let replace_value = args.get(1).cloned().unwrap_or(Value::Undefined);
    let functional = is_callable(&replace_value);
    let replace_text = if functional {
        None
    } else {
        Some(crate::context::to_string(agent, &replace_value)?)
    };
    // spec 22.2.7.3 steps 6-11: the flags come from Get(rx, "flags"); a
    // global rx is reset to lastIndex 0 before the exec loop.
    let flags_value = get_property_key(agent, this, &flags_key(), *this)?;
    let flags = crate::context::to_string(agent, &flags_value)?;
    let global = flags.as_slice().contains(&(b'g' as u16));
    let full_unicode =
        flags.as_slice().contains(&(b'u' as u16)) || flags.as_slice().contains(&(b'v' as u16));
    let string_length = string.len();
    if global {
        let obj = as_object(this).unwrap();
        set_last_index(&obj, 0.0)?;
    }
    // spec 22.2.7.3 steps 10-16: collect every match first, then apply the
    // replacements. A replacer (or an accessor) that mutates `lastIndex` or
    // recompiles the RegExp therefore cannot change the match set; replacing
    // inline would re-exec from the reset index and never terminate.
    let mut roots = crux::heap::RootScope::new();
    roots.root_value(replace_value);
    let mut results: Vec<ReplaceHit> = Vec::new();
    loop {
        match regexp_exec_outcome(agent, this, &string)? {
            ExecOutcome::Spans(None) | ExecOutcome::Custom(None) => break,
            ExecOutcome::Spans(Some(exec_spans)) => {
                if global {
                    let (start, end) = exec_spans
                        .spans
                        .captures
                        .first()
                        .copied()
                        .flatten()
                        .unwrap_or((exec_spans.spans.index, exec_spans.spans.index));
                    if start == end {
                        let this_index = to_length(to_number(&get_property_key(
                            agent,
                            this,
                            &last_index_key(),
                            *this,
                        )?)?) as usize;
                        let next_index = simple_advance(&string, this_index, full_unicode);
                        let obj = as_object(this).unwrap();
                        set_last_index(&obj, next_index as f64)?;
                    }
                }
                results.push(ReplaceHit::Spans(exec_spans));
                if !global {
                    break;
                }
            }
            ExecOutcome::Custom(Some(result)) => {
                roots.root_value(result);
                if global {
                    let matched_value =
                        get_property_key(agent, &result, &PropertyKey::from_index(0), result)?;
                    let matched = crate::context::to_string(agent, &matched_value)?;
                    if matched.is_empty() {
                        let this_index = to_length(to_number(&get_property_key(
                            agent,
                            this,
                            &last_index_key(),
                            *this,
                        )?)?) as usize;
                        let next_index = simple_advance(&string, this_index, full_unicode);
                        let obj = as_object(this).unwrap();
                        set_last_index(&obj, next_index as f64)?;
                    }
                }
                results.push(ReplaceHit::Value(result));
                if !global {
                    break;
                }
            }
        }
    }
    let plain_replacement = !functional
        && replace_text
            .as_ref()
            .is_some_and(|text| !text.as_slice().contains(&(b'$' as u16)));
    let source = string.as_slice();
    let mut accumulated: Vec<u16> = Vec::new();
    if plain_replacement && replace_text.as_ref().is_some_and(|text| text.is_empty()) {
        // Deleting matched spans can only shrink the input, so an empty plain
        // replacement cannot exceed the input length.
        accumulated.reserve(string_length);
    }
    let mut next_source_position = 0usize;
    for hit in results {
        // A plain literal replacement on the intrinsic spans path has nothing
        // observable to build: skip the matched string, captures vector,
        // named-groups object, and GetSubstitution result. The per-append
        // `append_units` checks still enforce the string-length limit.
        if plain_replacement
            && let Some(text) = replace_text.as_ref()
            && let ReplaceHit::Spans(exec_spans) = &hit
        {
            let spans = &exec_spans.spans;
            let (start, end) = spans
                .captures
                .first()
                .copied()
                .flatten()
                .unwrap_or((spans.index, spans.index));
            let position = spans.index.clamp(0, string_length);
            let match_length = end.saturating_sub(start);
            if position >= next_source_position {
                let from = next_source_position.min(string_length);
                let to = position.min(string_length).max(from);
                append_units(&mut accumulated, &source[from..to])?;
                append_units(&mut accumulated, text.as_slice())?;
                next_source_position = position + match_length;
            }
            continue;
        }
        // spec 22.2.7.3 step 10: LengthOfArrayLike reads `length` before the
        // `0`/`index`/capture/`groups` accesses (the trace fixtures observe
        // this order on an accessor-bearing result). On the intrinsic path the
        // result array is internal and never user-visible, so those reads are
        // the spans, in the same order: matched string, index, captures,
        // groups.
        let (matched, position, captures, named_captures) = match hit {
            ReplaceHit::Spans(exec_spans) => {
                let spans = &exec_spans.spans;
                let (start, end) = spans
                    .captures
                    .first()
                    .copied()
                    .flatten()
                    .unwrap_or((spans.index, spans.index));
                let matched = substring(&string, start, end);
                let position = spans.index.clamp(0, string_length);
                let captures_count = spans.captures.len().saturating_sub(1);
                let mut captures: Vec<Value> = Vec::new();
                for i in 1..=captures_count {
                    let capture = match spans.captures.get(i).copied().flatten() {
                        Some((s, e)) => Value::String(Handle::new(substring(&string, s, e))),
                        None => Value::Undefined,
                    };
                    roots.root_value(capture);
                    captures.push(capture);
                }
                let named_captures = if exec_spans.compiled.has_group_names {
                    let groups =
                        named_groups_object(&exec_spans.compiled, &string, &spans.captures)?;
                    roots.root_value(groups);
                    groups
                } else {
                    Value::Undefined
                };
                (matched, position, captures, named_captures)
            }
            ReplaceHit::Value(result) => {
                let result_length = array_length(agent, &result)?;
                let captures_count = result_length.saturating_sub(1);
                let matched_value =
                    get_property_key(agent, &result, &PropertyKey::from_index(0), result)?;
                let matched = crate::context::to_string(agent, &matched_value)?;
                let position_value = to_number(&get_property_key(
                    agent,
                    &result,
                    &match_index_key(),
                    result,
                )?)?;
                let position = to_integer_or_infinity(position_value);
                let position = if position.is_finite() {
                    (position as usize).clamp(0, string_length)
                } else if position < 0.0 {
                    0
                } else {
                    string_length
                };
                let mut captures: Vec<Value> = Vec::new();
                for i in 1..=captures_count {
                    let capture = get_property_key(
                        agent,
                        &result,
                        &PropertyKey::from_index(i as u64),
                        result,
                    )?;
                    roots.root_value(capture);
                    captures.push(capture);
                }
                let named_captures = get_property_key(agent, &result, &groups_key(), result)?;
                roots.root_value(named_captures);
                (matched, position, captures, named_captures)
            }
        };
        let match_length = matched.len();
        let replacement_string = if functional {
            let mut replacer_args = vec![Value::String(Handle::new(matched.clone()))];
            replacer_args.extend(captures);
            replacer_args.push(Value::Number(position as f64));
            replacer_args.push(Value::String(Handle::new(string.clone())));
            if !matches!(named_captures.kind(), ValueKind::Undefined) {
                replacer_args.push(named_captures);
            }
            roots.root_slice(&replacer_args);
            let called =
                crate::function::call(agent, &replace_value, Value::Undefined, &replacer_args)?;
            crate::context::to_string(agent, &called)?
        } else {
            let named = if matches!(named_captures.kind(), ValueKind::Undefined) {
                None
            } else {
                Some(crate::context::to_object(agent, &named_captures)?)
            };
            let text = match replace_text.as_ref() {
                Some(text) => text,
                None => &JsString::from_utf8(""),
            };
            crate::builtins::string::get_substitution_public(
                agent, &matched, &string, position, &captures, named, text,
            )?
        };
        if position >= next_source_position {
            let from = next_source_position.min(string_length);
            let to = position.min(string_length).max(from);
            append_units(&mut accumulated, &source[from..to])?;
            append_units(&mut accumulated, replacement_string.as_slice())?;
            next_source_position = position + match_length;
        }
    }
    if next_source_position < string_length {
        let from = next_source_position.min(string_length);
        append_units(&mut accumulated, &source[from..string_length])?;
    }
    Ok(Value::String(Handle::new(JsString::from_utf16(
        &accumulated,
    ))))
}

fn array_length(agent: &mut Agent, value: &Value) -> Result<usize, JsError> {
    let length = get_property_key(agent, value, &length_key(), *value)?;
    Ok(to_length(to_number(&length)?) as usize)
}

/// spec 22.2.6.2.1 %RegExpStringIteratorPrototype%.next.
fn string_iterator_next(
    agent: &mut Agent,
    this: &Value,
    _args: &[Value],
) -> Result<Value, JsError> {
    let ValueKind::Object(obj) = this.kind() else {
        return Err(JsError::new(
            ErrorKind::TypeError,
            "%RegExpStringIteratorPrototype%.next called on an incompatible receiver".into(),
        ));
    };
    let Some(entry) = agent
        .roots
        .regexp_string_iter_data
        .borrow()
        .get(&obj.id())
        .cloned()
    else {
        return Err(JsError::new(
            ErrorKind::TypeError,
            "%RegExpStringIteratorPrototype%.next called on an incompatible receiver".into(),
        ));
    };
    let (regexp, string, global, full_unicode, done) = entry;
    if done {
        return iter_result(Value::Undefined, true);
    }
    if !global
        && let Some(e) = agent
            .roots
            .regexp_string_iter_data
            .borrow_mut()
            .get_mut(&obj.id())
    {
        e.4 = true;
    }
    // spec 22.2.8.2 steps 8-10: RegExpExec (the custom exec method wins), and
    // a global iterator with an empty match advances lastIndex past it.
    let result = regexp_exec(agent, &regexp, &string)?;
    match result {
        Some(array) => {
            if global {
                let matched_value =
                    get_property_key(agent, &array, &PropertyKey::from_index(0), array)?;
                let matched = crate::context::to_string(agent, &matched_value)?;
                if matched.is_empty() {
                    let this_index = to_length(to_number(&get_property_key(
                        agent,
                        &regexp,
                        &last_index_key(),
                        regexp,
                    )?)?) as usize;
                    let next_index = simple_advance(&string, this_index, full_unicode);
                    if let Some(rx_obj) = as_object(&regexp) {
                        set_last_index(&rx_obj, next_index as f64)?;
                    }
                }
            }
            iter_result(array, false)
        }
        None => {
            if let Some(e) = agent
                .roots
                .regexp_string_iter_data
                .borrow_mut()
                .get_mut(&obj.id())
            {
                e.4 = true;
            }
            iter_result(Value::Undefined, true)
        }
    }
}

/// CreateIterResultObject (spec 7.4.9).
fn iter_result(value: Value, done: bool) -> Result<Value, JsError> {
    let mut roots = crux::heap::RootScope::new();
    roots.root_value(value);
    let object = JsObject::ordinary_object_create(None);
    roots.root_box(object);
    object.create_data_property_key(&value_key(), value)?;
    object.create_data_property_key(&done_key(), Value::Boolean(done))?;
    Ok(Value::Object(object))
}

/// spec 22.2.4.3 RegExp.escape(string).
fn escape(_agent: &mut Agent, _this: &Value, args: &[Value]) -> Result<Value, JsError> {
    let value = args.first().cloned().unwrap_or(Value::Undefined);
    if !matches!(value.kind(), ValueKind::String(_)) {
        return Err(JsError::new(
            ErrorKind::TypeError,
            "RegExp.escape expects a string".into(),
        ));
    }
    let text = to_string(&value)?;
    let escaped = regexp::escape::escape(text.as_slice());
    Ok(Value::String(Handle::new(JsString::from_utf8(&escaped))))
}

/// Install the RegExp intrinsics and the global `RegExp` binding.
pub fn install(realm: &Handle<Realm>) -> Result<(), JsError> {
    let object_proto = realm
        .intrinsics
        .get("%Object.prototype%")
        .and_then(|value| as_object(&value));
    let regexp_proto = JsObject::ordinary_object_create(object_proto);
    let mut roots = crux::heap::RootScope::new();
    roots.root_box(regexp_proto);
    let regexp_proto_value = Value::Object(regexp_proto);

    let regexp_ctor = Function::create_builtin(
        Some(JsString::from_utf8("RegExp")),
        2,
        placeholder("RegExp"),
        Some(Box::new(placeholder("RegExp"))),
        None,
    )?;
    roots.root_box(regexp_ctor);
    let regexp_ctor_value = Value::Function(regexp_ctor);

    realm.intrinsics.define(REGEXP, regexp_ctor_value);
    realm.intrinsics.define(REGEXP_PROTO, regexp_proto_value);

    regexp_ctor.define_property(
        &JsString::from_utf8("prototype"),
        &PropertyDescriptor {
            value: Some(regexp_proto_value),
            writable: Some(false),
            get: None,
            set: None,
            enumerable: Some(false),
            configurable: Some(false),
        },
    )?;
    regexp_proto.define_property(
        &JsString::from_utf8("constructor"),
        &PropertyDescriptor {
            value: Some(regexp_ctor_value),
            writable: Some(true),
            get: None,
            set: None,
            enumerable: Some(false),
            configurable: Some(true),
        },
    )?;

    // spec 22.2.4.5: get RegExp [ @@species ] — an accessor on the
    // constructor returning `this` (the split/matchAll cloning consults it).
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
    regexp_ctor.define_property_key(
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

    // RegExp.escape (spec 22.2.4.3).
    let escape_func = Function::create_builtin(
        Some(JsString::from_utf8("escape")),
        1,
        placeholder("escape"),
        None,
        None,
    )?;
    realm
        .intrinsics
        .define(ESCAPE, Value::Function(escape_func));
    regexp_ctor.define_property(
        &JsString::from_utf8("escape"),
        &PropertyDescriptor {
            value: Some(Value::Function(escape_func)),
            writable: Some(true),
            get: None,
            set: None,
            enumerable: Some(false),
            configurable: Some(true),
        },
    )?;

    // The prototype methods.
    let methods: [(&str, &str, u64); 4] = [
        ("exec", EXEC, 1),
        ("test", TEST, 1),
        ("toString", TO_STRING, 0),
        ("compile", COMPILE, 2),
    ];
    for (name, key, length) in methods {
        let func = Function::create_builtin(
            Some(JsString::from_utf8(name)),
            length,
            placeholder(name),
            None,
            None,
        )?;
        realm.intrinsics.define(key, Value::Function(func));
        regexp_proto.define_property(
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

    // The flag accessors (data-property getters).
    let accessors: [(&str, &str); 10] = [
        ("source", GET_SOURCE),
        ("flags", GET_FLAGS),
        ("global", GET_GLOBAL),
        ("dotAll", GET_DOT_ALL),
        ("hasIndices", GET_HAS_INDICES),
        ("ignoreCase", GET_IGNORE_CASE),
        ("multiline", GET_MULTILINE),
        ("sticky", GET_STICKY),
        ("unicode", GET_UNICODE),
        ("unicodeSets", GET_UNICODE_SETS),
    ];
    for (name, key) in accessors {
        let getter = Function::create_builtin(
            Some(JsString::from_utf8(&format!("get {name}"))),
            0,
            placeholder("get"),
            None,
            None,
        )?;
        realm.intrinsics.define(key, Value::Function(getter));
        regexp_proto.define_property(
            &JsString::from_utf8(name),
            &PropertyDescriptor {
                value: None,
                writable: None,
                get: Some(Value::Function(getter)),
                set: None,
                enumerable: Some(false),
                configurable: Some(true),
            },
        )?;
    }

    // Annex B.2.5.2: the legacy RegExp static accessors. Each named accessor
    // shares its getter (and input's setter) with a `$`-alias; only `input`
    // has a setter (SetLegacyRegExpStaticProperty). GetLegacyRegExpStatic-
    // Property throws unless the receiver is %RegExp% itself; with no match
    // state the slots read as undefined (the annexB fixtures only assert the
    // descriptors and the receiver TypeError).
    let install_legacy = |realm: &Handle<Realm>,
                          ctor: &Handle<Function>,
                          name: &str,
                          alias: &str,
                          with_setter: bool|
     -> Result<(), JsError> {
        let getter = Function::create_builtin(
            Some(JsString::from_utf8(&format!("get {name}"))),
            0,
            placeholder("legacy"),
            None,
            None,
        )?;
        realm
            .intrinsics
            .define(&format!("%RegExp.legacy.{name}%"), Value::Function(getter));
        let setter = if with_setter {
            let setter = Function::create_builtin(
                Some(JsString::from_utf8(&format!("set {name}"))),
                1,
                placeholder("legacy"),
                None,
                None,
            )?;
            realm.intrinsics.define(
                &format!("%RegExp.legacy.{name}.set%"),
                Value::Function(setter),
            );
            Some(setter)
        } else {
            None
        };
        let mut properties = vec![name];
        if !alias.is_empty() {
            properties.push(alias);
        }
        for property in properties {
            ctor.define_property(
                &JsString::from_utf8(property),
                &PropertyDescriptor {
                    value: None,
                    writable: None,
                    get: Some(Value::Function(getter)),
                    set: setter.map(Value::Function).or(Some(Value::Undefined)),
                    enumerable: Some(false),
                    configurable: Some(true),
                },
            )?;
        }
        Ok(())
    };
    install_legacy(realm, &regexp_ctor, "input", "$_", true)?;
    install_legacy(realm, &regexp_ctor, "lastMatch", "$&", false)?;
    install_legacy(realm, &regexp_ctor, "lastParen", "$+", false)?;
    install_legacy(realm, &regexp_ctor, "leftContext", "$\u{60}", false)?;
    install_legacy(realm, &regexp_ctor, "rightContext", "$'", false)?;
    for index in 1..=9u32 {
        install_legacy(realm, &regexp_ctor, &format!("${index}"), "", false)?;
    }

    // The symbol methods.
    let symbol_methods: [(&str, &str, u64); 5] = [
        ("@@match", MATCH, 1),
        ("@@matchAll", MATCH_ALL, 1),
        ("@@replace", REPLACE, 2),
        ("@@search", SEARCH, 1),
        ("@@split", SPLIT, 2),
    ];
    for (symbol_name, key, length) in symbol_methods {
        let name = format!("[Symbol.{}]", symbol_name.trim_start_matches("@@"));
        let func = Function::create_builtin(
            Some(JsString::from_utf8(&name)),
            length,
            placeholder("symbol"),
            None,
            None,
        )?;
        realm.intrinsics.define(key, Value::Function(func));
        let symbol_key = PropertyKey::Symbol(crux::symbol::well_known(
            symbol_name.trim_start_matches("@@"),
        ));
        regexp_proto.define_property_key(
            &symbol_key,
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

    // The `@@toStringTag` of RegExp.prototype was removed from the spec
    // (RegExp is branded via [[RegExpMatcher]] in Object.prototype.toString).

    // %RegExpStringIteratorPrototype% (spec 22.2.6.2).
    let iterator_proto = JsObject::ordinary_object_create(object_proto);
    let iterator_proto_value = Value::Object(iterator_proto);
    realm
        .intrinsics
        .define(STRING_ITERATOR, iterator_proto_value);
    let next_func = Function::create_builtin(
        Some(JsString::from_utf8("next")),
        0,
        placeholder("next"),
        None,
        None,
    )?;
    realm
        .intrinsics
        .define(STRING_ITERATOR_NEXT, Value::Function(next_func));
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
                "RegExp String Iterator",
            )))),
            writable: Some(false),
            get: None,
            set: None,
            enumerable: Some(false),
            configurable: Some(true),
        },
    )?;

    realm.global_object.define_property_or_throw(
        &JsString::from_utf8("RegExp"),
        &PropertyDescriptor {
            value: Some(regexp_ctor_value),
            writable: Some(true),
            get: None,
            set: None,
            enumerable: Some(false),
            configurable: Some(true),
        },
    )?;
    Ok(())
}

/// The RegExp members that need the agent, dispatched by intrinsic identity.
pub fn dispatch_call(
    agent: &mut Agent,
    callee: &Value,
    this: &Value,
    args: &[Value],
) -> Option<Result<Value, JsError>> {
    let realm = agent.current_realm().ok()?;
    let intrinsics = &realm.intrinsics;
    // RegExp(...) called as a function: NewTarget is undefined; the
    // constructor resolves %RegExp% for allocation.
    if intrinsics.get(REGEXP).as_ref() == Some(callee) {
        return Some(regexp_construct(agent, args, &Value::Undefined));
    }
    if intrinsics.get(EXEC).as_ref() == Some(callee) {
        return Some(exec(agent, this, args));
    }
    if intrinsics.get(TEST).as_ref() == Some(callee) {
        return Some(test(agent, this, args));
    }
    if intrinsics.get(TO_STRING).as_ref() == Some(callee) {
        return Some(to_string_method(agent, this, args));
    }
    if intrinsics.get(COMPILE).as_ref() == Some(callee) {
        return Some(compile(agent, this, args));
    }
    for (key, slot) in [
        ("%RegExp.legacy.input%", LegacySlot::Input),
        ("%RegExp.legacy.lastMatch%", LegacySlot::LastMatch),
        ("%RegExp.legacy.lastParen%", LegacySlot::LastParen),
        ("%RegExp.legacy.leftContext%", LegacySlot::LeftContext),
        ("%RegExp.legacy.rightContext%", LegacySlot::RightContext),
        ("%RegExp.legacy.$1%", LegacySlot::Capture(0)),
        ("%RegExp.legacy.$2%", LegacySlot::Capture(1)),
        ("%RegExp.legacy.$3%", LegacySlot::Capture(2)),
        ("%RegExp.legacy.$4%", LegacySlot::Capture(3)),
        ("%RegExp.legacy.$5%", LegacySlot::Capture(4)),
        ("%RegExp.legacy.$6%", LegacySlot::Capture(5)),
        ("%RegExp.legacy.$7%", LegacySlot::Capture(6)),
        ("%RegExp.legacy.$8%", LegacySlot::Capture(7)),
        ("%RegExp.legacy.$9%", LegacySlot::Capture(8)),
    ] {
        if intrinsics.get(key).as_ref() == Some(callee) {
            return Some(legacy_static_getter(agent, this, slot));
        }
    }
    if intrinsics.get("%RegExp.legacy.input.set%").as_ref() == Some(callee) {
        let value = args.first().cloned().unwrap_or(Value::Undefined);
        return Some(legacy_input_setter(agent, this, &value));
    }
    if intrinsics.get(GET_SOURCE).as_ref() == Some(callee) {
        return Some(get_source(agent, this));
    }
    if intrinsics.get(GET_FLAGS).as_ref() == Some(callee) {
        return Some(get_flags(agent, this));
    }
    for (key, name) in [
        (GET_GLOBAL, "global"),
        (GET_DOT_ALL, "dotAll"),
        (GET_HAS_INDICES, "hasIndices"),
        (GET_IGNORE_CASE, "ignoreCase"),
        (GET_MULTILINE, "multiline"),
        (GET_STICKY, "sticky"),
        (GET_UNICODE, "unicode"),
        (GET_UNICODE_SETS, "unicodeSets"),
    ] {
        if intrinsics.get(key).as_ref() == Some(callee) {
            return Some(get_flag(agent, this, name));
        }
    }
    if intrinsics.get(MATCH_ALL).as_ref() == Some(callee) {
        return Some(symbol_match_all(agent, this, args));
    }
    if intrinsics.get(REPLACE).as_ref() == Some(callee) {
        return Some(symbol_replace(agent, this, args));
    }
    if intrinsics.get(SEARCH).as_ref() == Some(callee) {
        return Some(symbol_search(agent, this, args));
    }
    if intrinsics.get(SPLIT).as_ref() == Some(callee) {
        return Some(symbol_split(agent, this, args));
    }
    if intrinsics.get(ESCAPE).as_ref() == Some(callee) {
        return Some(escape(agent, this, args));
    }
    if intrinsics.get(SPECIES).as_ref() == Some(callee) {
        return Some(Ok(*this));
    }
    if intrinsics.get(STRING_ITERATOR_NEXT).as_ref() == Some(callee) {
        return Some(string_iterator_next(agent, this, args));
    }
    None
}

/// The RegExp members that are hot enough to register a native handler for
/// (`Intrinsics::define` consults this table so a warm call dispatches O(1)
/// by function id instead of scanning the ~20-intrinsic identity chain in
/// [`dispatch_call`] — the flag getters, `exec`/`test`, and the `@@replace`/
/// `@@match`/`@@search` methods are called per RegExpBuiltinExec in the
/// string-method hot paths, and each chain scan allocates a JsString per
/// `Intrinsics::get`). The handlers mirror the dispatch arms exactly.
#[allow(clippy::type_complexity)]
pub(crate) fn handler_for(name: &str) -> Option<crate::function::BuiltinHandler> {
    match name {
        REGEXP => Some(|agent, _this, args| regexp_construct(agent, args, &Value::Undefined)),
        EXEC => Some(exec),
        TEST => Some(test),
        TO_STRING => Some(to_string_method),
        COMPILE => Some(compile),
        REPLACE => Some(symbol_replace),
        MATCH => Some(symbol_match),
        MATCH_ALL => Some(symbol_match_all),
        SEARCH => Some(symbol_search),
        SPLIT => Some(symbol_split),
        GET_SOURCE => Some(|agent, this, _| get_source(agent, this)),
        GET_FLAGS => Some(|agent, this, _| get_flags(agent, this)),
        GET_GLOBAL => Some(|agent, this, _| get_flag(agent, this, "global")),
        GET_DOT_ALL => Some(|agent, this, _| get_flag(agent, this, "dotAll")),
        GET_HAS_INDICES => Some(|agent, this, _| get_flag(agent, this, "hasIndices")),
        GET_IGNORE_CASE => Some(|agent, this, _| get_flag(agent, this, "ignoreCase")),
        GET_MULTILINE => Some(|agent, this, _| get_flag(agent, this, "multiline")),
        GET_STICKY => Some(|agent, this, _| get_flag(agent, this, "sticky")),
        GET_UNICODE => Some(|agent, this, _| get_flag(agent, this, "unicode")),
        GET_UNICODE_SETS => Some(|agent, this, _| get_flag(agent, this, "unicodeSets")),
        _ => None,
    }
}

pub(crate) fn construct_handler_for(name: &str) -> Option<crate::function::BuiltinCtor> {
    match name {
        REGEXP => {
            Some(|agent, _callee, args, new_target| regexp_construct(agent, args, new_target))
        }
        _ => None,
    }
}

pub fn dispatch_construct(
    agent: &mut Agent,
    callee: &Value,
    args: &[Value],
    new_target: &Value,
) -> Option<Result<Value, JsError>> {
    let realm = agent.current_realm().ok()?;
    if realm.intrinsics.get(REGEXP).as_ref() == Some(callee) {
        return Some(regexp_construct(agent, args, new_target));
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

    #[test]
    fn replace_collects_matches_before_a_recompiling_replacer() {
        // Spec 22.2.7.3 steps 10-16: the match list is complete before the
        // replacer runs, so a replacer that recompiles the RegExp (resetting
        // `lastIndex`) cannot make the loop repeat a match.
        assert_eq!(
            text(
                "var rx = RegExp('a', 'g');\
                 rx[Symbol.replace]('abba', function () { rx.compile('b', 'g'); return '?'; })"
            ),
            "?bb?"
        );
        assert_eq!(
            text(
                "var rx = RegExp('a', 'g');\
                 'abba'.replace(rx, function () { rx.compile('b', 'g'); return '?'; })"
            ),
            "?bb?"
        );
    }

    /// The pattern parser recurses, so its nesting is bounded by the host's
    /// stack probe as well as the count: a hostile pattern has to be a
    /// catchable `SyntaxError`, never an abort.
    #[test]
    fn deeply_nested_character_classes_are_refused_not_overflowed() {
        let source = format!("new RegExp('{}a{}', 'v')", "[".repeat(900), "]".repeat(900));
        assert!(matches!(
            run(&source),
            Err(e) if e.kind == ErrorKind::SyntaxError
        ));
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

    #[test]
    fn test_keeps_the_last_index_protocol_without_building_a_match() {
        // `RegExp.prototype.test` keeps only the boolean, so it no longer
        // builds the match array — but the observable `lastIndex` protocol
        // must be unchanged. The read happens even on a non-global regexp
        // (spec 22.2.7.2 steps 4 and 8, and test262 pins the single read in
        // `built-ins/RegExp/prototype/exec/failure-lastindex-access.js`), and
        // the value is coerced as before.
        assert_eq!(
            text(
                "(function(){ var gets = 0; var counter = { valueOf: function(){ gets++; return 0; } }; \
                 var r = /a/; r.lastIndex = counter; r.test('nbc'); \
                 return gets + ',' + (r.lastIndex === counter); })()"
            ),
            "1,true"
        );
        // Non-global: read but never written.
        assert_eq!(
            number(
                "(function(){ var r = /a/; r.lastIndex = 7; r.test('banana'); return r.lastIndex; })()"
            ),
            7.0
        );
        // Global: written to the position past the match.
        assert_eq!(
            number("(function(){ var r = /a/g; r.test('banana'); return r.lastIndex; })()"),
            2.0
        );
        // The boolean itself, and a capture group still reported by exec.
        assert!(bool("/a/.test('banana')"));
        assert_eq!(text("/a(b)/.exec('ab')[1]"), "b");
    }

    #[test]
    fn replace_collects_matches_before_the_replacer() {
        // Spec 22.2.7.3 collects every match before applying the replacements,
        // so a functional replacer's `lastIndex` write does not affect the
        // match set.
        assert_eq!(
            text(
                "(function(){ var r = /a/g; \
                 return r[Symbol.replace]('aaa', function(){ r.lastIndex = 3; return 'b'; }); })()"
            ),
            "bbb"
        );
    }

    #[test]
    fn split_result_uses_the_array_prototype() {
        // The @@split result array must carry %Array.prototype% (it was
        // created with a null prototype, so `.join` failed).
        assert_eq!(text("('ab').split(/(.)/).join('|')"), "|a||b|");
        assert_eq!(text("('a1b2').split(/\\d/).join(',')"), "a,b,");
        assert!(bool("('a,b'.split(',') instanceof Array)"));
    }

    #[test]
    fn regexp_literals_create_fresh_intrinsic_instances() {
        assert_eq!(
            text(
                "(function(){ \
                 var a = /ab+c/gi, b = /ab+c/gi; \
                 var fresh = a !== b; \
                 var shape = a.source === 'ab+c' && a.flags === 'gi' && \
                   a.lastIndex === 0 && b.lastIndex === 0 && \
                   Object.getPrototypeOf(a) === RegExp.prototype && \
                   Object.getPrototypeOf(b) === RegExp.prototype; \
                 return [fresh, shape, a.test('ABBC'), b.test('xxabbbc')].join(','); \
                 })()"
            ),
            "true,true,true,true"
        );
    }

    #[test]
    fn regexp_literal_ignores_a_replaced_global_constructor() {
        assert!(bool(
            "(function(){ \
             var original = RegExp; \
             var calls = 0; \
             globalThis.RegExp = function () { calls++; throw new Error('boom'); }; \
             var re; \
             try { re = /ab+c/i; } finally { globalThis.RegExp = original; } \
             return calls === 0 && re instanceof original && re.source === 'ab+c' && \
               re.flags === 'i' && re.lastIndex === 0 && re.test('ABBC'); \
             })()"
        ));
    }

    #[test]
    fn regexp_literal_does_not_read_string_match() {
        assert!(bool(
            "(function(){ \
             var reads = 0; \
             Object.defineProperty(String.prototype, Symbol.match, { \
               configurable: true, \
               get() { reads++; throw new Error('boom'); } \
             }); \
             var re; \
             try { re = /ab+c/g; } \
             finally { delete String.prototype[Symbol.match]; } \
             return reads === 0 && re.source === 'ab+c' && re.flags === 'g' && \
               re.lastIndex === 0 && re.test('abbbc'); \
             })()"
        ));
    }

    #[test]
    fn constructor_and_literals() {
        assert_eq!(run("typeof RegExp").unwrap().to_string(), "function");
        assert!(bool("/ab+c/.test('abbbc')"));
        assert!(!bool("/ab+c/.test('ac')"));
        assert!(bool("/abc/i.test('ABC')"));
        assert!(bool("new RegExp('a+b').test('aaab')"));
        assert!(bool("RegExp('x').test('x')"));
        // RegExp(regexp) returns the same object.
        assert_eq!(
            run("let r = /a/g; RegExp(r) === r").unwrap(),
            Value::Boolean(true)
        );
        assert!(matches!(
            run("new RegExp('(')"),
            Err(e) if e.kind == ErrorKind::SyntaxError
        ));
        assert!(matches!(
            run("new RegExp('a', 'x')"),
            Err(e) if e.kind == ErrorKind::SyntaxError
        ));
        assert!(matches!(
            run("new RegExp('a', 'gg')"),
            Err(e) if e.kind == ErrorKind::SyntaxError
        ));
    }

    #[test]
    fn exec_captures_and_groups() {
        assert_eq!(text("/(\\d+)-(\\d+)/.exec('x 12-34 y')[2]"), "34");
        assert_eq!(number("/(\\d+)-(\\d+)/.exec('x 12-34 y').index"), 2.0);
        assert_eq!(text("/(\\d+)-(\\d+)/.exec('x 12-34 y').input"), "x 12-34 y");
        assert_eq!(text("/(?<y>\\d+)/.exec('x42').groups.y"), "42");
        assert_eq!(
            run("/(a)?b/.exec('b')[1]").unwrap().to_string(),
            "undefined"
        );
        // lastIndex protocol with g.
        assert_eq!(number("var r = /a/g; r.exec('aba'); r.lastIndex"), 1.0);
        assert_eq!(
            number("var r = /a/g; r.exec('aba'); r.exec('aba'); r.lastIndex"),
            3.0
        );
        assert_eq!(
            run("var r = /a/g; r.exec('aba'); r.exec('aba'); r.exec('aba')")
                .unwrap()
                .to_string(),
            "null"
        );
    }

    #[test]
    fn exec_result_array_shape_attributes_and_order() {
        // The dense-extend result array must be indistinguishable from the
        // per-index define it replaced: canonical w/e/c elements (including the
        // `undefined` for an unmatched capture), `length` non-enumerable, the
        // string keys inserted `length, index, input, groups, indices`, and
        // integer keys enumerated before them in ascending order.
        assert_eq!(
            text(
                "(function(){ \
                 var m = /(a)?b(c)/d.exec('bc'); \
                 var d0 = Object.getOwnPropertyDescriptor(m, '0'); \
                 var d1 = Object.getOwnPropertyDescriptor(m, '1'); \
                 var dl = Object.getOwnPropertyDescriptor(m, 'length'); \
                 var di = Object.getOwnPropertyDescriptor(m, 'index'); \
                 return [ \
                   Object.getOwnPropertyNames(m).join(','), \
                   m.length, \
                   m[1] === undefined, \
                   [d0.writable, d0.enumerable, d0.configurable].join(','), \
                   [d1.writable, d1.enumerable, d1.configurable].join(','), \
                   [dl.writable, dl.enumerable, dl.configurable].join(','), \
                   [di.writable, di.enumerable, di.configurable].join(',') \
                 ].join('|'); \
                 })()"
            ),
            "0,1,2,length,index,input,groups,indices|3|true|true,true,true|true,true,true|true,false,false|true,true,true"
        );
        // `d` flag: dense indices array, pair arrays built dense, an absent
        // capture stays `undefined`, and the `groups` key exists as undefined
        // without named groups.
        assert_eq!(
            text(
                "(function(){ \
                 var ix = /(a)?b(c)/d.exec('bc').indices; \
                 var p0 = Object.getOwnPropertyDescriptor(ix, '0'); \
                 var pl = Object.getOwnPropertyDescriptor(ix[0], 'length'); \
                 return [ \
                   ix.length, \
                   ix[0][0], ix[0][1], ix[1] === undefined, ix[2][0], ix[2][1], \
                   Object.getOwnPropertyNames(ix).join(','), \
                   ix.groups === undefined, \
                   [p0.writable, p0.enumerable, p0.configurable].join(','), \
                   [pl.writable, pl.enumerable, pl.configurable].join(','), \
                   ix[0].length \
                 ].join('|'); \
                 })()"
            ),
            "3|0|2|true|1|2|0,1,2,length,groups|true|true,true,true|true,false,false|2"
        );
        // Named-group indices object keeps source key order.
        assert_eq!(
            text(
                "(function(){ \
                 var m = /(?<y>\\d{4})-(?<m>\\d{2})/d.exec('2024-12'); \
                 return [ \
                   m.indices.groups.y[0], m.indices.groups.m[1], \
                   Object.getOwnPropertyNames(m.indices.groups).join(','), \
                   Object.getOwnPropertyNames(m.groups).join(',') \
                 ].join('|'); \
                 })()"
            ),
            "0|7|y,m|y,m"
        );
    }

    #[test]
    fn sticky_and_global() {
        assert!(bool("var r = /a/y; r.lastIndex = 1; r.test('ba')"));
        assert!(!bool("var r = /a/y; r.lastIndex = 0; r.test('ba')"));
        assert_eq!(number("'a1b2c3'.match(/[0-9]/g).length"), 3.0);
        assert_eq!(text("'a1b2c3'.match(/[0-9]/g)[1]"), "2");
        assert_eq!(text("'aaa'.match(/a*?/g).length === 4 ? 'ok' : 'no'"), "ok");
    }

    #[test]
    fn replace_search_split() {
        assert_eq!(text("'hello world'.replace(/o/g, '0')"), "hell0 w0rld");
        assert_eq!(text("'hello'.replace(/l/g, 'L')"), "heLLo");
        assert_eq!(text("'abc'.replace(/(b)/, '[$1]')"), "a[b]c");
        assert_eq!(text("'aXbXc'.split(/X/)[1]"), "b");
        assert_eq!(number("'abab'.split(/b/).length"), 3.0);
        assert_eq!(number("'abc'.search(/b/)"), 1.0);
        assert_eq!(number("'abc'.search(/x/)"), -1.0);
        assert_eq!(text("'a1b2'.replace(/(\\d)/g, '<$1>')"), "a<1>b<2>");
    }

    #[test]
    fn match_all_iterator() {
        assert_eq!(number("('a1b2'[Symbol.iterator] ? 1 : 0)"), 1.0);
        assert_eq!(
            text("var it = 'a1b2'.matchAll(/\\d/g); it.next().value[0]"),
            "1"
        );
        assert_eq!(
            text("var it = 'a1b2'.matchAll(/\\d/g); it.next().value[0]; it.next().value[0]"),
            "2"
        );
        assert_eq!(
            text(
                "var it = 'ab'.matchAll(/\\d/g); it.next().done === false; it.next().done === true ? 'y' : 'n'"
            ),
            "y"
        );
    }

    #[test]
    fn prototype_surface() {
        assert_eq!(text("/foo/.source"), "foo");
        assert_eq!(text("/foo/gi.flags"), "gi");
        assert!(bool("/a/g.global"));
        assert!(bool("/a/i.ignoreCase"));
        assert!(bool("/a/m.multiline"));
        assert!(bool("/a/s.dotAll"));
        assert!(bool("/a/y.sticky"));
        assert!(bool("/a/u.unicode"));
        assert!(bool("/a/v.unicodeSets"));
        assert!(bool("/a/d.hasIndices"));
        assert_eq!(text("/a/.toString()"), "/a/");
        assert_eq!(text(r"/a\/b/.toString()"), "/a\\/b/");
        assert_eq!(text("new RegExp('').toString()"), "/(?:)/");
        assert_eq!(text("/()/.toString()"), "/()/");
        assert_eq!(
            text("Object.prototype.toString.call(/a/)"),
            "[object RegExp]"
        );
        assert_eq!(number("RegExp.prototype.exec.length"), 1.0);
    }

    #[test]
    fn escape_and_d_indices() {
        assert_eq!(text("RegExp.escape('a.b')"), "\\x61\\.b");
        assert_eq!(text("RegExp.escape('1')"), "\\x31");
        assert!(matches!(
            run("RegExp.escape(5)"),
            Err(e) if e.kind == ErrorKind::TypeError
        ));
        assert_eq!(
            text(
                "/(a)(b)/d.exec('ab').indices[1][0] === 0 && /(a)(b)/d.exec('ab').indices[2][1] === 2 ? 'y' : 'n'"
            ),
            "y"
        );
    }

    #[test]
    fn unicode_and_backrefs() {
        assert!(bool("/\\u{1F600}/u.test('\\u{1F600}')"));
        assert!(bool("/(a|b)\\1/.test('aa')"));
        assert!(!bool("/(a|b)\\1/.test('ab')"));
        assert!(bool("/(?<w>ab)\\k<w>/.test('abab')"));
        assert!(!bool("/(?<w>ab)\\k<w>/.test('abcd')"));
        assert_eq!(text("/((a)|(ab))((c)|(bc))/.exec('abc')[0]"), "abc");
        assert_eq!(
            run("/((a)|(ab))((c)|(bc))/.exec('abc')[3]")
                .unwrap()
                .to_string(),
            "undefined"
        );
        assert!(bool("/(?<=a)b/.test('ab')"));
        assert!(!bool("/(?<!a)b/.test('ab')"));
        assert_eq!(text("'aaa'.match(/a+/g).length === 1 ? 'y' : 'n'"), "y");
    }

    /// Evaluate `RegExp.<slot>` for each slot after running `prefix`.
    fn legacy_slots(prefix: &str, slots: &[&str]) -> String {
        let list = slots
            .iter()
            .map(|slot| format!("RegExp.{slot}"))
            .collect::<Vec<_>>()
            .join(",");
        text(&format!("{prefix}[{list}].map(String).join('|')"))
    }

    #[test]
    fn legacy_regexp_statics_materialize_from_the_last_match() {
        // Before any successful match every legacy slot reads `undefined`.
        assert_eq!(
            legacy_slots(
                "",
                &[
                    "input",
                    "lastMatch",
                    "lastParen",
                    "leftContext",
                    "rightContext",
                    "$1",
                    "$9",
                ]
            ),
            "undefined|undefined|undefined|undefined|undefined|undefined|undefined"
        );
        // A match with captures materializes each slot from the recorded
        // source and spans; groups the last match did not have read `""`.
        assert_eq!(
            legacy_slots(
                "/(a)(b)/.exec('zabw');",
                &[
                    "input",
                    "lastMatch",
                    "lastParen",
                    "leftContext",
                    "rightContext",
                    "$1",
                    "$2",
                    "$3",
                    "$9",
                ]
            ),
            "zabw|ab|b|z|w|a|b||"
        );
        // A non-participating group reads `""`; so does `lastParen` when the
        // last group did not participate.
        assert_eq!(
            legacy_slots(
                "/a(x)?/.exec('ab');",
                &["lastMatch", "lastParen", "$1", "$2"]
            ),
            "a|||"
        );
        // A pattern with no groups has `lastParen` == `""`.
        assert_eq!(
            legacy_slots("/ab/.exec('zabw');", &["lastMatch", "lastParen", "$1"]),
            "ab||"
        );
        // `$9` is group 9 while `lastParen` is the final group, even past the
        // ninth group.
        assert_eq!(
            legacy_slots(
                "/(a)(b)(c)(d)(e)(f)(g)(h)(i)(j)/.exec('abcdefghij');",
                &["lastParen", "$9", "$1"]
            ),
            "j|i|a"
        );
    }

    #[test]
    fn legacy_regexp_statics_ignore_failed_matches_and_input_writes() {
        // A failed match leaves the previous statics intact.
        assert_eq!(
            legacy_slots(
                "/(a)(b)/.exec('zabw'); /(q)/.exec('zzz');",
                &[
                    "input",
                    "lastMatch",
                    "lastParen",
                    "leftContext",
                    "rightContext",
                    "$1",
                    "$2",
                    "$3",
                ]
            ),
            "zabw|ab|b|z|w|a|b|"
        );
        // The setter changes only `input`; the derived slots keep indexing the
        // last match's original source string.
        assert_eq!(
            legacy_slots(
                "/(a)(b)/.exec('zabw'); RegExp.input = 'changed';",
                &["input", "lastMatch", "leftContext", "rightContext", "$1"]
            ),
            "changed|ab|z|w|a"
        );
        // An input write before any match leaves the derived slots undefined.
        assert_eq!(
            legacy_slots(
                "RegExp.input = 'pre';",
                &["input", "lastMatch", "lastParen", "$1"]
            ),
            "pre|undefined|undefined|undefined"
        );
    }

    #[test]
    fn legacy_regexp_statics_track_successive_matches() {
        assert_eq!(
            legacy_slots(
                "/(a)(b)/.exec('zabw'); /(c)(d)/.exec('xcdy');",
                &[
                    "input",
                    "lastMatch",
                    "lastParen",
                    "leftContext",
                    "rightContext",
                    "$1",
                    "$2",
                    "$3",
                ]
            ),
            "xcdy|cd|d|x|y|c|d|"
        );
    }

    #[test]
    fn protocol_spans_path_handles_named_groups_and_unmatched_captures() {
        // Named groups through @@replace/@@replaceAll: the groups object is
        // materialized from the compiled program on the spans path.
        assert_eq!(
            text(r#"'2024-12'.replace(/(?<y>\d{4})-(?<m>\d{2})/, '$<m>/$<y>')"#),
            "12/2024"
        );
        assert_eq!(
            text(r#"'a1b2'.replaceAll(/(?<d>\d)/g, '<$<d>>')"#),
            "a<1>b<2>"
        );
        // A missing named group reads as undefined in the groups object and
        // "" in $<...>.
        assert_eq!(text(r#"'a'.replace(/a(?<x>b)?/, '[$<x>]')"#), "[]");
        // The groups object is an ordinary object with source-order keys.
        assert_eq!(
            text(
                r#"(function(){
                 return '2024-12'.replace(/(?<y>\d{4})-(?<m>\d{2})/, function(m, y, mo, off, s, g){
                   return [Object.getOwnPropertyNames(g).join(','), g.y + g.m,
                     Object.getPrototypeOf(g) === null].join('|');
                 });
                 })()"#
            ),
            "y,m|202412|true"
        );
        assert_eq!(
            text(
                r#"(function(){
                 return 'a'.replace(/a(?<x>b)?/, function(m, cap, g){
                   return String(cap) + ':' + String(g.x);
                 });
                 })()"#
            ),
            "undefined:undefined"
        );
        // A missing positional capture reaches the replacer as undefined.
        assert_eq!(
            text(r#"'ab'.replace(/a(x)?/, function(m, c){ return String(c); })"#),
            "undefinedb"
        );
        assert_eq!(text(r#"'ab'.replace(/a(x)?/, '[$1]')"#), "[]b");
        // @@split takes capture values from the spans; a non-participating
        // capture is undefined, and the named-group pattern still splits.
        assert_eq!(
            text(
                r#"(function(){
                 var a = 'ab'.split(/a(x)?/);
                 var b = 'a1b2'.split(/(?<d>\d)/);
                 return [a.length, a[1] === undefined, a[2], b.join('|')].join('|');
                 })()"#
            ),
            "3|true|b|a|1|b|2|"
        );
        // The `d` flag does not change @@replace/@@split shapes.
        assert_eq!(
            text(r#"'2024-12'.replace(/(?<y>\d{4})-(?<m>\d{2})/d, '$<m>/$<y>')"#),
            "12/2024"
        );
        assert_eq!(
            text(r#"'a1b2'.replaceAll(/(?<d>\d)/gd, '<$<d>>')"#),
            "a<1>b<2>"
        );
        assert_eq!(text(r#"'a1b2'.split(/(\d)/d).join('|')"#), "a|1|b|2|");
    }

    #[test]
    fn replace_plain_literal_skips_match_materialization() {
        assert_eq!(text("'abc'.replace(/b/g, '')"), "ac");
        assert_eq!(text("'aaa'.replace(/a/g, 'x')"), "xxx");
        assert_eq!(text("'a1b2'.replace(/(\\d)/g, '#')"), "a#b#");
        assert_eq!(text("'a1b2'.replace(/(?<d>\\d)/g, '#')"), "a#b#");
        assert_eq!(text("'ab'.replace(/x*/g, '-')"), "-a-b-");
        // A replacement template with `$` still goes through GetSubstitution.
        assert_eq!(text("'ab'.replace(/(a)(b)/, '$2$1')"), "ba");
        assert_eq!(text("'a'.replace(/a/, '$$')"), "$");
    }

    #[test]
    fn replace_plain_literal_still_uses_the_generic_custom_exec_path() {
        assert_eq!(
            text(
                r#"(function(){
                 var zero = 0, length = 0, groups = 0;
                 var r = /a/g;
                 r.exec = function(s){
                   var i = this.lastIndex;
                   if (i >= 2) return null;
                   this.lastIndex = i + 1;
                   var o = { index: i };
                   Object.defineProperty(o, 'length', { get: function(){ length++; return 1; } });
                   Object.defineProperty(o, '0', { get: function(){ zero++; return s[i]; } });
                   Object.defineProperty(o, 'groups', { get: function(){ groups++; return undefined; } });
                   return o;
                 };
                 var out = 'ab'.replace(r, 'X');
                 return out + '|' + length + ',' + zero + ',' + groups;
                 })()"#
            ),
            "XX|2,4,2"
        );
    }

    #[test]
    fn protocol_custom_exec_stays_on_the_generic_path() {
        // @@match (global) reads `0` via Get; the result object's getters run.
        assert_eq!(
            text(
                r#"(function(){
                 var zero = 0;
                 var r = /a/g;
                 r.exec = function(s){
                   var i = this.lastIndex;
                   if (i >= 2) return null;
                   this.lastIndex = i + 1;
                   var o = { index: i };
                   Object.defineProperty(o, '0', { get: function(){ zero++; return s[i]; } });
                   return o;
                 };
                 var out = 'ab'.match(r);
                 return out.join(',') + '|' + zero;
                 })()"#
            ),
            "a,b|2"
        );
        // @@replace reads length/0/index/1/groups through Get in spec order
        // (plus the global empty-match check's `0` read).
        assert_eq!(
            text(
                r#"(function(){
                 var zero = 0, one = 0, grp = 0;
                 var r = /a/g;
                 r.exec = function(s){
                   var i = this.lastIndex;
                   if (i >= 2) return null;
                   this.lastIndex = i + 1;
                   var o = { length: 2, index: i };
                   Object.defineProperty(o, '0', { get: function(){ zero++; return s[i]; } });
                   Object.defineProperty(o, '1', { get: function(){ one++; return 'c' + i; } });
                   Object.defineProperty(o, 'groups', { get: function(){ grp++; return { g: 'G' + i }; } });
                   return o;
                 };
                 var out = 'ab'.replace(r, '[$1/$<g>]');
                 return out + '|' + zero + ',' + one + ',' + grp;
                 })()"#
            ),
            "[c0/G0][c1/G1]|4,2,2"
        );
        // @@split with a prototype-overridden exec reads each capture via Get.
        assert_eq!(
            text(
                r#"(function(){
                 var caps = 0;
                 var orig = RegExp.prototype.exec;
                 RegExp.prototype.exec = function(s){
                   var i = this.lastIndex;
                   if (i >= 2) return null;
                   this.lastIndex = i + 1;
                   var o = { length: 2, 0: s[i], index: i };
                   Object.defineProperty(o, '1', { get: function(){ caps++; return 'x' + i; } });
                   return o;
                 };
                 var out = 'abc'.split(/b/);
                 RegExp.prototype.exec = orig;
                 return out.join('|') + '|' + caps;
                 })()"#
            ),
            "|x0||x1|c|2"
        );
        // The lastIndex getter/setter pair is honored around a custom exec.
        assert_eq!(
            text(
                r#"(function(){
                 var stored = 0, gets = 0, sets = 0;
                 var rx = {
                   get flags(){ return 'g'; },
                   get lastIndex(){ gets++; return stored; },
                   set lastIndex(v){ sets++; stored = v; },
                   exec: function(s){
                     var i = this.lastIndex;
                     if (i >= 2) return null;
                     this.lastIndex = i + 1;
                     return { length: 1, 0: s[i], index: i };
                   }
                 };
                 var out = RegExp.prototype[Symbol.replace].call(rx, 'ab', 'X');
                 return out + '|' + gets + ',' + sets + ',' + stored;
                 })()"#
            ),
            "XX|3,3,2"
        );
        // A custom exec returning a primitive still raises the same TypeError.
        assert!(matches!(
            run("var r = /a/g; r.exec = function(){ return 1; }; 'a'.replace(r, 'x')"),
            Err(e) if e.kind == ErrorKind::TypeError
        ));
    }

    #[test]
    fn protocol_matches_update_legacy_statics() {
        assert_eq!(
            legacy_slots(
                "'zabw'.replace(/(a)(b)/, 'X');",
                &[
                    "input",
                    "lastMatch",
                    "lastParen",
                    "leftContext",
                    "rightContext",
                    "$1",
                    "$2"
                ]
            ),
            "zabw|ab|b|z|w|a|b"
        );
        assert_eq!(
            legacy_slots(
                "'zabw'.replaceAll(/(a)(b)/g, 'X');",
                &["lastMatch", "$1", "$2"]
            ),
            "ab|a|b"
        );
        assert_eq!(legacy_slots("'a1b2'.match(/\\d/g);", &["lastMatch"]), "2");
        assert_eq!(legacy_slots("'a1b2'.split(/\\d/);", &["lastMatch"]), "2");
        // A failed match inside a protocol leaves the previous statics intact.
        assert_eq!(
            legacy_slots(
                "/(a)(b)/.exec('zabw'); 'zzz'.match(/\\d/g);",
                &["lastMatch", "$1", "$2", "input"]
            ),
            "ab|a|b|zabw"
        );
    }

    #[test]
    fn non_global_match_returns_the_result_array() {
        assert_eq!(
            text(
                r#"(function(){
                 var m = 'x2024-12'.match(/(?<y>\d{4})/d);
                 return [Array.isArray(m), m.index, m.input, m.groups.y, m.indices[1][0]].join('|');
                 })()"#
            ),
            "true|1|x2024-12|2024|1"
        );
    }
}
