//! Class definitions (spec 15.7): ClassDefinitionEvaluation, the class
//! constructor, method/accessor definition on the prototype and constructor,
//! and instance/static field handling.

use crux::convert::{to_property_key, to_string};
use crux::error::{ErrorKind, JsError};
use crux::handle::Handle;
use crux::object::JsObject;
use crux::property::{PropertyDescriptor, PropertyKey};
use crux::string::JsString;
use crux::value::{Value, ValueKind};
use syntax::ast::{
    BindingElement, Block, Class, ClassElement, ClassElementName, Expr, Function as FunctionAst,
    PropertyName,
};

use crate::agent::Agent;
use crate::context::{get_property, new_private_environment, new_private_name};
use crate::env::{EnvRef, new_declarative_environment};
use crate::expr::eval_expr;
use crate::function::{
    ConstructorKind, default_binding_display_name, instantiate_accessor,
    instantiate_class_constructor, instantiate_method, make_method, set_function_name,
};
use crate::ir::has_computed_public_name;

/// GC-2: marks the `--gc-stress` build-in-progress window (see
/// `Agent::build_roots`); dropping it restores the flag. Holds a raw agent
/// pointer so it does not conflict with the `&mut Agent` the build needs.
struct BuildRootsGuard(*const Agent);
impl BuildRootsGuard {
    fn new(agent: &Agent) -> Self {
        agent.build_roots.set(true);
        BuildRootsGuard(agent as *const Agent)
    }
}
impl Drop for BuildRootsGuard {
    fn drop(&mut self) {
        unsafe { (&*self.0).build_roots.set(false) };
    }
}

/// A stable identifier for one class element's closure within a class
/// definition. `element_index` is the position in `Class.elements`; the
/// synthesized default constructor has no element and uses `None`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct ClassSlot {
    pub(crate) element_index: Option<usize>,
    pub(crate) kind: ClassSlotKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum ClassSlotKind {
    ExplicitConstructor,
    DefaultConstructor,
    Method,
    Getter,
    Setter,
    InstanceFieldInitializer,
    StaticFieldInitializer,
    StaticBlock,
}

impl ClassSlot {
    pub(crate) fn element(element_index: usize, kind: ClassSlotKind) -> Self {
        Self {
            element_index: Some(element_index),
            kind,
        }
    }

    pub(crate) fn default_constructor() -> Self {
        Self {
            element_index: None,
            kind: ClassSlotKind::DefaultConstructor,
        }
    }
}

/// The accessor body context handed to [`ClassFactory::accessor`].
pub(crate) struct AccessorRequest<'a> {
    pub(crate) params: Vec<BindingElement>,
    pub(crate) body: &'a Block,
    pub(crate) source: Option<JsString>,
}

/// Closure creation for a class definition.
///
/// `build_class` keeps the spec's class semantics (scope, private environment,
/// descriptors, home objects, names, and static-element ordering) and asks this
/// seam for every function it creates. The default implementation delegates to
/// the existing `function.rs` construction paths. A VM2 class compiler can
/// implement this trait with closures precompiled from `(ClassSlot, AST)`
/// without re-parsing.
///
/// Instance field initializers use the same seam: a precompiled factory
/// returns a zero-argument method closure, which `build_class` stores as the
/// field's initializer on the constructor's `[[Fields]]`; returning `None`
/// keeps the legacy AST evaluation in `function.rs`.
pub(crate) trait ClassFactory {
    fn class_constructor(
        &mut self,
        agent: &mut Agent,
        slot: ClassSlot,
        function: &FunctionAst,
        class_env: EnvRef,
        strict: bool,
        source: Option<JsString>,
    ) -> Result<Value, JsError>;

    fn default_constructor(
        &mut self,
        agent: &mut Agent,
        slot: ClassSlot,
        derived: bool,
        class_env: EnvRef,
        strict: bool,
        source: Option<JsString>,
    ) -> Result<Value, JsError>;

    fn method(
        &mut self,
        agent: &mut Agent,
        slot: ClassSlot,
        function: &FunctionAst,
        class_env: EnvRef,
        strict: bool,
    ) -> Result<Value, JsError>;

    fn accessor(
        &mut self,
        agent: &mut Agent,
        slot: ClassSlot,
        request: AccessorRequest<'_>,
        span: crux::Span,
        class_env: EnvRef,
        strict: bool,
    ) -> Result<Value, JsError>;

    fn static_field_initializer(
        &mut self,
        agent: &mut Agent,
        slot: ClassSlot,
        init: &Expr,
        class_env: EnvRef,
        strict: bool,
    ) -> Result<Value, JsError>;

    fn static_block(
        &mut self,
        agent: &mut Agent,
        slot: ClassSlot,
        block: &Block,
        class_env: EnvRef,
        strict: bool,
    ) -> Result<Value, JsError>;

    /// Create the initializer closure for an instance field whose `init` is
    /// present. Returning `None` records the field as AST-backed for the
    /// legacy evaluator.
    fn instance_field_initializer(
        &mut self,
        _agent: &mut Agent,
        _slot: ClassSlot,
        _init: &Expr,
        _class_env: EnvRef,
        _strict: bool,
    ) -> Result<Option<Value>, JsError> {
        Ok(None)
    }
}

/// The existing `function.rs` closure construction, used by every engine path
/// outside a precompiled VM2 class.
pub(crate) struct DefaultClassFactory;

impl ClassFactory for DefaultClassFactory {
    fn class_constructor(
        &mut self,
        agent: &mut Agent,
        _slot: ClassSlot,
        function: &FunctionAst,
        class_env: EnvRef,
        strict: bool,
        source: Option<JsString>,
    ) -> Result<Value, JsError> {
        let ctor_source = crate::function::capture_source(agent, function.span);
        let body = crate::function::shared_function_body(agent, function, ctor_source.as_ref());
        let params = crate::function::shared_params(&body, &function.params);
        instantiate_class_constructor(agent, params, body, class_env, strict, source)
    }

    fn default_constructor(
        &mut self,
        agent: &mut Agent,
        _slot: ClassSlot,
        derived: bool,
        class_env: EnvRef,
        strict: bool,
        source: Option<JsString>,
    ) -> Result<Value, JsError> {
        if derived {
            crate::function::instantiate_default_derived_constructor(
                agent, class_env, strict, source,
            )
        } else {
            instantiate_class_constructor(
                agent,
                std::rc::Rc::from(Vec::<BindingElement>::new()),
                crate::function::default_constructor_body(false),
                class_env,
                strict,
                source,
            )
        }
    }

    fn method(
        &mut self,
        agent: &mut Agent,
        _slot: ClassSlot,
        function: &FunctionAst,
        class_env: EnvRef,
        strict: bool,
    ) -> Result<Value, JsError> {
        instantiate_method(agent, function, class_env, strict)
    }

    fn accessor(
        &mut self,
        agent: &mut Agent,
        _slot: ClassSlot,
        request: AccessorRequest<'_>,
        _span: crux::Span,
        class_env: EnvRef,
        strict: bool,
    ) -> Result<Value, JsError> {
        instantiate_accessor(
            agent,
            request.params,
            request.body,
            class_env,
            strict,
            request.source,
        )
    }

    fn static_field_initializer(
        &mut self,
        agent: &mut Agent,
        _slot: ClassSlot,
        init: &Expr,
        class_env: EnvRef,
        strict: bool,
    ) -> Result<Value, JsError> {
        let body = Block {
            stmts: vec![syntax::ast::Stmt {
                span: init.span,
                kind: syntax::ast::StmtKind::Return(Some(init.clone())),
            }],
            span: init.span,
        };
        let function = FunctionAst {
            span: init.span,
            name: None,
            params: Vec::new(),
            body,
            is_async: false,
            is_generator: false,
            statement_position: false,
            labelled_item: false,
        };
        instantiate_method(agent, &function, class_env, strict)
    }

    fn static_block(
        &mut self,
        agent: &mut Agent,
        _slot: ClassSlot,
        block: &Block,
        class_env: EnvRef,
        strict: bool,
    ) -> Result<Value, JsError> {
        let function = FunctionAst {
            span: block.span,
            name: None,
            params: Vec::new(),
            body: block.clone(),
            is_async: false,
            is_generator: false,
            statement_position: false,
            labelled_item: false,
        };
        instantiate_method(agent, &function, class_env, strict)
    }
}

/// ClassDefinitionEvaluation (spec 15.7.14). `class_binding` is the class
/// name for declarations (bound in the class scope AND returned for the
/// caller to initialize the outer binding) or named class expressions.
pub fn class_definition_evaluation(
    agent: &mut Agent,
    class: &Class,
    class_binding: Option<crux::string::AtomId>,
    enclosing_strict: bool,
) -> Result<Value, JsError> {
    class_definition_evaluation_with_factory(
        agent,
        class,
        class_binding,
        enclosing_strict,
        &mut DefaultClassFactory,
    )
}

