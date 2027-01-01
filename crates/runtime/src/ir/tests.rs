use super::*;

/// A tagged template's tag and substitution expressions are ordinary
/// expressions of the body being scanned, so a closure created by either
/// one captures its bindings. The capture prepass skipped the whole
/// construct, so a binding it missed was laid out as a frame slot the
/// closure could not reach: `(t => x)` threw a ReferenceError at the call.
#[test]
fn a_tagged_templates_tag_captures_its_bindings() {
    let mut agent = Agent::new();
    agent.initialize_host_defined_realm().unwrap();
    let value = agent
        .run_script(
            "(function () {
                     function f() { var x = 41; return (t => x)`a`; }
                     return f;
                 })()",
        )
        .expect("the tagged-tag script");
    let ValueKind::Function(function) = value.kind() else {
        panic!("the script must return the function");
    };
    let certified = agent
        .ecma_function(&function.id())
        .expect("the function record")
        .ir
        .as_ref()
        .is_some_and(|ir| ir.scope.is_some());
    assert!(
        certified,
        "a body whose tag is a capturing arrow must still certify"
    );
    let result = agent
        .run_script("(function () { var x = 41; return (t => x)`a`; })()")
        .expect("the call");
    assert_eq!(result.as_number(), Some(41.0));
}

/// The same, through a substitution: the closure is created by an argument
/// expression, not by the tag.
#[test]
fn a_tagged_templates_substitution_captures_its_bindings() {
    let mut agent = Agent::new();
    agent.initialize_host_defined_realm().unwrap();
    let result = agent
        .run_script(
            "(function () {
                     var x = 41;
                     return (function (t, v) { return v(); })`${() => x}`;
                 })()",
        )
        .expect("the tagged-substitution script");
    assert_eq!(result.as_number(), Some(41.0));
}

/// A tagged template inside a *nested* closure must not uncertify the
/// enclosing body: the closure walk bailed on the construct, which sent
/// every caller of the containing function down the environment path (~one
/// microsecond per call). Its own body compiles separately.
#[test]
fn a_nested_tagged_template_keeps_the_enclosing_body_certified() {
    let mut agent = Agent::new();
    agent.initialize_host_defined_realm().unwrap();
    let value = agent
        .run_script(
            "(function () {
                     function outer() {
                         function inner() { var t = (s) => s; return t`a`; }
                         return inner();
                     }
                     return outer;
                 })()",
        )
        .expect("the nested script");
    let ValueKind::Function(function) = value.kind() else {
        panic!("the script must return the function");
    };
    let record = agent
        .ecma_function(&function.id())
        .expect("the function record");
    assert!(
        record.ir.as_ref().is_some_and(|ir| ir.scope.is_some()),
        "a nested tagged template must not uncertify the enclosing body"
    );
}

/// The global slot cache is indexed by the name atom alone (`name &
/// (GLOBAL_CELLS - 1)`), so two names can share an index. A resolve that
/// misses the global object — an accessor or an absent name — must clear a
/// stale hit left for the colliding name, or `warm_global_cell` would read
/// that foreign slot, record the accessor into the global-value cell as a
/// data value, and skip its getter on every later read. The collision
/// itself is left to the atom ids; here the stale entry a collision leaves
/// is planted directly, which is the state the fix has to erase.
#[test]
fn a_resolve_miss_clears_a_colliding_global_slot() {
    let mut agent = Agent::new();
    agent.initialize_host_defined_realm().unwrap();

    let data = crux::intern_utf8("__global_cell_data__");
    let collider = crux::intern_utf8("__global_cell_collider__");
    agent
        .run_script("var __global_cell_data__ = 1;")
        .expect("the global var script");

    let index = Vm::global_cell_index(collider);
    assert_ne!(
        Vm::global_cell_index(data),
        index,
        "the test plants the collision, so the two names must not share an index"
    );
    // The state a collision leaves: `collider`'s index holds `data`'s slot.
    agent.global_cells[index] = Some((data, 0));

    Vm::resolve_global_cell(&mut agent, collider);
    assert!(
        agent.global_cells[index].is_none(),
        "a resolve miss must clear a stale colliding slot"
    );

    // The hit path still records the queried name's own slot.
    Vm::resolve_global_cell(&mut agent, data);
    assert!(
        matches!(agent.global_cells[Vm::global_cell_index(data)], Some((name, _)) if name == data),
        "a data property records its own slot"
    );
}

/// Past the property-index crossover the slot comes from
/// `JsObject::property_slot` rather than the short scan. The data case must
/// still record the queried property's own slot, and an accessor past the
/// crossover must still clear the cell (the indexed path must not skip the
/// data-kind rule the scan applied).
#[test]
fn an_indexed_global_resolve_records_data_and_clears_an_accessor() {
    let mut agent = Agent::new();
    agent.initialize_host_defined_realm().unwrap();

    let mut script = String::new();
    for index in 0..80 {
        script.push_str(&format!("var g{index} = {index};"));
    }
    script.push_str("var g_data = 7;");
    script.push_str(
        "Object.defineProperty(globalThis, 'g_acc', {
                 get: function () { return 9; },
                 configurable: true,
             });",
    );
    agent.run_script(&script).expect("the global script");

    let data = crux::intern_utf8("g_data");
    Vm::resolve_global_cell(&mut agent, data);
    let Some((name, slot)) = agent.global_cells[Vm::global_cell_index(data)] else {
        panic!("an indexed resolve must record the data global");
    };
    assert_eq!(name, data);
    let global = {
        let Ok(context) = agent.running_context() else {
            panic!("the running context");
        };
        context.realm.global_object
    };
    let props = global.properties.borrow();
    let (key, property) = props.get(slot).expect("the recorded slot");
    assert_eq!(*key, PropertyKey::String(data));
    assert!(matches!(
        property.kind,
        crux::object::PropertyKind::Data { .. }
    ));
    drop(props);

    let accessor = crux::intern_utf8("g_acc");
    Vm::resolve_global_cell(&mut agent, accessor);
    assert!(
        agent.global_cells[Vm::global_cell_index(accessor)].is_none(),
        "an accessor must not record a data cell on the indexed path"
    );
}

#[test]
fn a_nested_run_restores_the_callers_globals_unshadowed() {
    // The certified-callee lane runs the callee on the caller's Vm, and
    // `run_inner` recomputes this verdict for the callee's body. A caller
    // whose `ResolveIdentStore` skipped its push (the chain was clean)
    // would otherwise take the pop path at `StoreIdent` and fail with
    // "StoreIdent without a resolution".
    let mut vm = Vm::new(crate::env::new_declarative_environment(None), false);
    vm.globals_unshadowed = true;
    let mut slot = std::mem::MaybeUninit::<VmScratch>::uninit();
    vm.save_scratch_init(&mut slot, false, false);
    // SAFETY: `save_scratch_init` initialized the slot above.
    let scratch = unsafe { slot.assume_init_ref() };
    vm.globals_unshadowed = false;
    vm.restore_scratch(scratch);
    assert!(
        vm.globals_unshadowed,
        "restore_scratch must return the caller's globals_unshadowed verdict"
    );
}

/// A `ScopeInfo` with only the frame-layout fields a `setup_frame` test
/// reads; every other field is the empty/absent value.
fn frame_scope(frame_size: usize, arity: usize, tdz_store: Vec<bool>) -> ScopeInfo {
    ScopeInfo {
        frame_size,
        arity,
        slots: HashMap::new(),
        tdz_store,
        shadow_slots: HashMap::new(),
        tdz_reset_scopes: HashSet::new(),
        shadowed_catch_params: HashSet::new(),
        context_names: Vec::new(),
        context_tdz: Vec::new(),
        context_const: Vec::new(),
        context_param: Vec::new(),
        context_slots: HashMap::new(),
        context_names_shared: std::cell::Cell::new(None),
        arguments_slot: None,
        arguments_formals: None,
        deferred_arguments: false,
        this_slot: None,
        captured_this: None,
        args_alias: false,
        annex_b: Vec::new(),
        statement_fns: Vec::new(),
    }
}

/// The heap-frame reuse path must reset every slot it exposes. A reused
/// buffer still holds the previous activation's values — including one the
/// previous layout held in the TDZ — so inheriting them would leak a stale
/// (or uninitialized) value into a live binding.
#[test]
fn setup_frame_reuses_the_heap_buffer_and_resets_every_slot() {
    let mut vm = Vm::new(crate::env::new_declarative_environment(None), false);
    let mut tdz = vec![false; 40];
    tdz[3] = true;
    vm.setup_frame(
        &frame_scope(40, 2, tdz),
        &[Value::Number(1.0), Value::Number(2.0)],
    );
    let Frame::Heap(slots) = &vm.frame else {
        panic!("a 40-slot frame is a heap frame");
    };
    assert!(slots.capacity() >= 40);
    assert_eq!(slots.len(), 40);
    assert_eq!(slots[0].as_number(), Some(1.0));
    assert_eq!(slots[1].as_number(), Some(2.0));
    assert_eq!(slots[2].kind(), ValueKind::Undefined);
    assert!(
        slots[3].is_uninitialized(),
        "a `let` slot starts in the TDZ"
    );
    // Poison the buffer: the next setup must overwrite every slot it
    // exposes rather than inherit these values.
    let Frame::Heap(slots) = &mut vm.frame else {
        panic!("a 40-slot frame is a heap frame");
    };
    let capacity = slots.capacity();
    for slot in slots.iter_mut() {
        *slot = Value::Number(99.0);
    }

    // A shorter layout over the same buffer: the capacity is kept, every
    // exposed slot is reset, and nothing past the new length is reachable.
    vm.setup_frame(&frame_scope(20, 1, vec![false; 20]), &[Value::Number(7.0)]);
    let Frame::Heap(slots) = &vm.frame else {
        panic!("the heap frame is reused, not reallocated");
    };
    assert_eq!(slots.capacity(), capacity, "the buffer is retained");
    assert_eq!(slots.len(), 20, "no slot past the new length is exposed");
    assert_eq!(slots[0].as_number(), Some(7.0));
    assert!(
        slots[1..]
            .iter()
            .all(|value| value.kind() == ValueKind::Undefined),
        "every non-argument slot is reset to undefined"
    );
}

#[test]
fn a_chain_record_caches_the_map_resolution_for_a_dense_array() {
    // The compiled chain probe depends on exactly this state: the map-keyed
    // cell holds the receiver's map id and the walked links, and the found
    // link's value cell is warm and valid. Both arrays are created in ONE
    // evaluation because the canonical empty-array map is collectable: a
    // collection between two scripts hands the later array a fresh map id
    // and the record would (correctly) miss.
    let mut agent = Agent::new();
    agent.initialize_host_defined_realm().unwrap();
    let value = agent
        .run_script("(function () { var a = [1, 2]; var b = [1, 2]; a.push(3); return b; })()")
        .expect("the push script");
    let ValueKind::Object(array) = value.kind() else {
        panic!("the script returns the array");
    };
    assert_eq!(
        array.named_version.get(),
        0,
        "an array with no named own property keeps named_version at 0"
    );
    let name = crux::intern_utf8("push");
    let map_id = array.map.get().expect("the array keeps its map").id();
    let cell = &agent.member_chain_map_cells[Vm::member_map_cell_index(map_id, name)];
    assert_eq!(cell.id, map_id, "the map-keyed chain cell is recorded");
    assert_eq!(cell.name, name);
    assert_eq!(cell.link_count, 1);
    let proto = array.get_prototype_of().unwrap().expect("Array.prototype");
    assert_eq!(cell.links[0], (proto.id(), proto.generation()));
    // The value cell is a DERIVED cache: a collection clears it, so it is
    // not asserted warm. What must hold is that the recorded slot still
    // serves the read through the chain cell — the map-keyed resolution
    // outlives both a GC and the push call that mutated the receiver.
    let push_fn = proto
        .get(&crux::lookup(name))
        .expect("Array.prototype.push");
    let served = Vm::member_chain_get(&mut agent, &value, name)
        .expect("the map-keyed chain cell serves a fresh array's method read");
    assert_eq!(served, push_fn, "the chain hit re-reads the recorded slot");
    let vcell = agent.roots.member_value_cells[Vm::member_value_cell_index(proto.id(), name)].get();
    assert_eq!(
        (vcell.id, vcell.name, vcell.generation),
        (proto.id(), name, proto.generation()),
        "a chain hit through the slot re-warms the derived value cell"
    );
}

#[test]
fn a_clean_named_object_uses_the_scan_free_map_chain_proof() {
    // A vector-backed receiver with ordinary named properties whose vector
    // mirrors its map needs no property-vector scan on a map-keyed chain hit.
    let mut agent = Agent::new();
    agent.initialize_host_defined_realm().unwrap();
    let proto = crux::object::JsObject::ordinary_object_create(None);
    proto
        .create_data_property_or_throw(&crux::string::JsString::from_utf8("m"), Value::Number(1.0))
        .unwrap();
    let make = || {
        let obj = crux::object::JsObject::ordinary_object_create(Some(proto));
        assert!(
            obj.define_property_key(
                &crux::property::PropertyKey::from_utf8("x"),
                &crux::property::PropertyDescriptor::data(Value::Number(7.0)),
            )
            .unwrap()
        );
        obj
    };
    let a = make();
    let b = make();
    let map_id = a.map.get().expect("a map").id();
    assert_eq!(b.map.get().expect("b map").id(), map_id, "same shape map");
    assert!(!a.vector_diverges(), "the aligned define mirrors the map");
    assert_ne!(
        a.named_version.get(),
        0,
        "the named own property is on the vector"
    );
    let name = crux::intern_utf8("m");
    let name_js = crux::lookup(name);
    let a_value = a.self_value();
    let b_value = b.self_value();
    assert_eq!(
        crate::context::get_property(&mut agent, &a_value, &name_js, a_value).unwrap(),
        Value::Number(1.0)
    );
    Vm::resolve_chain_cell(&mut agent, &a_value, name);
    let index = Vm::member_map_cell_index(map_id, name);
    assert_eq!(agent.member_chain_map_cells[index].id, map_id);
    assert_eq!(agent.member_chain_map_cells[index].name, name);
    assert!(
        Vm::chain_map_own_absent(&b, name),
        "a clean named receiver with the recorded map needs no vector scan"
    );
    assert_eq!(
        Vm::member_chain_get(&mut agent, &b_value, name),
        Some(Value::Number(1.0)),
        "the map-keyed cell serves the clean named receiver"
    );

    // A vector-only own property leaves the map id unchanged but must
    // diverge, so the proof declines the cell and the exact path reads it.
    let key = crux::property::PropertyKey::String(name);
    assert!(
        b.define_property_key(
            &key,
            &crux::property::PropertyDescriptor {
                value: Some(Value::Number(5.0)),
                writable: Some(false),
                enumerable: Some(true),
                configurable: Some(true),
                get: None,
                set: None,
            },
        )
        .unwrap()
    );
    assert_eq!(
        b.map.get().expect("b map").id(),
        map_id,
        "a non-writable define leaves the map id unchanged"
    );
    assert!(b.vector_diverges(), "the vector-only key diverges");
    assert!(!Vm::chain_map_own_absent(&b, name));
    assert_eq!(
        Vm::member_chain_get(&mut agent, &b_value, name),
        None,
        "the diverged receiver declines the map-keyed cell"
    );
    assert_eq!(
        crate::context::get_property(&mut agent, &b_value, &name_js, b_value).unwrap(),
        Value::Number(5.0)
    );
}

#[test]
fn a_shadowing_own_property_uses_the_exact_path_after_the_map_chain_cell() {
    let mut agent = Agent::new();
    agent.initialize_host_defined_realm().unwrap();
    let result = agent
        .run_script(
            "(function () {
                 var proto = { m: 1 };
                 function base() {
                     var o = Object.create(proto);
                     Object.defineProperty(o, 'x', {
                         value: 10, writable: true, enumerable: true, configurable: true
                     });
                     return o;
                 }
                 var warm = base();
                 warm.m;
                 var assigned = base();
                 assigned.m = 2;
                 var nonDefault = base();
                 Object.defineProperty(nonDefault, 'm', {
                     value: 3, writable: false, enumerable: true, configurable: true
                 });
                 var accessor = base();
                 Object.defineProperty(accessor, 'm', {
                     get: function () { return 4; },
                     enumerable: true,
                     configurable: true
                 });
                 var redefined = base();
                 Object.defineProperty(redefined, 'm', {
                     value: 5, writable: false, enumerable: true, configurable: true
                 });
                 var before = redefined.m;
                 delete redefined.m;
                 Object.defineProperty(redefined, 'm', {
                     value: 6, writable: true, enumerable: true, configurable: true
                 });
                 return [assigned.m, nonDefault.m, accessor.m, before, redefined.m].join(',');
             })()",
        )
        .expect("the shadow script");
    assert_eq!(
        result.as_string().map(|s| s.to_string_lossy()),
        Some("2,3,4,5,6".to_string())
    );
}