/// The factory-aware form of [`class_definition_evaluation`].
pub(crate) fn class_definition_evaluation_with_factory(
    agent: &mut Agent,
    class: &Class,
    class_binding: Option<crux::string::AtomId>,
    _enclosing_strict: bool,
    factory: &mut dyn ClassFactory,
) -> Result<Value, JsError> {
    // A class definition is always strict mode code (spec 15.7 note): the
    // heritage expression, computed keys, and element bodies run strict even
    // inside a sloppy script.
    let scope = setup_class_scope(agent, class, None)?;
    let mut roots = crux::heap::RootScope::new();
    scope.root(&mut roots);
    let heritage = evaluate_heritage(agent, class, &scope)?;
    build_class(
        agent,
        class,
        class_binding,
        true,
        scope,
        heritage,
        None,
        factory,
    )
}

/// ClassDefinitionEvaluation driven by the resumable-function VM: the class
/// scope and PrivateEnvironment were established and the heritage (`None`
/// without an extends clause) and each computed element name were evaluated
/// in order, so the definition can suspend at `yield`/`await` inside them.
/// `keys` holds the per-element computed property keys.
pub fn class_definition_evaluation_with_keys(
    agent: &mut Agent,
    class: &Class,
    class_binding: Option<crux::string::AtomId>,
    heritage: Option<Value>,
    keys: &[Option<PropertyKey>],
) -> Result<Value, JsError> {
    class_definition_evaluation_with_keys_and_factory(
        agent,
        class,
        class_binding,
        heritage,
        keys,
        &mut DefaultClassFactory,
    )
}

/// The factory-aware form of [`class_definition_evaluation_with_keys`].
pub(crate) fn class_definition_evaluation_with_keys_and_factory(
    agent: &mut Agent,
    class: &Class,
    class_binding: Option<crux::string::AtomId>,
    heritage: Option<Value>,
    keys: &[Option<PropertyKey>],
    factory: &mut dyn ClassFactory,
) -> Result<Value, JsError> {
    let scope = setup_class_scope(agent, class, None)?;
    let mut roots = crux::heap::RootScope::new();
    scope.root(&mut roots);
    // `resolve_heritage` reads `superclass.prototype` (allocating) before the
    // resolved heritage reaches `build_class`'s roots; root the incoming value.
    if let Some(superclass) = &heritage {
        roots.root(superclass);
    }
    let heritage = resolve_heritage(agent, heritage)?;
    build_class(
        agent,
        class,
        class_binding,
        true,
        scope,
        heritage,
        Some(keys),
        factory,
    )
}

/// ClassDefinitionEvaluation over the private names the class declared when the
/// snapshot was written.
///
/// A carried instance's `[[PrivateElements]]` are keyed by the ids those names
/// had, and a restored method resolves its `#name` by description, so the two
/// meet only if this evaluation installs the carried ids instead of minting
/// fresh ones. The rest is `class_definition_evaluation_with_keys`.
pub fn class_definition_evaluation_with_carried_names(
    agent: &mut Agent,
    class: &Class,
    class_binding: Option<crux::string::AtomId>,
    heritage: Option<Value>,
    keys: &[Option<PropertyKey>],
    carried: &[(JsString, u64)],
) -> Result<Value, JsError> {
    class_definition_evaluation_with_carried_names_and_factory(
        agent,
        class,
        class_binding,
        heritage,
        keys,
        carried,
        &mut DefaultClassFactory,
    )
}

/// The factory-aware form of
/// [`class_definition_evaluation_with_carried_names`].
pub(crate) fn class_definition_evaluation_with_carried_names_and_factory(
    agent: &mut Agent,
    class: &Class,
    class_binding: Option<crux::string::AtomId>,
    heritage: Option<Value>,
    keys: &[Option<PropertyKey>],
    carried: &[(JsString, u64)],
    factory: &mut dyn ClassFactory,
) -> Result<Value, JsError> {
    let scope = setup_class_scope(agent, class, Some(carried))?;
    let mut roots = crux::heap::RootScope::new();
    scope.root(&mut roots);
    if let Some(superclass) = &heritage {
        roots.root(superclass);
    }
    let heritage = resolve_heritage(agent, heritage)?;
    build_class(
        agent,
        class,
        class_binding,
        true,
        scope,
        heritage,
        Some(keys),
        factory,
    )
}

/// The VM path when the class scope was already established by `ClassBegin`
/// (so closures created in the heritage/computed-key expressions share the
/// environment whose class-name binding `build_class` initializes).
#[allow(clippy::too_many_arguments)]
pub fn class_definition_evaluation_with_scope(
    agent: &mut Agent,
    class: &Class,
    class_binding: Option<crux::string::AtomId>,
    class_env: EnvRef,
    class_private_env: Handle<crate::context::PrivateEnvironment>,
    outer_private_env: Option<Handle<crate::context::PrivateEnvironment>>,
    outer_env: EnvRef,
    heritage: Option<Value>,
    keys: &[Option<PropertyKey>],
) -> Result<Value, JsError> {
    class_definition_evaluation_with_scope_and_factory(
        agent,
        class,
        class_binding,
        class_env,
        class_private_env,
        outer_private_env,
        outer_env,
        heritage,
        keys,
        &mut DefaultClassFactory,
    )
}

/// The factory-aware form of [`class_definition_evaluation_with_scope`].
#[allow(clippy::too_many_arguments)]
pub(crate) fn class_definition_evaluation_with_scope_and_factory(
    agent: &mut Agent,
    class: &Class,
    class_binding: Option<crux::string::AtomId>,
    class_env: EnvRef,
    class_private_env: Handle<crate::context::PrivateEnvironment>,
    outer_private_env: Option<Handle<crate::context::PrivateEnvironment>>,
    outer_env: EnvRef,
    heritage: Option<Value>,
    keys: &[Option<PropertyKey>],
    factory: &mut dyn ClassFactory,
) -> Result<Value, JsError> {
    let scope = ClassScope {
        class_env,
        class_private_env,
        outer_private_env,
        outer_env,
    };
    let mut roots = crux::heap::RootScope::new();
    scope.root(&mut roots);
    if let Some(superclass) = &heritage {
        roots.root(superclass);
    }
    let heritage = resolve_heritage(agent, heritage)?;
    build_class(
        agent,
        class,
        class_binding,
        true,
        scope,
        heritage,
        Some(keys),
        factory,
    )
}

/// The factory-aware form of [`class_definition_evaluation_with_scope`] over
/// a heritage whose expression and `resolve_heritage` already ran (spec
/// 15.7.14 evaluates the superclass and reads its `prototype` before computed
/// element names).
#[allow(clippy::too_many_arguments)]
pub(crate) fn class_definition_evaluation_with_scope_and_resolved_heritage_and_factory(
    agent: &mut Agent,
    class: &Class,
    class_binding: Option<crux::string::AtomId>,
    class_env: EnvRef,
    class_private_env: Handle<crate::context::PrivateEnvironment>,
    outer_private_env: Option<Handle<crate::context::PrivateEnvironment>>,
    outer_env: EnvRef,
    heritage: Heritage,
    keys: &[Option<PropertyKey>],
    factory: &mut dyn ClassFactory,
) -> Result<Value, JsError> {
    let scope = ClassScope {
        class_env,
        class_private_env,
        outer_private_env,
        outer_env,
    };
    let mut roots = crux::heap::RootScope::new();
    scope.root(&mut roots);
    if let Some(parent) = heritage.proto_parent {
        roots.root_box(parent);
    }
    if let Some(super_constructor) = &heritage.super_constructor {
        roots.root(super_constructor);
    }
    build_class(
        agent,
        class,
        class_binding,
        true,
        scope,
        heritage,
        Some(keys),
        factory,
    )
}

/// The class scope environment, the class PrivateEnvironment, and the
/// environments to restore once the definition completes (spec 15.7.14 steps
/// 2-11).
struct ClassScope {
    class_env: EnvRef,
    class_private_env: crux::handle::Handle<crate::context::PrivateEnvironment>,
    outer_private_env: Option<crux::handle::Handle<crate::context::PrivateEnvironment>>,
    outer_env: EnvRef,
}

impl ClassScope {
    /// The scope's environments are plain handles on the Rust stack for the
    /// whole class definition, which runs user code (heritage, computed keys,
    /// field initializers) and allocates.
    fn root(&self, roots: &mut crux::heap::RootScope) {
        roots.root_box(self.class_env);
        roots.root_box(self.outer_env);
        roots.root_box(self.class_private_env);
        if let Some(private) = self.outer_private_env {
            roots.root_box(private);
        }
    }
}