#[test]
fn a_clean_array_proves_non_index_absence_and_declines_elements() {
    let mut agent = Agent::new();
    agent.initialize_host_defined_realm().unwrap();
    let proto = crux::object::JsObject::ordinary_object_create(None);
    proto
        .create_data_property_or_throw_key(
            &crux::property::PropertyKey::from_utf8("0"),
            Value::Number(99.0),
        )
        .unwrap();
    proto
        .create_data_property_or_throw(&crux::string::JsString::from_utf8("m"), Value::Number(1.0))
        .unwrap();
    let ordinary = crux::object::JsObject::ordinary_object_create(Some(proto));
    let array = crux::object::JsObject::array_create(Some(proto), 0.0).expect("array");
    let map_id = array.map.get().expect("array map").id();
    assert_eq!(
        ordinary.map.get().expect("ordinary map").id(),
        map_id,
        "arrays share the canonical map for the prototype"
    );
    let ordinary_value = ordinary.self_value();
    let array_value = array.self_value();
    assert!(!array.vector_diverges());

    // A dense element owns a canonical numeric index key outside the vector.
    let index_name = crux::intern_utf8("0");
    let index_js = crux::lookup(index_name);
    assert_eq!(
        crate::context::get_property(&mut agent, &ordinary_value, &index_js, ordinary_value)
            .unwrap(),
        Value::Number(99.0)
    );
    Vm::resolve_chain_cell(&mut agent, &ordinary_value, index_name);
    assert_eq!(
        agent.member_chain_map_cells[Vm::member_map_cell_index(map_id, index_name)].id,
        map_id
    );
    assert!(
        array
            .create_data_property_index(0, Value::Number(7.0))
            .unwrap()
    );
    assert!(
        !array.vector_diverges(),
        "the dense element stays in the buffer"
    );
    assert!(!Vm::chain_map_own_absent(&array, index_name));
    assert_eq!(
        Vm::member_chain_get(&mut agent, &array_value, index_name),
        None,
        "a dense element index must not be masked by the chain cell"
    );
    assert_eq!(
        crate::context::get_property(&mut agent, &array_value, &index_js, array_value).unwrap(),
        Value::Number(7.0)
    );

    // A non-index prototype method is served by the clean Array's map cell.
    let method = crux::intern_utf8("m");
    let method_js = crux::lookup(method);
    assert_eq!(
        crate::context::get_property(&mut agent, &ordinary_value, &method_js, ordinary_value)
            .unwrap(),
        Value::Number(1.0)
    );
    Vm::resolve_chain_cell(&mut agent, &ordinary_value, method);
    assert!(Vm::chain_map_own_absent(&array, method));
    assert_eq!(
        Vm::member_chain_get(&mut agent, &array_value, method),
        Some(Value::Number(1.0)),
        "an array with only the length mirror is proven free of a non-index name"
    );
    // An own string key on the array marks divergence and takes the exact path.
    assert!(
        array
            .define_property_key(
                &crux::property::PropertyKey::String(method),
                &crux::property::PropertyDescriptor {
                    value: Some(Value::Number(5.0)),
                    writable: Some(false),
                    enumerable: Some(true),
                    configurable: Some(true),
                    get: None,
                    set: None,
                },
            )
            .unwrap()
    );
    assert!(array.vector_diverges());
    assert!(!Vm::chain_map_own_absent(&array, method));
    assert_eq!(
        Vm::member_chain_get(&mut agent, &array_value, method),
        None,
        "an array string key in the vector declines the map cell"
    );
    assert_eq!(
        crate::context::get_property(&mut agent, &array_value, &method_js, array_value).unwrap(),
        Value::Number(5.0)
    );
}

#[test]
fn a_deferred_and_a_materialized_receiver_still_take_the_map_chain_cell() {
    let mut agent = Agent::new();
    agent.initialize_host_defined_realm().unwrap();
    let proto = crux::object::JsObject::ordinary_object_create(None);
    proto
        .create_data_property_or_throw(&crux::string::JsString::from_utf8("m"), Value::Number(1.0))
        .unwrap();
    let key_x = crux::property::PropertyKey::from_utf8("x");
    let a = crux::object::JsObject::ordinary_object_create(Some(proto));
    let b = crux::object::JsObject::ordinary_object_create(Some(proto));
    assert!(a.fresh_data_define(&key_x, Value::Number(10.0)));
    assert!(b.fresh_data_define(&key_x, Value::Number(20.0)));
    assert!(a.props_deferred.get() && b.props_deferred.get());
    assert_eq!(
        a.map.get().expect("map").id(),
        b.map.get().expect("map").id()
    );
    let materialized = crux::object::JsObject::ordinary_object_create(Some(proto));
    assert!(materialized.fresh_data_define(&key_x, Value::Number(30.0)));
    assert_eq!(materialized.own_property_keys().unwrap(), vec![key_x]);
    assert!(!materialized.props_deferred.get());
    assert!(
        !materialized.vector_diverges(),
        "an exact rebuild from the map leaves the vector clean"
    );
    assert_eq!(
        materialized.map.get().expect("map").id(),
        a.map.get().expect("map").id(),
        "the materialized receiver shares the shape"
    );
    let a_value = a.self_value();
    let b_value = b.self_value();
    let name = crux::intern_utf8("m");
    let name_js = crux::lookup(name);
    assert_eq!(
        crate::context::get_property(&mut agent, &a_value, &name_js, a_value).unwrap(),
        Value::Number(1.0)
    );
    Vm::resolve_chain_cell(&mut agent, &a_value, name);
    let map_id = a.map.get().expect("map").id();
    assert_eq!(
        agent.member_chain_map_cells[Vm::member_map_cell_index(map_id, name)].id,
        map_id
    );
    assert!(
        Vm::chain_map_own_absent(&b, name),
        "the deferred receiver's own keys are its map descriptors"
    );
    assert_eq!(
        Vm::member_chain_get(&mut agent, &b_value, name),
        Some(Value::Number(1.0))
    );
    assert!(
        Vm::chain_map_own_absent(&materialized, name),
        "a clean materialized receiver with named properties needs no scan"
    );
    assert_eq!(
        Vm::member_chain_get(&mut agent, &materialized.self_value(), name),
        Some(Value::Number(1.0))
    );
}

#[test]
fn exotic_receivers_keep_exact_member_reads() {
    let mut agent = Agent::new();
    agent.initialize_host_defined_realm().unwrap();
    let result = agent
        .run_script(
            "(function () {
                 var ta = new Uint8Array(4);
                 ta[0] = 7;
                 var sub = ta.subarray;
                 Object.defineProperty(ta, 'm', {
                     value: 5, writable: false, enumerable: true, configurable: true
                 });
                 function argsCheck(a, b) {
                     return arguments[0] === 1 && arguments[1] === 2
                         && arguments.length === 2 && arguments.callee === argsCheck;
                 }
                 var taOk = ta[0] === 7 && ta.length === 4
                     && typeof sub === 'function' && ta.m === 5;
                 return taOk && argsCheck(1, 2);
             })()",
        )
        .expect("the exotic receiver script");
    assert_eq!(result.as_boolean(), Some(true));
}

#[test]
fn an_own_value_cell_serves_the_read_before_the_chain_probe() {
    let mut agent = Agent::new();
    agent.initialize_host_defined_realm().unwrap();
    let vm = Vm::new(crate::env::new_declarative_environment(None), false);
    let object = agent
        .run_script("(function () { var o = { x: 1 }; return o; })()")
        .expect("the own-property object");
    let name = crux::intern_utf8("x");

    assert_eq!(
        vm.get_member_name(&mut agent, object, name)
            .expect("the first own read"),
        Value::Number(1.0)
    );
    let object_ref = Vm::cell_object(&object).expect("a plain object is cell-backed");
    let cell =
        agent.roots.member_value_cells[Vm::member_value_cell_index(object_ref.id(), name)].get();
    assert_eq!(
        (cell.id, cell.name, cell.generation),
        (object_ref.id(), name, object_ref.generation()),
        "the own data read warms the value cell the early probe compares"
    );
    assert_eq!(
        vm.get_member_name(&mut agent, object, name)
            .expect("the warm own read"),
        Value::Number(1.0)
    );

    // A store that bumps the generation invalidates the warm value cell; the
    // re-read must observe the new value rather than the stale cached one.
    let generation = object_ref.generation();
    object_ref
        .set_key(
            &crux::property::PropertyKey::String(name),
            Value::Number(2.0),
            true,
        )
        .expect("the own-property store");
    assert_ne!(
        object_ref.generation(),
        generation,
        "the store bumps the generation"
    );
    assert_eq!(
        vm.get_member_name(&mut agent, object, name)
            .expect("the post-store own read"),
        Value::Number(2.0),
        "the stale value cell must be rejected"
    );

    // A prototype method still resolves through the chain probe.
    let array = agent
        .run_script("(function () { var a = [1, 2]; return a; })()")
        .expect("the array");
    let push = crux::intern_utf8("push");
    let read = vm
        .get_member_name(&mut agent, array, push)
        .expect("the prototype method read");
    let array_ref = Vm::cell_object(&array).expect("the array is cell-backed");
    let proto = array_ref
        .get_prototype_of()
        .expect("the prototype query")
        .expect("Array.prototype");
    let expected = proto
        .get(&crux::lookup(push))
        .expect("Array.prototype.push");
    assert_eq!(
        read, expected,
        "the chain probe still resolves a prototype method"
    );
}

#[test]
fn a_chain_cell_epoch_fast_path_revalidates_and_re_reads_live() {
    let mut agent = Agent::new();
    agent.initialize_host_defined_realm().unwrap();
    let value = agent
        .run_script("(function () { function P() {} P.prototype.m = 1; return new P(); })()")
        .expect("the prototype-chain script");
    let name = crux::intern_utf8("m");
    let vm = Vm::new(crate::env::new_declarative_environment(None), false);
    assert_eq!(
        vm.get_member_name(&mut agent, value, name)
            .expect("the first chain read"),
        Value::Number(1.0)
    );
    let ValueKind::Object(receiver) = value.kind() else {
        panic!("the script returns the instance");
    };
    let proto = receiver
        .get_prototype_of()
        .expect("the prototype query")
        .expect("P.prototype");
    let map_id = receiver.map.get().expect("the instance map").id();
    let recorded_epoch =
        agent.member_chain_map_cells[Vm::member_map_cell_index(map_id, name)].epoch;
    assert_ne!(
        recorded_epoch, 0,
        "the map-keyed chain cell records the live prototype epoch"
    );
    // While the epoch is unchanged the probe serves the derived value cell
    // without walking the chain.
    assert_eq!(
        Vm::member_chain_get(&mut agent, &value, name),
        Some(Value::Number(1.0))
    );

    // A structural change on the registered prototype advances the epoch; the
    // stale resolution must not serve the pre-write value.
    let epoch_before = crux::object::PROTOTYPE_EPOCH.load(std::sync::atomic::Ordering::Relaxed);
    proto
        .set_key(
            &crux::property::PropertyKey::String(name),
            Value::Number(2.0),
            true,
        )
        .expect("the prototype store");
    assert!(
        crux::object::PROTOTYPE_EPOCH.load(std::sync::atomic::Ordering::Relaxed) > epoch_before,
        "a registered prototype's own-property change advances the epoch"
    );
    assert_eq!(
        vm.get_member_name(&mut agent, value, name)
            .expect("the post-mutation chain read"),
        Value::Number(2.0),
        "the stale chain resolution is re-validated and observes the new value"
    );

    // The re-resolution re-stamped the epoch. A cold derived value cell still
    // serves the read through the recorded vector slot and re-warms the cell.
    let vindex = Vm::member_value_cell_index(proto.id(), name);
    agent.roots.member_value_cells[vindex].set(MemberValueCell::empty());
    assert_eq!(
        Vm::member_chain_get(&mut agent, &value, name),
        Some(Value::Number(2.0)),
        "a cold value cell falls through to the recorded slot"
    );
    let vcell = agent.roots.member_value_cells[vindex].get();
    assert_eq!(
        (vcell.id, vcell.name, vcell.generation),
        (proto.id(), name, proto.generation()),
        "the slot re-read re-warms the derived value cell"
    );
}

#[test]
fn a_map_keyed_chain_cell_validates_the_receiver_prototype() {
    // Two objects on the same map can have different [[Prototype]]s
    // (`setPrototypeOf` does not change the map): the map-keyed chain cell
    // is shared by shape id, so it must still check that the receiver's
    // direct prototype is the recorded link before the epoch path serves it.
    let mut agent = Agent::new();
    agent.initialize_host_defined_realm().unwrap();
    let result = agent
        .run_script(
            "(function () {
                 function make() { return { x: 1 }; }
                 var a = make();
                 var b = make();
                 Object.setPrototypeOf(a, { m: 11 });
                 Object.setPrototypeOf(b, { m: 22 });
                 var x = a.m;
                 return b.m + x * 100;
             })()",
        )
        .expect("the shared-map prototype script");
    assert_eq!(
        result.as_number(),
        Some(1122.0),
        "two same-map receivers with different prototypes must not share a chain resolution"
    );
}

/// A host class whose reads are all the engine's ordinary internal method,
/// which is the first read-caching level.
#[derive(Debug)]
struct OrdinaryReadsHost;

impl crux::host::HostOps for OrdinaryReadsHost {
    fn read_caching(&self) -> Option<crux::host::ReadCaching> {
        Some(crux::host::ReadCaching::Ordinary)
    }
}

/// A host class with a `get` that answers only a key resolving nowhere on
/// its storage or chain, which is the contract the second level states.
#[derive(Debug)]
struct NeverShadowingHost {
    dynamic: std::cell::Cell<u32>,
}

impl crux::host::HostOps for NeverShadowingHost {
    fn read_caching(&self) -> Option<crux::host::ReadCaching> {
        Some(crux::host::ReadCaching::NeverShadowing)
    }

    fn get(
        &self,
        _object: &crux::object::JsObject,
        key: &crux::property::PropertyKey,
        _receiver: &Value,
    ) -> Option<Result<Value, crux::error::JsError>> {
        (key.display_string() == "dynamic")
            .then(|| Ok(Value::Number(f64::from(self.dynamic.get()))))
    }
}

/// A host class that answers every read itself, so no member cell may
/// describe its storage.
#[derive(Debug)]
struct AnswersReadsHost;

impl crux::host::HostOps for AnswersReadsHost {
    fn get(
        &self,
        _object: &crux::object::JsObject,
        _key: &crux::property::PropertyKey,
        _receiver: &Value,
    ) -> Option<Result<Value, crux::error::JsError>> {
        Some(Ok(Value::Number(9.0)))
    }
}

#[test]
fn a_host_receiver_is_cached_only_under_a_read_caching_level() {
    // A host object is outside the member cells unless its class declares
    // that it answers no read, because a record is produced from the
    // engine's own storage and would hide a hook's answer. The declared
    // class caches exactly like an ordinary receiver; the answering class
    // records nothing, so every read still runs its hook.
    let mut agent = Agent::new();
    agent.initialize_host_defined_realm().unwrap();
    let name = crux::intern_utf8("m");
    let value = Value::Number(1.5);

    let proto = crux::object::JsObject::ordinary_object_create(None);
    proto
        .create_data_property_or_throw(&crux::string::JsString::from_utf8("m"), value)
        .unwrap();

    for (ops, cacheable) in [
        (
            std::rc::Rc::new(OrdinaryReadsHost) as std::rc::Rc<dyn crux::host::HostOps>,
            true,
        ),
        (
            std::rc::Rc::new(AnswersReadsHost) as std::rc::Rc<dyn crux::host::HostOps>,
            false,
        ),
    ] {
        let host = crux::object::JsObject::host_object_create(ops, Some(proto));
        let receiver = host.self_value();
        let read =
            crate::context::get_property(&mut agent, &receiver, &crux::lookup(name), receiver)
                .expect("the prototype read");
        assert_eq!(read, if cacheable { value } else { Value::Number(9.0) });
        Vm::resolve_chain_cell(&mut agent, &receiver, name);
        let served = Vm::member_chain_get(&mut agent, &receiver, name);
        assert_eq!(
            served.is_some(),
            cacheable,
            "a host receiver is a chain-cache receiver only when it declared \
                 that its reads are ordinary"
        );
        if cacheable {
            assert_eq!(served, Some(value), "the record re-reads the link's slot");
        }
    }

    // The own-data lane: the same admission, and an engine write invalidates
    // the recorded value instead of leaving the pre-write one to be served.
    let own = crux::object::JsObject::host_object_create(std::rc::Rc::new(OrdinaryReadsHost), None);
    own.create_data_property_or_throw(&crux::string::JsString::from_utf8("m"), value)
        .unwrap();
    let receiver = own.self_value();
    let first = crate::context::get_property(&mut agent, &receiver, &crux::lookup(name), receiver)
        .expect("the own read");
    assert_eq!(first, value);
    Vm::resolve_member_cell(&mut agent, &receiver, name);
    assert_eq!(
        Vm::member_cell_get(&mut agent, &receiver, name),
        Some(value)
    );

    let generation = own.generation();
    own.set_key(
        &crux::property::PropertyKey::String(name),
        Value::Number(2.0),
        true,
    )
    .expect("the write");
    assert_ne!(own.generation(), generation, "a store bumps the generation");
    assert_eq!(
        Vm::member_cell_get(&mut agent, &receiver, name),
        Some(Value::Number(2.0)),
        "the generation mismatch must not leave the pre-write value servable"
    );
}

#[test]
fn a_get_hook_that_never_shadows_leaves_the_chain_cache_usable() {
    // The second level admits a class that answers `get` for keys nothing
    // resolves, because such an answer is never recorded: `resolve_*_cell`
    // records only a resolution of the object's own storage or a plain
    // chain link, so a key the hook answers leaves both cells cold. A key
    // that does resolve is cached, and the hook — which the contract keeps
    // from shadowing it — is skipped on the hit.
    let mut agent = Agent::new();
    agent.initialize_host_defined_realm().unwrap();
    let name = crux::intern_utf8("m");
    let value = Value::Number(1.5);

    let proto = crux::object::JsObject::ordinary_object_create(None);
    proto
        .create_data_property_or_throw(&crux::string::JsString::from_utf8("m"), value)
        .unwrap();
    let ops = std::rc::Rc::new(NeverShadowingHost {
        dynamic: std::cell::Cell::new(7),
    });
    let host = crux::object::JsObject::host_object_create(ops.clone(), Some(proto));
    let receiver = host.self_value();

    let resolved =
        crate::context::get_property(&mut agent, &receiver, &crux::lookup(name), receiver)
            .expect("the prototype read");
    assert_eq!(resolved, value);
    Vm::resolve_chain_cell(&mut agent, &receiver, name);
    assert_eq!(
        Vm::member_chain_get(&mut agent, &receiver, name),
        Some(value),
        "a resolved key is cached although the class has a get hook"
    );

    // A key the hook answers resolves nowhere, so recording it is a no-op
    // and the answer stays live across a change the engine never sees.
    let dynamic = crux::intern_utf8("dynamic");
    let first =
        crate::context::get_property(&mut agent, &receiver, &crux::lookup(dynamic), receiver)
            .expect("the dynamic read");
    assert_eq!(first, Value::Number(7.0));
    Vm::resolve_member_cell(&mut agent, &receiver, dynamic);
    Vm::resolve_chain_cell(&mut agent, &receiver, dynamic);
    assert_eq!(Vm::member_cell_get(&mut agent, &receiver, dynamic), None);
    assert_eq!(Vm::member_chain_get(&mut agent, &receiver, dynamic), None);

    ops.dynamic.set(9);
    let second =
        crate::context::get_property(&mut agent, &receiver, &crux::lookup(dynamic), receiver)
            .expect("the second dynamic read");
    assert_eq!(
        second,
        Value::Number(9.0),
        "nothing was recorded for a hook-answered key, so the read is live"
    );
}

#[test]
fn an_interpreted_store_keeps_a_vector_free_receiver_deferred() {
    // The first store to a vector-free (Option-3) object runs the full
    // [[Set]] and then records the warm-store cell. Resolving that cell's
    // slot through `property_slot` materializes the vector, which turns
    // every later compiled store into the descriptor-resolving helper; the
    // record must resolve the map ordinal instead.
    let mut agent = Agent::new();
    agent.initialize_host_defined_realm().unwrap();
    let value = agent
        .run_script("(function () { var o = {a: 1, b: 2}; o.b = 3; return o; })()")
        .expect("the script");
    let ValueKind::Object(object) = value.kind() else {
        panic!("the script returns the object");
    };
    let key = crux::PropertyKey::String(crux::intern_utf8("b"));
    let atom = crux::intern_utf8("b");
    assert_eq!(
        object.deferred_field_value(&key),
        Some((1, Value::Number(3.0))),
        "the warm-store record must not materialize the vector"
    );
    let map = object.map.get().expect("the object keeps its map");
    let map_cell = &agent.member_map_cells[Vm::member_map_cell_index(map.id(), atom)];
    assert!(
        map_cell.map_id == map.id() && map_cell.name == atom,
        "the compiled store's shape probe must find the recorded cell"
    );
}

/// Every step that re-enters the VM with a fresh frame disqualifies a leaf
/// (see [`steps_are_leaf`]), and `Step::CallApply` is one of them: its handler
/// calls the resolved `call`/`apply` directly when that is the realm's
/// intrinsic and otherwise **withdraws** the call for the driver to perform —
/// a re-entry a leaf body cannot express. Omitting it from the list made a
/// body containing one leaf-eligible, and the withdrawal then surfaced as
/// `withdrawn call escaped a leaf body` from deno's `node:stream`
/// `Readable.from`, which is the case this pins.
#[test]
fn a_call_apply_site_is_not_leaf_eligible() {
    let apply = [Step::CallApply {
        argc: 2,
        kind: ApplyKind::Call,
        span: crux::Span::empty(0),
    }];
    assert!(!steps_are_leaf(&apply), "CallApply re-enters the VM");
    // The counterpart, so the assertion is about `CallApply` rather than
    // about a list that happens to refuse everything.
    assert!(steps_are_leaf(&[Step::Push(Value::Number(1.0)), Step::Pop]));
}

fn bin_imm(op: BinaryOp, imm: f64) -> LeafOp {
    LeafOp::BinImm { op, imm }
}

#[test]
fn reg_int_constants_lattice() {
    // i32-range integers are `Int`; larger integrals are `Integer`;
    // fractional/NaN/infinite are `Unknown`.
    assert_eq!(const_reg_int(Value::Number(5.0)), RegInt::Int);
    assert_eq!(const_reg_int(Value::Number(-2147483648.0)), RegInt::Int);
    assert_eq!(const_reg_int(Value::Number(1e30)), RegInt::Integer);
    assert_eq!(const_reg_int(Value::Number(0.5)), RegInt::Unknown);
    assert_eq!(const_reg_int(Value::Number(f64::NAN)), RegInt::Unknown);
    assert_eq!(const_reg_int(Value::Number(f64::INFINITY)), RegInt::Unknown);
    assert_eq!(const_reg_int(Value::Undefined), RegInt::Unknown);
}

#[test]
fn reg_int_bitwise_is_total() {
    // `& | ^ << >>` are total `ToInt32` whatever the operand knowledge, so
    // they always produce `Int`; `>>>` is `ToUint32` (can exceed i32).
    for op in [
        BinaryOp::BitAnd,
        BinaryOp::BitXor,
        BinaryOp::BitOr,
        BinaryOp::LeftShift,
        BinaryOp::RightShift,
    ] {
        assert_eq!(
            combine_reg_int(RegInt::Unknown, op, RegInt::Unknown, false),
            RegInt::Int,
            "{op:?} of two unknowns"
        );
    }
    assert_eq!(
        combine_reg_int(
            RegInt::Unknown,
            BinaryOp::UnsignedRightShift,
            RegInt::Unknown,
            false
        ),
        RegInt::Integer
    );
}

#[test]
fn reg_int_arith_stays_integral_but_leaves_i32() {
    // The sum/product of two int32s can overflow i32, so the result is only
    // `Integer` — never `Int`.
    for op in [BinaryOp::Add, BinaryOp::Sub, BinaryOp::Mul] {
        assert_eq!(
            combine_reg_int(RegInt::Int, op, RegInt::Int, false),
            RegInt::Integer
        );
        assert_eq!(
            combine_reg_int(RegInt::Int, op, RegInt::Unknown, false),
            RegInt::Unknown
        );
    }
}

#[test]
fn reg_int_rem_needs_a_nonzero_integer_divisor() {
    assert_eq!(
        combine_reg_int(RegInt::Integer, BinaryOp::Rem, RegInt::Int, true),
        RegInt::Integer
    );
    // A zero divisor yields NaN — not integral.
    assert_eq!(
        combine_reg_int(RegInt::Integer, BinaryOp::Rem, RegInt::Int, false),
        RegInt::Unknown
    );
}

#[test]
fn reg_int_mulmod_chain_is_integer() {
    // The `%` bench body's left operand: `i * 31 + 5`, with the counter
    // proven int32.
    let ops = [
        LeafOp::LoadCounter,
        bin_imm(BinaryOp::Mul, 31.0),
        bin_imm(BinaryOp::Add, 5.0),
    ];
    assert_eq!(reg_int_acc(&ops, RegInt::Int), RegInt::Integer);
    // Without the counter proof it is unknown.
    assert_eq!(reg_int_acc(&ops, RegInt::Unknown), RegInt::Unknown);
    // The `% 7` itself stays integral (a nonzero constant divisor).
    let mut with_rem = ops.to_vec();
    with_rem.push(bin_imm(BinaryOp::Rem, 7.0));
    assert_eq!(reg_int_acc(&with_rem, RegInt::Int), RegInt::Integer);
}

#[test]
fn reg_int_masked_counter_is_int() {
    // The A2 RHS `i & 255` is `Int` regardless of the counter's
    // integrality (the bitwise result is always a signed i32).
    let ops = [LeafOp::LoadCounter, bin_imm(BinaryOp::BitAnd, 255.0)];
    assert_eq!(reg_int_acc(&ops, RegInt::Unknown), RegInt::Int);
    assert_eq!(reg_int_acc(&ops, RegInt::Int), RegInt::Int);
}

#[test]
fn reg_int_slot_flow_tracks_stores() {
    // A stored constant's type is read back through the slot.
    let ops = [
        LeafOp::LoadConst(Value::Number(5.0)),
        LeafOp::StoreReg {
            slot: 3,
            tdz: false,
        },
        LeafOp::LoadReg {
            slot: 3,
            tdz: false,
        },
    ];
    let (acc, slots) = reg_int_provenance(&ops, RegInt::Unknown);
    assert_eq!(acc, RegInt::Int);
    assert_eq!(slots.get(&3), Some(&RegInt::Int));
    // An update can leave the i32 range, so it only preserves `Integer`.
    let ops = [
        LeafOp::LoadConst(Value::Number(2147483647.0)),
        LeafOp::StoreReg {
            slot: 1,
            tdz: false,
        },
        LeafOp::UpdateReg {
            slot: 1,
            tdz: false,
            op: syntax::ast::UpdateOp::Increment,
        },
        LeafOp::LoadReg {
            slot: 1,
            tdz: false,
        },
    ];
    assert_eq!(reg_int_acc(&ops, RegInt::Unknown), RegInt::Integer);
}

#[test]
fn reg_int_member_read_is_unknown() {
    // A string append (and every member read) resets the accumulator's
    // integrality.
    let ops = [
        LeafOp::LoadReg {
            slot: 0,
            tdz: false,
        },
        LeafOp::BuilderAppend { slot: 1 },
    ];
    assert_eq!(reg_int_acc(&ops, RegInt::Int), RegInt::Unknown);
}

#[test]
fn int_lane_wrap_exactness_and_casts() {
    // `Mul` keeps only a small constant rhs: the f64 product must stay
    // within 2^53, i.e. `|rhs| <= 2^22` for an i32 slot. A larger (or
    // computed) rhs can round and the wrapping low bits diverge.
    assert!(rhs_keeps_wrap_exact(BinaryOp::Mul, &IntRhs::Imm(1 << 22)));
    assert!(!rhs_keeps_wrap_exact(
        BinaryOp::Mul,
        &IntRhs::Imm((1 << 22) + 1)
    ));
    assert!(!rhs_keeps_wrap_exact(
        BinaryOp::Mul,
        &IntRhs::Imm(-(1 << 23))
    ));
    assert!(!rhs_keeps_wrap_exact(BinaryOp::Mul, &IntRhs::Counter));
    assert!(!rhs_keeps_wrap_exact(
        BinaryOp::Mul,
        &IntRhs::CounterChecked
    ));
    assert!(!rhs_keeps_wrap_exact(BinaryOp::Mul, &IntRhs::Acc));
    for op in [BinaryOp::Add, BinaryOp::Sub] {
        assert!(rhs_keeps_wrap_exact(op, &IntRhs::Counter));
        assert!(rhs_keeps_wrap_exact(op, &IntRhs::Acc));
    }

    // The lane's wrapping arithmetic and i32 bitwise/shift semantics.
    assert_eq!(wrap_int(BinaryOp::Add, i32::MAX, 1), i32::MIN);
    assert_eq!(wrap_int(BinaryOp::Mul, 1 << 16, 1 << 16), 0);
    assert_eq!(bitwise_i32(BinaryOp::BitAnd, 0x0f0f, 0x00ff), 0x000f);
    assert_eq!(
        bitwise_i32(BinaryOp::UnsignedRightShift, -1, 1),
        0x7fff_ffff
    );
    assert_eq!(bitwise_i32(BinaryOp::LeftShift, 1, 33), 2);
}

#[test]
fn int_lane_mul_shape_is_bounded() {
    let shape = |imm: f64| {
        vec![
            LeafOp::BinImmLocal {
                op: BinaryOp::Mul,
                slot: 1,
                tdz: false,
                imm,
            },
            LeafOp::BinImm {
                op: BinaryOp::BitOr,
                imm: 0.0,
            },
            LeafOp::StoreReg {
                slot: 1,
                tdz: false,
            },
        ]
    };
    assert!(int_rmw_shape(&shape(3.0), RegInt::Unknown).is_some());
    assert!(int_rmw_shape(&shape(4194304.0), RegInt::Unknown).is_some());
    assert!(int_rmw_shape(&shape(4194305.0), RegInt::Unknown).is_none());
    assert!(int_rmw_shape(&shape(1073741825.0), RegInt::Unknown).is_none());
}

#[test]
fn int_lane_counter_shape_splits_on_the_proof() {
    let ops = [
        LeafOp::LoadCounter,
        LeafOp::BinLeftReg {
            op: BinaryOp::Add,
            slot: 1,
        },
        LeafOp::BinImm {
            op: BinaryOp::BitOr,
            imm: 0.0,
        },
        LeafOp::StoreReg {
            slot: 1,
            tdz: false,
        },
    ];
    // A proven-int32 counter takes the guardless conversion; an unproven
    // one the guarded conversion.
    assert!(matches!(
        int_rmw_shape(&ops, RegInt::Int),
        Some((_, _, _, IntRhs::Counter, _))
    ));
    assert!(matches!(
        int_rmw_shape(&ops, RegInt::Unknown),
        Some((_, _, _, IntRhs::CounterChecked, _))
    ));
}

/// A for-in over a FRESHLY created object every iteration goes through the
/// shape-keyed enumeration cache (same map, different object): the list it
/// serves must still be that object's own keys, in order, every time.
#[test]
fn for_in_over_a_fresh_object_each_iteration_yields_its_keys() {
    let mut agent = Agent::new();
    agent.initialize_host_defined_realm().unwrap();
    let result = agent
        .run_script(
            "(function () {
                     var out = '';
                     for (var i = 0; i < 3; i++) {
                         var o = { a: 1, b: 2, c: 3 };
                         for (var k in o) { out += k; }
                         out += '|';
                     }
                     return out;
                 })()",
        )
        .expect("the fresh-object for-in script");
    let text = result
        .as_string()
        .map(|string| string.to_string_lossy())
        .unwrap_or_default();
    assert_eq!(text, "abc|abc|abc|");
}