fn setup_class_scope(
    agent: &mut Agent,
    class: &Class,
    carried: Option<&[(JsString, u64)]>,
) -> Result<ClassScope, JsError> {
    let outer_env = agent.running_context()?.lexical_environment;
    let class_env = new_declarative_environment(Some(outer_env));
    // Binding creation may materialize the shared name table (a GC
    // allocation), and this scope is not installed anywhere yet.
    let mut env_roots = crux::heap::RootScope::new();
    env_roots.root_box(class_env);
    env_roots.root_box(outer_env);
    // Only a BindingIdentifier declares a binding in the class scope; a
    // NamedEvaluation name (an anonymous class assigned to `C`) only names the
    // constructor, so `let C = class extends C {}` reads the OUTER `C` (in TDZ)
    // instead of a shadowing inner binding.
    if let Some(binding) = class.name.map(crux::lookup) {
        class_env.create_immutable_binding(&binding, true)?;
    }

    // The class PrivateEnvironment (spec steps 4-10): a Private Name per private
    // identifier in the body, whose description is `#name`. A restore installs
    // the ids the blob carried for those descriptions, so a carried instance's
    // brand and a restored method's resolution answer one id.
    let outer_private_env = agent.running_context()?.private_environment;
    let class_private_env = new_private_environment(outer_private_env);
    {
        let mut names = class_private_env.names.borrow_mut();
        for element in &class.elements {
            let Some(atom) = private_element_name(element) else {
                continue;
            };
            let description =
                JsString::from_utf8(&format!("#{}", crux::lookup(atom).to_string_lossy()));
            if !names.iter().any(|name| name.description == description) {
                let carried_id = carried.and_then(|carried| {
                    carried
                        .iter()
                        .find(|(carried, _)| carried == &description)
                        .map(|(_, id)| *id)
                });
                names.push(match carried_id {
                    Some(id) => crate::context::carried_private_name(description, id),
                    None => new_private_name(description),
                });
            }
        }
    }
    Ok(ClassScope {
        class_env,
        class_private_env,
        outer_private_env,
        outer_env,
    })
}

/// The resolved heritage of a class definition: the class prototype's parent
/// and the superclass constructor (spec 15.7.14 steps 12-20).
#[derive(Clone, Copy)]
pub(crate) struct Heritage {
    pub(crate) proto_parent: Option<crux::handle::Handle<JsObject>>,
    pub(crate) super_constructor: Option<Value>,
}

/// Evaluate the heritage expression with the class scope active (the class
/// name binding is in TDZ there) and resolve it.
fn evaluate_heritage(
    agent: &mut Agent,
    class: &Class,
    scope: &ClassScope,
) -> Result<Heritage, JsError> {
    let superclass = match &class.heritage {
        None => None,
        Some(expr) => {
            agent.running_context_mut()?.lexical_environment = scope.class_env;
            let superclass = eval_expr(agent, expr, true)?;
            agent.running_context_mut()?.lexical_environment = scope.outer_env;
            Some(superclass)
        }
    };
    resolve_heritage(agent, superclass)
}

/// Resolve an already-evaluated heritage value: the superclass must be a
/// constructor or *null*, and the class prototype inherits %Object.prototype%
/// unless the heritage supplies a prototype (spec 15.7.14 steps 12-20).
pub(crate) fn resolve_heritage(
    agent: &mut Agent,
    superclass: Option<Value>,
) -> Result<Heritage, JsError> {
    let Some(superclass) = superclass else {
        let object_proto = agent
            .current_realm()?
            .intrinsics
            .get("%Object.prototype%")
            .and_then(|value| crate::context::as_object(&value));
        return Ok(Heritage {
            proto_parent: object_proto,
            super_constructor: None,
        });
    };
    match superclass.kind() {
        ValueKind::Null => {
            // Spec 15.7.14: ctorParent is %Function.prototype% and the class
            // is still derived (step 31), so `this` stays uninitialized until
            // `super()` (which then throws — %Function.prototype% is not a
            // constructor).
            let ctor_parent = agent
                .current_realm()?
                .intrinsics
                .get("%Function.prototype%");
            Ok(Heritage {
                proto_parent: None,
                super_constructor: ctor_parent,
            })
        }
        _ if !crate::function::is_constructor(agent, &superclass) => Err(JsError::new(
            ErrorKind::TypeError,
            "Class extends value is not a constructor or null".into(),
        )),
        _ => {
            let prototype = get_property(
                agent,
                &superclass,
                &JsString::from_utf8("prototype"),
                superclass,
            )?;
            match prototype.kind() {
                ValueKind::Object(proto) => Ok(Heritage {
                    proto_parent: Some(proto),
                    super_constructor: Some(superclass),
                }),
                // A callable prototype (Function.prototype) is still an
                // ordinary object for prototype purposes.
                ValueKind::Function(proto) => Ok(Heritage {
                    proto_parent: Some(proto.object_handle()),
                    super_constructor: Some(superclass),
                }),
                ValueKind::Null => Ok(Heritage {
                    proto_parent: None,
                    super_constructor: Some(superclass),
                }),
                _ => Err(JsError::new(
                    ErrorKind::TypeError,
                    "Class extends value does not have a valid prototype property".into(),
                )),
            }
        }
    }
}

/// Build the precompiled closure for an instance field initializer and apply
/// the method setup every field initializer needs: the class's private
/// environment, the prototype as [[HomeObject]] (so `super.prop` resolves
/// against the superclass prototype), and [[ClassFieldInitializerName]]
/// marking (spec 15.7.10 step 8). Returns `None` when the factory keeps the
/// AST-backed path.
#[allow(clippy::too_many_arguments)]
fn instance_field_initializer_closure(
    agent: &mut Agent,
    factory: &mut dyn ClassFactory,
    element_index: usize,
    init: &Option<Expr>,
    class_env: EnvRef,
    class_private_env: &Handle<crate::context::PrivateEnvironment>,
    proto: &Handle<JsObject>,
    roots: &mut crux::heap::RootScope,
    strict: bool,
) -> Result<Option<Value>, JsError> {
    let Some(init) = init else {
        return Ok(None);
    };
    let Some(closure) = factory.instance_field_initializer(
        agent,
        ClassSlot::element(element_index, ClassSlotKind::InstanceFieldInitializer),
        init,
        class_env,
        strict,
    )?
    else {
        return Ok(None);
    };
    roots.root_value(closure);
    set_private_environment(agent, &closure, class_private_env)?;
    make_method(agent, &closure, Value::Object(*proto))?;
    if let ValueKind::Function(function) = closure.kind()
        && let Some(mut data) = agent.ecma_function_mut(&function.id())
    {
        data.class_field_initializer = true;
    }
    Ok(Some(closure))
}