/// The shape cache serves a whole (level, key) list, so everything that
/// shapes it has to survive the sharing: an own non-enumerable key is not
/// yielded, a prototype's enumerable key is, and an own key shadows the
/// prototype's (the dedup order).
#[test]
fn a_shape_cached_enumeration_keeps_prototype_and_enumerable_rules() {
    let mut agent = Agent::new();
    agent.initialize_host_defined_realm().unwrap();
    let result = agent
        .run_script(
            "(function () {
                     var out = '';
                     var proto = { p: 1, shared: 2 };
                     for (var i = 0; i < 2; i++) {
                         var o = Object.create(proto);
                         o.a = 1;
                         o.shared = 3;
                         Object.defineProperty(o, 'hidden', {
                             value: 4, enumerable: false, writable: true, configurable: true,
                         });
                         for (var k in o) { out += k + '=' + o[k] + ','; }
                         out += '|';
                     }
                     return out;
                 })()",
        )
        .expect("the prototype for-in script");
    let text = result
        .as_string()
        .map(|string| string.to_string_lossy())
        .unwrap_or_default();
    assert_eq!(text, "a=1,shared=3,p=1,|a=1,shared=3,p=1,|");
}

/// A key deleted after one enumeration is gone from the next one even
/// though the shape (and so the cached list) has to change.
#[test]
fn a_deleted_key_leaves_a_shape_cached_enumeration() {
    let mut agent = Agent::new();
    agent.initialize_host_defined_realm().unwrap();
    let result = agent
        .run_script(
            "(function () {
                     var out = '';
                     for (var i = 0; i < 3; i++) {
                         var o = { a: 1, b: 2 };
                         delete o.b;
                         for (var k in o) { out += k; }
                         out += '|';
                     }
                     return out;
                 })()",
        )
        .expect("the delete for-in script");
    let text = result
        .as_string()
        .map(|string| string.to_string_lossy())
        .unwrap_or_default();
    assert_eq!(text, "a|a|a|");
}

/// Same map, different prototype: the chain snapshot is what makes a
/// shape-cached list valid, so changing the prototype of a fresh object
/// must change the enumeration.
#[test]
fn a_changed_prototype_misses_the_shape_cache() {
    let mut agent = Agent::new();
    agent.initialize_host_defined_realm().unwrap();
    let result = agent
        .run_script(
            "(function () {
                     var out = '';
                     var first = { x: 1 };
                     var second = { y: 2 };
                     for (var i = 0; i < 2; i++) {
                         var o = {};
                         Object.setPrototypeOf(o, i === 0 ? first : second);
                         for (var k in o) { out += k; }
                         out += '|';
                     }
                     return out;
                 })()",
        )
        .expect("the prototype-change for-in script");
    let text = result
        .as_string()
        .map(|string| string.to_string_lossy())
        .unwrap_or_default();
    assert_eq!(text, "x|y|");
}

/// A property the live map does not describe (a non-default attribute
/// define) keeps the object off the shape cache — the exact path has to
/// enumerate it anyway, and in insertion order.
#[test]
fn a_vector_only_property_still_enumerates() {
    let mut agent = Agent::new();
    agent.initialize_host_defined_realm().unwrap();
    let result = agent
        .run_script(
            "(function () {
                     var out = '';
                     for (var i = 0; i < 2; i++) {
                         var o = {};
                         Object.defineProperty(o, 'a', {
                             value: 1, enumerable: true, writable: false, configurable: false,
                         });
                         o.b = 2;
                         for (var k in o) { out += k; }
                         out += '|';
                     }
                     return out;
                 })()",
        )
        .expect("the vector-only for-in script");
    let text = result
        .as_string()
        .map(|string| string.to_string_lossy())
        .unwrap_or_default();
    assert_eq!(text, "ab|ab|");
}

/// A no-substitution template literal compiles into the per-body constant
/// pool (`Step::PushConst`) rather than a per-evaluation `PushStr`. The
/// interpreter pushes the pooled `Value` (boxed once), and the pool is the
/// only GC edge that keeps it alive.
#[test]
fn a_template_literal_is_pooled_once_per_body() {
    let program = parser::parse_script("`abc`; `abc`;").expect("the template script");
    let body = compile_statements(&program.body, false, true, false).expect("the compiled body");
    let pooled: Vec<u32> = body
        .steps
        .iter()
        .filter_map(|step| match step {
            Step::PushConst(index) => Some(*index),
            _ => None,
        })
        .collect();
    assert_eq!(pooled.len(), 2, "both literals emit PushConst");
    assert_eq!(
        body.consts.len(),
        pooled.len(),
        "each literal is boxed into the pool once"
    );
    // No `PushStr` remains: the seam is on by default.
    assert!(
        !body
            .steps
            .iter()
            .any(|step| matches!(step, Step::PushStr(_))),
        "the pooled emission replaces PushStr"
    );
    for &index in &pooled {
        assert!(
            body.consts
                .get(index as usize)
                .is_some_and(|value| matches!(value.kind(), ValueKind::String(_))),
            "the pool entry is a pooled string value"
        );
    }

    // The pooled value evaluates to the same literal.
    let mut agent = Agent::new();
    agent.initialize_host_defined_realm().unwrap();
    let result = agent
        .run_script("var s = ''; for (var i = 0; i < 3; i++) { s += `ab`; } s")
        .expect("the pooled-template loop");
    assert_eq!(
        result.as_string().map(|s| s.to_string_lossy()),
        Some("ababab".to_string())
    );
}

/// The general nested lane runs a scope-less env-path body on the caller's Vm:
/// sloppy `this`, `arguments`, and a closure capturing a local that outlives
/// the call must match `ordinary_call`'s environment-path semantics.
#[test]
fn nested_env_path_call_binds_this_arguments_and_closures() {
    let mut agent = Agent::new();
    agent.initialize_host_defined_realm().unwrap();
    let sample = agent
        .run_script(
            "(function callee(a) {\n                 with ({}) {}\n                 arguments;\n                 return a;\n             })",
        )
        .expect("the env-path sample");
    let ValueKind::Function(function) = sample.kind() else {
        panic!("the script must return the function");
    };
    let uncertified = agent
        .ecma_function(&function.id())
        .expect("the function record")
        .ir
        .as_ref()
        .is_some_and(|ir| ir.scope.is_none());
    assert!(uncertified, "`with` must force the environment path");
    let result = agent
        .run_script(
            "(function () {\n                 function callee(a) {\n                     with ({}) {}\n                     var len = arguments.length;\n                     var isGlobal = this === globalThis;\n                     var make = function (b) {\n                         return function () { return String(isGlobal) + ':' + len + ':' + a + '+' + b; };\n                     };\n                     return make(1);\n                 }\n                 var obj = { callee: callee };\n                 var closure = obj.callee(4);\n                 return closure() + '|' + callee(5)();\n             })()",
        )
        .expect("the env-path nested call");
    assert_eq!(
        result.as_string().map(|s| s.to_string_lossy()),
        Some("false:1:4+1|true:1:5+1".to_string())
    );
}

/// A nested vector-form call (`Step::Call` over a spread argument list) and a
/// try/throw escaping a nested body must both work on the shared Vm, and the
/// gate must admit the vector-call body.
#[test]
fn nested_body_with_vector_call_and_escaping_throw() {
    let mut agent = Agent::new();
    agent.initialize_host_defined_realm().unwrap();
    let spread = agent
        .run_script(
            "(function (list) {\n                 function sum() {\n                     var s = 0;\n                     for (var i = 0; i < arguments.length; i++) s += arguments[i];\n                     return s;\n                 }\n                 function callSum() { return sum(...list, 100); }\n                 return callSum;\n             })([1, 2, 3])",
        )
        .expect("the spread-call script");
    let ValueKind::Function(function) = spread.kind() else {
        panic!("the script must return the function");
    };
    {
        let record = agent
            .ecma_function(&function.id())
            .expect("the function record");
        let ir = record.ir.as_ref().expect("a compiled body");
        assert!(
            ir.steps
                .iter()
                .any(|step| matches!(step, Step::Call { .. })),
            "the spread call site must lower to Step::Call"
        );
        assert!(
            ir.nested_call_eligible(),
            "the nested lane gate must admit a vector-call body"
        );
    }
    let result = agent
        .run_script(
            "(function () {\n                 function sum() {\n                     var s = 0;\n                     for (var i = 0; i < arguments.length; i++) s += arguments[i];\n                     return s;\n                 }\n                 function spreadCaller(list) { return sum(...list, 100); }\n                 function thrower(x) {\n                     try { throw x; } catch (e) {\n                         if (x === 'rethrow') throw e + '!';\n                         return 'caught:' + e;\n                     }\n                 }\n                 function tryCaller(v) { return thrower(v); }\n                 var caught;\n                 try { tryCaller('rethrow'); } catch (e) { caught = 'outer:' + e; }\n                 return spreadCaller([1, 2, 3]) + '|' + tryCaller('ok') + '|' + caught;\n             })()",
        )
        .expect("the vector-call and throw script");
    assert_eq!(
        result.as_string().map(|s| s.to_string_lossy()),
        Some("106|caught:ok|outer:rethrow!".to_string())
    );
}

/// A nested call made from inside a caller's `try` and `for-of` must park and
/// restore the caller's control state, so the catch, iterator, and the loop
/// after it all see their own state.
#[test]
fn nested_call_inside_caller_try_and_for_of_restores_control_state() {
    let mut agent = Agent::new();
    agent.initialize_host_defined_realm().unwrap();
    let result = agent
        .run_script(
            "(function () {\n                 function add(a, b) { return a + b; }\n                 var log = [];\n                 try {\n                     for (var x of [1, 2, 3]) {\n                         log.push(add(x, 10));\n                         if (x === 2) throw { tag: 'stop' };\n                     }\n                 } catch (e) {\n                     log.push(e.tag);\n                 }\n                 var sum = 0;\n                 for (var y of [4, 5]) sum += add(y, 1);\n                 return log.join(',') + '|' + sum;\n             })()",
        )
        .expect("the nested-control-state script");
    assert_eq!(
        result.as_string().map(|s| s.to_string_lossy()),
        Some("11,12,stop|11".to_string())
    );
}

/// A nested base-constructor activation returns the receiver for a primitive or
/// missing return and the returned object for an object return.
#[test]
fn nested_construct_base_constructor_returns_the_receiver() {
    let mut agent = Agent::new();
    agent.initialize_host_defined_realm().unwrap();
    let result = agent
        .run_script(
            "(function () {\n                 function Point(x, y) { this.x = x; this.y = y; }\n                 function RetObj(x) { this.x = x; return { y: x + 1 }; }\n                 function RetPrim(x) { this.x = x; return 5; }\n                 var p = new Point(3, 4);\n                 var o = new RetObj(8);\n                 var q = new RetPrim(9);\n                 return p.x + ':' + p.y + '|' + o.x + ':' + o.y + '|' + q.x;\n             })()",
        )
        .expect("the nested construct script");
    assert_eq!(
        result.as_string().map(|s| s.to_string_lossy()),
        Some("3:4|undefined:9|9".to_string())
    );
}

/// A callee invoked while the caller is mid-`ArgsBase`/`ArgsSpread` must not
/// unwind the caller's partially built argument vector or boundary stack.
#[test]
fn nested_call_preserves_the_callers_partial_argument_vector() {
    let mut agent = Agent::new();
    agent.initialize_host_defined_realm().unwrap();
    let result = agent
        .run_script(
            "(function () {\n                 function id(x) { return x; }\n                 function sum() {\n                     var s = 0;\n                     for (var i = 0; i < arguments.length; i++) s += arguments[i];\n                     return s;\n                 }\n                 return sum(1, ...id([2, 3]), 4);\n             })()",
        )
        .expect("the mid-args caller script");
    assert_eq!(result.as_number(), Some(10.0));
}

/// `restore_scratch` must unwind a nested run's `Vm::args` / `args_base_stack`
/// appends back to the caller's watermark.
#[test]
fn restore_scratch_unwinds_the_args_watermark() {
    let mut vm = Vm::new(crate::env::new_declarative_environment(None), false);
    vm.args.push(Value::Number(1.0));
    vm.args_base_stack.push(0);
    let mut slot = std::mem::MaybeUninit::<VmScratch>::uninit();
    vm.save_scratch_init(&mut slot, false, false);
    // SAFETY: `save_scratch_init` initialized the slot above.
    let scratch = unsafe { slot.assume_init_ref() };
    vm.args.push(Value::Number(2.0));
    vm.args_base_stack.push(1);
    vm.restore_scratch(scratch);
    assert_eq!(vm.args.len(), 1, "the caller's built args survive");
    assert_eq!(
        vm.args_base_stack.len(),
        1,
        "the caller's argument boundary survives"
    );
    assert_eq!(vm.args[0].as_number(), Some(1.0));
}

/// A scope-less env-path constructor runs as a nested activation on the
/// caller's Vm: `this`, `new.target`, `arguments`, a closure capturing locals,
/// and the base-constructor return rule must all match `ordinary_construct`.
#[test]
fn nested_env_path_construct_binds_this_captures_arguments_and_return_rule() {
    let mut agent = Agent::new();
    agent.initialize_host_defined_realm().unwrap();
    let sample = agent
        .run_script("(function Ctor(a) { with ({}) {} })")
        .expect("the env-path constructor sample");
    let ValueKind::Function(function) = sample.kind() else {
        panic!("the script must return the constructor");
    };
    let uncertified = agent
        .ecma_function(&function.id())
        .expect("the function record")
        .ir
        .as_ref()
        .is_some_and(|ir| ir.scope.is_none());
    assert!(uncertified, "`with` must force the environment path");
    let result = agent
        .run_script(
            "(function () {\n\
                 function Ctor(a) {\n\
                     with ({}) {}\n\
                     this.a = a;\n\
                     this.nt = new.target === Ctor;\n\
                     var doubled = a * 2;\n\
                     this.len = arguments.length;\n\
                     this.read = () => doubled + a + arguments.length;\n\
                 }\n\
                 function RetObj(a) { with ({}) {} this.a = a; return { b: a + 1 }; }\n\
                 function RetPrim(a) { with ({}) {} this.a = a; return a + 1; }\n\
                 var c = new Ctor(3, 4);\n\
                 var o = new RetObj(5);\n\
                 var p = new RetPrim(6);\n\
                 return c.a + ':' + c.len + ':' + c.read() + ':' + c.nt + '|'\n\
                     + o.a + ':' + o.b + '|' + p.a;\n\
             })()",
        )
        .expect("the env-path constructor script");
    assert_eq!(
        result.as_string().map(|s| s.to_string_lossy()),
        Some("3:2:11:true|undefined:6|6".to_string())
    );
}

/// An env-path constructor that throws disposes its `using` resources, maps the
/// throw back to the caller, and leaves the caller's try/for-of state intact.
#[test]
fn nested_env_path_construct_throw_disposes_using_and_restores_caller() {
    let mut agent = Agent::new();
    agent.initialize_host_defined_realm().unwrap();
    let result = agent
        .run_script(
            "(function () {\n\
                 var log = [];\n\
                 function Failing(x) {\n\
                     with ({}) {}\n\
                     using resource = { [Symbol.dispose]() { log.push('dispose:' + x); } };\n\
                     this.x = x;\n\
                     if (x === 2) throw { tag: 'boom' };\n\
                 }\n\
                 var out = [];\n\
                 try {\n\
                     for (var i of [1, 2, 3]) {\n\
                         var c = new Failing(i);\n\
                         out.push(c.x);\n\
                     }\n\
                 } catch (e) {\n\
                     out.push('caught:' + e.tag);\n\
                 }\n\
                 return log.join(',') + '|' + out.join(',');\n\
             })()",
        )
        .expect("the throwing env-path constructor script");
    assert_eq!(
        result.as_string().map(|s| s.to_string_lossy()),
        Some("dispose:1,dispose:2|1,caught:boom".to_string())
    );
}

/// A bound function called from a stepped call site unwraps its target's bound
/// arguments and receiver (through a nested bound chain), falls back to the
/// general path for a non-EcmaScript target, and keeps the class-constructor
/// error when called without `new`.
#[test]
fn nested_bound_call_unwraps_target_and_preserves_this_and_args() {
    let mut agent = Agent::new();
    agent.initialize_host_defined_realm().unwrap();
    let result = agent
        .run_script(
            "(function () {\n\
                 function add(a, b) { return this.base + a + b; }\n\
                 function sum(a, b, c) { return this.k + ':' + a + ',' + b + ',' + c; }\n\
                 var bound = add.bind({ base: 10 }, 2);\n\
                 var inner = sum.bind({ k: 1 }, 3);\n\
                 var chained = inner.bind(null, 4);\n\
                 var last = 0;\n\
                 for (var i = 0; i < 2000; i++) last = bound(i);\n\
                 var m = Math.max.bind(null, 5);\n\
                 var obj = { base: 100, f: add };\n\
                 var mbound = obj.f.bind(obj, 5);\n\
                 class K { constructor() { this.z = 1; } }\n\
                 var bk = K.bind(null);\n\
                 var err = '';\n\
                 try { bk(); } catch (e) { err = e.name; }\n\
                 return last + '|' + chained(5) + '|' + m(2, 9) + '|' + mbound(7) + '|' + err;\n\
             })()",
        )
        .expect("the bound-call script");
    assert_eq!(
        result.as_string().map(|s| s.to_string_lossy()),
        Some("2011|1:3,4,5|9|112|TypeError".to_string())
    );
}

fn nested_tail_gate_sample(source: &str) {
    let mut agent = Agent::new();
    agent.initialize_host_defined_realm().unwrap();
    let value = agent.run_script(source).expect("the tail-body sample");
    let ValueKind::Function(function) = value.kind() else {
        panic!("the sample must return a function");
    };
    let record = agent
        .ecma_function(&function.id())
        .expect("the function record");
    let ir = record.ir.as_ref().expect("a compiled body");
    assert!(ir.scope.is_some(), "the sample must certify:\n{source}");
    assert!(
        ir.has_tail_frame_replacement(),
        "the sample must contain a tail-call step:\n{source}"
    );
    assert!(
        ir.nested_call_eligible(),
        "the nested gate must admit a tail-call body:\n{source}"
    );
    assert!(
        !ir.same_stack_eligible(),
        "the same-stack lane must exclude a tail-call body:\n{source}"
    );
}

fn vector_tail_chain_function() -> String {
    let params: Vec<String> = std::iter::once("n".to_string())
        .chain((0..64).map(|i| format!("a{i}")))
        .collect();
    let call_args: Vec<String> = std::iter::once("n - 1".to_string())
        .chain((0..64).map(|i| {
            if i == 0 {
                "a0 + 1".to_string()
            } else {
                format!("a{i}")
            }
        }))
        .collect();
    format!(
        "(function g({}) {{ \"use strict\"; if (n === 0) {{ return a0 + a1 + a63; }} return g({}); }})",
        params.join(", "),
        call_args.join(", "),
    )
}

fn vector_tail_chain_call() -> String {
    let initial_args: Vec<String> = std::iter::once("100000".to_string())
        .chain((0..64).map(|i| i.to_string()))
        .collect();
    format!(
        "{}({});",
        vector_tail_chain_function(),
        initial_args.join(", ")
    )
}

/// The nested lane admits tail-call bodies (the lane records a preserve-floor
/// for the frame replacement), while the same-stack lane keeps excluding them
/// because its parked caller frames live on the shared stacks the replacement
/// resets.
#[test]
fn nested_gate_admits_tail_call_bodies_but_not_the_same_stack_lane() {
    nested_tail_gate_sample(
        "(function f(n) { 'use strict'; if (n === 0) { return 0; } return f(n - 1); })",
    );
    nested_tail_gate_sample(&vector_tail_chain_function());
    nested_tail_gate_sample(
        "(function f(n) { 'use strict'; if (n === 0) { return 0; } function getF() { return f; } return getF()(n - 1); })",
    );
    nested_tail_gate_sample(
        "(function useTag(x) { 'use strict'; function tag(strings, v) { return strings[0] + v; } return tag\u{0060}a${x}\u{0060}; })",
    );
}

/// A 100K-deep tail-call chain started by a JS call (so the chain runs on a
/// nested activation on the caller's Vm) must complete with bounded native
/// stack: direct self, vector-form, computed/closure, and env-path bodies.
#[test]
fn nested_tail_call_chains_complete_at_depth() {
    let env_path =
        "(function f(n) { 'use strict'; class C {} if (n === 0) { return 3; } return f(n - 1); })(10000);"
            .to_string();
    let cases: Vec<(String, f64)> = vec![
        (
            "(function f(n) { 'use strict'; if (n === 0) { return 0; } return f(n - 1); })(100000);"
                .to_string(),
            0.0,
        ),
        (vector_tail_chain_call(), 100064.0),
        (
            "var count = 0; (function f(n) { 'use strict'; if (n === 0) { count += 1; return; } \
             function getF() { return f; } return getF()(n - 1); }(100000)); count;"
                .to_string(),
            1.0,
        ),
        (env_path, 3.0),
    ];
    for (source, expected) in cases {
        let mut agent = Agent::new();
        agent.initialize_host_defined_realm().unwrap();
        let value = agent
            .run_script(&source)
            .expect("the deep nested tail-call chain");
        assert_eq!(value.as_number(), Some(expected), "wrong result:\n{source}");
    }
}

/// A nested tail-call body must keep the outer certified caller's frame
/// locals, its in-progress array literal and member-assignment reference, and
/// its parked `try`/for-of/block-env control state intact.
#[test]
fn nested_tail_call_preserves_callers_frame_control_and_literal_state() {
    let mut agent = Agent::new();
    agent.initialize_host_defined_realm().unwrap();
    let result = agent
        .run_script(
            "'use strict';\n\
             function chain(n) { if (n <= 0) return 5; return chain(n - 1); }\n\
             function outer(seed) {\n\
               var total = seed;\n\
               var arr = [chain(3), 7, chain(2)];\n\
               var v = chain(4);\n\
               var o = { k: 1 };\n\
               var log = '';\n\
               try {\n\
                 for (var x of [1, 2, 3]) {\n\
                   let k = x * 10;\n\
                   o.k += chain(x);\n\
                   total += chain(x) + k;\n\
                   log += x;\n\
                 }\n\
               } catch (e) { log += 'caught'; }\n\
               return total + ':' + arr.join(',') + ':' + v + ':' + o.k + ':' + log;\n\
             }\n\
             outer(10);",
        )
        .expect("the nested tail-call state script");
    assert_eq!(
        result.as_string().map(|s| s.to_string_lossy()),
        Some("85:5,7,5:5:16:123".to_string())
    );
}

/// An abrupt throw from deep inside a nested tail-call chain propagates to
/// the caller's catch/finally intact, and an env-path caller's `using`
/// resource is disposed on the way out.
#[test]
fn nested_tail_call_throw_propagates_and_disposes() {
    let mut agent = Agent::new();
    agent.initialize_host_defined_realm().unwrap();
    let result = agent
        .run_script(
            "(function () {\n\
               var log = [];\n\
               function boom(n) {\n\
                 'use strict';\n\
                 if (n <= 0) { throw { tag: 'bang', msg: 'deep' }; }\n\
                 return boom(n - 1);\n\
               }\n\
               function outer() {\n\
                 try {\n\
                   return boom(100);\n\
                 } catch (e) {\n\
                   log.push('caught:' + e.tag + ':' + e.msg);\n\
                   return 'recovered';\n\
                 } finally {\n\
                   log.push('finally');\n\
                 }\n\
               }\n\
               function outerUsing() {\n\
                 with ({}) {}\n\
                 using r = { [Symbol.dispose]() { log.push('dispose'); } };\n\
                 try { boom(50); } catch (e) { log.push('caught2:' + e.tag); }\n\
               }\n\
               var r = outer();\n\
               outerUsing();\n\
               return r + '|' + log.join(',');\n\
             })()",
        )
        .expect("the nested tail-call throw script");
    assert_eq!(
        result.as_string().map(|s| s.to_string_lossy()),
        Some("recovered|caught:bang:deep,finally,caught2:bang,dispose".to_string())
    );
}

/// A tail-call body entered from a builtin callback (`Array.prototype.map`)
/// runs through the host nested lane with its own preserve-floor and returns
/// the chain's value to the callback loop.
#[test]
fn nested_tail_call_body_from_a_builtin_callback() {
    let mut agent = Agent::new();
    agent.initialize_host_defined_realm().unwrap();
    let result = agent
        .run_script(
            "(function () {\n\
               'use strict';\n\
               function loop(n) { if (n <= 0) { return 1; } return loop(n - 1); }\n\
               function cb(x) { return loop(x + 40); }\n\
               return [1, 2, 3].map(cb).join(',');\n\
             })()",
        )
        .expect("the callback tail-call script");
    assert_eq!(
        result.as_string().map(|s| s.to_string_lossy()),
        Some("1,1,1".to_string())
    );
}

/// A tagged template in tail position (`TailTaggedTemplate`) also runs on the
/// nested lane and returns the tag call's value.
#[test]
fn nested_tail_tagged_template_runs_on_the_shared_vm() {
    let mut agent = Agent::new();
    agent.initialize_host_defined_realm().unwrap();
    let result = agent
        .run_script(
            "(function useTag(x) {\n\
               'use strict';\n\
               function tag(strings, v) { return strings[0] + v + strings[1]; }\n\
               return tag\u{0060}a${x}\u{0060};\n\
             })(5)",
        )
        .expect("the tail tagged-template script");
    assert_eq!(
        result.as_string().map(|s| s.to_string_lossy()),
        Some("a5".to_string())
    );
}

/// Certified and env-path constructors that create capturing closures run on
/// the caller's Vm from inside the caller's `try`/for-of state, and both the
/// closure's capture context and the caller's control state survive.
#[test]
fn nested_construct_capture_context_and_caller_control_state() {
    let mut agent = Agent::new();
    agent.initialize_host_defined_realm().unwrap();
    let result = agent
        .run_script(
            "(function () {\n\
                 function Cap(x) { var self = this; this.x = x; this.read = () => self.x + x; }\n\
                 function EnvCap(x) { with ({}) {} var self = this; this.x = x; this.read = () => self.x + x; }\n\
                 var out = [];\n\
                 try {\n\
                     for (var i of [1, 2, 3]) {\n\
                         var a = new Cap(i);\n\
                         var b = new EnvCap(i);\n\
                         out.push(a.read() + '/' + b.read());\n\
                         if (i === 2) throw { tag: 'stop' };\n\
                     }\n\
                 } catch (e) {\n\
                     out.push('caught:' + e.tag);\n\
                 }\n\
                 var tail = new EnvCap(9).read();\n\
                 return out.join(',') + '|' + tail;\n\
             })()",
        )
        .expect("the capture-context construct script");
    assert_eq!(
        result.as_string().map(|s| s.to_string_lossy()),
        Some("2/2,4/4,caught:stop|18".to_string())
    );
}

/// A base class constructor with public and private instance fields runs as a
/// nested activation: field initializers read `this`, call user JS while nested,
/// initialize private fields/methods, and name anonymous function fields. The
/// base return rule still holds, and the caller's try/for-of state survives.
#[test]
fn nested_construct_class_fields_public_private_and_initializers() {
    let mut agent = Agent::new();
    agent.initialize_host_defined_realm().unwrap();
    let result = agent
        .run_script(
            "(function () {\n\
                 function bump(v) { return v + 1; }\n\
                 class Item {\n\
                     a = 1;\n\
                     b = this.a + 2;\n\
                     bumped = bump(5);\n\
                     #secret = 10;\n\
                     fn = function () { return this.a; };\n\
                     arrow = (m) => m + this.#secret;\n\
                     #priv() { return this.#secret + 1; }\n\
                     constructor(x) {\n\
                         this.x = x;\n\
                         this.bumpResult = bump(x);\n\
                         this.closed = () => x + this.bumpResult;\n\
                     }\n\
                     readSecret() { return this.#priv(); }\n\
                 }\n\
                 class RetObj {\n\
                     w = 1;\n\
                     constructor() { this.w = 2; return { tag: 'obj' }; }\n\
                 }\n\
                 class RetPrim {\n\
                     w = 1;\n\
                     constructor() { this.w = 2; return 5; }\n\
                 }\n\
                 var out = [];\n\
                 try {\n\
                     for (var i of [2, 3]) {\n\
                         var it = new Item(i);\n\
                         out.push(it.a + ':' + it.b + ':' + it.bumped + ':'\n\
                             + it.bumpResult + ':' + it.closed() + ':'\n\
                             + it.arrow(1) + ':' + it.readSecret() + ':'\n\
                             + it.fn.name + ':' + it.x);\n\
                         if (i === 3) throw { tag: 'stop' };\n\
                     }\n\
                 } catch (e) { out.push('caught:' + e.tag); }\n\
                 var ro = new RetObj();\n\
                 var rp = new RetPrim();\n\
                 return out.join(',') + '|' + ro.tag + '|' + rp.w;\n\
             })()",
        )
        .expect("the class-fields construct script");
    assert_eq!(
        result.as_string().map(|s| s.to_string_lossy()),
        Some("1:3:6:3:5:11:11:fn:2,1:3:6:4:7:11:11:fn:3,caught:stop|obj|2".to_string())
    );
}

/// A field initializer that throws aborts the construct before the body, maps
/// the throw back to the caller, and leaves the caller's control state and the
/// next constructor's lifecycle intact.
#[test]
fn nested_construct_class_field_initializer_throw_restores_caller() {
    let mut agent = Agent::new();
    agent.initialize_host_defined_realm().unwrap();
    let result = agent
        .run_script(
            "(function () {\n\
                 var order = [];\n\
                 function boom() { order.push('init'); throw { tag: 'field' }; }\n\
                 class ThrowFields {\n\
                     first = 1;\n\
                     second = boom();\n\
                     constructor() { order.push('body'); }\n\
                 }\n\
                 var out = [];\n\
                 try {\n\
                     for (var i of [1, 2]) {\n\
                         out.push('pre:' + i);\n\
                         var t = new ThrowFields();\n\
                         out.push('post');\n\
                     }\n\
                 } catch (e) { out.push('caught:' + e.tag); }\n\
                 class Ok { v = 7; }\n\
                 out.push('ok:' + new Ok().v);\n\
                 return order.join(',') + '|' + out.join(',');\n\
             })()",
        )
        .expect("the throwing field-initializer script");
    assert!(
        agent.roots.vm_pool.borrow().len() <= 1,
        "the nested construct lane must not take a pooled Vm"
    );
    assert_eq!(
        result.as_string().map(|s| s.to_string_lossy()),
        Some("init|pre:1,caught:field,ok:7".to_string())
    );
}

/// A base class constructor with fields whose body ends in a tail call installs
/// the nested preserve-floor and returns the tail-called object through the
/// base constructor's object-return rule.
#[test]
fn nested_construct_class_fields_with_tail_body() {
    let mut agent = Agent::new();
    agent.initialize_host_defined_realm().unwrap();
    let sample = agent
        .run_script(
            "(class TailCtor { a = 10; constructor(x) { this.a = x; return finish(this.a + 1); } })",
        )
        .expect("the tail-body class sample");
    let ValueKind::Function(function) = sample.kind() else {
        panic!("the script must return a constructor");
    };
    {
        let record = agent
            .ecma_function(&function.id())
            .expect("the constructor record");
        let ir = record.ir.as_ref().expect("a compiled constructor body");
        assert!(
            ir.scope.is_some(),
            "the class-field constructor body must be certified"
        );
        assert!(
            ir.has_tail_frame_replacement(),
            "the return-position call must lower to a tail-call step"
        );
    }
    let result = agent
        .run_script(
            "(function () {\n\
                 function finish(v) { return { out: v }; }\n\
                 class TailCtor {\n\
                     a = 10;\n\
                     constructor(x) {\n\
                         this.a = x;\n\
                         return finish(this.a + 1);\n\
                     }\n\
                 }\n\
                 var r = new TailCtor(4);\n\
                 return r.out + '|' + (r instanceof TailCtor);\n\
             })()",
        )
        .expect("the tail-body class-fields script");
    assert!(
        agent.roots.vm_pool.borrow().len() <= 1,
        "the nested construct lane must not take a pooled Vm"
    );
    assert_eq!(
        result.as_string().map(|s| s.to_string_lossy()),
        Some("5|false".to_string())
    );
}

/// The nested construct slow path keeps `this`, the function env, and the
/// freshly evaluated field values rooted when a collection lands during field
/// initialization or the constructor body.
#[test]
fn nested_construct_class_fields_survive_gc_stress() {
    let mut agent = Agent::new();
    agent.initialize_host_defined_realm().unwrap();
    agent.set_gc_stress(true);
    let result = agent.run_script(
        "(function () {\n\
             function make(v) { return { v: v + 1 }; }\n\
             class Box {\n\
                 tag = 'b' + 1;\n\
                 obj = make(4);\n\
                 #n = 9;\n\
                 constructor(x) {\n\
                     this.x = x;\n\
                     this.fn = () => x + this.#n;\n\
                 }\n\
             }\n\
             var total = 0;\n\
             for (var i = 0; i < 8; i++) {\n\
                 var b = new Box(i);\n\
                 total += b.obj.v + b.fn() + b.tag.length;\n\
             }\n\
             return total;\n\
         })()",
    );
    agent.set_gc_stress(false);
    let result = result.expect("the gc-stress class-fields script");
    assert!(
        agent.roots.vm_pool.borrow().len() <= 1,
        "the nested construct lane must not take a pooled Vm"
    );
    assert_eq!(result.as_number(), Some(156.0));
}