/// Build the constructor and its prototype (spec 15.7.14 steps 21-44). When
/// `precomputed_keys` is present the computed element names were already
/// evaluated (the resumable-VM path); otherwise they are evaluated inline.
#[allow(clippy::too_many_arguments)]
fn build_class(
    agent: &mut Agent,
    class: &Class,
    class_binding: Option<crux::string::AtomId>,
    strict: bool,
    scope: ClassScope,
    heritage: Heritage,
    precomputed_keys: Option<&[Option<PropertyKey>]>,
    factory: &mut dyn ClassFactory,
) -> Result<Value, JsError> {
    let ClassScope {
        class_env,
        class_private_env,
        outer_private_env,
        outer_env: env_record,
    } = scope;
    let Heritage {
        proto_parent,
        super_constructor,
    } = heritage;
    // The whole definition runs user code and allocates; every handle below is
    // a plain Rust local until it is stored into a traced structure.
    let mut roots = crux::heap::RootScope::new();
    roots.root_box(class_env);
    roots.root_box(env_record);
    roots.root_box(class_private_env);
    if let Some(private) = outer_private_env {
        roots.root_box(private);
    }
    if let Some(parent) = proto_parent {
        roots.root_box(parent);
    }
    if let Some(super_ctor) = &super_constructor {
        roots.root(super_ctor);
    }
    let binding: Option<JsString> = class_binding.map(crux::lookup);
    // The class scope's binding (spec 15.7.14 step 36) is the BindingIdentifier
    // only — a NamedEvaluation name just names the constructor.
    let scope_binding: Option<JsString> = class.name.map(crux::lookup);

    let proto = JsObject::ordinary_object_create(proto_parent);
    roots.root_box(proto);

    // The constructor (spec steps 21-25): the ConstructorMethod of the body,
    // or a default constructor.
    // `[[SourceText]]` for the constructor (spec 15.7.14): the *class* source
    // text, set for an implicit constructor and an explicit one alike, which is
    // what `Function.prototype.toString` answers and what a snapshot re-parses.
    let class_source = crate::function::capture_source(agent, class.span);
    let ctor_element =
        class
            .elements
            .iter()
            .enumerate()
            .find_map(|(index, element)| match element {
                ClassElement::Method {
                    is_static: false,
                    name,
                    function,
                    ..
                } if is_constructor(name, function) => Some((index, function)),
                _ => None,
            });
    let ctor = match ctor_element {
        Some((index, function)) => factory.class_constructor(
            agent,
            ClassSlot::element(index, ClassSlotKind::ExplicitConstructor),
            function,
            class_env,
            strict,
            class_source,
        )?,
        None => factory.default_constructor(
            agent,
            ClassSlot::default_constructor(),
            super_constructor.is_some(),
            class_env,
            strict,
            class_source,
        )?,
    };
    roots.root_value(ctor);
    set_private_environment(agent, &ctor, &class_private_env)?;
    // MakeMethod(constructor, proto): the constructor's [[HomeObject]] lets
    // `super.prop` resolve inside it and in arrows created by field
    // initializers (spec 15.7.11 step 24.c); the default constructor gets the
    // same home so fields on a class without an explicit constructor resolve
    // `super` too.
    make_method(agent, &ctor, Value::Object(proto))?;

    // SetFunctionName(ctor, className): the empty string for anonymous
    // class expressions (the enclosing binding renames it later); a default
    // export's `*default*` binding is renamed to "default" (spec 15.2.3.11).
    let class_name =
        default_binding_display_name(binding.clone()).unwrap_or_else(|| JsString::from_utf8(""));
    set_function_name(&ctor, &class_name, None)?;

    // MakeConstructor(ctor, false, proto) (spec steps 26-27): the class
    // `prototype` is non-writable; the prototype's `constructor` is defined
    // separately below (non-enumerable, writable).
    let ValueKind::Function(ctor_handle) = ctor.kind() else {
        return Ok(ctor);
    };
    ctor_handle.define_property(
        &JsString::from_utf8("prototype"),
        &PropertyDescriptor {
            value: Some(Value::Object(proto)),
            writable: Some(false),
            get: None,
            set: None,
            enumerable: Some(false),
            configurable: Some(false),
        },
    )?;

    // [[ConstructorKind]] = derived when the class has a heritage.
    if super_constructor.is_some()
        && let Some(mut data) = agent.ecma_function_mut(&ctor_handle.id())
    {
        data.constructor_kind = ConstructorKind::Derived;
        data.class_parts_mut().super_constructor = super_constructor;
    }
    // Set F.[[Prototype]] to superclass: static members of the superclass
    // (and its own statics, e.g. `Uint8Array.fromBase64`) resolve on the
    // subclass constructor (spec ClassDefinitionEvaluation step 29).
    if let Some(super_ctor) = &super_constructor {
        let super_object = match super_ctor.kind() {
            ValueKind::Object(object) => object,
            ValueKind::Function(function) => function.object_handle(),
            _ => {
                return Err(JsError::new(
                    ErrorKind::TypeError,
                    "Superclass constructor is not an object".into(),
                ));
            }
        };
        ctor_handle.object.set_prototype_of(Some(super_object))?;
    }

    // DefineMethodProperty(proto, "constructor", ctor, false).
    proto.define_property(
        &JsString::from_utf8("constructor"),
        &PropertyDescriptor {
            value: Some(ctor),
            writable: Some(true),
            get: None,
            set: None,
            enumerable: Some(false),
            configurable: Some(true),
        },
    )?;

    // The remaining class elements (spec steps 28-35): instance methods on
    // the prototype, static methods on the constructor, instance fields
    // collected into [[Fields]], static fields/blocks collected for the
    // post-binding evaluation pass (steps 41-44).
    // GC-2: the build accumulates handle-bearing values (private-method
    // closures, field/static-element keys) in the local Vecs below, which
    // the conservative stack scan cannot see; the `build_roots` flag makes
    // any `--gc-stress` collection that fires during the element evaluation
    // abort (retain everything), so the half-built buffers cannot be swept
    // out from under the final record assignment.
    let _build_roots = BuildRootsGuard::new(agent);
    let mut fields = Vec::new();
    let mut instance_private_methods = Vec::new();
    let mut static_elements: Vec<StaticElement> = Vec::new();
    agent.running_context_mut()?.lexical_environment = class_env;
    agent.running_context_mut()?.private_environment = Some(class_private_env);
    let mut computed_key_index = 0;
    let mut computed_keys: Vec<PropertyKey> = Vec::new();
    // Decorator `addInitializer` callbacks: instance ones apply per instance
    // (stored on the constructor), static ones run after the static methods
    // are installed and before the static fields (proposal: initializers).
    let mut instance_decorator_initializers: Vec<Value> = Vec::new();
    let mut static_decorator_initializers: Vec<Value> = Vec::new();
    let mut index = 0;
    while index < class.elements.len() {
        let element_index = index;
        let element = &class.elements[index];
        index += 1;
        if matches!(
            element,
            ClassElement::Method {
                is_static: false,
                name,
                function,
                ..
            } if is_constructor(name, function)
        ) {
            continue;
        }

        // A public auto-accessor: the parser desugars `accessor x` to a private
        // storage Field plus a Get and a Set sharing one span, and rides the
        // decorator list on the Get. Build it here as ONE `kind:"accessor"`
        // element (the decorators may be empty). The Get carries the key, so a
        // computed key is evaluated once.
        if let ClassElement::Field {
            name: ClassElementName::Private(storage),
            init,
            span,
            ..
        } = element
            && is_auto_accessor_storage(*storage)
            && let Some(
                get_element @ ClassElement::Get {
                    name: get_name,
                    body: get_body,
                    decorators,
                    ..
                },
            ) = class.elements.get(index)
            && let Some(ClassElement::Set {
                param,
                body: set_body,
                ..
            }) = class.elements.get(index + 1)
        {
            let is_static = element_is_static(element);
            let home = if is_static {
                ctor
            } else {
                Value::Object(proto)
            };
            let (accessor_private, accessor_key) = element_key_with(
                agent,
                get_name,
                strict,
                precomputed_keys,
                computed_key_index,
            )?;
            record_computed_key(&mut computed_keys, get_element, &accessor_key);
            let element_name = match &accessor_key {
                Some(key) => crate::decorators::ElementName::Public(key),
                None => {
                    let ClassElementName::Private(atom) = get_name else {
                        unreachable!("auto-accessor name is public or private");
                    };
                    crate::decorators::ElementName::Private {
                        atom: *atom,
                        environment: &class_private_env,
                    }
                }
            };

            let getter = factory.accessor(
                agent,
                ClassSlot::element(element_index + 1, ClassSlotKind::Getter),
                AccessorRequest {
                    params: Vec::new(),
                    body: get_body,
                    source: crate::function::capture_source(agent, *span),
                },
                *span,
                class_env,
                strict,
            )?;
            roots.root_value(getter);
            set_private_environment(agent, &getter, &class_private_env)?;
            make_method(agent, &getter, home)?;
            set_function_name(
                &getter,
                &element_name_text(get_name, accessor_key.as_ref()),
                Some("get"),
            )?;
            let setter = factory.accessor(
                agent,
                ClassSlot::element(element_index + 2, ClassSlotKind::Setter),
                AccessorRequest {
                    params: vec![BindingElement {
                        pattern: param.clone(),
                        init: None,
                        rest: false,
                        span: *span,
                    }],
                    body: set_body,
                    source: crate::function::capture_source(agent, *span),
                },
                *span,
                class_env,
                strict,
            )?;
            roots.root_value(setter);
            set_private_environment(agent, &setter, &class_private_env)?;
            make_method(agent, &setter, home)?;
            set_function_name(
                &setter,
                &element_name_text(get_name, accessor_key.as_ref()),
                Some("set"),
            )?;

            let crate::decorators::AccessorDecoration {
                get,
                set,
                init: accessor_init,
                initializers,
            } = crate::decorators::decorate_accessor(
                agent,
                decorators,
                strict,
                &element_name,
                is_static,
                getter,
                setter,
            )?;
            if let Some(name_id) = accessor_private {
                let element = crux::object::PrivateElement {
                    name_id,
                    kind: crux::object::PrivateElementKind::Accessor {
                        get: Some(get),
                        set: Some(set),
                    },
                };
                if is_static {
                    merge_private_accessor(&home, element)?;
                } else {
                    merge_instance_private_accessor(&mut instance_private_methods, element);
                }
            } else {
                define_accessor_property(
                    &home,
                    accessor_key.as_ref().unwrap(),
                    Some(get),
                    Some(set),
                )?;
            }

            let storage_id = element_key_with(
                agent,
                &ClassElementName::Private(*storage),
                strict,
                precomputed_keys,
                computed_key_index,
            )?
            .0
            .expect("auto-accessor storage is private");
            let decorator_inits: Vec<Value> = accessor_init.into_iter().collect();
            let storage_text =
                JsString::from_utf8(&format!("#{}", crux::lookup(*storage).to_string_lossy()));
            if is_static {
                static_elements.push(StaticElement::Field {
                    slot: ClassSlot::element(element_index, ClassSlotKind::StaticFieldInitializer),
                    key: None,
                    private_name: Some(storage_id),
                    name_text: storage_text,
                    init: init.clone(),
                    decorator_inits,
                    extra_inits: Vec::new(),
                });
            } else {
                let initializer = instance_field_initializer_closure(
                    agent,
                    factory,
                    element_index,
                    init,
                    class_env,
                    &class_private_env,
                    &proto,
                    &mut roots,
                    strict,
                )?;
                fields.push(crate::function::ClassField {
                    name: PropertyKey::from_utf8(""),
                    private_name: Some(storage_id),
                    private_atom: Some(*storage),
                    init: init.clone(),
                    initializer,
                    environment: class_env,
                    decorator_inits,
                    extra_inits: Vec::new(),
                });
            }
            route_decorator_initializers(
                is_static,
                initializers,
                &mut instance_decorator_initializers,
                &mut static_decorator_initializers,
            );
            index += 2;
            if has_computed_public_name(get_element) {
                computed_key_index += 1;
            }
            continue;
        }

        let is_static = element_is_static(element);
        let home = if is_static {
            ctor
        } else {
            Value::Object(proto)
        };
        roots.root_value(home);
        match element {
            ClassElement::Method {
                name,
                function,
                decorators,
                ..
            } => {
                let (private_id, key) =
                    element_key_with(agent, name, strict, precomputed_keys, computed_key_index)?;
                record_computed_key(&mut computed_keys, element, &key);
                let mut closure = factory.method(
                    agent,
                    ClassSlot::element(element_index, ClassSlotKind::Method),
                    function,
                    class_env,
                    strict,
                )?;
                roots.root_value(closure);
                set_private_environment(agent, &closure, &class_private_env)?;
                make_method(agent, &closure, home)?;
                set_function_name(&closure, &element_name_text(name, key.as_ref()), None)?;
                if !decorators.is_empty()
                    && let Some(element_name) =
                        decorator_element_name(name, &key, &class_private_env)
                {
                    let (decorated, initializers) = crate::decorators::decorate_element(
                        agent,
                        decorators,
                        strict,
                        crate::decorators::ElementKind::Method,
                        &element_name,
                        is_static,
                        closure,
                    )?;
                    closure = decorated;
                    route_decorator_initializers(
                        is_static,
                        initializers,
                        &mut instance_decorator_initializers,
                        &mut static_decorator_initializers,
                    );
                }
                if let Some(name_id) = private_id {
                    // PrivateMethodOrAccessorAdd (spec 10.2.13).
                    let element = crux::object::PrivateElement {
                        name_id,
                        kind: crux::object::PrivateElementKind::Method(closure),
                    };
                    if is_static {
                        private_element_add(&home, element)?;
                    } else {
                        instance_private_methods.push(element);
                    }
                } else if let Some(key) = key {
                    define_method_property(&home, &key, closure)?;
                }
            }
            ClassElement::Get {
                name,
                body,
                span,
                decorators,
                ..
            } => {
                let (private_id, key) =
                    element_key_with(agent, name, strict, precomputed_keys, computed_key_index)?;
                record_computed_key(&mut computed_keys, element, &key);
                let mut getter = factory.accessor(
                    agent,
                    ClassSlot::element(element_index, ClassSlotKind::Getter),
                    AccessorRequest {
                        params: Vec::new(),
                        body,
                        source: crate::function::capture_source(agent, *span),
                    },
                    *span,
                    class_env,
                    strict,
                )?;
                roots.root_value(getter);
                set_private_environment(agent, &getter, &class_private_env)?;
                make_method(agent, &getter, home)?;
                set_function_name(&getter, &element_name_text(name, key.as_ref()), Some("get"))?;
                if !decorators.is_empty()
                    && let Some(element_name) =
                        decorator_element_name(name, &key, &class_private_env)
                {
                    let (decorated, initializers) = crate::decorators::decorate_element(
                        agent,
                        decorators,
                        strict,
                        crate::decorators::ElementKind::Getter,
                        &element_name,
                        is_static,
                        getter,
                    )?;
                    getter = decorated;
                    route_decorator_initializers(
                        is_static,
                        initializers,
                        &mut instance_decorator_initializers,
                        &mut static_decorator_initializers,
                    );
                }
                if let Some(name_id) = private_id {
                    let element = crux::object::PrivateElement {
                        name_id,
                        kind: crux::object::PrivateElementKind::Accessor {
                            get: Some(getter),
                            set: None,
                        },
                    };
                    if is_static {
                        merge_private_accessor(&home, element)?;
                    } else {
                        merge_instance_private_accessor(&mut instance_private_methods, element);
                    }
                } else if let Some(key) = key {
                    define_accessor_property(&home, &key, Some(getter), None)?;
                }
            }
            ClassElement::Set {
                name,
                param,
                init,
                body,
                span,
                decorators,
                ..
            } => {
                let (private_id, key) =
                    element_key_with(agent, name, strict, precomputed_keys, computed_key_index)?;
                record_computed_key(&mut computed_keys, element, &key);
                let mut setter = factory.accessor(
                    agent,
                    ClassSlot::element(element_index, ClassSlotKind::Setter),
                    AccessorRequest {
                        params: vec![BindingElement {
                            pattern: param.clone(),
                            init: init.clone(),
                            rest: false,
                            span: body.span,
                        }],
                        body,
                        source: crate::function::capture_source(agent, *span),
                    },
                    *span,
                    class_env,
                    strict,
                )?;
                roots.root_value(setter);
                set_private_environment(agent, &setter, &class_private_env)?;
                make_method(agent, &setter, home)?;
                set_function_name(&setter, &element_name_text(name, key.as_ref()), Some("set"))?;
                if !decorators.is_empty()
                    && let Some(element_name) =
                        decorator_element_name(name, &key, &class_private_env)
                {
                    let (decorated, initializers) = crate::decorators::decorate_element(
                        agent,
                        decorators,
                        strict,
                        crate::decorators::ElementKind::Setter,
                        &element_name,
                        is_static,
                        setter,
                    )?;
                    setter = decorated;
                    route_decorator_initializers(
                        is_static,
                        initializers,
                        &mut instance_decorator_initializers,
                        &mut static_decorator_initializers,
                    );
                }
                if let Some(name_id) = private_id {
                    let element = crux::object::PrivateElement {
                        name_id,
                        kind: crux::object::PrivateElementKind::Accessor {
                            get: None,
                            set: Some(setter),
                        },
                    };
                    if is_static {
                        merge_private_accessor(&home, element)?;
                    } else {
                        merge_instance_private_accessor(&mut instance_private_methods, element);
                    }
                } else if let Some(key) = key {
                    define_accessor_property(&home, &key, None, Some(setter))?;
                }
            }
            ClassElement::Field {
                name,
                init,
                decorators,
                ..
            } => {
                let (private_id, key) =
                    element_key_with(agent, name, strict, precomputed_keys, computed_key_index)?;
                record_computed_key(&mut computed_keys, element, &key);
                let (decorator_inits, extra_inits) = if !decorators.is_empty()
                    && let Some(element_name) =
                        decorator_element_name(name, &key, &class_private_env)
                {
                    crate::decorators::decorate_field(
                        agent,
                        decorators,
                        strict,
                        &element_name,
                        is_static,
                    )?
                } else {
                    (Vec::new(), Vec::new())
                };
                let initializer = if is_static {
                    None
                } else {
                    instance_field_initializer_closure(
                        agent,
                        factory,
                        element_index,
                        init,
                        class_env,
                        &class_private_env,
                        &proto,
                        &mut roots,
                        strict,
                    )?
                };
                if let Some(name_id) = private_id {
                    let ClassElementName::Private(atom) = name else {
                        unreachable!("private id implies a private name");
                    };
                    if is_static {
                        static_elements.push(StaticElement::Field {
                            slot: ClassSlot::element(
                                element_index,
                                ClassSlotKind::StaticFieldInitializer,
                            ),
                            key: None,
                            private_name: Some(name_id),
                            name_text: JsString::from_utf8(&format!(
                                "#{}",
                                crux::lookup(*atom).to_string_lossy()
                            )),
                            init: init.clone(),
                            decorator_inits,
                            extra_inits,
                        });
                    } else {
                        fields.push(crate::function::ClassField {
                            name: PropertyKey::from_utf8(""),
                            private_name: Some(name_id),
                            private_atom: Some(*atom),
                            init: init.clone(),
                            initializer,
                            environment: class_env,
                            decorator_inits,
                            extra_inits,
                        });
                    }
                } else if is_static {
                    static_elements.push(StaticElement::Field {
                        slot: ClassSlot::element(
                            element_index,
                            ClassSlotKind::StaticFieldInitializer,
                        ),
                        key: Some(key.clone().unwrap()),
                        private_name: None,
                        name_text: crate::expr::property_key_display(key.as_ref().unwrap()),
                        init: init.clone(),
                        decorator_inits,
                        extra_inits,
                    });
                } else {
                    fields.push(crate::function::ClassField {
                        name: key.unwrap(),
                        private_name: None,
                        private_atom: None,
                        init: init.clone(),
                        initializer,
                        environment: class_env,
                        decorator_inits,
                        extra_inits,
                    });
                }
            }
            ClassElement::StaticBlock(block) => {
                static_elements.push(StaticElement::Block {
                    slot: ClassSlot::element(element_index, ClassSlotKind::StaticBlock),
                    block: block.clone(),
                });
            }
        }
        // The compiled key list (see `compile_class` in ir.rs) holds one
        // entry per computed public element in source order; index it by
        // that position, not the element index, or a static method before a
        // computed one consumes its neighbor's key.
        if has_computed_public_name(element) {
            computed_key_index += 1;
        }
    }
    agent.running_context_mut()?.lexical_environment = env_record;
    agent.running_context_mut()?.private_environment = outer_private_env;

    // [[Fields]], [[PrivateMethods]], and the class private environment (spec
    // steps 38-40).
    if let Some(mut data) = agent.ecma_function_mut(&ctor_handle.id()) {
        {
            let parts = data.class_parts_mut();
            parts.fields = fields;
            parts.private_methods = instance_private_methods;
            parts.decorator_initializers = instance_decorator_initializers;
            parts.computed_keys = computed_keys;
        }
        data.private_environment = Some(class_private_env);
        // Cut 33: fields/private methods arrive after registration, so the
        // cached construct-inline verdict (computed with the empty vectors)
        // is stale — a constructor with fields/private methods must not
        // inline.
        data.construct_inline = data.compute_construct_inline();
    }

    // Initialize the class binding in the class scope (spec step 36).
    if let Some(binding) = &scope_binding {
        class_env.initialize_binding(binding, ctor)?;
    }

    // Static fields and blocks evaluate after the class binding is
    // initialized, in source order (spec steps 41-44), with the class scope
    // and private names visible.
    agent.running_context_mut()?.lexical_environment = class_env;
    agent.running_context_mut()?.private_environment = Some(class_private_env);

    // Static method/get/set decorator initializers run after the static methods
    // are installed and before the static fields (proposal: initializers),
    // with the class as `this`.
    for initializer in &static_decorator_initializers {
        crate::function::call(agent, initializer, ctor, &[])?;
    }

    // Class decorators are called after every element decorator and applied
    // before the static fields run (proposal: applying decorators); their
    // initializers run after the static fields.
    let (ctor, class_initializers) = if class.decorators.is_empty() {
        (ctor, Vec::new())
    } else {
        crate::decorators::decorate_class(
            agent,
            class.name.map(crux::lookup),
            &class.decorators,
            ctor,
            strict,
        )?
    };

    for element in &static_elements {
        match element {
            StaticElement::Field {
                slot,
                key,
                private_name,
                name_text,
                init,
                decorator_inits,
                extra_inits,
            } => {
                let mut value = evaluate_static_field_initializer(
                    agent,
                    *slot,
                    init.as_ref(),
                    &ctor,
                    &class_env,
                    &class_private_env,
                    strict,
                    factory,
                )?;
                for initializer in decorator_inits.iter().rev() {
                    value = crate::function::call(agent, initializer, ctor, &[value])?;
                }
                // DefineField step 7: an anonymous function definition takes
                // the field name.
                if init
                    .as_ref()
                    .is_some_and(crate::function::is_anonymous_function_definition)
                {
                    crate::function::set_function_name(&value, name_text, None)?;
                }
                if let Some(name_id) = private_name {
                    private_field_add(&ctor, *name_id, value)?;
                } else {
                    let Some(obj) = home_object(&ctor) else {
                        return Ok(ctor);
                    };
                    obj.create_data_property_or_throw_key(key.as_ref().unwrap(), value)?;
                }
                for initializer in extra_inits {
                    crate::function::call(agent, initializer, ctor, &[])?;
                }
            }
            StaticElement::Block { slot, block } => {
                evaluate_static_block(
                    agent,
                    *slot,
                    block,
                    &ctor,
                    &class_env,
                    &class_private_env,
                    strict,
                    factory,
                )?;
            }
        }
    }
    for initializer in &class_initializers {
        crate::function::call(agent, initializer, ctor, &[])?;
    }

    agent.running_context_mut()?.lexical_environment = env_record;
    agent.running_context_mut()?.private_environment = outer_private_env;

    Ok(ctor)
}