/// A derived constructor's body is an env-path IR (its `super()` bails scope
/// certification): the construct gate admits `Step::SuperCall`, while the
/// plain-call gate keeps excluding it.
#[test]
fn nested_construct_derived_gate_admits_super_call_but_not_plain_calls() {
    let mut agent = Agent::new();
    agent.initialize_host_defined_realm().unwrap();
    let sample = agent
        .run_script("(class D extends Object { constructor(x) { super(x); } })")
        .expect("the derived class sample");
    let ValueKind::Function(function) = sample.kind() else {
        panic!("the script must return a constructor");
    };
    let record = agent
        .ecma_function(&function.id())
        .expect("the derived constructor record");
    let ir = record.ir.as_ref().expect("a compiled constructor body");
    assert!(
        ir.scope.is_none(),
        "a super()-calling constructor stays on the env path"
    );
    assert!(
        !ir.nested_call_eligible(),
        "the plain-call gate must keep excluding SuperCall"
    );
    assert!(
        ir.nested_construct_eligible(),
        "the construct gate must admit SuperCall"
    );
}

/// A derived constructor with explicit `super(...)` runs nested on the
/// caller's Vm: field initializers (public/private) initialize the super
/// result in order, body closures capture `this`, and the caller's try/for-of
/// state survives.
#[test]
fn nested_construct_derived_super_fields_and_methods() {
    let mut agent = Agent::new();
    agent.initialize_host_defined_realm().unwrap();
    let result = agent
        .run_script(
            "(function () {\n\
                 var order = [];\n\
                 class Base {\n\
                     constructor(x) { order.push('base:' + x); this.baseX = x; }\n\
                     describe() { return 'base:' + this.baseX; }\n\
                 }\n\
                 class Derived extends Base {\n\
                     a = 1;\n\
                     b = this.a + 2;\n\
                     #secret = 10;\n\
                     #priv() { return this.#secret + 1; }\n\
                     fn = function () { return this.a; };\n\
                     arrow = (m) => m + this.#secret;\n\
                     constructor(x) {\n\
                         order.push('pre');\n\
                         super(x);\n\
                         order.push('post:' + this.baseX);\n\
                         this.y = x * 2;\n\
                         this.closed = () => this.y + this.baseX;\n\
                     }\n\
                     readSecret() { return this.#priv(); }\n\
                 }\n\
                 var out = [];\n\
                 try {\n\
                     for (var i of [2, 3]) {\n\
                         var d = new Derived(i);\n\
                         out.push(d.a + ':' + d.b + ':' + d.y + ':' + d.baseX\n\
                             + ':' + d.closed() + ':' + d.arrow(1) + ':'\n\
                             + d.readSecret() + ':' + d.fn.name + ':'\n\
                             + d.describe());\n\
                         if (i === 3) throw { tag: 'stop' };\n\
                     }\n\
                 } catch (e) { out.push('caught:' + e.tag); }\n\
                 return order.join(',') + '|' + out.join(',');\n\
             })()",
        )
        .expect("the derived-fields construct script");
    assert!(
        super::vm::test_nested_construct_count() >= 2,
        "the derived constructor must run on the nested construct lane"
    );
    assert_eq!(
        result.as_string().map(|s| s.to_string_lossy()),
        Some(
            "pre,base:2,post:2,pre,base:3,post:3|1:3:4:2:6:11:11:fn:base:2,1:3:6:3:9:11:11:fn:base:3,caught:stop"
                .to_string()
        )
    );
}

/// Default derived constructors (synthesized and `super(...args)`) construct
/// the superclass with the original arguments and newTarget, then initialize
/// the class's own instance fields.
#[test]
fn nested_construct_derived_default_constructors() {
    let mut agent = Agent::new();
    agent.initialize_host_defined_realm().unwrap();
    let result = agent
        .run_script(
            "(function () {\n\
                 var order = [];\n\
                 class Base {\n\
                     constructor(a, b) { order.push('base:' + a + ':' + b); this.a = a; this.b = b; }\n\
                     sum() { return this.a + this.b; }\n\
                 }\n\
                 class Plain extends Base {}\n\
                 class DefaultFields extends Base {\n\
                     x = 5;\n\
                     y = this.x + 1;\n\
                 }\n\
                 class ExplicitDefault extends Base {\n\
                     z = 7;\n\
                     constructor(...args) { super(...args); }\n\
                 }\n\
                 function F(a, b) { order.push('F:' + a + ':' + b); this.a = a; this.b = b; }\n\
                 class Redirect extends Base {}\n\
                 Object.setPrototypeOf(Redirect, F);\n\
                 var p = new Plain(8, 9);\n\
                 var d = new DefaultFields(2, 3);\n\
                 var e = new ExplicitDefault(4, 6);\n\
                 var r = new Redirect(10, 4);\n\
                 return order.join(',') + '|' + p.sum() + ':' + (p instanceof Plain)\n\
                     + '|' + d.x + ':' + d.y + ':' + d.sum()\n\
                     + '|' + e.z + ':' + e.sum() + ':' + (e instanceof Base)\n\
                     + ':' + (e instanceof ExplicitDefault)\n\
                     + '|' + r.a + ':' + r.b;\n\
             })()",
        )
        .expect("the default-derived construct script");
    assert!(
        super::vm::test_nested_construct_count() >= 4,
        "derived default constructors must run on the nested construct lane"
    );
    assert_eq!(
        result.as_string().map(|s| s.to_string_lossy()),
        Some("base:8:9,base:2:3,base:4:6,F:10:4|17:true|5:6:5|7:10:true:true|10:4".to_string())
    );
}

/// Reading `this` before `super()` throws a ReferenceError (TDZ), whether the
/// constructor catches it or it escapes to the caller; the caller's try/for-of
/// state and subsequent constructions stay intact.
#[test]
fn nested_construct_derived_this_before_super_throws_and_recovers() {
    let mut agent = Agent::new();
    agent.initialize_host_defined_realm().unwrap();
    let result = agent
        .run_script(
            "(function () {\n\
                 class Base { constructor(x) { this.x = x; } }\n\
                 class Caught extends Base {\n\
                     constructor(v) {\n\
                         var result = 'none';\n\
                         try { this.x; } catch (e) { result = (e instanceof ReferenceError) ? 'ref' : 'other'; }\n\
                         super(v);\n\
                         this.done = result;\n\
                     }\n\
                 }\n\
                 class Uncaught extends Base {\n\
                     constructor(v) { var pre = this.x; super(v); this.v = pre; }\n\
                 }\n\
                 var out = [];\n\
                 try {\n\
                     var c = new Caught(1);\n\
                     out.push('ok:' + c.x + ':' + c.done);\n\
                     for (var i of [2, 3]) {\n\
                         if (i === 2) {\n\
                             try { new Uncaught(i); out.push('bad'); }\n\
                             catch (e) { out.push('uncaught:' + ((e instanceof ReferenceError) ? 'ref' : 'other')); }\n\
                         } else {\n\
                             var d = new Caught(i);\n\
                             out.push('d:' + d.x + ':' + d.done);\n\
                         }\n\
                     }\n\
                     throw { tag: 'caller' };\n\
                 } catch (e) { out.push('outer:' + e.tag); }\n\
                 var c2 = new Caught(4);\n\
                 out.push('after:' + c2.x + ':' + c2.done);\n\
                 return out.join(',');\n\
             })()",
        )
        .expect("the derived TDZ script");
    assert!(
        super::vm::test_nested_construct_count() >= 3,
        "derived constructors must run on the nested construct lane"
    );
    assert_eq!(
        result.as_string().map(|s| s.to_string_lossy()),
        Some("ok:1:ref,uncaught:ref,d:3:ref,outer:caller,after:4:ref".to_string())
    );
}

/// Derived constructors' completion rules: an object wins, `undefined` and
/// normal completion return the `super()`-bound `this`, any other primitive is
/// a TypeError, and a derived constructor that never binds `this` throws a
/// ReferenceError. The certified (no-super-syntax) and AST arms are covered.
#[test]
fn nested_construct_derived_return_rules() {
    let mut agent = Agent::new();
    agent.initialize_host_defined_realm().unwrap();
    let result = agent
        .run_script(
            "(function () {\n\
                 class Base { constructor(x) { this.x = x; } }\n\
                 class RetObj extends Base { constructor(x) { super(x); this.y = 1; return { tag: 'obj', x: x }; } }\n\
                 class RetUndef extends Base { constructor(x) { super(x); this.y = 2; return undefined; } }\n\
                 class RetPrim extends Base { constructor(x) { super(x); return 5; } }\n\
                 class RetSuper extends Base { constructor(x) { return super(x); } }\n\
                 class NoSuperUndef extends Base { constructor() { return undefined; } }\n\
                 class NoSuperObj extends Base { constructor() { return { tag: 'nso' }; } }\n\
                 class NoSuperThis extends Base { constructor() { return this; } }\n\
                 class NoSuperFields extends Base {\n\
                     f = 1;\n\
                     constructor() { var self = { v: 5 }; return { tag: 'nsf', get: () => self.v + 1 }; }\n\
                 }\n\
                 class NoSuperFieldsUndef extends Base {\n\
                     f = 1;\n\
                     constructor() { var self = 1; var g = () => self; return undefined; }\n\
                 }\n\
                 var o = new RetObj(1);\n\
                 var u = new RetUndef(3);\n\
                 var r = new RetSuper(4);\n\
                 var prim = 'none';\n\
                 try { new RetPrim(5); } catch (e) { prim = (e instanceof TypeError) ? 'type' : 'other'; }\n\
                 var nsu = 'none';\n\
                 try { new NoSuperUndef(); } catch (e) { nsu = (e instanceof ReferenceError) ? 'ref' : 'other'; }\n\
                 var nst = 'none';\n\
                 try { new NoSuperThis(); } catch (e) { nst = (e instanceof ReferenceError) ? 'ref' : 'other'; }\n\
                 var nsf = new NoSuperFields();\n\
                 var nsuf = 'none';\n\
                 try { new NoSuperFieldsUndef(); } catch (e) { nsuf = (e instanceof ReferenceError) ? 'ref' : 'other'; }\n\
                 var nso = new NoSuperObj().tag;\n\
                 return [o.tag, o.x, o.y, u.x, u.y, r.x, (r instanceof RetSuper),\n\
                     prim, nsu, nst, nsf.tag, nsf.get(), nsuf, nso].join(':');\n\
             })()",
        )
        .expect("the derived return-rules script");
    assert!(
        super::vm::test_nested_construct_count() >= 5,
        "derived constructors must run on the nested construct lane"
    );
    assert_eq!(
        result.as_string().map(|s| s.to_string_lossy()),
        Some("obj:1::3:2:4:true:type:ref:ref:nsf:6:ref:nso".to_string())
    );
}

/// A throwing superclass construct aborts the derived constructor before field
/// initialization, propagates to the caller, and subsequent constructions and
/// the caller's for-of/try state stay intact; a `super()` inside a
/// constructor try/catch can be caught and returned from.
#[test]
fn nested_construct_derived_super_throw_and_try_catch() {
    let mut agent = Agent::new();
    agent.initialize_host_defined_realm().unwrap();
    let result = agent
        .run_script(
            "(function () {\n\
                 var order = [];\n\
                 function mark() { order.push('field'); return 1; }\n\
                 class Base {\n\
                     constructor(v) { order.push('base:' + v); if (v === 2) throw { tag: 'super' }; this.v = v; }\n\
                 }\n\
                 class Derived extends Base {\n\
                     f = mark();\n\
                     constructor(v) { order.push('ctor:' + v); super(v); this.v = v; }\n\
                 }\n\
                 class CatchSuper extends Base {\n\
                     constructor(v) {\n\
                         try { super(v); } catch (e) { return { caught: e.tag }; }\n\
                     }\n\
                 }\n\
                 var out = [];\n\
                 for (var i of [1, 2]) {\n\
                     out.push('pre:' + i);\n\
                     try {\n\
                         var d = new Derived(i);\n\
                         out.push('made:' + d.v + ':' + d.f);\n\
                     } catch (e) { out.push('caught:' + e.tag); }\n\
                 }\n\
                 var ok = new Derived(5);\n\
                 var cs = new CatchSuper(2);\n\
                 var cs2 = new CatchSuper(3);\n\
                 out.push('catchsuper:' + cs.caught + ':' + cs2.v + ':' + (cs2 instanceof CatchSuper));\n\
                 return order.join(',') + '|' + out.join(',') + '|' + ok.v + ':' + ok.f;\n\
             })()",
        )
        .expect("the derived super-throw script");
    assert!(
        super::vm::test_nested_construct_count() >= 4,
        "derived constructors must run on the nested construct lane"
    );
    assert_eq!(
        result.as_string().map(|s| s.to_string_lossy()),
        Some(
            "ctor:1,base:1,field,ctor:2,base:2,ctor:5,base:5,field,base:2,base:3|pre:1,made:1:1,pre:2,caught:super,catchsuper:super:3:true|5:1"
                .to_string()
        )
    );
}

/// A derived constructor body ending in a tail call installs the nested
/// preserve-floor and returns the tail-called object through the derived
/// object-return rule.
#[test]
fn nested_construct_derived_with_tail_body() {
    let mut agent = Agent::new();
    agent.initialize_host_defined_realm().unwrap();
    let sample = agent
        .run_script(
            "(class TailDerived extends Object { constructor(x) { super(x); return finish(this.x + 1); } })",
        )
        .expect("the derived tail-body class sample");
    let ValueKind::Function(function) = sample.kind() else {
        panic!("the script must return a constructor");
    };
    {
        let record = agent
            .ecma_function(&function.id())
            .expect("the constructor record");
        let ir = record.ir.as_ref().expect("a compiled constructor body");
        assert!(
            ir.has_tail_frame_replacement(),
            "the return-position call must lower to a tail-call step"
        );
        assert!(
            ir.nested_construct_eligible(),
            "the construct gate must admit a tail body"
        );
    }
    let result = agent
        .run_script(
            "(function () {\n\
                 function finish(v) { return { out: v }; }\n\
                 class Base { constructor(x) { this.x = x; } }\n\
                 class TailDerived extends Base {\n\
                     a = 10;\n\
                     constructor(x) { super(x); this.a = x; return finish(this.a + 1); }\n\
                 }\n\
                 var r = new TailDerived(4);\n\
                 return r.out + '|' + (r instanceof TailDerived);\n\
             })()",
        )
        .expect("the derived tail-body script");
    assert!(
        super::vm::test_nested_construct_count() >= 1,
        "the derived tail constructor must run on the nested construct lane"
    );
    assert_eq!(
        result.as_string().map(|s| s.to_string_lossy()),
        Some("5|false".to_string())
    );
}

/// A derived constructor with class fields, private fields, and closures
/// survives GC stress on the nested construct lane, with `this` and the
/// FunctionEnv rooted across field initialization and the body.
#[test]
fn nested_construct_derived_survive_gc_stress() {
    let mut agent = Agent::new();
    agent.initialize_host_defined_realm().unwrap();
    agent.set_gc_stress(true);
    let result = agent.run_script(
        "(function () {\n\
             function make(v) { return { v: v + 1 }; }\n\
             class Base { constructor(x) { this.x = x; } }\n\
             class D extends Base {\n\
                 tag = 'd' + 1;\n\
                 obj = make(4);\n\
                 #n = 9;\n\
                 constructor(x) {\n\
                     super(x);\n\
                     this.fn = () => x + this.#n;\n\
                 }\n\
                 read() { return this.#n; }\n\
             }\n\
             var total = 0;\n\
             for (var i = 0; i < 8; i++) {\n\
                 var d = new D(i);\n\
                 total += d.obj.v + d.fn() + d.tag.length + d.x + d.read();\n\
             }\n\
             return total;\n\
         })()",
    );
    agent.set_gc_stress(false);
    let result = result.expect("the gc-stress derived script");
    assert!(
        super::vm::test_nested_construct_count() >= 8,
        "derived constructors must run on the nested construct lane"
    );
    assert_eq!(result.as_number(), Some(256.0));
}