/// A static class element awaiting evaluation after the class binding is
/// initialized (spec 15.7.14 steps 41-44). The `Field` variant carries an
/// `Expr` (which embeds 48-byte `JsString` literals), dwarfing `Block`;
/// splitting the two into separate collections is not worth the churn for a
/// transient evaluation queue.
#[allow(clippy::large_enum_variant)]
enum StaticElement {
    Field {
        slot: ClassSlot,
        key: Option<PropertyKey>,
        private_name: Option<u64>,
        /// The SetFunctionName string for an anonymous function initializer
        /// (DefineField step 7): the property key display or `#name`.
        name_text: JsString,
        init: Option<Expr>,
        /// Field-decorator value initializers, applied to the value in
        /// reverse order (proposal: field decorators).
        decorator_inits: Vec<Value>,
        /// Field-decorator `addInitializer` callbacks, run after the field is
        /// set.
        extra_inits: Vec<Value>,
    },
    Block {
        slot: ClassSlot,
        block: Block,
    },
}

/// Record a computed public element's resolved key for the constructor's record.
///
/// A computed key is the class's definition-time **input** rather than something
/// a rebuild can re-derive: its expression may read a name that exists only in
/// the module which defined the class, so a snapshot carries the resolved key
/// instead of re-evaluating it (see `EcmaFunction::computed_keys`). Called in the
/// source order the class evaluation indexes `precomputed_keys` by.
fn record_computed_key(
    keys: &mut Vec<PropertyKey>,
    element: &ClassElement,
    key: &Option<PropertyKey>,
) {
    if has_computed_public_name(element)
        && let Some(key) = key
    {
        keys.push(key.clone());
    }
}

/// Whether a class element is the `constructor` method: a plain instance
/// method whose PropName is `constructor` (spec 15.7.1 — an identifier or a
/// string literal, never a computed key).
fn is_constructor(name: &ClassElementName, function: &FunctionAst) -> bool {
    let named_constructor = match name {
        ClassElementName::Property(PropertyName::Ident(atom) | PropertyName::Str(atom)) => {
            crux::lookup(*atom) == JsString::from_utf8("constructor")
        }
        _ => false,
    };
    named_constructor && !function.is_async && !function.is_generator
}

/// IsStatic of a class element.
fn element_is_static(element: &ClassElement) -> bool {
    match element {
        ClassElement::Method { is_static, .. }
        | ClassElement::Get { is_static, .. }
        | ClassElement::Set { is_static, .. }
        | ClassElement::Field { is_static, .. } => *is_static,
        ClassElement::StaticBlock(_) => true,
    }
}

/// Whether a private name is the hidden storage of a parser-desugared public
/// auto-accessor (`accessor x` becomes a field named `%auto-accessorN%`).
fn is_auto_accessor_storage(atom: crux::string::AtomId) -> bool {
    crux::lookup(atom)
        .to_string_lossy()
        .starts_with("%auto-accessor")
}

/// The element name a decorator sees: a public key, or a private name paired
/// with the class PrivateEnvironment (so the synthesized access can spell
/// `#name`).
fn decorator_element_name<'a>(
    name: &ClassElementName,
    key: &'a Option<PropertyKey>,
    private_env: &'a Handle<crate::context::PrivateEnvironment>,
) -> Option<crate::decorators::ElementName<'a>> {
    match name {
        ClassElementName::Private(atom) => Some(crate::decorators::ElementName::Private {
            atom: *atom,
            environment: private_env,
        }),
        ClassElementName::Property(_) => key.as_ref().map(crate::decorators::ElementName::Public),
    }
}

/// Route a decorated element's `addInitializer` callbacks to the instance or
/// the static list (proposal: initializers).
fn route_decorator_initializers(
    is_static: bool,
    initializers: Vec<Value>,
    instance: &mut Vec<Value>,
    static_initializers: &mut Vec<Value>,
) {
    if is_static {
        static_initializers.extend(initializers);
    } else {
        instance.extend(initializers);
    }
}

/// The private name id and property key of a class element name (spec
/// 15.7.5): exactly one is present.
fn element_key(
    agent: &mut Agent,
    name: &ClassElementName,
    strict: bool,
) -> Result<(Option<u64>, Option<PropertyKey>), JsError> {
    match name {
        ClassElementName::Private(atom) => {
            let name = crate::context::resolve_private_name(agent, *atom)?;
            Ok((Some(name.id), None))
        }
        ClassElementName::Property(name) => {
            let key = property_name_key(agent, name, strict)?;
            Ok((None, Some(key)))
        }
    }
}