/// The plain `new C(a, b, c)` compiles to the fused `ConstructFast` step with
/// the callee and arguments on the value stack — no `ArgsBase`/`ArgsPush`
/// vector protocol. The 0-argument form is fused too, and a spread or more
/// than `FAST_CALL_MAX_ARGS` plain arguments keep the vector `Construct`.
#[test]
fn plain_constructs_compile_to_construct_fast() {
    for (source, expected) in [
        ("new C();", 0u8),
        ("new C(1);", 1),
        ("new C(1, 2, 3);", 3),
        ("new C(1, 2, 3, 4, 5, 6, 7, 8);", 8),
    ] {
        let program = parser::parse_script(source).expect("parse");
        let body = compile_statements(&program.body, false, true, false).expect("compile");
        assert!(
            body.steps
                .iter()
                .any(|step| matches!(step, Step::ConstructFast { argc, .. } if *argc == expected)),
            "{source}: expected ConstructFast argc={expected}, got {:?}",
            body.steps
        );
        assert!(
            !body.steps.iter().any(|step| matches!(
                step,
                Step::ArgsBase | Step::ArgsPush | Step::ArgsSpread | Step::Construct { .. }
            )),
            "{source}: plain construct must not emit the argument vector: {:?}",
            body.steps
        );
    }

    let program = parser::parse_script("new C(...xs);").expect("parse spread");
    let body = compile_statements(&program.body, false, true, false).expect("compile spread");
    assert!(
        body.steps
            .iter()
            .any(|step| matches!(step, Step::ArgsSpread)),
        "the spread construct must keep the vector argument protocol: {:?}",
        body.steps
    );
    assert!(
        body.steps
            .iter()
            .any(|step| matches!(step, Step::Construct { .. })),
        "the spread construct must keep Step::Construct: {:?}",
        body.steps
    );
    assert!(
        !body
            .steps
            .iter()
            .any(|step| matches!(step, Step::ConstructFast { .. })),
        "a spread construct must not fuse: {:?}",
        body.steps
    );

    let wide_args = (0..=FAST_CALL_MAX_ARGS)
        .map(|index| index.to_string())
        .collect::<Vec<_>>()
        .join(", ");
    let program = parser::parse_script(&format!("new C({wide_args});")).expect("parse wide");
    let body = compile_statements(&program.body, false, true, false).expect("compile wide");
    assert!(
        body.steps
            .iter()
            .any(|step| matches!(step, Step::Construct { .. })),
        "an over-cap construct must keep Step::Construct"
    );
    assert!(
        !body
            .steps
            .iter()
            .any(|step| matches!(step, Step::ConstructFast { .. })),
        "an over-cap construct must not fuse"
    );
}

/// The interpreter runs the fused construct step for plain `new` shapes with
/// 0/1/3/8 arguments, base and derived constructors, and propagates a
/// constructor throw. The warm function's own IR proves the body carries
/// `ConstructFast` rather than the vector form.
#[test]
fn construct_fast_matches_the_interpreter_and_runs_the_new_step() {
    let mut agent = Agent::new();
    agent.initialize_host_defined_realm().unwrap();

    let sample = agent
        .run_script(
            "(function bench(x) {\n\
                 function Vec3(a, b, c) { this.s = a + b + c; }\n\
                 var v = new Vec3(x, x + 1, x + 2);\n\
                 return v.s;\n\
             })",
        )
        .expect("the bench script");
    let ValueKind::Function(function) = sample.kind() else {
        panic!("the script must return bench");
    };
    {
        let record = agent
            .ecma_function(&function.id())
            .expect("the bench record");
        let ir = record.ir.as_ref().expect("the compiled bench body");
        assert!(
            ir.steps
                .iter()
                .any(|step| matches!(step, Step::ConstructFast { argc: 3, .. })),
            "the interpreter body must carry ConstructFast: {:?}",
            ir.steps
        );
        assert!(
            !ir.steps.iter().any(|step| matches!(
                step,
                Step::Construct { .. } | Step::ArgsBase | Step::ArgsPush
            )),
            "the plain construct must not use the vector steps: {:?}",
            ir.steps
        );
    }

    let value = agent
        .run_script(
            "(function () {\n\
                 function Vec3(x, y, z) { this.x = x; this.y = y; this.z = z; this.sum = x + y + z; }\n\
                 function Zero() { this.n = 0; }\n\
                 function One(a) { this.a = a; }\n\
                 function Eight(a, b, c, d, e, f, g, h) { this.total = a + b + c + d + e + f + g + h; }\n\
                 class Base { constructor(v) { this.v = v; } }\n\
                 class Derived extends Base { constructor(v) { super(v + 1); this.w = v * 2; } }\n\
                 var z = new Zero();\n\
                 var o = new One(7);\n\
                 var t = new Vec3(1, 2, 3);\n\
                 var e = new Eight(1, 2, 3, 4, 5, 6, 7, 8);\n\
                 var d = new Derived(5);\n\
                 var caught = '';\n\
                 function Boom(a, b) { throw new Error('boom' + a + b); }\n\
                 try { new Boom(1, 2); } catch (err) { caught = err.message; }\n\
                 return z.n * 100000 + o.a * 10000 + t.sum * 100 + e.total\n\
                     + d.v * 10 + d.w + (caught === 'boom12' ? 1 : 0) * 1000000\n\
                     + (d instanceof Derived ? 1 : 0);\n\
             })()",
        )
        .expect("the construct arities script");
    assert_eq!(value.as_number(), Some(1_070_707.0));
}

/// The fused construct's callee and arguments stay rooted across a collection:
/// the handler moves them out of the GC-visible value stack into a Rust buffer
/// before the construct core roots and runs the constructor.
#[test]
fn construct_fast_survives_gc_stress() {
    let mut agent = Agent::new();
    agent.initialize_host_defined_realm().unwrap();
    agent.set_gc_stress(true);
    let result = agent.run_script(
        "(function () {\n\
             function Box(a, b, c) { this.a = a; this.b = b; this.c = c; }\n\
             function Zero() { this.z = 'zero'; }\n\
             var total = 0;\n\
             for (var i = 0; i < 8; i++) {\n\
                 var b = new Box({ v: i }, 's' + i, i + 1);\n\
                 var z = new Zero();\n\
                 total += b.a.v + b.c + b.b.length + z.z.length;\n\
             }\n\
             return total;\n\
         })()",
    );
    agent.set_gc_stress(false);
    let result = result.expect("the gc-stress construct script");
    assert_eq!(result.as_number(), Some(112.0));
}

/// `GetMemberComputedKeep` leaves a primitive key raw for the write step,
/// which reconverts it (a Number through `index_atom`, a String through the
/// computed-read cell, Boolean/nullish through the memoised interner, Symbol
/// by identity). The compound and update results must match the expansion.
#[test]
fn computed_compound_and_update_reconvert_primitive_keys_for_the_write() {
    let mut agent = Agent::new();
    agent.initialize_host_defined_realm().unwrap();
    let result = agent
        .run_script(
            "var array = [10, 20, 30];\
             var object = { 2: 20, x: 1 };\
             var numberKey = 2;\
             var stringKey = 'x';\
             var arrayAdd = (array[numberKey] += 5);\
             var arrayPost = (array[numberKey]++);\
             var objectAdd = (object[numberKey] += 5);\
             var objectPost = (object[numberKey]++);\
             var stringAdd = (object[stringKey] += 7);\
             var stringPost = (object[stringKey]++);\
             object[true] = 5;\
             var boolAdd = (object[true] += 2);\
             object[null] = 3;\
             var nullAdd = (object[null] += 4);\
             var symbolKey = Symbol('k');\
             object[symbolKey] = 40;\
             var symbolAdd = (object[symbolKey] += 2);\
             [\
                 arrayAdd, arrayPost, array[numberKey],\
                 objectAdd, objectPost, object[numberKey],\
                 stringAdd, stringPost, object[stringKey],\
                 boolAdd, object[true], nullAdd, object[null],\
                 symbolAdd, object[symbolKey],\
             ].join(',');",
        )
        .expect("the computed primitive-key script");
    assert_eq!(
        result.as_string().map(|s| s.to_string_lossy()),
        Some("35,35,36,25,25,26,8,8,9,7,7,7,7,42,42".to_string())
    );
}

/// An Object key's ToPropertyKey can run user code, so it must run exactly
/// once for a compound assignment and for an update (the converted key is
/// left on the stack for the write).
#[test]
fn compound_and_update_convert_an_object_key_exactly_once() {
    let mut agent = Agent::new();
    agent.initialize_host_defined_realm().unwrap();
    let result = agent
        .run_script(
            "var addCalls = 0;\
             var addKey = { toString: function () { addCalls++; return 'x'; } };\
             var addObject = { x: 1 };\
             var addResult = (addObject[addKey] += 1);\
             var updateCalls = 0;\
             var updateKey = { toString: function () { updateCalls++; return 'y'; } };\
             var updateObject = { y: 5 };\
             var updateResult = (updateObject[updateKey]++);\
             [\
                 addResult, addObject.x, addCalls,\
                 updateResult, updateObject.y, updateCalls,\
             ].join(',');",
        )
        .expect("the computed object-key script");
    assert_eq!(
        result.as_string().map(|s| s.to_string_lossy()),
        Some("2,2,1,5,6,1".to_string())
    );
}

/// The interpreter's and helper's fallible returns must stay register-sized:
/// `JsError` is a single pointer and `Result<Value, JsError>` fits in two
/// words (no sret buffer on the per-op paths).
#[test]
fn interpreter_error_returns_are_register_sized() {
    assert_eq!(std::mem::size_of::<crux::error::JsError>(), 8);
    assert_eq!(
        std::mem::size_of::<Result<Value, crux::error::JsError>>(),
        16
    );
}

/// A left-associative `+` chain folds to one `Step::AddChain` only when every
/// operand from index 2 on is safe to hoist ahead of the earlier coercions: a
/// literal always is, and an identifier read only when it is a non-throwing
/// binding and every earlier operand is a literal. A two-operand add keeps
/// `Step::Binary(Add)`, and a chain with a side-effecting or unsafe later
/// operand keeps the nested order.
#[test]
fn add_chain_compiles_from_a_pure_left_spine() {
    let steps_of = |source: &str| {
        let program = parser::parse_script(source).expect("parse");
        compile_statements(&program.body, false, true, false)
            .expect("compile")
            .steps
            .clone()
    };
    for (source, count) in [
        ("'a' + 'b' + 'c';", 3u8),
        ("var a = ''; 1 + 2 + a;", 3),
        ("var a = ''; 1 + 2 + 3 + a;", 4),
        ("var a = '', b = ''; a + b + 1;", 3),
    ] {
        let steps = steps_of(source);
        assert!(
            steps
                .iter()
                .any(|step| matches!(step, Step::AddChain { count: c } if *c == count)),
            "{source}: expected AddChain count {count}, got {steps:?}"
        );
        assert!(
            !steps
                .iter()
                .any(|step| matches!(step, Step::Binary(BinaryOp::Add))),
            "{source}: a folded chain must not also emit Binary(Add): {steps:?}"
        );
    }

    // All-identifier operands cannot be hoisted: an earlier identifier could
    // hold an object whose coercion mutates a later binding.
    for source in ["var a, b, c; a + b + c;", "var a, b, c, d; a + b + c + d;"] {
        let steps = steps_of(source);
        assert!(
            !steps
                .iter()
                .any(|step| matches!(step, Step::AddChain { .. })),
            "{source}: identifier operands after non-literals must stay nested: {steps:?}"
        );
    }

    // An unbound global read can throw and must not be hoisted.
    let steps = steps_of("1 + 2 + missingGlobal;");
    assert!(
        !steps
            .iter()
            .any(|step| matches!(step, Step::AddChain { .. })),
        "an unbound global read must keep the nested order: {steps:?}"
    );

    // A TDZ frame-slot read can throw and must not be hoisted. Inspect a
    // function body so the lexical binding is a TDZ slot.
    let mut agent = Agent::new();
    agent.initialize_host_defined_realm().unwrap();
    let sample = agent
        .run_script("(function tdz() { { return 1 + 2 + x; let x = 1; } })")
        .expect("the tdz function");
    let ValueKind::Function(function) = sample.kind() else {
        panic!("the script must return a function");
    };
    let record = agent
        .ecma_function(&function.id())
        .expect("the function record");
    let ir = record.ir.as_ref().expect("compiled tdz body");
    assert!(
        !ir.steps
            .iter()
            .any(|step| matches!(step, Step::AddChain { .. })),
        "a TDZ slot read must keep the nested order: {:?}",
        ir.steps
    );
    let scope = ir.scope.as_ref().expect("a certified function scope");
    assert!(
        ir.steps.iter().any(|step| match step {
            Step::LoadLocal { slot } => scope.tdz_store.get(*slot) == Some(&true),
            _ => false,
        }),
        "the tdz shape must read a TDZ frame slot: {:?}",
        ir.steps
    );

    // A two-operand add is unchanged.
    let steps = steps_of("var a = '', b = ''; a + b;");
    assert!(
        steps
            .iter()
            .any(|step| matches!(step, Step::Binary(BinaryOp::Add)))
    );
    assert!(
        !steps
            .iter()
            .any(|step| matches!(step, Step::AddChain { .. }))
    );

    // Parenthesized additions keep the nested step shape.
    let steps = steps_of("var a = '', b = '', c = ''; (a + b) + c;");
    assert!(
        !steps
            .iter()
            .any(|step| matches!(step, Step::AddChain { .. }))
    );

    // A later call operand (which flattening would hoist past the earlier
    // coercion) keeps the nested evaluation order.
    let steps = steps_of("var a = '', b = ''; a + b + f();");
    assert!(
        !steps
            .iter()
            .any(|step| matches!(step, Step::AddChain { .. })),
        "a chain with a side-effecting later operand must stay nested: {steps:?}"
    );
    assert!(
        steps
            .iter()
            .any(|step| matches!(step, Step::Call { .. } | Step::CallFast { .. }))
    );

    // The step is not leaf-lowered.
    assert!(!steps_are_leaf(&[Step::AddChain { count: 3 }]));
}

fn run_add_chain_pair(prefix: &str, chain_expr: &str, nested_expr: &str) -> (String, String) {
    let run = |expr: &str| {
        let mut agent = Agent::new();
        agent.initialize_host_defined_realm().unwrap();
        let source = format!(
            "{prefix}\n\
             var __r;\n\
             try {{ __r = {expr}; }} catch (e) {{ __r = 'ERR:' + e.name + ':' + e.message; }}\n\
             [String(__r), __log.join(';')].join('|');"
        );
        agent
            .run_script(&source)
            .expect("the add-chain script")
            .as_string()
            .map(|s| s.to_string_lossy())
            .expect("a string result")
    };
    (run(chain_expr), run(nested_expr))
}

#[test]
fn add_chain_matches_nested_add_for_operand_mixes() {
    let prefix = "var __log = []; var s = 'str'; var n = 42; var f = 1.5;\
                  var b = true; var u; var nul = null;";
    let cases = [
        ("'a' + s + 'c'", "('a' + s) + 'c'"),
        ("'v=' + n + '!'", "('v=' + n) + '!'"),
        ("n + 1 + 'x'", "(n + 1) + 'x'"),
        ("'a' + 'b' + s", "('a' + 'b') + s"),
        ("'x' + nul + u + b", "((('x' + nul) + u) + b)"),
        ("'' + n + f + 'z'", "((('' + n) + f) + 'z')"),
        ("n + f + ''", "(n + f) + ''"),
        ("1n + 2n + 'x'", "((1n + 2n) + 'x')"),
        ("1n + 2 + 'x'", "((1n + 2) + 'x')"),
        ("'s' + Symbol('q') + 't'", "(('s' + Symbol('q')) + 't')"),
        ("Symbol('q') + 1 + 't'", "((Symbol('q') + 1) + 't')"),
    ];
    for (chain, nested) in cases {
        let (chain_result, nested_result) = run_add_chain_pair(prefix, chain, nested);
        assert_eq!(
            chain_result, nested_result,
            "chain `{chain}` must match nested `{nested}`"
        );
    }
}