/// Element name resolution for the resumable-VM path: a computed public name
/// was already evaluated (the `precomputed_keys` entry), private names are
/// resolved here, and non-computed names are synthesized from the AST.
fn element_key_with(
    agent: &mut Agent,
    name: &ClassElementName,
    strict: bool,
    precomputed_keys: Option<&[Option<PropertyKey>]>,
    index: usize,
) -> Result<(Option<u64>, Option<PropertyKey>), JsError> {
    let Some(precomputed_keys) = precomputed_keys else {
        return element_key(agent, name, strict);
    };
    match name {
        ClassElementName::Private(atom) => {
            let name = crate::context::resolve_private_name(agent, *atom)?;
            Ok((Some(name.id), None))
        }
        // Only a computed public name consumes a slot in `precomputed_keys`
        // (indexed by its position among the computed elements, not the
        // element index); a static name is synthesized from the AST, or its
        // computed expression is evaluated inline when the key is absent
        // (the non-VM path shares this fallback).
        ClassElementName::Property(name @ PropertyName::Computed(_)) => {
            match precomputed_keys.get(index).cloned().flatten() {
                Some(key) => Ok((None, Some(key))),
                None => {
                    let key = property_name_key(agent, name, strict)?;
                    Ok((None, Some(key)))
                }
            }
        }
        ClassElementName::Property(name) => {
            let key = property_name_key(agent, name, strict)?;
            Ok((None, Some(key)))
        }
    }
}

/// The SetFunctionName string of a class element name (spec 10.2.7 step 2):
/// the evaluated property key (a symbol renders `[description]`), or the
/// `#name` description of a private name.
fn element_name_text(name: &ClassElementName, key: Option<&PropertyKey>) -> JsString {
    match (name, key) {
        (ClassElementName::Private(atom), _) => {
            JsString::from_utf8(&format!("#{}", crux::lookup(*atom).to_string_lossy()))
        }
        (ClassElementName::Property(_), Some(key)) => crate::expr::property_key_display(key),
        (ClassElementName::Property(_), None) => JsString::from_utf8(""),
    }
}

/// The private identifier of a class element, if its name is private.
pub(crate) fn private_element_name(element: &ClassElement) -> Option<crux::string::AtomId> {
    let name = match element {
        ClassElement::Method { name, .. }
        | ClassElement::Get { name, .. }
        | ClassElement::Set { name, .. }
        | ClassElement::Field { name, .. } => name,
        ClassElement::StaticBlock(_) => return None,
    };
    match name {
        ClassElementName::Private(atom) => Some(*atom),
        ClassElementName::Property(_) => None,
    }
}

/// Attach the class PrivateEnvironment to a function's record so its body
/// can resolve `#name` (spec 10.2.1 [[PrivateEnvironment]]).
pub(crate) fn set_private_environment(
    agent: &mut Agent,
    function: &Value,
    private_env: &crux::handle::Handle<crate::context::PrivateEnvironment>,
) -> Result<(), JsError> {
    let ValueKind::Function(function) = function.kind() else {
        return Ok(());
    };
    let Some(mut data) = agent.ecma_function_mut(&function.id()) else {
        return Ok(());
    };
    data.private_environment = Some(*private_env);
    Ok(())
}

/// PrivateMethodOrAccessorAdd (spec 10.2.13) on a home object or the class
/// constructor.
fn private_element_add(home: &Value, element: crux::object::PrivateElement) -> Result<(), JsError> {
    let Some(obj) = home_object(home) else {
        return Ok(());
    };
    // HostEnsureCanAddPrivateElement may refuse the element. Outside an agent
    // window there is no host to ask, so the default permits.
    if let Ok(agent) = crate::context::current_agent() {
        crate::host::ensure_can_add_private_element(agent, *home)?;
    }
    obj.private_element_add(element)
}

/// Merge a private accessor element into the instance list, combining
/// getter/setter pairs with the same name (spec 15.7.14 steps 33-37).
fn merge_instance_private_accessor(
    list: &mut Vec<crux::object::PrivateElement>,
    element: crux::object::PrivateElement,
) {
    if let Some(existing) = list
        .iter_mut()
        .find(|existing| existing.name_id == element.name_id)
        && let crux::object::PrivateElementKind::Accessor {
            get: existing_get,
            set: existing_set,
        } = &mut existing.kind
        && let crux::object::PrivateElementKind::Accessor { get, set } = element.kind
    {
        if get.is_some() {
            *existing_get = get;
        } else {
            *existing_set = set;
        }
    } else {
        list.push(element);
    }
}

/// Merge a static private accessor into the constructor's private elements.
fn merge_private_accessor(
    home: &Value,
    element: crux::object::PrivateElement,
) -> Result<(), JsError> {
    let Some(obj) = home_object(home) else {
        return Ok(());
    };
    // The get/set a merge writes are heap edges into a *live* object — the
    // constructor can have been promoted by a collection during the class
    // body's own evaluation — so the write records it, exactly as
    // `private_element_add` does for the install path.
    let written: [Option<Value>; 2] = match &element.kind {
        crux::object::PrivateElementKind::Accessor { get, set } => [*get, *set],
        _ => [None, None],
    };
    if let Some(existing) = obj
        .private_elements_mut()
        .iter_mut()
        .find(|existing| existing.name_id == element.name_id)
        && let crux::object::PrivateElementKind::Accessor {
            get: existing_get,
            set: existing_set,
        } = &mut existing.kind
        && let crux::object::PrivateElementKind::Accessor { get, set } = element.kind
    {
        if get.is_some() {
            *existing_get = get;
        } else {
            *existing_set = set;
        }
        for value in written.into_iter().flatten() {
            crux::heap::write_barrier(&*obj, value);
        }
    } else {
        obj.private_element_add(element)?;
    }
    Ok(())
}

/// Evaluate a static field initializer as a method whose [[HomeObject]] is
/// the constructor (spec 15.7.14 FieldDefinition): `this` = the receiver and
/// `super.prop` resolves against the superclass, including inside arrows the
/// initializer creates. Private names resolve through the class environment.
#[allow(clippy::too_many_arguments)]
fn evaluate_static_field_initializer(
    agent: &mut Agent,
    slot: ClassSlot,
    init: Option<&Expr>,
    receiver: &Value,
    class_env: &EnvRef,
    class_private_env: &crux::handle::Handle<crate::context::PrivateEnvironment>,
    strict: bool,
    factory: &mut dyn ClassFactory,
) -> Result<Value, JsError> {
    let Some(init) = init else {
        return Ok(Value::Undefined);
    };
    let mut roots = crux::heap::RootScope::new();
    roots.root(receiver);
    roots.root(class_env);
    roots.root(class_private_env);
    let closure = factory.static_field_initializer(agent, slot, init, *class_env, strict)?;
    roots.root_value(closure);
    set_private_environment(agent, &closure, class_private_env)?;
    make_method(agent, &closure, *receiver)?;
    // The synthetic initializer function carries [[ClassFieldInitializerName]]
    // (spec 15.7.10 step 8), so a direct eval in its body applies the "Eval
    // Inside Initializer" early errors (spec 19.2.1.1).
    if let ValueKind::Function(function) = closure.kind()
        && let Some(mut data) = agent.ecma_function_mut(&function.id())
    {
        data.class_field_initializer = true;
    }
    crate::vm2::call_with_vm2(agent, &closure, *receiver, &[])
}

/// PrivateFieldAdd (spec 10.2.10) on a receiver (object or constructor).
fn private_field_add(receiver: &Value, name_id: u64, value: Value) -> Result<(), JsError> {
    let Some(obj) = home_object(receiver) else {
        return Ok(());
    };
    // spec 10.2.10 step 1: private fields cannot be added to a
    // non-extensible object (even a freshly-returned super() object).
    if !obj.is_extensible()? {
        return Err(JsError::new(
            ErrorKind::TypeError,
            "Cannot add private field to a non-extensible object".into(),
        ));
    }
    obj.private_element_add(crux::object::PrivateElement {
        name_id,
        kind: crux::object::PrivateElementKind::Field(value),
    })
}

/// PropertyName as a property key (spec 13.2.5.5).
fn property_name_key(
    agent: &mut Agent,
    name: &PropertyName,
    strict: bool,
) -> Result<PropertyKey, JsError> {
    match name {
        PropertyName::Ident(id) => Ok(PropertyKey::String(*id)),
        PropertyName::Str(atom) => Ok(PropertyKey::String(*atom)),
        PropertyName::Number(n) => Ok(PropertyKey::from_js_string(&to_string(&Value::Number(*n))?)),
        PropertyName::Computed(expr) => {
            let key = eval_expr(agent, expr, strict)?;
            to_property_key(&key)
        }
    }
}

/// DefineMethodProperty (spec 15.7.14): a non-enumerable data property.
fn define_method_property(home: &Value, key: &PropertyKey, closure: Value) -> Result<(), JsError> {
    let Some(obj) = home_object(home) else {
        return Ok(());
    };
    // DefineMethodProperty uses DefinePropertyOrThrow (spec 10.2.8 step 7): a
    // failed define — e.g. a static method named `prototype` (non-configurable
    // on the constructor) — throws (static-method-non-configurable-err.js).
    if !obj.define_property_key(
        key,
        &PropertyDescriptor {
            value: Some(closure),
            writable: Some(true),
            get: None,
            set: None,
            enumerable: Some(false),
            configurable: Some(true),
        },
    )? {
        return Err(JsError::new(
            ErrorKind::TypeError,
            "Cannot define the method on the class".into(),
        ));
    }
    Ok(())
}