#[test]
fn add_chain_coerces_objects_left_to_right_once_each() {
    let prefix = "var __log = [];\
        function mk(name, result) {\
            return {\
                valueOf: function () { __log.push(name + ':v'); return result; },\
                toString: function () { __log.push(name + ':s'); return name; },\
            };\
        }\
        var a = mk('a', 'A');\
        var b = mk('b', 7);\
        var c = mk('c', 'C');";
    let (chain, nested) = run_add_chain_pair(prefix, "'' + a + b + c", "((('' + a) + b) + c)");
    assert_eq!(chain, nested);
    assert_eq!(chain, "A7C|a:v;b:v;c:v");

    // `valueOf` returning an object falls through to `toString`, once each.
    let prefix = "var __log = [];\
        var d = { valueOf: function () { __log.push('d:v'); return {}; }, \
                  toString: function () { __log.push('d:s'); return 'D'; } };\
        var e = { valueOf: function () { __log.push('e:v'); return 3; } };";
    let (chain, nested) = run_add_chain_pair(prefix, "'' + d + e", "(('' + d) + e)");
    assert_eq!(chain, nested);
    assert_eq!(chain, "D3|d:v;d:s;e:v");

    // Flattened shapes: a literal at index 2 is always hoist-safe, and an
    // identifier at index 2 is hoist-safe when every earlier operand is a
    // literal.
    let prefix = "var __log = [];\
        function mk(name, result) {\
            return { valueOf: function () { __log.push(name + ':v'); return result; } };\
        }\
        var a = mk('a', 'A');\
        var b = mk('b', 7);";
    let (chain, nested) = run_add_chain_pair(prefix, "a + b + 'C'", "((a + b) + 'C')");
    assert_eq!(chain, nested);
    assert_eq!(chain, "A7C|a:v;b:v");
    let (chain, nested) = run_add_chain_pair(prefix, "'' + 'p' + a", "(('' + 'p') + a)");
    assert_eq!(chain, nested);
    assert_eq!(chain, "pA|a:v");
}

#[test]
fn add_chain_propagates_a_mid_chain_coercion_throw_in_order() {
    let prefix = "var __log = [];\
        var a = { valueOf: function () { __log.push('a'); return 'A'; } };\
        var b = { valueOf: function () { __log.push('b'); throw new Error('boom'); } };\
        var c = { valueOf: function () { __log.push('c'); return 'C'; } };";
    let (chain, nested) = run_add_chain_pair(prefix, "'' + a + b + c", "((('' + a) + b) + c)");
    assert_eq!(chain, nested);
    assert_eq!(chain, "ERR:Error:boom|a;b");
}

#[test]
fn add_chain_finalizes_one_string_builder_for_a_three_operand_chain() {
    use crate::expr::ADD_CHAIN_BUILDERS;
    ADD_CHAIN_BUILDERS.with(|count| count.set(0));
    let mut agent = Agent::new();
    agent.initialize_host_defined_realm().unwrap();
    let result = agent
        .run_script(
            "var tag = 17;\
             var r = 'String for key ' + tag + ' in leaf node';\
             r;",
        )
        .expect("the concat-chain script");
    assert_eq!(
        result.as_string().map(|s| s.to_string_lossy()),
        Some("String for key 17 in leaf node".to_string())
    );
    assert_eq!(
        ADD_CHAIN_BUILDERS.with(|count| count.get()),
        1,
        "a 3-operand string chain must finalize exactly one accumulation buffer"
    );

    // The nested form (parenthesized, so Binary(Add)) uses no chain builder.
    ADD_CHAIN_BUILDERS.with(|count| count.set(0));
    let result = agent
        .run_script(
            "var tag = 17;\
             var r = (('String for key ' + tag) + ' in leaf node');\
             r;",
        )
        .expect("the nested script");
    assert_eq!(
        result.as_string().map(|s| s.to_string_lossy()),
        Some("String for key 17 in leaf node".to_string())
    );
    assert_eq!(
        ADD_CHAIN_BUILDERS.with(|count| count.get()),
        0,
        "the nested two-add form must not go through the chain builder"
    );
}

/// Mutating a later binding from an earlier operand's `valueOf` must not be
/// hoisted past that read: the unparenthesized chain must match the nested
/// form and must not fold.
#[test]
fn add_chain_declines_when_an_earlier_operand_can_mutate_a_later_read() {
    let prefix = "var __log = [];\
        var c = 1;\
        var a = { valueOf: function () { __log.push('a'); c = 2; return 0; } };";
    let (chain, nested) = run_add_chain_pair(prefix, "a + '' + c", "(a + '') + c");
    assert_eq!(chain, nested);
    assert_eq!(chain, "02|a");

    let program = parser::parse_script(&format!("{prefix}\na + '' + c;")).expect("parse");
    let body = compile_statements(&program.body, false, true, false).expect("compile");
    assert!(
        !body
            .steps
            .iter()
            .any(|step| matches!(step, Step::AddChain { .. })),
        "a later identifier read must not be hoisted past a non-literal operand: {:?}",
        body.steps
    );
}

/// A non-TDZ slot read after literal operands is safe to hoist and folds.
#[test]
fn add_chain_hoists_an_identifier_after_literal_operands() {
    let prefix = "var __log = []; var c = 1;";
    let (chain, nested) = run_add_chain_pair(prefix, "1 + 2 + c", "(1 + 2) + c");
    assert_eq!(chain, nested);
    assert_eq!(chain, "4|");

    let program = parser::parse_script("var c = 1; 1 + 2 + c;").expect("parse");
    let body = compile_statements(&program.body, false, true, false).expect("compile");
    assert!(
        body.steps
            .iter()
            .any(|step| matches!(step, Step::AddChain { count: 3 })),
        "a literal prefix plus a non-TDZ slot read must fold: {:?}",
        body.steps
    );
}

/// Regression: a nested for-in whose head is read inside the inner loop body
/// must see its own binding, not an uninitialized slot left by the outer loop.
#[test]
fn nested_for_in_heads_read_their_own_bindings() {
    let mut agent = Agent::new();
    agent.initialize_host_defined_realm().unwrap();
    let result = agent
        .run_script(
            "(function () {
                 function find(obj) {
                     for (const outer in obj) {
                         const child = obj[outer];
                         for (const inner in child) {
                             if (inner === 'a') {
                                 return 1;
                             }
                         }
                     }
                     return null;
                 }
                 return find({ '/': { a: 1 } });
             })()",
        )
        .expect("the nested for-in script");
    assert_eq!(result.as_number(), Some(1.0));
}

/// A lexical declaration that shadows a LIVE binding of the same name gets a
/// scratch frame slot and references to it inside the scope resolve to that
/// slot (the flat name→slot map cannot hold both), so the body still
/// certifies and the shadowed binding keeps its value after the scope closes.
/// Regression for the minified `OnigString` constructor shape: `const n = …`
/// followed by `for (let n = 0; …)` and a later read of the outer `n` — the
/// shadowing used to bail the whole body to the environment path (~11× slower
/// in the TextMate tokenizer).
#[test]
fn a_shadowing_lexical_keeps_the_body_certified_and_the_outer_binding_intact() {
    let mut agent = Agent::new();
    agent.initialize_host_defined_realm().unwrap();
    let script = "(function () {
         const n = 100;
         const t = 7;
         let acc = 0;
         for (let n = 0; n < 3; n++) { acc += n; }
         if (acc > 0) { const t = 5; acc += t; }
         return acc * 1000 + n + t;
     })";
    let value = agent.run_script(script).expect("the shadowing script");
    let ValueKind::Function(function) = value.kind() else {
        panic!("the script must return the function");
    };
    let certified = agent
        .ecma_function(&function.id())
        .expect("the function record")
        .ir
        .as_ref()
        .is_some_and(|ir| ir.scope.is_some());
    assert!(
        certified,
        "a body whose scope shadows a live binding must certify"
    );
    let result = agent
        .run_script(&format!("({script})()"))
        .expect("the call");
    // `for` head: 0 + 1 + 2 = 3, block `const t`: + 5 = 8, then the outer
    // `n` (100) and `t` (7): 8 * 1000 + 100 + 7.
    assert_eq!(result.as_number(), Some(8107.0));
}

/// A reference to a shadowing name BEFORE its declaration is scanned is a TDZ
/// access on a binding the flat layout cannot reproduce across scope
/// re-entry, so the body stays on the environment path — where the loop's
/// fresh binding makes the read throw as the spec requires.
#[test]
fn a_pre_declaration_shadow_reference_stays_on_the_env_path() {
    let mut agent = Agent::new();
    agent.initialize_host_defined_realm().unwrap();
    let script = "(function () {
         let x = 1;
         let r = 'none';
         for (let k = 0; k < 3; k++) {
             if (k > 0) r = x;
             let x = 2;
         }
         return r;
     })";
    let value = agent.run_script(script).expect("the shadowing script");
    let ValueKind::Function(function) = value.kind() else {
        panic!("the script must return the function");
    };
    let certified = agent
        .ecma_function(&function.id())
        .expect("the function record")
        .ir
        .as_ref()
        .is_some_and(|ir| ir.scope.is_some());
    assert!(
        !certified,
        "a pre-declaration shadow reference must stay on the env path"
    );
    let error = agent
        .run_script(&format!("({script})()"))
        .expect_err("the TDZ read must throw");
    assert_eq!(error.kind, crux::ErrorKind::ReferenceError);
}

/// A shadowing `const` has no frame-slot const enforcement (the flat layout
/// has none for any `const`), so a write to it bails the body to the
/// environment path, which throws the TypeError the spec requires — and the
/// shadowed outer binding keeps its value.
#[test]
fn writing_a_shadowing_const_stays_on_the_env_path() {
    let mut agent = Agent::new();
    agent.initialize_host_defined_realm().unwrap();
    let script = "(function () {
         let x = 1;
         try { { const x = 5; x = 2; } } catch (e) { return 'T' + x; }
         return 'no';
     })";
    let value = agent.run_script(script).expect("the shadowing script");
    let ValueKind::Function(function) = value.kind() else {
        panic!("the script must return the function");
    };
    let certified = agent
        .ecma_function(&function.id())
        .expect("the function record")
        .ir
        .as_ref()
        .is_some_and(|ir| ir.scope.is_some());
    assert!(
        !certified,
        "a write to a shadowing const must stay on the env path"
    );
    let result = agent
        .run_script(&format!("({script})()"))
        .expect("the call");
    assert_eq!(
        result.as_string().map(|s| s.to_string_lossy()),
        Some("T1".to_string())
    );
}

/// A reference read through the environment (a global or an outer binding)
/// must keep reading the environment when a later lexical declaration of the
/// same name appears in a nested scope: the flat name→slot map is
/// function-wide, so a `for`-head or block `let` of that name takes a shadow
/// slot instead of capturing the earlier read (which would turn it into a TDZ
/// ReferenceError). The body still certifies.
#[test]
fn a_reference_before_a_later_lexical_declaration_reads_the_environment() {
    let mut agent = Agent::new();
    agent.initialize_host_defined_realm().unwrap();
    agent
        .run_script("var __fwd_ref_global__ = 7;")
        .expect("the global script");
    let script = "(function () {
         var r = __fwd_ref_global__;
         for (let __fwd_ref_global__ = 0; __fwd_ref_global__ < 3; __fwd_ref_global__++) {}
         return r;
     })";
    let value = agent.run_script(script).expect("the forward-ref script");
    let ValueKind::Function(function) = value.kind() else {
        panic!("the script must return the function");
    };
    let certified = agent
        .ecma_function(&function.id())
        .expect("the function record")
        .ir
        .as_ref()
        .is_some_and(|ir| ir.scope.is_some());
    assert!(
        certified,
        "a later lexical of an env-referenced name must take a shadow slot, not bail"
    );
    let result = agent
        .run_script(&format!("({script})()"))
        .expect("the call");
    assert_eq!(result.as_number(), Some(7.0));
}

/// A lexical declaration whose name was read through the environment earlier
/// in the body (a global or an outer binding) takes a shadow slot as well, so
/// the earlier reference keeps reading the environment and the body still
/// certifies. Regression for the minified `vscode-oniguruma` UTF-8 encoder:
/// the constructor reads the class binding (`s._utf8ByteLength(t)`) and the
/// encoding loop then declares `const s = e.charCodeAt(n)`, which used to
/// bail the whole constructor to the environment path.
#[test]
fn a_lexical_shadowing_an_env_reference_keeps_the_body_certified() {
    let mut agent = Agent::new();
    agent.initialize_host_defined_realm().unwrap();
    agent
        .run_script("var __env_shadow_global__ = 7;")
        .expect("the global script");
    let script = "(function () {
         const r = __env_shadow_global__;
         for (let i = 0; i < 3; i++) { const __env_shadow_global__ = i; }
         return r + __env_shadow_global__;
     })";
    let value = agent.run_script(script).expect("the env-shadow script");
    let ValueKind::Function(function) = value.kind() else {
        panic!("the script must return the function");
    };
    let certified = agent
        .ecma_function(&function.id())
        .expect("the function record")
        .ir
        .as_ref()
        .is_some_and(|ir| ir.scope.is_some());
    assert!(
        certified,
        "a lexical that shadows an environment read must still certify"
    );
    let result = agent
        .run_script(&format!("({script})()"))
        .expect("the call");
    assert_eq!(result.as_number(), Some(14.0));
}

/// A block-scoped lexical whose TDZ read is observable re-arms the marker at
/// every entry of the block: the certified frame arms it once
/// (`fill_tdz_and_args`), so a re-entered loop body (or switch case, or
/// catch) would otherwise read the value the previous execution left behind
/// instead of throwing.
#[test]
fn a_reentered_block_rearms_the_tdz_marker() {
    let mut agent = Agent::new();
    agent.initialize_host_defined_realm().unwrap();
    let script = "(function () {
         let r = 'none';
         for (let k = 0; k < 3; k++) {
             if (k > 0) r = x;
             let x = 1;
         }
         return r;
     })";
    let value = agent.run_script(script).expect("the script");
    let ValueKind::Function(function) = value.kind() else {
        panic!("the script must return the function");
    };
    let certified = agent
        .ecma_function(&function.id())
        .expect("the function record")
        .ir
        .as_ref()
        .is_some_and(|ir| ir.scope.is_some());
    assert!(certified, "the re-entered-block shape must certify");
    let error = agent
        .run_script(&format!("({script})()"))
        .expect_err("the TDZ read must throw on every iteration");
    assert_eq!(error.kind, crux::ErrorKind::ReferenceError);
}

/// A `switch` block's bindings are in TDZ in a case entered directly (its
/// case consequents do not run in source order), so the switch re-arms the
/// marker at every entry too.
#[test]
fn a_reentered_switch_block_rearms_the_tdz_marker() {
    let mut agent = Agent::new();
    agent.initialize_host_defined_realm().unwrap();
    let script = "(function () {
         let r = 'none';
         for (let v = 1; v <= 2; v++) {
             switch (v) {
                 case 1: let x = 5; r = x; break;
                 case 2: r = x; break;
             }
         }
         return r;
     })";
    let error = agent
        .run_script(&format!("({script})()"))
        .expect_err("the second case must see its owner binding in TDZ");
    assert_eq!(error.kind, crux::ErrorKind::ReferenceError);
}

/// A block whose bindings are only read after their declarations needs no
/// re-arm: the certified body stays free of `ResetTdz` and runs the plain
/// slot stores.
#[test]
fn a_block_without_a_tdz_read_emits_no_reset() {
    let mut agent = Agent::new();
    agent.initialize_host_defined_realm().unwrap();
    let script = "(function () {
         let n = 0;
         for (let k = 0; k < 5; k++) {
             let x = k * 2;
             n += x;
         }
         return n;
     })";
    let value = agent.run_script(script).expect("the script");
    let ValueKind::Function(function) = value.kind() else {
        panic!("the script must return the function");
    };
    let (certified, reset) = {
        let record = agent
            .ecma_function(&function.id())
            .expect("the function record");
        let ir = record.ir.as_ref().expect("compiled body");
        (
            ir.scope.is_some(),
            ir.steps
                .iter()
                .any(|step| matches!(step, Step::ResetTdz { .. })),
        )
    };
    assert!(certified, "the loop body must certify");
    assert!(!reset, "a block with no TDZ read must not pay a re-arm");
    let result = agent
        .run_script(&format!("({script})()"))
        .expect("the call");
    assert_eq!(result.as_number(), Some(20.0));
}

/// A `while` (and `do`/`while`) body is a loop body like a `for`'s: a lexical
/// it declares is fresh per iteration, so a closure capturing one must stay on
/// the environment path instead of sharing the certified body's single slot
/// (every captured closure saw the last iteration's value).
#[test]
fn closures_capture_while_body_lexicals_per_iteration() {
    let mut agent = Agent::new();
    agent.initialize_host_defined_realm().unwrap();
    let result = agent
        .run_script(
            "(function () {
                 let k = 0;
                 const fns = [];
                 while (k < 3) {
                     let x = k;
                     fns.push(function () { return x; });
                     k++;
                 }
                 let out = fns.map(function (g) { return g(); }).join(',');
                 let j = 0;
                 const more = [];
                 do {
                     let y = j * 10;
                     more.push(function () { return y; });
                     j++;
                 } while (j < 3);
                 return out + '|' + more.map(function (g) { return g(); }).join(',');
             })()",
        )
        .expect("the while-capture script");
    assert_eq!(
        result.as_string().map(|s| s.to_string_lossy()),
        Some("0,1,2|0,10,20".to_string())
    );
}