/// The accessor form of DefineMethodProperty: getters and setters with the
/// same key merge into one accessor property.
fn define_accessor_property(
    home: &Value,
    key: &PropertyKey,
    getter: Option<Value>,
    setter: Option<Value>,
) -> Result<(), JsError> {
    let Some(obj) = home_object(home) else {
        return Ok(());
    };
    // DefinePropertyOrThrow (spec 15.4.5): a failed define throws, e.g. a
    // static accessor named `prototype`
    // (getters/setters-non-configurable-err.js).
    if !obj.define_property_key(
        key,
        &PropertyDescriptor {
            value: None,
            writable: None,
            get: getter,
            set: setter,
            enumerable: Some(false),
            configurable: Some(true),
        },
    )? {
        return Err(JsError::new(
            ErrorKind::TypeError,
            "Cannot define the accessor on the class".into(),
        ));
    }
    Ok(())
}

/// The object part of a method home: the class prototype or the constructor
/// (a function object).
fn home_object(home: &Value) -> Option<Handle<crux::object::JsObject>> {
    if let Some(obj) = home.as_object() {
        Some(obj)
    } else {
        home.as_function().map(|f| f.object_handle())
    }
}

/// `static { ... }`: the block runs as a strict function body called with
/// the constructor as `this` (spec 15.7.14 step 30), resolving the class's
/// private names.
#[allow(clippy::too_many_arguments)]
fn evaluate_static_block(
    agent: &mut Agent,
    slot: ClassSlot,
    block: &Block,
    ctor: &Value,
    class_env: &EnvRef,
    class_private_env: &crux::handle::Handle<crate::context::PrivateEnvironment>,
    strict: bool,
    factory: &mut dyn ClassFactory,
) -> Result<(), JsError> {
    let mut roots = crux::heap::RootScope::new();
    roots.root(ctor);
    roots.root(class_env);
    roots.root(class_private_env);
    let closure = factory.static_block(agent, slot, block, *class_env, strict)?;
    roots.root_value(closure);
    set_private_environment(agent, &closure, class_private_env)?;
    // MakeMethod(body, homeObject): the home object is the class constructor,
    // so `super.prop` in a static block resolves against the superclass
    // (spec 15.7.13 step 4).
    make_method(agent, &closure, *ctor)?;
    crate::vm2::call_with_vm2(agent, &closure, *ctor, &[])?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct RecordingFactory {
        slots: Vec<ClassSlot>,
    }

    impl ClassFactory for RecordingFactory {
        fn class_constructor(
            &mut self,
            agent: &mut Agent,
            slot: ClassSlot,
            function: &FunctionAst,
            class_env: EnvRef,
            strict: bool,
            source: Option<JsString>,
        ) -> Result<Value, JsError> {
            self.slots.push(slot);
            DefaultClassFactory.class_constructor(agent, slot, function, class_env, strict, source)
        }

        fn default_constructor(
            &mut self,
            agent: &mut Agent,
            slot: ClassSlot,
            derived: bool,
            class_env: EnvRef,
            strict: bool,
            source: Option<JsString>,
        ) -> Result<Value, JsError> {
            self.slots.push(slot);
            DefaultClassFactory.default_constructor(agent, slot, derived, class_env, strict, source)
        }

        fn method(
            &mut self,
            agent: &mut Agent,
            slot: ClassSlot,
            function: &FunctionAst,
            class_env: EnvRef,
            strict: bool,
        ) -> Result<Value, JsError> {
            self.slots.push(slot);
            DefaultClassFactory.method(agent, slot, function, class_env, strict)
        }

        fn accessor(
            &mut self,
            agent: &mut Agent,
            slot: ClassSlot,
            request: AccessorRequest<'_>,
            span: crux::Span,
            class_env: EnvRef,
            strict: bool,
        ) -> Result<Value, JsError> {
            self.slots.push(slot);
            DefaultClassFactory.accessor(agent, slot, request, span, class_env, strict)
        }

        fn static_field_initializer(
            &mut self,
            agent: &mut Agent,
            slot: ClassSlot,
            init: &Expr,
            class_env: EnvRef,
            strict: bool,
        ) -> Result<Value, JsError> {
            self.slots.push(slot);
            DefaultClassFactory.static_field_initializer(agent, slot, init, class_env, strict)
        }

        fn static_block(
            &mut self,
            agent: &mut Agent,
            slot: ClassSlot,
            block: &Block,
            class_env: EnvRef,
            strict: bool,
        ) -> Result<Value, JsError> {
            self.slots.push(slot);
            DefaultClassFactory.static_block(agent, slot, block, class_env, strict)
        }

        fn instance_field_initializer(
            &mut self,
            _agent: &mut Agent,
            slot: ClassSlot,
            _init: &Expr,
            _class_env: EnvRef,
            _strict: bool,
        ) -> Result<Option<Value>, JsError> {
            self.slots.push(slot);
            Ok(None)
        }
    }

    fn parse_classes(source: &str) -> Vec<Class> {
        let program = parser::parse_script(source).expect("class source parses");
        program
            .body
            .into_iter()
            .filter_map(|stmt| match stmt.kind {
                syntax::ast::StmtKind::ClassDecl(class) => Some(class),
                _ => None,
            })
            .collect()
    }

    fn agent_with_source(source: &str) -> Agent {
        let mut agent = Agent::new();
        agent
            .initialize_host_defined_realm()
            .expect("realm initializes");
        agent
            .running_context_mut()
            .expect("bootstrap context")
            .source = Some(std::rc::Rc::new(JsString::from_utf8(source)));
        agent
    }

    #[test]
    fn factory_seam_records_entries_and_preserves_class_behavior() {
        let source = "class C {\n\
            constructor(x) { this.x = x; }\n\
            m() { return this.x + 1; }\n\
            get g() { return this.x * 2; }\n\
            set g(v) { this.x = v; }\n\
            inst = 5;\n\
            static s = 21;\n\
            static { this.t = 2; }\n\
        }\n\
        class D {}";
        let classes = parse_classes(source);
        assert_eq!(classes.len(), 2);
        let mut agent = agent_with_source(source);
        let mut roots = crux::heap::RootScope::new();
        let mut factory = RecordingFactory::default();

        let ctor = class_definition_evaluation_with_factory(
            &mut agent,
            &classes[0],
            classes[0].name,
            false,
            &mut factory,
        )
        .expect("class C evaluates");
        roots.root_value(ctor);
        assert_eq!(
            factory.slots,
            vec![
                ClassSlot::element(0, ClassSlotKind::ExplicitConstructor),
                ClassSlot::element(1, ClassSlotKind::Method),
                ClassSlot::element(2, ClassSlotKind::Getter),
                ClassSlot::element(3, ClassSlotKind::Setter),
                ClassSlot::element(4, ClassSlotKind::InstanceFieldInitializer),
                ClassSlot::element(5, ClassSlotKind::StaticFieldInitializer),
                ClassSlot::element(6, ClassSlotKind::StaticBlock),
            ]
        );

        let s = get_property(&mut agent, &ctor, &JsString::from_utf8("s"), ctor).unwrap();
        assert_eq!(s.as_number(), Some(21.0));
        let t = get_property(&mut agent, &ctor, &JsString::from_utf8("t"), ctor).unwrap();
        assert_eq!(t.as_number(), Some(2.0));

        let proto =
            get_property(&mut agent, &ctor, &JsString::from_utf8("prototype"), ctor).unwrap();
        let instance =
            crate::function::construct(&mut agent, &ctor, &[Value::Number(3.0)], &ctor).unwrap();
        roots.root_value(instance);
        let inst = get_property(
            &mut agent,
            &instance,
            &JsString::from_utf8("inst"),
            instance,
        )
        .unwrap();
        assert_eq!(inst.as_number(), Some(5.0));
        let method = get_property(&mut agent, &proto, &JsString::from_utf8("m"), proto).unwrap();
        let result = crate::function::call(&mut agent, &method, instance, &[]).unwrap();
        assert_eq!(result.as_number(), Some(4.0));
        let got = get_property(&mut agent, &instance, &JsString::from_utf8("g"), instance).unwrap();
        assert_eq!(got.as_number(), Some(6.0));

        let reference = crate::context::Reference {
            base: crate::context::ReferenceBase::Value(instance),
            name: PropertyKey::from_utf8("g"),
            strict: true,
            this_value: None,
            private_name: None,
        };
        crate::context::put_value(&mut agent, &reference, Value::Number(10.0)).unwrap();
        let got = get_property(&mut agent, &instance, &JsString::from_utf8("g"), instance).unwrap();
        assert_eq!(got.as_number(), Some(20.0));

        factory.slots.clear();
        let default_ctor = class_definition_evaluation_with_factory(
            &mut agent,
            &classes[1],
            classes[1].name,
            false,
            &mut factory,
        )
        .expect("class D evaluates");
        roots.root_value(default_ctor);
        assert_eq!(factory.slots, vec![ClassSlot::default_constructor()]);
    }
}
